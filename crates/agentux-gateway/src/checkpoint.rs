//! Atomic node snapshot checkpoints (Protocol ADR 0016): the eleven
//! projection inventories of one Core capture, turned into the immutable
//! page chain Command validates as a whole before it moves its cursor.
//!
//! The pages are built once, from a capture taken at the same event
//! boundary the gateway has sequenced, then pinned in Core's store. Every
//! later request for the checkpoint, also after a restart, serves those exact
//! pages. Removals are not listed: each page chain is a complete inventory,
//! so whatever it does not name is gone (full-set reconciliation).

use std::collections::{BTreeMap, BTreeSet};

use auxp::snapshot::{
    EntryKind, MAX_PAGE_BYTES, MAX_PAGE_ENTRIES, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_ENTRIES,
    PROJECTION_COVERAGE, ProjectionType, SnapshotEntry, SnapshotPage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// How long the pages of one checkpoint stay pinned: longer than the 15
/// minutes the protocol requires.
pub const RETENTION_MS: i64 = 20 * 60 * 1000;
/// How many checkpoints the gateway remembers serving, for their ACKs.
const SERVED_KEPT: usize = 16;
/// Room for a page's manifest around its entries.
const PAGE_OVERHEAD: usize = 8 * 1024;

/// A checkpoint that cannot be served, with its AUXP failure code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub retryable: bool,
    pub message: String,
}

impl Failure {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: "snapshot_unavailable",
            retryable: true,
            message: message.into(),
        }
    }

    fn fixed(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: false,
            message: message.into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::fixed("checkpoint_conflict", message)
    }

    pub fn expired(message: impl Into<String>) -> Self {
        Self {
            code: "snapshot_expired",
            retryable: true,
            message: message.into(),
        }
    }

    pub fn incomplete(message: impl Into<String>) -> Self {
        Self {
            code: "checkpoint_incomplete",
            retryable: true,
            message: message.into(),
        }
    }

    pub fn stale(message: impl Into<String>) -> Self {
        Self::fixed("stale_checkpoint", message)
    }

    pub fn sequence(message: impl Into<String>) -> Self {
        Self::fixed("checkpoint_sequence_mismatch", message)
    }

    /// The JSON-RPC error answering `id`, with the failure in `error.data`.
    pub fn response(&self, id: &Value, checkpoint_id: &str) -> Value {
        let mut data = json!({ "code": self.code, "retryable": self.retryable });
        if !checkpoint_id.is_empty() {
            data["checkpointId"] = json!(checkpoint_id);
        }
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": auxp::codes::FAILED,
                "message": self.message,
                "data": data,
            }
        })
    }
}

/// What a `node.snapshot` request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub checkpoint_id: String,
    pub requested_after: i64,
    pub page_size: usize,
    pub page_token: Option<String>,
}

impl Request {
    pub fn parse(params: &Value) -> Result<Self, String> {
        let checkpoint_id = params
            .get("checkpointId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty() && id.chars().count() <= 128)
            .ok_or("checkpointId is required")?;
        let requested_after = params
            .get("requestedAfterSequence")
            .and_then(Value::as_i64)
            .filter(|after| *after >= 0)
            .ok_or("requestedAfterSequence must be a non-negative integer")?;
        let page_size = params
            .get("pageSize")
            .and_then(Value::as_u64)
            .filter(|size| (1..=MAX_PAGE_ENTRIES as u64).contains(size))
            .ok_or("pageSize must be 1..=100")? as usize;
        let page_token = match params.get("pageToken") {
            None | Some(Value::Null) => None,
            Some(Value::String(token)) if !token.is_empty() => Some(token.clone()),
            Some(_) => return Err("pageToken must be a non-empty string".into()),
        };
        Ok(Self {
            checkpoint_id: checkpoint_id.into(),
            requested_after,
            page_size,
            page_token,
        })
    }
}

/// The pinned form of a checkpoint: its pages, exactly as they are served.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pinned {
    pub requested_after_sequence: i64,
    pub page_size: usize,
    pub pages: Vec<Value>,
}

impl Pinned {
    /// The page a request names: the first one without a token, otherwise
    /// the one whose `pageToken` it carries.
    pub fn page(&self, request: &Request) -> Result<(usize, &Value), Failure> {
        if request.requested_after != self.requested_after_sequence
            || request.page_size != self.page_size
        {
            return Err(Failure::conflict(
                "the checkpoint was opened with another starting cursor or page size",
            ));
        }
        let found = match &request.page_token {
            None => self.pages.first().map(|page| (0, page)),
            Some(token) => self.pages.iter().enumerate().find(|(_, page)| {
                page.get("pageToken").and_then(Value::as_str) == Some(token.as_str())
            }),
        };
        found.ok_or_else(|| Failure::conflict("the page token does not belong to the checkpoint"))
    }
}

/// What the gateway remembers of a checkpoint it serves, so it accepts the
/// checkpoint ACK only after every page went out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Served {
    pub requested_after_sequence: i64,
    pub high_water_sequence: i64,
    pub page_count: usize,
    pub pages: BTreeSet<usize>,
    pub opened_at_ms: i64,
}

/// Records that `index` of a checkpoint went out, keeping only the most
/// recent checkpoints.
pub fn record_served(
    served: &mut BTreeMap<String, Served>,
    checkpoint_id: &str,
    page: &Value,
    index: usize,
    now_ms: i64,
) {
    let entry = served
        .entry(checkpoint_id.to_string())
        .or_insert_with(|| Served {
            requested_after_sequence: page["requestedAfterSequence"].as_i64().unwrap_or(-1),
            high_water_sequence: page["highWaterSequence"].as_i64().unwrap_or(-1),
            page_count: page["pageCount"].as_u64().unwrap_or(0) as usize,
            pages: BTreeSet::new(),
            opened_at_ms: now_ms,
        });
    entry.pages.insert(index);
    while served.len() > SERVED_KEPT {
        let Some(oldest) = served
            .iter()
            .min_by_key(|(_, served)| served.opened_at_ms)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        served.remove(&oldest);
    }
}

/// Checks a `snapshot_checkpoint` ACK against what was served (Protocol
/// ADR 0016): every page went out, the starting cursor is still the last
/// accepted ACK and the ACK is exactly at the high-water sequence.
pub fn check_ack(
    served: &BTreeMap<String, Served>,
    checkpoint_id: &str,
    through: i64,
    acknowledged: i64,
) -> Result<(), Failure> {
    let Some(checkpoint) = served.get(checkpoint_id) else {
        return Err(Failure::incomplete("the checkpoint was not served"));
    };
    if checkpoint.page_count == 0 || checkpoint.pages.len() != checkpoint.page_count {
        return Err(Failure::incomplete(
            "not every page of the checkpoint was served",
        ));
    }
    if checkpoint.requested_after_sequence != acknowledged {
        return Err(Failure::stale(
            "the checkpoint's starting cursor is no longer the last accepted ACK",
        ));
    }
    if through != checkpoint.high_water_sequence {
        return Err(Failure::sequence(
            "a checkpoint ACK must be exactly at its highWaterSequence",
        ));
    }
    Ok(())
}

/// The identity a checkpoint is built for.
pub struct Scope<'a> {
    pub organization_id: &'a str,
    pub node_id: &'a str,
    pub checkpoint_id: &'a str,
    pub snapshot_id: &'a str,
    pub requested_after: i64,
    pub high_water: i64,
    pub page_size: usize,
    /// `artifact.lifecycle.v1` was negotiated: artifacts follow its strict
    /// profile (Protocol ADR 0020).
    pub artifact_lifecycle: bool,
}

/// Builds the complete, validated page chain of one Core capture.
pub fn build(capture: &Value, scope: &Scope) -> Result<Pinned, Failure> {
    if let Some(missing) = capture
        .get("unavailable")
        .and_then(Value::as_array)
        .and_then(|unavailable| unavailable.first())
    {
        return Err(Failure::unavailable(format!(
            "the {} projection has no complete source: {}",
            missing["kind"].as_str().unwrap_or("unknown"),
            missing["reason"].as_str().unwrap_or("")
        )));
    }
    if scope.high_water < scope.requested_after {
        return Err(Failure::sequence(
            "requestedAfterSequence is ahead of the node's high-water sequence",
        ));
    }
    let entries = entries(capture, scope)?;
    if entries.len() > MAX_SNAPSHOT_ENTRIES {
        return Err(Failure::fixed(
            "snapshot_too_large",
            "the node's projections exceed 10000 entries",
        ));
    }
    let mut chunks: Vec<Vec<SnapshotEntry>> = Vec::new();
    let mut bytes = 0usize;
    let mut total = 0usize;
    for entry in entries {
        let size = serde_json::to_vec(&entry)
            .map_err(|error| Failure::unavailable(error.to_string()))?
            .len()
            + 1;
        if size + PAGE_OVERHEAD > MAX_PAGE_BYTES {
            return Err(Failure::fixed(
                "snapshot_entry_too_large",
                format!("{} does not fit in one page", entry.entry_id),
            ));
        }
        total += size;
        if total + PAGE_OVERHEAD * (chunks.len() + 1) > MAX_SNAPSHOT_BYTES {
            return Err(Failure::fixed(
                "snapshot_too_large",
                "the node's projections exceed 64 MiB",
            ));
        }
        match chunks.last_mut() {
            Some(chunk)
                if chunk.len() < scope.page_size
                    && bytes + size + PAGE_OVERHEAD <= MAX_PAGE_BYTES =>
            {
                bytes += size;
                chunk.push(entry);
            }
            _ => {
                bytes = size;
                chunks.push(vec![entry]);
            }
        }
    }
    if chunks.is_empty() {
        chunks.push(Vec::new());
    }
    let page_count = chunks.len();
    let entry_count = chunks.iter().map(Vec::len).sum();
    let token = |index: usize| format!("{}.{index}", scope.snapshot_id);
    let pages: Vec<SnapshotPage> = chunks
        .into_iter()
        .enumerate()
        .map(|(index, entries)| SnapshotPage {
            schema_version: "v1".into(),
            checkpoint_id: scope.checkpoint_id.into(),
            snapshot_id: scope.snapshot_id.into(),
            organization_id: scope.organization_id.into(),
            node_id: scope.node_id.into(),
            requested_after_sequence: scope.requested_after,
            high_water_sequence: scope.high_water,
            projection_coverage: PROJECTION_COVERAGE.to_vec(),
            page_index: index,
            page_count,
            entry_count,
            page_token: (index > 0).then(|| token(index)),
            next_page_token: (index + 1 < page_count).then(|| token(index + 1)),
            entries,
        })
        .collect();
    let encoded: Vec<Vec<u8>> = pages
        .iter()
        .map(serde_json::to_vec)
        .collect::<Result<_, _>>()
        .map_err(|error| Failure::unavailable(error.to_string()))?;
    let slices: Vec<&[u8]> = encoded.iter().map(Vec::as_slice).collect();
    let chain = auxp::snapshot::validate_page_chain(&slices).map_err(|error| {
        Failure::unavailable(format!("the built checkpoint is invalid: {error}"))
    })?;
    auxp::snapshot::validate_page_chain_with_artifact_lifecycle(chain, scope.artifact_lifecycle)
        .map_err(|error| {
            Failure::unavailable(format!("the built checkpoint is invalid: {error}"))
        })?;
    Ok(Pinned {
        requested_after_sequence: scope.requested_after,
        page_size: scope.page_size,
        pages: pages
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|error| Failure::unavailable(error.to_string()))?,
    })
}

fn array<'a>(capture: &'a Value, key: &str) -> &'a [Value] {
    capture
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn state_entry(projection_type: ProjectionType, id: &str, state: Value) -> SnapshotEntry {
    SnapshotEntry {
        kind: EntryKind::State,
        projection_type,
        entry_id: format!("{}:{id}", projection_name(projection_type)),
        state: Some(state),
        removed_at_sequence: None,
        run_id: None,
    }
}

fn projection_name(kind: ProjectionType) -> &'static str {
    match kind {
        ProjectionType::Approval => "approval",
        ProjectionType::Artifact => "artifact",
        ProjectionType::Command => "command",
        ProjectionType::Gate => "gate",
        ProjectionType::Harness => "harness",
        ProjectionType::Limit => "limit",
        ProjectionType::Node => "node",
        ProjectionType::NodeAlert => "node_alert",
        ProjectionType::Run => "run",
        ProjectionType::Session => "session",
        ProjectionType::Task => "task",
    }
}

/// `{ ...fields, currentState: fields }`: the projection's state with its
/// complete current state.
fn with_current(fields: Value) -> Value {
    let mut state = fields.clone();
    state["currentState"] = fields;
    state
}

fn gate_status(checks: &[Value]) -> &'static str {
    let statuses: Vec<&str> = checks.iter().map(|check| text(check, "status")).collect();
    if statuses.is_empty() {
        "not_run"
    } else if statuses.contains(&"failed") {
        "failed"
    } else if statuses.iter().any(|status| *status != "passed") {
        "running"
    } else {
        "passed"
    }
}

fn entries(capture: &Value, scope: &Scope) -> Result<Vec<SnapshotEntry>, Failure> {
    let organization_id = scope.organization_id;
    let mut entries = Vec::new();

    // Lifecycle business state (artifact, command, task), as its owners
    // wrote it. Removed records are left out: the inventory is complete.
    let mut run_start_commands: BTreeMap<&str, &str> = BTreeMap::new();
    let mut tasks_by_run: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for projection in array(capture, "businessProjections") {
        let Some(state) = projection.get("state").filter(|state| state.is_object()) else {
            continue;
        };
        let id = text(projection, "id");
        let kind = match text(projection, "projectionType") {
            "artifact" => ProjectionType::Artifact,
            "command" => ProjectionType::Command,
            "task" => ProjectionType::Task,
            other => {
                return Err(Failure::unavailable(format!(
                    "unknown business projection {other}"
                )));
            }
        };
        if kind == ProjectionType::Command && text(state, "method") == "run.start" {
            run_start_commands.insert(text(state, "runId"), id);
        }
        if kind == ProjectionType::Task {
            tasks_by_run
                .entry(text(projection, "runId"))
                .or_default()
                .push(id);
        }
        if kind == ProjectionType::Artifact
            && scope.artifact_lifecycle
            && [state, &state["currentState"]].into_iter().any(|state| {
                auxp::snapshot::validate_lifecycle_artifact_state(state, scope.node_id).is_err()
            })
        {
            // Under the strict profile only retrievable revisions are
            // artifacts; a pull request link is not one (ADR 0020).
            continue;
        }
        entries.push(state_entry(kind, id, state.clone()));
    }

    let mut sessions_by_run: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for session in array(capture, "sessions") {
        let id = text(session, "id");
        let run_id = text(session, "runId");
        sessions_by_run.entry(run_id).or_default().push(id);
        // The working directory and the harness's own session id stay on
        // the node.
        entries.push(state_entry(
            ProjectionType::Session,
            id,
            with_current(json!({
                "sessionId": id,
                "organizationId": organization_id,
                "runId": run_id,
                "status": session["state"],
                "role": session["role"],
                "harness": session["harness"],
                "model": session["model"],
                "usage": session["usage"],
                "startedAt": session["startedAt"],
                "updatedAt": session["updatedAt"],
                "endedAt": session["endedAt"],
            })),
        ));
    }

    for gate in array(capture, "gates") {
        let run_id = text(gate, "runId");
        let checks = gate
            .get("checks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        entries.push(state_entry(
            ProjectionType::Gate,
            run_id,
            with_current(json!({
                "gateId": run_id,
                "organizationId": organization_id,
                "runId": run_id,
                "status": gate_status(checks),
                "checks": checks,
                "gateAttempt": gate["gateAttempt"],
                "gateMaxAttempts": gate["gateMaxAttempts"],
            })),
        ));
    }

    for run in array(capture, "runs") {
        let id = text(run, "id");
        let origin = &run["origin"];
        let Some(command_id) = run_start_commands.get(id) else {
            return Err(Failure::unavailable(format!(
                "run {id} has no recorded run.start command"
            )));
        };
        let current = json!({
            "status": run["status"],
            "title": run["title"],
            "step": run["step"],
            "stepIndex": run["stepIndex"],
            "pullRequest": run["pullRequest"],
            "error": run["error"],
            "costUsd": run["costUsd"],
            "startedAt": run["startedAt"],
            "finishedAt": run["finishedAt"],
            "sessions": sessions_by_run.get(id).cloned().unwrap_or_default(),
            "gates": [id],
            "tasks": tasks_by_run.get(id).cloned().unwrap_or_default(),
        });
        entries.push(state_entry(
            ProjectionType::Run,
            id,
            json!({
                "runId": id,
                "organizationId": organization_id,
                "owner": "command",
                "commandId": command_id,
                "missionId": origin["missionId"],
                "correlationId": origin["commandRunId"],
                "status": run["status"],
                "currentState": current,
            }),
        ));
    }

    for request in array(capture, "approvals") {
        let id = text(request, "id");
        entries.push(state_entry(
            ProjectionType::Approval,
            id,
            with_current(json!({
                "approvalId": id,
                "organizationId": organization_id,
                "runId": request["runId"],
                "status": request["status"],
                "kind": request["kind"],
                "title": request["title"],
                "step": request["step"],
            })),
        ));
    }

    for limit in array(capture, "limits") {
        let model = limit["model"].as_str().unwrap_or("*");
        let id = format!("{}:{model}:{}", text(limit, "harness"), text(limit, "kind"));
        let mut fields: Map<String, Value> = Map::new();
        fields.insert("limitId".into(), json!(id));
        if let Value::Object(limit) = crate::limit_value(limit) {
            fields.extend(limit);
        }
        entries.push(state_entry(
            ProjectionType::Limit,
            &id,
            with_current(Value::Object(fields)),
        ));
    }

    for harness in array(capture, "harnesses") {
        if let Some(state) = harness.get("state").filter(|state| state.is_object()) {
            entries.push(state_entry(
                ProjectionType::Harness,
                text(harness, "id"),
                state.clone(),
            ));
        }
    }

    match capture.get("node").filter(|node| node.is_object()) {
        Some(node) => {
            let state = &node["state"];
            if text(state, "nodeId") != scope.node_id {
                return Err(Failure::fixed(
                    "checkpoint_scope_mismatch",
                    "the persisted node identity is not this node",
                ));
            }
            entries.push(state_entry(
                ProjectionType::Node,
                scope.node_id,
                with_current(state.clone()),
            ));
        }
        None => {
            return Err(Failure::unavailable(
                "Core has not committed its node state",
            ));
        }
    }

    for alert in array(capture, "nodeAlerts") {
        if let Some(state) = alert.get("state").filter(|state| state.is_object()) {
            entries.push(state_entry(
                ProjectionType::NodeAlert,
                text(alert, "id"),
                with_current(state.clone()),
            ));
        }
    }

    entries.sort_by(|a, b| a.entry_id.cmp(&b.entry_id));
    if entries
        .windows(2)
        .any(|pair| pair[0].entry_id == pair[1].entry_id)
    {
        return Err(Failure::unavailable("two projections share one entry id"));
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn capture() -> Value {
        json!({
            "organizationId": "org-1",
            "capturedEventHead": 9,
            "runs": [{
                "id": "run-1", "status": "running", "title": "Fix", "step": "implement",
                "stepIndex": 1, "startedAt": 1, "checks": [],
                "origin": {"organizationId": "org-1", "missionId": "m-1", "commandRunId": "cr-1"}
            }],
            "approvals": [{"id": "req-1", "runId": "run-1", "kind": "plan", "title": "Plan",
                "status": "pending", "step": "plan"}],
            "sessions": [{"id": "s-1", "runId": "run-1", "role": "implementer", "harness": "fake",
                "state": "working", "usage": {"usedTokens": 1}, "startedAt": 1, "updatedAt": 2,
                "cwd": "/home/someone/work"}],
            "limits": [{"harness": "fake", "model": null, "kind": "session", "until": null,
                "untilKnown": false, "message": "limit", "at": 1}],
            "harnesses": [
                {"id": "fake", "state": {"harnessId": "fake", "installed": true,
                    "currentState": {"harnessId": "fake", "installed": true}}, "updatedSequence": 3},
                {"id": "gone", "updatedSequence": 4, "removedAtSequence": 4}
            ],
            "node": {"state": {"nodeId": "node-1", "status": "ready", "capacity": {}}, "updatedSequence": 1},
            "nodeAlerts": [],
            "gates": [{"runId": "run-1", "checks": [{"name": "test", "command": "t", "status": "passed"}],
                "gateAttempt": 1, "gateMaxAttempts": 3}],
            "businessProjections": [
                {"projectionType": "command", "id": "cmd-1", "organizationId": "org-1", "runId": "run-1",
                 "state": {"commandId": "cmd-1", "organizationId": "org-1", "method": "run.start",
                    "runId": "run-1", "status": "completed", "currentState": {"status": "completed"}},
                 "updatedSequence": 2},
                {"projectionType": "task", "id": "task-1", "organizationId": "org-1", "runId": "run-1",
                 "state": {"taskId": "task-1", "organizationId": "org-1", "runId": "run-1",
                    "status": "running", "currentState": {"status": "running"}},
                 "updatedSequence": 5},
                {"projectionType": "artifact", "id": "art-1", "organizationId": "org-1", "runId": "run-1",
                 "state": {"artifactId": "art-1", "organizationId": "org-1", "runId": "run-1",
                    "revision": SHA, "mediaType": "text/plain", "byteLength": 2,
                    "uri": format!("artifact://node-1/art-1/{SHA}"),
                    "currentState": {"artifactId": "art-1", "organizationId": "org-1",
                        "runId": "run-1", "revision": SHA, "mediaType": "text/plain",
                        "byteLength": 2, "uri": format!("artifact://node-1/art-1/{SHA}")}},
                 "updatedSequence": 6},
                {"projectionType": "artifact", "id": "pr-run-1-7", "organizationId": "org-1", "runId": "run-1",
                 "state": {"artifactId": "pr-run-1-7", "organizationId": "org-1", "runId": "run-1",
                    "status": "available", "currentState": {"kind": "pull_request"}},
                 "updatedSequence": 7},
                {"projectionType": "task", "id": "task-0", "organizationId": "org-1", "runId": "run-1",
                 "updatedSequence": 4, "removedAtSequence": 4}
            ],
            "unavailable": []
        })
    }

    fn scope(page_size: usize, lifecycle: bool) -> Scope<'static> {
        Scope {
            organization_id: "org-1",
            node_id: "node-1",
            checkpoint_id: "cp-1",
            snapshot_id: "snap-1",
            requested_after: 2,
            high_water: 8,
            page_size,
            artifact_lifecycle: lifecycle,
        }
    }

    fn chain(pinned: &Pinned) -> auxp::snapshot::SnapshotPageChain {
        let encoded: Vec<Vec<u8>> = pinned
            .pages
            .iter()
            .map(|page| serde_json::to_vec(page).unwrap())
            .collect();
        let slices: Vec<&[u8]> = encoded.iter().map(Vec::as_slice).collect();
        auxp::snapshot::validate_page_chain(&slices).unwrap()
    }

    #[test]
    fn a_capture_becomes_a_complete_valid_inventory_of_every_projection() {
        let pinned = build(&capture(), &scope(100, false)).unwrap();
        let chain = chain(&pinned);
        let ids: Vec<&str> = chain
            .entries()
            .map(|entry| entry.entry_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "approval:req-1",
                "artifact:art-1",
                "artifact:pr-run-1-7",
                "command:cmd-1",
                "gate:run-1",
                "harness:fake",
                "limit:fake:*:session",
                "node:node-1",
                "run:run-1",
                "session:s-1",
                "task:task-1",
            ],
            "removed records are left out; the inventory is complete"
        );
        let run = chain
            .entries()
            .find(|entry| entry.entry_id == "run:run-1")
            .unwrap()
            .state
            .clone()
            .unwrap();
        assert_eq!(run["owner"], "command");
        assert_eq!(run["commandId"], "cmd-1");
        assert_eq!(run["missionId"], "m-1");
        assert_eq!(run["currentState"]["sessions"], json!(["s-1"]));
        assert_eq!(run["currentState"]["tasks"], json!(["task-1"]));
        let session = chain
            .entries()
            .find(|entry| entry.entry_id == "session:s-1")
            .unwrap();
        assert!(
            !serde_json::to_string(session).unwrap().contains("/home/"),
            "a session's working directory stays on the node"
        );
        let gate = chain
            .entries()
            .find(|entry| entry.entry_id == "gate:run-1")
            .unwrap();
        assert_eq!(gate.state.as_ref().unwrap()["status"], "passed");
    }

    #[test]
    fn the_artifact_lifecycle_profile_keeps_only_retrievable_revisions() {
        let pinned = build(&capture(), &scope(100, true)).unwrap();
        let chain = chain(&pinned);
        let artifacts: Vec<&str> = chain
            .entries()
            .filter(|entry| entry.projection_type == ProjectionType::Artifact)
            .map(|entry| entry.entry_id.as_str())
            .collect();
        assert_eq!(artifacts, ["artifact:art-1"]);
    }

    #[test]
    fn pages_follow_the_page_size_and_chain_their_tokens() {
        let pinned = build(&capture(), &scope(3, false)).unwrap();
        assert_eq!(pinned.pages.len(), 4);
        let chain = chain(&pinned);
        assert_eq!(chain.entries().count(), 11);
        let request = |token: Option<&str>| Request {
            checkpoint_id: "cp-1".into(),
            requested_after: 2,
            page_size: 3,
            page_token: token.map(str::to_string),
        };
        assert_eq!(pinned.page(&request(None)).unwrap().0, 0);
        let next = pinned.pages[1]["nextPageToken"].as_str().unwrap();
        assert_eq!(pinned.page(&request(Some(next))).unwrap().0, 2);
        assert_eq!(
            pinned.page(&request(Some("forged"))).unwrap_err().code,
            "checkpoint_conflict"
        );
        let mut other_cursor = request(None);
        other_cursor.requested_after = 1;
        assert_eq!(
            pinned.page(&other_cursor).unwrap_err().code,
            "checkpoint_conflict"
        );
    }

    #[test]
    fn missing_sources_and_runs_without_their_command_are_unavailable() {
        let mut unavailable = capture();
        unavailable["unavailable"] = json!([{"kind": "task", "reason": "old run"}]);
        let failure = build(&unavailable, &scope(100, false)).unwrap_err();
        assert_eq!(failure.code, "snapshot_unavailable");
        assert!(failure.retryable);

        let mut orphan = capture();
        orphan["businessProjections"]
            .as_array_mut()
            .unwrap()
            .retain(|projection| projection["projectionType"] != "command");
        assert_eq!(
            build(&orphan, &scope(100, false)).unwrap_err().code,
            "snapshot_unavailable"
        );

        let mut other_node = capture();
        other_node["node"]["state"]["nodeId"] = json!("node-2");
        assert_eq!(
            build(&other_node, &scope(100, false)).unwrap_err().code,
            "checkpoint_scope_mismatch"
        );
    }

    #[test]
    fn an_ack_needs_every_page_the_same_cursor_and_the_high_water_mark() {
        let pinned = build(&capture(), &scope(3, false)).unwrap();
        let mut served = BTreeMap::new();
        for (index, page) in pinned.pages.iter().enumerate().take(3) {
            record_served(&mut served, "cp-1", page, index, 1);
        }
        assert_eq!(
            check_ack(&served, "cp-1", 8, 2).unwrap_err().code,
            "checkpoint_incomplete"
        );
        record_served(&mut served, "cp-1", &pinned.pages[3], 3, 1);
        check_ack(&served, "cp-1", 8, 2).unwrap();
        assert_eq!(
            check_ack(&served, "cp-1", 7, 2).unwrap_err().code,
            "checkpoint_sequence_mismatch"
        );
        assert_eq!(
            check_ack(&served, "cp-1", 8, 3).unwrap_err().code,
            "stale_checkpoint"
        );
        assert_eq!(
            check_ack(&served, "cp-2", 8, 2).unwrap_err().code,
            "checkpoint_incomplete"
        );

        for n in 0..40 {
            record_served(
                &mut served,
                &format!("old-{n}"),
                &pinned.pages[0],
                0,
                100 + n,
            );
        }
        assert_eq!(served.len(), SERVED_KEPT);
    }
}
