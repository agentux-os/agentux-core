//! `catalog.apply` (protocol ADR 0021) through the gateway's command path
//! against a real agentuxd: held for the node by default, applied once
//! accepted, its node policy in force afterwards, and an older revision
//! refused with the protocol's error data.
#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use agentux_gateway::NodeConfig;
use agentux_gateway::commands::{self, Answers, Pending};
use agentux_gateway::policy::Policy;
use agentux_store::Store;
use agentuxd::{Engine, FakeExecutor};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_is_confirmed_applied_enforced_and_never_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agentuxd.sock");
    let engine = Engine::new(
        Store::open(&dir.path().join("agentuxd.db")).unwrap(),
        Arc::new(FakeExecutor::default()),
    );
    let (stop_daemon, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn({
        let engine = engine.clone();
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
    let file = dir.path().join("state").join("organization-catalog.json");
    let policy = Policy::default().with_organization_file(file.clone());
    let pending = Pending::new(dir.path().join("pending.json"));
    let mut answers = Answers::default();
    let node = NodeConfig {
        command_url: "http://localhost:9".into(),
        organization_id: "org".into(),
        node_id: "node-01".into(),
        token: "t".into(),
        command_instance_id: None,
        trust: None,
        ..Default::default()
    };
    let request = |id: &str, method: &str, extra: Value| {
        let mut params = json!({
            "protocolVersion": "v1", "organizationId": "org", "nodeId": "node-01",
            "messageId": id, "occurredAt": "2026-12-08T12:00:00Z", "commandId": id,
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    };
    let apply = |id: &str, revision: u64, bundle: &Value| {
        let content = bundle.to_string();
        request(
            id,
            "catalog.apply",
            json!({
                "applyRevision": revision, "catalogVersion": bundle["catalogVersion"],
                "sha256": auxp::catalog::digest(&content), "content": content,
            }),
        )
    };
    let bundle = json!({
        "schemaVersion": "v1", "organizationId": "org", "catalogVersion": 3,
        "tools": {"instructions": [{"name": "house-style", "text": "Be brief."}]},
        "nodePolicy": {"commands": {"harness.list": "deny"}},
    });

    // By default someone at the node accepts a bundle before it applies.
    let held = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &apply("c1", 5, &bundle),
    )
    .await;
    assert_eq!(held.response["error"]["code"], commands::HELD);
    assert!(!file.exists(), "nothing applies before it is accepted");
    pending.decide("c1", true).unwrap();
    let completions = commands::run_decided(&mut client, &policy, &pending)
        .await
        .unwrap();
    assert_eq!(completions.len(), 1);
    let completed = &completions[0].2;
    assert_eq!(completed["ok"], true, "{completed}");
    assert_eq!(completed["result"]["status"], "applied");
    assert_eq!(completed["result"]["applyRevision"], 5);
    assert_eq!(completed["result"]["catalogVersion"], 3);
    let stored = agentux_config::organization::read(&file).unwrap().unwrap();
    assert_eq!(stored.content, bundle.to_string());

    // The organization's deny now holds over the node's default allow.
    let listed = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &request("c2", "harness.list", json!({})),
    )
    .await;
    assert_eq!(listed.response["error"]["code"], commands::DENIED);
    assert_eq!(
        listed.event.as_ref().unwrap().1["reason"],
        "denied_by_policy"
    );

    // A node that lets bundles apply at once still refuses an older one.
    let allowing = Policy::parse("commands:\n  catalog.apply: allow\n")
        .unwrap()
        .with_organization_file(file.clone());
    let stale = commands::handle(
        &mut client,
        &node,
        &allowing,
        &Default::default(),
        &pending,
        &mut answers,
        &apply("c3", 4, &bundle),
    )
    .await;
    assert_eq!(
        stale.response["error"]["data"],
        json!({"code": "catalog_stale", "applyRevision": 4, "retryable": false}),
        "{}",
        stale.response
    );
    assert_eq!(
        agentux_config::organization::read(&file)
            .unwrap()
            .unwrap()
            .apply_revision,
        5
    );
    let repeated = commands::handle(
        &mut client,
        &node,
        &allowing,
        &Default::default(),
        &pending,
        &mut answers,
        &apply("c4", 5, &bundle),
    )
    .await;
    assert_eq!(repeated.response["result"]["status"], "unchanged");

    stop_daemon.send(()).unwrap();
    server.await.unwrap().unwrap();
}
