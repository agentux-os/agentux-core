//! The ACP implementation of [`Harness`]: the harness runs as a subprocess
//! speaking ACP (protocol v1) over stdio, driven by the official
//! `agent-client-protocol` SDK.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

use crate::{
    Cost, Decision, Error, Event, Events, FileDiff, Harness, HarnessSession, HarnessSpec,
    McpServer, PermissionHandler, PermissionRequest, PlanEntry, PlanStatus, StopReason, ToolCall,
    ToolCallUpdate, ToolKind, ToolStatus, Usage,
};

/// How long [`HarnessSession::shutdown`] waits for the harness to exit after
/// its stdin is closed before killing it.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// A harness launched as an ACP agent.
#[derive(Debug, Clone)]
pub struct AcpHarness {
    spec: HarnessSpec,
    options: SessionOptions,
    guard: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// How sessions are set up besides their working directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOptions {
    /// Passed to the agent in `session/new`.
    pub mcp_servers: Vec<McpServer>,
    /// Model to select through the session's `model` config option, when the
    /// agent offers one (see [`ModelSelection`]).
    pub model: Option<String>,
    /// Reopen this existing session with `session/load` instead of creating
    /// one with `session/new`. The agent must advertise `loadSession`. The
    /// history it replays while loading is not passed on as events.
    pub load: Option<String>,
    /// More workspace roots (ACP `additionalDirectories`), e.g. the session's
    /// skills directory (ADR 0026).
    pub additional_directories: Vec<PathBuf>,
    /// `_meta` of `session/new` and `session/load`, for an adapter's own
    /// options (Claude Code's `claudeCode.options.plugins`).
    pub meta: Option<acp::Meta>,
    /// Auth method ID to send via ACP `authenticate` after `initialize`,
    /// when the agent advertises it as an agent-handled method (not terminal).
    pub authenticate: Option<String>,
    /// Like `authenticate`, but sent only when the agent refuses to open the
    /// session with `auth_required`, which is then opened again. For agents
    /// that keep the method chosen: asking first would replace the user's
    /// own sign-in with it.
    pub authenticate_if_refused: Option<String>,
}

/// What became of the model asked for in [`SessionOptions::model`].
///
/// ACP has no model field in `session/new`. Agents that let clients choose a
/// model list a session config option of category `model` (a select) in the
/// `session/new` response; the client sets it with
/// `session/set_config_option`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSelection {
    /// No model was asked for: the agent's default applies.
    Default,
    /// The model is selected (or already was).
    Selected(String),
    /// The model could not be selected, and why; the agent's default applies.
    Unavailable(String),
}

impl AcpHarness {
    pub fn new(spec: HarnessSpec) -> Self {
        Self {
            spec,
            options: SessionOptions::default(),
            guard: None,
        }
    }

    /// MCP servers to attach to every session this harness starts, e.g. the
    /// `agentux` bus.
    pub fn with_mcp_servers(mut self, servers: Vec<McpServer>) -> Self {
        self.options.mcp_servers = servers;
        self
    }

    /// Model to select in every session this harness starts.
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.options.model = model;
        self
    }

    /// Reopen this session (`session/load`) instead of creating a new one.
    pub fn with_load(mut self, session_id: Option<String>) -> Self {
        self.options.load = session_id;
        self
    }

    /// More workspace roots and `_meta` for every session this harness
    /// starts or reopens (the tool catalog's skills, ADR 0026).
    pub fn with_skills(
        mut self,
        additional_directories: Vec<PathBuf>,
        meta: Option<acp::Meta>,
    ) -> Self {
        self.options.additional_directories = additional_directories;
        self.options.meta = meta;
        self
    }

    /// Authentication method ID to send via ACP `authenticate` after
    /// `initialize`, when advertised as an agent auth method.
    pub fn with_authenticate(mut self, method_id: Option<String>) -> Self {
        self.options.authenticate = method_id;
        self
    }

    /// Authentication method ID to send only when the agent refuses the
    /// session for lack of a sign-in
    /// ([`SessionOptions::authenticate_if_refused`]).
    pub fn with_authenticate_if_refused(mut self, method_id: Option<String>) -> Self {
        self.options.authenticate_if_refused = method_id;
        self
    }

    /// Keeps `guard` alive for the lifetime of the started session (dropped
    /// after the agent process exits, or immediately if starting fails).
    pub fn with_guard(mut self, guard: Arc<dyn std::any::Any + Send + Sync>) -> Self {
        self.guard = Some(guard);
        self
    }

    pub fn spec(&self) -> &HarnessSpec {
        &self.spec
    }
}

impl Harness for AcpHarness {
    type Session = AcpSession;

    /// Spawns the harness with `cwd` as its working directory, initializes
    /// ACP and creates a session in `cwd`. The harness's stderr is inherited.
    async fn start(
        &self,
        cwd: &Path,
        permissions: PermissionHandler,
    ) -> Result<(AcpSession, Events), Error> {
        let (process, stdin, stdout) = AgentProcess::spawn(&self.spec, cwd)?;
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        // On error `process` is dropped, which kills the harness.
        let (mut session, events) =
            AcpSession::connect_with(transport, cwd, &self.options, permissions).await?;
        session.process = Some(process);
        session._guard = self.guard.clone();
        Ok((session, events))
    }
}

/// An ACP session with one agent.
pub struct AcpSession {
    connection: ConnectionTo<Agent>,
    session_id: acp::SessionId,
    /// Cancelled by [`HarnessSession::cancel`] to withdraw the permission
    /// requests of the current turn; replaced at each prompt.
    turn: Arc<Mutex<CancellationToken>>,
    /// Ends the connection when sent or dropped.
    close: oneshot::Sender<()>,
    task: JoinHandle<Result<(), agent_client_protocol::Error>>,
    process: Option<AgentProcess>,
    model: ModelSelection,
    /// The agent advertised `loadSession`.
    can_load: bool,
    /// MCP servers left out because the agent can't use their transport.
    unsupported_mcp: Vec<String>,
    /// Resource kept alive until after the agent process exits.
    _guard: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl AcpSession {
    /// Runs ACP over `transport`: initializes the connection and creates a
    /// session in `cwd`. [`AcpHarness`] calls this with the stdio of the
    /// process it spawned; tests and in-process agents can pass any transport.
    pub async fn connect(
        transport: impl ConnectTo<Client> + 'static,
        cwd: &Path,
        permissions: PermissionHandler,
    ) -> Result<(Self, Events), Error> {
        Self::connect_with_mcp_servers(transport, cwd, &[], permissions).await
    }

    /// Like [`AcpSession::connect`], with `mcp_servers` passed to the agent in
    /// `session/new`.
    pub async fn connect_with_mcp_servers(
        transport: impl ConnectTo<Client> + 'static,
        cwd: &Path,
        mcp_servers: &[McpServer],
        permissions: PermissionHandler,
    ) -> Result<(Self, Events), Error> {
        let options = SessionOptions {
            mcp_servers: mcp_servers.to_vec(),
            ..SessionOptions::default()
        };
        Self::connect_with(transport, cwd, &options, permissions).await
    }

    /// Like [`AcpSession::connect`], with MCP servers and a model. A model
    /// the agent does not offer is not an error: see
    /// [`AcpSession::model_selection`].
    pub async fn connect_with(
        transport: impl ConnectTo<Client> + 'static,
        cwd: &Path,
        options: &SessionOptions,
        permissions: PermissionHandler,
    ) -> Result<(Self, Events), Error> {
        let (events_tx, events) = mpsc::unbounded_channel();
        let turn = Arc::new(Mutex::new(CancellationToken::new()));
        let (connection_tx, connection_rx) = oneshot::channel();
        let (close, close_rx) = oneshot::channel::<()>();

        let current_turn = Arc::clone(&turn);
        // Set while `session/load` replays the history: those updates are
        // the past, not events of this session's turns.
        let replaying = Arc::new(AtomicBool::new(false));
        let replay = Arc::clone(&replaying);
        let builder = Client
            .v1()
            .name("agentux")
            .on_receive_notification(
                async move |notification: acp::SessionNotification, _connection| {
                    if replay.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                    for event in events_from(notification.update) {
                        // The caller may have stopped listening; that is fine.
                        let _ = events_tx.send(event);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: acp::RequestPermissionRequest,
                            responder,
                            connection: ConnectionTo<Agent>| {
                    let withdrawn = current_turn.lock().expect("turn lock").clone();
                    let ask = permissions(permission_request(&request));
                    // Answer outside the dispatch loop so updates keep flowing
                    // while the handler waits (e.g. for a human).
                    connection.spawn(async move {
                        let outcome = tokio::select! {
                            decision = ask => select_option(&request.options, decision),
                            () = withdrawn.cancelled() => acp::RequestPermissionOutcome::Cancelled,
                        };
                        responder.respond(acp::RequestPermissionResponse::new(outcome))
                    })
                },
                agent_client_protocol::on_receive_request!(),
            );

        let task = tokio::spawn(builder.connect_with(
            transport,
            async move |connection: ConnectionTo<Agent>| {
                let _ = connection_tx.send(connection);
                // Keep the connection open until the session closes it.
                let _ = close_rx.await;
                Ok(())
            },
        ));
        let Ok(connection) = connection_rx.await else {
            return Err(match task.await {
                Ok(Err(e)) => e.into(),
                _ => Error::Closed,
            });
        };

        let initialized = connection
            .send_request(
                acp::InitializeRequest::new(ProtocolVersion::V1).client_info(
                    acp::Implementation::new("agentux", env!("CARGO_PKG_VERSION")),
                ),
            )
            .block_task()
            .await?;
        let advertised = |method_id: &&String| {
            initialized.auth_methods.iter().any(|m| {
                matches!(m, acp::AuthMethod::Agent(_)) && m.id().0.as_ref() == method_id.as_str()
            })
        };
        let authenticate = async |method_id: &String| {
            connection
                .send_request(acp::AuthenticateRequest::new(method_id.clone()))
                .block_task()
                .await
        };
        if let Some(method_id) = options.authenticate.as_ref().filter(advertised) {
            authenticate(method_id).await?;
        }
        let can_load = initialized.agent_capabilities.load_session;
        // HTTP MCP servers go only to agents that say they can use them.
        let http = initialized.agent_capabilities.mcp_capabilities.http;
        let (mcp_servers, unsupported_mcp): (Vec<McpServer>, Vec<McpServer>) = options
            .mcp_servers
            .iter()
            .cloned()
            .partition(|server| server.url.is_none() || http);
        let unsupported_mcp: Vec<String> = unsupported_mcp.into_iter().map(|s| s.name).collect();
        if options.load.is_some() && !can_load {
            return Err(Error::LoadUnsupported);
        }
        let open = async || match &options.load {
            None => {
                let session = connection
                    .send_request(new_session_request(cwd, &mcp_servers, options))
                    .block_task()
                    .await?;
                Ok((session.session_id, session.config_options))
            }
            Some(id) => {
                let session_id = acp::SessionId::new(id.clone());
                replaying.store(true, Ordering::SeqCst);
                let loaded = connection
                    .send_request(
                        acp::LoadSessionRequest::new(session_id.clone(), cwd)
                            .mcp_servers(acp_mcp_servers(&mcp_servers))
                            .additional_directories(options.additional_directories.clone())
                            .meta(options.meta.clone()),
                    )
                    .block_task()
                    .await;
                replaying.store(false, Ordering::SeqCst);
                Ok((session_id, loaded?.config_options))
            }
        };
        let fallback = options.authenticate_if_refused.as_ref().filter(advertised);
        let opened: Result<_, agent_client_protocol::Error> = open().await;
        let (session_id, config_options) = match (opened, fallback) {
            (Err(e), Some(method_id)) if e.code == acp::ErrorCode::AuthRequired => {
                authenticate(method_id).await?;
                open().await?
            }
            (opened, _) => opened?,
        };
        let model = match &options.model {
            None => ModelSelection::Default,
            Some(model) => {
                let offered = config_options.as_deref().unwrap_or_default();
                select_model(&connection, &session_id, offered, model).await
            }
        };

        Ok((
            Self {
                connection,
                session_id,
                turn,
                close,
                task,
                process: None,
                model,
                can_load,
                unsupported_mcp,
                _guard: None,
            },
            events,
        ))
    }

    /// The agent's identifier for this session. For the built-in adapters
    /// it is also the vendor's own session id (see the crate README), which
    /// the harness's TUI can resume ([`HarnessSpec::tui_resume`]).
    ///
    /// [`HarnessSpec::tui_resume`]: crate::HarnessSpec::tui_resume
    pub fn id(&self) -> &str {
        &self.session_id.0
    }

    /// Whether the agent can reopen its sessions with `session/load`
    /// ([`SessionOptions::load`]).
    pub fn can_load(&self) -> bool {
        self.can_load
    }

    /// Whether the model asked for in [`SessionOptions`] is in use.
    pub fn model_selection(&self) -> &ModelSelection {
        &self.model
    }

    /// The MCP servers this session went without: HTTP servers, when the
    /// agent doesn't support HTTP MCP servers.
    pub fn unsupported_mcp_servers(&self) -> &[String] {
        &self.unsupported_mcp
    }
}

/// Selects `model` through the session's model config option.
async fn select_model(
    connection: &ConnectionTo<Agent>,
    session: &acp::SessionId,
    options: &[acp::SessionConfigOption],
    model: &str,
) -> ModelSelection {
    let selector = options.iter().find_map(|option| {
        let is_model = matches!(
            option.category,
            Some(acp::SessionConfigOptionCategory::Model)
        ) || &*option.id.0 == "model";
        match &option.kind {
            acp::SessionConfigKind::Select(select) if is_model => Some((option, select)),
            _ => None,
        }
    });
    let Some((option, select)) = selector else {
        return ModelSelection::Unavailable(format!(
            "model `{model}` not selected: the agent offers no model choice over ACP, so it uses its default"
        ));
    };
    let choices: Vec<&acp::SessionConfigSelectOption> = match &select.options {
        acp::SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().collect(),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .collect(),
        _ => Vec::new(),
    };
    let found = choices
        .iter()
        .find(|choice| &*choice.value.0 == model)
        .or_else(|| {
            choices
                .iter()
                .find(|choice| choice.name.eq_ignore_ascii_case(model))
        });
    let Some(choice) = found else {
        let offered: Vec<&str> = choices.iter().map(|choice| &*choice.value.0).collect();
        return ModelSelection::Unavailable(format!(
            "model `{model}` not selected: the agent offers {}, and uses `{}`",
            offered.join(", "),
            select.current_value.0
        ));
    };
    if choice.value == select.current_value {
        return ModelSelection::Selected(choice.value.0.to_string());
    }
    let request = acp::SetSessionConfigOptionRequest::new(
        session.clone(),
        option.id.clone(),
        acp::SessionConfigOptionValue::value_id(choice.value.clone()),
    );
    match connection.send_request(request).block_task().await {
        Ok(_) => ModelSelection::Selected(choice.value.0.to_string()),
        Err(e) => ModelSelection::Unavailable(format!(
            "model `{model}` not selected: the agent refused it ({e}), so it uses its default"
        )),
    }
}

impl HarnessSession for AcpSession {
    async fn prompt(&self, text: &str) -> Result<StopReason, Error> {
        *self.turn.lock().expect("turn lock") = CancellationToken::new();
        let request = acp::PromptRequest::new(
            self.session_id.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new(text))],
        );
        let response = self.connection.send_request(request).block_task().await?;
        Ok(stop_reason(response.stop_reason))
    }

    fn cancel(&self) -> Result<(), Error> {
        self.turn.lock().expect("turn lock").cancel();
        self.connection
            .send_notification(acp::CancelNotification::new(self.session_id.clone()))?;
        Ok(())
    }

    async fn shutdown(self) -> Result<(), Error> {
        let Self {
            close,
            task,
            process,
            _guard,
            ..
        } = self;
        let _ = close.send(());
        // Ending the connection closes the harness's stdin.
        let result = match task.await {
            Ok(result) => result.map_err(Error::from),
            Err(_) => Err(Error::Closed),
        };
        if let Some(process) = process {
            process.wait_or_kill(EXIT_GRACE).await;
        }
        drop(_guard);
        result
    }
}

/// The harness subprocess. Dropping it kills the process and, on Unix, its
/// whole process group, so agents started through wrappers such as `npx` do
/// not outlive the session.
struct AgentProcess {
    child: Child,
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
}

impl AgentProcess {
    fn spawn(spec: &HarnessSpec, cwd: &Path) -> Result<(Self, ChildStdin, ChildStdout), Error> {
        let mut command = Command::new(&spec.command);
        command
            .args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|source| Error::Spawn {
            command: spec.command_line(),
            source,
        })?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        Ok((
            Self {
                #[cfg(unix)]
                group: child
                    .id()
                    .and_then(|id| rustix::process::Pid::from_raw(id.try_into().ok()?)),
                child,
            },
            stdin,
            stdout,
        ))
    }

    /// Waits up to `grace` for the process to exit, then kills it.
    async fn wait_or_kill(mut self, grace: Duration) {
        let _ = tokio::time::timeout(grace, self.child.wait()).await;
        // Drop kills whatever is left, including the rest of the group.
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            // ESRCH just means the group is already gone.
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.start_kill();
    }
}

/// The `session/new` request for `cwd`, with `mcp_servers` and the
/// options' extra roots and `_meta`.
fn new_session_request(
    cwd: &Path,
    servers: &[McpServer],
    options: &SessionOptions,
) -> acp::NewSessionRequest {
    acp::NewSessionRequest::new(cwd)
        .mcp_servers(acp_mcp_servers(servers))
        .additional_directories(options.additional_directories.clone())
        .meta(options.meta.clone())
}

/// `mcp_servers` as ACP servers: HTTP when they have a URL, stdio otherwise.
fn acp_mcp_servers(mcp_servers: &[McpServer]) -> Vec<acp::McpServer> {
    mcp_servers
        .iter()
        .map(|server| {
            if let Some(url) = &server.url {
                let headers = server
                    .headers
                    .iter()
                    .map(|(name, value)| acp::HttpHeader::new(name.clone(), value.clone()))
                    .collect();
                return acp::McpServer::Http(
                    acp::McpServerHttp::new(server.name.clone(), url.clone()).headers(headers),
                );
            }
            let env = server
                .env
                .iter()
                .map(|(name, value)| acp::EnvVariable::new(name.clone(), value.clone()))
                .collect();
            acp::McpServer::Stdio(
                acp::McpServerStdio::new(server.name.clone(), server.command.clone())
                    .args(server.args.clone())
                    .env(env),
            )
        })
        .collect()
}

fn events_from(update: acp::SessionUpdate) -> Vec<Event> {
    match update {
        acp::SessionUpdate::AgentMessageChunk(chunk) => text(&chunk.content)
            .map(Event::AgentMessage)
            .into_iter()
            .collect(),
        acp::SessionUpdate::AgentThoughtChunk(chunk) => text(&chunk.content)
            .map(Event::AgentThought)
            .into_iter()
            .collect(),
        acp::SessionUpdate::ToolCall(call) => {
            let id = call.tool_call_id.0.to_string();
            let mut events = vec![Event::ToolCall(ToolCall {
                id: id.clone(),
                title: call.title,
                kind: tool_kind(call.kind),
                status: tool_status(call.status),
            })];
            events.extend(diffs(&id, &call.content));
            events
        }
        acp::SessionUpdate::ToolCallUpdate(update) => {
            let id = update.tool_call_id.0.to_string();
            let fields = update.fields;
            let content = fields.content.unwrap_or_default();
            let output: Vec<String> = content
                .iter()
                .filter_map(|item| match item {
                    acp::ToolCallContent::Content(c) => text(&c.content),
                    _ => None,
                })
                .collect();
            let mut events = vec![Event::ToolCallUpdate(ToolCallUpdate {
                id: id.clone(),
                title: fields.title,
                status: fields.status.map(tool_status),
                output: (!output.is_empty()).then(|| output.join("\n")),
            })];
            events.extend(diffs(&id, &content));
            events
        }
        acp::SessionUpdate::Plan(plan) => vec![Event::Plan(
            plan.entries
                .into_iter()
                .map(|entry| PlanEntry {
                    content: entry.content,
                    status: match entry.status {
                        acp::PlanEntryStatus::InProgress => PlanStatus::InProgress,
                        acp::PlanEntryStatus::Completed => PlanStatus::Completed,
                        _ => PlanStatus::Pending,
                    },
                })
                .collect(),
        )],
        acp::SessionUpdate::UsageUpdate(usage) => vec![Event::Usage(Usage {
            used_tokens: usage.used,
            context_tokens: usage.size,
            cost: usage.cost.map(|cost| Cost {
                amount: cost.amount,
                currency: cost.currency,
            }),
        })],
        // Echoed user messages, slash commands, modes and session metadata
        // carry nothing a run needs yet.
        _ => Vec::new(),
    }
}

fn text(content: &acp::ContentBlock) -> Option<String> {
    match content {
        acp::ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

fn diffs(tool_call_id: &str, content: &[acp::ToolCallContent]) -> Vec<Event> {
    content
        .iter()
        .filter_map(|item| match item {
            acp::ToolCallContent::Diff(diff) => Some(Event::Diff(FileDiff {
                tool_call_id: tool_call_id.to_string(),
                path: diff.path.clone(),
                old_text: diff.old_text.clone(),
                new_text: diff.new_text.clone(),
            })),
            _ => None,
        })
        .collect()
}

fn tool_kind(kind: acp::ToolKind) -> ToolKind {
    match kind {
        acp::ToolKind::Read => ToolKind::Read,
        acp::ToolKind::Edit => ToolKind::Edit,
        acp::ToolKind::Delete => ToolKind::Delete,
        acp::ToolKind::Move => ToolKind::Move,
        acp::ToolKind::Search => ToolKind::Search,
        acp::ToolKind::Execute => ToolKind::Execute,
        acp::ToolKind::Think => ToolKind::Think,
        acp::ToolKind::Fetch => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

fn tool_status(status: acp::ToolCallStatus) -> ToolStatus {
    match status {
        acp::ToolCallStatus::InProgress => ToolStatus::InProgress,
        acp::ToolCallStatus::Completed => ToolStatus::Completed,
        acp::ToolCallStatus::Failed => ToolStatus::Failed,
        _ => ToolStatus::Pending,
    }
}

fn stop_reason(reason: acp::StopReason) -> StopReason {
    match reason {
        acp::StopReason::MaxTokens => StopReason::MaxTokens,
        acp::StopReason::MaxTurnRequests => StopReason::MaxTurnRequests,
        acp::StopReason::Refusal => StopReason::Refusal,
        acp::StopReason::Cancelled => StopReason::Cancelled,
        _ => StopReason::EndTurn,
    }
}

fn permission_request(request: &acp::RequestPermissionRequest) -> PermissionRequest {
    PermissionRequest {
        tool_call_id: request.tool_call.tool_call_id.0.to_string(),
        title: request.tool_call.fields.title.clone(),
        kind: request.tool_call.fields.kind.map(tool_kind),
    }
}

/// Picks the option matching `decision`, preferring the one-time variant so a
/// decision never outlives this tool call when the agent offers a choice. An
/// agent that offers no matching option gets `Cancelled`, which it must treat
/// as a refusal.
fn select_option(
    options: &[acp::PermissionOption],
    decision: Decision,
) -> acp::RequestPermissionOutcome {
    let preference = match decision {
        Decision::Allow => [
            acp::PermissionOptionKind::AllowOnce,
            acp::PermissionOptionKind::AllowAlways,
        ],
        Decision::Deny => [
            acp::PermissionOptionKind::RejectOnce,
            acp::PermissionOptionKind::RejectAlways,
        ],
    };
    preference
        .iter()
        .find_map(|kind| options.iter().find(|option| option.kind == *kind))
        .map_or(acp::RequestPermissionOutcome::Cancelled, |option| {
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                option.option_id.clone(),
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_new_carries_the_skills_roots_and_meta() {
        let mut meta = acp::Meta::new();
        meta.insert(
            "claudeCode".into(),
            serde_json::json!({"options": {"plugins": [{"type": "local", "path": "/s/agentux"}]}}),
        );
        let options = SessionOptions {
            additional_directories: vec![PathBuf::from("/s")],
            meta: Some(meta),
            ..SessionOptions::default()
        };
        let request =
            serde_json::to_value(new_session_request(Path::new("/w"), &[], &options)).unwrap();
        assert_eq!(request["additionalDirectories"], serde_json::json!(["/s"]));
        assert_eq!(
            request["_meta"]["claudeCode"]["options"]["plugins"][0]["path"],
            "/s/agentux"
        );
        // Without skills, neither is sent.
        let plain = serde_json::to_value(new_session_request(
            Path::new("/w"),
            &[],
            &SessionOptions::default(),
        ))
        .unwrap();
        assert!(
            plain.get("additionalDirectories").is_none() && plain.get("_meta").is_none(),
            "{plain}"
        );
    }

    fn option(id: &str, kind: acp::PermissionOptionKind) -> acp::PermissionOption {
        acp::PermissionOption::new(id.to_string(), id, kind)
    }

    fn selected(outcome: acp::RequestPermissionOutcome) -> Option<String> {
        match outcome {
            acp::RequestPermissionOutcome::Selected(selected) => {
                Some(selected.option_id.0.to_string())
            }
            _ => None,
        }
    }

    #[test]
    fn permission_decisions_prefer_one_time_options() {
        use acp::PermissionOptionKind::*;
        let all = [
            option("always", AllowAlways),
            option("once", AllowOnce),
            option("reject-always", RejectAlways),
            option("reject", RejectOnce),
        ];
        assert_eq!(
            selected(select_option(&all, Decision::Allow)).as_deref(),
            Some("once")
        );
        assert_eq!(
            selected(select_option(&all, Decision::Deny)).as_deref(),
            Some("reject")
        );
        assert_eq!(
            selected(select_option(&all[..1], Decision::Allow)).as_deref(),
            Some("always")
        );
        assert_eq!(selected(select_option(&all[..2], Decision::Deny)), None);
    }

    #[tokio::test]
    async fn authenticate_runs_only_for_advertised_agent_methods() {
        use std::sync::atomic::AtomicUsize;

        let authed = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&authed);
        let (transport, _agent) = agentux_fake_agent::spawn_with(
            agentux_fake_agent::script(|_| async { Ok(acp::StopReason::EndTurn) }),
            agentux_fake_agent::Setup {
                auth_methods: vec![acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
                    "api-key", "API key",
                ))],
                require_auth: Some("api-key".into()),
                on_authenticate: Box::new(move |m| seen.lock().unwrap().push(m.to_string())),
                ..Default::default()
            },
        );
        let deny = crate::permission_handler(|_| async { Decision::Deny });
        let err = match AcpSession::connect_with(
            transport,
            Path::new("/w"),
            &SessionOptions::default(),
            deny.clone(),
        )
        .await
        {
            Ok(_) => panic!("expected authentication error without authenticate option"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("Authentication"), "{err}");

        let (transport, _agent) = agentux_fake_agent::spawn_with(
            agentux_fake_agent::script(|_| async { Ok(acp::StopReason::EndTurn) }),
            agentux_fake_agent::Setup {
                auth_methods: vec![acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
                    "api-key", "API key",
                ))],
                require_auth: Some("api-key".into()),
                on_authenticate: Box::new({
                    let authed = Arc::clone(&authed);
                    move |m| authed.lock().unwrap().push(m.to_string())
                }),
                ..Default::default()
            },
        );
        let (session, _events) = AcpSession::connect_with(
            transport,
            Path::new("/w"),
            &SessionOptions {
                authenticate: Some("api-key".into()),
                ..SessionOptions::default()
            },
            deny.clone(),
        )
        .await
        .expect("should authenticate and open session");
        assert_eq!(*authed.lock().unwrap(), ["api-key"]);
        let _ = session.shutdown().await;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let (transport, _agent) = agentux_fake_agent::spawn_with(
            agentux_fake_agent::script(|_| async { Ok(acp::StopReason::EndTurn) }),
            agentux_fake_agent::Setup {
                auth_methods: vec![acp::AuthMethod::Terminal(acp::AuthMethodTerminal::new(
                    "api-key", "API key",
                ))],
                on_authenticate: Box::new(move |_| {
                    calls_cb.fetch_add(1, Ordering::SeqCst);
                }),
                ..Default::default()
            },
        );
        let (session, _events) = AcpSession::connect_with(
            transport,
            Path::new("/w"),
            &SessionOptions {
                authenticate: Some("api-key".into()),
                ..SessionOptions::default()
            },
            deny,
        )
        .await
        .expect("terminal auth methods should not block or be sent");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let _ = session.shutdown().await;
    }

    #[tokio::test]
    async fn authenticates_if_refused_only_when_the_agent_refuses() {
        // (the agent wants a sign-in, session to load, requests expected)
        for (required, load, expected) in [
            (true, None, 1),
            (true, Some("s1"), 1),
            (false, None, 0),
            (false, Some("s1"), 0),
        ] {
            let authed = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&authed);
            let (transport, _agent) = agentux_fake_agent::spawn_with(
                agentux_fake_agent::script(|_| async { Ok(acp::StopReason::EndTurn) }),
                agentux_fake_agent::Setup {
                    load_session: true,
                    auth_methods: vec![acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
                        "api-key", "API key",
                    ))],
                    require_auth: required.then(|| "api-key".into()),
                    on_authenticate: Box::new(move |m| seen.lock().unwrap().push(m.to_string())),
                    ..Default::default()
                },
            );
            let options = SessionOptions {
                authenticate_if_refused: Some("api-key".into()),
                load: load.map(str::to_string),
                ..SessionOptions::default()
            };
            let deny = crate::permission_handler(|_| async { Decision::Deny });
            let (session, _events) =
                AcpSession::connect_with(transport, Path::new("/w"), &options, deny)
                    .await
                    .unwrap_or_else(|e| panic!("required {required}, load {load:?}: {e}"));
            assert_eq!(*authed.lock().unwrap(), vec!["api-key"; expected]);
            let _ = session.shutdown().await;
        }
    }
}
