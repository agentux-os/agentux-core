//! Snapshot checkpoints end to end (Protocol ADR 0016): a real agentuxd, the
//! whole gateway, and a stand-in Command that accepts the capability, pages
//! through `node.snapshot` over the command connection and acknowledges.
#![cfg(unix)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentux_gateway::channel::CommandOptions;
use agentux_gateway::policy::Policy;
use agentux_gateway::{NodeConfig, Sink};
use agentux_store::Store;
use agentuxd::{Engine, FakeExecutor};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const ACCEPTED: [&str; 4] = [
    "execution.activity.v1",
    "node.event_replay.v1",
    "node.snapshot_checkpoint.v1",
    "artifact.lifecycle.v1",
];

/// Command's event endpoint: accepts the checkpoint capabilities and keeps
/// what it is sent.
#[derive(Clone, Default)]
struct Command(Arc<Mutex<Vec<Value>>>);

impl Sink for Command {
    async fn send(&self, message: &Value) -> Result<Option<Value>, String> {
        self.0.lock().unwrap().push(message.clone());
        Ok((message["method"] == "node.hello")
            .then(|| json!({ "result": { "acceptedCapabilities": ACCEPTED } })))
    }
}

impl Command {
    fn sent(&self, method: &str) -> bool {
        self.0.lock().unwrap().iter().any(|m| m["method"] == method)
    }

    fn highest_sequence(&self) -> i64 {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|m| m["params"]["sequence"].as_i64())
            .max()
            .unwrap_or(0)
    }
}

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn call(ws: &mut Socket, id: &str, method: &str, extra: Value) -> Value {
    let mut params = json!({
        "protocolVersion": "v1", "organizationId": "org", "nodeId": "node-01",
        "messageId": id, "occurredAt": "2026-12-08T12:00:00Z", "commandId": id,
    });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    ws.send(Message::text(
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string(),
    ))
    .await
    .unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(20), ws.next())
            .await
            .expect("an answer in time")
            .unwrap()
            .unwrap();
        if message.is_text() {
            return serde_json::from_str(message.to_text().unwrap()).unwrap();
        }
    }
}

fn snapshot(after: i64, token: Option<&str>) -> Value {
    let mut params = json!({
        "checkpointId": "cp-1", "requestedAfterSequence": after, "pageSize": 2,
    });
    if let Some(token) = token {
        params["pageToken"] = json!(token);
    }
    params
}

#[tokio::test(flavor = "multi_thread")]
async fn command_pages_through_one_pinned_checkpoint_and_acknowledges_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agentuxd.sock");
    let engine = Engine::new(
        Store::open(&dir.path().join("agentuxd.db")).unwrap(),
        Arc::new(FakeExecutor::default()),
    );
    let (_stop_daemon, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn({
        let socket = socket.clone();
        async move {
            agentuxd::server::serve(engine, &socket, async {
                let _ = stopped.await;
            })
            .await
        }
    });
    while !socket.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let command = Command::default();
    let (_stop_gateway, stop) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn({
        let command = command.clone();
        let state = dir.path().join("gateway.json");
        let pending = dir.path().join("pending.json");
        async move {
            agentux_gateway::run(
                NodeConfig {
                    command_url: format!("http://{address}"),
                    organization_id: "org".into(),
                    node_id: "node-01".into(),
                    token: "t".into(),
                    command_instance_id: None,
                    trust: None,
                    ..Default::default()
                },
                socket,
                command,
                Some(state),
                "0.4.8",
                Some(CommandOptions {
                    policy: Policy::default(),
                    pending,
                    accepted: Default::default(),
                    config_path: None,
                    draining: Default::default(),
                }),
                |_| {},
                async {
                    let _ = stop.await;
                },
            )
            .await
        }
    });
    let (stream, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
        .await
        .expect("the command connection")
        .unwrap();
    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
    // The node's state and its harness and alert inventories are committed
    // once the gateway is up.
    for _ in 0..500 {
        if command.sent("harness.status") && command.sent("node.heartbeat") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let first = call(&mut ws, "s1", "node.snapshot", snapshot(0, None)).await;
    let page = first["result"].clone();
    assert!(page.is_object(), "{first}");
    assert!(
        page["highWaterSequence"].as_i64().unwrap() >= command.highest_sequence(),
        "the capture covers every event already sent: {page}"
    );

    // An ACK before every page went out is refused and changes nothing.
    let early = call(
        &mut ws,
        "a1",
        "node.events.ack",
        json!({
            "throughSequence": page["highWaterSequence"],
            "acknowledgementType": "snapshot_checkpoint", "checkpointId": "cp-1",
        }),
    )
    .await;
    assert_eq!(
        early["error"]["data"]["code"], "checkpoint_incomplete",
        "{early}"
    );

    let mut pages = vec![page.clone()];
    while let Some(token) = pages.last().unwrap()["nextPageToken"].as_str() {
        let token = token.to_string();
        let id = format!("s{}", pages.len() + 1);
        let next = call(&mut ws, &id, "node.snapshot", snapshot(0, Some(&token))).await;
        assert!(next["result"].is_object(), "{next}");
        pages.push(next["result"].clone());
    }
    assert!(pages.len() > 1, "pageSize 2 pages the inventory");
    let encoded: Vec<Vec<u8>> = pages
        .iter()
        .map(|page| serde_json::to_vec(page).unwrap())
        .collect();
    let slices: Vec<&[u8]> = encoded.iter().map(Vec::as_slice).collect();
    let chain = auxp::snapshot::validate_page_chain(&slices).unwrap();
    let chain = auxp::snapshot::validate_page_chain_with_artifact_lifecycle(chain, true).unwrap();
    let ids: Vec<&str> = chain.entries().map(|e| e.entry_id.as_str()).collect();
    assert!(ids.contains(&"node:node-01"), "{ids:?}");
    assert!(ids.iter().any(|id| id.starts_with("harness:")), "{ids:?}");

    // A retry of the first page is the same pinned page, even with events
    // sequenced since; another starting cursor under its id is a conflict.
    let again = call(&mut ws, "s-retry", "node.snapshot", snapshot(0, None)).await;
    assert_eq!(again["result"], pages[0]);
    let conflict = call(&mut ws, "s-other", "node.snapshot", snapshot(1, None)).await;
    assert_eq!(conflict["error"]["data"]["code"], "checkpoint_conflict");
    assert_eq!(conflict["error"]["data"]["retryable"], false);

    let high_water = chain.high_water_sequence();
    let wrong = call(
        &mut ws,
        "a2",
        "node.events.ack",
        json!({
            "throughSequence": high_water - 1,
            "acknowledgementType": "snapshot_checkpoint", "checkpointId": "cp-1",
        }),
    )
    .await;
    assert_eq!(
        wrong["error"]["data"]["code"], "checkpoint_sequence_mismatch",
        "{wrong}"
    );
    let missing_type = call(
        &mut ws,
        "a3",
        "node.events.ack",
        json!({ "throughSequence": high_water, "checkpointId": "cp-1" }),
    )
    .await;
    assert!(missing_type["error"].is_object(), "{missing_type}");

    let ack = call(
        &mut ws,
        "a4",
        "node.events.ack",
        json!({
            "throughSequence": high_water,
            "acknowledgementType": "snapshot_checkpoint", "checkpointId": "cp-1",
        }),
    )
    .await;
    assert_eq!(ack["result"]["throughSequence"], high_water, "{ack}");
    assert_eq!(ack["result"]["checkpointId"], "cp-1");
    let state: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("gateway.json")).unwrap()).unwrap();
    assert_eq!(state["acknowledgedSequence"], high_water);

    // A second ACK of the same checkpoint has nothing left to confirm.
    let twice = call(
        &mut ws,
        "a5",
        "node.events.ack",
        json!({
            "throughSequence": high_water,
            "acknowledgementType": "snapshot_checkpoint", "checkpointId": "cp-1",
        }),
    )
    .await;
    assert!(twice["error"].is_object(), "{twice}");
}
