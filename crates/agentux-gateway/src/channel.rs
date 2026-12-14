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
    config: NodeConfig,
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
        let request = match connect_url(&config).into_client_request() {
            Ok(mut request) => {
                if let Ok(value) = format!("Bearer {}", config.token).parse() {
                    request.headers_mut().insert("Authorization", value);
                }
                request
            }
            Err(e) => {
                let _ = out.send(Out::Log(format!("bad Command URL for commands: {e}")));
                return;
            }
        };
        let tls = match agentux_tls::client_config() {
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
            options.policy.clone(),
            options.accepted.clone(),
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
                            commands::GatewayCommand::Resume { after } => Out::Resume { after, id, reply },
                            commands::GatewayCommand::Acknowledge { through, checkpoint_id } => Out::Acknowledge { through, checkpoint_id, id, reply },
                            commands::GatewayCommand::Snapshot { params } => Out::Snapshot { params, id, reply },
                        };
                        let _ = out.send(command);
                        result.await.unwrap_or(handled.response)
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
        (pending, answers) = match worker.await {
            Ok(state) => state,
            Err(_) => (
                Pending::new(options.pending.clone()),
                Answers::open(commands::answers_dir(&options.pending)),
            ),
        };
        let _ = out.send(Out::Log(format!(
            "command connection closed ({reason}); reconnecting"
        )));
    }
}

/// Runs a connection's commands in order, and the commands someone at the
/// node decided on every few seconds; gives its state back when the
/// connection's job channel closes.
#[allow(clippy::too_many_arguments)]
async fn worker(
    mut client: agentux_api::Client,
    config: NodeConfig,
    policy: Policy,
    accepted: crate::Negotiated,
    pending: Pending,
    mut answers: Answers,
    mut jobs: UnboundedReceiver<Value>,
    done: UnboundedSender<commands::Handled>,
    out: UnboundedSender<Out>,
) -> (Pending, Answers) {
    let mut decided = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            job = jobs.recv() => {
                let Some(request) = job else { break };
                let handled = commands::handle(
                    &mut client,
                    &config,
                    &policy,
                    &accepted,
                    &pending,
                    &mut answers,
                    &request,
                )
                .await;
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
    (pending, answers)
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
}
