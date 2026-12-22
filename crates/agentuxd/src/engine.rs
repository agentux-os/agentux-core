//! The run state machine (ADR 0003).
//!
//! Each active run is driven by one tokio task that loops: read the run's
//! committed state, do the side effect that state calls for (create the
//! worktree, call an agent, run checks, open the pull request), then commit
//! the next state. Every step attempt is recorded as `running` before its side
//! effect starts, and its outcome and the transition are committed together
//! afterwards, so after a crash the daemon finds the run exactly where its
//! last commit left it and runs the interrupted step again. Steps are
//! therefore required to be idempotent (see [`StepExecutor`]).
//!
//! While an agent step runs, the executor reports sessions and their events
//! through a [`StepHost`] the engine hands it, and asks it before tool calls.
//! Such a permission request pauses the run (`waiting`) without leaving the
//! step: the agent waits for the answer. After implement and custom steps the
//! daemon commits whatever changed in the worktree.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::{fmt, fs, io};

use agentux_api::rpc::{
    AgentPrefs, ClearLimit, HarnessInfo, HarnessTest, HarnessUsage, StartRun, TestHarness,
};
use agentux_api::{
    AttemptStatus, CheckResult, CheckStatus, EventBody, HarnessLimit, PermissionRequest, Project,
    RequestKind, RequestStatus, Run, RunStatus, Session, SessionEvent, SessionState, StepAttempt,
    StepKind, ToolKind,
};
use agentux_config::{
    Access, Config, DEVCONTAINER_FILES, FILE_NAME, IsolationMode, Loop, Permissions, Role, Step,
};
use agentux_store::{NewRequest, Phase, RunRecord, Store, Table, Tx, now_ms};
use agentux_worktree::Worktrees;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::bus::{BusLink, Hub};
use crate::checks::{self, CheckCommand, Container, Outcome};
use crate::executor::{
    AgentOutcome, AgentTask, BoxFuture, OpenedSession, PullRequestOutcome, PullRequestTask,
    StepExecutor, StepHost,
};
use crate::limits;
use crate::notify::Notifier;
use crate::run_git::RunGit;
use crate::terminal::Terminals;
use crate::{prefs, quota};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    NotFound(String),
    /// The object is not in a state that allows the operation.
    Conflict(String),
    InvalidProject(String),
    InvalidParams(String),
    /// A bus bridge request with an unknown or expired session token.
    Unauthorized(String),
    Internal(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(m)
            | Self::Conflict(m)
            | Self::InvalidProject(m)
            | Self::InvalidParams(m)
            | Self::Unauthorized(m)
            | Self::Internal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

impl From<agentux_store::Error> for Error {
    fn from(e: agentux_store::Error) -> Self {
        Self::Internal(e.to_string())
    }
}

type Result<T, E = Error> = std::result::Result<T, E>;

/// Engine behavior chosen when the daemon starts.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// Allow every tool call agents ask about, without asking the human.
    /// Dangerous: agents can then run any command in the worktree.
    pub auto_approve_permissions: bool,
    /// How sessions reach the agent bus. `None`: sessions still join their
    /// run's bus (wakes work), but get no `agentux` MCP server.
    pub bus: Option<BusLink>,
    /// How a harness's TUI resumes a session (`terminals.open`).
    pub tui: TuiCommands,
    /// What the daemon knows of each built-in harness (`harnesses.list`,
    /// and the roles of the built-in pipeline).
    pub harnesses: HarnessProbe,
    /// The user's agent preferences file; `None`: the defaults, and
    /// `preferences.set` refused.
    pub prefs: Option<PathBuf>,
    /// Desktop notifications.
    pub notifier: Notifier,
}

/// Whether the built-in harness with this id is installed, and whether the
/// user signed in to it (`None`: cannot tell). The default asks
/// [`agentux_harness::HarnessSpec`]; tests plug in their own.
#[derive(Clone)]
pub struct HarnessProbe(Arc<ProbeFn>);

type ProbeFn = dyn Fn(&str) -> (bool, Option<bool>) + Send + Sync;

impl HarnessProbe {
    pub fn new(f: impl Fn(&str) -> (bool, Option<bool>) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// `(installed, signed in)`.
    pub fn state(&self, harness: &str) -> (bool, Option<bool>) {
        (self.0)(harness)
    }

    /// Installed, and not known to be signed out: what a run can use.
    pub fn usable(&self, harness: &str) -> bool {
        let (installed, signed_in) = self.state(harness);
        installed && signed_in != Some(false)
    }
}

impl Default for HarnessProbe {
    fn default() -> Self {
        Self::new(
            |harness| match agentux_harness::HarnessSpec::find(harness) {
                Some(spec) => {
                    // A key in the secret service is a sign-in too.
                    let signed_in = match spec.signed_in() {
                        Some(true) => Some(true),
                        _ if crate::secrets::has_key(harness) => Some(true),
                        other => other,
                    };
                    (spec.installed(), signed_in)
                }
                None => (false, None),
            },
        )
    }
}

impl fmt::Debug for HarnessProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HarnessProbe(..)")
    }
}

/// The command line that opens a harness's own TUI on an existing session:
/// `(harness id, vendor session id) -> program and arguments`, or `None`
/// when the harness cannot do that. The default is
/// [`agentux_harness::HarnessSpec::tui_resume`]; tests plug in their own.
#[derive(Clone)]
pub struct TuiCommands(Arc<TuiFn>);

type TuiFn = dyn Fn(&str, &str) -> Option<Vec<String>> + Send + Sync;

impl TuiCommands {
    pub fn new(f: impl Fn(&str, &str) -> Option<Vec<String>> + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn resume(&self, harness: &str, vendor_session_id: &str) -> Option<Vec<String>> {
        (self.0)(harness, vendor_session_id)
    }
}

impl Default for TuiCommands {
    fn default() -> Self {
        Self::new(|harness, id| agentux_harness::HarnessSpec::find(harness)?.tui_resume(id))
    }
}

impl fmt::Debug for TuiCommands {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TuiCommands(..)")
    }
}

/// Owns the store, the executor and one driver task per active run. Cheap to
/// clone.
#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) store: Store,
    artifact_store: Mutex<Option<agentux_store::artifact_store::ContentStore>>,
    pub(crate) executor: Arc<dyn StepExecutor>,
    pub(crate) settings: Settings,
    /// Driver task per run. A run has at most one.
    tasks: Mutex<HashMap<String, JoinHandle<()>>>,
    /// Agents waiting for the answer to a permission request, by request id.
    waiters: Mutex<HashMap<String, oneshot::Sender<bool>>>,
    /// The agent buses of active runs.
    pub(crate) hub: Hub,
    /// Terminals (`terminals.*`).
    pub(crate) terminals: Terminals,
}

impl Engine {
    pub fn new(store: Store, executor: Arc<dyn StepExecutor>) -> Self {
        Self::with_settings(store, executor, Settings::default())
    }

    pub fn with_settings(
        store: Store,
        executor: Arc<dyn StepExecutor>,
        settings: Settings,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                artifact_store: Mutex::new(None),
                executor,
                settings,
                tasks: Mutex::new(HashMap::new()),
                waiters: Mutex::new(HashMap::new()),
                hub: Hub::default(),
                terminals: Terminals::default(),
            }),
        }
    }

    pub(crate) fn from_inner(inner: Arc<Inner>) -> Self {
        Self { inner }
    }

    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    /// Configure Core's private content-addressed store. The daemon calls
    /// this once at startup; publication remains an in-process API so remote
    /// callers cannot select filesystem paths or content digests.
    pub fn with_artifact_store(
        self,
        artifacts: agentux_store::artifact_store::ContentStore,
    ) -> Self {
        *self
            .inner
            .artifact_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(artifacts);
        self
    }

    /// The daemon's startup check of the content store, before runs resume:
    /// it cleans up what a crash left and records every live revision whose
    /// bytes are missing or corrupt, which keeps the artifact inventory
    /// unavailable. Returns what was cleaned up and the damaged revisions.
    pub fn check_artifact_content(
        &self,
    ) -> Result<(
        agentux_store::artifact_store::Recovery,
        Vec<(String, String)>,
    )> {
        let Some(content) = self
            .inner
            .artifact_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        else {
            return Ok(Default::default());
        };
        let (referenced, live) = self.inner.store.read(|tx| {
            Ok::<_, agentux_store::Error>((
                tx.referenced_artifact_revisions()?,
                tx.live_artifact_revisions()?,
            ))
        })?;
        let recovery = content
            .recover(&referenced)
            .map_err(|e| Error::Internal(format!("cannot recover the artifact store: {e}")))?;
        let damaged: Vec<(String, String)> = live
            .into_iter()
            .filter_map(|(revision, length)| {
                content
                    .verify(&revision, length)
                    .err()
                    .map(|e| (revision, e.to_string()))
            })
            .collect();
        self.inner
            .store
            .write(|tx| tx.record_artifact_integrity(&damaged))?;
        Ok((recovery, damaged))
    }

    /// One chunk of an artifact revision for the gateway's `artifact.get`
    /// (Protocol ADR 0020): only the organization owning the artifact's run
    /// reads it, only at a revision it published, and only while that
    /// revision is current or retained. An unknown artifact, a wrong digest
    /// and another organization's artifact all answer the same not found.
    pub fn read_artifact_chunk(
        &self,
        request: &agentux_api::rpc::ReadArtifactChunk,
    ) -> Result<agentux_api::rpc::ArtifactChunk> {
        if request.max_bytes == 0 || request.max_bytes > agentux_api::rpc::MAX_ARTIFACT_CHUNK_BYTES
        {
            return Err(Error::InvalidParams(format!(
                "maxBytes must be 1..={}",
                agentux_api::rpc::MAX_ARTIFACT_CHUNK_BYTES
            )));
        }
        let access = self.inner.store.read(|tx| {
            tx.artifact_revision_access(
                &request.organization_id,
                &request.artifact_id,
                &request.sha256,
                now_ms(),
            )
        })?;
        let Some((media_type, byte_length, readable)) = access else {
            return Err(Error::NotFound(
                "the artifact revision is not available".into(),
            ));
        };
        if !readable {
            return Err(Error::Conflict(
                "the artifact revision is gone: its retention ended".into(),
            ));
        }
        // An empty revision is one empty chunk at offset zero; any other
        // chunk makes progress.
        if (byte_length == 0 && request.offset != 0)
            || (byte_length > 0 && request.offset >= byte_length)
        {
            return Err(Error::InvalidParams(
                "offset is outside the artifact revision".into(),
            ));
        }
        let content = self
            .inner
            .artifact_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| Error::Internal("artifact storage is not configured".into()))?;
        let bytes = content
            .read_range(
                &request.sha256,
                byte_length,
                request.offset,
                request.max_bytes,
            )
            .map_err(|e| Error::Internal(format!("the artifact content is unreadable: {e}")))?;
        Ok(agentux_api::rpc::ArtifactChunk {
            artifact_id: request.artifact_id.clone(),
            sha256: request.sha256.clone(),
            media_type,
            byte_length,
            offset: request.offset,
            data_base64: agentux_api::encode_bytes(&bytes),
        })
    }

    /// Publish verified bytes from a trusted producer. Content is committed
    /// before its SQLite reference, so a database failure can orphan a blob
    /// but can never expose a projection that points at missing content.
    pub fn publish_artifact(
        &self,
        publication: &agentux_store::artifact::Publication,
        bytes: &[u8],
    ) -> Result<agentux_store::artifact::PublishedArtifact> {
        let content_store = self
            .inner
            .artifact_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| Error::Internal("artifact storage is not configured".into()))?;
        let content = content_store
            .put_verified(bytes)
            .map_err(|error| Error::Internal(format!("cannot store artifact bytes: {error}")))?;
        self.inner
            .store
            .write(|tx| tx.publish_artifact(publication, &content))
            .map_err(Into::into)
    }

    /// Publish an artifact declared by the session-scoped AgentUX MCP tool.
    /// Run, organization and role are resolved from durable Core records; the
    /// producer cannot choose them in its tool arguments.
    pub(crate) fn publish_agent_artifact(
        &self,
        identity: &agentux_bus::SessionIdentity,
        declaration: agentux_bus::PublishArtifact,
    ) -> Result<agentux_store::artifact::PublishedArtifact> {
        declaration.validate().map_err(Error::InvalidParams)?;
        let (record, session) = self.inner.store.read(|tx| {
            let record = tx.run(&identity.run.0)?.ok_or_else(|| {
                agentux_store::Error::Data("artifact run no longer exists".into())
            })?;
            let session = tx.session(&identity.session.0)?.ok_or_else(|| {
                agentux_store::Error::Data("artifact session no longer exists".into())
            })?;
            Ok::<_, agentux_store::Error>((record, session))
        })?;
        if session.run_id != identity.run.0 || session.role != identity.role {
            return Err(Error::Unauthorized(
                "artifact session identity does not match the persisted run role".into(),
            ));
        }
        let origin = record.run.origin.ok_or_else(|| {
            Error::InvalidParams("generic artifacts require a Command-owned run".into())
        })?;
        let publication = agentux_store::artifact::Publication {
            organization_id: origin.organization_id,
            run_id: identity.run.0.clone(),
            session_id: identity.session.0.clone(),
            producer_id: "agentux-bus".into(),
            producer_key: declaration.producer_key,
            publication_id: declaration.publication_id,
            name: declaration.name,
            media_type: declaration.media_type,
        };
        self.publish_artifact(&publication, declaration.content_text.as_bytes())
    }

    /// Remove an artifact using the authenticated run session as its owner.
    pub(crate) fn remove_agent_artifact(
        &self,
        identity: &agentux_bus::SessionIdentity,
        removal: agentux_bus::RemoveArtifact,
    ) -> Result<i64> {
        removal.validate().map_err(Error::InvalidParams)?;
        let (record, session) = self.inner.store.read(|tx| {
            let record = tx.run(&identity.run.0)?.ok_or_else(|| {
                agentux_store::Error::Data("artifact run no longer exists".into())
            })?;
            let session = tx.session(&identity.session.0)?.ok_or_else(|| {
                agentux_store::Error::Data("artifact session no longer exists".into())
            })?;
            Ok::<_, agentux_store::Error>((record, session))
        })?;
        if session.run_id != identity.run.0
            || session.role != identity.role
            || session.state == agentux_api::SessionState::Ended
            || session.ended_at.is_some()
        {
            return Err(Error::Unauthorized(
                "artifact removal requires the active persisted producer session".into(),
            ));
        }
        let origin = record.run.origin.ok_or_else(|| {
            Error::InvalidParams("generic artifacts require a Command-owned run".into())
        })?;
        self.inner
            .store
            .write(|tx| {
                tx.remove_artifact(
                    &origin.organization_id,
                    &removal.artifact_id,
                    &identity.session.0,
                )
            })?
            .ok_or_else(|| Error::InvalidParams("artifact does not exist".into()))
    }

    /// Remove an artifact through its original producer session.
    pub fn remove_artifact(
        &self,
        organization_id: &str,
        artifact_id: &str,
        session_id: &str,
    ) -> Result<Option<i64>> {
        self.inner
            .store
            .write(|tx| tx.remove_artifact(organization_id, artifact_id, session_id))
            .map_err(Into::into)
    }

    /// Picks up every unfinished run after a (re)start. Attempts left
    /// `running` by a previous process are marked `interrupted`; their step
    /// runs again. The previous process's sessions are gone, so their
    /// permission requests and questions to the human are cancelled and the
    /// sessions marked ended.
    /// Returns how many runs were resumed.
    pub fn resume(&self) -> Result<usize> {
        let ids = self.inner.store.write(|tx| {
            let ids = tx.active_run_ids()?;
            for id in &ids {
                for attempt in tx.attempts(id)? {
                    if attempt.status == AttemptStatus::Running {
                        tx.finish_attempt(
                            attempt.id,
                            AttemptStatus::Interrupted,
                            Some("agentuxd stopped during this step"),
                        )?;
                        tx.log(
                            id,
                            format!(
                                "agentuxd restarted during the {} step; running it again",
                                attempt.step
                            ),
                        )?;
                    }
                }
                for request in tx.requests(Some(id), Some(RequestStatus::Pending))? {
                    if matches!(
                        request.kind,
                        RequestKind::Permission | RequestKind::Question
                    ) {
                        tx.resolve_request(
                            &request.id,
                            RequestStatus::Cancelled,
                            Some("agentuxd restarted; the session that asked is gone"),
                        )?;
                    }
                }
                end_sessions(tx, id)?;
                if let Some(mut record) = tx.run(id)?
                    && record.run.status == RunStatus::Waiting
                    && record.phase != Phase::Approval
                {
                    record.run.status = RunStatus::Running;
                    tx.save_run(&mut record)?;
                }
            }
            Ok::<_, Error>(ids)
        })?;
        for id in &ids {
            self.reopen_bus(id);
            self.spawn(id);
        }
        Ok(ids.len())
    }

    /// Stops every driver task. Their runs stay as last committed and resume
    /// on the next start.
    pub fn shutdown(&self) {
        for (_, task) in self.tasks().drain() {
            task.abort();
        }
    }

    // ---- API operations ----

    /// Registers the git repository containing `path` (absolute).
    pub async fn register_project(&self, path: &str) -> Result<Project> {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(Error::InvalidParams(format!(
                "project path must be absolute: {}",
                path.display()
            )));
        }
        let shown = path.display().to_string();
        let repo = tokio::task::spawn_blocking(move || {
            Worktrees::open(&path).map(|w| w.repo().to_path_buf())
        })
        .await
        .map_err(|e| Error::Internal(e.to_string()))?
        .map_err(|e| Error::InvalidProject(format!("{shown} is not a git repository: {e}")))?;
        Config::load(&repo).map_err(|e| {
            Error::InvalidProject(format!(
                "{} is invalid: {e}",
                repo.join(FILE_NAME).display()
            ))
        })?;
        let name = repo
            .file_name()
            .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
        let path = repo.to_string_lossy().into_owned();
        self.inner
            .store
            .write(|tx| tx.register_project(&name, &path))
            .map_err(Error::from)
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        Ok(self.inner.store.read(|tx| tx.projects())?)
    }

    /// The built-in harnesses: installed, signed in to, their limits,
    /// versions, spending and plan usage (`harnesses.list`).
    pub async fn harnesses(&self) -> Vec<HarnessInfo> {
        let limits = self.limits().unwrap_or_default();
        let usage = self.usage().unwrap_or_default();
        let codex_quota = tokio::task::spawn_blocking(|| {
            quota::codex_home()
                .map(|home| quota::codex(&home))
                .unwrap_or_default()
        });
        let mut out = Vec::new();
        for spec in agentux_harness::HarnessSpec::builtin() {
            let (installed, signed_in) = self.inner.settings.harnesses.state(&spec.id);
            let version = if installed {
                version_of(spec.cli()).await
            } else {
                None
            };
            out.push(HarnessInfo {
                limits: limits
                    .iter()
                    .filter(|l| l.harness == spec.id)
                    .cloned()
                    .collect(),
                usage: usage.get(&spec.id).cloned().unwrap_or_default(),
                quota: Vec::new(),
                version,
                installed,
                signed_in,
                command: spec.cli().to_string(),
                experimental: spec.experimental,
                id: spec.id,
            });
        }
        if let Ok(windows) = codex_quota.await
            && let Some(codex) = out.iter_mut().find(|h| h.id == "codex")
        {
            codex.quota = windows;
        }
        out
    }

    /// What each harness's sessions cost: today and over 7 days.
    fn usage(&self) -> Result<HashMap<String, HarnessUsage>> {
        let now = jiff::ZonedDateTime::now();
        let midnight = now
            .start_of_day()
            .map_or(0, |t| t.timestamp().as_millisecond());
        let week = now.timestamp().as_millisecond() - 7 * 24 * 3_600_000;
        let sessions = self.inner.store.read(|tx| tx.sessions(None))?;
        let mut usage: HashMap<String, HarnessUsage> = HashMap::new();
        for session in sessions.iter().filter(|s| s.started_at >= week) {
            let entry = usage.entry(session.harness.clone()).or_default();
            let cost = session.usage.cost_usd.unwrap_or(0.0);
            entry.week_usd += cost;
            entry.week_sessions += 1;
            if session.started_at >= midnight {
                entry.today_usd += cost;
            }
        }
        Ok(usage)
    }

    /// One short prompt to a harness, as the helper asks (no tools, no
    /// files), to see that it is set up and answers (`harnesses.test`). A
    /// usage limit in the answer is recorded like a run's.
    pub async fn test_harness(&self, params: TestHarness) -> Result<HarnessTest> {
        let harness = params.harness.trim().to_string();
        if agentux_harness::HarnessSpec::find(&harness).is_none() {
            return Err(Error::InvalidParams(format!("unknown harness `{harness}`")));
        }
        let task = crate::executor::HelperTask {
            harness: harness.clone(),
            model: params.model.filter(|m| !m.trim().is_empty()),
            question: "test".into(),
            prompt: "This is a connection test from AgentUX. Reply with the single word OK.".into(),
        };
        let started = std::time::Instant::now();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            self.inner.executor.ask_helper(&task),
        )
        .await
        .unwrap_or_else(|_| Err(format!("{harness} did not answer within 120 seconds")));
        let seconds = started.elapsed().as_secs_f64();
        let now = jiff::ZonedDateTime::now();
        let (ok, detail) = match answer {
            Ok(reply) if !reply.trim().is_empty() => (true, reply.trim().to_string()),
            Ok(_) => (false, format!("{harness} sent an empty answer")),
            Err(e) => (false, e),
        };
        let found = limits::parse(&detail, ok, &now);
        let limit = found.map(|found| limits::limit(&harness, &detail, found, &now));
        if let Some(limit) = &limit {
            self.inner.store.write(|tx| tx.set_limit(limit))?;
        }
        Ok(HarnessTest {
            ok: ok && limit.is_none(),
            harness,
            detail,
            seconds,
            limit,
        })
    }

    /// The user's agent preferences; the defaults when there are none or
    /// they cannot be read (said once on stderr each time).
    pub fn prefs(&self) -> AgentPrefs {
        match &self.inner.settings.prefs {
            Some(path) => prefs::load(path).unwrap_or_else(|e| {
                eprintln!("agentuxd: {e}; using the default agent preferences");
                AgentPrefs::default()
            }),
            None => AgentPrefs::default(),
        }
    }

    /// `preferences.get`: refuses a file that does not read, so the user
    /// sees why.
    pub fn get_prefs(&self) -> Result<AgentPrefs> {
        match &self.inner.settings.prefs {
            Some(path) => prefs::load(path).map_err(Error::InvalidParams),
            None => Ok(AgentPrefs::default()),
        }
    }

    /// `preferences.set`.
    pub fn set_prefs(&self, new: &AgentPrefs) -> Result<AgentPrefs> {
        let Some(path) = &self.inner.settings.prefs else {
            return Err(Error::Conflict(
                "this agentuxd has no preferences file".into(),
            ));
        };
        prefs::save(path, new).map_err(Error::InvalidParams)?;
        // Agents the user put first may now take waiting roles.
        self.wake_limited()?;
        self.get_prefs()
    }

    fn notify(&self, title: &str, body: &str) {
        if self.prefs().notifications {
            self.inner.settings.notifier.notify(title, body);
        }
    }

    /// Built-in harness ids the user can use now, in their order.
    fn usable_harnesses(&self, prefs: &AgentPrefs, in_force: &[HarnessLimit]) -> Vec<String> {
        prefs::ordered(prefs)
            .into_iter()
            .filter(|id| self.inner.settings.harnesses.usable(id))
            .filter(|id| limits::blocking(in_force, id, None).is_none())
            .collect()
    }

    /// The harness limits in force.
    /// The tool catalog sessions get, with the project's when given
    /// (`tools.list`).
    pub fn tools(&self, project_id: Option<&str>) -> Result<agentux_api::rpc::ToolsListing> {
        let mut notes = Vec::new();
        let project = match project_id {
            None => Default::default(),
            Some(id) => {
                let project = self
                    .inner
                    .store
                    .read(|tx| tx.project(id))?
                    .ok_or_else(|| Error::NotFound(format!("no project {id}")))?;
                match Config::load(Path::new(&project.path)) {
                    Ok(config) => config.tools,
                    Err(e) => {
                        notes.push(format!(
                            "tools: {}'s agentux.yaml is not used: {e}",
                            project.name
                        ));
                        Default::default()
                    }
                }
            }
        };
        let (catalog, more) = crate::tools::catalog(project);
        notes.extend(more);
        Ok(crate::tools::listing(&catalog, notes, crate::tools::secret))
    }

    pub fn limits(&self) -> Result<Vec<HarnessLimit>> {
        Ok(self.inner.store.read(|tx| tx.limits(now_ms()))?)
    }

    /// The human says a limit no longer holds (credits added, a plan's
    /// limit reset): the harness is in use again, and runs waiting for it go
    /// on. Returns the limits still in force.
    pub fn clear_limit(&self, params: &ClearLimit) -> Result<Vec<HarnessLimit>> {
        self.inner
            .store
            .write(|tx| tx.clear_limits(&params.harness, params.model.as_deref()))?;
        self.wake_limited()?;
        self.limits()
    }

    /// Lets go of limits whose time passed, and starts again the runs that
    /// wait for a limit that is gone, or for a role another agent can now
    /// take. The daemon calls it every few seconds ([`Engine::watch_limits`]).
    pub fn wake_limited(&self) -> Result<Vec<String>> {
        let now = now_ms();
        self.inner.store.write(|tx| tx.expire_limits(now))?;
        let in_force = self.limits()?;
        let waiting: Vec<PermissionRequest> = self
            .inner
            .store
            .read(|tx| tx.requests(None, Some(RequestStatus::Pending)))?
            .into_iter()
            .filter(|r| r.kind == RequestKind::Limit)
            .collect();
        let mut woken = Vec::new();
        for request in waiting {
            let free = self.inner.store.read(|tx| {
                let Some(record) = tx.run(&request.run_id)? else {
                    return Ok::<_, Error>(false);
                };
                let config = config_of(&record, &project_root(tx, &record)?)?;
                Ok(match step_role(&config, request.step_index) {
                    Some(role) => {
                        limits::blocking(&in_force, &role.harness, role.model.as_deref()).is_none()
                            || self.fallback(role, &in_force).is_some()
                    }
                    None => true,
                })
            })?;
            if !free {
                continue;
            }
            let resumed = self.inner.store.write(|tx| {
                let Ok((request, mut record)) = pending_request(tx, &request.id) else {
                    return Ok::<_, Error>(None);
                };
                tx.resolve_request(
                    &request.id,
                    RequestStatus::Approved,
                    Some("the usage limit is over"),
                )?;
                tx.log(&request.run_id, "the usage limit is over; going on")?;
                record.run.status = RunStatus::Running;
                record.phase = Phase::Step;
                record.run.activity = "the usage limit is over; going on".into();
                tx.save_run(&mut record)?;
                Ok(Some((request.run_id, record.run.title)))
            })?;
            if let Some((run_id, title)) = resumed {
                self.spawn(&run_id);
                self.notify(
                    "A run goes on",
                    &format!("\"{title}\": the usage limit is over."),
                );
                woken.push(run_id);
            }
        }
        Ok(woken)
    }

    /// Calls [`Engine::wake_limited`] every 15 seconds while the daemon runs.
    pub fn watch_limits(&self) -> JoinHandle<()> {
        let engine = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
            loop {
                tick.tick().await;
                if let Err(e) = engine.wake_limited() {
                    eprintln!("agentuxd: cannot check usage limits: {e}");
                }
            }
        })
    }

    /// The harness that takes `role` while its own is at a limit: the role's
    /// `fallback` list, or else any built-in harness the user can use, in
    /// order; never one at a limit itself.
    fn fallback(&self, role: &Role, in_force: &[HarnessLimit]) -> Option<String> {
        let prefs = self.prefs();
        let candidates: Vec<String> = match role.fallback.as_ref().or(prefs.fallback.as_ref()) {
            Some(list) => list.clone(),
            None => self.usable_harnesses(&prefs, in_force),
        };
        candidates.into_iter().find(|harness| {
            *harness != role.harness
                && agentux_harness::HarnessSpec::find(harness).is_some()
                && limits::blocking(in_force, harness, None).is_none()
        })
    }

    /// The harness (and model) for each of `config`'s roles: the file's,
    /// or for the built-in pipeline the user's preferences where usable,
    /// else a usable harness.
    fn resolve_roles(
        &self,
        config: &Config,
        own_file: bool,
    ) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
        let mut roles: BTreeMap<String, String> = config
            .roles
            .iter()
            .map(|(name, role)| (name.clone(), role.harness.clone()))
            .collect();
        let mut models: BTreeMap<String, String> = BTreeMap::new();
        if !own_file {
            // The user's preferred harness and model per role, where usable.
            let prefs = self.prefs();
            let in_force = self.limits()?;
            let usable = self.usable_harnesses(&prefs, &in_force);
            for (name, pref) in &prefs.roles {
                let Some(slot) = roles.get_mut(name) else {
                    continue;
                };
                if let Some(harness) = pref.harness.as_ref().filter(|h| usable.contains(h)) {
                    *slot = harness.clone();
                }
                if let Some(model) = &pref.model {
                    models.insert(name.clone(), model.clone());
                }
            }
            default_roles(&mut roles, &usable);
            // A preferred model goes with its preferred harness.
            for (name, pref) in &prefs.roles {
                if let Some(harness) = &pref.harness
                    && roles.get(name) != Some(harness)
                {
                    models.remove(name);
                }
            }
        }
        Ok((roles, models))
    }

    /// What a run of `project_id` would do if started now
    /// (`projects.describe`), resolved like [`Self::start_run`] does.
    pub fn describe_project(&self, project_id: &str) -> Result<agentux_api::rpc::ProjectPlan> {
        use agentux_api::rpc::{PlanCheck, PlanRole, PlanStep, ProjectPlan};
        let project = self
            .inner
            .store
            .read(|tx| tx.project(project_id))?
            .ok_or_else(|| Error::NotFound(format!("no project {project_id}")))?;
        let (config, yaml) = project_config(&project)?;
        let own_file = yaml.is_some();
        let (roles, models) = self.resolve_roles(&config, own_file)?;
        let steps = config
            .pipeline
            .iter()
            .map(|step| {
                let mut out = PlanStep {
                    kind: step.kind().as_str().to_string(),
                    ..PlanStep::default()
                };
                match step {
                    Step::Plan { role, approve }
                    | Step::Implement { role, approve }
                    | Step::Custom { role, approve, .. } => {
                        out.role = Some(role.clone());
                        out.approve = *approve;
                    }
                    Step::Review {
                        role,
                        approve,
                        on_changes_requested,
                    } => {
                        out.role = Some(role.clone());
                        out.approve = *approve;
                        out.loop_to = on_changes_requested.as_ref().map(|l| l.target);
                        out.loop_limit = on_changes_requested.as_ref().map(|l| l.limit);
                    }
                    Step::Gate { checks, on_fail } => {
                        out.checks = checks.clone();
                        out.loop_to = on_fail.as_ref().map(|l| l.target);
                        out.loop_limit = on_fail.as_ref().map(|l| l.limit);
                    }
                    Step::PullRequest { draft, approve } => {
                        out.draft = *draft;
                        out.approve = *approve;
                    }
                }
                out
            })
            .collect();
        let floor = organization_permissions();
        let permissions = roles
            .keys()
            .map(|role| {
                let mut by_access: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for category in agentux_config::PERMISSION_CATEGORIES {
                    let decided =
                        config
                            .permissions
                            .decide_with_floor(floor.as_ref(), role, category);
                    by_access
                        .entry(decided.access.as_str().to_string())
                        .or_default()
                        .push(category.to_string());
                }
                (role.clone(), by_access)
            })
            .collect();
        Ok(ProjectPlan {
            project_id: project.id,
            source: if own_file { FILE_NAME } else { "default" }.to_string(),
            steps,
            roles: roles
                .into_iter()
                .map(|(name, harness)| {
                    // A run's own choice, else the file's for the role.
                    let model = models
                        .get(&name)
                        .cloned()
                        .or_else(|| config.roles.get(&name).and_then(|r| r.model.clone()));
                    (name, PlanRole { harness, model })
                })
                .collect(),
            checks: config
                .checks
                .iter()
                .map(|c| PlanCheck {
                    name: c.name.clone(),
                    run: c.run.clone(),
                })
                .collect(),
            budget_usd: config.budget.max_usd_per_run,
            permissions,
        })
    }

    /// Creates a run from the project's current `agentux.yaml` and starts it.
    pub fn start_run(&self, params: StartRun) -> Result<Run> {
        let prompt = params.prompt.filter(|p| !p.trim().is_empty());
        if prompt.is_none() && params.issue.is_none() {
            return Err(Error::InvalidParams(
                "a run needs a prompt or an issue".into(),
            ));
        }
        let project = self
            .inner
            .store
            .read(|tx| tx.project(&params.project_id))?
            .ok_or_else(|| Error::NotFound(format!("no project {}", params.project_id)))?;
        let (config, yaml) = project_config(&project)?;
        let (mut roles, mut models) = self.resolve_roles(&config, yaml.is_some())?;
        for (role, harness) in params.roles {
            let Some(slot) = roles.get_mut(&role) else {
                return Err(Error::InvalidParams(format!(
                    "the pipeline has no role `{role}` (roles: {})",
                    roles.keys().cloned().collect::<Vec<_>>().join(", ")
                )));
            };
            if agentux_harness::HarnessSpec::find(&harness).is_none() {
                return Err(Error::InvalidParams(format!(
                    "unknown harness `{harness}` for role `{role}`"
                )));
            }
            if *slot != harness {
                models.remove(&role);
            }
            *slot = harness;
        }
        for (role, model) in params.models {
            if !roles.contains_key(&role) {
                return Err(Error::InvalidParams(format!(
                    "the pipeline has no role `{role}` (roles: {})",
                    roles.keys().cloned().collect::<Vec<_>>().join(", ")
                )));
            }
            if model.trim().is_empty() {
                models.remove(&role);
            } else {
                models.insert(role, model.trim().to_string());
            }
        }

        let title = params
            .title
            .filter(|t| !t.trim().is_empty())
            .or_else(|| prompt.as_deref().map(first_line))
            .or_else(|| params.issue.map(|n| format!("Issue #{n}")))
            .unwrap_or_default();
        let steps = step_kinds(&config);
        let now = now_ms();
        let mut record = RunRecord {
            run: Run {
                // Replaced by an unused id when the run is inserted.
                id: String::new(),
                project_id: project.id,
                title,
                prompt,
                issue: params.issue,
                branch: None,
                worktree: None,
                step: steps[0],
                steps,
                step_index: 0,
                status: RunStatus::Running,
                roles,
                checks: Vec::new(),
                gate_attempt: 0,
                gate_max_attempts: first_limit(&config, StepKind::Gate),
                review_round: 0,
                review_max_rounds: first_limit(&config, StepKind::Review),
                budget_usd: config.budget.max_usd_per_run,
                started_at: now,
                updated_at: now,
                finished_at: None,
                pull_request: None,
                activity: "creating the worktree".into(),
                error: None,
                cost_usd: 0.0,
                sessions: Default::default(),
                models,
                origin: params.origin,
                agent_isolation: None,
            },
            phase: Phase::Setup,
            loops: Default::default(),
            feedback: None,
            config_yaml: yaml,
            base_commit: None,
        };
        let (started, created) = self.inner.store.write(|tx| {
            record.run.id = tx.unused_id(Table::Runs)?;
            if record.run.origin.is_some() {
                tx.insert_command_run(&record)
            } else {
                tx.insert_run(&record)?;
                Ok((record.clone(), true))
            }
        })?;
        if created {
            self.spawn(&started.run.id);
        }
        Ok(started.run)
    }

    pub fn runs(&self, project_id: Option<&str>) -> Result<Vec<Run>> {
        let records = self.inner.store.read(|tx| tx.runs(project_id))?;
        Ok(records.into_iter().map(|r| r.run).collect())
    }

    pub fn run(&self, run_id: &str) -> Result<(Run, Vec<StepAttempt>, Vec<PermissionRequest>)> {
        self.inner.store.read(|tx| {
            let record = tx
                .run(run_id)?
                .ok_or_else(|| Error::NotFound(format!("no run {run_id}")))?;
            let mut requests = tx.requests(Some(run_id), None)?;
            requests.reverse();
            Ok((record.run, tx.attempts(run_id)?, requests))
        })
    }

    pub fn requests(&self, pending_only: bool) -> Result<Vec<PermissionRequest>> {
        let status = pending_only.then_some(RequestStatus::Pending);
        Ok(self.inner.store.read(|tx| tx.requests(None, status))?)
    }

    /// Sessions, oldest first, optionally only those of one run.
    pub fn sessions(&self, run_id: Option<&str>) -> Result<Vec<Session>> {
        Ok(self.inner.store.read(|tx| tx.sessions(run_id))?)
    }

    fn request_kind(&self, request_id: &str) -> Result<RequestKind> {
        self.inner
            .store
            .read(|tx| tx.request(request_id))?
            .map(|r| r.kind)
            .ok_or_else(|| Error::NotFound(format!("no request {request_id}")))
    }

    /// Approves a pending request. An agent waiting for permission gets to
    /// run its tool call; a paused run resumes.
    pub fn approve(&self, request_id: &str, answer: Option<&str>) -> Result<PermissionRequest> {
        match self.request_kind(request_id)? {
            RequestKind::Permission => return self.answer_permission(request_id, true, answer),
            RequestKind::Question => return self.answer_question(request_id, true, answer),
            _ => {}
        }
        let request = self.inner.store.write(|tx| {
            let (request, mut record) = pending_request(tx, request_id)?;
            let config = config_of(&record, &project_root(tx, &record)?)?;
            let request = tx.resolve_request(&request.id, RequestStatus::Approved, answer)?;
            record.run.status = RunStatus::Running;
            if request.kind == RequestKind::Budget {
                // Another round of the configured budget; the step that was
                // about to start runs.
                let raise = config
                    .budget
                    .max_usd_per_run
                    .or(record.run.budget_usd)
                    .unwrap_or(0.0);
                let budget = record.run.cost_usd + raise;
                record.run.budget_usd = Some(budget);
                record.phase = Phase::Step;
                record.run.activity = format!("budget raised to ${budget:.2}; continuing");
            } else if request.kind == RequestKind::Limit {
                // The human lifted the limit (or wants a retry): the role's
                // harness is in use again, and the step runs.
                if let Some(role) = step_role(&config, request.step_index) {
                    tx.clear_limits(&role.harness, None)?;
                }
                record.phase = Phase::Step;
                record.run.activity = "retrying after the usage limit".into();
            } else {
                match config.pipeline.get(request.step_index) {
                    // Steps that ask before acting now get to act.
                    Some(Step::PullRequest { .. }) => {
                        record.phase = Phase::Approved;
                        record.run.activity = "approved; opening the pull request".into();
                    }
                    // Steps that ask after acting are done.
                    _ => advance(&mut record),
                }
            }
            tx.save_run(&mut record)?;
            Ok::<_, Error>(request)
        })?;
        self.spawn(&request.run_id);
        Ok(request)
    }

    /// Denies a pending request. An agent asking for permission is told no
    /// and carries on; any other denial fails the run.
    pub fn deny(&self, request_id: &str, answer: Option<&str>) -> Result<PermissionRequest> {
        match self.request_kind(request_id)? {
            RequestKind::Permission => return self.answer_permission(request_id, false, answer),
            RequestKind::Question => return self.answer_question(request_id, false, answer),
            _ => {}
        }
        let (request, run_id) = self.inner.store.write(|tx| {
            let (request, mut record) = pending_request(tx, request_id)?;
            let request = tx.resolve_request(&request.id, RequestStatus::Denied, answer)?;
            let what = if request.kind == RequestKind::Budget {
                format!(
                    "over budget (${:.2} spent, budget ${:.2}) and going on",
                    record.run.cost_usd,
                    record.run.budget_usd.unwrap_or(0.0)
                )
            } else {
                request.step.to_string()
            };
            let reason = match answer {
                Some(answer) => format!("{what} not approved: {answer}"),
                None => format!("{what} not approved"),
            };
            fail(&mut record, reason);
            end_sessions(tx, &record.run.id)?;
            tx.save_run(&mut record)?;
            Ok::<_, Error>((request, record.run.id))
        })?;
        self.release(&run_id);
        Ok(request)
    }

    /// Records the answer to a permission request and passes it to the agent.
    fn answer_permission(
        &self,
        request_id: &str,
        allow: bool,
        answer: Option<&str>,
    ) -> Result<PermissionRequest> {
        let request = self.inner.store.write(|tx| {
            let request = tx
                .request(request_id)?
                .ok_or_else(|| Error::NotFound(format!("no request {request_id}")))?;
            if request.status != RequestStatus::Pending {
                return Err(Error::Conflict(format!(
                    "request {request_id} is already {}",
                    request.status
                )));
            }
            let status = if allow {
                RequestStatus::Approved
            } else {
                RequestStatus::Denied
            };
            let request = tx.resolve_request(request_id, status, answer)?;
            if !allow {
                tx.log(
                    &request.run_id,
                    format!(
                        "permission denied: {}; the agent was told no",
                        request.title
                    ),
                )?;
            }
            resume_after_permission(tx, &request.run_id, request.session_id.as_deref())?;
            Ok(request)
        })?;
        if let Some(waiter) = self.waiters().remove(&request.id) {
            let _ = waiter.send(allow);
        }
        Ok(request)
    }

    /// The permission policy of the `agentux.yaml` a run started with; none
    /// for the built-in pipeline, or a run that cannot be read. The
    /// organization's, a floor under it, is [`organization_permissions`].
    fn permissions_of(&self, run_id: &str) -> Permissions {
        self.inner
            .store
            .read(|tx| tx.run(run_id))
            .ok()
            .flatten()
            .and_then(|record| record.config_yaml)
            .and_then(|yaml| Config::from_yaml(&yaml).ok())
            .map(|config| config.permissions)
            .unwrap_or_default()
    }

    /// Creates a permission request for the agent of `host`'s step and
    /// returns a future that resolves with the human's answer.
    fn ask_permission(
        &self,
        host: &RunHost,
        session_id: &str,
        role: &str,
        kind: Option<ToolKind>,
        title: String,
        detail: String,
    ) -> BoxFuture<'static, bool> {
        // The project's policy first (ADR 0021): a deny holds whatever the
        // machine allows; an allow needs nobody; ask goes on as before.
        let category = kind.map_or("other", ToolKind::as_str);
        let floor = organization_permissions();
        let decided =
            self.permissions_of(&host.run_id)
                .decide_with_floor(floor.as_ref(), role, category);
        if decided.access != Access::Ask {
            let allowed = decided.access == Access::Allow;
            let logged = self.inner.store.write(|tx| {
                tx.log(
                    &host.run_id,
                    format!(
                        "permission {} by {} ({role}, {category}): {title}",
                        if allowed { "allowed" } else { "denied" },
                        decided.rule
                    ),
                )
            });
            if let Err(e) = logged {
                eprintln!("agentuxd: run {}: {e}", host.run_id);
            }
            return Box::pin(async move { allowed });
        }
        if self.inner.settings.auto_approve_permissions {
            let logged = self.inner.store.write(|tx| {
                tx.log(
                    &host.run_id,
                    format!("permission auto-approved (--auto-approve-permissions): {title}"),
                )
            });
            if let Err(e) = logged {
                eprintln!("agentuxd: run {}: {e}", host.run_id);
            }
            return Box::pin(async { true });
        }
        let (answer, answered) = oneshot::channel();
        // Held until the waiter is registered, so an answer committed in
        // between finds it.
        let mut waiters = self.waiters();
        let created = self.inner.store.write(|tx| {
            let Some(mut record) = tx.run(&host.run_id)? else {
                return Ok(None);
            };
            if record.run.status.is_terminal() {
                return Ok(None);
            }
            let request = tx.create_request(NewRequest {
                kind: RequestKind::Permission,
                run_id: host.run_id.clone(),
                project_id: host.project_id.clone(),
                step_index: host.step_index,
                step: host.step,
                title,
                detail,
                session_id: Some(session_id.to_string()),
                options: Vec::new(),
            })?;
            tx.emit(
                Some(&host.run_id),
                EventBody::SessionEvent {
                    session_id: session_id.to_string(),
                    event: SessionEvent::Permission {
                        request_id: request.id.clone(),
                    },
                },
            )?;
            set_session_state(tx, session_id, SessionState::Waiting)?;
            record.run.status = RunStatus::Waiting;
            record.run.activity =
                format!("waiting for permission ({}): {}", request.id, request.title);
            tx.save_run(&mut record)?;
            Ok::<_, Error>(Some(request.id))
        });
        let id = match created {
            Ok(Some(id)) => id,
            Ok(None) => return Box::pin(async { false }),
            Err(e) => {
                eprintln!(
                    "agentuxd: run {}: cannot record a permission request: {e}",
                    host.run_id
                );
                return Box::pin(async { false });
            }
        };
        waiters.insert(id.clone(), answer);
        drop(waiters);
        let mut pending = PendingPermission {
            engine: self.clone(),
            request_id: Some(id),
        };
        Box::pin(async move {
            // A dropped sender (cancelled run) is a refusal.
            let allow = answered.await.unwrap_or(false);
            pending.answered();
            allow
        })
    }

    /// Cancels pending permission requests of a run (or just `only`): the
    /// agent stopped waiting, or its step ended.
    fn withdraw_permissions(&self, run_id: &str, only: Option<&str>) {
        let withdrawn = self.inner.store.write(|tx| {
            let mut ids = Vec::new();
            for request in tx.requests(Some(run_id), Some(RequestStatus::Pending))? {
                if request.kind != RequestKind::Permission
                    || only.is_some_and(|id| id != request.id)
                {
                    continue;
                }
                tx.resolve_request(
                    &request.id,
                    RequestStatus::Cancelled,
                    Some("withdrawn: the agent stopped waiting"),
                )?;
                resume_after_permission(tx, run_id, request.session_id.as_deref())?;
                ids.push(request.id);
            }
            Ok::<_, Error>(ids)
        });
        match withdrawn {
            Ok(ids) => {
                let mut waiters = self.waiters();
                for id in ids {
                    waiters.remove(&id);
                }
            }
            Err(e) => eprintln!("agentuxd: run {run_id}: cannot withdraw permission requests: {e}"),
        }
    }

    fn waiters(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<bool>>> {
        self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets the executor stop what it keeps for a finished run, and closes
    /// the run's bus.
    fn release(&self, run_id: &str) {
        self.close_bus(run_id);
        self.inner.terminals.close_run(run_id);
        let executor = Arc::clone(&self.inner.executor);
        let run_id = run_id.to_string();
        tokio::spawn(async move { executor.release(&run_id).await });
    }

    /// Cancels a run that has not finished. Its worktree and branch are kept.
    pub fn cancel(&self, run_id: &str) -> Result<Run> {
        let (run, cancelled) = self.inner.store.write(|tx| {
            let mut record = tx
                .run(run_id)?
                .ok_or_else(|| Error::NotFound(format!("no run {run_id}")))?;
            if record.run.status.is_terminal() {
                return Err(Error::Conflict(format!(
                    "run {run_id} is already {}",
                    record.run.status
                )));
            }
            let mut cancelled = Vec::new();
            for request in tx.requests(Some(run_id), Some(RequestStatus::Pending))? {
                tx.resolve_request(&request.id, RequestStatus::Cancelled, None)?;
                cancelled.push(request.id);
            }
            for attempt in tx.attempts(run_id)? {
                if attempt.status == AttemptStatus::Running {
                    tx.finish_attempt(attempt.id, AttemptStatus::Cancelled, None)?;
                }
            }
            end_sessions(tx, run_id)?;
            record.run.status = RunStatus::Cancelled;
            record.run.finished_at = Some(now_ms());
            record.run.activity = "cancelled".into();
            tx.save_run(&mut record)?;
            Ok((record.run, cancelled))
        })?;
        // The cancellation is committed first; aborting the driver also kills
        // a running check with its process group and container (see
        // `checks::run`). Agents waiting for permission get a refusal as
        // their waiters are dropped.
        if let Some(task) = self.tasks().remove(run_id) {
            task.abort();
        }
        {
            let mut waiters = self.waiters();
            for id in &cancelled {
                waiters.remove(id);
            }
        }
        self.release(run_id);
        Ok(run)
    }

    // ---- driving runs ----

    fn tasks(&self) -> MutexGuard<'_, HashMap<String, JoinHandle<()>>> {
        self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts the driver of a run unless it already has one.
    fn spawn(&self, run_id: &str) {
        let mut tasks = self.tasks();
        if tasks.contains_key(run_id) {
            return;
        }
        let engine = self.clone();
        let id = run_id.to_string();
        tasks.insert(run_id.to_string(), tokio::spawn(engine.drive(id)));
    }

    async fn drive(self, run_id: String) {
        loop {
            match self.step(&run_id).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    let failed = self.inner.store.write(|tx| {
                        let Some(mut record) = tx.run(&run_id)? else {
                            return Ok(());
                        };
                        if !record.run.status.is_terminal() {
                            fail(&mut record, e.to_string());
                            tx.save_run(&mut record)?;
                        }
                        Ok::<_, Error>(())
                    });
                    if let Err(e) = failed {
                        eprintln!("agentuxd: run {run_id}: cannot record failure: {e}");
                    }
                }
            }
            // Decide to stop while holding the task table, so that an approval
            // committed meanwhile either is seen here or finds no driver and
            // spawns a new one.
            let mut tasks = self.tasks();
            let status = self
                .inner
                .store
                .read(|tx| tx.run(&run_id))
                .ok()
                .flatten()
                .map(|r| r.run.status);
            if status != Some(RunStatus::Running) {
                tasks.remove(&run_id);
                drop(tasks);
                if status.is_none_or(RunStatus::is_terminal) {
                    let ended = self.inner.store.write(|tx| end_sessions(tx, &run_id));
                    if let Err(e) = ended {
                        eprintln!("agentuxd: run {run_id}: cannot end its sessions: {e}");
                    }
                    self.release(&run_id);
                }
                return;
            }
        }
    }

    /// Commits `f`'s changes to the run, unless the run stopped running
    /// meanwhile (cancelled, failed). `None` means it did.
    fn transition<T>(
        &self,
        run_id: &str,
        f: impl FnOnce(&mut Tx<'_>, &mut RunRecord) -> Result<T>,
    ) -> Result<Option<T>> {
        self.inner.store.write(|tx| {
            let Some(mut record) = tx.run(run_id)? else {
                return Ok(None);
            };
            if record.run.status != RunStatus::Running {
                return Ok(None);
            }
            let value = f(tx, &mut record)?;
            tx.save_run(&mut record)?;
            Ok(Some(value))
        })
    }

    /// Advances the run by one transition. `Ok(false)` when there is nothing
    /// to do (finished, waiting or cancelled).
    async fn step(&self, run_id: &str) -> Result<bool> {
        let Some(record) = self.inner.store.read(|tx| tx.run(run_id))? else {
            return Ok(false);
        };
        if record.run.status != RunStatus::Running {
            return Ok(false);
        }
        let root = self.inner.store.read(|tx| project_root(tx, &record))?;
        let config = config_of(&record, &root)?;
        let index = record.run.step_index;
        match record.phase {
            Phase::Setup => self.setup(record).await,
            Phase::Approval => Err(Error::Internal(
                "inconsistent state: running while waiting for approval".into(),
            )),
            Phase::Step | Phase::Approved => match &config.pipeline[index] {
                Step::Gate { checks, on_fail } => {
                    self.gate(record, &config, checks, *on_fail).await
                }
                Step::PullRequest { approve: true, .. } if record.phase == Phase::Step => {
                    self.ask_before_pull_request(run_id)
                }
                Step::PullRequest { draft, .. } => self.pull_request(record, *draft).await,
                step => self.agent(record, &config, step).await,
            },
        }
    }

    /// The run's worktree and repository, for git on the host.
    async fn run_git(&self, record: &RunRecord) -> std::result::Result<RunGit, String> {
        let root = self
            .inner
            .store
            .read(|tx| project_root(tx, record))
            .map_err(|e| e.to_string())?;
        let worktree = worktree_of(record).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || RunGit::open(&root, &worktree))
            .await
            .map_err(|e| e.to_string())?
    }

    async fn setup(&self, record: RunRecord) -> Result<bool> {
        let run_id = record.run.id.clone();
        let project = self
            .inner
            .store
            .read(|tx| tx.project(&record.run.project_id))?
            .ok_or_else(|| {
                Error::Internal(format!("project {} vanished", record.run.project_id))
            })?;
        let id = run_id.clone();
        // Idempotent: a worktree left by an interrupted setup is reused.
        let worktree = tokio::task::spawn_blocking(move || {
            let worktrees = Worktrees::open(Path::new(&project.path))?;
            match worktrees.find(&id)? {
                Some(worktree) => Ok(worktree),
                None => worktrees.create(&id, "HEAD"),
            }
        })
        .await
        .map_err(|e| Error::Internal(e.to_string()))?
        .map_err(|e| Error::Internal(format!("cannot create the run's worktree: {e}")))?;
        // What reviewers diff against. The worktree is fresh here (or reused
        // from an interrupted setup, before any step changed it).
        let base = match record.base_commit {
            Some(_) => None,
            None => Some(worktree.head.clone()).filter(|sha| !sha.is_empty()),
        };

        let done = self.transition(&run_id, |tx, record| {
            if base.is_some() {
                record.base_commit = base.clone();
            }
            let path = worktree.path.to_string_lossy().into_owned();
            tx.log(
                &run_id,
                format!("worktree {path} on branch {}", worktree.branch),
            )?;
            record.run.branch = Some(worktree.branch.clone());
            record.run.worktree = Some(path);
            record.phase = Phase::Step;
            record.run.activity = format!("starting {}", record.run.step);
            Ok(())
        })?;
        Ok(done.is_some())
    }

    async fn agent(&self, record: RunRecord, config: &Config, step: &Step) -> Result<bool> {
        let run_id = record.run.id.clone();
        let index = record.run.step_index;
        let kind = kind_of(step);
        let (role_name, instructions, approve) = match step {
            Step::Plan { role, approve }
            | Step::Implement { role, approve }
            | Step::Review { role, approve, .. } => (role, None, *approve),
            Step::Custom {
                role,
                prompt,
                approve,
            } => (role, Some(prompt.clone()), *approve),
            Step::Gate { .. } | Step::PullRequest { .. } => unreachable!("not an agent step"),
        };
        let role = &config.roles[role_name];

        // Spending is checked between agent steps: a run over its budget
        // pauses before the next agent starts.
        if let Some(budget) = record.run.budget_usd
            && record.run.cost_usd > budget
        {
            let raise = config.budget.max_usd_per_run.unwrap_or(budget);
            let done = self.transition(&run_id, |tx, record| {
                let detail = format!(
                    "The run has cost ${:.2}, more than its budget of ${budget:.2}. \
                     Approve to continue with another ${raise:.2}; deny to stop the run.",
                    record.run.cost_usd
                );
                ask(tx, record, RequestKind::Budget, detail)
            })?;
            return Ok(done.is_some());
        }

        // A harness (or model) at its usage limit does not get the step:
        // another one takes the role, or the run waits for the limit. Codex
        // says in its own logs when a window is spent: no need to hit it.
        if role.harness == "codex" {
            let windows = tokio::task::spawn_blocking(|| {
                quota::codex_home()
                    .map(|home| quota::codex(&home))
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            if let Some(limit) = quota::spent("codex", &windows, now_ms())
                && limits::blocking(&self.limits()?, "codex", None).is_none()
            {
                self.inner.store.write(|tx| tx.set_limit(&limit))?;
            }
        }
        let in_force = self.limits()?;
        if let Some(blocked) = limits::blocking(&in_force, &role.harness, role.model.as_deref()) {
            let blocked = blocked.clone();
            let next = self.fallback(role, &in_force);
            let done = self.transition(&run_id, |tx, record| {
                let why = format!(
                    "{} is at its {} limit{}",
                    role.harness,
                    blocked.kind,
                    until_text(&blocked)
                );
                match &next {
                    Some(harness) => {
                        tx.log(&run_id, format!("{why}; {harness} takes the {role_name} role"))?;
                        record.run.roles.insert(role_name.clone(), harness.clone());
                        // The role's model was for the harness it replaces.
                        record.run.models.remove(role_name);
                        record.run.activity = format!("{why}; {harness} takes over");
                        Ok((
                            format!("{harness} takes over"),
                            format!("{why}. \"{}\": {harness} is the {role_name} now.", record.run.title),
                        ))
                    }
                    None => {
                        tx.log(&run_id, format!("{why}; no other agent can take the {role_name} role"))?;
                        let detail = format!(
                            "{why}, and no other agent can take the {role_name} role.\n\n\
                             {}\n\n\
                             Approve once the limit is lifted (credits added, the plan's limit reset) \
                             to retry now. The run also goes on by itself {}. Deny to stop the run.",
                            blocked.message,
                            match blocked.until {
                                Some(_) => format!("when the limit resets{}", until_text(&blocked)),
                                None => "only when you say so: this limit has no reset time".into(),
                            }
                        );
                        ask(tx, record, RequestKind::Limit, detail)?;
                        record.run.activity = format!("waiting: {why}");
                        Ok((
                            "A run waits for a usage limit".to_string(),
                            format!("\"{}\": {why}.", record.run.title),
                        ))
                    }
                }
            })?;
            if let Some((title, body)) = &done {
                self.notify(title, body);
            }
            return Ok(done.is_some());
        }

        let Some((attempt, number, plan, feedback_from)) =
            self.transition(&run_id, |tx, record| {
                let attempts = tx.attempts(&run_id)?;
                let number = attempts.iter().filter(|a| a.step_index == index).count() as u32 + 1;
                let plan = latest_output(&attempts, StepKind::Plan);
                // The gate or review that sent the run back here.
                let feedback_from = record.feedback.as_ref().and_then(|_| {
                    attempts
                        .iter()
                        .rev()
                        .find(|a| {
                            matches!(
                                a.status,
                                AttemptStatus::Failed | AttemptStatus::ChangesRequested
                            )
                        })
                        .map(|a| a.step)
                });
                let attempt = tx.start_attempt(&run_id, index, kind)?;
                tx.start_task(&attempt, role_name)?;
                record.run.activity = format!("{kind}: {role_name} ({}) is working", role.harness);
                Ok((attempt, number, plan, feedback_from))
            })?
        else {
            return Ok(false);
        };

        let worktree = worktree_of(&record)?;
        let task = AgentTask {
            run_id: run_id.clone(),
            title: record.run.title.clone(),
            step_index: index,
            step: kind,
            role: role_name.clone(),
            harness: role.harness.clone(),
            model: role.model.clone(),
            prompt: record.run.prompt.clone(),
            issue: record.run.issue,
            instructions,
            plan,
            feedback: record.feedback.clone(),
            feedback_from,
            branch: record.run.branch.clone(),
            base_commit: record.base_commit.clone(),
            worktree: worktree.clone(),
            attempt: number,
        };
        let host = Arc::new(RunHost {
            engine: self.clone(),
            run_id: run_id.clone(),
            project_id: record.run.project_id.clone(),
            role: role_name.clone(),
            step_index: index,
            step: kind,
            cwd: worktree.to_string_lossy().into_owned(),
        });
        let outcome = self.inner.executor.run_agent(&task, host).await;
        // Questions the agent left open die with its turn.
        self.withdraw_permissions(&run_id, None);
        // Implementers (and custom steps) edit; the daemon commits. Planners
        // and reviewers are not meant to change files: what they leave behind
        // (e.g. caches from running tests) is not committed under their name.
        let commits = matches!(kind, StepKind::Implement | StepKind::Custom);
        let (outcome, commit) = match outcome {
            Ok(outcome) if !commits => (Ok(outcome), None),
            Ok(outcome) => match commit_changes(&task, self.run_git(&record).await).await {
                Ok(commit) => (Ok(outcome), commit),
                Err(e) => (Err(format!("cannot commit the agent's changes: {e}")), None),
            },
            Err(e) => (Err(e), None),
        };

        // The harness said it ran out: keep it out of use until its reset,
        // and run the step again (with another agent, or after the reset).
        let hit = {
            let now = jiff::ZonedDateTime::now();
            let found = match &outcome {
                Err(message) => limits::parse(message, false, &now).map(|f| (f, message.clone())),
                Ok(AgentOutcome::Done { summary: text })
                | Ok(AgentOutcome::ChangesRequested { comments: text }) => {
                    limits::parse(text, true, &now).map(|f| (f, text.clone()))
                }
            };
            found.map(|(found, message)| {
                let mut limit = limits::limit(&role.harness, &message, found, &now);
                // A model's limit that does not stop this role (another
                // model, or the harness's default) would let it hit the
                // limit again at once: it stops the harness.
                if limits::blocking(
                    std::slice::from_ref(&limit),
                    &role.harness,
                    role.model.as_deref(),
                )
                .is_none()
                {
                    limit.model = None;
                }
                limit
            })
        };
        if let Some(limit) = hit {
            let done = self.transition(&run_id, |tx, record| {
                if let Some(commit) = &commit {
                    tx.log(&run_id, format!("committed {commit}"))?;
                }
                tx.finish_attempt(attempt.id, AttemptStatus::Failed, Some(&limit.message))?;
                tx.set_limit(&limit)?;
                tx.log(
                    &run_id,
                    format!(
                        "{} reached its {} limit{}: {}",
                        limit.harness,
                        limit.kind,
                        until_text(&limit),
                        limit.message
                    ),
                )?;
                record.run.activity = format!("{} reached its usage limit", limit.harness);
                Ok(())
            })?;
            if done.is_some() {
                let what = if limit.kind == agentux_api::LimitKind::Stalled {
                    "stopped responding".to_string()
                } else {
                    format!("reached its {} limit", limit.kind)
                };
                self.notify(
                    &format!("{} {what}", limit.harness),
                    &format!("Out of use{}.", until_text(&limit)),
                );
            }
            return Ok(done.is_some());
        }

        let changes_loop = match step {
            Step::Review {
                on_changes_requested,
                ..
            } => *on_changes_requested,
            _ => None,
        };
        let done = self.transition(&run_id, |tx, record| {
            if let Some(commit) = &commit {
                tx.log(&run_id, format!("committed {commit}"))?;
            }
            if kind == StepKind::Review {
                let round = record.loops.get(&index).copied().unwrap_or(0) + 1;
                record.loops.insert(index, round);
                record.run.review_round = round;
                record.run.review_max_rounds = changes_loop.map_or(1, |l| l.limit);
            }
            match outcome {
                Err(message) => {
                    tx.finish_attempt(attempt.id, AttemptStatus::Failed, Some(&message))?;
                    fail(record, format!("{kind} step failed: {message}"));
                }
                Ok(AgentOutcome::Done { summary }) => {
                    tx.finish_attempt(attempt.id, AttemptStatus::Succeeded, Some(&summary))?;
                    tx.log(&run_id, format!("{kind}: {summary}"))?;
                    record.feedback = None;
                    if approve {
                        ask(tx, record, step_request_kind(kind), summary)?;
                    } else {
                        advance(record);
                    }
                }
                Ok(AgentOutcome::ChangesRequested { comments }) if kind == StepKind::Review => {
                    tx.finish_attempt(
                        attempt.id,
                        AttemptStatus::ChangesRequested,
                        Some(&comments),
                    )?;
                    tx.log(&run_id, format!("review requested changes: {comments}"))?;
                    let round = record.run.review_round;
                    match changes_loop {
                        Some(Loop { target, limit }) if round < limit => {
                            record.feedback = Some(comments);
                            // Addressing the review is new work: new tasks.
                            tx.begin_task_iteration(&run_id, target, index)?;
                            go_to(record, target);
                            record.run.activity = format!(
                                "review round {round}/{limit} requested changes; back to {}",
                                record.run.step
                            );
                        }
                        Some(Loop { limit, .. }) => fail(
                            record,
                            format!(
                                "review still requests changes after {round} of {limit} rounds"
                            ),
                        ),
                        None => fail(record, "review requested changes".into()),
                    }
                }
                Ok(AgentOutcome::ChangesRequested { comments }) => {
                    tx.finish_attempt(attempt.id, AttemptStatus::Failed, Some(&comments))?;
                    fail(
                        record,
                        format!("{kind} step asked for changes, which only review steps can do"),
                    );
                }
            }
            Ok(())
        })?;
        Ok(done.is_some())
    }

    async fn gate(
        &self,
        record: RunRecord,
        config: &Config,
        names: &[String],
        on_fail: Option<Loop>,
    ) -> Result<bool> {
        let run_id = record.run.id.clone();
        let index = record.run.step_index;
        let attempt_number = record.loops.get(&index).copied().unwrap_or(0) + 1;
        let limit = on_fail.map_or(1, |l| l.limit);
        let checks: Vec<&agentux_config::Check> = names
            .iter()
            .filter_map(|name| config.checks.iter().find(|c| &c.name == name))
            .collect();
        let worktree = worktree_of(&record)?;
        let isolation = match config.isolation.mode {
            IsolationMode::None => Ok(None),
            IsolationMode::Podman => {
                isolation_of(&record, config, &worktree, self.run_git(&record).await)
                    .await
                    .map(Some)
            }
        };

        let Some(attempt) = self.transition(&run_id, |tx, record| {
            let attempt = tx.start_attempt(&run_id, index, StepKind::Gate)?;
            record.run.gate_attempt = attempt_number;
            record.run.gate_max_attempts = limit;
            record.run.checks = checks
                .iter()
                .map(|check| CheckResult {
                    name: check.name.clone(),
                    command: check.run.clone(),
                    status: CheckStatus::Pending,
                })
                .collect();
            record.run.activity = format!("gate: attempt {attempt_number}/{limit}");
            if let Ok(Some((image, _))) = &isolation {
                let network = if config.isolation.network {
                    "with network"
                } else {
                    "without network"
                };
                tx.log(&run_id, format!("checks run in podman, {network}: {image}"))?;
            }
            Ok(attempt)
        })?
        else {
            return Ok(false);
        };
        let isolation = match isolation {
            Ok(isolation) => isolation,
            Err(reason) => {
                let reason = format!("checks cannot run in podman: {reason}");
                return self.gate_error(&run_id, attempt.id, None, reason);
            }
        };

        let mut failures = String::new();
        for (i, check) in checks.iter().enumerate() {
            let name = &check.name;
            let command = &check.run;
            let started = self.transition(&run_id, |_, record| {
                record.run.checks[i].status = CheckStatus::Running;
                record.run.activity = format!("gate: running {name}");
                Ok(())
            })?;
            if started.is_none() {
                return Ok(false);
            }
            let container = isolation.as_ref().map(|(image, git_dir)| Container {
                image: image.reference.clone(),
                network: config.isolation.network,
                name: Container::name_for(&run_id, i),
                git_dir: git_dir.clone(),
            });
            let outcome = checks::run(&CheckCommand {
                worktree: &worktree,
                command,
                timeout: check.timeout,
                container,
            })
            .await;
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(reason) => {
                    let reason = format!("check {name} could not run: {reason}");
                    return self.gate_error(&run_id, attempt.id, Some(i), reason);
                }
            };
            let passed = outcome.passed();
            let output = outcome.output();
            let recorded = self.transition(&run_id, |tx, record| {
                record.run.checks[i].status = if passed {
                    CheckStatus::Passed
                } else {
                    CheckStatus::Failed
                };
                let verdict = match outcome {
                    Outcome::Passed(_) => "passed",
                    Outcome::Failed(_) => "failed",
                    Outcome::TimedOut(_) => "timed out",
                };
                tx.log(&run_id, format!("check {name} {verdict}\n{output}"))?;
                Ok(())
            })?;
            if recorded.is_none() {
                return Ok(false);
            }
            if !passed {
                failures.push_str(&format!("$ {command}\n{output}\n"));
            }
        }

        let done = self.transition(&run_id, |tx, record| {
            if failures.is_empty() {
                tx.finish_attempt(
                    attempt.id,
                    AttemptStatus::Succeeded,
                    Some("all checks passed"),
                )?;
                record.loops.remove(&index);
                advance(record);
                return Ok(());
            }
            tx.finish_attempt(attempt.id, AttemptStatus::Failed, Some(&failures))?;
            match on_fail {
                Some(Loop { target, limit }) if attempt_number < limit => {
                    record.loops.insert(index, attempt_number);
                    record.feedback = Some(failures);
                    // Fixing the gate's failures is new work: new tasks.
                    tx.begin_task_iteration(&run_id, target, index)?;
                    go_to(record, target);
                    record.run.activity = format!(
                        "gate failed (attempt {attempt_number}/{limit}); back to {}",
                        record.run.step
                    );
                }
                _ => fail(
                    record,
                    format!("gate failed after {attempt_number} of {limit} attempts"),
                ),
            }
            Ok(())
        })?;
        Ok(done.is_some())
    }

    /// Fails the run because its checks could not run at all (Podman
    /// missing, an image that cannot be pulled, an unreadable dev container
    /// file). Looping back to an agent would not help: the code is not at
    /// fault.
    fn gate_error(
        &self,
        run_id: &str,
        attempt: i64,
        check: Option<usize>,
        reason: String,
    ) -> Result<bool> {
        let done = self.transition(run_id, |tx, record| {
            if let Some(i) = check {
                record.run.checks[i].status = CheckStatus::Failed;
            }
            tx.log(run_id, reason.clone())?;
            tx.finish_attempt(attempt, AttemptStatus::Failed, Some(&reason))?;
            fail(record, reason);
            Ok(())
        })?;
        Ok(done.is_some())
    }

    fn ask_before_pull_request(&self, run_id: &str) -> Result<bool> {
        let done = self.transition(run_id, |tx, record| {
            let detail = format!(
                "Open a pull request from {} for \"{}\"",
                record.run.branch.as_deref().unwrap_or("?"),
                record.run.title
            );
            ask(tx, record, RequestKind::Step, detail)
        })?;
        Ok(done.is_some())
    }

    async fn pull_request(&self, record: RunRecord, draft: bool) -> Result<bool> {
        let run_id = record.run.id.clone();
        let index = record.run.step_index;
        let Some(attempt) = self.transition(&run_id, |tx, record| {
            record.run.activity = "opening the pull request".into();
            Ok(tx.start_attempt(&run_id, index, StepKind::PullRequest)?)
        })?
        else {
            return Ok(false);
        };
        let git = self.run_git(&record).await.map_err(Error::Internal)?;
        let attempts = self.inner.store.read(|tx| tx.attempts(&run_id))?;
        let task = PullRequestTask {
            run_id: run_id.clone(),
            title: record.run.title.clone(),
            branch: record.run.branch.clone().unwrap_or_default(),
            git,
            draft,
            prompt: record.run.prompt.clone(),
            issue: record.run.issue,
            plan: latest_output(&attempts, StepKind::Plan),
            review: latest_output(&attempts, StepKind::Review),
        };
        let result = self.inner.executor.open_pull_request(&task).await;
        let done = self.transition(&run_id, |tx, record| {
            match result {
                Ok(PullRequestOutcome::Skipped(reason)) => {
                    let note = format!("PR skipped: {reason}");
                    tx.finish_attempt(attempt.id, AttemptStatus::Succeeded, Some(&note))?;
                    tx.log(
                        &run_id,
                        format!("{note}; the branch {} is kept", task.branch),
                    )?;
                    advance(record);
                }
                Ok(PullRequestOutcome::Opened(pr)) => {
                    tx.finish_attempt(attempt.id, AttemptStatus::Succeeded, Some(&pr.url))?;
                    tx.log(&run_id, format!("pull request #{} {}", pr.number, pr.url))?;
                    record.run.pull_request = Some(pr);
                    advance(record);
                }
                Err(message) => {
                    tx.finish_attempt(attempt.id, AttemptStatus::Failed, Some(&message))?;
                    fail(record, format!("cannot open the pull request: {message}"));
                }
            }
            Ok(())
        })?;
        Ok(done.is_some())
    }
}

// ---- pure state changes ----

/// Moves past the current step; past the last one, the run is done.
fn advance(record: &mut RunRecord) {
    let next = record.run.step_index + 1;
    if next < record.run.steps.len() {
        go_to(record, next);
        record.run.activity = format!("starting {}", record.run.step);
    } else {
        record.phase = Phase::Step;
        record.run.status = RunStatus::Done;
        record.run.finished_at = Some(now_ms());
        record.run.activity = "done".into();
    }
}

fn go_to(record: &mut RunRecord, index: usize) {
    record.run.step_index = index;
    record.run.step = record.run.steps[index];
    record.phase = Phase::Step;
}

fn fail(record: &mut RunRecord, reason: String) {
    record.run.status = RunStatus::Failed;
    record.run.finished_at = Some(now_ms());
    record.run.activity = reason.lines().next().unwrap_or_default().to_string();
    record.run.error = Some(reason);
}

/// Pauses the run on a new approval request about the current step.
fn ask(tx: &mut Tx<'_>, record: &mut RunRecord, kind: RequestKind, detail: String) -> Result<()> {
    let step = record.run.step;
    let title = match kind {
        RequestKind::Plan => format!("Approve the plan for \"{}\"", record.run.title),
        RequestKind::Step => format!("Approve the {step} step of \"{}\"", record.run.title),
        RequestKind::Budget => format!("\"{}\" is over its budget", record.run.title),
        RequestKind::Permission => format!("Permission for \"{}\"", record.run.title),
        RequestKind::Question => format!("A question about \"{}\"", record.run.title),
        RequestKind::Limit => format!("\"{}\" waits for an agent's usage limit", record.run.title),
    };
    let request = tx.create_request(NewRequest {
        kind,
        run_id: record.run.id.clone(),
        project_id: record.run.project_id.clone(),
        step_index: record.run.step_index,
        step,
        title,
        detail,
        session_id: None,
        options: Vec::new(),
    })?;
    record.run.status = RunStatus::Waiting;
    record.phase = Phase::Approval;
    record.run.activity = format!("waiting for approval ({})", request.id);
    Ok(())
}

fn pending_request(tx: &Tx<'_>, request_id: &str) -> Result<(PermissionRequest, RunRecord)> {
    let request = tx
        .request(request_id)?
        .ok_or_else(|| Error::NotFound(format!("no request {request_id}")))?;
    if request.status != RequestStatus::Pending {
        return Err(Error::Conflict(format!(
            "request {request_id} is already {}",
            request.status
        )));
    }
    let record = tx
        .run(&request.run_id)?
        .ok_or_else(|| Error::Internal(format!("run {} vanished", request.run_id)))?;
    if record.run.status != RunStatus::Waiting || record.phase != Phase::Approval {
        return Err(Error::Conflict(format!(
            "run {} is not waiting for approval",
            record.run.id
        )));
    }
    Ok((request, record))
}

/// The pipeline the run started with.
impl Engine {
    /// The sandbox a session of `run_id` with `harness` in `worktree` runs
    /// in: `None` when the run doesn't ask for one, an error when it does
    /// and the sandbox can't be set up (the session must not start
    /// unconfined).
    pub(crate) fn sandbox_profile(
        &self,
        run_id: &str,
        harness: &str,
        worktree: &Path,
    ) -> std::result::Result<Option<crate::sandbox::Profile>, String> {
        let (isolation, from_command, root) = self
            .inner
            .store
            .read(|tx| {
                let record = tx
                    .run(run_id)?
                    .ok_or_else(|| Error::NotFound(format!("no run {run_id}")))?;
                let root = project_root(tx, &record)?;
                config_of(&record, &root)
                    .map(|config| (config.isolation.agents, record.run.origin.is_some(), root))
            })
            .map_err(|e| format!("cannot read the run's isolation: {e}"))?;
        // An unreadable node policy may be the one requiring the sandbox.
        let node = agentux_config::NodeAgents::load(Path::new(agentux_config::NODE_POLICY))
            .map_err(|e| format!("{e}; the session is not started"))?;
        let (mode, source) = isolation.decide(node, from_command);
        let sandboxed = mode == agentux_config::AgentIsolationMode::Bubblewrap;
        self.record_isolation(
            run_id,
            agentux_api::AgentIsolation {
                mode: mode.as_str().into(),
                network: sandboxed.then(|| isolation.network.as_str().into()),
                source: source.as_str().into(),
            },
        );
        if !sandboxed {
            return Ok(None);
        }
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(std::path::PathBuf::from)
            .ok_or("the agent sandbox needs $HOME")?;
        let mut profile =
            crate::sandbox::Profile::new(harness, isolation.network, &home, worktree)?;
        for program in profile.required_programs() {
            if !crate::sandbox::on_path(program) {
                return Err(format!(
                    "the agent sandbox needs `{program}`, which is not installed; the session is not started unconfined"
                ));
            }
        }
        let git = RunGit::open(&root, worktree)?;
        profile.git_identity = crate::sandbox::git_identity(&git);
        let (extra, mut notes) = crate::sandbox::extra_paths(&home);
        profile.extra_read_only = extra;
        notes.extend(crate::sandbox::hooks_warning(&git));
        profile.git = Some(git);
        if !notes.is_empty() {
            let _ = self
                .inner
                .store
                .write(|tx| notes.into_iter().try_for_each(|note| tx.log(run_id, note)));
        }
        profile
            .prepare()
            .map_err(|e| format!("cannot prepare the agent sandbox: {e}"))?;
        Ok(Some(profile))
    }

    /// Records that a session of `run_id` runs with `isolation`, unless one
    /// already ran with less.
    fn record_isolation(&self, run_id: &str, isolation: agentux_api::AgentIsolation) {
        let result = self.inner.store.write(|tx| {
            let Some(mut record) = tx.run(run_id)? else {
                return Ok(());
            };
            let weaker = record
                .run
                .agent_isolation
                .as_ref()
                .is_none_or(|old| isolation.strength() < old.strength());
            if weaker {
                record.run.agent_isolation = Some(isolation);
                tx.save_run(&mut record)?;
            }
            Ok::<_, Error>(())
        });
        if let Err(e) = result {
            eprintln!("agentuxd: run {run_id}: cannot record its isolation: {e}");
        }
    }

    /// The tool catalog's MCP servers for a session of `run_id` with
    /// `harness`, and notes on what it goes without.
    pub(crate) fn session_tools(
        &self,
        run_id: &str,
        harness: &str,
    ) -> (
        Vec<agentux_harness::McpServer>,
        Option<String>,
        agentux_config::ToolCatalog,
        Vec<String>,
    ) {
        let mut notes = Vec::new();
        let project = self
            .inner
            .store
            .read(|tx| {
                let record = tx
                    .run(run_id)?
                    .ok_or_else(|| Error::NotFound(format!("no run {run_id}")))?;
                let root = project_root(tx, &record)?;
                config_of(&record, &root).map(|config| config.tools)
            })
            .unwrap_or_else(|e| {
                notes.push(format!("tools: the project's catalog is not used: {e}"));
                Default::default()
            });
        let (catalog, more) = crate::tools::catalog(project);
        notes.extend(more);
        let (servers, more) = crate::tools::servers(&catalog, harness, crate::tools::secret);
        notes.extend(more);
        let instructions = catalog.instructions_for(harness);
        (servers, instructions, catalog, notes)
    }
}

pub(crate) fn config_of(record: &RunRecord, project_root: &Path) -> Result<Config> {
    let mut config = match &record.config_yaml {
        Some(yaml) => Config::from_yaml(yaml)
            .map_err(|e| Error::Internal(format!("the run's stored pipeline is invalid: {e}")))?,
        None => default_pipeline(project_root),
    };
    // Runs without agentux.yaml rebuild the built-in default from the project
    // each time. If that changed the steps mid-run (a daemon upgrade, or the
    // default's detected checks appearing or vanishing), stop rather than run
    // steps out of order.
    if step_kinds(&config) != record.run.steps {
        return Err(Error::Internal(
            "the built-in default pipeline changed since this run started".into(),
        ));
    }
    // The harness each role was given when the run started (installed ones
    // for the built-in pipeline, or the human's choice). A model belongs to
    // the harness it was written for.
    for (name, role) in config.roles.iter_mut() {
        if let Some(harness) = record.run.roles.get(name)
            && *harness != role.harness
        {
            role.harness = harness.clone();
            role.model = None;
        }
        if let Some(model) = record.run.models.get(name) {
            role.model = Some(model.clone());
        }
    }
    Ok(config)
}

/// First line of `<program> --version`, within 5 seconds.
async fn version_of(program: &str) -> Option<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.chars().take(80).collect())
}

/// Gives the built-in pipeline's roles usable harnesses (installed, and not
/// known to be signed out): a role keeps its harness if that is usable, else
/// takes the first usable one, and the reviewer prefers a different harness
/// than the implementer. With none usable, the roles stay as they are (and
/// the run says what is missing when it reaches them).
/// `project`'s `agentux.yaml` with its text, or the built-in pipeline (and
/// `None`) when it has none.
fn project_config(project: &Project) -> Result<(Config, Option<String>)> {
    let file = Path::new(&project.path).join(FILE_NAME);
    match fs::read_to_string(&file) {
        Ok(text) => match Config::from_yaml(&text) {
            Ok(config) => Ok((config, Some(text))),
            Err(e) => Err(Error::InvalidProject(format!(
                "{} is invalid: {e}",
                file.display()
            ))),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok((default_pipeline(Path::new(&project.path)), None))
        }
        Err(e) => Err(Error::InvalidProject(format!(
            "cannot read {}: {e}",
            file.display()
        ))),
    }
}

fn default_roles(roles: &mut BTreeMap<String, String>, installed: &[String]) {
    let Some(first) = installed.first() else {
        return;
    };
    for harness in roles.values_mut() {
        if !installed.contains(harness) {
            harness.clone_from(first);
        }
    }
    if let Some(implementer) = roles.get("implementer").cloned()
        && roles.get("reviewer") == Some(&implementer)
        && let Some(other) = installed.iter().find(|h| **h != implementer)
    {
        roles.insert("reviewer".into(), other.clone());
    }
}

/// The built-in pipeline for a project without `agentux.yaml`.
fn default_pipeline(project_root: &Path) -> Config {
    Config::default_for(project_root)
}

pub(crate) fn project_root(tx: &Tx<'_>, record: &RunRecord) -> Result<PathBuf> {
    tx.project(&record.run.project_id)?
        .map(|p| PathBuf::from(p.path))
        .ok_or_else(|| Error::Internal(format!("project {} vanished", record.run.project_id)))
}

/// The image isolated checks run in, and the repository's git directory to
/// mount next to the worktree.
///
/// The dev container file is read from the commit the run started from, not
/// from the worktree, so an agent editing it cannot change where the checks
/// run, just as it cannot change the run's `agentux.yaml`.
async fn isolation_of(
    record: &RunRecord,
    config: &Config,
    worktree: &Path,
    git: std::result::Result<RunGit, String>,
) -> std::result::Result<(agentux_config::Image, Option<PathBuf>), String> {
    let mut files = HashMap::new();
    for path in DEVCONTAINER_FILES {
        let text = match &record.base_commit {
            Some(base) => {
                let object = format!("{base}:{path}");
                let git = git.as_ref().map_err(Clone::clone)?;
                match git.run(&["cat-file", "-e", &object]) {
                    Ok(_) => Some(git.run(&["show", &object])?),
                    Err(_) => None,
                }
            }
            None => match fs::read_to_string(worktree.join(path)) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("cannot read {path}: {e}")),
            },
        };
        files.insert(path, text);
    }
    let image = config
        .isolation
        .image(|path| Ok(files.get(path).cloned().flatten()))?;
    let git_dir = git.ok().map(|git| git.common_dir);
    Ok((image, git_dir))
}

fn worktree_of(record: &RunRecord) -> Result<PathBuf> {
    record
        .run
        .worktree
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Error::Internal("the run has no worktree".into()))
}

fn kind_of(step: &Step) -> StepKind {
    StepKind::parse(step.kind().as_str()).expect("config and API step kinds match")
}

fn step_kinds(config: &Config) -> Vec<StepKind> {
    config.pipeline.iter().map(kind_of).collect()
}

fn step_request_kind(kind: StepKind) -> RequestKind {
    if kind == StepKind::Plan {
        RequestKind::Plan
    } else {
        RequestKind::Step
    }
}

/// The role of the agent step at `index`, if it is one.
fn step_role(config: &Config, index: usize) -> Option<&Role> {
    let name = match config.pipeline.get(index)? {
        Step::Plan { role, .. }
        | Step::Implement { role, .. }
        | Step::Review { role, .. }
        | Step::Custom { role, .. } => role,
        Step::Gate { .. } | Step::PullRequest { .. } => return None,
    };
    config.roles.get(name)
}

/// ` until 14:05 (UTC)`-style text for a limit, empty without a time.
fn until_text(limit: &HarnessLimit) -> String {
    let Some(until) = limit.until else {
        return String::new();
    };
    let Ok(at) = jiff::Timestamp::from_millisecond(until) else {
        return String::new();
    };
    let local = at.to_zoned_datetime(jiff::tz::TimeZone::system());
    let when = local.strftime("%Y-%m-%d %H:%M %Z").to_string();
    if limit.until_known {
        format!(" until {when}")
    } else {
        format!(" (trying it again at {when})")
    }
}

/// The loop limit of the first step of `kind`, for display before it runs.
fn first_limit(config: &Config, kind: StepKind) -> u32 {
    config
        .pipeline
        .iter()
        .find_map(|step| match step {
            Step::Gate { on_fail, .. } if kind == StepKind::Gate => {
                Some(on_fail.map_or(1, |l| l.limit))
            }
            Step::Review {
                on_changes_requested,
                ..
            } if kind == StepKind::Review => Some(on_changes_requested.map_or(1, |l| l.limit)),
            _ => None,
        })
        .unwrap_or(0)
}

fn first_line(text: &str) -> String {
    cut_line(text, 80)
}

/// The first line of `text`, cut to `max` characters.
fn cut_line(text: &str, max: usize) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    match line.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

/// Output of the most recent successful attempt of a step kind.
fn latest_output(attempts: &[StepAttempt], kind: StepKind) -> Option<String> {
    attempts
        .iter()
        .rev()
        .find(|a| a.step == kind && a.status == AttemptStatus::Succeeded)
        .and_then(|a| a.output.clone())
}

// ---- agent steps: the host, permissions, sessions and commits ----

/// The engine's side of one agent step (or bus wake), handed to the
/// executor.
pub(crate) struct RunHost {
    pub(crate) engine: Engine,
    pub(crate) run_id: String,
    pub(crate) project_id: String,
    pub(crate) role: String,
    /// The run's step when the turn started.
    pub(crate) step_index: usize,
    pub(crate) step: StepKind,
    pub(crate) cwd: String,
}

impl RunHost {
    fn record(&self, what: &str, f: impl FnOnce(&mut Tx<'_>) -> Result<()>) {
        if let Err(e) = self.engine.inner.store.write(f) {
            eprintln!("agentuxd: run {}: cannot record {what}: {e}", self.run_id);
        }
    }
}

impl StepHost for RunHost {
    fn open_session(
        &self,
        harness: &str,
        model: Option<&str>,
    ) -> std::result::Result<OpenedSession, String> {
        // The sandbox first: a session that should be sandboxed and can't be
        // never starts unconfined.
        let mut sandbox =
            self.engine
                .sandbox_profile(&self.run_id, harness, Path::new(&self.cwd))?;
        let now = now_ms();
        let mut session = Session {
            // Replaced by an unused id when the session is inserted.
            id: String::new(),
            run_id: self.run_id.clone(),
            project_id: self.project_id.clone(),
            role: self.role.clone(),
            harness: harness.to_string(),
            model: model.map(str::to_string),
            state: SessionState::Active,
            cwd: self.cwd.clone(),
            usage: Default::default(),
            started_at: now,
            updated_at: now,
            ended_at: None,
            vendor_session_id: None,
        };
        self.engine
            .inner
            .store
            .write(|tx| {
                session.id = tx.unused_id(Table::Sessions)?;
                tx.insert_session(&session)?;
                if let Some(mut record) = tx.run(&self.run_id)? {
                    record
                        .run
                        .sessions
                        .insert(self.role.clone(), session.id.clone());
                    tx.save_run(&mut record)?;
                }
                Ok::<_, Error>(())
            })
            .map_err(|e| e.to_string())?;
        // A session without the bus still works; say why it has none.
        let (mut mcp_servers, system_prompt, bus_socket) = self
            .engine
            .bus_attach(
                &self.run_id,
                &self.role,
                harness,
                &session.id,
                sandbox.is_some(),
            )
            .unwrap_or_else(|e| {
                self.record("a bus failure", |tx| {
                    Ok(tx.log(
                        &self.run_id,
                        format!("bus: session {} is not on the bus: {e}", session.id),
                    )?)
                });
                (Vec::new(), None, None)
            });
        if let Some(profile) = &mut sandbox {
            profile.bus_socket = bus_socket;
            let note = format!(
                "session {} runs in a Bubblewrap sandbox (network: {})",
                session.id,
                profile.network.as_str()
            );
            self.record(
                "the session's sandbox",
                |tx| Ok(tx.log(&self.run_id, note)?),
            );
        }
        // The tool catalog's MCP servers, the same for every harness; the
        // run's log says which ones this session goes without.
        let (tools, instructions, catalog, notes) =
            self.engine.session_tools(&self.run_id, harness);
        mcp_servers.extend(tools);
        for note in notes {
            self.record("a tool catalog note", |tx| Ok(tx.log(&self.run_id, note)?));
        }
        // The catalog's skills, in a directory of this session's own (ADR
        // 0026), read-only in the sandbox at the same path.
        let harness_env = sandbox
            .as_ref()
            .map(crate::sandbox::Profile::harness_env)
            .unwrap_or_default();
        let skills = crate::skills::deliver(
            &catalog,
            harness,
            &session.id,
            Path::new(&self.cwd),
            &harness_env,
        );
        for note in skills.notes {
            self.record("a skills note", |tx| Ok(tx.log(&self.run_id, note)?));
        }
        if let (Some(profile), Some(dir)) = (&mut sandbox, &skills.dir) {
            profile.extra_read_only.push(dir.clone());
        }
        // The catalog's instructions, then the skill index of a harness
        // without a native route, after the bus's own prompt.
        let system_prompt = system_prompt
            .into_iter()
            .chain(
                instructions
                    .map(|text| format!("## Instructions from the AgentUX tool catalog\n\n{text}")),
            )
            .chain(skills.prompt)
            .reduce(|prompt, part| format!("{prompt}\n\n{part}"));
        Ok(OpenedSession {
            id: session.id,
            mcp_servers,
            system_prompt,
            sandbox,
            additional_directories: skills.additional_directories,
            meta: skills.meta,
            env: skills.env,
        })
    }

    fn session_state(&self, session_id: &str, state: SessionState) {
        self.record("a session state", |tx| {
            set_session_state(tx, session_id, state)
        });
        if state == SessionState::Ended {
            self.engine.bus_leave(session_id);
            crate::skills::remove_session_dir(session_id);
        }
    }

    fn session_vendor_id(&self, session_id: &str, vendor_session_id: &str) {
        self.record("a session's vendor id", |tx| {
            if let Some(mut session) = tx.session(session_id)?
                && session.vendor_session_id.as_deref() != Some(vendor_session_id)
            {
                session.vendor_session_id = Some(vendor_session_id.to_string());
                tx.save_session(&mut session)?;
            }
            Ok(())
        });
    }

    fn session_event(&self, session_id: &str, event: SessionEvent) {
        self.record("a session event", |tx| {
            if let SessionEvent::Usage { usage } = &event
                && let Some(mut session) = tx.session(session_id)?
            {
                session.usage = usage.clone();
                tx.save_session(&mut session)?;
                if let Some(mut record) = tx.run(&self.run_id)? {
                    // Harnesses report each session's cumulative cost.
                    let cost: f64 = tx
                        .sessions(Some(&self.run_id))?
                        .iter()
                        .filter_map(|s| s.usage.cost_usd)
                        .sum();
                    if cost != record.run.cost_usd {
                        record.run.cost_usd = cost;
                        tx.save_run(&mut record)?;
                    }
                }
            }
            tx.emit(
                Some(&self.run_id),
                EventBody::SessionEvent {
                    session_id: session_id.to_string(),
                    event,
                },
            )?;
            Ok(())
        });
    }

    fn ask_permission(
        &self,
        session_id: &str,
        role: &str,
        kind: Option<ToolKind>,
        title: String,
        detail: String,
    ) -> BoxFuture<'static, bool> {
        self.engine
            .ask_permission(self, session_id, role, kind, title, detail)
    }
}

/// Withdraws its permission request if the agent stops waiting before the
/// answer.
struct PendingPermission {
    engine: Engine,
    request_id: Option<String>,
}

impl PendingPermission {
    fn answered(&mut self) {
        self.request_id = None;
    }
}

impl Drop for PendingPermission {
    fn drop(&mut self) {
        if let Some(id) = self.request_id.take() {
            let run_id = self
                .engine
                .inner
                .store
                .read(|tx| tx.request(&id))
                .ok()
                .flatten()
                .map(|r| r.run_id);
            if let Some(run_id) = run_id {
                self.engine.withdraw_permissions(&run_id, Some(&id));
            }
        }
    }
}

/// After a permission request is resolved: the session works again, and the
/// run runs again once nothing else is pending.
fn resume_after_permission(tx: &mut Tx<'_>, run_id: &str, session_id: Option<&str>) -> Result<()> {
    // Questions to the human do not pause the run.
    let pending: Vec<PermissionRequest> = tx
        .requests(Some(run_id), Some(RequestStatus::Pending))?
        .into_iter()
        .filter(|r| r.kind != RequestKind::Question)
        .collect();
    if let Some(session_id) = session_id
        && !pending
            .iter()
            .any(|r| r.session_id.as_deref() == Some(session_id))
        && tx
            .session(session_id)?
            .is_some_and(|s| s.state == SessionState::Waiting)
    {
        set_session_state(tx, session_id, SessionState::Active)?;
    }
    if let Some(mut record) = tx.run(run_id)?
        && record.run.status == RunStatus::Waiting
        && record.phase == Phase::Step
        && pending.is_empty()
    {
        record.run.status = RunStatus::Running;
        record.run.activity = format!("{}: the agent is working", record.run.step);
        tx.save_run(&mut record)?;
    }
    Ok(())
}

fn set_session_state(tx: &mut Tx<'_>, session_id: &str, state: SessionState) -> Result<()> {
    if let Some(mut session) = tx.session(session_id)?
        && session.state != state
        && session.state != SessionState::Ended
    {
        session.state = state;
        if state == SessionState::Ended {
            session.ended_at = Some(now_ms());
        }
        tx.save_session(&mut session)?;
    }
    Ok(())
}

/// Marks every session of a run ended.
fn end_sessions(tx: &mut Tx<'_>, run_id: &str) -> Result<()> {
    for session in tx.sessions(Some(run_id))? {
        set_session_state(tx, &session.id, SessionState::Ended)?;
    }
    Ok(())
}

/// Commits everything that changed in the worktree since the last commit.
/// Returns `<short sha> <subject>`, or `None` when nothing changed.
async fn commit_changes(
    task: &AgentTask,
    git: std::result::Result<RunGit, String>,
) -> std::result::Result<Option<String>, String> {
    let git = git?;
    let (subject, body) = commit_message(task);
    tokio::task::spawn_blocking(move || commit_all(&git, &subject, &body))
        .await
        .map_err(|e| e.to_string())?
}

fn commit_all(
    git: &RunGit,
    subject: &str,
    body: &str,
) -> std::result::Result<Option<String>, String> {
    if !git.stage_all()? {
        return Ok(None);
    }
    let mut args: Vec<&str> = Vec::new();
    // A daemon cannot ask for an identity; use a neutral one if git has none.
    if !git
        .run(&["config", "user.email"])
        .is_ok_and(|email| !email.trim().is_empty())
    {
        args.extend([
            "-c",
            "user.name=AgentUX",
            "-c",
            "user.email=agentux@localhost",
        ]);
    }
    args.extend(["commit", "--quiet", "-m", subject, "-m", body]);
    git.run(&args)?;
    let sha = git.run(&["rev-parse", "--short", "HEAD"])?;
    Ok(Some(format!("{} {subject}", sha.trim())))
}

/// Subject and body of the commit after an agent step.
fn commit_message(task: &AgentTask) -> (String, String) {
    let title = &task.title;
    let subject = match (task.step, task.feedback_from) {
        (StepKind::Implement, Some(StepKind::Gate)) => format!("Fix failing checks: {title}"),
        (StepKind::Implement, Some(StepKind::Review)) => {
            format!("Address review comments: {title}")
        }
        (StepKind::Implement, _) => title.clone(),
        (kind, _) => format!("{title} ({kind} step)"),
    };
    let mut body = format!(
        "Changes made by the {} ({}) in AgentUX run {}, {} step, attempt {}.",
        task.role, task.harness, task.run_id, task.step, task.attempt
    );
    if let Some(prompt) = &task.prompt {
        body.push_str(&format!("\n\nRequest: {}", cut_line(prompt, 200)));
    }
    if let Some(issue) = task.issue {
        body.push_str(&format!("\n\nRefs #{issue}"));
    }
    (cut_line(&subject, 72), body)
}

/// The organization's permissions (protocol ADR 0021), a floor under every
/// project's. An applied bundle that cannot be read asks for everything
/// rather than let a project's rules run without the organization's.
fn organization_permissions() -> Option<agentux_config::Permissions> {
    match agentux_config::organization::load_default() {
        Ok(organization) => organization.permissions,
        Err(e) => {
            eprintln!(
                "agentuxd: the organization's permissions are not readable, asking for everything: {e}"
            );
            Some(agentux_config::Permissions {
                default: Some(Access::Ask),
                ..Default::default()
            })
        }
    }
}
