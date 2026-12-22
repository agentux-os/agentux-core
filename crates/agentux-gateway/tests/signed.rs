//! Signed commands at the node (agentux-protocol ADR 0022): a node offers
//! `command.signatures.v1`; once it holds Command's keys it runs only
//! commands signed by those keys for itself, refuses the rest with
//! `command_signature_invalid` (reported as `command.denied`), and answers a
//! signed resend from its record. `node.keys` hands a node its keys (on
//! first use) and rotates them.

use std::sync::Arc;
use std::time::Duration;

use agentux_gateway::commands::{self, Answers, Pending};
use agentux_gateway::policy::Policy;
use agentux_gateway::{Messages, NodeConfig, Trust};
use agentux_store::Store;
use agentuxd::{Engine, FakeExecutor};
use auxp::signature::{CAPABILITY, Ed25519Signer, REASON_INVALID, TrustMaterial, sign_command};
use jiff_auxp::{SignedDuration, Timestamp};
use serde_json::{Value, json};

const INSTANCE: &str = "cmd-0123456789abcdef";

fn signer(seed: u8) -> Ed25519Signer {
    Ed25519Signer::from_seed(&format!("key-{seed}"), &[seed; 32]).unwrap()
}

fn node(trust: Option<&Ed25519Signer>) -> NodeConfig {
    NodeConfig {
        command_url: "http://localhost:9".into(),
        organization_id: "org".into(),
        node_id: "node-01".into(),
        token: "t".into(),
        command_instance_id: Some(INSTANCE.into()),
        trust: trust.map(|signer| Trust {
            material: TrustMaterial {
                ca_certificates: vec![],
                command_keys: vec![signer.public_key()],
            },
            confirmed: true,
        }),
        ..Default::default()
    }
}

fn request(id: &str, occurred_at: Timestamp) -> Value {
    command(id, "harness.list", json!({}), occurred_at)
}

fn command(id: &str, method: &str, extra: Value, occurred_at: Timestamp) -> Value {
    let mut params = json!({
        "protocolVersion": "v1", "organizationId": "org", "nodeId": "node-01",
        "messageId": id, "occurredAt": occurred_at.to_string(), "commandId": id,
        "commandInstanceId": INSTANCE,
    });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn sign(mut message: Value, signer: &Ed25519Signer) -> Value {
    let occurred_at: Timestamp = message["params"]["occurredAt"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    sign_command(
        &mut message,
        signer,
        occurred_at + SignedDuration::from_mins(5),
    )
    .unwrap();
    message
}

/// `node.keys` carrying `keys`, signed by `by`.
fn node_keys(id: &str, keys: &[&Ed25519Signer], by: &Ed25519Signer) -> Value {
    let keys: Vec<_> = keys.iter().map(|k| k.public_key()).collect();
    sign(
        command(
            id,
            "node.keys",
            json!({ "caCertificates": [], "commandKeys": keys }),
            now(),
        ),
        by,
    )
}

fn now() -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second()).unwrap()
}

fn signed(id: &str, signer: &Ed25519Signer, occurred_at: Timestamp) -> Value {
    sign(request(id, occurred_at), signer)
}

fn refused(handled: &commands::Handled, why: &str) {
    assert_eq!(
        handled.response["error"]["message"], REASON_INVALID,
        "{why}: {}",
        handled.response
    );
    let (event, data) = handled.event.as_ref().expect("reported to Command");
    assert_eq!(event, "command.denied");
    assert_eq!(data["reason"], REASON_INVALID);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_commands_keys_runs_only_commands_they_signed() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agentuxd.sock");
    let engine = Engine::new(
        Store::open(&dir.path().join("agentuxd.db")).unwrap(),
        Arc::new(FakeExecutor::default()),
    );
    let (stop_daemon, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn({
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
    let mut client = agentux_api::Client::connect(&socket).await.unwrap();
    let policy = Policy::default();
    let pending = Pending::new(dir.path().join("pending.json"));
    let mut answers = Answers::open(dir.path().join("answers"));
    let key = signer(7);
    let trusting = node(Some(&key));
    macro_rules! handle {
        ($node:expr, $request:expr) => {
            commands::handle(
                &mut client,
                $node,
                &policy,
                &Default::default(),
                &pending,
                &mut answers,
                $request,
            )
            .await
        };
    }

    // Signed by Command's key: runs.
    let first = signed("c1", &key, now());
    let ran = handle!(&trusting, &first);
    assert!(ran.response["result"].is_array(), "{}", ran.response);

    // Unsigned, signed by another key, for another method, expired, dated
    // ahead: refused, whatever was negotiated (no downgrade).
    refused(&handle!(&trusting, &request("c2", now())), "unsigned");
    refused(
        &handle!(&trusting, &signed("c3", &signer(8), now())),
        "another key",
    );
    let mut tampered = signed("c4", &key, now());
    tampered["method"] = json!("limits.clear");
    refused(&handle!(&trusting, &tampered), "another method");
    let old = now() - SignedDuration::from_mins(20);
    refused(&handle!(&trusting, &signed("c5", &key, old)), "expired");
    let ahead = now() + SignedDuration::from_mins(10);
    refused(
        &handle!(&trusting, &signed("c6", &key, ahead)),
        "dated ahead",
    );

    // A captured copy of the first command, once expired, is refused before
    // the record is consulted.
    let mut stale = signed("c1", &key, old);
    stale["params"]["commandId"] = json!("c1");
    refused(&handle!(&trusting, &stale), "an expired copy of c1");

    // A resend, signed again: the answer from the record, not a second run.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let resent = signed("c1", &key, now());
    assert_ne!(resent["params"]["signature"], first["params"]["signature"]);
    let again = handle!(&trusting, &resent);
    assert_eq!(again.response, ran.response);

    // A node without keys takes unsigned commands, as before.
    let plain = handle!(&node(None), &request("c7", now()));
    assert!(plain.response["result"].is_array(), "{}", plain.response);

    stop_daemon.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[test]
fn every_node_offers_the_capability_to_receive_its_keys() {
    let offers = |node: NodeConfig| {
        let hello = Messages::new(node, None).unwrap().hello("0.0.0");
        hello["params"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!(CAPABILITY))
    };
    assert!(offers(node(Some(&signer(7)))));
    assert!(offers(node(None)), "node.keys needs it");
}

/// Over the command connection, with `node.json` on disk: a node without
/// keys takes them on first use, verifies from then on, keeps them across
/// a reconnection, and follows a signed rotation.
#[tokio::test(flavor = "multi_thread")]
async fn node_keys_hands_a_node_its_keys_and_rotates_them() {
    use agentux_gateway::channel::{CommandOptions, Out, command_loop};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config_path = dir.path().join("node.json");
    let config = NodeConfig {
        command_url: format!("http://{address}"),
        command_instance_id: None,
        ..node(None)
    };
    agentux_gateway::save_config(&config_path, &config).unwrap();
    let (out, _logs) = tokio::sync::mpsc::unbounded_channel::<Out>();
    tokio::spawn(command_loop(
        config,
        socket,
        CommandOptions {
            policy: Policy::default(),
            pending: dir.path().join("pending.json"),
            accepted: Default::default(),
            config_path: Some(config_path.clone()),
            draining: Default::default(),
        },
        out,
    ));
    let accept = async || {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    };
    let ask = async |ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
                     message: Value| {
        ws.send(Message::text(message.to_string())).await.unwrap();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), ws.next())
                .await
                .expect("an answer in time")
                .unwrap()
                .unwrap();
            if frame.is_text() {
                return serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap();
            }
        }
    };
    let held = || {
        agentux_gateway::load_config(&config_path)
            .unwrap()
            .unwrap()
            .trust
    };
    let (a, b, stranger) = (signer(7), signer(8), signer(9));

    let mut ws = accept().await;
    // No keys yet: commands run unsigned, and node.keys must be signed by a
    // key it carries.
    let plain = ask(&mut ws, request("k1", now())).await;
    assert!(plain["result"].is_array(), "{plain}");
    let refused = ask(&mut ws, node_keys("k2", &[&a], &stranger)).await;
    assert!(refused["error"].is_object(), "{refused}");
    assert!(held().is_none());

    // Trust on first use: kept, unconfirmed, and used at once.
    let anchor_a = TrustMaterial {
        ca_certificates: vec![],
        command_keys: vec![a.public_key()],
    }
    .anchor()
    .unwrap();
    let taken = ask(&mut ws, node_keys("k3", &[&a], &a)).await;
    assert_eq!(taken["result"]["trustAnchor"], anchor_a.as_str(), "{taken}");
    assert_eq!(taken["result"]["confirmed"], false);
    let kept = held().expect("node.json holds the keys");
    assert!(!kept.confirmed);
    let unsigned = ask(&mut ws, request("k4", now())).await;
    assert_eq!(unsigned["error"]["message"], REASON_INVALID, "{unsigned}");
    let ran = ask(&mut ws, signed("k5", &a, now())).await;
    assert!(ran["result"].is_array(), "{ran}");

    // A new connection keeps them.
    ws.close(None).await.unwrap();
    let mut ws = accept().await;
    let unsigned = ask(&mut ws, request("k6", now())).await;
    assert_eq!(unsigned["error"]["message"], REASON_INVALID, "{unsigned}");

    // A rotation signed by the current key: the old and new keys, then the
    // new one alone. One signed by an unknown key is refused.
    let refused = ask(&mut ws, node_keys("k7", &[&b], &b)).await;
    assert_eq!(refused["error"]["message"], REASON_INVALID, "{refused}");
    let overlap = ask(&mut ws, node_keys("k8", &[&a, &b], &a)).await;
    assert!(overlap["result"]["trustAnchor"].is_string(), "{overlap}");
    let by_b = ask(&mut ws, signed("k9", &b, now())).await;
    assert!(by_b["result"].is_array(), "{by_b}");
    let only_b = ask(&mut ws, node_keys("k10", &[&b], &b)).await;
    assert!(only_b["result"].is_object(), "{only_b}");
    let by_a = ask(&mut ws, signed("k11", &a, now())).await;
    assert_eq!(by_a["error"]["message"], REASON_INVALID, "{by_a}");
    assert_eq!(held().unwrap().material.command_keys, vec![b.public_key()]);
}

#[test]
fn keys_are_confirmed_only_with_their_anchor() {
    let mut trust = node(Some(&signer(7))).trust.unwrap();
    trust.confirmed = false;
    assert!(trust.confirm(&"d".repeat(64)).is_err());
    assert!(!trust.confirmed);
    let anchor = trust.material.anchor().unwrap();
    trust.confirm(&anchor.to_uppercase()).unwrap();
    assert!(trust.confirmed);
}
