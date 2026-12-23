//! JSON-RPC 2.0 envelope, error codes, method names and their parameters.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    BusEndpoint, Event, NodeAlertState, NodeState, PermissionRequest, Run, Session, StepAttempt,
};

pub const VERSION: &str = "2.0";

/// Method names. Each line of the socket carries one request, response or
/// notification.
pub mod method {
    pub const PROJECTS_REGISTER: &str = "projects.register";
    pub const PROJECTS_LIST: &str = "projects.list";
    /// What a run of a project would do, before starting one
    /// ([`super::DescribeProject`], [`super::ProjectPlan`]).
    pub const PROJECTS_DESCRIBE: &str = "projects.describe";
    pub const RUNS_START: &str = "runs.start";
    /// The built-in harnesses and whether each is installed
    /// ([`super::HarnessInfo`]).
    pub const HARNESSES_LIST: &str = "harnesses.list";
    /// Persist a complete harness inventory observed by the trusted gateway.
    pub const HARNESS_INVENTORY_REPLACE: &str = "harnesses.inventory_replace";
    /// Record safe, organization-scoped lifecycle state for a Command request.
    pub const COMMAND_PROJECTION_UPDATE: &str = "commands.projection_update";
    /// A gateway process starting: commands a previous one left executing
    /// become interrupted ([`super::InterruptUnfinishedCommands`]).
    pub const COMMANDS_INTERRUPT_UNFINISHED: &str = "commands.interrupt_unfinished";
    /// One chunk of an artifact revision, for the gateway's `artifact.get`
    /// ([`super::ReadArtifactChunk`], [`super::ArtifactChunk`]).
    pub const ARTIFACTS_READ_CHUNK: &str = "artifacts.read_chunk";
    /// Persist the local node's complete operational state.
    pub const NODE_STATE_REPLACE: &str = "nodes.state_replace";
    /// Persist a complete alert inventory observed by the trusted local producer.
    pub const NODE_ALERT_INVENTORY_REPLACE: &str = "nodes.alert_inventory_replace";
    /// The harness limits in force ([`crate::HarnessLimit`]).
    pub const LIMITS_LIST: &str = "limits.list";
    /// The tool catalog: the machine's, the user's and, with a project, its
    /// own ([`super::ListTools`], [`super::ToolsListing`]).
    pub const TOOLS_LIST: &str = "tools.list";
    /// The human says a limit no longer holds ([`super::ClearLimit`]).
    pub const LIMITS_CLEAR: &str = "limits.clear";
    /// One short prompt to a harness, to see that it answers
    /// ([`super::TestHarness`], [`super::HarnessTest`]).
    pub const HARNESSES_TEST: &str = "harnesses.test";
    /// The user's agent preferences ([`super::AgentPrefs`]).
    pub const PREFERENCES_GET: &str = "preferences.get";
    /// Replaces the user's agent preferences ([`super::AgentPrefs`]).
    pub const PREFERENCES_SET: &str = "preferences.set";
    pub const RUNS_LIST: &str = "runs.list";
    pub const RUNS_GET: &str = "runs.get";
    pub const RUNS_CANCEL: &str = "runs.cancel";
    pub const RUNS_EVENTS: &str = "runs.events";
    /// Atomic durable checkpoint source capture; not a wire snapshot endpoint.
    pub const SNAPSHOT_SOURCE_CAPTURE: &str = "snapshots.source_capture";
    /// Atomically persist a materialized checkpoint and its sequence binding.
    pub const SNAPSHOT_MATERIALIZE: &str = "snapshots.materialize";
    /// Read an existing immutable checkpoint binding after a restart.
    pub const SNAPSHOT_BINDING_GET: &str = "snapshots.binding_get";
    /// The pinned pages of a checkpoint and their binding, while pinned.
    pub const SNAPSHOT_GET: &str = "snapshots.get";
    pub const SESSIONS_LIST: &str = "sessions.list";
    pub const SESSIONS_PROMPT: &str = "sessions.prompt";
    pub const REQUESTS_LIST: &str = "requests.list";
    pub const REQUESTS_APPROVE: &str = "requests.approve";
    pub const REQUESTS_DENY: &str = "requests.deny";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const BUS_LIST: &str = "bus.list";
    pub const BUS_POST: &str = "bus.post";
    /// Used by `aux bus-stdio` (the bus bridge), not by the cockpit.
    pub const BUS_HELLO: &str = "bus.hello";
    /// Used by `aux bus-stdio` (the bus bridge), not by the cockpit.
    pub const BUS_CALL: &str = "bus.call";
    pub const TERMINALS_OPEN: &str = "terminals.open";
    pub const TERMINALS_ATTACH: &str = "terminals.attach";
    pub const TERMINALS_WRITE: &str = "terminals.write";
    pub const TERMINALS_RESIZE: &str = "terminals.resize";
    pub const TERMINALS_CLOSE: &str = "terminals.close";
    pub const TERMINALS_LIST: &str = "terminals.list";
    /// A one-off, read-only question for the cockpit's helper, answered by
    /// the user's own harness ([`super::HelperAsk`]).
    pub const HELPER_ASK: &str = "helper.ask";
    /// Read-only mission intake drafting ([`super::IntakeDraft`], agentux ADR 0028 option 1).
    pub const INTAKE_DRAFT: &str = "intake.draft";
    /// Server-to-client notification: output of a terminal this connection
    /// opened or attached, [`super::TerminalOutput`].
    pub const TERMINAL_OUTPUT: &str = "terminal_output";
    /// Server-to-client notification: the terminal's process exited or the
    /// terminal was closed, [`super::TerminalExit`]. The last one for that
    /// terminal.
    pub const TERMINAL_EXIT: &str = "terminal_exit";
    /// Server-to-client notification carrying one [`crate::Event`].
    pub const EVENT: &str = "event";
    /// Server-to-client notification sent once per `events.subscribe`, after
    /// the replayed events and before any live one: [`super::ReplayDone`].
    pub const REPLAY_DONE: &str = "replay_done";
}

/// Error codes. The standard JSON-RPC ones, plus application codes.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// The project, run or request does not exist.
    pub const NOT_FOUND: i64 = -32001;
    /// The object is not in a state that allows the operation, e.g.
    /// approving a request that was already resolved.
    pub const CONFLICT: i64 = -32002;
    /// The project directory or its `agentux.yaml` is unusable.
    pub const INVALID_PROJECT: i64 = -32003;
    /// A bus bridge request with an unknown session token, or the token of a
    /// session that has ended.
    pub const UNAUTHORIZED: i64 = -32004;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    /// Absent for notifications, which get no response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
}

impl Response {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: VERSION.into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, error: Error) -> Self {
        Self {
            jsonrpc: VERSION.into(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Error {
    pub code: i64,
    pub message: String,
}

impl Error {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterProject {
    /// Any directory inside the project's git repository.
    pub path: String,
}

/// Params of `projects.describe`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DescribeProject {
    pub project_id: String,
}

/// What a run of a project would do, resolved as `runs.start` resolves it
/// now: its steps, who plays each role, the checks that gate it, its budget
/// and what its agents may do without asking.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPlan {
    pub project_id: String,
    /// `agentux.yaml`, or `default` when the project has none (the built-in
    /// pipeline with the checks detected in the repository).
    pub source: String,
    pub steps: Vec<PlanStep>,
    /// Role name to the harness (and model) a run would give it.
    pub roles: BTreeMap<String, PlanRole>,
    pub checks: Vec<PlanCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usd: Option<f64>,
    /// Role name to its tool-call categories by access: `allow`, `ask`,
    /// `deny` (ADR 0021).
    pub permissions: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    /// `plan`, `implement`, `gate`, `review`, `pull_request` or `custom`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The run waits for the human's approval after the step.
    pub approve: bool,
    /// A gate's check names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    /// Where a failed gate or a review asking for changes goes back to (a
    /// step index), and how many times at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_to: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_limit: Option<u32>,
    /// A pull request step opens a draft.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRole {
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanCheck {
    pub name: String,
    /// The command, run with `sh -c` in the run's worktree.
    pub run: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRun {
    pub project_id: String,
    /// Defaults to the first line of the prompt, or `Issue #<n>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// Role name to harness id, replacing the pipeline's harness for those
    /// roles in this run. Only roles the pipeline has; the others keep
    /// theirs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, String>,
    /// Role name to the model it uses in this run (`planner: "opus"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    /// The mission run this run belongs to, when Command starts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::RunOrigin>,
}

/// One entry of `harnesses.list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInfo {
    /// The id roles use, e.g. `claude-code`.
    pub id: String,
    /// The vendor program it needs, e.g. `claude`.
    pub command: String,
    /// Whether that program is on the daemon's `PATH`.
    pub installed: bool,
    /// Whether the user signed in to it: from where the CLI keeps its
    /// sign-in, or the API key variables it reads. `None` when that cannot
    /// be told.
    pub signed_in: Option<bool>,
    /// Not expected to work reliably yet.
    pub experimental: bool,
    /// Its limits in force (the whole harness, or some of its models).
    #[serde(default)]
    pub limits: Vec<crate::HarnessLimit>,
    /// What `<command> --version` printed (its first line).
    #[serde(default)]
    pub version: Option<String>,
    /// What its sessions cost, as the harness reported it.
    #[serde(default)]
    pub usage: HarnessUsage,
    /// How much of its plan's usage windows is used, where the harness's
    /// own files tell (Codex).
    #[serde(default)]
    pub quota: Vec<QuotaWindow>,
}

/// Complete installed-harness inventory reported by the local gateway.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInventory {
    pub harnesses: Vec<HarnessInfo>,
}

/// Safe lifecycle states for a request received from the authenticated Command server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandLifecycleStatus {
    Received,
    AwaitingConfirmation,
    Confirmed,
    Denied,
    Executing,
    Completed,
    Failed,
    Interrupted,
    ReconciliationRequired,
}

impl CommandLifecycleStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::AwaitingConfirmation => "awaiting_confirmation",
            Self::Confirmed => "confirmed",
            Self::Denied => "denied",
            Self::Executing => "executing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::ReconciliationRequired => "reconciliation_required",
        }
    }
}

/// Lifecycle update accepted from the trusted node gateway. It deliberately
/// has no field for command parameters, credentials, or arbitrary result data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandProjectionUpdate {
    pub organization_id: String,
    pub command_id: String,
    pub method: String,
    pub status: CommandLifecycleStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Stable Command run ID for the Core-deduplicated `run.start` operation.
    /// Other handlers must not claim operation-level replay safety.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_idempotency_key: Option<String>,
}

/// The most bytes one artifact chunk carries (Protocol ADR 0020).
pub const MAX_ARTIFACT_CHUNK_BYTES: u64 = 256 * 1024;

/// A chunk of an artifact revision that the authenticated gateway asks for
/// on behalf of its organization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadArtifactChunk {
    pub organization_id: String,
    pub artifact_id: String,
    /// The revision: its lowercase SHA-256.
    pub sha256: String,
    pub offset: u64,
    /// 1..=[`MAX_ARTIFACT_CHUNK_BYTES`].
    pub max_bytes: u64,
}

/// One chunk of an artifact revision (AUXP `artifact.get` result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtifactChunk {
    pub artifact_id: String,
    pub sha256: String,
    pub media_type: String,
    /// The whole revision's length.
    pub byte_length: u64,
    pub offset: u64,
    /// The chunk, base64 (standard alphabet, padded).
    pub data_base64: String,
}

/// The organization whose unfinished commands a starting gateway takes over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InterruptUnfinishedCommands {
    pub organization_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeStateReplace {
    pub node: NodeState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeAlertInventory {
    pub alerts: Vec<NodeAlertState>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessUsage {
    /// Since local midnight.
    pub today_usd: f64,
    /// Over the last 7 days.
    pub week_usd: f64,
    /// Sessions started over the last 7 days.
    pub week_sessions: u32,
}

/// One usage window of a harness's plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    /// `5h`, `weekly`, or the window's length in minutes.
    pub label: String,
    pub used_percent: f64,
    /// When the window resets (ms since the epoch), when known.
    pub resets_at: Option<i64>,
    /// When the harness last reported it.
    pub seen_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestHarness {
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Result of `harnesses.test`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessTest {
    pub harness: String,
    /// It answered.
    pub ok: bool,
    /// Its answer, or why there was none.
    pub detail: String,
    pub seconds: f64,
    /// The usage limit it reported, now in force.
    pub limit: Option<crate::HarnessLimit>,
}

/// The user's agent preferences, in `~/.config/agentux/agents.yaml`. They
/// apply to every project; a project's `agentux.yaml` comes first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentPrefs {
    /// Harness ids, most preferred first: the order automatic picks and
    /// fallbacks try them in. Harnesses left out come after, in the built-in
    /// order.
    #[serde(default)]
    pub order: Vec<String>,
    /// Role name to its harness and model, for projects without an
    /// `agentux.yaml`.
    #[serde(default)]
    pub roles: BTreeMap<String, RolePref>,
    /// Harnesses that take a role while its own is at a limit, for roles
    /// with no `fallback` of their own. Unset: every harness the user can
    /// use, in `order`.
    #[serde(default)]
    pub fallback: Option<Vec<String>>,
    /// Minutes without a sign of life before a turn is given up on.
    #[serde(default, alias = "idle_minutes")]
    pub idle_minutes: Option<u64>,
    /// The same while a tool call runs.
    #[serde(default, alias = "tool_minutes")]
    pub tool_minutes: Option<u64>,
    /// Desktop notifications for limits, agents taking over and runs that
    /// wait or go on.
    #[serde(default = "yes")]
    pub notifications: bool,
}

fn yes() -> bool {
    true
}

impl Default for AgentPrefs {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            roles: BTreeMap::new(),
            fallback: None,
            idle_minutes: None,
            tool_minutes: None,
            notifications: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RolePref {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTools {
    /// Also the project's `tools` in its `agentux.yaml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// The merged tool catalog, without any value of a secret or a plain
/// variable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsListing {
    pub mcp: Vec<ToolInfo>,
    /// The catalog's instructions (names, never needed to show their text).
    #[serde(default)]
    pub instructions: Vec<InstructionInfo>,
    /// The catalog's skills (ADR 0026).
    #[serde(default)]
    pub skills: Vec<SkillInfo>,
    /// Catalog files that could not be used, and why.
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub name: String,
    /// The catalog it comes from: `machine`, `user` or `project`.
    pub source: String,
    /// A started server's command and arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// An HTTP server's URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The harnesses it is for; `None`: every harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<Vec<String>>,
    /// Its environment variables' and headers' names.
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub headers: Vec<String>,
    /// The secrets it needs and whether each is set; sessions go without it
    /// while one isn't.
    #[serde(default)]
    pub secrets: Vec<ToolSecret>,
    /// A user or project entry of the same name is left out.
    #[serde(default)]
    pub locked: bool,
}

/// One instruction of the tool catalog.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionInfo {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<Vec<String>>,
    /// The text's length in characters.
    pub chars: usize,
    /// A user or project entry of the same name is left out.
    #[serde(default)]
    pub locked: bool,
}

/// One skill of the tool catalog.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillInfo {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<Vec<String>>,
    /// `path` or `git`.
    pub origin: String,
    /// The pinned commit of a `git` skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default)]
    pub locked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSecret {
    pub name: String,
    pub set: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearLimit {
    pub harness: String,
    /// Only this model's limit; `None`: every limit of the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRuns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRef {
    pub run_id: String,
}

/// Result of `runs.get`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDetail {
    pub run: Run,
    /// Oldest first.
    pub attempts: Vec<StepAttempt>,
    pub requests: Vec<PermissionRequest>,
    /// Oldest first.
    #[serde(default)]
    pub sessions: Vec<Session>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessions {
    /// Only the sessions of this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRequests {
    /// `true` returns only pending requests (the approvals inbox).
    #[serde(default)]
    pub pending: bool,
}

/// Parameters for an atomic, read-only checkpoint source capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSourceCapture {
    pub organization_id: String,
    pub node_id: String,
}

/// Immutable checkpoint payload and the matching Core/gateway sequence boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMaterialization {
    pub organization_id: String,
    pub node_id: String,
    pub checkpoint_id: String,
    pub snapshot_id: String,
    pub captured_event_head: i64,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    pub high_water_sequence: i64,
    pub payload: Value,
}

/// Immutable binding from a captured Core event head to the gateway sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotBinding {
    pub organization_id: String,
    pub node_id: String,
    pub checkpoint_id: String,
    pub snapshot_id: String,
    pub captured_event_head: i64,
    pub high_water_sequence: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotBindingRef {
    pub organization_id: String,
    pub node_id: String,
    pub checkpoint_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resolve {
    pub request_id: String,
    /// Optional note recorded with the decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscribe {
    /// Only events of this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Replay persisted events with `seq > since` before live ones. Omit to
    /// receive only new events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListBus {
    pub run_id: String,
}

/// Result of `events.subscribe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscribed {
    /// `seq` of the newest event at subscription time.
    pub seq: i64,
}

/// Params of `replay_done`: the subscriber has every event of its stream with
/// `seq <= seq`; what follows is live.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayDone {
    pub seq: i64,
}

/// Params of `runs.events`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEventsParams {
    pub run_id: String,
    /// Only events with `seq > since_seq` (default 0: from the start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<i64>,
    /// At most this many events (default [`RUN_EVENTS_DEFAULT_LIMIT`], at
    /// most [`RUN_EVENTS_MAX_LIMIT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

pub const RUN_EVENTS_DEFAULT_LIMIT: u32 = 1000;
pub const RUN_EVENTS_MAX_LIMIT: u32 = 10_000;

/// Result of `runs.events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEvents {
    /// Oldest first.
    pub events: Vec<Event>,
    /// More events of the run follow: ask again with `sinceSeq` set to the
    /// last event's `seq`.
    pub more: bool,
    /// The newest `seq` in the whole log when this page was read. Once `more`
    /// is false, `events.subscribe { runId, since: headSeq }` continues
    /// without a gap or duplicate.
    pub head_seq: i64,
}

/// Params of `sessions.prompt`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptSession {
    pub session_id: String,
    pub text: String,
    /// Stop the turn in progress and continue from `text` instead of
    /// waiting for the turn to end.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupt: bool,
}

/// Result of `sessions.prompt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompted {
    pub session: Session,
    /// The session was in a turn: the message waits for that turn (and any
    /// queued before it) to end.
    pub queued: bool,
    /// The turn in progress was interrupted for the message: the agent
    /// continues from it, in the same session and step.
    #[serde(default)]
    pub interrupted: bool,
}

/// Params of `bus.post`: a message from the human on a run's bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BusPost {
    pub run_id: String,
    /// `session`, `role` or `run`. Required unless `in_reply_to` is set
    /// (then it defaults to the sender of that message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<BusEndpoint>,
    pub body: String,
    /// One line; becomes the message's first line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// The bus message id being answered (`BusMessage.messageId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<u64>,
}

/// Params of `helper.ask`: one question for the cockpit's helper (the
/// penguin), answered by a fresh session of `harness` that may not use any
/// tool. See `docs/api.md`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperAsk {
    /// The harness that answers (`claude-code`, `codex`, ...).
    pub harness: String,
    /// The model to select, when the harness offers a choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub question: String,
    /// Reference material from the client: AgentUX documentation excerpts
    /// and a summary of what the user is looking at. Cut at
    /// [`HELPER_MAX_CONTEXT`] bytes.
    #[serde(default)]
    pub context: String,
}

/// Longest `question` `helper.ask` takes, in characters.
pub const HELPER_MAX_QUESTION: usize = 2000;
/// `context` beyond this many bytes is dropped.
pub const HELPER_MAX_CONTEXT: usize = 48 * 1024;

/// Result of `helper.ask`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperAnswer {
    /// The harness that answered.
    pub harness: String,
    pub answer: String,
}

/// One startable mission passed to `intake.draft`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntakeDraftMission {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub success_criteria: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_harnesses: Vec<String>,
}

/// Params of `intake.draft`: draft a guided mission intake proposal, read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntakeDraft {
    pub goal: String,
    pub missions: Vec<IntakeDraftMission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
}

/// Suggested guided intake form fields returned by `intake.draft`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntakeDraftProposal {
    pub mission_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repository: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
}

/// Result of `intake.draft`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntakeDraftResult {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<IntakeDraftProposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Result of `bus.post`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BusPosted {
    pub message_id: u64,
    pub exchange: u64,
    pub turn: u32,
    /// Session ids whose mailbox received it.
    pub delivered_to: Vec<String>,
    /// No session plays the target role: the message waits, and a session
    /// is started for the role.
    pub queued_for_role: Option<String>,
}

/// What a terminal runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalCommand {
    /// The session's harness in its own interactive TUI, resuming the same
    /// vendor session. Falls back to `shell` when that is not possible.
    #[serde(rename = "harness-tui", alias = "harness_tui")]
    HarnessTui,
    /// The user's shell (`$SHELL`, else `/bin/sh`) in the run's worktree.
    #[serde(rename = "shell")]
    Shell,
}

impl TerminalCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HarnessTui => "harness-tui",
            Self::Shell => "shell",
        }
    }
}

impl fmt::Display for TerminalCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Params of `terminals.open`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenTerminal {
    /// The session to open (its run's worktree is the working directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The run whose worktree a `shell` opens in (implied by `sessionId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Default: `harness-tui` with a `sessionId`, `shell` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<TerminalCommand>,
    pub cols: u16,
    pub rows: u16,
}

/// A terminal: a process on a pseudo-terminal managed by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Terminal {
    pub terminal_id: String,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    /// What runs: `harness-tui` only when the harness's TUI was launched,
    /// `shell` otherwise (including a fallback).
    pub command: TerminalCommand,
    /// Why a `harness-tui` request got a shell instead; `null` otherwise.
    pub fallback: Option<String>,
    /// The program and its arguments (empty while `waiting`).
    pub argv: Vec<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub state: TerminalState,
    /// Set once `exited`: the exit code, `null` if killed by a signal.
    pub exit_code: Option<i32>,
    pub created_at: i64,
}

/// `waiting`: a `harness-tui` terminal waits for the session's ACP turn in
/// progress to end before the TUI starts; `running`; `exited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    Waiting,
    Running,
    Exited,
}

/// Params of `terminals.attach`, `terminals.close`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRef {
    pub terminal_id: String,
}

/// Params of `terminals.write`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteTerminal {
    pub terminal_id: String,
    /// Bytes for the terminal's input, base64 (standard alphabet, padded).
    pub data: String,
}

/// Params of `terminals.resize`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResizeTerminal {
    pub terminal_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Params of `terminals.list`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTerminals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Params of the `terminal_output` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOutput {
    pub terminal_id: String,
    /// Bytes the terminal wrote, base64 (standard alphabet, padded).
    pub data: String,
}

/// Params of the `terminal_exit` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalExit {
    pub terminal_id: String,
    /// The exit code; `null` if the process was killed by a signal (e.g.
    /// `terminals.close`).
    pub code: Option<i32>,
}
