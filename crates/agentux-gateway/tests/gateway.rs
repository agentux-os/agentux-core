//! The gateway against a real agentuxd (fake agents) on a temp socket, with
//! Command replaced by a sink that records what it is sent.
#![cfg(unix)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentux_api::{HarnessLimit, LimitKind};
use agentux_gateway::{NodeConfig, Sink};
use agentux_store::Store;
use agentuxd::{Engine, FakeExecutor};
use serde_json::Value;

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Value>>>);

impl Sink for Recorder {
    async fn send(&self, message: &Value) -> Result<Option<Value>, String> {
        self.0.lock().unwrap().push(message.clone());
        Ok(None)
    }
}

impl Recorder {
    fn methods(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|m| m["method"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_the_node_its_agents_and_limits() {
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

    let recorder = Recorder::default();
    let (stop_gateway, stop) = tokio::sync::oneshot::channel::<()>();
    let gateway = tokio::spawn({
        let recorder = recorder.clone();
        let socket = socket.clone();
        let state = dir.path().join("gateway.json");
        async move {
            agentux_gateway::run(
                NodeConfig {
                    command_url: "http://localhost:9".into(),
                    organization_id: "org-demo".into(),
                    node_id: "node-01".into(),
                    token: "t".into(),
                    command_instance_id: None,
                    trust: None,
                    ..Default::default()
                },
                socket,
                recorder,
                Some(state),
                "0.4.8",
                None,
                |_| {},
                async {
                    let _ = stop.await;
                },
            )
            .await
        }
    });

    let wait_for = |method: &'static str| {
        let recorder = recorder.clone();
        async move {
            for _ in 0..500 {
                if recorder.methods().iter().any(|m| m == method) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("no {method}; sent {:?}", recorder.methods());
        }
    };
    wait_for("harness.status").await;
    // The first heartbeat races the relayed inventory: wait for it too.
    wait_for("node.heartbeat").await;
    let methods = recorder.methods();
    assert_eq!(methods[0], "node.hello");

    engine
        .store()
        .write(|tx| {
            tx.set_limit(&HarnessLimit {
                harness: "codex".into(),
                model: None,
                kind: LimitKind::Weekly,
                until: Some(agentux_store::now_ms() + 3_600_000),
                until_known: true,
                message: "Weekly limit reached".into(),
                at: agentux_store::now_ms(),
            })
        })
        .unwrap();
    wait_for("harness.limits_changed").await;

    let sent = recorder.0.lock().unwrap().clone();
    let limits = sent
        .iter()
        .find(|m| m["method"] == "harness.limits_changed")
        .unwrap();
    assert_eq!(limits["params"]["limits"][0]["harness"], "codex");
    assert_eq!(limits["params"]["limits"][0]["kind"], "weekly");
    let sequences: Vec<i64> = sent
        .iter()
        .filter_map(|m| m["params"]["sequence"].as_i64())
        .collect();
    assert!(
        sequences.windows(2).all(|w| w[1] == w[0] + 1),
        "{sequences:?}"
    );
    for message in &sent {
        assert_eq!(message["params"]["nodeId"], "node-01");
        assert!(!message.to_string().contains("\"token\""));
    }

    stop_gateway.send(()).unwrap();
    gateway.await.unwrap().unwrap();
    stop_daemon.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_run_wait_for_the_node_or_are_refused() {
    use agentux_gateway::commands::{self, Answers, Pending};
    use agentux_gateway::policy::Policy;
    use serde_json::json;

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
    let policy = Policy::default();
    let pending = Pending::new(dir.path().join("pending.json"));
    let mut answers = Answers::default();
    let node = NodeConfig {
        command_url: "http://localhost:9".into(),
        organization_id: "org".into(),
        node_id: "node-01".into(),
        token: "t".into(),
        command_instance_id: Some("cmd-0123456789abcdef".into()),
        trust: None,
        ..Default::default()
    };
    let other_node = NodeConfig {
        node_id: "node-02".into(),
        ..node.clone()
    };
    let request = |id: &str, method: &str, extra: serde_json::Value| {
        let mut params = json!({
            "protocolVersion": "v1", "organizationId": "org", "nodeId": "node-01",
            "messageId": id, "occurredAt": "2026-10-21T12:00:00Z", "commandId": id,
            "commandInstanceId": "cmd-0123456789abcdef",
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    };

    // Allowed: runs at once.
    let listed = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &request("c1", "harness.list", json!({})),
    )
    .await;
    assert_eq!(
        listed.response["result"].as_array().map(Vec::len),
        Some(4),
        "{}",
        listed.response
    );
    assert!(listed.event.is_none());

    let mut restarted_answers = Answers::default();
    let replayed = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut restarted_answers,
        &request("c1", "harness.list", json!({})),
    )
    .await;
    assert_eq!(replayed.response["error"]["code"], commands::FAILED);
    assert!(
        replayed.response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reconciliation")
    );

    // For another node, or with a credential: refused.
    let other = commands::handle(
        &mut client,
        &other_node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &request("c2", "harness.list", json!({})),
    )
    .await;
    assert_eq!(other.response["error"]["code"], commands::INVALID_PARAMS);
    let secret = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &request("c3", "harness.list", json!({"apiKey": "x"})),
    )
    .await;
    assert_eq!(secret.response["error"]["code"], commands::INVALID_PARAMS);

    // From another Command server, or for another organization: denied.
    let mut foreign = request("c6", "harness.list", json!({}));
    foreign["params"]["commandInstanceId"] = json!("cmd-ffffffffffffffff");
    let refused = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &foreign,
    )
    .await;
    assert_eq!(refused.response["error"]["code"], commands::DENIED);
    let mut other_org = request("c7", "harness.list", json!({}));
    other_org["params"]["organizationId"] = json!("someone-else");
    let refused = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &other_org,
    )
    .await;
    assert_eq!(refused.response["error"]["code"], commands::DENIED);

    // Unknown to the policy: denied, with an event.
    let shell = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &request("c4", "shell.exec", json!({})),
    )
    .await;
    assert_eq!(shell.response["error"]["code"], commands::DENIED);
    assert_eq!(
        shell.event.as_ref().unwrap().1["reason"],
        "denied_by_policy"
    );

    // Starting a run waits for the node; the same commandId gets the same answer.
    let start = request(
        "c5",
        "run.start",
        json!({"repository": "https://github.com/acme/app", "prompt": "Fix it"}),
    );
    let held = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &start,
    )
    .await;
    assert_eq!(held.response["error"]["code"], commands::HELD);
    assert_eq!(held.event.as_ref().unwrap().0, "command.denied");
    let again = commands::handle(
        &mut client,
        &node,
        &policy,
        &Default::default(),
        &pending,
        &mut answers,
        &start,
    )
    .await;
    assert_eq!(again.response, held.response);
    assert!(again.event.is_none());
    assert_eq!(pending.list().len(), 1);

    // Rejected at the node: reported, not run.
    pending.decide("c5", false).unwrap();
    let events = commands::run_decided(&mut client, &policy, &pending)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1, "command.completed");
    assert_eq!(events[0].2["ok"], false);
    assert_eq!(pending.completions()[0].0, "c5");
    pending.complete("c5").unwrap();
    assert!(pending.list().is_empty());
    assert!(engine.runs(None).unwrap().is_empty());
    let capture = engine
        .store()
        .read(|tx| tx.capture_checkpoint_sources("org", agentux_store::now_ms()))
        .unwrap();
    let command = capture
        .business_projections
        .iter()
        .find(|entry| entry.id == "c5")
        .unwrap();
    let state = command.state.as_ref().unwrap();
    assert_eq!(state["status"], "denied");
    assert_eq!(state["method"], "run.start");
    assert!(state.get("params").is_none());

    stop_daemon.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn artifact_get_serves_chunks_only_once_the_lifecycle_is_negotiated() {
    use agentux_api::{Run, RunStatus, Session, SessionState, SessionUsage, StepKind};
    use agentux_gateway::commands::{self, Answers, Pending};
    use agentux_gateway::policy::Policy;
    use serde_json::json;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("agentuxd.db")).unwrap();
    let content =
        agentux_store::artifact_store::ContentStore::open(dir.path().join("artifacts")).unwrap();
    // 300 KiB: two chunks.
    let bytes: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
    let published = store
        .write(|tx| {
            let project = tx.register_project("app", dir.path().to_str().unwrap())?;
            let record = agentux_store::RunRecord {
                run: Run {
                    id: "run-1".into(),
                    project_id: project.id.clone(),
                    title: "Report".into(),
                    prompt: Some("Write the report".into()),
                    issue: None,
                    branch: None,
                    worktree: None,
                    steps: vec![StepKind::Implement],
                    step_index: 0,
                    step: StepKind::Implement,
                    status: RunStatus::Running,
                    roles: [("implementer".to_string(), "claude-code".to_string())].into(),
                    checks: vec![],
                    gate_attempt: 0,
                    gate_max_attempts: 3,
                    review_round: 0,
                    review_max_rounds: 0,
                    budget_usd: None,
                    started_at: 0,
                    updated_at: 0,
                    finished_at: None,
                    pull_request: None,
                    activity: "implementing".into(),
                    error: None,
                    cost_usd: 0.0,
                    sessions: BTreeMap::new(),
                    models: BTreeMap::new(),
                    origin: Some(agentux_api::RunOrigin {
                        organization_id: "org".into(),
                        mission_id: "mission-1".into(),
                        command_run_id: "command-run-1".into(),
                        definition_version: None,
                    }),
                    agent_isolation: None,
                },
                phase: agentux_store::Phase::Setup,
                loops: BTreeMap::new(),
                feedback: None,
                config_yaml: None,
                base_commit: None,
            };
            tx.insert_run(&record)?;
            tx.insert_session(&Session {
                id: "session-1".into(),
                run_id: "run-1".into(),
                project_id: project.id,
                role: "implementer".into(),
                harness: "claude-code".into(),
                model: None,
                state: SessionState::Active,
                cwd: "/src/app".into(),
                usage: SessionUsage::default(),
                started_at: 0,
                updated_at: 0,
                ended_at: None,
                vendor_session_id: None,
            })?;
            let attempt = tx.start_attempt("run-1", 0, StepKind::Implement)?;
            tx.start_task(&attempt, "implementer")?;
            tx.publish_artifact(
                &agentux_store::artifact::Publication {
                    organization_id: "org".into(),
                    run_id: "run-1".into(),
                    session_id: "session-1".into(),
                    producer_id: "agentux-bus".into(),
                    producer_key: "report".into(),
                    publication_id: "publication-1".into(),
                    name: "Report".into(),
                    media_type: "text/plain".into(),
                },
                &content.put_verified(&bytes).unwrap(),
            )
        })
        .unwrap();

    let socket = dir.path().join("agentuxd.sock");
    let engine = Engine::new(store, Arc::new(FakeExecutor::default())).with_artifact_store(content);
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
    let mut client = agentux_api::Client::connect(&socket).await.unwrap();
    let policy = Policy::default();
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
    let get = |id: &str, sha256: &str, offset: u64, max_bytes: u64| {
        json!({ "jsonrpc": "2.0", "id": id, "method": "artifact.get", "params": {
            "protocolVersion": "v1", "organizationId": "org", "nodeId": "node-01",
            "messageId": id, "occurredAt": "2026-12-08T12:00:00Z", "commandId": id,
            "artifactId": published.artifact_id, "sha256": sha256,
            "offset": offset, "maxBytes": max_bytes,
        }})
    };
    let revision = published.revision.clone();

    // Before Command accepted the whole artifact lifecycle: no bytes.
    let partial = agentux_gateway::Negotiated::new(
        agentux_gateway::ARTIFACT_LIFECYCLE[..3]
            .iter()
            .map(|c| c.to_string())
            .collect(),
    );
    let refused = commands::handle(
        &mut client,
        &node,
        &policy,
        &partial,
        &pending,
        &mut answers,
        &get("g0", &revision, 0, 262_144),
    )
    .await;
    assert_eq!(
        refused.response["error"]["code"],
        commands::DENIED,
        "{}",
        refused.response
    );
    assert!(refused.response.get("result").is_none());

    let negotiated = agentux_gateway::Negotiated::new(
        agentux_gateway::ARTIFACT_LIFECYCLE
            .iter()
            .map(|c| c.to_string())
            .collect(),
    );
    let mut assembled = Vec::new();
    for (id, offset) in [("g1", 0u64), ("g2", 262_144)] {
        let handled = commands::handle(
            &mut client,
            &node,
            &policy,
            &negotiated,
            &pending,
            &mut answers,
            &get(id, &revision, offset, 262_144),
        )
        .await;
        let chunk = &handled.response["result"];
        assert_eq!(chunk["offset"], offset, "{}", handled.response);
        assert_eq!(chunk["byteLength"], bytes.len());
        assert_eq!(chunk["sha256"], revision.as_str());
        assert_eq!(chunk["mediaType"], "text/plain");
        assembled.extend(agentux_api::decode_bytes(chunk["dataBase64"].as_str().unwrap()).unwrap());
    }
    assert_eq!(assembled, bytes);

    for (id, sha256, offset, max_bytes) in [
        ("g3", "0".repeat(64), 0, 262_144),
        ("g4", revision.clone(), 0, 0),
        ("g5", revision.clone(), bytes.len() as u64, 1),
    ] {
        let handled = commands::handle(
            &mut client,
            &node,
            &policy,
            &negotiated,
            &pending,
            &mut answers,
            &get(id, &sha256, offset, max_bytes),
        )
        .await;
        assert!(
            handled.response.get("result").is_none(),
            "{id}: {}",
            handled.response
        );
        assert!(
            handled.response["error"].is_object(),
            "{id}: {}",
            handled.response
        );
    }
}
