//! The seam between the run state machine and whatever does the work of a
//! step that needs an agent (or a forge). The daemon uses
//! [`AcpExecutor`](crate::AcpExecutor) by default; tests and `--fake-agents`
//! use [`FakeExecutor`].

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentux_api::{PullRequest, SessionEvent, SessionState, StepKind, ToolKind};
use agentux_harness::McpServer;

use crate::run_git::RunGit;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Everything an agent step needs to know.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentTask {
    pub run_id: String,
    pub title: String,
    pub step_index: usize,
    pub step: StepKind,
    pub role: String,
    pub harness: String,
    pub model: Option<String>,
    /// What the human asked for.
    pub prompt: Option<String>,
    pub issue: Option<u64>,
    /// The prompt of a `custom` step.
    pub instructions: Option<String>,
    /// Output of the most recent successful plan step.
    pub plan: Option<String>,
    /// Failure output of a gate, or a reviewer's comments, that sent the run
    /// back to this step.
    pub feedback: Option<String>,
    /// The step that produced `feedback` (`gate` or `review`).
    pub feedback_from: Option<StepKind>,
    pub worktree: PathBuf,
    pub branch: Option<String>,
    /// The commit the run's branch started from.
    pub base_commit: Option<String>,
    /// 1 for the first execution of this step in the run, counting retries
    /// after a restart.
    pub attempt: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    Done {
        summary: String,
    },
    /// Only meaningful for review steps.
    ChangesRequested {
        comments: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestTask {
    pub run_id: String,
    pub title: String,
    pub branch: String,
    pub git: RunGit,
    pub draft: bool,
    pub prompt: Option<String>,
    pub issue: Option<u64>,
    /// Output of the most recent successful plan step.
    pub plan: Option<String>,
    /// The approving review's summary.
    pub review: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PullRequestOutcome {
    Opened(PullRequest),
    /// No pull request could be opened for a reason that is not an error
    /// (no GitHub remote, `gh` missing or logged out). The branch is kept.
    Skipped(String),
}

/// A session the daemon recorded, and how to start it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenedSession {
    /// The daemon's id of the session.
    pub id: String,
    /// MCP servers to attach in `session/new`: the `agentux` bus.
    pub mcp_servers: Vec<McpServer>,
    /// Prepended to the session's first prompt: who it is and how to use the
    /// bus (`agentux_bus::session_prompt`).
    pub system_prompt: Option<String>,
    /// The sandbox the session runs in, if its run asks for one (ADRs 0023
    /// and 0024).
    pub sandbox: Option<crate::sandbox::Profile>,
    /// More workspace roots for `session/new`: the session's skills
    /// directory (ADR 0026).
    pub additional_directories: Vec<std::path::PathBuf>,
    /// `_meta` for `session/new`: Claude Code's `agentux` skills plugin.
    pub meta: Option<serde_json::Map<String, serde_json::Value>>,
    /// Variables to start the harness with: OpenCode's skills
    /// configuration.
    pub env: Vec<(String, String)>,
}

/// A wake from the agent bus: prompt a session so it reads its new mail, or
/// start one for a role that has none.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeTask {
    pub run_id: String,
    pub role: String,
    pub harness: String,
    pub model: Option<String>,
    pub worktree: PathBuf,
    /// The session to prompt; `None` means the role's live session, started
    /// if it has none.
    pub session_id: Option<String>,
    pub prompt: String,
    /// The human typed `prompt` (`sessions.prompt`): it is already recorded
    /// as a `human` message, and a session that ended meanwhile is an error
    /// rather than mail gone with it.
    pub human: bool,
}

/// A one-off question for the cockpit's helper (`helper.ask`): one turn in a
/// fresh session that belongs to no run, gets no MCP server and may not use
/// any tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperTask {
    pub harness: String,
    pub model: Option<String>,
    /// The question as the human typed it.
    pub question: String,
    /// The whole prompt: the helper's rules, the client's context and the
    /// question ([`crate::helper::helper_prompt`]).
    pub prompt: String,
}

/// What the daemon offers an executor while one agent step runs: recording
/// sessions and what happens in them, and asking the human.
pub trait StepHost: Send + Sync {
    /// Records a new session for the step's role (it joins the run's bus)
    /// and returns how to start it.
    fn open_session(&self, harness: &str, model: Option<&str>) -> Result<OpenedSession, String>;

    fn session_state(&self, session_id: &str, state: SessionState);

    fn session_event(&self, session_id: &str, event: SessionEvent);

    /// Records the harness's own id of a session (the ACP session id).
    fn session_vendor_id(&self, _session_id: &str, _vendor_session_id: &str) {}

    /// Asks whether the agent playing `role` may run a tool call of `kind`.
    /// The project's permission policy (ADR 0021) may answer at once;
    /// otherwise the human does. Resolves to `true` when allowed. Dropping
    /// the future withdraws the question.
    fn ask_permission(
        &self,
        session_id: &str,
        role: &str,
        kind: Option<ToolKind>,
        title: String,
        detail: String,
    ) -> BoxFuture<'static, bool>;
}

/// A host that records nothing and denies every permission, for executors
/// called outside the engine.
pub struct NoHost;

impl StepHost for NoHost {
    fn open_session(&self, harness: &str, _: Option<&str>) -> Result<OpenedSession, String> {
        Ok(OpenedSession {
            id: format!("{harness}-session"),
            ..OpenedSession::default()
        })
    }

    fn session_state(&self, _: &str, _: SessionState) {}

    fn session_event(&self, _: &str, _: SessionEvent) {}

    fn ask_permission(
        &self,
        _: &str,
        _: &str,
        _: Option<ToolKind>,
        _: String,
        _: String,
    ) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
}

/// Executes the steps that are not plain commands. Implementations must be
/// safe to call again for the same step after a crash: a daemon that stops
/// mid-step runs the step again on restart (ADR 0003). For pull requests that
/// means reusing an existing one for the branch.
pub trait StepExecutor: Send + Sync + 'static {
    fn run_agent<'a>(
        &'a self,
        task: &'a AgentTask,
        host: Arc<dyn StepHost>,
    ) -> BoxFuture<'a, Result<AgentOutcome, String>>;

    fn open_pull_request<'a>(
        &'a self,
        task: &'a PullRequestTask,
    ) -> BoxFuture<'a, Result<PullRequestOutcome, String>>;

    /// Prompts a session for the agent bus (see [`WakeTask`]). A wake for a
    /// session that is in the middle of a turn waits for the turn to end.
    /// Executors without sessions ignore wakes.
    fn wake<'a>(
        &'a self,
        _task: &'a WakeTask,
        _host: Arc<dyn StepHost>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Interrupts the turn in progress in a session for the human's `text`
    /// (`sessions.prompt` with `interrupt`): the turn is cancelled and the
    /// agent continues from `text` in the same session, as the same turn of
    /// its step. `false` when the session is not in a turn this executor can
    /// redirect; the caller then queues the message instead.
    fn interrupt(&self, _run_id: &str, _session_id: &str, _text: &str) -> bool {
        false
    }

    /// The run finished or was cancelled: stop whatever is kept for it, such
    /// as harness sessions.
    fn release<'a>(&'a self, _run_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Hands a live session over to its harness's own TUI (terminal mode):
    /// waits for the turn in progress, if any, then stops driving the
    /// session, so the TUI can resume it by its vendor id. Until
    /// [`StepExecutor::give_back`], turns for the session (steps, wakes, the
    /// human's messages) wait. An error means the session cannot be handed
    /// over (the caller falls back to a plain shell).
    fn take_over<'a>(
        &'a self,
        _run_id: &'a str,
        _session_id: &'a str,
        _host: Arc<dyn StepHost>,
    ) -> BoxFuture<'a, Result<HeldSession, String>> {
        Box::pin(async { Err("these agents cannot be opened in their own TUI".into()) })
    }

    /// Answers a helper question ([`HelperTask`]) with the agent's reply.
    /// Executors without harness sessions cannot.
    fn ask_helper<'a>(&'a self, _task: &'a HelperTask) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("these agents cannot answer helper questions".into()) })
    }

    /// Takes back a session handed over by [`StepExecutor::take_over`]:
    /// reopens it over ACP (with everything the TUI added to it) and lets
    /// the waiting turns run.
    fn give_back<'a>(&'a self, _held: HeldSession, _host: Arc<dyn StepHost>) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// A session handed over to its TUI by [`StepExecutor::take_over`].
pub struct HeldSession {
    /// The harness's own id of the session, which its TUI resumes.
    pub vendor_session_id: String,
    /// The executor's hold on the session; hand it back to
    /// [`StepExecutor::give_back`].
    pub hold: Box<dyn std::any::Any + Send>,
}

impl std::fmt::Debug for HeldSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldSession")
            .field("vendor_session_id", &self.vendor_session_id)
            .finish_non_exhaustive()
    }
}

type Script = Box<dyn Fn(&AgentTask) -> Result<AgentOutcome, String> + Send + Sync>;
type HelperScript = Box<dyn Fn(&HelperTask) -> Result<String, String> + Send + Sync>;

/// A scripted stand-in for agents. Every call is recorded. By default every
/// agent step succeeds, reviews approve, and pull requests get a fake URL.
pub struct FakeExecutor {
    script: Script,
    helper_script: Option<HelperScript>,
    delay: Duration,
    calls: Mutex<Vec<AgentTask>>,
    pull_requests: Mutex<Vec<PullRequestTask>>,
    helper_calls: Mutex<Vec<HelperTask>>,
}

impl Default for FakeExecutor {
    fn default() -> Self {
        Self::new(|task| {
            Ok(AgentOutcome::Done {
                summary: format!("fake {} by {} done", task.step, task.role),
            })
        })
    }
}

impl FakeExecutor {
    /// The stand-in `--fake-agents` uses (the live session's demo): every
    /// step succeeds like [`FakeExecutor::default`], but the agents answer in
    /// plain sentences about the run, as on screenshots and in the demo,
    /// instead of `fake plan by planner done`.
    pub fn demo() -> Self {
        Self::new(|task| {
            let what = task.title.trim().trim_end_matches('.');
            let summary = match task.step {
                StepKind::Plan => format!(
                    "Plan for \u{201c}{what}\u{201d}:\n\
                     1. Read the code and the tests it touches.\n\
                     2. Make the change in small steps.\n\
                     3. Add a test that fails without it.\n\
                     4. Run the checks and open a pull request."
                ),
                StepKind::Implement if task.feedback.is_some() => {
                    "Addressed the feedback and ran the tests again.".to_string()
                }
                StepKind::Implement => format!("Done: {what}, with a test that covers it."),
                StepKind::Review => {
                    "Approved: the change is small, tested and matches the plan.".to_string()
                }
                _ => format!("Finished the {} step.", task.step),
            };
            Ok(AgentOutcome::Done { summary })
        })
    }

    pub fn new(
        script: impl Fn(&AgentTask) -> Result<AgentOutcome, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            script: Box::new(script),
            helper_script: None,
            delay: Duration::ZERO,
            calls: Mutex::new(Vec::new()),
            pull_requests: Mutex::new(Vec::new()),
            helper_calls: Mutex::new(Vec::new()),
        }
    }

    /// Scripts replies to read-only helper calls (`helper.ask`, `intake.draft`).
    pub fn with_helper_script(
        mut self,
        script: impl Fn(&HelperTask) -> Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        self.helper_script = Some(Box::new(script));
        self
    }

    /// Waits this long before answering each call, to stand in for an agent
    /// that takes time (and to give tests a window to interrupt it).
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Agent calls so far, in order.
    pub fn calls(&self) -> Vec<AgentTask> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Helper questions so far, in order.
    pub fn helper_calls(&self) -> Vec<HelperTask> {
        self.helper_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn pull_requests(&self) -> Vec<PullRequestTask> {
        self.pull_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl StepExecutor for FakeExecutor {
    fn run_agent<'a>(
        &'a self,
        task: &'a AgentTask,
        _host: Arc<dyn StepHost>,
    ) -> BoxFuture<'a, Result<AgentOutcome, String>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(task.clone());
            (self.script)(task)
        })
    }

    fn open_pull_request<'a>(
        &'a self,
        task: &'a PullRequestTask,
    ) -> BoxFuture<'a, Result<PullRequestOutcome, String>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            let mut prs = self.pull_requests.lock().unwrap_or_else(|e| e.into_inner());
            // Idempotent like a real forge client: one PR per branch.
            let number = match prs.iter().position(|p| p.branch == task.branch) {
                Some(i) => i + 1,
                None => {
                    prs.push(task.clone());
                    prs.len()
                }
            };
            Ok(PullRequestOutcome::Opened(PullRequest {
                number: number as u64,
                url: format!("https://forge.invalid/pulls/{number}"),
            }))
        })
    }

    /// A scripted answer that says no real agent answered, so the cockpit's
    /// helper can be tried on a demo daemon (`--fake-agents`).
    fn ask_helper<'a>(&'a self, task: &'a HelperTask) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            self.helper_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(task.clone());
            if let Some(script) = &self.helper_script {
                return script(task);
            }
            Ok(format!(
                "(fake agent) This agentuxd runs with --fake-agents, so no real agent answered. With a signed-in {} the answer to \"{}\" would be here.",
                task.harness,
                task.question.trim()
            ))
        })
    }
}
