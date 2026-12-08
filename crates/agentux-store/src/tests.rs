use super::*;
use agentux_api::{TaskChange, TaskStatus};

fn sample_run(project_id: &str) -> RunRecord {
    let now = now_ms();
    RunRecord {
        run: Run {
            id: new_id(),
            project_id: project_id.into(),
            title: "Fix login".into(),
            prompt: Some("Fix the login bug".into()),
            issue: Some(42),
            branch: None,
            worktree: None,
            steps: vec![StepKind::Implement, StepKind::Gate],
            step_index: 0,
            step: StepKind::Implement,
            status: RunStatus::Running,
            roles: [("implementer".to_string(), "claude-code".to_string())].into(),
            checks: vec![],
            gate_attempt: 0,
            gate_max_attempts: 3,
            review_round: 0,
            review_max_rounds: 0,
            budget_usd: Some(10.0),
            started_at: now,
            updated_at: now,
            finished_at: None,
            pull_request: None,
            activity: "starting".into(),
            error: None,
            cost_usd: 0.0,
            sessions: BTreeMap::new(),
            models: BTreeMap::new(),
            origin: None,
            agent_isolation: None,
        },
        phase: Phase::Setup,
        loops: BTreeMap::new(),
        feedback: None,
        config_yaml: None,
        base_commit: None,
    }
}

fn business_projection(
    projection_type: snapshot::BusinessProjectionKind,
    id: &str,
    organization_id: &str,
    run_id: Option<&str>,
    status: &str,
) -> snapshot::BusinessProjection {
    let id_field = match projection_type {
        snapshot::BusinessProjectionKind::Artifact => "artifactId",
        snapshot::BusinessProjectionKind::Task => "taskId",
        snapshot::BusinessProjectionKind::Command => "commandId",
    };
    let mut current_state = serde_json::Map::new();
    current_state.insert(id_field.into(), id.into());
    current_state.insert("organizationId".into(), organization_id.into());
    current_state.insert("status".into(), status.into());
    match projection_type {
        snapshot::BusinessProjectionKind::Artifact => {
            current_state.insert("uri".into(), "artifact://artifact".into());
            current_state.insert("mediaType".into(), "text/plain".into());
            current_state.insert("sha256".into(), "a".repeat(64).into());
        }
        snapshot::BusinessProjectionKind::Command => {
            current_state.insert("method".into(), "run.start".into());
        }
        snapshot::BusinessProjectionKind::Task => {}
    }
    if let Some(run_id) = run_id {
        current_state.insert("runId".into(), run_id.into());
    }
    let mut state = current_state.clone();
    let current_state = serde_json::Value::Object(current_state);
    state.insert("currentState".into(), current_state);
    snapshot::BusinessProjection {
        projection_type,
        id: id.into(),
        organization_id: organization_id.into(),
        run_id: run_id.map(str::to_string),
        state: serde_json::Value::Object(state),
    }
}

#[test]
fn command_run_origin_deduplicates_retries_in_one_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("state.db")).unwrap();
    let project = store
        .write(|tx| tx.register_project("app", dir.path().to_str().unwrap()))
        .unwrap();
    let mut first = sample_run("project-1");
    first.run.project_id = project.id;
    first.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: Some("v1".into()),
    });
    let (inserted, created) = store.write(|tx| tx.insert_command_run(&first)).unwrap();
    assert!(created);
    assert_eq!(inserted.run.id, first.run.id);
    let first_sequence = store.read(|tx| tx.last_event_seq()).unwrap();

    let mut retry = sample_run("project-1");
    retry.run.project_id = first.run.project_id.clone();
    retry.run.origin = first.run.origin.clone();
    let (returned, created) = store.write(|tx| tx.insert_command_run(&retry)).unwrap();

    assert!(!created);
    assert_eq!(returned.run.id, first.run.id);
    assert_eq!(returned.run.prompt, first.run.prompt);
    assert_eq!(
        store.read(|tx| tx.last_event_seq()).unwrap(),
        first_sequence
    );
    assert_eq!(store.read(|tx| tx.runs(None)).unwrap().len(), 1);

    let mut changed_retry = retry;
    changed_retry.run.prompt = Some("a different request".into());
    assert!(
        store
            .write(|tx| tx.insert_command_run(&changed_retry))
            .is_err()
    );
    assert_eq!(
        store.read(|tx| tx.last_event_seq()).unwrap(),
        first_sequence
    );
}

#[test]
fn artifact_publication_is_bound_idempotent_and_tombstoned() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("state.db")).unwrap();
    let project = store
        .write(|tx| tx.register_project("app", dir.path().to_str().unwrap()))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: Some("v1".into()),
    });
    store.write(|tx| tx.insert_run(&record)).unwrap();
    store
        .write(|tx| {
            tx.insert_session(&Session {
                id: "session-a".into(),
                run_id: record.run.id.clone(),
                project_id: project.id.clone(),
                role: "implementer".into(),
                harness: "claude-code".into(),
                model: None,
                state: SessionState::Active,
                cwd: dir.path().display().to_string(),
                usage: SessionUsage::default(),
                started_at: now_ms(),
                updated_at: now_ms(),
                ended_at: None,
                vendor_session_id: None,
            })
        })
        .unwrap();
    // A session with no Core-assigned agent task cannot publish.
    let unattributed = artifact::Publication {
        organization_id: "org-a".into(),
        run_id: record.run.id.clone(),
        session_id: "session-a".into(),
        producer_id: "agentux-report".into(),
        producer_key: "report".into(),
        publication_id: "publication-a".into(),
        name: "Report".into(),
        media_type: "text/markdown".into(),
    };
    let unattributed_content = artifact_store::ContentStore::open(dir.path().join("artifacts"))
        .unwrap()
        .put_verified(b"a")
        .unwrap();
    let refused = store
        .write(|tx| tx.publish_artifact(&unattributed, &unattributed_content))
        .unwrap_err();
    assert!(
        refused.to_string().contains("Core-assigned agent task"),
        "{refused}"
    );
    // The implement step's task runs in that session.
    store
        .write(|tx| {
            let attempt = tx.start_attempt(&record.run.id, 0, StepKind::Implement)?;
            tx.start_task(&attempt, "implementer")
        })
        .unwrap();
    let task = store
        .read(|tx| tx.tasks_of_run(&record.run.id))
        .unwrap()
        .remove(0);
    assert_eq!(task.session_id.as_deref(), Some("session-a"));

    let publication = artifact::Publication {
        organization_id: "org-a".into(),
        run_id: record.run.id.clone(),
        session_id: "session-a".into(),
        producer_id: "agentux-report".into(),
        producer_key: "report".into(),
        publication_id: "publication-a".into(),
        name: "Report".into(),
        media_type: "text/markdown".into(),
    };
    let content = artifact_store::ContentStore::open(dir.path().join("artifacts"))
        .unwrap()
        .put_verified(b"a")
        .unwrap();
    let first = store
        .write(|tx| tx.publish_artifact(&publication, &content))
        .unwrap();
    assert!(first.created);
    assert_eq!(first.agent_id, task.agent_id);

    let event_head = store.read(|tx| tx.last_event_seq()).unwrap();
    let retry = store
        .write(|tx| tx.publish_artifact(&publication, &content))
        .unwrap();
    assert_eq!(retry.artifact_id, first.artifact_id);
    assert_eq!(retry.sequence, first.sequence);
    assert!(!retry.created);
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), event_head);

    let mut conflicting_retry = publication.clone();
    conflicting_retry.name = "Different report".into();
    assert!(
        store
            .write(|tx| tx.publish_artifact(&conflicting_retry, &content))
            .is_err()
    );

    let mut second_publication = publication.clone();
    second_publication.publication_id = "publication-b".into();
    second_publication.name = "Updated report".into();
    let second_content = artifact_store::ContentStore::open(dir.path().join("artifacts"))
        .unwrap()
        .put_verified(b"updated")
        .unwrap();
    let updated = store
        .write(|tx| tx.publish_artifact(&second_publication, &second_content))
        .unwrap();
    assert_eq!(updated.artifact_id, first.artifact_id);
    assert!(updated.sequence > first.sequence);

    store
        .write(|tx| {
            tx.replace_node_state(&node_state(agentux_api::NodeOperationalStatus::Ready, 1))
        })
        .unwrap();
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources_for_node("org-a", Some("node-a"), now_ms()))
        .unwrap();
    let projection = capture
        .business_projections
        .iter()
        .find(|entry| entry.id == first.artifact_id)
        .and_then(|entry| entry.state.as_ref())
        .unwrap();
    let expected_uri = format!(
        "artifact://node-a/{}/{}",
        first.artifact_id, updated.revision
    );
    assert_eq!(projection["uri"], expected_uri);
    assert_eq!(projection["currentState"]["uri"], expected_uri);

    let old_retry = store
        .write(|tx| tx.publish_artifact(&publication, &content))
        .unwrap();
    assert_eq!(old_retry.revision, first.revision);
    assert_eq!(old_retry.sequence, first.sequence);

    let removed_sequence = store
        .write(|tx| tx.remove_artifact("org-a", &first.artifact_id, "other-session"))
        .unwrap_err();
    assert!(
        removed_sequence
            .to_string()
            .contains("original producer session")
    );
    let removed_sequence = store
        .write(|tx| tx.remove_artifact("org-a", &first.artifact_id, "session-a"))
        .unwrap()
        .unwrap();
    assert!(removed_sequence > first.sequence);
    assert!(
        store
            .write(|tx| tx.publish_artifact(&publication, &content))
            .is_ok()
    );
    assert_eq!(
        store
            .write(|tx| tx.remove_artifact("org-a", &first.artifact_id, "session-a"))
            .unwrap(),
        Some(removed_sequence)
    );
    assert!(
        store
            .write(|tx| tx.remove_artifact("org-b", &first.artifact_id, "session-a"))
            .unwrap()
            .is_none()
    );

    // artifact.get: the removed revision stays readable while retained, is
    // gone once retention ends, and is never another organization's.
    let access = |organization_id: &str, now: i64| {
        store
            .read(|tx| {
                tx.artifact_revision_access(
                    organization_id,
                    &first.artifact_id,
                    &updated.revision,
                    now,
                )
            })
            .unwrap()
    };
    let (media_type, byte_length, readable) = access("org-a", now_ms()).unwrap();
    assert_eq!(media_type, "text/markdown");
    assert_eq!(byte_length, b"updated".len() as u64);
    assert!(readable, "retained after removal");
    assert!(
        !access("org-a", i64::MAX).unwrap().2,
        "gone after retention"
    );
    assert!(access("org-b", now_ms()).is_none());
    assert!(
        store
            .read(|tx| tx.artifact_revision_access(
                "org-a",
                &first.artifact_id,
                &"0".repeat(64),
                now_ms()
            ))
            .unwrap()
            .is_none(),
        "a digest the artifact never had"
    );
}

#[test]
fn command_lifecycle_projection_is_safe_scoped_and_transitioned() {
    let store = Store::open_in_memory().unwrap();
    let update = |status| agentux_api::rpc::CommandProjectionUpdate {
        organization_id: "org-a".into(),
        command_id: "cmd-1".into(),
        method: "bus.post".into(),
        status,
        run_id: None,
        operation_idempotency_key: None,
    };
    let received = update(agentux_api::rpc::CommandLifecycleStatus::Received);
    assert_eq!(
        store
            .write(|tx| tx.update_command_projection(&received))
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        store
            .write(|tx| tx.update_command_projection(&received))
            .unwrap(),
        None
    );
    let executing = update(agentux_api::rpc::CommandLifecycleStatus::Executing);
    assert_eq!(
        store
            .write(|tx| tx.update_command_projection(&executing))
            .unwrap(),
        Some(2)
    );
    assert!(
        store
            .write(|tx| tx.update_command_projection(&executing))
            .is_err()
    );
    let completed = update(agentux_api::rpc::CommandLifecycleStatus::Completed);
    assert_eq!(
        store
            .write(|tx| tx.update_command_projection(&completed))
            .unwrap(),
        Some(3)
    );

    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    let command = capture
        .business_projections
        .iter()
        .find(|p| p.id == "cmd-1")
        .unwrap();
    let state = command.state.as_ref().unwrap();
    assert_eq!(state["status"], "completed");
    assert_eq!(state["method"], "bus.post");
    assert!(state.get("params").is_none());
    assert!(state.get("providerToken").is_none());

    let invalid = update(agentux_api::rpc::CommandLifecycleStatus::AwaitingConfirmation);
    assert!(
        store
            .write(|tx| tx.update_command_projection(&invalid))
            .is_err()
    );
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 3);
}

#[test]
fn command_run_start_replay_requires_the_same_core_deduplication_key() {
    use agentux_api::rpc::CommandLifecycleStatus as Status;

    let store = Store::open_in_memory().unwrap();
    let update = |status, key: &str| agentux_api::rpc::CommandProjectionUpdate {
        organization_id: "org-a".into(),
        command_id: "cmd-run-start".into(),
        method: "run.start".into(),
        status,
        run_id: None,
        operation_idempotency_key: Some(key.into()),
    };
    store
        .write(|tx| tx.update_command_projection(&update(Status::Received, "mission-run-a")))
        .unwrap();
    store
        .write(|tx| tx.update_command_projection(&update(Status::Executing, "mission-run-a")))
        .unwrap();
    store
        .write(|tx| tx.update_command_projection(&update(Status::Interrupted, "mission-run-a")))
        .unwrap();
    assert_eq!(
        store
            .write(|tx| tx.update_command_projection(&update(Status::Executing, "mission-run-a")))
            .unwrap(),
        Some(4)
    );
    let sequence = store.read(|tx| tx.last_event_seq()).unwrap();

    assert_eq!(
        store
            .write(|tx| tx.update_command_projection(&update(Status::Executing, "mission-run-a")))
            .unwrap(),
        None
    );
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), sequence);
    store
        .write(|tx| tx.update_command_projection(&update(Status::Completed, "mission-run-a")))
        .unwrap();
    assert!(
        store
            .write(|tx| tx.update_command_projection(&update(Status::Executing, "mission-run-a")))
            .unwrap()
            .is_some()
    );
    let final_sequence = store.read(|tx| tx.last_event_seq()).unwrap();
    assert!(
        store
            .write(|tx| tx.update_command_projection(&update(Status::Executing, "mission-run-b")))
            .is_err()
    );
    assert_eq!(
        store.read(|tx| tx.last_event_seq()).unwrap(),
        final_sequence
    );

    let with_local_run_id = |status, run_id| agentux_api::rpc::CommandProjectionUpdate {
        organization_id: "org-a".into(),
        command_id: "cmd-local-run-id".into(),
        method: "run.start".into(),
        status,
        run_id,
        operation_idempotency_key: Some("mission-run-b".into()),
    };
    let project = store
        .write(|tx| tx.register_project("app", "/tmp/command-run-start"))
        .unwrap();
    let mut local_run = sample_run(&project.id);
    local_run.run.id = "local-run-1".into();
    local_run.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-b".into(),
        command_run_id: "mission-run-b".into(),
        definition_version: None,
    });
    store.write(|tx| tx.insert_run(&local_run)).unwrap();
    store
        .write(|tx| tx.update_command_projection(&with_local_run_id(Status::Received, None)))
        .unwrap();
    store
        .write(|tx| {
            tx.update_command_projection(&with_local_run_id(
                Status::Executing,
                Some("local-run-1".into()),
            ))
        })
        .unwrap();
    store
        .write(|tx| {
            tx.update_command_projection(&with_local_run_id(
                Status::Completed,
                Some("local-run-1".into()),
            ))
        })
        .unwrap();
    store
        .write(|tx| tx.update_command_projection(&with_local_run_id(Status::Executing, None)))
        .unwrap();
    assert!(
        store
            .write(|tx| {
                tx.update_command_projection(&with_local_run_id(
                    Status::Completed,
                    Some("local-run-2".into()),
                ))
            })
            .is_err()
    );
}

#[test]
fn claimed_run_start_can_resume_from_pending_confirmation() {
    use agentux_api::rpc::CommandLifecycleStatus as Status;

    let store = Store::open_in_memory().unwrap();
    let update = |status| agentux_api::rpc::CommandProjectionUpdate {
        organization_id: "org-a".into(),
        command_id: "cmd-confirmed-start".into(),
        method: "run.start".into(),
        status,
        run_id: None,
        operation_idempotency_key: Some("mission-run-a".into()),
    };
    store
        .write(|tx| tx.update_command_projection(&update(Status::Received)))
        .unwrap();
    store
        .write(|tx| tx.update_command_projection(&update(Status::AwaitingConfirmation)))
        .unwrap();
    assert!(
        store
            .write(|tx| tx.update_command_projection(&update(Status::Executing)))
            .is_err()
    );
    store
        .write(|tx| tx.update_command_projection(&update(Status::Confirmed)))
        .unwrap();
    assert!(
        store
            .write(|tx| tx.update_command_projection(&update(Status::Executing)))
            .unwrap()
            .is_some()
    );
}

fn harness_info(id: &str, installed: bool) -> agentux_api::rpc::HarnessInfo {
    agentux_api::rpc::HarnessInfo {
        id: id.into(),
        command: format!("{id}-cli"),
        installed,
        signed_in: Some(installed),
        experimental: false,
        limits: vec![],
        version: Some("1.2.3".into()),
        usage: Default::default(),
        quota: vec![],
    }
}

fn node_state(
    status: agentux_api::NodeOperationalStatus,
    active_runs: u64,
) -> agentux_api::NodeState {
    agentux_api::NodeState {
        node_id: "node-a".into(),
        status,
        capacity: serde_json::json!({"activeRuns": active_runs, "waitingForHuman": 0}),
    }
}

fn node_alert(
    status: agentux_api::NodeAlertStatus,
    last_observed_at: &str,
) -> agentux_api::NodeAlertState {
    agentux_api::NodeAlertState {
        alert_id: "harness-claude-unavailable".into(),
        producer: "harness-monitor".into(),
        code: "harness_unavailable".into(),
        condition_key: "harness:claude".into(),
        summary: if status == agentux_api::NodeAlertStatus::Resolved {
            "Claude harness is available again."
        } else {
            "Claude harness is unavailable."
        }
        .into(),
        first_observed_at: "2026-11-05T12:00:00Z".into(),
        last_observed_at: last_observed_at.into(),
        status,
    }
}

#[test]
fn node_and_alert_sources_are_sequenced_durable_and_captured_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();

    let first_node = node_state(agentux_api::NodeOperationalStatus::Ready, 0);
    assert_eq!(
        store
            .write(|tx| tx.replace_node_state(&first_node))
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        store
            .write(|tx| tx.replace_node_state(&first_node))
            .unwrap(),
        None
    );
    let changed_node = node_state(agentux_api::NodeOperationalStatus::Draining, 1);
    assert_eq!(
        store
            .write(|tx| tx.replace_node_state(&changed_node))
            .unwrap(),
        Some(2)
    );
    assert_eq!(
        store
            .write(|tx| {
                tx.upsert_node_alert(&node_alert(
                    agentux_api::NodeAlertStatus::Active,
                    "2026-11-05T12:00:00Z",
                ))
            })
            .unwrap(),
        Some(3)
    );
    assert_eq!(
        store
            .write(|tx| {
                tx.upsert_node_alert(&node_alert(
                    agentux_api::NodeAlertStatus::Resolved,
                    "2026-11-05T12:05:00Z",
                ))
            })
            .unwrap(),
        Some(4)
    );
    assert_eq!(
        store
            .write(|tx| tx.remove_node_alert("harness-claude-unavailable"))
            .unwrap(),
        Some(5)
    );
    drop(store);

    let reopened = Store::open(&path).unwrap();
    let captured = reopened
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert_eq!(captured.captured_event_head, 5);
    assert_eq!(captured.node.as_ref().unwrap().updated_sequence, 2);
    assert_eq!(
        captured.node.as_ref().unwrap().state.status,
        agentux_api::NodeOperationalStatus::Draining
    );
    assert_eq!(captured.node_alerts.len(), 1);
    assert_eq!(captured.node_alerts[0].removed_at_sequence, Some(5));
    assert_eq!(captured.node_alerts[0].updated_sequence, 5);
    assert!(captured.node_alerts[0].state.is_none());

    let events = reopened.read(|tx| tx.events_since(0, None)).unwrap();
    assert!(matches!(
        &events[0].body,
        EventBody::NodeStatusChanged { .. }
    ));
    assert!(matches!(
        &events[1].body,
        EventBody::NodeStatusChanged { .. }
    ));
    assert!(matches!(
        &events[2].body,
        EventBody::NodeAlertChanged { .. }
    ));
    assert!(matches!(
        &events[3].body,
        EventBody::NodeAlertChanged { .. }
    ));
    assert!(matches!(
        &events[4].body,
        EventBody::NodeAlertChanged { .. }
    ));
}

#[test]
fn node_source_rejects_invalid_status_and_cross_identity_updates() {
    let store = Store::open_in_memory().unwrap();
    let offline = serde_json::from_value::<agentux_api::NodeState>(serde_json::json!({
        "nodeId": "node-a",
        "status": "offline",
        "capacity": {"activeRuns": 0}
    }));
    assert!(offline.is_err());
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 0);
    let mut invalid = node_state(agentux_api::NodeOperationalStatus::Ready, 0);
    invalid.capacity = serde_json::json!([]);
    assert!(store.write(|tx| tx.replace_node_state(&invalid)).is_err());
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 0);

    store
        .write(|tx| {
            tx.replace_node_state(&node_state(agentux_api::NodeOperationalStatus::Ready, 0))
        })
        .unwrap();
    invalid = node_state(agentux_api::NodeOperationalStatus::Ready, 1);
    invalid.node_id = "node-b".into();
    assert!(store.write(|tx| tx.replace_node_state(&invalid)).is_err());
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 1);
}

#[test]
fn node_alert_source_rejects_blank_or_unordered_state() {
    let store = Store::open_in_memory().unwrap();
    let mut blank = node_alert(agentux_api::NodeAlertStatus::Active, "2026-11-05T12:00:00Z");
    blank.summary = "  ".into();
    assert!(store.write(|tx| tx.upsert_node_alert(&blank)).is_err());
    let reversed = node_alert(agentux_api::NodeAlertStatus::Active, "2026-11-05T11:59:59Z");
    assert!(store.write(|tx| tx.upsert_node_alert(&reversed)).is_err());
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 0);
}

#[test]
fn empty_node_alert_inventory_is_distinguished_from_never_observed() {
    let store = Store::open_in_memory().unwrap();
    let before = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(before.node.is_none());
    assert!(before.node_alerts.is_empty());
    assert!(
        before
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::Node)
    );
    assert!(
        before
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::NodeAlert)
    );

    store
        .write(|tx| {
            tx.replace_node_state(&node_state(agentux_api::NodeOperationalStatus::Ready, 0))?;
            tx.replace_node_alert_inventory(&[])
        })
        .unwrap();
    let after = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(after.node.is_some());
    assert!(after.node_alerts.is_empty());
    assert!(!after.unavailable.iter().any(|entry| matches!(
        entry.kind,
        snapshot::ProjectionKind::Node | snapshot::ProjectionKind::NodeAlert
    )));
}

#[test]
fn harness_source_updates_tombstones_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();

    let duplicate = store.write(|tx| {
        tx.replace_harness_inventory(&[harness_info("codex", true), harness_info("codex", false)])
    });
    assert!(duplicate.is_err());
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 0);

    let created_sequence = store
        .write(|tx| tx.replace_harness_inventory(&[harness_info("codex", true)]))
        .unwrap()
        .unwrap();
    assert_eq!(created_sequence, 1);
    let initial = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    let state = initial.harnesses[0].state.as_ref().unwrap();
    assert_eq!(state["harnessId"], "codex");
    assert_eq!(state["currentState"]["installed"], true);
    assert!(state.get("command").is_none());
    assert!(state.get("token").is_none());
    assert_eq!(
        store
            .write(|tx| tx.replace_harness_inventory(&[harness_info("codex", true)]))
            .unwrap(),
        None
    );

    let updated_sequence = store
        .write(|tx| tx.replace_harness_inventory(&[harness_info("codex", false)]))
        .unwrap()
        .unwrap();
    let removed_sequence = store
        .write(|tx| tx.replace_harness_inventory(&[]))
        .unwrap()
        .unwrap();
    assert_eq!(updated_sequence, 2);
    assert_eq!(removed_sequence, 3);
    drop(store);

    let reopened = Store::open(&path).unwrap();
    let captured = reopened
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert_eq!(captured.captured_event_head, 3);
    assert_eq!(captured.harnesses.len(), 1);
    assert_eq!(captured.harnesses[0].id, "codex");
    assert_eq!(captured.harnesses[0].removed_at_sequence, Some(3));
    assert_eq!(captured.harnesses[0].updated_sequence, 3);
    assert_eq!(captured.harnesses[0].state, None);

    let events = reopened.read(|tx| tx.events_since(0, None)).unwrap();
    assert!(matches!(
        &events[0].body,
        EventBody::HarnessStatus { harnesses } if harnesses.len() == 1
    ));
    assert!(matches!(
        &events[1].body,
        EventBody::HarnessStatus { harnesses } if !harnesses[0].installed
    ));
    assert!(matches!(
        &events[2].body,
        EventBody::HarnessStatus { harnesses } if harnesses.is_empty()
    ));
}

#[test]
fn harness_inventory_is_unavailable_until_the_gateway_observes_it() {
    let store = Store::open_in_memory().unwrap();
    let before = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(
        before
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::Harness)
    );

    assert_eq!(
        store.write(|tx| tx.replace_harness_inventory(&[])).unwrap(),
        Some(1)
    );
    let after = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(
        !after
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::Harness)
    );
    assert!(after.harnesses.is_empty());
    assert_eq!(after.captured_event_head, 1);
}

#[test]
fn harness_capture_matches_the_last_committed_inventory_event_under_concurrency() {
    use std::sync::Barrier;

    let store = Store::open_in_memory().unwrap();
    store
        .write(|tx| tx.replace_harness_inventory(&[harness_info("codex", true)]))
        .unwrap();
    let barrier = std::sync::Arc::new(Barrier::new(2));
    let writer_store = store.clone();
    let writer_barrier = barrier.clone();
    let writer = std::thread::spawn(move || {
        writer_barrier.wait();
        for index in 0..100 {
            writer_store
                .write(|tx| tx.replace_harness_inventory(&[harness_info("codex", index % 2 == 0)]))
                .unwrap();
            std::thread::yield_now();
        }
    });
    let reader_store = store.clone();
    let reader = std::thread::spawn(move || {
        barrier.wait();
        for _ in 0..100 {
            let (captured, events) = reader_store
                .read(|tx| {
                    Ok::<_, Error>((
                        tx.capture_checkpoint_sources("org-a", now_ms())?,
                        tx.events_since(0, None)?,
                    ))
                })
                .unwrap();
            let (sequence, event_installed) = events
                .iter()
                .filter_map(|event| match &event.body {
                    EventBody::HarnessStatus { harnesses }
                        if event.seq <= captured.captured_event_head =>
                    {
                        Some((event.seq, harnesses[0].installed))
                    }
                    _ => None,
                })
                .next_back()
                .unwrap();
            let source = captured
                .harnesses
                .iter()
                .find(|entry| entry.id == "codex")
                .unwrap();
            assert_eq!(source.updated_sequence, sequence);
            assert_eq!(source.state.as_ref().unwrap()["installed"], event_installed);
        }
    });
    writer.join().unwrap();
    reader.join().unwrap();
}

#[test]
fn snapshot_binding_is_immutable_and_survives_restart_in_core_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let now = now_ms();
    let materialized = snapshot::MaterializedSnapshot {
        organization_id: "org-a".into(),
        node_id: "node-a".into(),
        checkpoint_id: "checkpoint-1".into(),
        snapshot_id: "snapshot-1".into(),
        captured_event_head: 0,
        created_at_ms: now,
        expires_at_ms: now + snapshot::MIN_RETENTION.as_millis() as i64,
        payload: serde_json::json!({"entries": []}),
    };
    let binding = agentux_api::rpc::SnapshotBinding {
        organization_id: "org-a".into(),
        node_id: "node-a".into(),
        checkpoint_id: "checkpoint-1".into(),
        snapshot_id: "snapshot-1".into(),
        captured_event_head: 0,
        high_water_sequence: 7,
    };
    let stored = store
        .write(|tx| {
            tx.materialize_snapshot(&materialized)?;
            tx.bind_snapshot(&binding)
        })
        .unwrap();
    assert_eq!(stored, binding);
    assert_eq!(
        store.write(|tx| tx.bind_snapshot(&binding)).unwrap(),
        binding
    );

    let mut conflict = binding.clone();
    conflict.high_water_sequence = 8;
    assert!(store.write(|tx| tx.bind_snapshot(&conflict)).is_err());
    drop(store);

    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened
            .read(|tx| tx.snapshot_binding("org-a", "node-a", "checkpoint-1"))
            .unwrap(),
        Some(binding)
    );
}

#[test]
fn business_projection_validation_accepts_protocol_minimum_state() {
    for (projection_type, id, id_field, run_id, status) in [
        (
            snapshot::BusinessProjectionKind::Artifact,
            "artifact-1",
            "artifactId",
            None,
            None,
        ),
        (
            snapshot::BusinessProjectionKind::Task,
            "task-1",
            "taskId",
            Some("run-1"),
            Some("running"),
        ),
        (
            snapshot::BusinessProjectionKind::Command,
            "command-1",
            "commandId",
            None,
            Some("completed"),
        ),
    ] {
        let mut state = serde_json::json!({
            id_field: id,
            "organizationId": "org-a",
            "currentState": { "opaqueCurrentValue": true },
        });
        if let Some(run_id) = run_id {
            state["runId"] = run_id.into();
        }
        if let Some(status) = status {
            state["status"] = status.into();
        }
        let projection = snapshot::BusinessProjection {
            projection_type,
            id: id.into(),
            organization_id: "org-a".into(),
            run_id: run_id.map(str::to_string),
            state,
        };
        projection.validate().unwrap();
        if matches!(
            projection_type,
            snapshot::BusinessProjectionKind::Task | snapshot::BusinessProjectionKind::Command
        ) {
            let mut missing_status = projection.clone();
            missing_status
                .state
                .as_object_mut()
                .unwrap()
                .remove("status");
            assert!(missing_status.validate().is_err());
        }
    }
}

#[test]
fn same_projection_id_can_exist_in_separate_organizations() {
    let store = Store::open_in_memory().unwrap();
    for organization_id in ["org-a", "org-b"] {
        let projection = business_projection(
            snapshot::BusinessProjectionKind::Command,
            "command-shared-id",
            organization_id,
            None,
            "completed",
        );
        store
            .write(|tx| tx.upsert_business_projection(&projection))
            .unwrap();
    }
    for organization_id in ["org-a", "org-b"] {
        let captured = store
            .read(|tx| tx.capture_checkpoint_sources(organization_id, now_ms()))
            .unwrap();
        let entries = captured
            .business_projections
            .iter()
            .filter(|entry| entry.id == "command-shared-id")
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].organization_id, organization_id);
    }
}

#[test]
fn artifact_projection_does_not_require_optional_fields_or_run_link() {
    let store = Store::open_in_memory().unwrap();
    let projection = snapshot::BusinessProjection {
        projection_type: snapshot::BusinessProjectionKind::Artifact,
        id: "artifact-minimal".into(),
        organization_id: "org-a".into(),
        run_id: None,
        state: serde_json::json!({
            "artifactId": "artifact-minimal",
            "organizationId": "org-a",
            "currentState": { "opaque": true },
        }),
    };
    store
        .write(|tx| tx.upsert_business_projection(&projection))
        .unwrap();
    let captured = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(captured.business_projections.iter().any(|entry| {
        entry.projection_type == snapshot::BusinessProjectionKind::Artifact
            && entry.id == "artifact-minimal"
    }));
}

#[test]
fn business_projections_round_trip_update_tombstone_and_isolate_organizations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut run = sample_run(&project.id);
    run.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: None,
    });
    store.write(|tx| tx.insert_run(&run)).unwrap();

    for (kind, id, run_id) in [
        (
            snapshot::BusinessProjectionKind::Artifact,
            "artifact-1",
            Some(run.run.id.as_str()),
        ),
        (
            snapshot::BusinessProjectionKind::Task,
            "task-1",
            Some(run.run.id.as_str()),
        ),
        (snapshot::BusinessProjectionKind::Command, "command-1", None),
    ] {
        let created = business_projection(kind, id, "org-a", run_id, "running");
        store
            .write(|tx| tx.upsert_business_projection(&created))
            .unwrap();
        let updated = business_projection(kind, id, "org-a", run_id, "completed");
        store
            .write(|tx| tx.upsert_business_projection(&updated))
            .unwrap();

        let scoped = store
            .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
            .unwrap();
        let entry = scoped
            .business_projections
            .iter()
            .find(|entry| entry.projection_type == kind && entry.id == id)
            .unwrap();
        assert_eq!(entry.state.as_ref().unwrap()["status"], "completed");
        assert!(entry.updated_sequence > 0);
        let restarted = Store::open(&path).unwrap();
        assert_eq!(
            restarted
                .read(|tx| tx.business_projections("org-a"))
                .unwrap()
                .iter()
                .find(|entry| entry.projection_type == kind && entry.id == id)
                .unwrap()
                .state
                .as_ref()
                .unwrap()["status"],
            "completed"
        );
        assert!(
            store
                .read(|tx| tx.capture_checkpoint_sources("org-b", now_ms()))
                .unwrap()
                .business_projections
                .iter()
                .all(|entry| entry.id != id)
        );
        let wrong_owner =
            business_projection(kind, id, "org-b", Some(run.run.id.as_str()), "failed");
        assert!(
            store
                .write(|tx| tx.upsert_business_projection(&wrong_owner))
                .is_err()
        );

        assert!(
            store
                .write(|tx| tx.remove_business_projection(kind, id, "org-b"))
                .unwrap()
                .is_none()
        );
        let removed_sequence = store
            .write(|tx| tx.remove_business_projection(kind, id, "org-a"))
            .unwrap()
            .unwrap();
        let after_remove = store
            .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
            .unwrap();
        assert_eq!(
            after_remove
                .business_projections
                .iter()
                .find(|entry| entry.projection_type == kind && entry.id == id)
                .unwrap()
                .removed_at_sequence,
            Some(removed_sequence)
        );
    }

    drop(store);
    let reopened = Store::open(&path).unwrap();
    let captured = reopened
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    for id in ["artifact-1", "task-1", "command-1"] {
        let tombstone = captured
            .business_projections
            .iter()
            .find(|entry| entry.id == id)
            .unwrap();
        assert!(tombstone.state.is_none());
        assert!(tombstone.removed_at_sequence.unwrap() > 0);
    }
    let unavailable = snapshot::unavailable_projections();
    assert!(
        unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::Artifact)
    );
    assert_eq!(
        snapshot::ProjectionKind::Artifact.source_kind(),
        snapshot::SourceKind::Unavailable
    );
    // Core-owned agent work is the only task producer, and the enrolled
    // gateway the only Command lifecycle producer: both are connected.
    for kind in [
        snapshot::ProjectionKind::Task,
        snapshot::ProjectionKind::Command,
    ] {
        assert!(!unavailable.iter().any(|entry| entry.kind == kind));
        assert_eq!(kind.source_kind(), snapshot::SourceKind::Sourced);
    }
}

#[test]
fn business_projection_capture_and_event_head_share_one_write_boundary() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut run = sample_run(&project.id);
    run.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: None,
    });
    let command = business_projection(
        snapshot::BusinessProjectionKind::Command,
        "command-1",
        "org-a",
        None,
        "completed",
    );
    // Protocol #17's valid command projection is organization-scoped and
    // does not require a runId; command-level operations can be origin-less.
    assert!(command.run_id.is_none());
    store
        .write(|tx| {
            tx.insert_run(&run)?;
            tx.upsert_business_projection(&command)
        })
        .unwrap();

    let captured = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    let command = captured
        .business_projections
        .iter()
        .find(|entry| entry.id == "command-1")
        .unwrap();
    assert_eq!(captured.captured_event_head, command.updated_sequence);
    assert!(captured.runs.iter().any(|entry| entry.id == run.run.id));
}

#[test]
fn migrations_apply_once_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    drop(store);

    let store = Store::open(&path).unwrap();
    let version: i64 = store
        .lock()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, schema::VERSION as i64);
    assert_eq!(store.read(|tx| tx.projects()).unwrap(), [project]);
}

#[test]
fn migration_11_preserves_version_10_rows_and_scopes_projection_ids_by_org() {
    let store = Store::open_in_memory().unwrap();
    {
        let mut conn = store.lock();
        conn.execute_batch(
            "DROP TABLE snapshot_business_projections;
             CREATE TABLE snapshot_business_projections (
                 projection_type TEXT NOT NULL CHECK (projection_type IN ('artifact', 'task', 'command')),
                 projection_id TEXT NOT NULL,
                 organization_id TEXT NOT NULL,
                 run_id TEXT,
                 current_state TEXT,
                 updated_sequence INTEGER NOT NULL,
                 removed_sequence INTEGER,
                 PRIMARY KEY (projection_type, projection_id),
                 CHECK ((current_state IS NULL) = (removed_sequence IS NOT NULL))
             );
             CREATE INDEX snapshot_business_projections_by_org
                 ON snapshot_business_projections (organization_id, projection_type, projection_id);
             INSERT INTO snapshot_business_projections VALUES (
                 'command', 'command-shared-id', 'org-a', NULL,
                 '{\"commandId\":\"command-shared-id\",\"organizationId\":\"org-a\",\"status\":\"completed\",\"currentState\":{\"saved\":true}}',
                 42, NULL
             );
             DROP TABLE snapshot_capture_bindings;
             DROP TABLE snapshot_harness_inventory_state;
             DROP TABLE snapshot_harnesses;
             DROP TABLE snapshot_node_alert_inventory_state;
             DROP TABLE snapshot_node_alerts;
             DROP TABLE snapshot_node_state;
             DROP TABLE artifact_publications;
             DROP TABLE artifact_revisions;
             DROP TABLE artifact_sources;
             DROP TABLE artifacts;
             DROP TABLE artifact_integrity;
             DROP TABLE core_task_producer;
             DROP TABLE core_task_iterations;
             DROP TABLE core_tasks;
             PRAGMA user_version = 10;",
        )
        .unwrap();
        schema::migrate(&mut conn).unwrap();
    }

    let org_a = store.read(|tx| tx.business_projections("org-a")).unwrap();
    assert_eq!(org_a.len(), 1);
    assert_eq!(org_a[0].id, "command-shared-id");
    assert_eq!(org_a[0].updated_sequence, 42);

    let org_b = business_projection(
        snapshot::BusinessProjectionKind::Command,
        "command-shared-id",
        "org-b",
        None,
        "completed",
    );
    store
        .write(|tx| tx.upsert_business_projection(&org_b))
        .unwrap();
    assert_eq!(
        store
            .read(|tx| tx.business_projections("org-b"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(Store::open(&path).unwrap());
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", 999)
        .unwrap();
    assert!(matches!(Store::open(&path), Err(Error::Data(_))));
}

#[test]
fn registering_a_path_twice_returns_the_same_project() {
    let store = Store::open_in_memory().unwrap();
    let a = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let b = store
        .write(|tx| tx.register_project("other", "/src/app"))
        .unwrap();
    assert_eq!(a, b);
}

#[test]
fn runs_round_trip_with_their_private_state() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.loops.insert(1, 2);
    record.feedback = Some("lint failed".into());
    record.run.pull_request = Some(PullRequest {
        number: 7,
        url: "https://example.test/pr/7".into(),
    });
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "acme".into(),
        mission_id: "ship".into(),
        command_run_id: "run-1a2b".into(),
        definition_version: Some("definition-3".into()),
    });
    store.write(|tx| tx.insert_run(&record)).unwrap();

    let loaded = store.read(|tx| tx.run(&record.run.id)).unwrap().unwrap();
    assert_eq!(loaded, record);

    record.phase = Phase::Approval;
    record.run.step_index = 1;
    store.write(|tx| tx.save_run(&mut record)).unwrap();
    let loaded = store.read(|tx| tx.run(&record.run.id)).unwrap().unwrap();
    assert_eq!(loaded.phase, Phase::Approval);
    assert_eq!(loaded.run.step, StepKind::Gate);
    assert_eq!(
        store.read(|tx| tx.active_run_ids()).unwrap(),
        [record.run.id.clone()]
    );
}

#[test]
fn command_owned_pull_request_is_projected_and_removed_with_run_state() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/artifact-app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: Some("v1".into()),
    });
    record.run.pull_request = Some(PullRequest {
        number: 42,
        url: "https://forge.example:8443/acme/app/pull/42".into(),
    });

    store.write(|tx| tx.insert_run(&record)).unwrap();

    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    let artifact = capture
        .business_projections
        .iter()
        .find(|entry| entry.projection_type == SnapshotProjectionType::Artifact)
        .expect("Command-owned pull request is an artifact");
    assert_eq!(artifact.organization_id, "org-a");
    assert_eq!(artifact.run_id.as_deref(), Some(record.run.id.as_str()));
    let state = artifact.state.as_ref().unwrap();
    assert_eq!(state["currentState"]["kind"], "pull_request");
    assert_eq!(
        state["currentState"]["uri"],
        "https://forge.example:8443/acme/app/pull/42"
    );
    assert_eq!(state["currentState"]["number"], 42);

    record.run.pull_request = None;
    store.write(|tx| tx.save_run(&mut record)).unwrap();
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    let artifact = capture
        .business_projections
        .iter()
        .find(|entry| entry.projection_type == SnapshotProjectionType::Artifact)
        .unwrap();
    assert!(artifact.state.is_none());
    assert!(artifact.removed_at_sequence.is_some());
}

#[test]
fn malformed_pull_request_url_rolls_back_the_run_and_events() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/invalid-artifact-app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: None,
    });
    record.run.pull_request = Some(PullRequest {
        number: 42,
        url: "https://[not-ip]/pull/42".into(),
    });
    let before = store.read(|tx| tx.last_event_seq()).unwrap();

    assert!(store.write(|tx| tx.insert_run(&record)).is_err());
    assert!(store.read(|tx| tx.run(&record.run.id)).unwrap().is_none());
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), before);
}

#[test]
fn a_failed_transaction_leaves_no_trace() {
    let store = Store::open_in_memory().unwrap();
    let mut events = store.subscribe();
    let result: Result<()> = store.write(|tx| {
        tx.register_project("app", "/src/app")?;
        Err(Error::Data("boom".into()))
    });
    assert!(result.is_err());
    assert!(store.read(|tx| tx.projects()).unwrap().is_empty());
    assert!(
        store
            .read(|tx| tx.events_since(0, None))
            .unwrap()
            .is_empty()
    );
    assert!(events.try_recv().is_err());
}

#[test]
fn events_are_persisted_and_broadcast_after_commit() {
    let store = Store::open_in_memory().unwrap();
    let mut events = store.subscribe();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let record = sample_run(&project.id);
    store
        .write(|tx| {
            tx.insert_run(&record)?;
            tx.log(&record.run.id, "hello")
        })
        .unwrap();

    let persisted = store.read(|tx| tx.events_since(0, None)).unwrap();
    assert_eq!(persisted.len(), 3);
    for event in &persisted {
        assert_eq!(&events.try_recv().unwrap(), event);
    }
    let of_run = store
        .read(|tx| tx.events_since(1, Some(&record.run.id)))
        .unwrap();
    assert_eq!(of_run, persisted[1..]);
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 3);
}

#[test]
fn attempts_and_requests_are_tracked() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let record = sample_run(&project.id);
    let run_id = record.run.id.clone();
    store.write(|tx| tx.insert_run(&record)).unwrap();

    let attempt = store
        .write(|tx| tx.start_attempt(&run_id, 0, StepKind::Implement))
        .unwrap();
    let done = store
        .write(|tx| tx.finish_attempt(attempt.id, AttemptStatus::Succeeded, Some("ok")))
        .unwrap();
    assert_eq!(done.status, AttemptStatus::Succeeded);
    assert_eq!(store.read(|tx| tx.attempts(&run_id)).unwrap(), [done]);

    let request = store
        .write(|tx| {
            tx.create_request(NewRequest {
                kind: RequestKind::Plan,
                run_id: run_id.clone(),
                project_id: project.id.clone(),
                step_index: 0,
                step: StepKind::Plan,
                title: "Approve the plan".into(),
                detail: "1. do it".into(),
                session_id: None,
                options: Vec::new(),
            })
        })
        .unwrap();
    let pending = store
        .read(|tx| tx.requests(None, Some(RequestStatus::Pending)))
        .unwrap();
    assert_eq!(pending, std::slice::from_ref(&request));

    let approved = store
        .write(|tx| tx.resolve_request(&request.id, RequestStatus::Approved, Some("go")))
        .unwrap();
    assert_eq!(approved.status, RequestStatus::Approved);
    assert_eq!(approved.answer.as_deref(), Some("go"));
    assert!(approved.resolved_at.is_some());
    assert!(
        store
            .read(|tx| tx.requests(None, Some(RequestStatus::Pending)))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.read(|tx| tx.requests(Some(&run_id), None)).unwrap(),
        [approved]
    );
}

#[test]
fn sessions_round_trip_and_emit_snapshots() {
    let store = Store::open_in_memory().unwrap();
    let mut events = store.subscribe();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.base_commit = Some("abc123".into());
    record.run.cost_usd = 0.5;
    record
        .run
        .sessions
        .insert("implementer".into(), "s1".into());
    store.write(|tx| tx.insert_run(&record)).unwrap();
    let mut session = Session {
        id: "s1".into(),
        run_id: record.run.id.clone(),
        project_id: project.id.clone(),
        role: "implementer".into(),
        harness: "opencode".into(),
        model: None,
        state: SessionState::Active,
        cwd: "/src/app.worktrees/x".into(),
        usage: SessionUsage::default(),
        started_at: now_ms(),
        updated_at: now_ms(),
        ended_at: None,
        vendor_session_id: None,
    };
    store.write(|tx| tx.insert_session(&session)).unwrap();
    session.state = SessionState::Idle;
    session.usage.cost_usd = Some(0.5);
    session.vendor_session_id = Some("ses_123".into());
    store.write(|tx| tx.save_session(&mut session)).unwrap();

    let (stored_run, stored) = store
        .read(|tx| {
            Ok::<_, Error>((
                tx.run(&record.run.id)?.unwrap(),
                tx.sessions(Some(&record.run.id))?,
            ))
        })
        .unwrap();
    assert_eq!(stored, [session.clone()]);
    assert_eq!(stored_run.base_commit.as_deref(), Some("abc123"));
    assert_eq!(stored_run.run.cost_usd, 0.5);
    assert_eq!(stored_run.run.sessions["implementer"], "s1");
    assert_eq!(store.read(|tx| tx.session("s1")).unwrap(), Some(session));

    let mut kinds = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventBody::Session { session } = event.body {
            kinds.push(session.state);
        }
    }
    assert_eq!(kinds, [SessionState::Active, SessionState::Idle]);
}

#[test]
fn questions_keep_their_options_and_bus_messages_are_listed_per_run() {
    use agentux_api::{BusEndpoint, BusMessageKind};

    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let record = sample_run(&project.id);
    let run_id = record.run.id.clone();
    store.write(|tx| tx.insert_run(&record)).unwrap();

    let question = store
        .write(|tx| {
            tx.create_request(NewRequest {
                kind: RequestKind::Question,
                run_id: run_id.clone(),
                project_id: project.id.clone(),
                step_index: 0,
                step: StepKind::Implement,
                title: "implementer asks: which database?".into(),
                detail: "which database?".into(),
                session_id: Some("s1".into()),
                options: vec!["postgres".into(), "sqlite".into()],
            })
        })
        .unwrap();
    let stored = store.read(|tx| tx.request(&question.id)).unwrap().unwrap();
    assert_eq!(stored.kind, RequestKind::Question);
    assert_eq!(stored.options, ["postgres", "sqlite"]);

    let message = |id: &str, body: &str| BusMessage {
        id: id.into(),
        run_id: run_id.clone(),
        project_id: project.id.clone(),
        kind: BusMessageKind::Message,
        tool: Some("post_message".into()),
        from: BusEndpoint::Human,
        to: BusEndpoint::Role {
            role: "implementer".into(),
        },
        subject: body.into(),
        body: body.into(),
        at: now_ms(),
        turn: 1,
        max_turns: 6,
        message_id: Some(1),
        exchange: Some(1),
        in_reply_to: None,
        question_id: None,
        request_id: None,
        delivered_to: vec![],
        queued_for_role: Some("implementer".into()),
    };
    let (first, second) = (message("m1", "hello"), message("m2", "again"));
    store
        .write(|tx| {
            tx.emit(
                Some(&run_id),
                EventBody::BusMessage {
                    message: first.clone(),
                },
            )?;
            tx.log(&run_id, "not a bus message")?;
            tx.emit(
                Some(&run_id),
                EventBody::BusMessage {
                    message: second.clone(),
                },
            )
        })
        .unwrap();
    assert_eq!(
        store.read(|tx| tx.bus_messages(&run_id)).unwrap(),
        [first, second]
    );
    assert!(
        store
            .read(|tx| tx.bus_messages("other"))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_slow_transaction_does_not_stall_other_tasks() {
    use std::time::Instant;
    let store = Store::open_in_memory().unwrap();
    // The runtime has one worker. A write that holds it for the whole
    // transaction would keep the timer task from running until it ends.
    let writer = tokio::spawn(async move {
        store
            .write(|_| {
                std::thread::sleep(Duration::from_millis(300));
                Ok::<_, Error>(())
            })
            .unwrap();
        Instant::now()
    });
    let timer = tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Instant::now()
    });
    let (written, ticked) = (writer.await.unwrap(), timer.await.unwrap());
    assert!(ticked < written, "the timer waited for the transaction");
}

#[test]
fn an_id_already_in_use_is_drawn_again() {
    let store = Store::open_in_memory().unwrap();
    let taken = store
        .write(|tx| tx.register_project("demo", "/srv/demo"))
        .unwrap()
        .id;
    let mut candidates = vec!["0000beef".to_string(), taken.clone()];
    let id = store
        .read(|tx| tx.unused_id_from(Table::Projects, || candidates.pop().unwrap()))
        .unwrap();
    assert_eq!(id, "0000beef");
}

#[test]
fn harness_limits_are_kept_until_their_time_or_cleared() {
    let store = Store::open_in_memory().unwrap();
    // An hour ahead, so the limits are in force for the emitted events too.
    let t = now_ms() + 3_600_000;
    let limit = |harness: &str, model: Option<&str>, until: Option<i64>| HarnessLimit {
        harness: harness.into(),
        model: model.map(str::to_string),
        kind: agentux_api::LimitKind::Session,
        until,
        until_known: until.is_some(),
        message: "limit reached".into(),
        at: 1_000,
    };
    store
        .write(|tx| {
            tx.set_limit(&limit("claude-code", None, Some(t + 5_000)))?;
            tx.set_limit(&limit("claude-code", Some("opus"), None))?;
            tx.set_limit(&limit("codex", None, Some(t + 9_000)))?;
            // The same harness and model again replaces it.
            tx.set_limit(&limit("codex", None, Some(t + 8_000)))
        })
        .unwrap();
    let at = |now| store.read(|tx| tx.limits(now)).unwrap();
    assert_eq!(at(t + 2_000).len(), 3);
    assert_eq!(at(t + 2_000)[2].until, Some(t + 8_000));
    // Past its time a limit is not in force, whether or not it was expired.
    assert_eq!(at(t + 6_000).len(), 2);

    let expired = store.write(|tx| tx.expire_limits(t + 6_000)).unwrap();
    assert_eq!(expired, [limit("claude-code", None, Some(t + 5_000))]);
    assert_eq!(
        store
            .write(|tx| tx.clear_limits("codex", Some("opus")))
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .write(|tx| tx.clear_limits("claude-code", None))
            .unwrap(),
        1
    );
    assert_eq!(at(t + 6_000), [limit("codex", None, Some(t + 8_000))]);

    let last = store.read(|tx| tx.events_since(0, None)).unwrap();
    match &last.last().unwrap().body {
        EventBody::Limits { limits } => assert_eq!(limits.len(), 1),
        other => panic!("expected the limits in force, got {other:?}"),
    }
}
#[test]
fn snapshot_source_marks_unsupported_projections_unavailable() {
    use crate::snapshot::{ProjectionKind, SourceKind};

    let sources = ProjectionKind::ALL.map(|kind| kind.source_kind());
    assert_eq!(
        sources,
        [
            SourceKind::Sourced,
            SourceKind::Unavailable,
            SourceKind::Sourced,
            SourceKind::Derived,
            SourceKind::Sourced,
            SourceKind::Sourced,
            SourceKind::Sourced,
            SourceKind::Sourced,
            SourceKind::Sourced,
            SourceKind::Sourced,
            SourceKind::Sourced,
        ]
    );
    assert!(!crate::snapshot::checkpoint_capability_enabled());
}

#[test]
fn snapshot_materialization_is_immutable_scoped_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshot.db");
    let store = Store::open(&path).unwrap();
    let snapshot = snapshot::MaterializedSnapshot {
        organization_id: "org-a".into(),
        node_id: "node-a".into(),
        checkpoint_id: "checkpoint-a".into(),
        snapshot_id: "snapshot-a".into(),
        captured_event_head: 4,
        created_at_ms: 1_000,
        expires_at_ms: 1_000 + snapshot::MIN_RETENTION.as_millis() as i64,
        payload: serde_json::json!({"records":[1,2,3]}),
    };
    store
        .write(|tx| tx.materialize_snapshot(&snapshot))
        .unwrap();
    assert!(store.write(|tx| tx.materialize_snapshot(&snapshot)).is_ok());
    let mut changed = snapshot.clone();
    changed.payload = serde_json::json!({"records":[9]});
    assert!(store.write(|tx| tx.materialize_snapshot(&changed)).is_err());
    drop(store);

    let store = Store::open(&path).unwrap();
    let restored = store
        .read(|tx| tx.snapshot_materialization("org-a", "node-a", "checkpoint-a", 2_000))
        .unwrap()
        .unwrap();
    assert_eq!(restored, snapshot);
    let first_page = restored.page("org-a", "node-a", 0, 4, 2_000).unwrap();
    assert!(first_page.len() <= 4);
    assert_eq!(
        first_page,
        restored.page("org-a", "node-a", 0, 4, 2_000).unwrap()
    );
    let mut serialized = first_page;
    for page_index in 1..serde_json::to_vec(&snapshot.payload)
        .unwrap()
        .len()
        .div_ceil(4)
    {
        serialized.extend(
            restored
                .page("org-a", "node-a", page_index, 4, 2_000)
                .unwrap(),
        );
    }
    assert_eq!(serialized, serde_json::to_vec(&snapshot.payload).unwrap());
    assert_eq!(
        restored.page("org-b", "node-a", 0, 4, 2_000),
        Err(snapshot::PageError::ScopeMismatch)
    );
    assert_eq!(
        restored.page("org-a", "node-a", 0, 4, 16 * 60 * 1000),
        Err(snapshot::PageError::Expired)
    );
    assert_eq!(
        store
            .read(|tx| tx.snapshot_materialization(
                "org-a",
                "node-a",
                "checkpoint-a",
                16 * 60 * 1000
            ))
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .write(|tx| tx.prune_snapshot_materializations(16 * 60 * 1000))
            .unwrap(),
        1
    );
}

#[test]
fn checkpoint_capture_keeps_rows_and_event_head_in_one_sqlite_read_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("concurrent.db");
    let store = Store::open(&path).unwrap();
    let external_path = path.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (written_tx, written_rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        started_rx.recv().unwrap();
        let conn = Connection::open(external_path).unwrap();
        conn.execute(
            "INSERT INTO events (run_id, at, body) VALUES (NULL, 1, '{}')",
            [],
        )
        .unwrap();
        written_tx.send(()).unwrap();
    });
    let (projects_seen, event_head) = store
        .read(|tx| {
            let projects = tx.projects()?;
            started_tx.send(()).unwrap();
            written_rx.recv().unwrap();
            Ok::<_, Error>((projects, tx.last_event_seq()?))
        })
        .unwrap();
    writer.join().unwrap();
    assert!(projects_seen.is_empty());
    assert_eq!(event_head, 0);
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), 1);
}

fn signed_out(id: &str) -> agentux_api::rpc::HarnessInfo {
    agentux_api::rpc::HarnessInfo {
        signed_in: Some(false),
        ..harness_info(id, true)
    }
}

#[test]
fn harness_alerts_open_on_sign_out_and_resolve_on_recovery() {
    use agentux_api::NodeAlertStatus::{Active, Resolved};
    let t0 = "2026-12-07T10:00:00Z";
    let t1 = "2026-12-07T11:00:00Z";
    let opened = crate::harness_alerts(
        &[],
        &[signed_out("codex"), harness_info("claude", true)],
        t0,
    );
    assert_eq!(opened.len(), 1);
    let alert = &opened[0];
    assert_eq!(alert.alert_id, "harness-codex-signed-out");
    assert_eq!(alert.producer, "harness-monitor");
    assert_eq!(alert.code, "harness_signed_out");
    assert_eq!(alert.condition_key, "harness:codex");
    assert_eq!(alert.status, Active);
    alert.validate().unwrap();

    // Still signed out: the same alert, untouched.
    assert_eq!(
        crate::harness_alerts(&opened, &[signed_out("codex")], t1),
        opened
    );

    // Signed in again: resolved, first observation kept.
    let resolved = crate::harness_alerts(&opened, &[harness_info("codex", true)], t1);
    assert_eq!(resolved[0].status, Resolved);
    assert_eq!(resolved[0].first_observed_at, t0);
    assert_eq!(resolved[0].last_observed_at, t1);
    assert_eq!(resolved[0].summary, "The codex harness is signed in again.");
    resolved[0].validate().unwrap();

    // Uninstalled while signed out: resolved as no longer installed.
    let gone = crate::harness_alerts(&opened, &[], t1);
    assert_eq!(gone[0].status, Resolved);
    assert_eq!(gone[0].summary, "The codex harness is no longer installed.");

    // A recurrence reopens the same alert.
    let again = crate::harness_alerts(&resolved, &[signed_out("codex")], t1);
    assert_eq!(again[0].status, Active);
    assert_eq!(again[0].first_observed_at, t1);

    // Unknown sign-in opens nothing; other producers pass through.
    let unknown = agentux_api::rpc::HarnessInfo {
        signed_in: None,
        ..harness_info("gemini", true)
    };
    let other = node_alert(Active, "2026-11-05T12:00:00Z");
    let mut other = other;
    other.producer = "disk-monitor".into();
    let kept = crate::harness_alerts(&[other.clone()], &[unknown], t1);
    assert_eq!(kept, vec![other]);
}

#[test]
fn observing_the_harness_inventory_records_its_alerts_in_the_same_transaction() {
    let store = Store::open_in_memory().unwrap();
    store
        .write(|tx| {
            tx.replace_node_state(&node_state(agentux_api::NodeOperationalStatus::Ready, 0))
        })
        .unwrap();
    let first = store
        .write(|tx| tx.observe_harness_inventory(&[signed_out("codex")], "2026-12-07T10:00:00Z"))
        .unwrap();
    assert!(first.is_some());
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(
        !capture.unavailable.iter().any(|entry| matches!(
            entry.kind,
            snapshot::ProjectionKind::Harness | snapshot::ProjectionKind::NodeAlert
        )),
        "{:?}",
        capture.unavailable
    );
    let alerts: Vec<_> = capture
        .node_alerts
        .iter()
        .filter_map(|a| a.state.clone())
        .collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].alert_id, "harness-codex-signed-out");
    assert_eq!(capture.captured_event_head, first.unwrap());

    // The same inventory again is no new observation.
    let head = store.read(|tx| tx.last_event_seq()).unwrap();
    assert_eq!(
        store
            .write(|tx| tx.observe_harness_inventory(&[signed_out("codex")], "2026-12-07T10:05:00Z"))
            .unwrap(),
        None
    );
    assert_eq!(store.read(|tx| tx.last_event_seq()).unwrap(), head);

    // Signing in resolves it; the alert stays in the inventory as resolved.
    store
        .write(|tx| {
            tx.observe_harness_inventory(&[harness_info("codex", true)], "2026-12-07T11:00:00Z")
        })
        .unwrap();
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    let alert = capture.node_alerts[0].state.clone().unwrap();
    assert_eq!(alert.status, agentux_api::NodeAlertStatus::Resolved);
}

#[test]
fn a_healthy_first_inventory_reports_an_empty_but_complete_alert_inventory() {
    let store = Store::open_in_memory().unwrap();
    store
        .write(|tx| {
            tx.observe_harness_inventory(&[harness_info("codex", true)], "2026-12-07T10:00:00Z")
        })
        .unwrap();
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", now_ms()))
        .unwrap();
    assert!(capture.node_alerts.is_empty());
    assert!(
        !capture
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::NodeAlert)
    );
}

#[test]
fn an_agent_task_binds_its_session_and_pauses_while_a_person_decides() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: None,
    });
    let run_id = record.run.id.clone();
    store.write(|tx| tx.insert_run(&record)).unwrap();

    let attempt = store
        .write(|tx| {
            let attempt = tx.start_attempt(&run_id, 0, StepKind::Implement)?;
            tx.start_task(&attempt, "implementer")?;
            Ok::<_, Error>(attempt)
        })
        .unwrap();
    let task = || store.read(|tx| tx.tasks_of_run(&run_id)).unwrap().remove(0);
    assert_eq!(
        (task().status, task().session_id),
        (TaskStatus::Running, None)
    );

    let session = Session {
        id: "s1".into(),
        run_id: run_id.clone(),
        project_id: project.id.clone(),
        role: "implementer".into(),
        harness: "opencode".into(),
        model: None,
        state: SessionState::Active,
        cwd: "/src/app.worktrees/x".into(),
        usage: SessionUsage::default(),
        started_at: now_ms(),
        updated_at: now_ms(),
        ended_at: None,
        vendor_session_id: None,
    };
    store.write(|tx| tx.insert_session(&session)).unwrap();
    assert_eq!(task().session_id.as_deref(), Some("s1"));

    let ask = |kind| {
        store
            .write(|tx| {
                tx.create_request(NewRequest {
                    kind,
                    run_id: run_id.clone(),
                    project_id: project.id.clone(),
                    step_index: 0,
                    step: StepKind::Implement,
                    title: "May I?".into(),
                    detail: "run the migration".into(),
                    session_id: Some("s1".into()),
                    options: Vec::new(),
                })
            })
            .unwrap()
    };
    let permission = ask(RequestKind::Permission);
    let question = ask(RequestKind::Question);
    assert_eq!(task().status, TaskStatus::Blocked, "waits for a person");
    store
        .write(|tx| tx.resolve_request(&permission.id, RequestStatus::Approved, None))
        .unwrap();
    assert_eq!(task().status, TaskStatus::Blocked, "a question still waits");
    store
        .write(|tx| tx.resolve_request(&question.id, RequestStatus::Approved, Some("yes")))
        .unwrap();
    assert_eq!(task().status, TaskStatus::Running, "the same task resumes");

    store
        .write(|tx| tx.finish_attempt(attempt.id, AttemptStatus::Succeeded, Some("ok")))
        .unwrap();
    let done = task();
    assert_eq!((done.status, done.attempt), (TaskStatus::Completed, 1));
    let changes: Vec<(TaskChange, TaskStatus)> = store
        .read(|tx| tx.events_since(0, Some(&run_id)))
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.body {
            EventBody::TaskChanged { task } => Some((task.change, task.status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        changes,
        [
            (TaskChange::Created, TaskStatus::Running),
            (TaskChange::StatusChanged, TaskStatus::Running),
            (TaskChange::StatusChanged, TaskStatus::Blocked),
            (TaskChange::StatusChanged, TaskStatus::Running),
            (TaskChange::Completed, TaskStatus::Completed),
        ]
    );
}

#[test]
fn tasks_stay_unavailable_while_a_run_from_before_the_producer_is_active() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: None,
    });
    store.write(|tx| tx.insert_run(&record)).unwrap();
    let task_unavailable = |org: &str| {
        store
            .read(|tx| tx.capture_checkpoint_sources(org, 0))
            .unwrap()
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::Task)
    };

    // Its implement step started before this version installed the producer.
    store
        .write(|tx| {
            tx.start_attempt(&record.run.id, 0, StepKind::Implement)?;
            tx.tx
                .execute("UPDATE core_task_producer SET first_attempt_id = 1000", [])?;
            Ok::<_, Error>(())
        })
        .unwrap();
    assert!(task_unavailable("org-a"), "that work has no task identity");
    assert!(
        !task_unavailable("org-b"),
        "other organizations are not affected"
    );

    record.run.status = RunStatus::Done;
    store.write(|tx| tx.save_run(&mut record)).unwrap();
    assert!(!task_unavailable("org-a"), "complete once that run ended");
}

#[test]
fn a_starting_gateway_interrupts_only_the_commands_left_executing() {
    use agentux_api::rpc::CommandLifecycleStatus as Status;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "mission-run-a".into(),
        definition_version: None,
    });
    store.write(|tx| tx.insert_run(&record)).unwrap();
    let step = |store: &Store,
                org: &str,
                id: &str,
                method: &str,
                key: Option<&str>,
                statuses: &[Status]| {
        for status in statuses {
            store
                .write(|tx| {
                    tx.update_command_projection(&agentux_api::rpc::CommandProjectionUpdate {
                        organization_id: org.into(),
                        command_id: id.into(),
                        method: method.into(),
                        status: *status,
                        run_id: None,
                        operation_idempotency_key: key.map(str::to_string),
                    })
                })
                .unwrap();
        }
    };
    // What a gateway process leaves behind when it stops.
    step(
        &store,
        "org-a",
        "received",
        "bus.post",
        None,
        &[Status::Received],
    );
    step(
        &store,
        "org-a",
        "held",
        "run.cancel",
        None,
        &[Status::Received, Status::AwaitingConfirmation],
    );
    step(
        &store,
        "org-a",
        "posting",
        "bus.post",
        None,
        &[Status::Received, Status::Executing],
    );
    step(
        &store,
        "org-a",
        "starting",
        "run.start",
        Some("mission-run-a"),
        &[Status::Received, Status::Executing],
    );
    step(
        &store,
        "org-a",
        "done",
        "bus.post",
        None,
        &[Status::Received, Status::Executing, Status::Completed],
    );
    step(
        &store,
        "org-b",
        "theirs",
        "bus.post",
        None,
        &[Status::Received, Status::Executing],
    );
    drop(store);

    // The next process, on the same database.
    let store = Store::open(&path).unwrap();
    let interrupted = store
        .write(|tx| tx.interrupt_unfinished_commands("org-a"))
        .unwrap();
    assert_eq!(interrupted, ["posting", "starting"]);
    assert!(
        store
            .write(|tx| tx.interrupt_unfinished_commands("org-a"))
            .unwrap()
            .is_empty(),
        "taking over twice changes nothing"
    );

    let status_of = |org: &str| {
        store
            .read(|tx| tx.capture_checkpoint_sources(org, 0))
            .unwrap()
            .business_projections
            .into_iter()
            .filter(|p| p.projection_type == SnapshotProjectionType::Command)
            .map(|p| {
                (
                    p.id,
                    p.state.unwrap()["status"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        status_of("org-a"),
        [
            ("done".to_string(), "completed".to_string()),
            ("held".to_string(), "awaiting_confirmation".to_string()),
            ("posting".to_string(), "interrupted".to_string()),
            ("received".to_string(), "received".to_string()),
            ("starting".to_string(), "interrupted".to_string()),
        ]
    );
    assert_eq!(
        status_of("org-b"),
        [("theirs".to_string(), "executing".to_string())],
        "another organization's commands are not this gateway's"
    );

    // An interrupted run.start may be recovered with its operation key; any
    // other interrupted command needs local reconciliation, not a replay.
    step(
        &store,
        "org-a",
        "starting",
        "run.start",
        Some("mission-run-a"),
        &[Status::Executing],
    );
    assert!(
        store
            .write(|tx| {
                tx.update_command_projection(&agentux_api::rpc::CommandProjectionUpdate {
                    organization_id: "org-a".into(),
                    command_id: "posting".into(),
                    method: "bus.post".into(),
                    status: Status::Executing,
                    run_id: None,
                    operation_idempotency_key: None,
                })
            })
            .is_err()
    );
}

#[test]
fn startup_recovery_keeps_referenced_blobs_and_removes_what_a_crash_left() {
    let dir = tempfile::tempdir().unwrap();
    let content = artifact_store::ContentStore::open(dir.path().join("artifacts")).unwrap();
    let kept = content.put(b"published").unwrap();
    let orphan = content.put(b"never committed").unwrap();
    let blobs = dir.path().join("artifacts").join("blobs");
    std::fs::write(blobs.join(".artifact-crashed"), b"half").unwrap();

    let referenced = std::collections::HashSet::from([kept.sha256.clone()]);
    let recovery = content.recover(&referenced).unwrap();
    assert_eq!(
        recovery,
        artifact_store::Recovery {
            staged_removed: 1,
            orphans_removed: 1,
        }
    );
    assert_eq!(content.read(&kept.sha256).unwrap(), b"published");
    assert!(content.read(&orphan.sha256).is_err());
    assert_eq!(
        content.recover(&referenced).unwrap(),
        artifact_store::Recovery::default(),
        "recovering again changes nothing"
    );

    content.verify(&kept.sha256, kept.byte_length).unwrap();
    assert!(content.verify(&kept.sha256, kept.byte_length + 1).is_err());
    std::fs::write(blobs.join(&kept.sha256), b"tampered!").unwrap();
    assert!(content.verify(&kept.sha256, kept.byte_length).is_err());
    assert!(content.verify(&orphan.sha256, orphan.byte_length).is_err());
}

#[test]
fn a_damaged_live_revision_is_reported_for_its_organization_only() {
    let store = Store::open_in_memory().unwrap();
    let project = store
        .write(|tx| tx.register_project("app", "/src/app"))
        .unwrap();
    let mut record = sample_run(&project.id);
    record.run.origin = Some(agentux_api::RunOrigin {
        organization_id: "org-a".into(),
        mission_id: "mission-a".into(),
        command_run_id: "command-run-a".into(),
        definition_version: None,
    });
    store.write(|tx| tx.insert_run(&record)).unwrap();
    let revision = "a".repeat(64);
    store
        .write(|tx| {
            tx.insert_session(&Session {
                id: "session-a".into(),
                run_id: record.run.id.clone(),
                project_id: project.id.clone(),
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
            tx.tx.execute(
                "INSERT INTO artifacts (organization_id, artifact_id, run_id, producer_id, producer_key,
                 session_id, agent_id, role_id, name, media_type, current_revision, byte_length,
                 created_sequence, updated_sequence, removed_sequence)
                 VALUES ('org-a', 'art-1', ?1, 'agentux-bus', 'report', 'session-a', 'agent-1',
                 'implementer', 'Report', 'text/plain', ?2, 1, 1, 1, NULL)",
                params![record.run.id, revision],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(
        store.read(|tx| tx.live_artifact_revisions()).unwrap(),
        [(revision.clone(), 1)]
    );

    store
        .write(|tx| tx.record_artifact_integrity(&[(revision.clone(), "missing".into())]))
        .unwrap();
    assert_eq!(
        store
            .read(|tx| tx.damaged_artifact_revisions("org-a"))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .read(|tx| tx.damaged_artifact_revisions("org-b"))
            .unwrap(),
        0
    );
    let capture = store
        .read(|tx| tx.capture_checkpoint_sources("org-a", 0))
        .unwrap();
    assert!(
        capture
            .unavailable
            .iter()
            .any(|entry| entry.kind == snapshot::ProjectionKind::Artifact)
    );

    // The next check finds the bytes again.
    store.write(|tx| tx.record_artifact_integrity(&[])).unwrap();
    assert_eq!(
        store
            .read(|tx| tx.damaged_artifact_revisions("org-a"))
            .unwrap(),
        0
    );
}
