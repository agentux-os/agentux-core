//! The API: newline-delimited JSON-RPC 2.0 over a Unix domain socket.
//! See `docs/api.md`.

use std::future::Future;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use agentux_api::rpc::{self, code, method};
use agentux_api::{Event, rpc::Request, rpc::Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::engine::{Engine, Error};
use crate::terminal::{Chunk, Term};

/// Binds `socket` and serves the API until `shutdown` completes.
///
/// The socket's directory is created with mode 0700 and the socket itself
/// gets 0600: the API is for the local user only. A stale socket file left by
/// a crashed daemon is replaced; a live one is an error.
pub async fn serve(
    engine: Engine,
    socket: &Path,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let listener = bind(socket).await?;
    tokio::pin!(shutdown);
    let mut connections = Vec::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                connections.retain(|c: &JoinHandle<()>| !c.is_finished());
                connections.push(tokio::spawn(connection(engine.clone(), stream)));
            }
            () = &mut shutdown => break,
        }
    }
    for connection in connections {
        connection.abort();
    }
    let _ = std::fs::remove_file(socket);
    Ok(())
}

async fn bind(socket: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another agentuxd is listening on {}", socket.display()),
            ));
        }
        std::fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves one client. Responses and event notifications share one writer, so
/// lines never interleave.
async fn connection(engine: Engine, stream: UnixStream) {
    let (reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let write = tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    let mut subscription: Option<JoinHandle<()>> = None;
    // Terminals this connection streams, and those it opened (closed when
    // it goes away).
    let mut streams: Vec<JoinHandle<()>> = Vec::new();
    let mut opened: Vec<Arc<Term>> = Vec::new();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let request = match serde_json::from_str::<Value>(&line) {
            Err(e) => Err(Response::err(
                Value::Null,
                rpc::Error::new(code::PARSE_ERROR, e.to_string()),
            )),
            Ok(value) => {
                let id = value.get("id").cloned().unwrap_or(Value::Null);
                serde_json::from_value::<Request>(value).map_err(|e| {
                    Response::err(id, rpc::Error::new(code::INVALID_REQUEST, e.to_string()))
                })
            }
        };
        let request = match request {
            Ok(request) if request.jsonrpc == rpc::VERSION => request,
            Ok(request) => {
                let error = rpc::Error::new(code::INVALID_REQUEST, "jsonrpc must be \"2.0\"");
                send(
                    &tx,
                    &Response::err(request.id.unwrap_or(Value::Null), error),
                );
                continue;
            }
            Err(response) => {
                send(&tx, &response);
                continue;
            }
        };

        if request.method == method::EVENTS_SUBSCRIBE {
            let result = parse_or_default::<rpc::Subscribe>(request.params)
                .and_then(|params| subscribe(&engine, params, tx.clone()));
            match result {
                Ok((subscribed, task)) => {
                    // The task only sends once it holds the response's place
                    // in the queue (it is spawned after this send).
                    reply(&tx, request.id, Ok(subscribed));
                    if let Some(old) = subscription.replace(tokio::spawn(task)) {
                        old.abort();
                    }
                }
                Err(e) => reply::<()>(&tx, request.id, Err(e)),
            }
            continue;
        }

        if request.method == method::TERMINALS_OPEN || request.method == method::TERMINALS_ATTACH {
            let term = if request.method == method::TERMINALS_OPEN {
                parse::<rpc::OpenTerminal>(request.params)
                    .and_then(|params| engine.open_terminal(params).map_err(rpc_error))
                    .inspect(|term| opened.push(Arc::clone(term)))
            } else {
                parse::<rpc::TerminalRef>(request.params)
                    .and_then(|params| engine.terminal(&params.terminal_id).map_err(rpc_error))
            };
            match term {
                Ok(term) => {
                    // As for subscriptions: output follows the response.
                    reply(&tx, request.id, Ok(term.info()));
                    streams.retain(|s| !s.is_finished());
                    streams.push(tokio::spawn(stream_terminal(term, tx.clone())));
                }
                Err(e) => reply::<()>(&tx, request.id, Err(e)),
            }
            continue;
        }

        let result = handle(&engine, &request.method, request.params).await;
        reply(&tx, request.id, result);
    }

    if let Some(task) = subscription {
        task.abort();
    }
    for stream in streams {
        stream.abort();
    }
    for term in opened {
        term.close();
    }
    drop(tx);
    let _ = write.await;
}

/// A sandboxed session's own bus socket (ADR 0024): `bus.hello` and
/// `bus.call` with that session's token, and nothing else of the daemon's
/// API.
pub(crate) async fn serve_session_bus(engine: Engine, listener: UnixListener, session_id: String) {
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(session_bus_connection(
            engine.clone(),
            stream,
            session_id.clone(),
        ));
    }
}

async fn session_bus_connection(engine: Engine, stream: UnixStream, session_id: String) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Err(e) => Response::err(
                Value::Null,
                rpc::Error::new(code::PARSE_ERROR, e.to_string()),
            ),
            Ok(request) => {
                let id = request.id.clone().unwrap_or(Value::Null);
                match session_bus_call(&engine, &session_id, &request.method, request.params).await
                {
                    Ok(value) => Response::ok(id, value),
                    Err(e) => Response::err(id, e),
                }
            }
        };
        let Ok(mut text) = serde_json::to_string(&response) else {
            break;
        };
        text.push('\n');
        if writer.write_all(text.as_bytes()).await.is_err() {
            break;
        }
    }
}

async fn session_bus_call(
    engine: &Engine,
    session_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, rpc::Error> {
    let own = |token: &str| {
        if engine.token_session(token).as_deref() == Some(session_id) {
            Ok(())
        } else {
            Err(rpc::Error::new(
                code::INVALID_PARAMS,
                "this socket only serves its own session's bus token",
            ))
        }
    };
    match method {
        method::BUS_HELLO => {
            let params: agentux_bus::BridgeHello = parse(params)?;
            own(&params.session_token)?;
            to_value(engine.bus_hello(&params.session_token))
        }
        method::BUS_CALL => {
            let params: agentux_bus::BridgeCall = parse(params)?;
            own(&params.session_token)?;
            to_value(engine.bus_call(&params.session_token, params.call).await)
        }
        _ => Err(rpc::Error::new(
            code::METHOD_NOT_FOUND,
            format!("{method:?} is not served on a session's bus socket"),
        )),
    }
}

async fn handle(engine: &Engine, method: &str, params: Value) -> Result<Value, rpc::Error> {
    match method {
        method::PROJECTS_REGISTER => {
            let params: rpc::RegisterProject = parse(params)?;
            to_value(engine.register_project(&params.path).await)
        }
        method::PROJECTS_LIST => to_value(engine.projects()),
        method::PROJECTS_DESCRIBE => {
            let params: rpc::DescribeProject = parse(params)?;
            to_value(engine.describe_project(&params.project_id))
        }
        method::RUNS_START => to_value(engine.start_run(parse(params)?)),
        method::HARNESSES_LIST => to_value(Ok(engine.harnesses().await)),
        method::HARNESS_INVENTORY_REPLACE => {
            let params: rpc::HarnessInventory = parse(params)?;
            to_value(
                engine
                    .store()
                    .write(|tx| {
                        tx.observe_harness_inventory(
                            &params.harnesses,
                            &jiff::Timestamp::now().to_string(),
                        )
                    })
                    .map_err(Error::from),
            )
        }
        method::COMMAND_PROJECTION_UPDATE => {
            let update: rpc::CommandProjectionUpdate = parse(params)?;
            to_value(
                engine
                    .store()
                    .write(|tx| tx.update_command_projection(&update))
                    .map_err(Error::from),
            )
        }
        method::ARTIFACTS_READ_CHUNK => {
            let request: rpc::ReadArtifactChunk = parse(params)?;
            to_value(engine.read_artifact_chunk(&request))
        }
        method::COMMANDS_INTERRUPT_UNFINISHED => {
            let params: rpc::InterruptUnfinishedCommands = parse(params)?;
            to_value(
                engine
                    .store()
                    .write(|tx| tx.interrupt_unfinished_commands(&params.organization_id))
                    .map_err(Error::from),
            )
        }
        method::NODE_STATE_REPLACE => {
            let params: rpc::NodeStateReplace = parse(params)?;
            to_value(
                engine
                    .store()
                    .write(|tx| tx.replace_node_state(&params.node))
                    .map_err(Error::from),
            )
        }
        method::NODE_ALERT_INVENTORY_REPLACE => {
            let params: rpc::NodeAlertInventory = parse(params)?;
            to_value(
                engine
                    .store()
                    .write(|tx| tx.replace_node_alert_inventory(&params.alerts))
                    .map_err(Error::from),
            )
        }
        method::HARNESSES_TEST => to_value(engine.test_harness(parse(params)?).await),
        method::PREFERENCES_GET => to_value(engine.get_prefs()),
        method::PREFERENCES_SET => {
            let params: rpc::AgentPrefs = parse(params)?;
            to_value(engine.set_prefs(&params))
        }
        method::LIMITS_LIST => to_value(engine.limits()),
        method::TOOLS_LIST => {
            let params: rpc::ListTools = parse_or_default(params)?;
            to_value(engine.tools(params.project_id.as_deref()))
        }
        method::LIMITS_CLEAR => {
            let params: rpc::ClearLimit = parse(params)?;
            to_value(engine.clear_limit(&params))
        }
        method::RUNS_LIST => {
            let params: rpc::ListRuns = parse_or_default(params)?;
            to_value(engine.runs(params.project_id.as_deref()))
        }
        method::RUNS_GET => {
            let params: rpc::RunRef = parse(params)?;
            to_value(
                engine
                    .run(&params.run_id)
                    .and_then(|(run, attempts, requests)| {
                        Ok(rpc::RunDetail {
                            sessions: engine.sessions(Some(&run.id))?,
                            run,
                            attempts,
                            requests,
                        })
                    }),
            )
        }
        method::RUNS_EVENTS => to_value(engine.run_events(parse(params)?)),
        method::SNAPSHOT_SOURCE_CAPTURE => {
            let params: rpc::SnapshotSourceCapture = parse(params)?;
            if params.organization_id.trim().is_empty() || params.node_id.trim().is_empty() {
                return Err(rpc::Error::new(
                    code::INVALID_PARAMS,
                    "organizationId and nodeId are required",
                ));
            }
            to_value(
                engine
                    .store()
                    .read(|tx| {
                        tx.capture_checkpoint_sources_for_node(
                            &params.organization_id,
                            Some(&params.node_id),
                            agentux_store::now_ms(),
                        )
                    })
                    .map_err(Error::from),
            )
        }
        method::SNAPSHOT_MATERIALIZE => {
            let materialization: rpc::SnapshotMaterialization = parse(params)?;
            let snapshot = agentux_store::snapshot::MaterializedSnapshot {
                organization_id: materialization.organization_id.clone(),
                node_id: materialization.node_id.clone(),
                checkpoint_id: materialization.checkpoint_id.clone(),
                snapshot_id: materialization.snapshot_id.clone(),
                captured_event_head: materialization.captured_event_head,
                created_at_ms: materialization.created_at_ms,
                expires_at_ms: materialization.expires_at_ms,
                payload: materialization.payload,
            };
            let binding = rpc::SnapshotBinding {
                organization_id: materialization.organization_id,
                node_id: materialization.node_id,
                checkpoint_id: materialization.checkpoint_id,
                snapshot_id: materialization.snapshot_id,
                captured_event_head: materialization.captured_event_head,
                high_water_sequence: materialization.high_water_sequence,
            };
            to_value(
                engine
                    .store()
                    .write(|tx| {
                        tx.materialize_snapshot(&snapshot)?;
                        tx.bind_snapshot(&binding)
                    })
                    .map_err(Error::from),
            )
        }
        method::SNAPSHOT_GET => {
            let request: rpc::SnapshotBindingRef = parse(params)?;
            if request.organization_id.trim().is_empty()
                || request.node_id.trim().is_empty()
                || request.checkpoint_id.trim().is_empty()
            {
                return Err(rpc::Error::new(
                    code::INVALID_PARAMS,
                    "organizationId, nodeId, and checkpointId are required",
                ));
            }
            to_value(
                engine
                    .store()
                    .read(
                        |tx| -> agentux_store::Result<Option<rpc::SnapshotMaterialization>> {
                            let now = agentux_store::now_ms();
                            let Some(binding) = tx.snapshot_binding(
                                &request.organization_id,
                                &request.node_id,
                                &request.checkpoint_id,
                            )?
                            else {
                                return Ok(None);
                            };
                            Ok(tx
                                .snapshot_materialization(
                                    &request.organization_id,
                                    &request.node_id,
                                    &request.checkpoint_id,
                                    now,
                                )?
                                .map(|snapshot| rpc::SnapshotMaterialization {
                                    organization_id: snapshot.organization_id,
                                    node_id: snapshot.node_id,
                                    checkpoint_id: snapshot.checkpoint_id,
                                    snapshot_id: snapshot.snapshot_id,
                                    captured_event_head: snapshot.captured_event_head,
                                    created_at_ms: snapshot.created_at_ms,
                                    expires_at_ms: snapshot.expires_at_ms,
                                    high_water_sequence: binding.high_water_sequence,
                                    payload: snapshot.payload,
                                }))
                        },
                    )
                    .map_err(Error::from),
            )
        }
        method::SNAPSHOT_BINDING_GET => {
            let request: rpc::SnapshotBindingRef = parse(params)?;
            if request.organization_id.trim().is_empty()
                || request.node_id.trim().is_empty()
                || request.checkpoint_id.trim().is_empty()
            {
                return Err(rpc::Error::new(
                    code::INVALID_PARAMS,
                    "organizationId, nodeId, and checkpointId are required",
                ));
            }
            to_value(
                engine
                    .store()
                    .read(|tx| {
                        tx.snapshot_binding(
                            &request.organization_id,
                            &request.node_id,
                            &request.checkpoint_id,
                        )
                    })
                    .map_err(Error::from),
            )
        }
        method::SESSIONS_PROMPT => {
            let params: rpc::PromptSession = parse(params)?;
            if params.interrupt {
                to_value(engine.interrupt_session(&params.session_id, &params.text))
            } else {
                to_value(engine.prompt_session(&params.session_id, &params.text))
            }
        }
        method::BUS_POST => to_value(engine.bus_post(parse(params)?)),
        method::HELPER_ASK => to_value(engine.ask_helper(parse(params)?).await),
        method::INTAKE_DRAFT => to_value(engine.draft_intake(parse(params)?).await),
        method::SESSIONS_LIST => {
            let params: rpc::ListSessions = parse_or_default(params)?;
            to_value(engine.sessions(params.run_id.as_deref()))
        }
        method::RUNS_CANCEL => {
            let params: rpc::RunRef = parse(params)?;
            to_value(engine.cancel(&params.run_id))
        }
        method::REQUESTS_LIST => {
            let params: rpc::ListRequests = parse_or_default(params)?;
            to_value(engine.requests(params.pending))
        }
        method::REQUESTS_APPROVE => {
            let params: rpc::Resolve = parse(params)?;
            to_value(engine.approve(&params.request_id, params.answer.as_deref()))
        }
        method::REQUESTS_DENY => {
            let params: rpc::Resolve = parse(params)?;
            to_value(engine.deny(&params.request_id, params.answer.as_deref()))
        }
        method::TERMINALS_WRITE => {
            let params: rpc::WriteTerminal = parse(params)?;
            to_value(engine.write_terminal(&params))
        }
        method::TERMINALS_RESIZE => {
            let params: rpc::ResizeTerminal = parse(params)?;
            to_value(engine.resize_terminal(&params))
        }
        method::TERMINALS_CLOSE => {
            let params: rpc::TerminalRef = parse(params)?;
            to_value(engine.close_terminal(&params.terminal_id))
        }
        method::TERMINALS_LIST => {
            let params: rpc::ListTerminals = parse_or_default(params)?;
            to_value(Ok(engine.terminals(&params)))
        }
        method::BUS_LIST => {
            let params: rpc::ListBus = parse(params)?;
            to_value(engine.bus_list(&params.run_id))
        }
        // The bridge behind `aux bus-stdio`. A `bus.call` can wait minutes
        // (ask_human), which holds up later requests on this connection, so
        // the bridge sends each call on a connection of its own.
        method::BUS_HELLO => {
            let params: agentux_bus::BridgeHello = parse(params)?;
            to_value(engine.bus_hello(&params.session_token))
        }
        method::BUS_CALL => {
            let params: agentux_bus::BridgeCall = parse(params)?;
            to_value(engine.bus_call(&params.session_token, params.call).await)
        }
        _ => Err(rpc::Error::new(
            code::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        )),
    }
}

/// Prepares a subscription: listens for live events first, then reads what
/// is already persisted, so nothing committed in between is lost. The
/// returned task forwards events in `seq` order without duplicates.
fn subscribe(
    engine: &Engine,
    params: rpc::Subscribe,
    tx: mpsc::UnboundedSender<String>,
) -> Result<(rpc::Subscribed, impl Future<Output = ()> + use<>), rpc::Error> {
    let store = engine.store().clone();
    let mut live = store.subscribe();
    let run_id = params.run_id;
    let (head, backlog) = store
        .read(|t| {
            let head = t.last_event_seq()?;
            let backlog = match params.since {
                Some(since) => t.events_since(since, run_id.as_deref())?,
                None => Vec::new(),
            };
            Ok::<_, Error>((head, backlog))
        })
        .map_err(rpc_error)?;

    let task = async move {
        let mut last = params.since.unwrap_or(head);
        let forward = |event: &Event, last: &mut i64| -> bool {
            if event.seq <= *last {
                return true;
            }
            *last = event.seq;
            if run_id.is_some() && event.run_id != run_id {
                return true;
            }
            notify(&tx, event)
        };
        for event in &backlog {
            if !forward(event, &mut last) {
                return;
            }
        }
        // The backlog holds every event up to `head` (read in the same
        // transaction), so the replay is complete up to there.
        if params.since.is_some() {
            last = last.max(head);
        }
        if !notify_replay_done(&tx, last) {
            return;
        }
        loop {
            match live.recv().await {
                Ok(event) => {
                    if !forward(&event, &mut last) {
                        return;
                    }
                }
                // Too slow to keep up: catch up from the database.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let Ok(missed) = store.read(|t| t.events_since(last, run_id.as_deref())) else {
                        return;
                    };
                    for event in &missed {
                        if !forward(event, &mut last) {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    };
    Ok((rpc::Subscribed { seq: head }, task))
}

/// Sends a terminal's scrollback, then its output as it comes, as
/// `terminal_output` notifications, and finally `terminal_exit`.
async fn stream_terminal(term: Arc<Term>, tx: mpsc::UnboundedSender<String>) {
    let terminal_id = term.info().terminal_id;
    let (scrollback, exit, mut live) = term.subscribe();
    drop(term);
    if !scrollback.is_empty() && !notify_output(&tx, &terminal_id, &scrollback) {
        return;
    }
    if let Some(code) = exit {
        notify_exit(&tx, &terminal_id, code);
        return;
    }
    loop {
        match live.recv().await {
            Ok(Chunk::Output(bytes)) => {
                if !notify_output(&tx, &terminal_id, &bytes) {
                    return;
                }
            }
            Ok(Chunk::Exit(code)) => {
                notify_exit(&tx, &terminal_id, code);
                return;
            }
            // The client is too slow; what it missed is gone (a terminal
            // redraws anyway).
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn notify_output(tx: &mpsc::UnboundedSender<String>, terminal_id: &str, bytes: &[u8]) -> bool {
    let params = rpc::TerminalOutput {
        terminal_id: terminal_id.to_string(),
        data: agentux_api::encode_bytes(bytes),
    };
    send_notification(tx, method::TERMINAL_OUTPUT, &params)
}

fn notify_exit(tx: &mpsc::UnboundedSender<String>, terminal_id: &str, code: Option<i32>) {
    let params = rpc::TerminalExit {
        terminal_id: terminal_id.to_string(),
        code,
    };
    send_notification(tx, method::TERMINAL_EXIT, &params);
}

fn send_notification<P: Serialize>(
    tx: &mpsc::UnboundedSender<String>,
    method: &str,
    params: &P,
) -> bool {
    let notification = rpc::Notification {
        jsonrpc: rpc::VERSION.into(),
        method: method.into(),
        params: serde_json::to_value(params).unwrap_or(Value::Null),
    };
    match serde_json::to_string(&notification) {
        Ok(line) => tx.send(line).is_ok(),
        Err(_) => true,
    }
}

fn notify(tx: &mpsc::UnboundedSender<String>, event: &Event) -> bool {
    let notification = rpc::Notification {
        jsonrpc: rpc::VERSION.into(),
        method: method::EVENT.into(),
        params: serde_json::to_value(event).unwrap_or(Value::Null),
    };
    match serde_json::to_string(&notification) {
        Ok(line) => tx.send(line).is_ok(),
        Err(_) => true,
    }
}

fn notify_replay_done(tx: &mpsc::UnboundedSender<String>, seq: i64) -> bool {
    let notification = rpc::Notification {
        jsonrpc: rpc::VERSION.into(),
        method: method::REPLAY_DONE.into(),
        params: serde_json::to_value(rpc::ReplayDone { seq }).unwrap_or(Value::Null),
    };
    match serde_json::to_string(&notification) {
        Ok(line) => tx.send(line).is_ok(),
        Err(_) => true,
    }
}

fn reply<T: Serialize>(
    tx: &mpsc::UnboundedSender<String>,
    id: Option<Value>,
    result: Result<T, rpc::Error>,
) {
    // Notifications (no id) get no response.
    let Some(id) = id else { return };
    let response = match result.and_then(|v| {
        serde_json::to_value(v).map_err(|e| rpc::Error::new(code::INTERNAL_ERROR, e.to_string()))
    }) {
        Ok(value) => Response::ok(id, value),
        Err(error) => Response::err(id, error),
    };
    send(tx, &response);
}

fn send(tx: &mpsc::UnboundedSender<String>, response: &Response) {
    if let Ok(line) = serde_json::to_string(response) {
        let _ = tx.send(line);
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, rpc::Error> {
    serde_json::from_value(params).map_err(|e| rpc::Error::new(code::INVALID_PARAMS, e.to_string()))
}

fn parse_or_default<T: DeserializeOwned + Default>(params: Value) -> Result<T, rpc::Error> {
    if params.is_null() {
        Ok(T::default())
    } else {
        parse(params)
    }
}

fn to_value<T: Serialize>(result: Result<T, Error>) -> Result<Value, rpc::Error> {
    let value = result.map_err(rpc_error)?;
    serde_json::to_value(value).map_err(|e| rpc::Error::new(code::INTERNAL_ERROR, e.to_string()))
}

fn rpc_error(e: Error) -> rpc::Error {
    let code = match &e {
        Error::NotFound(_) => code::NOT_FOUND,
        Error::Conflict(_) => code::CONFLICT,
        Error::InvalidProject(_) => code::INVALID_PROJECT,
        Error::InvalidParams(_) => code::INVALID_PARAMS,
        Error::Unauthorized(_) => code::UNAUTHORIZED,
        Error::Internal(_) => code::INTERNAL_ERROR,
    };
    rpc::Error::new(code, e.to_string())
}
