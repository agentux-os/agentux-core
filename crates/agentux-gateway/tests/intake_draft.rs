//! Read-only `intake.draft` handling through the gateway and daemon
//! (agentux ADR 0028, option 1; agentux#55).

use std::sync::Arc;
use std::time::Duration;

use agentux_gateway::commands::{self, Answers, DENIED, Pending};
use agentux_gateway::policy::Policy;
use agentux_gateway::{Messages, Negotiated, NodeConfig, NodeMetadata};
use agentux_store::Store;
use agentuxd::{Engine, FakeExecutor};
use serde_json::{Value, json};

fn node_config() -> NodeConfig {
    NodeConfig {
        command_url: "http://localhost:9".into(),
        organization_id: "acme".into(),
        node_id: "node-01".into(),
        token: "t".into(),
        command_instance_id: Some("cmd-0123456789abcdef".into()),
        ..Default::default()
    }
}

fn intake_request(id: &str, goal: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": auxp::intake::METHOD,
        "params": {
            "protocolVersion": "v1",
            "organizationId": "acme",
            "nodeId": "node-01",
            "messageId": id,
            "occurredAt": "2026-12-23T12:00:00Z",
            "commandId": id,
            "commandInstanceId": "cmd-0123456789abcdef",
            "goal": goal,
            "missions": [
                {
                    "id": "fix-bug",
                    "name": "Fix a reported bug",
                    "area": "Engineering",
                    "successCriteria": ["tests_green"],
                    "requiredHarnesses": ["codex"]
                }
            ],
            "repositories": ["https://git.example.org/acme/app.git"],
            "nodes": ["node-01"]
        }
    })
}

async fn start_daemon(
    reply: impl Fn(&agentuxd::executor::HelperTask) -> Result<String, String> + Send + Sync + 'static,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agentuxd.sock");
    let store = Store::open_in_memory().unwrap();
    let executor = Arc::new(FakeExecutor::default().with_helper_script(reply));
    let engine = Engine::new(store, executor);
    let handle = tokio::spawn({
        let socket = socket.clone();
        async move {
            let _ = agentuxd::server::serve(engine, &socket, std::future::pending::<()>()).await;
        }
    });
    for _ in 0..50 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (dir, socket, handle)
}

#[tokio::test]
async fn intake_draft_returns_draft_no_fit_downgrades_invented_mission_and_respects_policy() {
    let (_dir, socket, server) = start_daemon(|task| {
        if task.prompt.contains("payroll") {
            return Ok(r#"{"status":"no_mission_fits","reason":"No mission covers payroll"}"#.into());
        }
        if task.prompt.contains("invented") {
            return Ok(r#"{"status":"drafted","draft":{"missionId":"nonexistent","prompt":"Do X"}}"#.into());
        }
        Ok(r#"{"status":"drafted","draft":{"missionId":"fix-bug","prompt":"Fix login issue","repository":"https://git.example.org/acme/app.git","title":"Fix login","nodeId":"node-01"}}"#.into())
    })
    .await;

    let mut client = agentux_api::Client::connect(&socket).await.unwrap();
    let node = node_config();
    let accepted = Negotiated::new(vec![auxp::intake::CAPABILITY.into()]);
    let mut answers = Answers::default();
    let pending = Pending::new(_dir.path().join("pending.json"));
    let allow = Policy::default();

    // 1. Valid drafted proposal.
    let ok = commands::handle(
        &mut client,
        &node,
        &allow,
        &accepted,
        &pending,
        &mut answers,
        &intake_request("cmd-1", "Customers cannot sign in"),
    )
    .await;
    assert_eq!(
        ok.response["result"]["status"], "drafted",
        "{}",
        ok.response
    );
    assert_eq!(ok.response["result"]["draft"]["missionId"], "fix-bug");
    assert_eq!(ok.response["result"]["draft"]["nodeId"], "node-01");

    // 2. Explicit no_mission_fits.
    let no_fit = commands::handle(
        &mut client,
        &node,
        &allow,
        &accepted,
        &pending,
        &mut answers,
        &intake_request("cmd-2", "Run payroll export"),
    )
    .await;
    assert_eq!(
        no_fit.response["result"]["status"], "no_mission_fits",
        "{}",
        no_fit.response
    );
    assert!(no_fit.response["result"]["reason"].as_str().is_some());

    // 3. Invented missionId is safely downgraded to no_mission_fits.
    let invented = commands::handle(
        &mut client,
        &node,
        &allow,
        &accepted,
        &pending,
        &mut answers,
        &intake_request("cmd-3", "Trigger invented mission"),
    )
    .await;
    assert_eq!(
        invented.response["result"]["status"], "no_mission_fits",
        "{}",
        invented.response
    );
    assert!(invented.response["result"].get("draft").is_none());

    // 4. Local policy denying intake.draft refuses it with DENIED (-32011).
    let deny = Policy::parse("commands:\n  intake.draft: deny\n").unwrap();
    let denied = commands::handle(
        &mut client,
        &node,
        &deny,
        &accepted,
        &pending,
        &mut answers,
        &intake_request("cmd-4", "Customers cannot sign in"),
    )
    .await;
    assert_eq!(denied.response["error"]["code"], DENIED);

    // 5. Hello advertises intake.draft.v1 only when allowed.
    let mut allowed_msgs = Messages::new(node.clone(), None).unwrap();
    assert!(
        allowed_msgs.hello("0.5.9")["params"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == auxp::intake::CAPABILITY)
    );
    let mut denied_msgs = Messages::new(node, None)
        .unwrap()
        .with_metadata(NodeMetadata {
            allow_intake_draft: false,
            ..Default::default()
        });
    assert!(
        !denied_msgs.hello("0.5.9")["params"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == auxp::intake::CAPABILITY)
    );

    server.abort();
}
