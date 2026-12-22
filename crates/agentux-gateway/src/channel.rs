//! The command connection: the node dials Command's
//! `/v1/protocol/connect?nodeId=<id>` (WebSocket, its bearer token) and
//! answers the commands that come over it ([`crate::commands::handle`]).
//! Every few seconds it also runs the held commands someone at the node
//! decided on. It reconnects with backoff, and runs never depend on it.
//!
//! Commands run in a worker, one at a time and in order, while the
//! connection keeps being read: a slow command (`run.start` registers a
//! project and starts a run) does not leave pings unanswered or a close
//! unnoticed. Why a connection ended is logged.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::NodeConfig;
use crate::commands::{self, Answers, Pending};
use crate::policy::Policy;

/// What the command connection reports to the gateway's main loop.
pub enum Out {
    /// An event to send to Command: method and payload.
    Event {
        method: String,
        payload: Value,
        /// Present for command completions; the worker removes the durable
        /// pending result only after Core has committed it to the event outbox.
        completion_ack: Option<(String, oneshot::Sender<Result<(), String>>)>,
    },
    Log(String),
    Resume {
        after: i64,
        id: Value,
        reply: oneshot::Sender<Value>,
    },
    /// `node.events.ack`; `checkpoint_id` for a `snapshot_checkpoint` ACK.
    Acknowledge {
        through: i64,
        checkpoint_id: Option<String>,
        id: Value,
        reply: oneshot::Sender<Value>,
    },
    /// One `node.snapshot` page request.
    Snapshot {
        params: Value,
        id: Value,
        reply: oneshot::Sender<Value>,
    },
}

/// How the node takes commands.
pub struct CommandOptions {
    pub policy: Policy,
    /// Where held commands wait ([`crate::commands::pending_path`]). The
    /// answers given by commandId are kept beside it
    /// ([`crate::commands::answers_dir`]).
    pub pending: PathBuf,
    /// The capabilities Command accepted, kept current by the event loop;
    /// [`crate::run`] connects it.
    pub accepted: crate::Negotiated,
    /// `node.json`, where the keys a `node.keys` command carries are kept
    /// ([`crate::config_path`]). Without it they last until the process
    /// ends.
    pub config_path: Option<PathBuf>,
    /// Shared flag set when the gateway enters draining state: refuses new
    /// `run.start` commands while keeping active-run commands working.
    pub draining: Arc<AtomicBool>,
}

/// `wss://command/v1/protocol/connect?nodeId=...` from the config's URL.
pub fn connect_url(config: &NodeConfig) -> String {
    let base = config.command_url.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    let node: String = config
        .node_id
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect();
    format!("{base}/v1/protocol/connect?nodeId={node}")
}

/// Keeps the command connection up until the task is dropped.
pub async fn command_loop(
    mut config: NodeConfig,
    socket: PathBuf,
    options: CommandOptions,
    out: UnboundedSender<Out>,
) {
    let mut pending = Pending::new(options.pending.clone());
    let mut answers = Answers::open(commands::answers_dir(&options.pending));
    let mut backoff = Duration::from_secs(5);
    let mut said_down = false;
    // Once per process, before any command runs: what an earlier process
    // left executing is interrupted, not running.
    let mut took_over = false;
    loop {
        let mut client = match agentux_api::Client::connect(&socket).await {
            Ok(client) => client,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        if !took_over {
            match client
                .interrupt_unfinished_commands(&config.organization_id)
                .await
            {
                Ok(ids) => {
                    took_over = true;
                    if !ids.is_empty() {
                        let _ = out.send(Out::Log(format!(
                            "{} command(s) left executing by an earlier gateway are interrupted: {}",
                            ids.len(),
                            ids.join(", ")
                        )));
                    }
                }
                Err(e) => {
                    let _ = out.send(Out::Log(format!(
                        "cannot take over unfinished commands ({e}); trying again in 5 s"
                    )));
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }
        }
        // The certificate and credential as on disk: the gateway renews the
        // one and may delete the other.
        if let Some(path) = &options.config_path
            && let Ok(Some(saved)) = crate::load_config(path)
        {
            config.certificate = saved.certificate;
            config.token = saved.token;
        }
        let request = match connect_url(&config).into_client_request() {
            Ok(mut request) => {
                if !config.token.is_empty()
                    && let Ok(value) = format!("Bearer {}", config.token).parse()
                {
                    request.headers_mut().insert("Authorization", value);
                }
                request
            }
            Err(e) => {
                let _ = out.send(Out::Log(format!("bad Command URL for commands: {e}")));
                return;
            }
        };
        let tls = match crate::certificate::tls_config(&config) {
            Ok(config) => tokio_tungstenite::Connector::Rustls(config),
            Err(e) => {
                let _ = out.send(Out::Log(format!("no TLS for commands: {e}")));
                return;
            }
        };
        let ws = match tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,
            false,
            Some(tls),
        )
        .await
        {
            Ok((ws, response)) => {
                let named = response
                    .headers()
                    .get(auxp::INSTANCE_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                if let Some(pinned) = &config.command_instance_id
                    && named.as_deref() != Some(pinned.as_str())
                {
                    let _ = out.send(Out::Log(format!(
                        "{}: the command connection answers as {}, this node enrolled with {pinned}; taking no commands",
                        crate::INSTANCE_MISMATCH,
                        named.as_deref().unwrap_or("an unknown server")
                    )));
                    tokio::time::sleep(Duration::from_secs(300)).await;
                    continue;
                }
                ws
            }
            Err(e) => {
                if !said_down {
                    let _ = out.send(Out::Log(format!(
                        "no command connection to Command ({e}); retrying"
                    )));
                    said_down = true;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        backoff = Duration::from_secs(5);
        said_down = false;
        let _ = out.send(Out::Log("command connection to Command open".into()));
        let (mut write, mut read) = ws.split();
        let (jobs, jobs_rx) = mpsc::unbounded_channel::<Value>();
        let (done_tx, mut done) = mpsc::unbounded_channel::<commands::Handled>();
        let worker = tokio::spawn(worker(
            client,
            config.clone(),
            options.config_path.clone(),
            options.policy.clone(),
            options.accepted.clone(),
            options.draining.clone(),
            pending,
            answers,
            jobs_rx,
            done_tx,
            out.clone(),
        ));
        let reason = loop {
            tokio::select! {
                message = read.next() => {
                    let text = match message {
                        Some(Ok(Message::Close(frame))) => break match frame {
                            Some(frame) => format!("closed by Command: {} {}", u16::from(frame.code), frame.reason),
                            None => "closed by Command".to_string(),
                        },
                        None => break "the connection ended".to_string(),
                        Some(Err(e)) => break format!("read error: {e}"),
                        Some(Ok(message)) if message.is_text() => message.to_text().unwrap_or_default().to_string(),
                        Some(Ok(_)) => continue,
                    };
                    let Ok(request) = serde_json::from_str::<Value>(&text) else { continue };
                    if request.get("method").is_none() || request.get("id").is_none() {
                        continue;
                    }
                    let _ = jobs.send(request);
                }
                Some(handled) = done.recv() => {
                    let response = if let Some(command) = handled.gateway_command {
                        let (reply, result) = oneshot::channel();
                        let id = handled.response.get("id").cloned().unwrap_or(Value::Null);
                        let command = match command {
                            commands::GatewayCommand::Resume { after } => Some(Out::Resume { after, id, reply }),
                            commands::GatewayCommand::Acknowledge { through, checkpoint_id } => Some(Out::Acknowledge { through, checkpoint_id, id, reply }),
                            commands::GatewayCommand::Snapshot { params } => Some(Out::Snapshot { params, id, reply }),
                            // The worker keeps the keys itself.
                            commands::GatewayCommand::Keys { .. } => None,
                        };
                        match command {
                            Some(command) => {
                                let _ = out.send(command);
                                result.await.unwrap_or(handled.response)
                            }
                            None => handled.response,
                        }
                    } else {
                        handled.response
                    };
                    if let Err(e) = write.send(Message::text(response.to_string())).await {
                        break format!("write error: {e}");
                    }
                    if let Some((method, payload)) = handled.event {
                        let _ = out.send(Out::Event {
                            method,
                            payload,
                            completion_ack: None,
                        });
                    }
                }
            }
        };
        // The worker finishes the command it is on; an answer it gives after
        // the connection ended is lost, and Command's resend of the same
        // commandId gets it from `answers`.
        drop(jobs);
        (pending, answers, config) = match worker.await {
            Ok(state) => state,
            Err(_) => (
                Pending::new(options.pending.clone()),
                Answers::open(commands::answers_dir(&options.pending)),
                config,
            ),
        };
        let _ = out.send(Out::Log(format!(
            "command connection closed ({reason}); reconnecting"
        )));
    }
}

/// Refuses a new `run.start` command while the node is draining.
fn draining_response(request: &Value) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": request.get("id").cloned().unwrap_or(Value::Null),
        "error": {
            "code": commands::DENIED,
            "message": "node is draining and cannot start new runs"
        }
    })
}

/// Runs a connection's commands in order, and the commands someone at the
/// node decided on every few seconds; gives its state back when the
/// connection's job channel closes.
#[allow(clippy::too_many_arguments)]
async fn worker(
    mut client: agentux_api::Client,
    mut config: NodeConfig,
    config_path: Option<PathBuf>,
    policy: Policy,
    accepted: crate::Negotiated,
    draining: Arc<AtomicBool>,
    pending: Pending,
    mut answers: Answers,
    mut jobs: UnboundedReceiver<Value>,
    done: UnboundedSender<commands::Handled>,
    out: UnboundedSender<Out>,
) -> (Pending, Answers, NodeConfig) {
    let mut decided = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            job = jobs.recv() => {
                let Some(request) = job else { break };
                if draining.load(Ordering::Acquire)
                    && request.get("method").and_then(Value::as_str) == Some("run.start")
                {
                    let _ = done.send(commands::Handled {
                        response: draining_response(&request),
                        event: None,
                        gateway_command: None,
                    });
                    continue;
                }
                let mut handled = commands::handle(
                    &mut client,
                    &config,
                    &policy,
                    &accepted,
                    &pending,
                    &mut answers,
                    &request,
                )
                .await;
                if let Some(commands::GatewayCommand::Keys { trust }) = handled
                    .gateway_command
                    .take_if(|command| matches!(command, commands::GatewayCommand::Keys { .. }))
                {
                    handled.response = keep_keys(&mut config, trust, config_path.as_deref(), &handled.response, &out);
                }
                let _ = done.send(handled);
            }
            _ = decided.tick() => {
                match commands::run_decided(&mut client, &policy, &pending).await {
                    Ok(completions) => for (command_id, method, payload) in completions {
                        let (acknowledge, acknowledged) = oneshot::channel();
                        if out.send(Out::Event {
                            method,
                            payload,
                            completion_ack: Some((command_id.clone(), acknowledge)),
                        }).is_ok()
                            && matches!(acknowledged.await, Ok(Ok(())))
                            && let Err(error) = pending.complete(&command_id)
                        {
                            let _ = out.send(Out::Log(format!(
                                "cannot clear delivered command {command_id}: {error}"
                            )));
                        }
                    },
                    Err(error) => {
                        let _ = out.send(Out::Log(format!(
                            "cannot persist a decided command completion: {error}"
                        )));
                    }
                }
            }
        }
    }
    (pending, answers, config)
}

/// Keeps the keys of a `node.keys` command: in `node.json` first, then for
/// the commands that follow. The answer says which trust anchor is in use.
fn keep_keys(
    config: &mut NodeConfig,
    trust: crate::Trust,
    path: Option<&std::path::Path>,
    response: &Value,
    out: &UnboundedSender<Out>,
) -> Value {
    let id = response.get("id").cloned().unwrap_or(Value::Null);
    let anchor = match trust.material.anchor() {
        Ok(anchor) => anchor,
        Err(e) => {
            return serde_json::json!({ "jsonrpc": "2.0", "id": id,
                "error": { "code": commands::INVALID_PARAMS, "message": format!("node.keys: {e}") } });
        }
    };
    let mut updated = config.clone();
    updated.trust = Some(trust.clone());
    // Only the keys change on disk: the gateway may have renewed the
    // certificate since this connection read the config.
    if let Some(path) = path
        && let Err(e) = crate::update_config(path, |saved| saved.trust = Some(trust))
    {
        return serde_json::json!({ "jsonrpc": "2.0", "id": id,
            "error": { "code": commands::FAILED, "message": format!("cannot keep Command's keys: {e}") } });
    }
    let confirmed = updated.trust.as_ref().is_some_and(|t| t.confirmed);
    if config.trust.as_ref().map(|t| &t.material) != updated.trust.as_ref().map(|t| &t.material) {
        let _ = out.send(Out::Log(format!(
            "Command's keys are now trust anchor {anchor}{}",
            if confirmed {
                ""
            } else {
                " (unconfirmed: check it with `aux node trust`)"
            }
        )));
    }
    *config = updated;
    serde_json::json!({ "jsonrpc": "2.0", "id": id,
        "result": { "trustAnchor": anchor, "confirmed": confirmed } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connect_url_follows_the_command_url() {
        let config = |url: &str| NodeConfig {
            command_url: url.into(),
            organization_id: "o".into(),
            node_id: "node a/1".into(),
            token: "t".into(),
            command_instance_id: None,
            trust: None,
            ..Default::default()
        };
        assert_eq!(
            connect_url(&config("https://command.example.org/")),
            "wss://command.example.org/v1/protocol/connect?nodeId=node%20a%2F1"
        );
        assert_eq!(
            connect_url(&config("http://localhost:8080")),
            "ws://localhost:8080/v1/protocol/connect?nodeId=node%20a%2F1"
        );
    }

    #[test]
    fn draining_response_uses_denied_code_and_preserves_id() {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": "cmd-42",
            "method": "run.start",
            "params": {}
        });
        let resp = draining_response(&request);
        assert_eq!(resp["id"], "cmd-42");
        assert_eq!(resp["error"]["code"], commands::DENIED);
        assert!(
            resp["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("draining")
        );
    }
}
