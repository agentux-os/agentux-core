//! Core-owned agent tasks (docs/task-activity.md).
//!
//! A task is one logical unit of agent work: one agent step (plan,
//! implement, review, custom) of a Command-owned run, in one loop iteration.
//! Core allocates its `taskId` and `agentId` when the step first starts and
//! keeps both across retries; a retry (the step run again after a usage
//! limit or a restart) raises `attempt`. A loop back to the step (a review
//! asking for changes, a failed gate) is new work: the engine records the
//! next iteration explicitly when it loops, and the next start there creates
//! a new task. Every change commits the task row, its snapshot projection and
//! its `TaskChanged` event in one transaction, so replay re-sends the same
//! activity ids at the same sequence.
//!
//! Local runs (no `RunOrigin`) have no organization scope and get no task.

use agentux_api::{
    AttemptStatus, EventBody, PermissionRequest, RequestKind, RequestStatus, Run, RunOrigin,
    RunStatus, Session, SessionState, SnapshotProjectionType, StepAttempt, StepKind, TaskActivity,
    TaskChange, TaskStatus,
};
use rusqlite::{OptionalExtension, Row, params};

use crate::{Error, Result, Tx, from_json, new_id, snapshot};

const TASK_COLUMNS: &str = "task_id, run_id, step_index, iteration, step, organization_id, \
    mission_id, command_run_id, agent_id, role_id, attempt, session_id, status, \
    attempt_row_id, revision";

/// A task as Core persists it.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskRecord {
    pub task_id: String,
    /// Core's run id.
    pub run_id: String,
    pub step_index: usize,
    pub iteration: u32,
    pub step: String,
    pub organization_id: String,
    pub mission_id: String,
    /// Command's mission run id.
    pub command_run_id: String,
    pub agent_id: String,
    pub role_id: String,
    pub attempt: u32,
    pub session_id: Option<String>,
    pub status: TaskStatus,
    /// The step attempt currently carrying the task.
    pub attempt_row_id: Option<i64>,
    pub revision: i64,
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<std::result::Result<TaskRecord, String>> {
    let step_index: i64 = row.get(2)?;
    let iteration: i64 = row.get(3)?;
    let attempt: i64 = row.get(10)?;
    let status: String = row.get(12)?;
    let Some(status) = TaskStatus::parse(&status) else {
        return Ok(Err(format!("unknown task status {status}")));
    };
    let (Ok(step_index), Ok(iteration), Ok(attempt)) = (
        usize::try_from(step_index),
        u32::try_from(iteration),
        u32::try_from(attempt),
    ) else {
        return Ok(Err("task counters are out of range".into()));
    };
    Ok(Ok(TaskRecord {
        task_id: row.get(0)?,
        run_id: row.get(1)?,
        step_index,
        iteration,
        step: row.get(4)?,
        organization_id: row.get(5)?,
        mission_id: row.get(6)?,
        command_run_id: row.get(7)?,
        agent_id: row.get(8)?,
        role_id: row.get(9)?,
        attempt,
        session_id: row.get(11)?,
        status,
        attempt_row_id: row.get(13)?,
        revision: row.get(14)?,
    }))
}

impl Tx<'_> {
    /// The run loops from step `from` back to step `target`: every step in
    /// between runs again, and the agent work each does is a new logical
    /// task, not a retry of the last one.
    pub fn begin_task_iteration(&mut self, run_id: &str, target: usize, from: usize) -> Result<()> {
        for step_index in target..=from {
            self.tx.execute(
                "INSERT INTO core_task_iterations (run_id, step_index, iteration) VALUES (?1, ?2, 2)
                 ON CONFLICT (run_id, step_index) DO UPDATE SET iteration = iteration + 1",
                params![run_id, step_index as i64],
            )?;
        }
        Ok(())
    }

    /// Starts the task of an agent step attempt, or retries it: the same
    /// task and agent, the next attempt. `role` is the step's role.
    pub fn start_task(&mut self, attempt: &StepAttempt, role: &str) -> Result<()> {
        // Gates and pull requests are orchestration and artifact work, not
        // agent tasks.
        if matches!(attempt.step, StepKind::Gate | StepKind::PullRequest) {
            return Ok(());
        }
        let Some(origin) = self.run_origin(&attempt.run_id)? else {
            return Ok(());
        };
        let iteration: i64 = self
            .tx
            .query_row(
                "SELECT iteration FROM core_task_iterations WHERE run_id = ?1 AND step_index = ?2",
                params![attempt.run_id, attempt.step_index as i64],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(1);
        let iteration =
            u32::try_from(iteration).map_err(|_| Error::Data("bad task iteration".into()))?;
        let session_id = self.role_session(&attempt.run_id, role)?;
        let existing = self.task_where(
            "run_id = ?1 AND step_index = ?2 AND iteration = ?3",
            params![attempt.run_id, attempt.step_index as i64, iteration as i64],
        )?;
        match existing {
            None => {
                let mut task = TaskRecord {
                    task_id: format!("task-{}-{}", attempt.run_id, new_id()),
                    run_id: attempt.run_id.clone(),
                    step_index: attempt.step_index,
                    iteration,
                    step: attempt.step.as_str().into(),
                    organization_id: origin.organization_id,
                    mission_id: origin.mission_id,
                    command_run_id: origin.command_run_id,
                    agent_id: format!("agent-{}", new_id()),
                    role_id: role.into(),
                    attempt: 1,
                    session_id,
                    status: TaskStatus::Running,
                    attempt_row_id: Some(attempt.id),
                    revision: 0,
                };
                let summary = format!("Core started the {} step", task.step);
                self.publish_task(&mut task, TaskChange::Created, &summary, true)
            }
            // A finished task never restarts by itself; work after it is a
            // new iteration, which only a recorded loop starts.
            Some(task) if task.status.is_terminal() => Ok(()),
            Some(mut task) => {
                if task.attempt_row_id == Some(attempt.id) {
                    return Ok(());
                }
                task.attempt += 1;
                task.attempt_row_id = Some(attempt.id);
                task.status = TaskStatus::Running;
                task.session_id = session_id.or(task.session_id);
                let summary = format!("Core retried the {} step", task.step);
                self.publish_task(&mut task, TaskChange::StatusChanged, &summary, false)
            }
        }
    }

    /// A step attempt ended: its task completed, or waits for a retry. A
    /// failure is terminal only when the run fails ([`Self::settle_tasks`]).
    pub(crate) fn task_attempt_finished(&mut self, attempt: &StepAttempt) -> Result<()> {
        let Some(mut task) = self.task_where("attempt_row_id = ?1", params![attempt.id])? else {
            return Ok(());
        };
        if task.status.is_terminal() {
            return Ok(());
        }
        let (status, change, summary) = match attempt.status {
            AttemptStatus::Running => return Ok(()),
            AttemptStatus::Succeeded | AttemptStatus::ChangesRequested => (
                TaskStatus::Completed,
                TaskChange::Completed,
                format!("The {} step finished", task.step),
            ),
            AttemptStatus::Failed | AttemptStatus::Interrupted => {
                if task.status == TaskStatus::Blocked {
                    return Ok(());
                }
                (
                    TaskStatus::Blocked,
                    TaskChange::StatusChanged,
                    format!("The {} step stopped; it may be retried", task.step),
                )
            }
            AttemptStatus::Cancelled => (
                TaskStatus::Cancelled,
                TaskChange::StatusChanged,
                format!("The {} step was cancelled", task.step),
            ),
        };
        task.status = status;
        self.publish_task(&mut task, change, &summary, false)
    }

    /// The run ended: tasks it leaves unfinished end with it, failed (one
    /// `task_failed`) or cancelled.
    pub(crate) fn settle_tasks(&mut self, run: &Run) -> Result<()> {
        let (status, change) = match run.status {
            RunStatus::Failed => (TaskStatus::Failed, TaskChange::Failed),
            RunStatus::Cancelled => (TaskStatus::Cancelled, TaskChange::StatusChanged),
            _ => return Ok(()),
        };
        for mut task in self.tasks_of_run(&run.id)? {
            if task.status.is_terminal() {
                continue;
            }
            task.status = status;
            let summary = format!("The {} step ended with the run", task.step);
            self.publish_task(&mut task, change, &summary, false)?;
        }
        Ok(())
    }

    /// A session opened for a role whose task is running: the attempt runs
    /// in it.
    pub(crate) fn bind_task_session(&mut self, session: &Session) -> Result<()> {
        if session.state == SessionState::Ended {
            return Ok(());
        }
        let Some(mut task) = self.task_where(
            "run_id = ?1 AND role_id = ?2 AND status = 'running'
             ORDER BY revision DESC LIMIT 1",
            params![session.run_id, session.role],
        )?
        else {
            return Ok(());
        };
        if task.session_id.as_deref() == Some(session.id.as_str()) {
            return Ok(());
        }
        task.session_id = Some(session.id.clone());
        let summary = format!("The {} step runs in a new agent session", task.step);
        self.publish_task(&mut task, TaskChange::StatusChanged, &summary, false)
    }

    /// An agent asked a person (permission, question): its task pauses.
    pub(crate) fn task_request_opened(&mut self, request: &PermissionRequest) -> Result<()> {
        let Some(mut task) = self.task_of_request(request, TaskStatus::Running)? else {
            return Ok(());
        };
        task.status = TaskStatus::Blocked;
        let summary = format!("The {} step waits for a person", task.step);
        self.publish_task(&mut task, TaskChange::StatusChanged, &summary, false)
    }

    /// A person answered: the task resumes once nothing else of its session
    /// waits and its attempt still runs.
    pub(crate) fn task_request_resolved(&mut self, request: &PermissionRequest) -> Result<()> {
        let Some(mut task) = self.task_of_request(request, TaskStatus::Blocked)? else {
            return Ok(());
        };
        let still_waiting: bool = self.tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM requests WHERE session_id = ?1 AND status = ?2
             AND kind IN ('permission', 'question'))",
            params![request.session_id, RequestStatus::Pending.as_str()],
            |row| row.get(0),
        )?;
        let attempt_running: bool = self.tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM step_attempts WHERE id = ?1 AND status = ?2)",
            params![task.attempt_row_id, AttemptStatus::Running.as_str()],
            |row| row.get(0),
        )?;
        if still_waiting || !attempt_running {
            return Ok(());
        }
        task.status = TaskStatus::Running;
        let summary = format!("The {} step resumed", task.step);
        self.publish_task(&mut task, TaskChange::StatusChanged, &summary, false)
    }

    /// Whether an active Command-owned run of the organization still has
    /// agent work from before the task producer was installed: until it
    /// ends, the organization's task inventory is not complete.
    pub(crate) fn tasks_predate_producer(&self, organization_id: &str) -> Result<bool> {
        Ok(self.tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM step_attempts a
                 JOIN runs r ON r.id = a.run_id
                 WHERE json_extract(r.origin, '$.organizationId') = ?1
                   AND r.status IN ('running', 'waiting')
                   AND a.step NOT IN ('gate', 'pull_request')
                   AND a.id < (SELECT first_attempt_id FROM core_task_producer WHERE id = 1)
             )",
            [organization_id],
            |row| row.get(0),
        )?)
    }

    /// The tasks of a run, by step and iteration.
    pub fn tasks_of_run(&self, run_id: &str) -> Result<Vec<TaskRecord>> {
        let mut stmt = self.tx.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM core_tasks WHERE run_id = ?1 ORDER BY step_index, iteration"
        ))?;
        let rows = stmt.query_map([run_id], task_from_row)?;
        rows.map(|row| row?.map_err(Error::Data)).collect()
    }

    fn task_of_request(
        &self,
        request: &PermissionRequest,
        status: TaskStatus,
    ) -> Result<Option<TaskRecord>> {
        if !matches!(
            request.kind,
            RequestKind::Permission | RequestKind::Question
        ) {
            return Ok(None);
        }
        let Some(session_id) = request.session_id.as_deref() else {
            return Ok(None);
        };
        self.task_where(
            "run_id = ?1 AND session_id = ?2 AND status = ?3 ORDER BY revision DESC LIMIT 1",
            params![request.run_id, session_id, status.as_str()],
        )
    }

    fn task_where(
        &self,
        condition: &str,
        params: impl rusqlite::Params,
    ) -> Result<Option<TaskRecord>> {
        self.tx
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM core_tasks WHERE {condition}"),
                params,
                task_from_row,
            )
            .optional()?
            .transpose()
            .map_err(Error::Data)
    }

    fn run_origin(&self, run_id: &str) -> Result<Option<RunOrigin>> {
        let origin: Option<String> = self
            .tx
            .query_row("SELECT origin FROM runs WHERE id = ?1", [run_id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        origin.as_deref().map(from_json).transpose()
    }

    /// The role's open session in the run, if one is already there (a
    /// resumed session); otherwise the task gets it when it opens.
    fn role_session(&self, run_id: &str, role: &str) -> Result<Option<String>> {
        Ok(self
            .tx
            .query_row(
                "SELECT id FROM sessions WHERE run_id = ?1 AND role = ?2 AND state != 'ended'
                 ORDER BY started_at DESC LIMIT 1",
                params![run_id, role],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Commits one change of `task`: its row, its snapshot projection and
    /// its activity, under the next revision.
    fn publish_task(
        &mut self,
        task: &mut TaskRecord,
        change: TaskChange,
        summary: &str,
        insert: bool,
    ) -> Result<()> {
        task.revision += 1;
        let current = serde_json::json!({
            "taskId": task.task_id,
            "organizationId": task.organization_id,
            "runId": task.run_id,
            "missionId": task.mission_id,
            "taskName": task.step,
            "status": task.status.as_str(),
            "attempt": task.attempt,
            "iteration": task.iteration,
            "agentId": task.agent_id,
            "roleId": task.role_id,
            "sessionId": task.session_id,
        });
        self.upsert_business_projection(&snapshot::BusinessProjection {
            projection_type: SnapshotProjectionType::Task,
            id: task.task_id.clone(),
            organization_id: task.organization_id.clone(),
            run_id: Some(task.run_id.clone()),
            state: serde_json::json!({
                "taskId": task.task_id,
                "organizationId": task.organization_id,
                "runId": task.run_id,
                "status": task.status.as_str(),
                "currentState": current,
            }),
        })?;
        self.emit(
            Some(&task.run_id.clone()),
            EventBody::TaskChanged {
                task: TaskActivity {
                    activity_id: format!("{}-{}", task.task_id, task.revision),
                    organization_id: task.organization_id.clone(),
                    mission_id: task.mission_id.clone(),
                    run_id: task.command_run_id.clone(),
                    task_id: task.task_id.clone(),
                    agent_id: task.agent_id.clone(),
                    role_id: task.role_id.clone(),
                    session_id: task.session_id.clone(),
                    attempt: task.attempt,
                    change,
                    status: task.status,
                    task_name: task.step.clone(),
                    summary: summary.into(),
                },
            },
        )?;
        let values = params![
            task.task_id,
            task.run_id,
            task.step_index as i64,
            task.iteration as i64,
            task.step,
            task.organization_id,
            task.mission_id,
            task.command_run_id,
            task.agent_id,
            task.role_id,
            task.attempt as i64,
            task.session_id,
            task.status.as_str(),
            task.attempt_row_id,
            task.revision,
        ];
        if insert {
            self.tx.execute(
                &format!(
                    "INSERT INTO core_tasks ({TASK_COLUMNS}) VALUES \
                     (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
                ),
                values,
            )?;
        } else {
            let changed = self.tx.execute(
                "UPDATE core_tasks SET attempt = ?11, session_id = ?12, status = ?13,
                 attempt_row_id = ?14, revision = ?15
                 WHERE task_id = ?1 AND run_id = ?2 AND step_index = ?3 AND iteration = ?4
                   AND step = ?5 AND organization_id = ?6 AND mission_id = ?7
                   AND command_run_id = ?8 AND agent_id = ?9 AND role_id = ?10",
                values,
            )?;
            if changed != 1 {
                return Err(Error::Data(format!(
                    "task {} changed identity",
                    task.task_id
                )));
            }
        }
        Ok(())
    }
}
