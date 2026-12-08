//! SQLite persistence for `agentuxd` (ADR 0003): projects, runs, step
//! attempts, approval requests and the event log.
//!
//! Every change goes through [`Store::write`], which runs a closure inside one
//! transaction. Events recorded during the transaction are stored in the same
//! transaction and broadcast to subscribers only after it commits, so a
//! subscriber never sees a state that was rolled back, and a restarted daemon
//! finds exactly the state it last announced.
//!
//! The API is synchronous, and a committed write waits for an fsync. Called
//! from a worker of tokio's multi-thread runtime, as `agentuxd` does, the
//! database work runs inside [`tokio::task::block_in_place`], so the worker's
//! other tasks move to another thread instead of stalling behind the disk.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentux_api::rpc::HarnessInfo;
use agentux_api::{
    ArtifactActivity, AttemptStatus, BusMessage, CheckResult, Event, EventBody, HarnessLimit,
    NodeAlertChange, NodeAlertState, NodeState, PermissionRequest, Project, PullRequest,
    RequestKind, RequestStatus, Run, RunStatus, Session, SessionState, SessionUsage,
    SnapshotProjectionType, StepAttempt, StepKind,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::broadcast;

pub mod artifact;
pub mod artifact_store;
mod schema;
pub mod snapshot;
mod task;

pub use task::TaskRecord;

/// Where a run is within its current step. Persisted, so the engine knows
/// what to do next after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The worktree does not exist yet.
    Setup,
    /// Ready to run `pipeline[step_index]` (or running it: see the attempts).
    Step,
    /// Paused on a pending approval request.
    Approval,
    /// The human approved running `pipeline[step_index]` (used by steps that
    /// ask before acting, such as `pull_request`).
    Approved,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Step => "step",
            Self::Approval => "approval",
            Self::Approved => "approved",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "setup" => Self::Setup,
            "step" => Self::Step,
            "approval" => Self::Approval,
            "approved" => Self::Approved,
            _ => return None,
        })
    }
}

/// A run with the engine's private state next to its public view.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    pub run: Run,
    pub phase: Phase,
    /// Loop counters by step index: consecutive attempts of a gate, rounds
    /// of a review.
    pub loops: BTreeMap<usize, u32>,
    /// Gate output or review comments for the next agent step.
    pub feedback: Option<String>,
    /// The project's `agentux.yaml` when the run started; `None` means the
    /// built-in default pipeline.
    pub config_yaml: Option<String>,
    /// The commit the run's branch started from, for reviewers to diff
    /// against.
    pub base_commit: Option<String>,
}

/// Media type, length, retention end, current revision and removal of an
/// artifact revision.
type RevisionAccessRow = (String, i64, i64, Option<String>, Option<i64>);
type ActiveArtifactRow = (
    String,
    Option<String>,
    Option<i64>,
    i64,
    String,
    String,
    String,
);
type ArtifactRemovalRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
);

/// What a new approval request is about.
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub kind: RequestKind,
    pub run_id: String,
    pub project_id: String,
    pub step_index: usize,
    pub step: StepKind,
    pub title: String,
    pub detail: String,
    pub session_id: Option<String>,
    /// Suggested answers, for `question` requests.
    pub options: Vec<String>,
}

#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    /// A stored value could not be decoded, or the database was written by a
    /// newer version.
    Data(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "database error: {e}"),
            Self::Data(m) => write!(f, "database error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Handle to the database. Cheap to clone; clones share one connection.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    events: broadcast::Sender<Event>,
}

impl Store {
    /// Opens (creating if needed) the database at `path` and applies pending
    /// migrations.
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_connection(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // FULL: a committed transition survives power loss, not just a crash
        // of the daemon.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;",
        )?;
        schema::migrate(&mut conn)?;
        let (events, _) = broadcast::channel(1024);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            events,
        })
    }

    /// Receives every event committed from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Runs `f` in a transaction and commits if it returns `Ok`. Events it
    /// recorded are broadcast after the commit.
    pub fn write<T, E: From<Error>>(
        &self,
        f: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let (value, events) = off_runtime(|| {
            let mut conn = self.lock();
            let mut tx = Tx {
                tx: conn.transaction().map_err(Error::from)?,
                events: Vec::new(),
            };
            let value = f(&mut tx)?;
            let Tx { tx, events } = tx;
            tx.commit().map_err(Error::from)?;
            Ok::<_, E>((value, events))
        })?;
        for event in events {
            // No subscribers is fine.
            let _ = self.events.send(event);
        }
        Ok(value)
    }

    /// Runs `f` in a read-only snapshot.
    pub fn read<T, E: From<Error>>(&self, f: impl FnOnce(&Tx<'_>) -> Result<T, E>) -> Result<T, E> {
        off_runtime(|| {
            let mut conn = self.lock();
            let tx = Tx {
                tx: conn.transaction().map_err(Error::from)?,
                events: Vec::new(),
            };
            f(&tx)
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves no partial transaction behind
        // (it is rolled back on drop), so the connection is still usable.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs blocking database work without stalling the async runtime: on a
/// multi-thread runtime worker it goes through `block_in_place`. Elsewhere (no
/// runtime, a blocking-pool thread, or a current-thread runtime, where
/// `block_in_place` would panic) it runs directly.
fn off_runtime<R>(f: impl FnOnce() -> R) -> R {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// A transaction. Obtained from [`Store::write`] or [`Store::read`].
pub struct Tx<'a> {
    tx: rusqlite::Transaction<'a>,
    events: Vec<Event>,
}

const RUN_COLUMNS: &str = "id, project_id, title, prompt, issue, config_yaml, status, phase, \
     step_index, steps, roles, branch, worktree, loops, feedback, checks, gate_attempt, \
     gate_max_attempts, review_round, review_max_rounds, budget_usd, activity, error, \
     pull_request, started_at, updated_at, finished_at, sessions, cost_usd, base_commit, models, \
     origin, agent_isolation";

const ATTEMPT_COLUMNS: &str =
    "id, run_id, step_index, step, status, output, started_at, finished_at";

const REQUEST_COLUMNS: &str = "id, kind, run_id, project_id, step_index, step, title, detail, \
     status, answer, created_at, resolved_at, session_id, options";

const SESSION_COLUMNS: &str = "id, run_id, project_id, role, harness, model, state, cwd, usage, \
     started_at, updated_at, ended_at, vendor_session_id";

fn business_projection_type_name(kind: SnapshotProjectionType) -> &'static str {
    match kind {
        SnapshotProjectionType::Artifact => "artifact",
        SnapshotProjectionType::Task => "task",
        SnapshotProjectionType::Command => "command",
    }
}

fn parse_business_projection_type(value: &str) -> Result<SnapshotProjectionType> {
    match value {
        "artifact" => Ok(SnapshotProjectionType::Artifact),
        "task" => Ok(SnapshotProjectionType::Task),
        "command" => Ok(SnapshotProjectionType::Command),
        _ => Err(Error::Data(format!(
            "unsupported business projection type {value:?}"
        ))),
    }
}

fn harness_projection_state(harness: &HarnessInfo) -> Result<serde_json::Value> {
    let mut current_state = serde_json::Map::new();
    current_state.insert("harnessId".into(), harness.id.clone().into());
    current_state.insert("installed".into(), harness.installed.into());
    current_state.insert("signedIn".into(), harness.signed_in.into());
    current_state.insert("experimental".into(), harness.experimental.into());
    current_state.insert(
        "version".into(),
        serde_json::to_value(&harness.version).map_err(|error| Error::Data(error.to_string()))?,
    );
    current_state.insert(
        "usage".into(),
        serde_json::to_value(&harness.usage).map_err(|error| Error::Data(error.to_string()))?,
    );
    current_state.insert(
        "limits".into(),
        serde_json::to_value(&harness.limits).map_err(|error| Error::Data(error.to_string()))?,
    );
    let quota = harness
        .quota
        .iter()
        .map(|quota| {
            let mut value = serde_json::Map::new();
            value.insert(
                "label".into(),
                serde_json::to_value(&quota.label)
                    .map_err(|error| Error::Data(error.to_string()))?,
            );
            value.insert(
                "usedPercent".into(),
                serde_json::to_value(quota.used_percent)
                    .map_err(|error| Error::Data(error.to_string()))?,
            );
            value.insert(
                "resetsAt".into(),
                serde_json::to_value(quota.resets_at)
                    .map_err(|error| Error::Data(error.to_string()))?,
            );
            Ok(serde_json::Value::Object(value))
        })
        .collect::<Result<Vec<_>>>()?;
    current_state.insert("quota".into(), serde_json::Value::Array(quota));
    let current_state = serde_json::Value::Object(current_state);
    Ok(serde_json::json!({
        "harnessId": harness.id,
        "installed": harness.installed,
        "signedIn": harness.signed_in,
        "experimental": harness.experimental,
        "version": harness.version,
        "usage": harness.usage,
        "limits": harness.limits,
        "quota": current_state["quota"].clone(),
        "currentState": current_state,
    }))
}

impl Tx<'_> {
    /// Pins opaque, already captured data under an immutable organization/node/checkpoint key.
    /// Conflicting retries fail instead of replacing the original capture.
    pub fn materialize_snapshot(
        &mut self,
        snapshot: &snapshot::MaterializedSnapshot,
    ) -> Result<()> {
        if snapshot.organization_id.is_empty()
            || snapshot.node_id.is_empty()
            || snapshot.checkpoint_id.is_empty()
            || snapshot.snapshot_id.is_empty()
            || snapshot.captured_event_head < 0
            || snapshot
                .expires_at_ms
                .saturating_sub(snapshot.created_at_ms)
                < snapshot::MIN_RETENTION.as_millis() as i64
        {
            return Err(Error::Data(
                "invalid snapshot materialization or retention shorter than 15 minutes".into(),
            ));
        }
        let body = to_json(snapshot)?;
        if body.len() > snapshot::MAX_SNAPSHOT_BYTES {
            return Err(Error::Data(
                "snapshot materialization exceeds 64 MiB".into(),
            ));
        }
        let existing: Option<String> = self.tx.query_row(
            "SELECT body FROM snapshot_materializations WHERE organization_id=?1 AND node_id=?2 AND checkpoint_id=?3",
            params![snapshot.organization_id, snapshot.node_id, snapshot.checkpoint_id], |row| row.get(0),
        ).optional()?;
        if let Some(existing) = existing {
            if existing == body {
                return Ok(());
            }
            return Err(Error::Data(
                "checkpoint id already names a different immutable snapshot".into(),
            ));
        }
        self.tx.execute(
            "INSERT INTO snapshot_materializations (organization_id,node_id,checkpoint_id,snapshot_id,created_at_ms,expires_at_ms,body) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![snapshot.organization_id, snapshot.node_id, snapshot.checkpoint_id, snapshot.snapshot_id, snapshot.created_at_ms, snapshot.expires_at_ms, body],
        )?;
        Ok(())
    }

    pub fn snapshot_materialization(
        &self,
        organization_id: &str,
        node_id: &str,
        checkpoint_id: &str,
        now_ms: i64,
    ) -> Result<Option<snapshot::MaterializedSnapshot>> {
        let body: Option<String> = self.tx.query_row(
            "SELECT body FROM snapshot_materializations WHERE organization_id=?1 AND node_id=?2 AND checkpoint_id=?3 AND expires_at_ms>?4",
            params![organization_id, node_id, checkpoint_id, now_ms], |row| row.get(0),
        ).optional()?;
        body.map(|body| from_json(&body)).transpose()
    }

    /// Binds a materialized checkpoint's local capture head to the gateway's
    /// sequenced high-water mark. Matching retries are idempotent; conflicting
    /// retries cannot replace the original binding.
    pub fn bind_snapshot(
        &mut self,
        binding: &agentux_api::rpc::SnapshotBinding,
    ) -> Result<agentux_api::rpc::SnapshotBinding> {
        if binding.organization_id.trim().is_empty()
            || binding.node_id.trim().is_empty()
            || binding.checkpoint_id.trim().is_empty()
            || binding.snapshot_id.trim().is_empty()
            || binding.captured_event_head < 0
            || binding.high_water_sequence < 0
            || binding.captured_event_head > self.last_event_seq()?
        {
            return Err(Error::Data("invalid snapshot sequence binding".into()));
        }
        let materialized: Option<String> = self
            .tx
            .query_row(
                "SELECT body FROM snapshot_materializations
                 WHERE organization_id = ?1 AND node_id = ?2 AND checkpoint_id = ?3",
                params![
                    binding.organization_id,
                    binding.node_id,
                    binding.checkpoint_id
                ],
                |row| row.get(0),
            )
            .optional()?;
        let Some(materialized) = materialized else {
            return Err(Error::Data(
                "snapshot binding requires a durable materialization".into(),
            ));
        };
        let materialized: snapshot::MaterializedSnapshot = from_json(&materialized)?;
        if materialized.snapshot_id != binding.snapshot_id
            || materialized.captured_event_head != binding.captured_event_head
            || materialized.expires_at_ms <= now_ms()
        {
            return Err(Error::Data(
                "snapshot binding does not match the materialized capture".into(),
            ));
        }
        let existing: Option<(String, i64, i64)> = self
            .tx
            .query_row(
                "SELECT snapshot_id, captured_event_head, high_water_sequence
                 FROM snapshot_capture_bindings
                 WHERE organization_id = ?1 AND node_id = ?2 AND checkpoint_id = ?3",
                params![
                    binding.organization_id,
                    binding.node_id,
                    binding.checkpoint_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some(existing) = existing {
            if existing
                == (
                    binding.snapshot_id.clone(),
                    binding.captured_event_head,
                    binding.high_water_sequence,
                )
            {
                return Ok(binding.clone());
            }
            return Err(Error::Data(
                "checkpoint id already has a different sequence binding".into(),
            ));
        }
        self.tx.execute(
            "INSERT INTO snapshot_capture_bindings (
                 organization_id, node_id, checkpoint_id, snapshot_id,
                 captured_event_head, high_water_sequence
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                binding.organization_id,
                binding.node_id,
                binding.checkpoint_id,
                binding.snapshot_id,
                binding.captured_event_head,
                binding.high_water_sequence
            ],
        )?;
        Ok(binding.clone())
    }

    pub fn snapshot_binding(
        &self,
        organization_id: &str,
        node_id: &str,
        checkpoint_id: &str,
    ) -> Result<Option<agentux_api::rpc::SnapshotBinding>> {
        self.tx
            .query_row(
                "SELECT bindings.organization_id, bindings.node_id, bindings.checkpoint_id,
                        bindings.snapshot_id,
                        bindings.captured_event_head, bindings.high_water_sequence
                 FROM snapshot_capture_bindings AS bindings
                 INNER JOIN snapshot_materializations AS snapshots
                   ON snapshots.organization_id = bindings.organization_id
                  AND snapshots.node_id = bindings.node_id
                  AND snapshots.checkpoint_id = bindings.checkpoint_id
                 WHERE bindings.organization_id = ?1 AND bindings.node_id = ?2
                   AND bindings.checkpoint_id = ?3 AND snapshots.expires_at_ms > ?4",
                params![organization_id, node_id, checkpoint_id, now_ms()],
                |row| {
                    Ok(agentux_api::rpc::SnapshotBinding {
                        organization_id: row.get(0)?,
                        node_id: row.get(1)?,
                        checkpoint_id: row.get(2)?,
                        snapshot_id: row.get(3)?,
                        captured_event_head: row.get(4)?,
                        high_water_sequence: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn prune_snapshot_materializations(&mut self, now_ms: i64) -> Result<usize> {
        let removed = self.tx.execute(
            "DELETE FROM snapshot_materializations WHERE expires_at_ms<=?1",
            [now_ms],
        )?;
        self.tx.execute(
            "DELETE FROM snapshot_capture_bindings
             WHERE NOT EXISTS (
                 SELECT 1 FROM snapshot_materializations AS snapshots
                 WHERE snapshots.organization_id = snapshot_capture_bindings.organization_id
                   AND snapshots.node_id = snapshot_capture_bindings.node_id
                   AND snapshots.checkpoint_id = snapshot_capture_bindings.checkpoint_id
             )",
            [],
        )?;
        Ok(removed)
    }

    // ---- events ----

    /// Records an event; it is broadcast once the transaction commits.
    pub fn emit(&mut self, run_id: Option<&str>, body: EventBody) -> Result<()> {
        let at = now_ms();
        self.tx.execute(
            "INSERT INTO events (run_id, at, body) VALUES (?1, ?2, ?3)",
            params![run_id, at, to_json(&body)?],
        )?;
        self.events.push(Event {
            seq: self.tx.last_insert_rowid(),
            at,
            run_id: run_id.map(str::to_string),
            body,
        });
        Ok(())
    }

    pub fn log(&mut self, run_id: &str, text: impl Into<String>) -> Result<()> {
        self.emit(Some(run_id), EventBody::Log { text: text.into() })
    }

    /// Persisted events with `seq > since`, optionally only those of one run.
    pub fn events_since(&self, since: i64, run_id: Option<&str>) -> Result<Vec<Event>> {
        self.events_page(since, run_id, None)
    }

    /// Like [`Tx::events_since`], at most `limit` events.
    pub fn events_page(
        &self,
        since: i64,
        run_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Vec<Event>> {
        // SQLite: a negative LIMIT means no limit.
        let limit = limit.map_or(-1, i64::from);
        let mut stmt = self.tx.prepare(
            "SELECT seq, at, run_id, body FROM events
             WHERE seq > ?1 AND (?2 IS NULL OR run_id = ?2) ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![since, run_id, limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, at, run_id, body) = row?;
            Ok(Event {
                seq,
                at,
                run_id,
                body: from_json(&body)?,
            })
        })
        .collect()
    }

    /// The bus log of a run (its `bus_message` events), oldest first.
    pub fn bus_messages(&self, run_id: &str) -> Result<Vec<BusMessage>> {
        let mut stmt = self.tx.prepare(
            "SELECT body FROM events
             WHERE run_id = ?1 AND json_extract(body, '$.kind') = 'bus_message' ORDER BY seq",
        )?;
        let rows = stmt.query_map([run_id], |row| row.get::<_, String>(0))?;
        rows.map(|body| match from_json(&body?)? {
            EventBody::BusMessage { message } => Ok(message),
            _ => Err(Error::Data("a bus_message event without a message".into())),
        })
        .collect()
    }

    pub fn last_event_seq(&self) -> Result<i64> {
        Ok(self
            .tx
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?)
    }

    /// Replaces the complete durable harness inventory observed by the local
    /// gateway. State rows and the event that publishes the complete set share
    /// one SQLite transaction and one event sequence.
    pub fn replace_harness_inventory(&mut self, harnesses: &[HarnessInfo]) -> Result<Option<i64>> {
        let mut desired = BTreeMap::new();
        for harness in harnesses {
            if harness.id.trim().is_empty() {
                return Err(Error::Data("harness id is required".into()));
            }
            let state = harness_projection_state(harness)?;
            let body = to_json(&state)?;
            if desired.insert(harness.id.clone(), body).is_some() {
                return Err(Error::Data(format!(
                    "duplicate harness id {:?}",
                    harness.id
                )));
            }
        }

        let mut statement = self.tx.prepare(
            "SELECT harness_id, current_state FROM snapshot_harnesses
             WHERE current_state IS NOT NULL ORDER BY harness_id",
        )?;
        let current = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
        drop(statement);
        let initialized = self.harness_inventory_updated_sequence()?.is_some();
        if initialized && current == desired {
            return Ok(None);
        }

        self.emit(
            None,
            EventBody::HarnessStatus {
                harnesses: harnesses.to_vec(),
            },
        )?;
        let sequence = self.events.last().expect("emit appends an event").seq;

        for (id, state) in &desired {
            self.tx.execute(
                "INSERT INTO snapshot_harnesses (
                     harness_id, current_state, updated_sequence, removed_sequence
                 ) VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT (harness_id) DO UPDATE SET
                     current_state = excluded.current_state,
                     updated_sequence = excluded.updated_sequence,
                     removed_sequence = NULL",
                params![id, state, sequence],
            )?;
        }
        for id in current.keys().filter(|id| !desired.contains_key(*id)) {
            self.tx.execute(
                "UPDATE snapshot_harnesses
                 SET current_state = NULL, updated_sequence = ?2, removed_sequence = ?2
                 WHERE harness_id = ?1 AND current_state IS NOT NULL",
                params![id, sequence],
            )?;
        }
        self.tx.execute(
            "INSERT INTO snapshot_harness_inventory_state (singleton, updated_sequence)
             VALUES (1, ?1)
             ON CONFLICT (singleton) DO UPDATE SET updated_sequence = excluded.updated_sequence",
            [sequence],
        )?;
        Ok(Some(sequence))
    }

    fn harness_inventory_updated_sequence(&self) -> Result<Option<i64>> {
        Ok(self
            .tx
            .query_row(
                "SELECT updated_sequence FROM snapshot_harness_inventory_state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn harness_projections(&self) -> Result<Vec<snapshot::HarnessProjectionEntry>> {
        let mut statement = self.tx.prepare(
            "SELECT harness_id, current_state, updated_sequence, removed_sequence
             FROM snapshot_harnesses ORDER BY harness_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, state, updated_sequence, removed_at_sequence) = row?;
            Ok(snapshot::HarnessProjectionEntry {
                id,
                state: state.as_deref().map(from_json).transpose()?,
                updated_sequence,
                removed_at_sequence,
            })
        })
        .collect()
    }

    /// Replaces the complete local operational node state and emits the
    /// matching sequence-owned event in the same SQLite transaction.
    pub fn replace_node_state(&mut self, node: &NodeState) -> Result<Option<i64>> {
        node.validate().map_err(Error::Data)?;
        let current: Option<(String, String)> = self
            .tx
            .query_row(
                "SELECT node_id, current_state FROM snapshot_node_state WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((current_node_id, current_state)) = &current {
            if current_node_id != &node.node_id {
                return Err(Error::Data(
                    "node state identity cannot change for this Core instance".into(),
                ));
            }
            if current_state == &to_json(node)? {
                return Ok(None);
            }
        }
        self.emit(None, EventBody::NodeStatusChanged { node: node.clone() })?;
        let sequence = self.events.last().expect("emit appends an event").seq;
        self.tx.execute(
            "INSERT INTO snapshot_node_state (singleton, node_id, current_state, updated_sequence)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (singleton) DO UPDATE SET
                 current_state = excluded.current_state,
                 updated_sequence = excluded.updated_sequence",
            params![node.node_id, to_json(node)?, sequence],
        )?;
        Ok(Some(sequence))
    }

    /// Replaces one complete alert state and emits its typed change atomically.
    pub fn upsert_node_alert(&mut self, alert: &NodeAlertState) -> Result<Option<i64>> {
        alert.validate().map_err(Error::Data)?;
        let serialized = to_json(alert)?;
        let current: Option<Option<String>> = self
            .tx
            .query_row(
                "SELECT current_state FROM snapshot_node_alerts WHERE alert_id = ?1",
                [&alert.alert_id],
                |row| row.get(0),
            )
            .optional()?;
        if current
            .as_ref()
            .is_some_and(|state| state.as_ref() == Some(&serialized))
        {
            return Ok(None);
        }
        self.emit(
            None,
            EventBody::NodeAlertChanged {
                alert: NodeAlertChange::State {
                    alert: alert.clone(),
                },
            },
        )?;
        let sequence = self.events.last().expect("emit appends an event").seq;
        self.tx.execute(
            "INSERT INTO snapshot_node_alerts (
                 alert_id, current_state, updated_sequence, removed_sequence
             ) VALUES (?1, ?2, ?3, NULL)
             ON CONFLICT (alert_id) DO UPDATE SET
                 current_state = excluded.current_state,
                 updated_sequence = excluded.updated_sequence,
                 removed_sequence = NULL",
            params![alert.alert_id, serialized, sequence],
        )?;
        Ok(Some(sequence))
    }

    /// Records an explicit alert removal tombstone at its event sequence.
    pub fn remove_node_alert(&mut self, alert_id: &str) -> Result<Option<i64>> {
        if alert_id.trim().is_empty() {
            return Err(Error::Data("alertId is required".into()));
        }
        let current: Option<Option<String>> = self
            .tx
            .query_row(
                "SELECT current_state FROM snapshot_node_alerts WHERE alert_id = ?1",
                [alert_id],
                |row| row.get(0),
            )
            .optional()?;
        if !current.is_some_and(|state| state.is_some()) {
            return Ok(None);
        }
        self.emit(
            None,
            EventBody::NodeAlertChanged {
                alert: NodeAlertChange::Removed {
                    alert_id: alert_id.into(),
                },
            },
        )?;
        let sequence = self.events.last().expect("emit appends an event").seq;
        self.tx.execute(
            "UPDATE snapshot_node_alerts
             SET current_state = NULL, updated_sequence = ?2, removed_sequence = ?2
             WHERE alert_id = ?1 AND current_state IS NOT NULL",
            params![alert_id, sequence],
        )?;
        Ok(Some(sequence))
    }

    /// Records a harness inventory and, in the same transaction, the
    /// `harness-monitor` alerts it implies (see [`harness_alerts`]). Alerts
    /// of other producers are kept as they are. An unchanged inventory is no
    /// new observation: nothing is written once both are initialized.
    pub fn observe_harness_inventory(
        &mut self,
        harnesses: &[HarnessInfo],
        observed_at: &str,
    ) -> Result<Option<i64>> {
        let changed = self.replace_harness_inventory(harnesses)?;
        if changed.is_none() && self.node_alert_inventory_updated_sequence()?.is_some() {
            return Ok(None);
        }
        let current: Vec<NodeAlertState> = self
            .node_alert_projections()?
            .into_iter()
            .filter_map(|entry| entry.state)
            .collect();
        let alerts = harness_alerts(&current, harnesses, observed_at);
        self.replace_node_alert_inventory(&alerts)?;
        Ok(Some(self.last_event_seq()?))
    }

    /// Replaces the complete alert inventory observed by Core. Per-alert
    /// changes, their event sequences and the inventory marker are atomic.
    pub fn replace_node_alert_inventory(
        &mut self,
        alerts: &[NodeAlertState],
    ) -> Result<Option<i64>> {
        let mut desired = BTreeMap::new();
        for alert in alerts {
            alert.validate().map_err(Error::Data)?;
            if desired
                .insert(alert.alert_id.clone(), alert.clone())
                .is_some()
            {
                return Err(Error::Data(format!(
                    "duplicate alert id {:?}",
                    alert.alert_id
                )));
            }
        }
        let mut statement = self.tx.prepare(
            "SELECT alert_id, current_state FROM snapshot_node_alerts
             WHERE current_state IS NOT NULL ORDER BY alert_id",
        )?;
        let current = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
        drop(statement);
        let initialized = self.node_alert_inventory_updated_sequence()?.is_some();
        let desired_json = desired
            .iter()
            .map(|(id, alert)| Ok((id.clone(), to_json(alert)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        if initialized && current == desired_json {
            return Ok(None);
        }
        for alert in desired.values() {
            self.upsert_node_alert(alert)?;
        }
        for id in current.keys().filter(|id| !desired.contains_key(*id)) {
            self.remove_node_alert(id)?;
        }
        let sequence = self.last_event_seq()?;
        self.tx.execute(
            "INSERT INTO snapshot_node_alert_inventory_state (singleton, updated_sequence)
             VALUES (1, ?1)
             ON CONFLICT (singleton) DO UPDATE SET updated_sequence = excluded.updated_sequence",
            [sequence],
        )?;
        Ok(Some(sequence))
    }

    fn node_projection(&self) -> Result<Option<snapshot::NodeProjectionEntry>> {
        let row: Option<(String, i64)> = self
            .tx
            .query_row(
                "SELECT current_state, updated_sequence FROM snapshot_node_state WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(state, updated_sequence)| {
            Ok(snapshot::NodeProjectionEntry {
                state: from_json(&state)?,
                updated_sequence,
            })
        })
        .transpose()
    }

    fn node_alert_inventory_updated_sequence(&self) -> Result<Option<i64>> {
        Ok(self
            .tx
            .query_row(
                "SELECT updated_sequence FROM snapshot_node_alert_inventory_state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn node_alert_projections(&self) -> Result<Vec<snapshot::NodeAlertProjectionEntry>> {
        let mut statement = self.tx.prepare(
            "SELECT alert_id, current_state, updated_sequence, removed_sequence
             FROM snapshot_node_alerts ORDER BY alert_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, state, updated_sequence, removed_at_sequence) = row?;
            Ok(snapshot::NodeAlertProjectionEntry {
                id,
                state: state.as_deref().map(from_json).transpose()?,
                updated_sequence,
                removed_at_sequence,
            })
        })
        .collect()
    }

    /// Captures all currently durable, Command-owned projections and the local
    /// SQLite event head using this same read transaction.
    pub fn capture_checkpoint_sources(
        &self,
        organization_id: &str,
        now: i64,
    ) -> Result<snapshot::DurableCapture> {
        self.capture_checkpoint_sources_for_node(organization_id, None, now)
    }

    /// Captures local sources only when their persisted node identity matches
    /// the authenticated gateway scope requesting the checkpoint.
    pub fn capture_checkpoint_sources_for_node(
        &self,
        organization_id: &str,
        expected_node_id: Option<&str>,
        now: i64,
    ) -> Result<snapshot::DurableCapture> {
        if let Some(expected) = expected_node_id
            && expected.trim().is_empty()
        {
            return Err(Error::Data("nodeId is required for scoped capture".into()));
        }
        let owned: Vec<RunRecord> = self
            .runs(None)?
            .into_iter()
            .filter(|record| {
                record
                    .run
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.organization_id == organization_id)
            })
            .collect();
        let run_ids: std::collections::HashSet<&str> =
            owned.iter().map(|record| record.run.id.as_str()).collect();
        let runs = owned.iter().map(|record| record.run.clone()).collect();
        let gates = owned
            .iter()
            .map(|record| {
                serde_json::json!({
                    "runId": record.run.id,
                    "checks": record.run.checks,
                    "gateAttempt": record.run.gate_attempt,
                    "gateMaxAttempts": record.run.gate_max_attempts,
                })
            })
            .collect();
        let approvals = self
            .requests(None, None)?
            .into_iter()
            .filter(|request| run_ids.contains(request.run_id.as_str()))
            .collect();
        let sessions = self
            .sessions(None)?
            .into_iter()
            .filter(|session| run_ids.contains(session.run_id.as_str()))
            .collect();
        let mut unavailable = snapshot::unavailable_projections();
        let node = self.node_projection()?;
        if let (Some(expected), Some(node)) = (expected_node_id, node.as_ref())
            && node.state.node_id != expected
        {
            return Err(Error::Data(
                "checkpoint nodeId does not match the persisted Core node identity".into(),
            ));
        }
        if node.is_none() {
            unavailable.push(snapshot::UnavailableProjection {
                kind: snapshot::ProjectionKind::Node,
                reason: "the Core instance has not committed its complete node state".into(),
            });
        }
        if self.harness_inventory_updated_sequence()?.is_none() {
            unavailable.push(snapshot::UnavailableProjection {
                kind: snapshot::ProjectionKind::Harness,
                reason: "the trusted gateway has not delivered a complete harness inventory yet"
                    .into(),
            });
        }
        if self.tasks_predate_producer(organization_id)? {
            unavailable.push(snapshot::UnavailableProjection {
                kind: snapshot::ProjectionKind::Task,
                reason: "a run active when the task producer was installed still has agent work \
                         without task identity"
                    .into(),
            });
        }
        let damaged = self.damaged_artifact_revisions(organization_id)?;
        if damaged > 0
            && !unavailable
                .iter()
                .any(|entry| entry.kind == snapshot::ProjectionKind::Artifact)
        {
            unavailable.push(snapshot::UnavailableProjection {
                kind: snapshot::ProjectionKind::Artifact,
                reason: format!(
                    "{damaged} live artifact revision(s) are missing from the content store \
                     or do not match their digest"
                ),
            });
        }
        if self.node_alert_inventory_updated_sequence()?.is_none() {
            unavailable.push(snapshot::UnavailableProjection {
                kind: snapshot::ProjectionKind::NodeAlert,
                reason: "Core has no complete observed node-alert inventory yet".into(),
            });
        }
        let mut business_projections = self.business_projections(organization_id)?;
        let generic_artifact_ids = {
            let mut stmt = self.tx.prepare(
                "SELECT artifact_id FROM artifacts
                 WHERE organization_id = ?1 AND removed_sequence IS NULL",
            )?;
            let rows = stmt.query_map([organization_id], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?
        };
        for projection in &mut business_projections {
            if projection.projection_type != SnapshotProjectionType::Artifact
                || !generic_artifact_ids.contains(&projection.id)
                || projection.state.is_none()
            {
                continue;
            }
            let node = node.as_ref().ok_or_else(|| {
                Error::Data("artifact snapshot requires the persisted node identity".into())
            })?;
            let state = projection
                .state
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
                .ok_or_else(|| Error::Data("artifact projection state is malformed".into()))?;
            let artifact_id = state
                .get("artifactId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| Error::Data("artifact projection is missing artifactId".into()))?;
            let revision = state
                .get("revision")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| Error::Data("artifact projection is missing revision".into()))?;
            let uri = format!("artifact://{}/{artifact_id}/{revision}", node.state.node_id);
            state.insert("uri".into(), uri.clone().into());
            let current = state
                .get_mut("currentState")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or_else(|| Error::Data("artifact projection is missing currentState".into()))?;
            current.insert("uri".into(), uri.into());
        }
        Ok(snapshot::DurableCapture {
            organization_id: organization_id.into(),
            captured_event_head: self.last_event_seq()?,
            runs,
            approvals,
            sessions,
            limits: self.limits(now)?,
            harnesses: self.harness_projections()?,
            node,
            node_alerts: self.node_alert_projections()?,
            gates,
            business_projections,
            unavailable,
        })
    }

    /// Returns complete business projection records and retained tombstones
    /// for one organization. Artifact/task rows remain tied to Command-owned
    /// runs, so local-only work can never enter this inventory.
    pub fn business_projections(
        &self,
        organization_id: &str,
    ) -> Result<Vec<snapshot::BusinessProjectionEntry>> {
        let mut stmt = self.tx.prepare(
            "SELECT p.projection_type, p.projection_id, p.organization_id, p.run_id,
                    p.current_state, p.updated_sequence, p.removed_sequence
             FROM snapshot_business_projections p
             WHERE p.organization_id = ?1
               AND (p.run_id IS NULL OR EXISTS (
                    SELECT 1 FROM runs r
                    WHERE r.id = p.run_id
                      AND json_extract(r.origin, '$.organizationId') = p.organization_id
               ))
             ORDER BY p.projection_type, p.projection_id",
        )?;
        let rows = stmt.query_map([organization_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<i64>>(6)?,
            ))
        })?;
        rows.map(|row| {
            let (kind, id, organization_id, run_id, state, updated_sequence, removed_at_sequence) =
                row?;
            let projection_type = parse_business_projection_type(&kind)?;
            Ok(snapshot::BusinessProjectionEntry {
                projection_type,
                id,
                organization_id,
                run_id,
                state: state.map(|state| from_json(&state)).transpose()?,
                updated_sequence,
                removed_at_sequence,
            })
        })
        .collect()
    }

    /// Persists a complete organization-owned state record and publishes the
    /// change in the same transaction as its event sequence.
    pub fn upsert_business_projection(
        &mut self,
        projection: &snapshot::BusinessProjection,
    ) -> Result<i64> {
        projection.validate().map_err(Error::Data)?;
        if projection.projection_type == SnapshotProjectionType::Task && projection.run_id.is_none()
        {
            return Err(Error::Data(
                "task projections must belong to a Command-owned run".into(),
            ));
        }
        if let Some(run_id) = projection.run_id.as_deref() {
            let origin: Option<String> = self
                .tx
                .query_row("SELECT origin FROM runs WHERE id = ?1", [run_id], |row| {
                    row.get(0)
                })
                .optional()?
                .flatten();
            let owner = origin
                .as_deref()
                .map(from_json::<agentux_api::RunOrigin>)
                .transpose()?
                .map(|origin| origin.organization_id);
            if owner.as_deref() != Some(projection.organization_id.as_str()) {
                return Err(Error::Data(
                    "projection run is missing or outside its organization ownership".into(),
                ));
            }
        }
        let kind = business_projection_type_name(projection.projection_type);
        self.emit(
            projection.run_id.as_deref(),
            EventBody::SnapshotProjectionChanged {
                projection_type: projection.projection_type,
                id: projection.id.clone(),
                removed: false,
            },
        )?;
        let sequence = self.events.last().expect("emit appends an event").seq;
        self.tx.execute(
            "INSERT INTO snapshot_business_projections (
                 projection_type, projection_id, organization_id, run_id,
                 current_state, updated_sequence, removed_sequence
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
             ON CONFLICT (organization_id, projection_type, projection_id) DO UPDATE SET
                 run_id = excluded.run_id,
                 current_state = excluded.current_state,
                 updated_sequence = excluded.updated_sequence,
                 removed_sequence = NULL",
            params![
                kind,
                projection.id,
                projection.organization_id,
                projection.run_id,
                to_json(&projection.state)?,
                sequence
            ],
        )?;
        Ok(sequence)
    }

    /// Persist an explicit, verified artifact publication and its lifecycle
    /// event in one SQLite transaction. The content store must have committed
    /// the digest-addressed blob before this method is called; a failed DB
    /// transaction can leave only an unreferenced blob for later cleanup.
    pub fn publish_artifact(
        &mut self,
        publication: &artifact::Publication,
        content: &artifact::VerifiedContent,
    ) -> Result<artifact::PublishedArtifact> {
        publication.validate().map_err(Error::Data)?;
        if content.byte_length > artifact::MAX_ARTIFACT_BYTES
            || content.sha256.len() != 64
            || !content
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(Error::Data(
                "verified artifact content metadata is invalid".into(),
            ));
        }
        let byte_length_sql = i64::try_from(content.byte_length)
            .map_err(|_| Error::Data("artifact byte length exceeds SQLite integer range".into()))?;

        let ownership: Option<(Option<String>, String, String, Option<i64>)> = self
            .tx
            .query_row(
                "SELECT runs.origin, sessions.role, sessions.state, sessions.ended_at FROM runs
                 INNER JOIN sessions ON sessions.run_id = runs.id
                 WHERE runs.id = ?1 AND sessions.id = ?2",
                params![publication.run_id, publication.session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((origin, role_id, session_state, ended_at)) = ownership else {
            return Err(Error::Data(
                "artifact publisher session is not bound to the persisted run".into(),
            ));
        };
        let origin = origin
            .as_deref()
            .map(from_json::<agentux_api::RunOrigin>)
            .transpose()?
            .ok_or_else(|| {
                Error::Data("generic remote artifacts require a Command-owned run".into())
            })?;
        if origin.organization_id != publication.organization_id {
            return Err(Error::Data(
                "artifact run is outside its organization ownership".into(),
            ));
        }

        if let Some(existing) = self.tx.query_row(
            "SELECT p.artifact_id, p.revision, p.sequence, p.byte_length, p.media_type,
                    p.name, p.session_id, p.agent_id, p.role_id
             FROM artifact_publications p
             INNER JOIN artifacts a ON a.organization_id = p.organization_id AND a.artifact_id = p.artifact_id
             WHERE p.organization_id = ?1 AND p.run_id = ?2 AND p.producer_id = ?3
               AND p.producer_key = ?4 AND p.publication_id = ?5",
            params![publication.organization_id, publication.run_id, publication.producer_id, publication.producer_key, publication.publication_id],
            |row| Ok((
                row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?,
                row.get::<_, String>(6)?, row.get::<_, String>(7)?, row.get::<_, String>(8)?,
            )),
        ).optional()? {
            let (artifact_id, revision, sequence, byte_length, media_type, name, session_id, stored_agent_id, stored_role_id) = existing;
            if revision != content.sha256 || byte_length != byte_length_sql
                || media_type != publication.media_type || name != publication.name
                || session_id != publication.session_id
            {
                return Err(Error::Data("artifact publication id was reused with different content or metadata".into()));
            }
            return Ok(artifact::PublishedArtifact {
                artifact_id, organization_id: publication.organization_id.clone(), run_id: publication.run_id.clone(),
                session_id, agent_id: stored_agent_id, role_id: stored_role_id,
                producer_id: publication.producer_id.clone(), producer_key: publication.producer_key.clone(),
                publication_id: publication.publication_id.clone(), revision, media_type, byte_length: content.byte_length,
                name, sequence, created: false,
            });
        }

        if session_state == "ended" || ended_at.is_some() {
            return Err(Error::Data(
                "artifact publisher session is not active".into(),
            ));
        }
        // The agent is the one Core assigned to the task this session runs
        // (docs/task-activity.md). Without it the publication has no truthful
        // attribution, so it fails closed.
        let agent_id: String = self
            .tx
            .query_row(
                "SELECT agent_id FROM core_tasks
                 WHERE run_id = ?1 AND session_id = ?2 AND role_id = ?3
                   AND status IN ('running', 'blocked')
                 ORDER BY rowid DESC LIMIT 1",
                params![publication.run_id, publication.session_id, role_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                Error::Data("artifact publisher session runs no Core-assigned agent task".into())
            })?;

        let active: Option<ActiveArtifactRow> = self
            .tx
            .query_row(
                "SELECT artifact_id, current_revision, byte_length, updated_sequence, name, media_type, session_id FROM artifacts
             WHERE organization_id = ?1 AND run_id = ?2 AND producer_id = ?3 AND producer_key = ?4
               AND removed_sequence IS NULL",
                params![
                    publication.organization_id,
                    publication.run_id,
                    publication.producer_id,
                    publication.producer_key
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
            )
            .optional()?;
        let (
            artifact_id,
            created,
            old_revision,
            existing_sequence,
            old_name,
            old_media_type,
            old_session_id,
        ) = match active {
            Some((id, revision, _, sequence, name, media_type, session_id)) => (
                id,
                false,
                revision,
                Some(sequence),
                Some(name),
                Some(media_type),
                Some(session_id),
            ),
            None => (
                format!("art-{}", new_id()),
                true,
                None,
                None,
                None,
                None,
                None,
            ),
        };
        if old_revision.as_deref() == Some(content.sha256.as_str())
            && old_media_type
                .as_deref()
                .is_some_and(|value| value != publication.media_type)
        {
            return Err(Error::Data(
                "mediaType cannot change for an immutable content revision".into(),
            ));
        }
        let created_at = now_ms();
        if created {
            self.tx.execute(
                "INSERT INTO artifacts (organization_id, artifact_id, run_id, producer_id, producer_key,
                 session_id, agent_id, role_id, name, media_type, current_revision, byte_length,
                 created_sequence, updated_sequence, removed_sequence)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, NULL)",
                params![publication.organization_id, artifact_id, publication.run_id, publication.producer_id,
                    publication.producer_key, publication.session_id, agent_id, role_id, publication.name,
                    publication.media_type, content.sha256, byte_length_sql],
            )?;
        }
        let changed = old_revision.as_deref() != Some(content.sha256.as_str())
            || old_name.as_deref() != Some(publication.name.as_str())
            || old_session_id.as_deref() != Some(publication.session_id.as_str());
        if let Some(old_revision) = old_revision.as_deref().filter(|_| changed) {
            self.tx.execute(
                "UPDATE artifact_revisions SET retain_until_ms = MAX(retain_until_ms, ?4)
                 WHERE organization_id = ?1 AND artifact_id = ?2 AND revision = ?3",
                params![
                    publication.organization_id,
                    artifact_id,
                    old_revision,
                    created_at.saturating_add(artifact::MIN_RETENTION_MS)
                ],
            )?;
        }
        let existing_revision: Option<(String, i64)> = self
            .tx
            .query_row(
                "SELECT media_type, byte_length FROM artifact_revisions
                 WHERE organization_id = ?1 AND artifact_id = ?2 AND revision = ?3",
                params![publication.organization_id, artifact_id, content.sha256],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if existing_revision
            .as_ref()
            .is_some_and(|(media_type, byte_length)| {
                media_type != &publication.media_type || *byte_length != byte_length_sql
            })
        {
            return Err(Error::Data(
                "artifact revision metadata does not match its immutable content identity".into(),
            ));
        }
        if existing_revision.is_none() {
            let stored_bytes: i64 = self.tx.query_row(
                "SELECT COALESCE(SUM(byte_length), 0) FROM artifact_revisions",
                [],
                |row| row.get(0),
            )?;
            if stored_bytes.saturating_add(byte_length_sql) > artifact::MAX_TOTAL_ARTIFACT_BYTES {
                return Err(Error::Data(format!(
                    "node artifact storage quota of {} bytes is exhausted",
                    artifact::MAX_TOTAL_ARTIFACT_BYTES
                )));
            }
        }
        self.tx.execute(
            "INSERT OR IGNORE INTO artifact_revisions (organization_id, artifact_id, revision, media_type,
             byte_length, created_at_ms, retain_until_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![publication.organization_id, artifact_id, content.sha256, publication.media_type,
                byte_length_sql, created_at, created_at.saturating_add(artifact::MIN_RETENTION_MS)],
        )?;

        let sequence = if changed {
            let activity = ArtifactActivity {
                activity_id: format!("artifact-{}", new_id()),
                organization_id: publication.organization_id.clone(),
                mission_id: origin.mission_id.clone(),
                run_id: publication.run_id.clone(),
                command_run_id: origin.command_run_id.clone(),
                agent_id: agent_id.clone(),
                role_id: role_id.clone(),
                session_id: publication.session_id.clone(),
                artifact_id: artifact_id.clone(),
                revision: content.sha256.clone(),
                name: publication.name.clone(),
                media_type: publication.media_type.clone(),
                byte_length: content.byte_length,
                summary: format!("Artifact {} is available", publication.name),
            };
            self.emit(
                Some(&publication.run_id),
                EventBody::ArtifactAvailable { artifact: activity },
            )?;
            self.events.last().expect("artifact event was appended").seq
        } else {
            existing_sequence
                .ok_or_else(|| Error::Data("artifact update has no prior sequence".into()))?
        };

        if changed {
            self.tx.execute(
                "UPDATE artifacts SET session_id = ?3, agent_id = ?4, role_id = ?5, name = ?6,
                 media_type = ?7, current_revision = ?8, byte_length = ?9, updated_sequence = ?10,
                 created_sequence = CASE WHEN created_sequence = 0 THEN ?10 ELSE created_sequence END
                 WHERE organization_id = ?1 AND artifact_id = ?2",
                params![publication.organization_id, artifact_id, publication.session_id, agent_id, role_id,
                    publication.name, publication.media_type, content.sha256, byte_length_sql, sequence],
            )?;
            let state = serde_json::json!({
                "artifactId": artifact_id,
                "organizationId": publication.organization_id,
                "runId": publication.run_id,
                "revision": content.sha256,
                "mediaType": publication.media_type,
                "byteLength": content.byte_length,
                "currentState": {
                    "artifactId": artifact_id,
                    "organizationId": publication.organization_id,
                    "runId": publication.run_id,
                    "revision": content.sha256,
                    "mediaType": publication.media_type,
                    "byteLength": content.byte_length
                }
            });
            self.tx.execute(
                "INSERT INTO snapshot_business_projections (projection_type, projection_id, organization_id, run_id, current_state, updated_sequence, removed_sequence)
                 VALUES ('artifact', ?1, ?2, ?3, ?4, ?5, NULL)
                 ON CONFLICT (organization_id, projection_type, projection_id) DO UPDATE SET
                   run_id=excluded.run_id, current_state=excluded.current_state,
                   updated_sequence=excluded.updated_sequence, removed_sequence=NULL",
                params![artifact_id, publication.organization_id, publication.run_id, to_json(&state)?, sequence],
            )?;
        }
        self.tx.execute(
            "INSERT INTO artifact_publications (organization_id, run_id, producer_id, producer_key, publication_id, artifact_id, revision, sequence, byte_length, media_type, name, session_id, agent_id, role_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![publication.organization_id, publication.run_id, publication.producer_id,
                publication.producer_key, publication.publication_id, artifact_id, content.sha256, sequence,
                byte_length_sql, publication.media_type, publication.name, publication.session_id,
                agent_id, role_id],
        )?;
        Ok(artifact::PublishedArtifact {
            artifact_id,
            organization_id: publication.organization_id.clone(),
            run_id: publication.run_id.clone(),
            session_id: publication.session_id.clone(),
            agent_id,
            role_id,
            producer_id: publication.producer_id.clone(),
            producer_key: publication.producer_key.clone(),
            publication_id: publication.publication_id.clone(),
            revision: content.sha256.clone(),
            media_type: publication.media_type.clone(),
            byte_length: content.byte_length,
            name: publication.name.clone(),
            sequence,
            created,
        })
    }

    /// Tombstone an artifact under its original authenticated producer
    /// session. The old revision remains in retention.
    pub fn remove_artifact(
        &mut self,
        organization_id: &str,
        artifact_id: &str,
        session_id: &str,
    ) -> Result<Option<i64>> {
        let artifact: Option<ArtifactRemovalRow> = self.tx.query_row(
            "SELECT run_id, session_id, agent_id, role_id, name, producer_id, producer_key, media_type, current_revision, byte_length, removed_sequence
             FROM artifacts WHERE organization_id = ?1 AND artifact_id = ?2",
            params![organization_id, artifact_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?)),
        ).optional()?;
        let Some((
            run_id,
            original_session,
            agent_id,
            role_id,
            name,
            producer_id,
            producer_key,
            media_type,
            revision,
            byte_length,
            removed,
        )) = artifact
        else {
            return Ok(None);
        };
        if original_session != session_id {
            return Err(Error::Data(
                "only the original producer session may remove this artifact".into(),
            ));
        }
        if let Some(sequence) = removed {
            return Ok(Some(sequence));
        }
        let origin_json: Option<String> = self
            .tx
            .query_row("SELECT origin FROM runs WHERE id = ?1", [&run_id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        let origin: agentux_api::RunOrigin = origin_json
            .as_deref()
            .map(from_json)
            .transpose()?
            .ok_or_else(|| Error::Data("artifact run is no longer Command-owned".into()))?;
        if origin.organization_id != organization_id {
            return Err(Error::Data(
                "artifact is outside the authenticated organization".into(),
            ));
        }
        let revision =
            revision.ok_or_else(|| Error::Data("live artifact has no current revision".into()))?;
        let byte_length = u64::try_from(
            byte_length.ok_or_else(|| Error::Data("live artifact has no byte length".into()))?,
        )
        .map_err(|_| Error::Data("artifact byte length is negative".into()))?;
        let activity = ArtifactActivity {
            activity_id: format!("artifact-{}", new_id()),
            organization_id: organization_id.into(),
            mission_id: origin.mission_id,
            run_id: run_id.clone(),
            command_run_id: origin.command_run_id,
            agent_id,
            role_id,
            session_id: original_session,
            artifact_id: artifact_id.into(),
            revision: revision.clone(),
            name,
            media_type,
            byte_length,
            summary: "Artifact removed".into(),
        };
        self.emit(
            Some(&run_id),
            EventBody::ArtifactRemoved { artifact: activity },
        )?;
        let sequence = self
            .events
            .last()
            .expect("artifact removal event was appended")
            .seq;
        self.tx.execute(
            "UPDATE artifact_revisions SET retain_until_ms = MAX(retain_until_ms, ?4)
             WHERE organization_id = ?1 AND artifact_id = ?2 AND revision = ?3",
            params![
                organization_id,
                artifact_id,
                revision,
                now_ms().saturating_add(artifact::MIN_RETENTION_MS)
            ],
        )?;
        self.tx.execute(
            "UPDATE artifacts SET current_revision = NULL, byte_length = NULL, removed_sequence = ?3, updated_sequence = ?3
             WHERE organization_id = ?1 AND artifact_id = ?2",
            params![organization_id, artifact_id, sequence],
        )?;
        self.tx.execute(
            "UPDATE snapshot_business_projections SET current_state = NULL, updated_sequence = ?3, removed_sequence = ?3
             WHERE projection_type = 'artifact' AND projection_id = ?1 AND organization_id = ?2",
            params![artifact_id, organization_id, sequence],
        )?;
        let _ = (producer_id, producer_key);
        Ok(Some(sequence))
    }

    /// Whether the organization may read an artifact revision, for the
    /// gateway's `artifact.get`: its media type, length and whether it is
    /// still readable (current, or within retention). `None` when the
    /// organization has no such artifact at that revision (a wrong digest,
    /// another organization's artifact, a run no longer of the organization).
    pub fn artifact_revision_access(
        &self,
        organization_id: &str,
        artifact_id: &str,
        revision: &str,
        now: i64,
    ) -> Result<Option<(String, u64, bool)>> {
        let row: Option<RevisionAccessRow> = self
            .tx
            .query_row(
                "SELECT r.media_type, r.byte_length, r.retain_until_ms,
                        a.current_revision, a.removed_sequence
                 FROM artifact_revisions r
                 JOIN artifacts a
                   ON a.organization_id = r.organization_id AND a.artifact_id = r.artifact_id
                 JOIN runs ON runs.id = a.run_id
                 WHERE r.organization_id = ?1 AND r.artifact_id = ?2 AND r.revision = ?3
                   AND json_extract(runs.origin, '$.organizationId') = ?1",
                params![organization_id, artifact_id, revision],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((media_type, byte_length, retain_until, current, removed)) = row else {
            return Ok(None);
        };
        let byte_length = u64::try_from(byte_length)
            .map_err(|_| Error::Data("artifact byte length is negative".into()))?;
        let live = removed.is_none() && current.as_deref() == Some(revision);
        Ok(Some((media_type, byte_length, live || retain_until > now)))
    }

    /// Every content revision the registry references, live or retained.
    pub fn referenced_artifact_revisions(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self
            .tx
            .prepare("SELECT DISTINCT revision FROM artifact_revisions")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The content revisions live artifacts point to, with their lengths.
    pub fn live_artifact_revisions(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.tx.prepare(
            "SELECT DISTINCT current_revision, byte_length FROM artifacts
             WHERE removed_sequence IS NULL AND current_revision IS NOT NULL
             ORDER BY current_revision",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.map(|row| {
            let (revision, length) = row?;
            let length = u64::try_from(length)
                .map_err(|_| Error::Data("artifact byte length is negative".into()))?;
            Ok((revision, length))
        })
        .collect()
    }

    /// Replaces the outcome of the daemon's startup content check: each
    /// live revision whose bytes are missing or corrupt, and why.
    pub fn record_artifact_integrity(&mut self, problems: &[(String, String)]) -> Result<()> {
        self.tx.execute("DELETE FROM artifact_integrity", [])?;
        let now = now_ms();
        for (revision, problem) in problems {
            self.tx.execute(
                "INSERT OR REPLACE INTO artifact_integrity (revision, problem, checked_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![revision, problem, now],
            )?;
        }
        Ok(())
    }

    /// How many of the organization's live artifact revisions the last
    /// content check found missing or corrupt.
    pub(crate) fn damaged_artifact_revisions(&self, organization_id: &str) -> Result<i64> {
        Ok(self.tx.query_row(
            "SELECT COUNT(DISTINCT i.revision) FROM artifact_integrity i
             JOIN artifacts a ON a.current_revision = i.revision
             WHERE a.organization_id = ?1 AND a.removed_sequence IS NULL",
            [organization_id],
            |row| row.get(0),
        )?)
    }

    fn sync_command_pull_request_artifact(&mut self, record: &RunRecord) -> Result<()> {
        let Some(origin) = record.run.origin.as_ref() else {
            return Ok(());
        };
        let organization_id = &origin.organization_id;
        let existing_ids = {
            let mut stmt = self.tx.prepare(
                "SELECT projection_id FROM snapshot_business_projections
                 WHERE projection_type = 'artifact' AND organization_id = ?1
                   AND run_id = ?2 AND removed_sequence IS NULL
                   AND json_extract(current_state, '$.currentState.kind') = 'pull_request'",
            )?;
            let rows = stmt.query_map(params![organization_id, record.run.id], |row| {
                row.get::<_, String>(0)
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let next_id = record
            .run
            .pull_request
            .as_ref()
            .map(|pull_request| format!("pr-{}-{}", record.run.id, pull_request.number));

        for id in existing_ids {
            if Some(id.as_str()) != next_id.as_deref() {
                self.remove_business_projection(
                    SnapshotProjectionType::Artifact,
                    &id,
                    organization_id,
                )?;
            }
        }

        let (Some(pull_request), Some(id)) = (record.run.pull_request.as_ref(), next_id) else {
            return Ok(());
        };
        let url = url::Url::parse(pull_request.url.trim()).map_err(|_| {
            Error::Data("pull request artifact URL must be a safe HTTPS URL".into())
        })?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.as_str().len() > 2048
        {
            return Err(Error::Data(
                "pull request artifact URL must be a safe HTTPS URL".into(),
            ));
        }
        let current_state = serde_json::json!({
            "artifactId": id,
            "organizationId": organization_id,
            "runId": record.run.id,
            "kind": "pull_request",
            "status": "available",
            "name": format!("Pull request #{}", pull_request.number),
            "uri": url.as_str(),
            "number": pull_request.number,
        });
        let state = serde_json::json!({
            "artifactId": id,
            "organizationId": organization_id,
            "runId": record.run.id,
            "status": "available",
            "currentState": current_state,
        });
        self.upsert_business_projection(&snapshot::BusinessProjection {
            projection_type: SnapshotProjectionType::Artifact,
            id,
            organization_id: organization_id.clone(),
            run_id: Some(record.run.id.clone()),
            state,
        })?;
        Ok(())
    }

    /// Applies a safe lifecycle transition from the trusted node gateway.
    /// Parameters and arbitrary operation results cannot enter this record.
    pub fn update_command_projection(
        &mut self,
        update: &agentux_api::rpc::CommandProjectionUpdate,
    ) -> Result<Option<i64>> {
        use agentux_api::rpc::CommandLifecycleStatus as Status;

        if update.organization_id.trim().is_empty()
            || update.command_id.trim().is_empty()
            || update.method.trim().is_empty()
            || update.method.len() > 128
            || !update
                .method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(Error::Data(
                "command organization, ID, and a valid method are required".into(),
            ));
        }
        if update
            .operation_idempotency_key
            .as_deref()
            .is_some_and(|key| {
                update.method != "run.start"
                    || key.trim().is_empty()
                    || key.len() > 128
                    || !key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            })
        {
            return Err(Error::Data(
                "operation idempotency keys are only valid for run.start and must be safe IDs"
                    .into(),
            ));
        }

        let existing: Option<(String, String, Option<String>)> = self
            .tx
            .query_row(
                "SELECT current_state, organization_id, run_id
                 FROM snapshot_business_projections
                 WHERE projection_type = 'command' AND projection_id = ?1
                   AND organization_id = ?2 AND current_state IS NOT NULL",
                params![update.command_id, update.organization_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let mut effective_run_id = update.run_id.clone();
        if let Some((state, owner, old_run_id)) = existing {
            if owner != update.organization_id {
                return Err(Error::Data("command projection owner mismatch".into()));
            }
            let previous: serde_json::Value = from_json(&state)?;
            if previous.get("method").and_then(serde_json::Value::as_str)
                != Some(update.method.as_str())
            {
                return Err(Error::Data(
                    "command ID was reused for another method".into(),
                ));
            }
            let old_idempotency_key = previous
                .get("operationIdempotencyKey")
                .and_then(serde_json::Value::as_str);
            if old_idempotency_key != update.operation_idempotency_key.as_deref() {
                return Err(Error::Data(
                    "command operation idempotency key cannot change".into(),
                ));
            }
            let old_status = previous
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let safe_run_start_retry = update.method == "run.start"
                && update.status == Status::Executing
                && old_idempotency_key.is_some()
                && old_idempotency_key == update.operation_idempotency_key.as_deref()
                && matches!(old_status, "interrupted" | "completed");
            if old_run_id.is_some() && old_run_id != update.run_id {
                if update.run_id.is_none() && safe_run_start_retry {
                    effective_run_id = old_run_id.clone();
                } else {
                    return Err(Error::Data("command run association cannot change".into()));
                }
            }
            // Replaying a locally accepted decision must be idempotent. Preserve
            // its advanced state while run_decided retries the safe run.start.
            if update.status == Status::Confirmed
                && update.method == "run.start"
                && old_idempotency_key.is_some()
                && matches!(old_status, "executing" | "interrupted" | "completed")
            {
                return Ok(None);
            }
            // A redelivered request starts its local policy path again, but
            // must not reset or replay any already advanced durable state.
            if update.status == Status::Received {
                return Ok(None);
            }
            if old_status == update.status.as_str() {
                if update.status == Status::Executing {
                    if update.method == "run.start" && old_idempotency_key.is_some() {
                        return Ok(None);
                    }
                    return Err(Error::Data(
                        "command may already be executing; local reconciliation is required".into(),
                    ));
                }
                if previous.get("runId").and_then(serde_json::Value::as_str)
                    == update.run_id.as_deref()
                {
                    return Ok(None);
                }
            } else {
                let allowed = matches!(
                    (old_status, update.status),
                    (
                        "received",
                        Status::AwaitingConfirmation
                            | Status::Denied
                            | Status::Executing
                            | Status::Failed
                    ) | ("awaiting_confirmation", Status::Confirmed | Status::Denied)
                        | ("confirmed", Status::Executing | Status::Denied)
                        | (
                            "executing",
                            Status::Completed | Status::Failed | Status::Interrupted
                        )
                        | ("interrupted", Status::ReconciliationRequired)
                );
                let recoverable_run_start = matches!(old_status, "interrupted" | "completed")
                    && update.status == Status::Executing
                    && update.method == "run.start"
                    && old_idempotency_key.is_some();
                if !allowed && !recoverable_run_start {
                    return Err(Error::Data(format!(
                        "invalid command lifecycle transition: {old_status} -> {}; local reconciliation is required",
                        update.status.as_str()
                    )));
                }
            }
        } else if update.status != Status::Received {
            return Err(Error::Data(
                "a command lifecycle must begin in received state".into(),
            ));
        }

        let status = update.status.as_str();
        let mut state = serde_json::json!({
            "commandId": update.command_id,
            "organizationId": update.organization_id,
            "method": update.method,
            "status": status,
            "currentState": { "status": status },
        });
        if let Some(run_id) = &effective_run_id {
            state["runId"] = run_id.clone().into();
        }
        if let Some(key) = &update.operation_idempotency_key {
            state["operationIdempotencyKey"] = key.clone().into();
            state["currentState"]["operationIdempotencyKey"] = key.clone().into();
        }
        let projection = snapshot::BusinessProjection {
            projection_type: SnapshotProjectionType::Command,
            id: update.command_id.clone(),
            organization_id: update.organization_id.clone(),
            run_id: effective_run_id,
            state,
        };
        self.upsert_business_projection(&projection).map(Some)
    }

    /// A gateway process is starting: commands a previous one left
    /// `executing` cannot finish any more, and whether their effect happened
    /// is unknown, so each becomes `interrupted` (local reconciliation; a
    /// `run.start` with its operation key may still be recovered). Commands
    /// in any other state keep it: `received` was not decided yet, held ones
    /// stay held. Returns the interrupted command ids.
    pub fn interrupt_unfinished_commands(&mut self, organization_id: &str) -> Result<Vec<String>> {
        let rows: Vec<(String, Option<String>, String)> = {
            let mut stmt = self.tx.prepare(
                "SELECT projection_id, run_id, current_state FROM snapshot_business_projections
                 WHERE projection_type = 'command' AND organization_id = ?1
                   AND current_state IS NOT NULL
                   AND json_extract(current_state, '$.status') = 'executing'
                 ORDER BY projection_id",
            )?;
            let rows = stmt.query_map([organization_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut interrupted = Vec::with_capacity(rows.len());
        for (command_id, run_id, state) in rows {
            let state: serde_json::Value = from_json(&state)?;
            let text = |key: &str| {
                state
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            };
            self.update_command_projection(&agentux_api::rpc::CommandProjectionUpdate {
                organization_id: organization_id.into(),
                command_id: command_id.clone(),
                method: text("method").unwrap_or_default(),
                status: agentux_api::rpc::CommandLifecycleStatus::Interrupted,
                run_id,
                operation_idempotency_key: text("operationIdempotencyKey"),
            })?;
            interrupted.push(command_id);
        }
        Ok(interrupted)
    }

    /// Marks a projection removed without losing its organization, identity,
    /// run association, or sequence attribution. Wrong-owner and repeated
    /// removals are no-ops and cannot disclose another organization's row.
    pub fn remove_business_projection(
        &mut self,
        projection_type: SnapshotProjectionType,
        id: &str,
        organization_id: &str,
    ) -> Result<Option<i64>> {
        let kind = business_projection_type_name(projection_type);
        let existing: Option<(String, Option<String>, Option<i64>)> = self
            .tx
            .query_row(
                "SELECT organization_id, run_id, removed_sequence
                 FROM snapshot_business_projections
                 WHERE projection_type = ?1 AND projection_id = ?2
                   AND organization_id = ?3",
                params![kind, id, organization_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((owner, run_id, removed_sequence)) = existing else {
            return Ok(None);
        };
        if owner != organization_id || removed_sequence.is_some() {
            return Ok(None);
        }
        self.emit(
            run_id.as_deref(),
            EventBody::SnapshotProjectionChanged {
                projection_type,
                id: id.into(),
                removed: true,
            },
        )?;
        let sequence = self.events.last().expect("emit appends an event").seq;
        self.tx.execute(
            "UPDATE snapshot_business_projections
             SET current_state = NULL, updated_sequence = ?3, removed_sequence = ?3
             WHERE projection_type = ?1 AND projection_id = ?2 AND organization_id = ?4",
            params![kind, id, sequence, organization_id],
        )?;
        Ok(Some(sequence))
    }

    // ---- projects ----

    /// Registers the project at `path`, or returns the one already there.
    pub fn register_project(&mut self, name: &str, path: &str) -> Result<Project> {
        if let Some(project) = self
            .tx
            .query_row(
                "SELECT id, name, path, created_at FROM projects WHERE path = ?1",
                [path],
                project_from_row,
            )
            .optional()?
        {
            return Ok(project);
        }
        let project = Project {
            id: self.unused_id(Table::Projects)?,
            name: name.into(),
            path: path.into(),
            created_at: now_ms(),
        };
        self.tx.execute(
            "INSERT INTO projects (id, name, path, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![project.id, project.name, project.path, project.created_at],
        )?;
        self.emit(
            None,
            EventBody::Project {
                project: project.clone(),
            },
        )?;
        Ok(project)
    }

    pub fn project(&self, id: &str) -> Result<Option<Project>> {
        Ok(self
            .tx
            .query_row(
                "SELECT id, name, path, created_at FROM projects WHERE id = ?1",
                [id],
                project_from_row,
            )
            .optional()?)
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self
            .tx
            .prepare("SELECT id, name, path, created_at FROM projects ORDER BY created_at, id")?;
        let rows = stmt.query_map([], project_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- runs ----

    /// Inserts a new run. Its `id`, timestamps and `updated_at` are taken
    /// from `record` as given.
    pub fn insert_run(&mut self, record: &RunRecord) -> Result<()> {
        self.tx.execute(
            &format!(
                "INSERT INTO runs ({RUN_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, \
                 ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, \
                 ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33)"
            ),
            rusqlite::params_from_iter(run_params(record)?),
        )?;
        self.emit(
            Some(&record.run.id),
            EventBody::Run {
                run: record.run.clone(),
            },
        )?;
        self.settle_tasks(&record.run)?;
        self.sync_command_pull_request_artifact(record)
    }

    /// Returns the existing Command-owned run for a retry, or inserts it.
    /// The lookup and insert share this write transaction so concurrent
    /// retries cannot create two runs for the same organization/run pair.
    pub fn insert_command_run(&mut self, record: &RunRecord) -> Result<(RunRecord, bool)> {
        let origin = record.run.origin.as_ref().ok_or_else(|| {
            Error::Data("a Command-owned run requires an organization run origin".into())
        })?;
        if let Some(existing) = self.command_run(&origin.organization_id, &origin.command_run_id)? {
            let same_request = existing.run.project_id == record.run.project_id
                && existing.run.title == record.run.title
                && existing.run.prompt == record.run.prompt
                && existing.run.roles == record.run.roles
                && existing.run.models == record.run.models
                && existing.run.origin == record.run.origin;
            if !same_request {
                return Err(Error::Data(
                    "command run ID was reused with different run parameters".into(),
                ));
            }
            return Ok((existing, false));
        }
        self.insert_run(record)?;
        Ok((record.clone(), true))
    }

    /// Writes `record` back, bumping `updated_at`, and emits a run event.
    pub fn save_run(&mut self, record: &mut RunRecord) -> Result<()> {
        record.run.updated_at = now_ms();
        let changed = self.tx.execute(
            "UPDATE runs SET project_id = ?2, title = ?3, prompt = ?4, issue = ?5, \
             config_yaml = ?6, status = ?7, phase = ?8, step_index = ?9, steps = ?10, \
             roles = ?11, branch = ?12, worktree = ?13, loops = ?14, feedback = ?15, \
             checks = ?16, gate_attempt = ?17, gate_max_attempts = ?18, review_round = ?19, \
             review_max_rounds = ?20, budget_usd = ?21, activity = ?22, error = ?23, \
             pull_request = ?24, started_at = ?25, updated_at = ?26, finished_at = ?27, \
             sessions = ?28, cost_usd = ?29, base_commit = ?30, models = ?31, origin = ?32, \
             agent_isolation = ?33 WHERE id = ?1",
            rusqlite::params_from_iter(run_params(record)?),
        )?;
        if changed != 1 {
            return Err(Error::Data(format!("run {} does not exist", record.run.id)));
        }
        self.emit(
            Some(&record.run.id),
            EventBody::Run {
                run: record.run.clone(),
            },
        )?;
        self.settle_tasks(&record.run)?;
        self.sync_command_pull_request_artifact(record)
    }

    pub fn run(&self, id: &str) -> Result<Option<RunRecord>> {
        let mut stmt = self
            .tx
            .prepare(&format!("SELECT {RUN_COLUMNS} FROM runs WHERE id = ?1"))?;
        let mut rows = stmt.query([id])?;
        match rows.next()? {
            Some(row) => Ok(Some(run_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Finds a Command-owned run by its stable organization-scoped run ID.
    pub fn command_run(
        &self,
        organization_id: &str,
        command_run_id: &str,
    ) -> Result<Option<RunRecord>> {
        let mut stmt = self.tx.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM runs
             WHERE json_extract(origin, '$.organizationId') = ?1
               AND json_extract(origin, '$.commandRunId') = ?2
             ORDER BY started_at, id LIMIT 1"
        ))?;
        let mut rows = stmt.query(params![organization_id, command_run_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(run_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Runs, newest first, optionally only those of one project.
    pub fn runs(&self, project_id: Option<&str>) -> Result<Vec<RunRecord>> {
        let mut stmt = self.tx.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE ?1 IS NULL OR project_id = ?1 \
             ORDER BY started_at DESC, id"
        ))?;
        let mut rows = stmt.query([project_id])?;
        let mut runs = Vec::new();
        while let Some(row) = rows.next()? {
            runs.push(run_from_row(row)?);
        }
        Ok(runs)
    }

    /// Ids of runs that are not finished: what a restarted daemon resumes.
    pub fn active_run_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self.tx.prepare(
            "SELECT id FROM runs WHERE status IN ('running', 'waiting') ORDER BY started_at, id",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- step attempts ----

    pub fn start_attempt(
        &mut self,
        run_id: &str,
        step_index: usize,
        step: StepKind,
    ) -> Result<StepAttempt> {
        let started_at = now_ms();
        self.tx.execute(
            "INSERT INTO step_attempts (run_id, step_index, step, status, started_at)
             VALUES (?1, ?2, ?3, 'running', ?4)",
            params![run_id, step_index as i64, step.as_str(), started_at],
        )?;
        let attempt = StepAttempt {
            id: self.tx.last_insert_rowid(),
            run_id: run_id.into(),
            step_index,
            step,
            status: AttemptStatus::Running,
            output: None,
            started_at,
            finished_at: None,
        };
        self.emit(
            Some(run_id),
            EventBody::Attempt {
                attempt: attempt.clone(),
            },
        )?;
        Ok(attempt)
    }

    pub fn finish_attempt(
        &mut self,
        id: i64,
        status: AttemptStatus,
        output: Option<&str>,
    ) -> Result<StepAttempt> {
        self.tx.execute(
            "UPDATE step_attempts SET status = ?2, output = ?3, finished_at = ?4 WHERE id = ?1",
            params![id, status.as_str(), output, now_ms()],
        )?;
        let attempt = self
            .tx
            .query_row(
                &format!("SELECT {ATTEMPT_COLUMNS} FROM step_attempts WHERE id = ?1"),
                [id],
                attempt_from_row,
            )
            .optional()?
            .ok_or_else(|| Error::Data(format!("step attempt {id} does not exist")))?
            .map_err(Error::Data)?;
        self.emit(
            Some(&attempt.run_id.clone()),
            EventBody::Attempt {
                attempt: attempt.clone(),
            },
        )?;
        self.task_attempt_finished(&attempt)?;
        Ok(attempt)
    }

    /// Attempts of a run, oldest first.
    pub fn attempts(&self, run_id: &str) -> Result<Vec<StepAttempt>> {
        let mut stmt = self.tx.prepare(&format!(
            "SELECT {ATTEMPT_COLUMNS} FROM step_attempts WHERE run_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt.query_map([run_id], attempt_from_row)?;
        rows.map(|r| r?.map_err(Error::Data)).collect()
    }

    // ---- approval requests ----

    pub fn create_request(&mut self, new: NewRequest) -> Result<PermissionRequest> {
        let request = PermissionRequest {
            id: self.unused_id(Table::Requests)?,
            kind: new.kind,
            run_id: new.run_id,
            project_id: new.project_id,
            step_index: new.step_index,
            step: new.step,
            session_id: new.session_id,
            title: new.title,
            detail: new.detail,
            options: new.options,
            status: RequestStatus::Pending,
            answer: None,
            created_at: now_ms(),
            resolved_at: None,
        };
        self.tx.execute(
            &format!(
                "INSERT INTO requests ({REQUEST_COLUMNS}) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
            ),
            params![
                request.id,
                request.kind.as_str(),
                request.run_id,
                request.project_id,
                request.step_index as i64,
                request.step.as_str(),
                request.title,
                request.detail,
                request.status.as_str(),
                request.answer,
                request.created_at,
                request.resolved_at,
                request.session_id,
                to_json(&request.options)?,
            ],
        )?;
        self.emit(
            Some(&request.run_id.clone()),
            EventBody::Request {
                request: request.clone(),
            },
        )?;
        self.task_request_opened(&request)?;
        Ok(request)
    }

    /// Records the decision on a request and emits a request event.
    pub fn resolve_request(
        &mut self,
        id: &str,
        status: RequestStatus,
        answer: Option<&str>,
    ) -> Result<PermissionRequest> {
        self.tx.execute(
            "UPDATE requests SET status = ?2, answer = ?3, resolved_at = ?4 WHERE id = ?1",
            params![id, status.as_str(), answer, now_ms()],
        )?;
        let request = self
            .request(id)?
            .ok_or_else(|| Error::Data(format!("request {id} does not exist")))?;
        self.emit(
            Some(&request.run_id.clone()),
            EventBody::Request {
                request: request.clone(),
            },
        )?;
        self.task_request_resolved(&request)?;
        Ok(request)
    }

    pub fn request(&self, id: &str) -> Result<Option<PermissionRequest>> {
        self.tx
            .query_row(
                &format!("SELECT {REQUEST_COLUMNS} FROM requests WHERE id = ?1"),
                [id],
                request_from_row,
            )
            .optional()?
            .transpose()
            .map_err(Error::Data)
    }

    /// Requests, newest first, filtered by run and/or status.
    pub fn requests(
        &self,
        run_id: Option<&str>,
        status: Option<RequestStatus>,
    ) -> Result<Vec<PermissionRequest>> {
        let mut stmt = self.tx.prepare(&format!(
            "SELECT {REQUEST_COLUMNS} FROM requests
             WHERE (?1 IS NULL OR run_id = ?1) AND (?2 IS NULL OR status = ?2)
             ORDER BY created_at DESC, id"
        ))?;
        let rows = stmt.query_map(
            params![run_id, status.map(|s| s.as_str())],
            request_from_row,
        )?;
        rows.map(|r| r?.map_err(Error::Data)).collect()
    }

    // ---- harness limits ----

    /// The limits in force at `now`, by harness and model. Limits past
    /// their time are left for [`Tx::expire_limits`].
    pub fn limits(&self, now: i64) -> Result<Vec<HarnessLimit>> {
        let mut stmt = self
            .tx
            .prepare("SELECT body FROM harness_limits ORDER BY harness, model")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut limits = Vec::new();
        for body in rows {
            let limit: HarnessLimit = from_json(&body?)?;
            if limit.until.is_none_or(|until| until > now) {
                limits.push(limit);
            }
        }
        Ok(limits)
    }

    /// Records a limit (replacing one for the same harness and model) and
    /// emits the limits in force.
    pub fn set_limit(&mut self, limit: &HarnessLimit) -> Result<()> {
        self.tx.execute(
            "INSERT OR REPLACE INTO harness_limits (harness, model, body) VALUES (?1, ?2, ?3)",
            params![
                limit.harness,
                limit.model.as_deref().unwrap_or(""),
                to_json(limit)?
            ],
        )?;
        self.emit_limits(limit.at.max(now_ms()))
    }

    /// Removes the limits of `harness` (only `model`'s, when given); returns
    /// how many. Emits the limits in force when any went.
    pub fn clear_limits(&mut self, harness: &str, model: Option<&str>) -> Result<usize> {
        let removed = self.tx.execute(
            "DELETE FROM harness_limits WHERE harness = ?1 AND (?2 IS NULL OR model = ?2)",
            params![harness, model],
        )?;
        if removed > 0 {
            self.emit_limits(now_ms())?;
        }
        Ok(removed)
    }

    /// Removes the limits whose time passed at `now`; returns them.
    pub fn expire_limits(&mut self, now: i64) -> Result<Vec<HarnessLimit>> {
        let mut stmt = self.tx.prepare("SELECT body FROM harness_limits")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut expired = Vec::new();
        for body in rows {
            let limit: HarnessLimit = from_json(&body?)?;
            if limit.until.is_some_and(|until| until <= now) {
                expired.push(limit);
            }
        }
        drop(stmt);
        for limit in &expired {
            self.tx.execute(
                "DELETE FROM harness_limits WHERE harness = ?1 AND model = ?2",
                params![limit.harness, limit.model.as_deref().unwrap_or("")],
            )?;
        }
        if !expired.is_empty() {
            self.emit_limits(now)?;
        }
        Ok(expired)
    }

    fn emit_limits(&mut self, now: i64) -> Result<()> {
        let limits = self.limits(now)?;
        self.emit(None, EventBody::Limits { limits })
    }

    // ---- sessions ----

    /// Inserts a new session and emits a session event.
    pub fn insert_session(&mut self, session: &Session) -> Result<()> {
        self.tx.execute(
            &format!(
                "INSERT INTO sessions ({SESSION_COLUMNS}) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            ),
            rusqlite::params_from_iter(session_params(session)?),
        )?;
        self.emit(
            Some(&session.run_id),
            EventBody::Session {
                session: session.clone(),
            },
        )?;
        self.bind_task_session(session)
    }

    /// Writes `session` back, bumping `updated_at`, and emits a session
    /// event.
    pub fn save_session(&mut self, session: &mut Session) -> Result<()> {
        session.updated_at = now_ms();
        let changed = self.tx.execute(
            "UPDATE sessions SET run_id = ?2, project_id = ?3, role = ?4, harness = ?5, \
             model = ?6, state = ?7, cwd = ?8, usage = ?9, started_at = ?10, \
             updated_at = ?11, ended_at = ?12, vendor_session_id = ?13 WHERE id = ?1",
            rusqlite::params_from_iter(session_params(session)?),
        )?;
        if changed != 1 {
            return Err(Error::Data(format!(
                "session {} does not exist",
                session.id
            )));
        }
        self.emit(
            Some(&session.run_id),
            EventBody::Session {
                session: session.clone(),
            },
        )
    }

    pub fn session(&self, id: &str) -> Result<Option<Session>> {
        self.tx
            .query_row(
                &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
                [id],
                session_from_row,
            )
            .optional()?
            .transpose()
    }

    /// Sessions, oldest first, optionally only those of one run.
    pub fn sessions(&self, run_id: Option<&str>) -> Result<Vec<Session>> {
        let mut stmt = self.tx.prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE ?1 IS NULL OR run_id = ?1 \
             ORDER BY started_at, id"
        ))?;
        let rows = stmt.query_map([run_id], session_from_row)?;
        rows.map(|r| r?).collect()
    }
}

// ---- row mapping ----

fn session_params(session: &Session) -> Result<Vec<Box<dyn rusqlite::ToSql>>> {
    Ok(vec![
        Box::new(session.id.clone()),
        Box::new(session.run_id.clone()),
        Box::new(session.project_id.clone()),
        Box::new(session.role.clone()),
        Box::new(session.harness.clone()),
        Box::new(session.model.clone()),
        Box::new(session.state.as_str()),
        Box::new(session.cwd.clone()),
        Box::new(to_json(&session.usage)?),
        Box::new(session.started_at),
        Box::new(session.updated_at),
        Box::new(session.ended_at),
        Box::new(session.vendor_session_id.clone()),
    ])
}

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<Result<Session>> {
    let state: String = row.get(6)?;
    let usage: String = row.get(8)?;
    let Some(state) = SessionState::parse(&state) else {
        return Ok(Err(Error::Data(format!("bad session state {state:?}"))));
    };
    let usage: SessionUsage = match from_json(&usage) {
        Ok(usage) => usage,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(Session {
        id: row.get(0)?,
        run_id: row.get(1)?,
        project_id: row.get(2)?,
        role: row.get(3)?,
        harness: row.get(4)?,
        model: row.get(5)?,
        state,
        cwd: row.get(7)?,
        usage,
        started_at: row.get(9)?,
        updated_at: row.get(10)?,
        ended_at: row.get(11)?,
        vendor_session_id: row.get(12)?,
    }))
}

fn project_from_row(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        created_at: row.get(3)?,
    })
}

fn run_params(record: &RunRecord) -> Result<Vec<Box<dyn rusqlite::ToSql>>> {
    let run = &record.run;
    let loops: BTreeMap<String, u32> = record
        .loops
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();
    Ok(vec![
        Box::new(run.id.clone()),
        Box::new(run.project_id.clone()),
        Box::new(run.title.clone()),
        Box::new(run.prompt.clone()),
        Box::new(run.issue.map(|i| i as i64)),
        Box::new(record.config_yaml.clone()),
        Box::new(run.status.as_str()),
        Box::new(record.phase.as_str()),
        Box::new(run.step_index as i64),
        Box::new(to_json(&run.steps)?),
        Box::new(to_json(&run.roles)?),
        Box::new(run.branch.clone()),
        Box::new(run.worktree.clone()),
        Box::new(to_json(&loops)?),
        Box::new(record.feedback.clone()),
        Box::new(to_json(&run.checks)?),
        Box::new(run.gate_attempt),
        Box::new(run.gate_max_attempts),
        Box::new(run.review_round),
        Box::new(run.review_max_rounds),
        Box::new(run.budget_usd),
        Box::new(run.activity.clone()),
        Box::new(run.error.clone()),
        Box::new(run.pull_request.as_ref().map(to_json).transpose()?),
        Box::new(run.started_at),
        Box::new(run.updated_at),
        Box::new(run.finished_at),
        Box::new(to_json(&run.sessions)?),
        Box::new(run.cost_usd),
        Box::new(record.base_commit.clone()),
        Box::new(to_json(&run.models)?),
        Box::new(run.origin.as_ref().map(to_json).transpose()?),
        Box::new(run.agent_isolation.as_ref().map(to_json).transpose()?),
    ])
}

fn run_from_row(row: &Row<'_>) -> Result<RunRecord> {
    let text = |i: usize| -> Result<String> { Ok(row.get::<_, String>(i)?) };
    let status = text(6)?;
    let phase = text(7)?;
    let loops: BTreeMap<String, u32> = from_json(&text(13)?)?;
    let loops = loops
        .into_iter()
        .map(|(k, v)| {
            k.parse()
                .map(|k| (k, v))
                .map_err(|_| Error::Data(format!("bad loop counter key {k:?}")))
        })
        .collect::<Result<_>>()?;
    let pull_request: Option<String> = row.get(23)?;
    Ok(RunRecord {
        run: Run {
            id: row.get(0)?,
            project_id: row.get(1)?,
            title: row.get(2)?,
            prompt: row.get(3)?,
            issue: row.get::<_, Option<i64>>(4)?.map(|i| i as u64),
            branch: row.get(11)?,
            worktree: row.get(12)?,
            steps: from_json(&text(9)?)?,
            step_index: row.get::<_, i64>(8)? as usize,
            step: StepKind::Plan, // replaced below
            status: RunStatus::parse(&status)
                .ok_or_else(|| Error::Data(format!("bad run status {status:?}")))?,
            roles: from_json(&text(10)?)?,
            checks: from_json::<Vec<CheckResult>>(&text(15)?)?,
            gate_attempt: row.get(16)?,
            gate_max_attempts: row.get(17)?,
            review_round: row.get(18)?,
            review_max_rounds: row.get(19)?,
            budget_usd: row.get(20)?,
            activity: row.get(21)?,
            error: row.get(22)?,
            pull_request: pull_request
                .as_deref()
                .map(from_json::<PullRequest>)
                .transpose()?,
            started_at: row.get(24)?,
            updated_at: row.get(25)?,
            finished_at: row.get(26)?,
            sessions: from_json(&text(27)?)?,
            cost_usd: row.get(28)?,
            models: from_json(&text(30)?)?,
            origin: row
                .get::<_, Option<String>>(31)?
                .as_deref()
                .map(from_json)
                .transpose()?,
            agent_isolation: row
                .get::<_, Option<String>>(32)?
                .as_deref()
                .map(from_json)
                .transpose()?,
        },
        phase: Phase::parse(&phase).ok_or_else(|| Error::Data(format!("bad phase {phase:?}")))?,
        loops,
        feedback: row.get(14)?,
        config_yaml: row.get(5)?,
        base_commit: row.get(29)?,
    })
    .map(|mut record| {
        record.run.step = record
            .run
            .steps
            .get(record.run.step_index)
            .or(record.run.steps.last())
            .copied()
            .unwrap_or(StepKind::Plan);
        record
    })
}

fn attempt_from_row(row: &Row<'_>) -> rusqlite::Result<std::result::Result<StepAttempt, String>> {
    let step: String = row.get(3)?;
    let status: String = row.get(4)?;
    let (Some(step), Some(status)) = (StepKind::parse(&step), AttemptStatus::parse(&status)) else {
        return Ok(Err(format!("bad step attempt {step:?} / {status:?}")));
    };
    Ok(Ok(StepAttempt {
        id: row.get(0)?,
        run_id: row.get(1)?,
        step_index: row.get::<_, i64>(2)? as usize,
        step,
        status,
        output: row.get(5)?,
        started_at: row.get(6)?,
        finished_at: row.get(7)?,
    }))
}

fn request_from_row(
    row: &Row<'_>,
) -> rusqlite::Result<std::result::Result<PermissionRequest, String>> {
    let kind: String = row.get(1)?;
    let step: String = row.get(5)?;
    let status: String = row.get(8)?;
    let options: String = row.get(13)?;
    let (Some(kind), Some(step), Some(status), Ok(options)) = (
        RequestKind::parse(&kind),
        StepKind::parse(&step),
        RequestStatus::parse(&status),
        serde_json::from_str::<Vec<String>>(&options),
    ) else {
        return Ok(Err(format!("bad request {kind:?} / {step:?} / {status:?}")));
    };
    Ok(Ok(PermissionRequest {
        id: row.get(0)?,
        kind,
        run_id: row.get(2)?,
        project_id: row.get(3)?,
        session_id: row.get(12)?,
        step_index: row.get::<_, i64>(4)? as usize,
        step,
        title: row.get(6)?,
        detail: row.get(7)?,
        options,
        status,
        answer: row.get(9)?,
        created_at: row.get(10)?,
        resolved_at: row.get(11)?,
    }))
}

fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| Error::Data(e.to_string()))
}

fn from_json<T: DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|e| Error::Data(e.to_string()))
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Tables whose rows are keyed by a [`new_id`].
#[derive(Clone, Copy, Debug)]
pub enum Table {
    Projects,
    Runs,
    Requests,
    Sessions,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::Runs => "runs",
            Self::Requests => "requests",
            Self::Sessions => "sessions",
        }
    }
}

impl Tx<'_> {
    /// A [`new_id`] that no row of `table` uses yet. Ids are 32 bits so they
    /// stay short; past a few thousand rows a random one starts to collide,
    /// and an insert with it would fail on the primary key.
    pub fn unused_id(&self, table: Table) -> Result<String> {
        self.unused_id_from(table, new_id)
    }

    fn unused_id_from(
        &self,
        table: Table,
        mut candidate: impl FnMut() -> String,
    ) -> Result<String> {
        let sql = format!("SELECT 1 FROM {} WHERE id = ?1", table.name());
        loop {
            let id = candidate();
            let taken = self
                .tx
                .query_row(&sql, [&id], |_| Ok(()))
                .optional()?
                .is_some();
            if !taken {
                return Ok(id);
            }
        }
    }
}

/// A random 8-hex-digit id. Short enough to type (`aux approve 3f9a0c12`),
/// valid as a branch and directory name. Rows take theirs from
/// [`Tx::unused_id`], which skips ids already in use.
pub fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let hash = RandomState::new().hash_one((now_ms(), n, std::process::id()));
    format!("{:08x}", hash as u32)
}

#[cfg(test)]
mod tests;

/// The producer name of alerts derived from the harness inventory.
pub const HARNESS_MONITOR: &str = "harness-monitor";

/// The alert inventory after observing `harnesses`, starting from `current`.
///
/// Condition: a harness that is installed and reports it is signed out
/// (`signedIn: false`) cannot run work until someone signs in, so it opens
/// the active alert `harness-<id>-signed-out` (code `harness_signed_out`,
/// condition key `harness:<id>`). A harness whose sign-in cannot be told
/// opens nothing. Recovery: the harness reports it is signed in, or is no
/// longer installed or reported; the alert is then `resolved`. A recurrence
/// reopens the same alert. Alerts of other producers pass through unchanged.
pub fn harness_alerts(
    current: &[NodeAlertState],
    harnesses: &[HarnessInfo],
    observed_at: &str,
) -> Vec<NodeAlertState> {
    use agentux_api::NodeAlertStatus;
    let mut alerts: BTreeMap<String, NodeAlertState> = current
        .iter()
        .map(|alert| (alert.alert_id.clone(), alert.clone()))
        .collect();
    let signed_out: BTreeMap<String, &HarnessInfo> = harnesses
        .iter()
        .filter(|h| h.installed && h.signed_in == Some(false))
        .map(|h| (format!("harness-{}-signed-out", h.id), h))
        .collect();
    for (alert_id, harness) in &signed_out {
        let already_active = alerts
            .get(alert_id)
            .is_some_and(|alert| alert.status == NodeAlertStatus::Active);
        if already_active {
            continue;
        }
        alerts.insert(
            alert_id.clone(),
            NodeAlertState {
                alert_id: alert_id.clone(),
                producer: HARNESS_MONITOR.into(),
                code: "harness_signed_out".into(),
                condition_key: format!("harness:{}", harness.id),
                summary: format!(
                    "The {} harness is installed but signed out; sign in to {} to use it.",
                    harness.id, harness.command
                ),
                first_observed_at: observed_at.into(),
                last_observed_at: observed_at.into(),
                status: NodeAlertStatus::Active,
            },
        );
    }
    for alert in alerts.values_mut() {
        if alert.producer != HARNESS_MONITOR
            || alert.status != NodeAlertStatus::Active
            || signed_out.contains_key(&alert.alert_id)
        {
            continue;
        }
        let id = alert
            .condition_key
            .strip_prefix("harness:")
            .unwrap_or(&alert.condition_key);
        let still_installed = harnesses.iter().any(|h| h.id == id && h.installed);
        alert.status = NodeAlertStatus::Resolved;
        alert.last_observed_at = observed_at.into();
        alert.summary = if still_installed {
            format!("The {id} harness is signed in again.")
        } else {
            format!("The {id} harness is no longer installed.")
        };
    }
    alerts.into_values().collect()
}
