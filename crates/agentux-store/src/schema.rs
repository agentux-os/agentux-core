//! Schema migrations, tracked with `PRAGMA user_version`. Each entry runs
//! once, in its own transaction; never edit an entry that has shipped, append
//! a new one.

use rusqlite::Connection;

use crate::{Error, Result};

const MIGRATIONS: &[&str] = &[
    // 1: initial schema.
    "
    CREATE TABLE projects (
        id          TEXT PRIMARY KEY,
        name        TEXT NOT NULL,
        path        TEXT NOT NULL UNIQUE,
        created_at  INTEGER NOT NULL
    );

    CREATE TABLE runs (
        id                  TEXT PRIMARY KEY,
        project_id          TEXT NOT NULL REFERENCES projects(id),
        title               TEXT NOT NULL,
        prompt              TEXT,
        issue               INTEGER,
        config_yaml         TEXT,
        status              TEXT NOT NULL,
        phase               TEXT NOT NULL,
        step_index          INTEGER NOT NULL,
        steps               TEXT NOT NULL,
        roles               TEXT NOT NULL,
        branch              TEXT,
        worktree            TEXT,
        loops               TEXT NOT NULL,
        feedback            TEXT,
        checks              TEXT NOT NULL,
        gate_attempt        INTEGER NOT NULL,
        gate_max_attempts   INTEGER NOT NULL,
        review_round        INTEGER NOT NULL,
        review_max_rounds   INTEGER NOT NULL,
        budget_usd          REAL,
        activity            TEXT NOT NULL,
        error               TEXT,
        pull_request        TEXT,
        started_at          INTEGER NOT NULL,
        updated_at          INTEGER NOT NULL,
        finished_at         INTEGER
    );
    CREATE INDEX runs_by_status ON runs (status);
    CREATE INDEX runs_by_project ON runs (project_id);

    CREATE TABLE step_attempts (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        run_id       TEXT NOT NULL REFERENCES runs(id),
        step_index   INTEGER NOT NULL,
        step         TEXT NOT NULL,
        status       TEXT NOT NULL,
        output       TEXT,
        started_at   INTEGER NOT NULL,
        finished_at  INTEGER
    );
    CREATE INDEX step_attempts_by_run ON step_attempts (run_id);

    CREATE TABLE requests (
        id           TEXT PRIMARY KEY,
        kind         TEXT NOT NULL,
        run_id       TEXT NOT NULL REFERENCES runs(id),
        project_id   TEXT NOT NULL REFERENCES projects(id),
        step_index   INTEGER NOT NULL,
        step         TEXT NOT NULL,
        title        TEXT NOT NULL,
        detail       TEXT NOT NULL,
        status       TEXT NOT NULL,
        answer       TEXT,
        created_at   INTEGER NOT NULL,
        resolved_at  INTEGER
    );
    CREATE INDEX requests_by_run ON requests (run_id);
    CREATE INDEX requests_by_status ON requests (status);

    CREATE TABLE events (
        seq     INTEGER PRIMARY KEY AUTOINCREMENT,
        run_id  TEXT,
        at      INTEGER NOT NULL,
        body    TEXT NOT NULL
    );
    CREATE INDEX events_by_run ON events (run_id, seq);
    ",
    // 2: harness sessions, run cost and base commit, the session behind a
    // permission request.
    "
    ALTER TABLE runs ADD COLUMN sessions TEXT NOT NULL DEFAULT '{}';
    ALTER TABLE runs ADD COLUMN cost_usd REAL NOT NULL DEFAULT 0;
    ALTER TABLE runs ADD COLUMN base_commit TEXT;
    ALTER TABLE requests ADD COLUMN session_id TEXT;

    CREATE TABLE sessions (
        id              TEXT PRIMARY KEY,
        run_id          TEXT NOT NULL REFERENCES runs(id),
        project_id      TEXT NOT NULL REFERENCES projects(id),
        role            TEXT NOT NULL,
        harness         TEXT NOT NULL,
        model           TEXT,
        state           TEXT NOT NULL,
        cwd             TEXT NOT NULL,
        usage           TEXT NOT NULL,
        started_at      INTEGER NOT NULL,
        updated_at      INTEGER NOT NULL,
        ended_at        INTEGER
    );
    CREATE INDEX sessions_by_run ON sessions (run_id);
    ",
    // 3: suggested answers of `question` requests (agent bus `ask_human`).
    "
    ALTER TABLE requests ADD COLUMN options TEXT NOT NULL DEFAULT '[]';
    ",
    // 4: the harness's own id of a session (for its TUI, `terminals.open`).
    "
    ALTER TABLE sessions ADD COLUMN vendor_session_id TEXT;
    ",
    // 5: harness usage limits in force (a `HarnessLimit` as JSON); model ''
    // is the whole harness.
    "
    CREATE TABLE harness_limits (
        harness  TEXT NOT NULL,
        model    TEXT NOT NULL,
        body     TEXT NOT NULL,
        PRIMARY KEY (harness, model)
    );
    ",
    // 6: a run's per-role model overrides.
    "
    ALTER TABLE runs ADD COLUMN models TEXT NOT NULL DEFAULT '{}';
    ",
    // 7: the mission run a run belongs to (a `RunOrigin` as JSON), when
    // AgentUX Command started it.
    "
    ALTER TABLE runs ADD COLUMN origin TEXT;
    ",
    // 8: the isolation a run's agent sessions ran with (an `AgentIsolation`
    // as JSON).
    "
    ALTER TABLE runs ADD COLUMN agent_isolation TEXT;
    ",
    // 9: immutable, scoped checkpoint materializations. The gateway may only
    // serve these after all projection sources and its sequence barrier exist.
    "
    CREATE TABLE snapshot_materializations (
        organization_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        checkpoint_id TEXT NOT NULL,
        snapshot_id TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL,
        expires_at_ms INTEGER NOT NULL,
        body TEXT NOT NULL,
        PRIMARY KEY (organization_id, node_id, checkpoint_id)
    );
    CREATE INDEX snapshot_materializations_expiry ON snapshot_materializations (expires_at_ms);
    ",
    // 10: authoritative organization-scoped business projection sources.
    "
    CREATE TABLE snapshot_business_projections (
        projection_type  TEXT NOT NULL CHECK (projection_type IN ('artifact', 'task', 'command')),
        projection_id    TEXT NOT NULL,
        organization_id  TEXT NOT NULL,
        run_id           TEXT,
        current_state    TEXT,
        updated_sequence INTEGER NOT NULL,
        removed_sequence INTEGER,
        PRIMARY KEY (projection_type, projection_id),
        CHECK ((current_state IS NULL) = (removed_sequence IS NOT NULL))
    );
    CREATE INDEX snapshot_business_projections_by_org
        ON snapshot_business_projections (organization_id, projection_type, projection_id);
    ",
    // 11: allow projection IDs to be scoped independently by organization.
    // Version 10 may already exist in released databases, so rebuild instead
    // of editing its migration in place.
    "
    ALTER TABLE snapshot_business_projections RENAME TO snapshot_business_projections_v10;
    CREATE TABLE snapshot_business_projections (
        projection_type  TEXT NOT NULL CHECK (projection_type IN ('artifact', 'task', 'command')),
        projection_id    TEXT NOT NULL,
        organization_id  TEXT NOT NULL,
        run_id           TEXT,
        current_state    TEXT,
        updated_sequence INTEGER NOT NULL,
        removed_sequence INTEGER,
        PRIMARY KEY (organization_id, projection_type, projection_id),
        CHECK ((current_state IS NULL) = (removed_sequence IS NOT NULL))
    );
    INSERT INTO snapshot_business_projections (
        projection_type, projection_id, organization_id, run_id,
        current_state, updated_sequence, removed_sequence
    )
    SELECT projection_type, projection_id, organization_id, run_id,
           current_state, updated_sequence, removed_sequence
    FROM snapshot_business_projections_v10;
    DROP TABLE snapshot_business_projections_v10;
    CREATE INDEX snapshot_business_projections_by_org
        ON snapshot_business_projections (organization_id, projection_type, projection_id);
    ",
    // 12: durable local harness current state and sequence-bound removals.
    "
    CREATE TABLE snapshot_harnesses (
        harness_id       TEXT PRIMARY KEY,
        current_state    TEXT,
        updated_sequence INTEGER NOT NULL,
        removed_sequence INTEGER,
        CHECK ((current_state IS NULL) = (removed_sequence IS NOT NULL))
    );
    ",
    // 13: distinguish an observed empty inventory from one never captured.
    "
    CREATE TABLE snapshot_harness_inventory_state (
        singleton       INTEGER PRIMARY KEY CHECK (singleton = 1),
        updated_sequence INTEGER NOT NULL
    );
    ",
    // 14: immutable sequence binding for a captured node checkpoint.
    "
    CREATE TABLE snapshot_capture_bindings (
        organization_id       TEXT NOT NULL,
        node_id               TEXT NOT NULL,
        checkpoint_id         TEXT NOT NULL,
        snapshot_id           TEXT NOT NULL,
        captured_event_head   INTEGER NOT NULL,
        high_water_sequence   INTEGER NOT NULL,
        PRIMARY KEY (organization_id, node_id, checkpoint_id)
    );
    ",
    // 15: durable local node state and Core-owned alert lifecycle.
    "
    CREATE TABLE snapshot_node_state (
        singleton       INTEGER PRIMARY KEY CHECK (singleton = 1),
        node_id         TEXT NOT NULL,
        current_state   TEXT NOT NULL,
        updated_sequence INTEGER NOT NULL
    );

    CREATE TABLE snapshot_node_alerts (
        alert_id        TEXT PRIMARY KEY,
        current_state   TEXT,
        updated_sequence INTEGER NOT NULL,
        removed_sequence INTEGER,
        CHECK ((current_state IS NULL) = (removed_sequence IS NOT NULL))
    );

    CREATE TABLE snapshot_node_alert_inventory_state (
        singleton       INTEGER PRIMARY KEY CHECK (singleton = 1),
        updated_sequence INTEGER NOT NULL
    );
    ",
    // 16: generic artifact registry, immutable revisions and publication idempotency.
    "
    CREATE TABLE artifacts (
        organization_id TEXT NOT NULL,
        artifact_id     TEXT NOT NULL,
        run_id          TEXT NOT NULL REFERENCES runs(id),
        producer_id     TEXT NOT NULL,
        producer_key    TEXT NOT NULL,
        session_id      TEXT NOT NULL REFERENCES sessions(id),
        agent_id        TEXT NOT NULL,
        role_id         TEXT NOT NULL,
        name            TEXT NOT NULL,
        media_type      TEXT NOT NULL,
        current_revision TEXT,
        byte_length     INTEGER,
        created_sequence INTEGER NOT NULL,
        updated_sequence INTEGER NOT NULL,
        removed_sequence INTEGER,
        PRIMARY KEY (organization_id, artifact_id),
        CHECK ((current_revision IS NULL) = (removed_sequence IS NOT NULL))
    );
    CREATE UNIQUE INDEX active_artifact_producer_key
        ON artifacts (organization_id, run_id, producer_id, producer_key)
        WHERE removed_sequence IS NULL;
    CREATE INDEX artifacts_by_run
        ON artifacts (organization_id, run_id, artifact_id);

    CREATE TABLE artifact_revisions (
        organization_id TEXT NOT NULL,
        artifact_id     TEXT NOT NULL,
        revision        TEXT NOT NULL,
        media_type      TEXT NOT NULL,
        byte_length     INTEGER NOT NULL CHECK (byte_length BETWEEN 0 AND 26214400),
        created_at_ms   INTEGER NOT NULL,
        retain_until_ms INTEGER NOT NULL,
        PRIMARY KEY (organization_id, artifact_id, revision),
        FOREIGN KEY (organization_id, artifact_id)
            REFERENCES artifacts (organization_id, artifact_id)
    );
    CREATE INDEX artifact_revisions_retention
        ON artifact_revisions (retain_until_ms);

    CREATE TABLE artifact_publications (
        organization_id TEXT NOT NULL,
        run_id          TEXT NOT NULL,
        producer_id     TEXT NOT NULL,
        producer_key    TEXT NOT NULL,
        publication_id  TEXT NOT NULL,
        artifact_id     TEXT NOT NULL,
        revision        TEXT NOT NULL,
        sequence        INTEGER NOT NULL,
        byte_length     INTEGER NOT NULL,
        media_type      TEXT NOT NULL,
        name            TEXT NOT NULL,
        session_id      TEXT NOT NULL,
        agent_id        TEXT NOT NULL,
        role_id          TEXT NOT NULL,
        PRIMARY KEY (organization_id, run_id, producer_id, producer_key, publication_id),
        FOREIGN KEY (organization_id, artifact_id, revision)
            REFERENCES artifact_revisions (organization_id, artifact_id, revision)
    );

    CREATE TABLE artifact_sources (
        producer_id      TEXT PRIMARY KEY,
        manifest_generation TEXT NOT NULL,
        reconciled_sequence INTEGER,
        enabled          INTEGER NOT NULL CHECK (enabled IN (0, 1)),
        retired_sequence INTEGER
    );
    ",
    // Core-owned agent tasks (docs/task-activity.md): one logical task per
    // agent step and loop iteration of a Command-owned run. A retry keeps the
    // row and raises `attempt`; a loop back to the step starts a new
    // iteration, recorded explicitly when the run loops.
    "
    CREATE TABLE core_tasks (
        task_id         TEXT PRIMARY KEY,
        run_id          TEXT NOT NULL REFERENCES runs (id),
        step_index      INTEGER NOT NULL,
        iteration       INTEGER NOT NULL CHECK (iteration >= 1),
        step            TEXT NOT NULL,
        organization_id TEXT NOT NULL,
        mission_id      TEXT NOT NULL,
        command_run_id  TEXT NOT NULL,
        agent_id        TEXT NOT NULL,
        role_id         TEXT NOT NULL,
        attempt         INTEGER NOT NULL CHECK (attempt >= 1),
        session_id      TEXT,
        status          TEXT NOT NULL,
        attempt_row_id  INTEGER,
        revision        INTEGER NOT NULL,
        UNIQUE (run_id, step_index, iteration)
    );
    CREATE INDEX core_tasks_attempt ON core_tasks (attempt_row_id);

    CREATE TABLE core_task_iterations (
        run_id     TEXT NOT NULL REFERENCES runs (id),
        step_index INTEGER NOT NULL,
        iteration  INTEGER NOT NULL CHECK (iteration >= 1),
        PRIMARY KEY (run_id, step_index)
    );

    -- The first step attempt the task producer covers: agent work of runs
    -- already going when it was installed has no task identity.
    CREATE TABLE core_task_producer (
        id               INTEGER PRIMARY KEY CHECK (id = 1),
        first_attempt_id INTEGER NOT NULL
    );
    INSERT INTO core_task_producer (id, first_attempt_id)
        SELECT 1, COALESCE(MAX(id), 0) + 1 FROM step_attempts;
    ",
    // The daemon's startup check of the artifact content store: live
    // revisions whose bytes are missing or do not match their digest.
    "
    CREATE TABLE artifact_integrity (
        revision      TEXT PRIMARY KEY,
        problem       TEXT NOT NULL,
        checked_at_ms INTEGER NOT NULL
    );
    ",
];

/// The schema version this build writes.
pub const VERSION: usize = MIGRATIONS.len();

pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let current = usize::try_from(current).unwrap_or(usize::MAX);
    if current > VERSION {
        return Err(Error::Data(format!(
            "schema version {current} is newer than this agentuxd supports ({VERSION}); \
             upgrade agentuxd"
        )));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}
