//! Core-owned agent tasks (docs/task-activity.md), driven through the real
//! engine with a fake executor: identity, retries, loops, failure,
//! cancellation, restart, organization scope and snapshot capture.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agentux_api::rpc::StartRun;
use agentux_api::{
    EventBody, Run, RunOrigin, RunStatus, SnapshotProjectionType, StepKind, TaskActivity,
    TaskChange, TaskStatus,
};
use agentux_store::{Store, TaskRecord};
use agentuxd::executor::AgentOutcome;
use agentuxd::{Engine, FakeExecutor};
use common::{Fixture, fixture, pipeline, wait_for, wait_until_settled};

/// Starts a run Command asked for, for `org`'s mission.
async fn start_owned(f: &Fixture, engine: &Engine, org: &str) -> Run {
    let project = engine
        .register_project(f.repo.to_str().unwrap())
        .await
        .unwrap();
    engine
        .start_run(StartRun {
            project_id: project.id,
            prompt: Some("Fix the login bug".into()),
            origin: Some(RunOrigin {
                organization_id: org.into(),
                mission_id: format!("mission-{org}"),
                command_run_id: format!("command-run-{org}"),
                definition_version: None,
            }),
            ..Default::default()
        })
        .unwrap()
}

fn tasks(f: &Fixture, run_id: &str) -> Vec<TaskRecord> {
    let store = Store::open(&f.database).unwrap();
    store.read(|tx| tx.tasks_of_run(run_id)).unwrap()
}

/// Every task activity Core committed for the run, in sequence order.
fn activity(f: &Fixture, run_id: &str) -> Vec<(i64, TaskActivity)> {
    let store = Store::open(&f.database).unwrap();
    store
        .read(|tx| tx.events_since(0, Some(run_id)))
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.body {
            EventBody::TaskChanged { task } => Some((event.seq, task)),
            _ => None,
        })
        .collect()
}

fn changes_of(
    activity: &[(i64, TaskActivity)],
    task_id: &str,
) -> Vec<(TaskChange, TaskStatus, u32)> {
    activity
        .iter()
        .filter(|(_, a)| a.task_id == task_id)
        .map(|(_, a)| (a.change, a.status, a.attempt))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_run_has_one_task_per_agent_step() {
    let f = fixture(&pipeline("true"));
    let engine = f.engine(Arc::new(FakeExecutor::default()));
    let run = start_owned(&f, &engine, "org-a").await;
    let run = wait_until_settled(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Done, "{:?}", run.error);

    let tasks = tasks(&f, &run.id);
    let steps: Vec<&str> = tasks.iter().map(|t| t.step.as_str()).collect();
    // Gates and pull requests are not agent tasks.
    assert_eq!(steps, ["plan", "implement", "review"]);
    for task in &tasks {
        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!((task.attempt, task.iteration), (1, 1));
        assert_eq!(task.organization_id, "org-a");
        assert_eq!(task.mission_id, "mission-org-a");
        assert_eq!(task.command_run_id, "command-run-org-a");
        assert!(task.agent_id.starts_with("agent-"));
        assert_ne!(task.agent_id, task.role_id, "an actor, not its role");
    }
    assert_eq!(tasks[0].role_id, "planner");
    let ids: std::collections::BTreeSet<_> = tasks.iter().map(|t| &t.task_id).collect();
    assert_eq!(ids.len(), 3);

    let activity = activity(&f, &run.id);
    for task in &tasks {
        assert_eq!(
            changes_of(&activity, &task.task_id),
            [
                (TaskChange::Created, TaskStatus::Running, 1),
                (TaskChange::Completed, TaskStatus::Completed, 1),
            ]
        );
    }
    for (_, a) in &activity {
        assert_eq!(a.run_id, "command-run-org-a", "Command's mission run id");
        assert_eq!(a.organization_id, "org-a");
    }
    let ids: std::collections::BTreeSet<_> = activity.iter().map(|(_, a)| &a.activity_id).collect();
    assert_eq!(ids.len(), activity.len(), "activity ids are unique");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_run_has_no_task() {
    let f = fixture(&pipeline("true"));
    let engine = f.engine(Arc::new(FakeExecutor::default()));
    let run = f.start(&engine).await;
    let run = wait_until_settled(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Done, "{:?}", run.error);
    assert!(tasks(&f, &run.id).is_empty());
    assert!(activity(&f, &run.id).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loop_back_is_new_work_with_new_tasks() {
    let f = fixture(&pipeline("true"));
    let executor = Arc::new(FakeExecutor::new(|task| {
        Ok(if task.step == StepKind::Review && task.attempt == 1 {
            AgentOutcome::ChangesRequested {
                comments: "rename the helper".into(),
            }
        } else {
            AgentOutcome::Done {
                summary: "ok".into(),
            }
        })
    }));
    let engine = f.engine(executor);
    let run = start_owned(&f, &engine, "org-a").await;
    let run = wait_until_settled(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Done, "{:?}", run.error);

    let tasks = tasks(&f, &run.id);
    let shape: Vec<(&str, u32, u32, TaskStatus)> = tasks
        .iter()
        .map(|t| (t.step.as_str(), t.iteration, t.attempt, t.status))
        .collect();
    assert_eq!(
        shape,
        [
            ("plan", 1, 1, TaskStatus::Completed),
            ("implement", 1, 1, TaskStatus::Completed),
            ("implement", 2, 1, TaskStatus::Completed),
            ("review", 1, 1, TaskStatus::Completed),
            ("review", 2, 1, TaskStatus::Completed),
        ]
    );
    assert_ne!(tasks[1].task_id, tasks[2].task_id);
    assert_ne!(tasks[1].agent_id, tasks[2].agent_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_retries_the_same_task_with_the_next_attempt() {
    let f = fixture(&pipeline("true"));
    let slow = Arc::new(FakeExecutor::default().with_delay(Duration::from_secs(60)));
    let engine = f.engine(slow);
    let run = start_owned(&f, &engine, "org-a").await;
    wait_for(&engine, &run.id, |r| {
        r.step == StepKind::Plan && r.activity.contains("is working")
    })
    .await;
    let before = tasks(&f, &run.id);
    engine.shutdown();
    drop(engine);

    let engine = f.engine(Arc::new(FakeExecutor::default()));
    assert_eq!(engine.resume().unwrap(), 1);
    let run = wait_until_settled(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Done, "{:?}", run.error);

    let after = tasks(&f, &run.id);
    let plan = &after[0];
    assert_eq!(plan.task_id, before[0].task_id, "the same logical task");
    assert_eq!(plan.agent_id, before[0].agent_id, "the same actor");
    assert_eq!((plan.attempt, plan.status), (2, TaskStatus::Completed));
    assert_eq!(
        changes_of(&activity(&f, &run.id), &plan.task_id),
        [
            (TaskChange::Created, TaskStatus::Running, 1),
            (TaskChange::StatusChanged, TaskStatus::Blocked, 1),
            (TaskChange::StatusChanged, TaskStatus::Running, 2),
            (TaskChange::Completed, TaskStatus::Completed, 2),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_fails_its_task_with_one_terminal_event() {
    let f = fixture(&pipeline("true"));
    let executor = Arc::new(FakeExecutor::new(|task| {
        if task.step == StepKind::Implement {
            Err("the agent crashed".into())
        } else {
            Ok(AgentOutcome::Done {
                summary: "ok".into(),
            })
        }
    }));
    let engine = f.engine(executor);
    let run = start_owned(&f, &engine, "org-a").await;
    let run = wait_until_settled(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Failed);

    let tasks = tasks(&f, &run.id);
    let implement = tasks.iter().find(|t| t.step == "implement").unwrap();
    assert_eq!(implement.status, TaskStatus::Failed);
    let changes = changes_of(&activity(&f, &run.id), &implement.task_id);
    assert_eq!(
        changes,
        [
            (TaskChange::Created, TaskStatus::Running, 1),
            (TaskChange::StatusChanged, TaskStatus::Blocked, 1),
            (TaskChange::Failed, TaskStatus::Failed, 1),
        ]
    );
    assert!(
        !changes
            .iter()
            .any(|(c, s, _)| *c == TaskChange::StatusChanged && *s == TaskStatus::Failed),
        "no status change to failed besides task_failed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_run_cancels_its_running_task() {
    let f = fixture(&pipeline("true"));
    let executor = Arc::new(FakeExecutor::default().with_delay(Duration::from_secs(60)));
    let engine = f.engine(executor);
    let run = start_owned(&f, &engine, "org-a").await;
    wait_for(&engine, &run.id, |r| r.activity.contains("is working")).await;
    engine.cancel(&run.id).unwrap();

    let tasks = tasks(&f, &run.id);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, TaskStatus::Cancelled);
    assert_eq!(
        changes_of(&activity(&f, &run.id), &tasks[0].task_id).last(),
        Some(&(TaskChange::StatusChanged, TaskStatus::Cancelled, 1))
    );
}

/// The implementer's harness runs out on its first turn; the fallback takes
/// the step again.
fn codex_runs_out_once() -> Arc<FakeExecutor> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let hit = Arc::new(AtomicBool::new(false));
    Arc::new(FakeExecutor::new(move |task| {
        if task.harness == "codex" && !hit.swap(true, Ordering::SeqCst) {
            return Err(
                "You've hit your usage limit. Upgrade to Pro or try again in 2 hours.".into(),
            );
        }
        Ok(AgentOutcome::Done {
            summary: format!("{} done by {}", task.step, task.harness),
        })
    }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_retry_is_the_same_task() {
    let yaml = pipeline("true").replace(
        "  implementer:\n    harness: fake-a\n",
        "  implementer:\n    harness: codex\n    fallback: [opencode]\n",
    );
    let f = fixture(&yaml);
    let engine = f.engine(codex_runs_out_once());
    let run = start_owned(&f, &engine, "org-a").await;
    let run = wait_until_settled(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Done, "{:?}", run.error);

    let tasks = tasks(&f, &run.id);
    let implement: Vec<&TaskRecord> = tasks.iter().filter(|t| t.step == "implement").collect();
    assert_eq!(implement.len(), 1, "a retry, not new work");
    assert_eq!(
        (implement[0].attempt, implement[0].status),
        (2, TaskStatus::Completed)
    );
    assert_eq!(
        changes_of(&activity(&f, &run.id), &implement[0].task_id),
        [
            (TaskChange::Created, TaskStatus::Running, 1),
            (TaskChange::StatusChanged, TaskStatus::Blocked, 1),
            (TaskChange::StatusChanged, TaskStatus::Running, 2),
            (TaskChange::Completed, TaskStatus::Completed, 2),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tasks_are_captured_per_organization_at_the_event_head_and_survive_a_restart() {
    let f = fixture(&pipeline("true"));
    let engine = f.engine(Arc::new(FakeExecutor::default()));
    let run_a = start_owned(&f, &engine, "org-a").await;
    wait_until_settled(&engine, &run_a.id).await;
    let run_b = start_owned(&f, &engine, "org-b").await;
    wait_until_settled(&engine, &run_b.id).await;
    let local = f.start(&engine).await;
    wait_until_settled(&engine, &local.id).await;
    engine.shutdown();
    drop(engine);

    let store = Store::open(&f.database).unwrap();
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", 0))
        .unwrap();
    let captured: Vec<_> = capture
        .business_projections
        .iter()
        .filter(|p| p.projection_type == SnapshotProjectionType::Task)
        .collect();
    let expected = tasks(&f, &run_a.id);
    assert_eq!(captured.len(), expected.len());
    let activity = activity(&f, &run_a.id);
    for entry in &captured {
        assert_eq!(entry.organization_id, "org-a");
        assert_eq!(entry.run_id.as_deref(), Some(run_a.id.as_str()));
        let state = entry.state.as_ref().unwrap();
        assert_eq!(state["status"], "completed");
        assert_eq!(state["currentState"]["missionId"], "mission-org-a");
        let last_change = activity
            .iter()
            .filter(|(_, a)| a.task_id == entry.id)
            .map(|(seq, _)| *seq)
            .max()
            .unwrap();
        // The projection change is committed right before its activity.
        assert_eq!(entry.updated_sequence, last_change - 1);
        assert!(entry.updated_sequence <= capture.captured_event_head);
    }
    assert!(
        captured
            .iter()
            .all(|p| expected.iter().any(|t| t.task_id == p.id))
    );
    // Nothing of org-b's run, and nothing of the local run.
    assert!(
        capture
            .business_projections
            .iter()
            .all(|p| p.run_id.as_deref() != Some(run_b.id.as_str())
                && p.run_id.as_deref() != Some(local.id.as_str()))
    );

    // The same inventory once the store is opened again.
    drop(store);
    let store = Store::open(&f.database).unwrap();
    let again = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", 0))
        .unwrap();
    assert_eq!(again.business_projections, capture.business_projections);
    assert_eq!(again.captured_event_head, capture.captured_event_head);
}
