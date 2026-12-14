//! Signed commands at the node (agentux-protocol ADR 0022): a node that
//! holds Command's keys offers `command.signatures.v1`, runs only commands
//! signed by those keys for itself, refuses the rest with
//! `command_signature_invalid` (reported as `command.denied`), and answers a
//! signed resend from its record.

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
    }
}

fn request(id: &str, occurred_at: Timestamp) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "harness.list", "params": {
        "protocolVersion": "v1", "organizationId": "org", "nodeId": "node-01",
        "messageId": id, "occurredAt": occurred_at.to_string(), "commandId": id,
        "commandInstanceId": INSTANCE,
    }})
}

fn now() -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second()).unwrap()
}

fn signed(id: &str, signer: &Ed25519Signer, occurred_at: Timestamp) -> Value {
    let mut message = request(id, occurred_at);
    sign_command(
        &mut message,
        signer,
        occurred_at + SignedDuration::from_mins(5),
    )
    .unwrap();
    message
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
fn only_a_node_with_commands_keys_offers_the_capability() {
    let offers = |node: NodeConfig| {
        let hello = Messages::new(node, None).unwrap().hello("0.0.0");
        hello["params"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!(CAPABILITY))
    };
    assert!(offers(node(Some(&signer(7)))));
    assert!(!offers(node(None)));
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
