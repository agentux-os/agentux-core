//! The AgentUX node gateway: reports this node to AgentUX Command over the
//! AgentUX Protocol (AUXP v1, `agentux-protocol`).
//!
//! This first, read-only phase sends what Command needs to see the node:
//! `node.hello`, a `node.heartbeat` every 30 seconds, the agent CLIs
//! (`harness.status`) when they change and every 5 minutes, usage limits
//! (`harness.limits_changed`), pending approvals (`approval.requested`),
//! run progress (`run.updated`, `run.completed`, `run.failed`) and the safe
//! tool-call lifecycle (`execution.activity`). It reads
//! everything from the local `agentuxd` through its API; it never exposes
//! the daemon's socket, its database or credentials. Commands from Command
//! come with the next phase, behind the node's own policy.
//!
//! Messages are POSTed to `<command>/v1/protocol/messages` with the node's
//! bearer token. Events get a sequence number that survives restarts
//! ([`State`]); the optional replay capability retains them until Command
//! acknowledges its contiguous durable cursor.
//!
//! Commands from Command come over a WebSocket the node opens
//! ([`channel`]); the node's [`policy`] runs, holds or refuses each, and
//! [`commands`] runs it against agentuxd.

pub mod certificate;
pub mod channel;
pub mod checkpoint;
pub mod commands;
pub mod policy;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, io};

use agentux_api::rpc::HarnessInfo;
use agentux_api::{
    Event, EventBody, HarnessLimit, NodeOperationalStatus, NodeState, PermissionRequest,
    RequestStatus, Run, RunOrigin, RunStatus, SessionEvent, SessionState, ToolStatus,
};
use auxp::activity::{ACTIVITY_SCHEMA_VERSION, Activity, ActivityKind};
use auxp::replay::{ReplayResult, ReplayStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use auxp::PROTOCOL_VERSION;
/// The instance id an enrollment token names (`auxe1_<instanceId>_<secret>`).
pub use auxp::enrollment::token_instance;
/// What this gateway can answer, for `node.hello`.
pub const CAPABILITIES: &[&str] = &[
    "harness.status",
    "harness.limits_changed",
    "run.updated",
    "approval.requested",
    "run.snapshot",
    "run.cancel",
    "run.start",
    "request.resolve",
    "bus.post",
    "harness.list",
    "harness.test",
    "limits.clear",
    "preferences.set",
    "execution.activity.v1",
    "node.event_replay.v1",
    "node.snapshot_checkpoint.v1",
    "artifact.lifecycle.v1",
    "organization.catalog.v1",
];
const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);
const HARNESSES_EVERY: Duration = Duration::from_secs(300);
/// Events kept while Command is unreachable; the oldest go first past this.
const OUTBOX_MAX: usize = 5_000;

/// How this node reaches Command: `~/.config/agentux/node.json`, written by
/// `aux node enroll`, readable by the user only (it holds the node token).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeConfig {
    /// `https://command.example.org` (plain http only to this machine).
    pub command_url: String,
    pub organization_id: String,
    pub node_id: String,
    /// The node's own, scoped credential at Command. Empty once the node
    /// proved Command takes its certificate alone (agentux ADR 0031): it
    /// then has no secret that works without its key.
    #[serde(default)]
    pub token: String,
    /// The Command server's instance id, pinned at enrollment: the node
    /// stops talking to a server that answers with another one, and refuses
    /// its commands. `None` for nodes set up with a static token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_instance_id: Option<String>,
    /// What this node trusts from Command (agentux-protocol ADR 0022): its
    /// CA certificates and command-signing keys. With it, the node offers
    /// `command.signatures.v1` and verifies every command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    /// The node's TLS client certificate and its key (agentux ADR 0031):
    /// with it, the node proves who it is in the handshake. Kept here, so
    /// that the key and its certificate are always replaced together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<NodeCertificate>,
    /// A renewal sent and not answered yet: its new key and request, written
    /// before they are sent, so a lost answer is asked for again with the
    /// same request (agentux-protocol ADR 0023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_certificate: Option<PendingCertificate>,
}

/// A node certificate and its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeCertificate {
    /// DER, base64url without padding.
    pub certificate: String,
    /// The key's PKCS#8, base64url without padding.
    pub key: String,
    /// RFC 3339.
    pub not_before: String,
    pub not_after: String,
}

/// A key and the certificate request for it, waiting for their certificate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingCertificate {
    /// PKCS#8, base64url without padding.
    pub key: String,
    /// The request, DER base64url: `certificateRequest`.
    pub request: String,
}

/// The trust material a node holds, and whether it is confirmed: checked
/// against the trust anchor of an `auxe2_` token, the provisioning file or
/// `aux node trust`. Unconfirmed, it came over the connection alone (trust
/// on first use).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trust {
    #[serde(flatten)]
    pub material: auxp::signature::TrustMaterial,
    #[serde(default)]
    pub confirmed: bool,
}

impl Trust {
    /// Confirms the material when `anchor` is its trust anchor.
    pub fn confirm(&mut self, anchor: &str) -> Result<(), String> {
        let own = self.material.anchor()?;
        if own != anchor.trim().to_ascii_lowercase() {
            return Err(format!(
                "the trust anchor {anchor} is not the one of the keys this node holds ({own})"
            ));
        }
        self.confirmed = true;
        Ok(())
    }
}

/// Joins the Command server at `url` with an enrollment token it issued:
/// first checks the server is the one the token names (so the token never
/// goes to another server), then trades it for this node's credential.
/// Returns the config to save, and whether an operator still has to approve
/// the node.
pub async fn enroll(
    url: &str,
    token: &str,
    node_name: Option<&str>,
    hostname: &str,
) -> Result<(NodeConfig, bool), String> {
    let url = url.trim().trim_end_matches('/').to_string();
    let probe = NodeConfig {
        command_url: url.clone(),
        organization_id: "-".into(),
        node_id: "-".into(),
        token: "-".into(),
        command_instance_id: None,
        trust: None,
        ..Default::default()
    };
    probe.validate()?;
    let wanted = token_instance(token).ok_or("this is not an AgentUX Command enrollment token")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("agentux-gateway/", env!("CARGO_PKG_VERSION")))
        .use_preconfigured_tls((*agentux_tls::client_config()?).clone())
        .build()
        .map_err(|e| e.to_string())?;
    let instance: auxp::enrollment::Instance = client
        .get(format!("{url}/v1/instance"))
        .send()
        .await
        .map_err(|e| format!("cannot reach Command at {url}: {e}"))?
        .json()
        .await
        .map_err(|e| format!("{url} is not an AgentUX Command server: {e}"))?;
    instance
        .check()
        .map_err(|e| format!("{url} is not an AgentUX Command server for this node: {e}"))?;
    let actual = instance.instance_id.as_str();
    if actual != wanted {
        return Err(format!(
            "{url} is Command server {actual}, but the token was issued by {wanted}: ask for a token from this server, or use that server's address"
        ));
    }
    // A key of its own, made here, and a request for its certificate
    // (agentux ADR 0031). A Command without a node CA ignores it.
    let pending = certificate::new_key()?;
    let response = client
        .post(format!("{url}/v1/enroll"))
        .json(&auxp::enrollment::Redemption {
            token: token.trim().to_string(),
            node_name: node_name.map(str::to_string),
            hostname: Some(hostname.to_string()),
            certificate_request: Some(pending.request.clone()),
        })
        .send()
        .await
        .map_err(|e| format!("cannot reach Command at {url}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let body: Value = response.json().await.unwrap_or_default();
        return Err(format!(
            "Command refused the token ({status}): {}",
            body["error"].as_str().unwrap_or("no reason given")
        ));
    }
    let enrolled: auxp::enrollment::Enrolled = response
        .json()
        .await
        .map_err(|e| format!("unexpected answer from Command: {e}"))?;
    enrolled
        .check()
        .map_err(|e| format!("unexpected answer from Command: {e}"))?;
    let trust = trust_from(&enrolled, token)?;
    if enrolled.instance_id != wanted {
        return Err("Command answered for another instance".into());
    }
    let mut config = NodeConfig {
        command_url: url,
        organization_id: enrolled.organization_id,
        node_id: enrolled.node_id,
        token: enrolled.node_secret,
        command_instance_id: Some(enrolled.instance_id),
        trust,
        ..Default::default()
    };
    // A certificate that does not check out is left: the node renews with
    // its credential once connected.
    config.certificate = enrolled
        .certificate
        .as_deref()
        .and_then(|issued| certificate::take(&config, &pending, issued).ok());
    config.validate()?;
    Ok((config, !enrolled.approved))
}

/// The keys an enrollment returned, checked against an `auxe2_` token's
/// trust anchor: anything else and the node trusts nothing. With an
/// `auxe1_` token they are kept unconfirmed.
fn trust_from(enrolled: &auxp::enrollment::Enrolled, token: &str) -> Result<Option<Trust>, String> {
    let token = token.trim();
    enrolled
        .check_trust(token)
        .map_err(|e| format!("refused Command's keys: {e}"))?;
    if enrolled.trust.is_empty() {
        return Ok(None);
    }
    enrolled
        .trust
        .check()
        .map_err(|e| format!("refused Command's keys: {e}"))?;
    Ok(Some(Trust {
        material: enrolled.trust.clone(),
        confirmed: auxp::enrollment::token_trust_anchor(token).is_some(),
    }))
}

/// The error a pinned node returns when it reached another Command server.
pub const INSTANCE_MISMATCH: &str = "Command instance mismatch";

impl NodeConfig {
    /// Checks the URL and names.
    pub fn validate(&self) -> Result<(), String> {
        let url = self.command_url.trim_end_matches('/');
        let local = ["http://localhost", "http://127.0.0.1", "http://[::1]"]
            .iter()
            .any(|prefix| {
                url == *prefix
                    || url.starts_with(&format!("{prefix}:"))
                    || url.starts_with(&format!("{prefix}/"))
            });
        if !url.starts_with("https://") && !local {
            return Err(format!(
                "Command must be reached over https (http only on this machine): {url}"
            ));
        }
        for (name, value) in [
            ("organization", &self.organization_id),
            ("node id", &self.node_id),
        ] {
            if value.trim().is_empty() {
                return Err(format!("the {name} is empty"));
            }
        }
        if self.token.trim().is_empty() && self.certificate.is_none() {
            return Err("the node has neither a credential nor a certificate".into());
        }
        Ok(())
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/v1/protocol/messages",
            self.command_url.trim_end_matches('/')
        )
    }
}

/// `$XDG_CONFIG_HOME/agentux/node.json`, else `~/.config/agentux/node.json`.
pub fn config_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("agentux").join("node.json"))
}

/// What `catalog.apply` made this organization's layer, as `node.hello`
/// reports it (protocol ADR 0021); none when no bundle of `organization_id`
/// is applied.
fn applied_catalog(organization_id: &str) -> Option<Value> {
    applied_catalog_at(&agentux_config::organization::file()?, organization_id)
}

fn applied_catalog_at(path: &Path, organization_id: &str) -> Option<Value> {
    let stored = agentux_config::organization::read(path)
        .inspect_err(|e| eprintln!("agentux-gateway: {e}"))
        .ok()??;
    (stored.organization_id == organization_id).then(|| {
        json!({
            "organizationId": stored.organization_id,
            "applyRevision": stored.apply_revision,
            "catalogVersion": stored.catalog_version,
            "sha256": stored.sha256,
        })
    })
}

/// `$XDG_STATE_HOME/agentux/gateway.json`, else `~/.local/state/...`.
pub fn state_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("agentux").join("gateway.json"))
}

pub fn load_config(path: &Path) -> Result<Option<NodeConfig>, String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let config: NodeConfig =
                serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            config
                .validate()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(Some(config))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Writes the config readable by the user only.
pub fn save_config(path: &Path, config: &NodeConfig) -> Result<(), String> {
    config.validate()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    // The node's credential: the enrollment token that bought it is spent,
    // so it must survive a power loss right after (#156).
    write_durably(path, text.as_bytes(), 0o600)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Changes `node.json` at `path` with `change`, from what is on disk: the
/// command connection (Command's keys) and the gateway (the certificate)
/// each change their own part, and neither undoes the other's. Returns the
/// config as saved.
pub fn update_config(
    path: &Path,
    change: impl FnOnce(&mut NodeConfig),
) -> Result<NodeConfig, String> {
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = load_config(path)?.ok_or_else(|| format!("{} is gone", path.display()))?;
    change(&mut config);
    save_config(path, &config)?;
    Ok(config)
}

/// Replaces `path` with `bytes` so that, after a crash or power loss, it is
/// either the old file or the whole new one, and the new one is on disk once
/// this returns: a temporary file beside it, synced, renamed over it, and the
/// directory synced. `mode` applies on Unix.
pub fn write_durably(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let temporary = path.with_file_name(name);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(&temporary)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// A node id from the host name: `node-<hostname>`.
pub fn default_node_id() -> String {
    let host = fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| env::var("HOSTNAME").ok())
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "agentux".into());
    let clean: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("node-{clean}")
}

/// What survives a restart: event cursors, identity context, and messages not
/// yet accepted by Command. Keeping the queue here makes delivery retries
/// reuse the same event IDs and payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub last_sequence: i64,
    #[serde(default)]
    pub last_local_event_sequence: i64,
    #[serde(default)]
    pub pending_outbox: VecDeque<Value>,
    #[serde(default)]
    pub accepted_capabilities: Vec<String>,
    #[serde(default)]
    pub acknowledged_sequence: i64,
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionContext>,
    #[serde(default)]
    pub run_origins: BTreeMap<String, RunOrigin>,
    /// Snapshot checkpoints being served, for their checkpoint ACKs.
    #[serde(default)]
    pub checkpoints: BTreeMap<String, checkpoint::Served>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContext {
    pub run_id: String,
    pub role_id: String,
    #[serde(default)]
    pub active_tool_kinds: BTreeMap<String, agentux_api::ToolKind>,
}

impl State {
    pub fn load(path: &Path) -> io::Result<State> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_vec(self).map_err(io::Error::other)?;
        write_durably(path, &text, 0o600)
    }
}

/// What `artifact.lifecycle.v1` must be accepted with before a node serves
/// `artifact.get` or sends artifact activities (Protocol ADR 0020).
pub const ARTIFACT_LIFECYCLE: [&str; 4] = [
    "artifact.lifecycle.v1",
    "execution.activity.v1",
    "node.event_replay.v1",
    "node.snapshot_checkpoint.v1",
];

/// The capabilities Command accepted on this node's connection, shared by
/// the event loop that negotiates them and the command loop that needs
/// them to dispatch optional extensions such as `artifact.get`.
#[derive(Debug, Clone, Default)]
pub struct Negotiated(std::sync::Arc<std::sync::RwLock<Vec<String>>>);

impl Negotiated {
    pub fn new(capabilities: Vec<String>) -> Self {
        Self(std::sync::Arc::new(std::sync::RwLock::new(capabilities)))
    }

    pub fn set(&self, capabilities: Vec<String>) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = capabilities;
    }

    pub fn get(&self) -> Vec<String> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Optional node metadata advertised to Command in `node.hello` and
/// `node.heartbeat` (ADR 0032 Phase 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeMetadata {
    /// `workstation` or `autonomous_container`.
    pub node_kind: Option<String>,
    /// Maximum concurrent active runs advertised in `capacity.maxActiveRuns`.
    pub max_active_runs: Option<usize>,
    /// Whether `agentuxd` runs with `--auto-approve-permissions`.
    pub auto_approve_permissions: Option<bool>,
    /// Whether `node.hello` advertises `intake.draft.v1` (false when node policy denies it).
    pub allow_intake_draft: bool,
}

impl Default for NodeMetadata {
    fn default() -> Self {
        Self {
            node_kind: None,
            max_active_runs: None,
            auto_approve_permissions: None,
            allow_intake_draft: true,
        }
    }
}

impl NodeMetadata {
    /// Reads `AGENTUX_NODE_KIND`, `AGENTUX_NODE_MAX_ACTIVE_RUNS`, and
    /// `AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS` when set.
    pub fn from_env() -> Result<Self, String> {
        let node_kind = env::var("AGENTUX_NODE_KIND")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let max_active_runs = env::var("AGENTUX_NODE_MAX_ACTIVE_RUNS")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|v| {
                v.parse::<usize>().map_err(|_| {
                    format!("AGENTUX_NODE_MAX_ACTIVE_RUNS must be an integer >= 1, got {v:?}")
                })
            })
            .transpose()?;
        let auto_approve_permissions = env::var("AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .map(|v| match v.as_str() {
                "1" | "true" => Ok(true),
                "0" | "false" => Ok(false),
                _ => Err(format!(
                    "AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS must be 0/1/true/false, got {v:?}"
                )),
            })
            .transpose()?;
        let metadata = Self {
            node_kind,
            max_active_runs,
            auto_approve_permissions,
            ..Default::default()
        };
        metadata.validate()?;
        Ok(metadata)
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(kind) = &self.node_kind
            && !matches!(kind.as_str(), "workstation" | "autonomous_container")
        {
            return Err(format!(
                "nodeKind must be workstation or autonomous_container, got {kind:?}"
            ));
        }
        if let Some(max) = self.max_active_runs
            && max < 1
        {
            return Err("capacity.maxActiveRuns must be >= 1".into());
        }
        Ok(())
    }
}

/// Builds AUXP messages for one node.
pub struct Messages {
    config: NodeConfig,
    metadata: NodeMetadata,
    negotiated: Option<Negotiated>,
    state: State,
    state_path: Option<PathBuf>,
    counter: u64,
}

fn rfc3339(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

fn now() -> String {
    jiff::Timestamp::now().to_string()
}

impl Messages {
    pub fn new(config: NodeConfig, state_path: Option<PathBuf>) -> Result<Self, String> {
        let state = state_path
            .as_deref()
            .map(State::load)
            .transpose()
            .map_err(|error| format!("cannot load gateway state: {error}"))?
            .unwrap_or_default();
        Ok(Self {
            config,
            metadata: NodeMetadata::default(),
            negotiated: None,
            state,
            state_path,
            counter: 0,
        })
    }

    /// Attaches optional node metadata (`nodeKind`, `maxActiveRuns`,
    /// `autoApprovePermissions`) advertised in hello and heartbeat messages.
    pub fn with_metadata(mut self, metadata: NodeMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    /// Keeps `negotiated` in step with the capabilities Command accepts.
    pub fn share_capabilities(&mut self, negotiated: Negotiated) {
        negotiated.set(self.state.accepted_capabilities.clone());
        self.negotiated = Some(negotiated);
    }

    pub fn last_sequence(&self) -> i64 {
        self.state.last_sequence
    }

    /// Prepare an immutable Core-owned binding after the serial gateway event
    /// loop has sequenced every local event through the captured head.
    pub fn snapshot_binding_candidate(
        &self,
        checkpoint_id: &str,
        snapshot_id: &str,
        local_event_head: i64,
    ) -> Result<agentux_api::rpc::SnapshotBinding, String> {
        if checkpoint_id.is_empty() || snapshot_id.is_empty() || local_event_head < 0 {
            return Err("snapshot binding identifiers and event head are invalid".into());
        }
        if self.state.last_local_event_sequence != local_event_head {
            return Err(format!(
                "snapshot capture head {local_event_head} is not caught up (gateway has {})",
                self.state.last_local_event_sequence
            ));
        }
        Ok(agentux_api::rpc::SnapshotBinding {
            organization_id: self.config.organization_id.clone(),
            node_id: self.config.node_id.clone(),
            checkpoint_id: checkpoint_id.into(),
            snapshot_id: snapshot_id.into(),
            captured_event_head: local_event_head,
            high_water_sequence: self.state.last_sequence,
        })
    }

    pub async fn materialize_and_bind_snapshot(
        &self,
        client: &mut agentux_api::Client,
        mut materialization: agentux_api::rpc::SnapshotMaterialization,
    ) -> Result<agentux_api::rpc::SnapshotBinding, String> {
        if let Some(existing) = client
            .snapshot_binding(
                &self.config.organization_id,
                &self.config.node_id,
                &materialization.checkpoint_id,
            )
            .await
            .map_err(|error| format!("cannot read snapshot sequence binding: {error}"))?
        {
            if existing.snapshot_id == materialization.snapshot_id
                && existing.captured_event_head == materialization.captured_event_head
            {
                return Ok(existing);
            }
            return Err("checkpoint id already has a different sequence binding".into());
        }
        let binding = self.snapshot_binding_candidate(
            &materialization.checkpoint_id,
            &materialization.snapshot_id,
            materialization.captured_event_head,
        )?;
        materialization.organization_id = binding.organization_id;
        materialization.node_id = binding.node_id;
        materialization.high_water_sequence = binding.high_water_sequence;
        client
            .materialize_snapshot(&materialization)
            .await
            .map_err(|error| format!("cannot persist snapshot materialization: {error}"))
    }

    fn base(&mut self, extra: Value) -> Map<String, Value> {
        self.counter += 1;
        let mut params = Map::new();
        params.insert("protocolVersion".into(), PROTOCOL_VERSION.into());
        params.insert(
            "organizationId".into(),
            self.config.organization_id.clone().into(),
        );
        params.insert("nodeId".into(), self.config.node_id.clone().into());
        params.insert(
            "messageId".into(),
            format!(
                "{}-{}-{}",
                self.config.node_id,
                jiff::Timestamp::now().as_millisecond(),
                self.counter
            )
            .into(),
        );
        params.insert("occurredAt".into(), now().into());
        if let Value::Object(extra) = extra {
            params.extend(extra);
        }
        params
    }

    fn request(&mut self, method: &str, extra: Value) -> Value {
        let params = self.base(extra);
        let id = params["messageId"].clone();
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    /// An event: the next sequence, kept across restarts.
    fn event(&mut self, method: &str, extra: Value) -> Value {
        self.state.last_sequence += 1;
        let sequence = self.state.last_sequence;
        let mut params = self.base(extra);
        params.insert("sequence".into(), sequence.into());
        params.insert(
            "eventId".into(),
            format!("{}-{sequence}", self.config.node_id).into(),
        );
        json!({ "jsonrpc": "2.0", "method": method, "params": params })
    }

    pub fn hello(&mut self, agentux_version: &str) -> Value {
        // Offered whether or not the node holds Command's keys yet: a node
        // without them receives them by `node.keys`, which needs it.
        let mut capabilities = CAPABILITIES.to_vec();
        capabilities.push(auxp::signature::CAPABILITY);
        // A node can hold a key and present a certificate (agentux ADR
        // 0031): Command accepts it when it has a node CA.
        capabilities.push(auxp::certificate::CAPABILITY);
        if self.metadata.allow_intake_draft {
            capabilities.push(auxp::intake::CAPABILITY);
        }
        let mut params = json!({
            "capabilities": capabilities,
            "agentuxVersion": agentux_version,
            "supportedProtocolVersions": [PROTOCOL_VERSION],
            "lastSequence": self.state.last_sequence,
        });
        if let Some(applied) = applied_catalog(&self.config.organization_id) {
            params["appliedCatalog"] = applied;
        }
        if let Some(kind) = &self.metadata.node_kind {
            params["nodeKind"] = json!(kind);
        }
        if let Some(auto_approve) = self.metadata.auto_approve_permissions {
            params["autoApprovePermissions"] = json!(auto_approve);
        }
        self.request("node.hello", params)
    }

    /// A `node.heartbeat` carrying the node's operational state (AUXP allows
    /// `ready`, `draining` and `error`).
    pub fn heartbeat(
        &mut self,
        status: NodeOperationalStatus,
        active_runs: usize,
        waiting: usize,
    ) -> Value {
        let mut capacity = json!({ "activeRuns": active_runs, "waitingForHuman": waiting });
        if let Some(max) = self.metadata.max_active_runs {
            capacity["maxActiveRuns"] = json!(max);
        }
        let params = self.base(json!({
            "status": status,
            "capacity": capacity,
        }));
        json!({ "jsonrpc": "2.0", "method": "node.heartbeat", "params": params })
    }

    pub fn harness_status(&mut self, harnesses: &[HarnessInfo]) -> Value {
        let harnesses: Vec<Value> = harnesses
            .iter()
            .map(|h| {
                json!({
                    "id": h.id,
                    "installed": h.installed,
                    "signedIn": h.signed_in,
                    "version": h.version,
                    "experimental": h.experimental,
                    "usage": h.usage,
                    "quota": h.quota.iter().map(|q| json!({
                        "label": q.label,
                        "usedPercent": q.used_percent,
                        "resetsAt": q.resets_at.map(rfc3339),
                    })).collect::<Vec<_>>(),
                    "limits": h.limits.iter().map(limit_json).collect::<Vec<_>>(),
                })
            })
            .collect();
        self.event("harness.status", json!({ "harnesses": harnesses }))
    }

    /// Any event, e.g. from the command connection.
    pub fn custom_event(&mut self, method: &str, payload: Value) -> Value {
        self.event(method, payload)
    }

    pub fn limits_changed(&mut self, limits: &[HarnessLimit]) -> Value {
        let limits: Vec<Value> = limits.iter().map(limit_json).collect();
        self.event("harness.limits_changed", json!({ "limits": limits }))
    }

    /// The AUXP event for one `agentuxd` event, if Command cares about it.
    pub fn from_event(&mut self, event: &Event) -> Option<Value> {
        match &event.body {
            EventBody::Run { run } => {
                if run.status.is_terminal() {
                    self.state.run_origins.remove(&run.id);
                    self.state
                        .sessions
                        .retain(|_, session| session.run_id != run.id);
                } else if let Some(origin) = &run.origin {
                    self.state
                        .run_origins
                        .insert(run.id.clone(), origin.clone());
                }
                let method = match run.status {
                    RunStatus::Done => "run.completed",
                    RunStatus::Failed => "run.failed",
                    _ => "run.updated",
                };
                Some(self.event(method, run_json(run)))
            }
            EventBody::Request { request } if request.status == RequestStatus::Pending => {
                Some(self.event("approval.requested", request_json(request)))
            }
            EventBody::Limits { limits } => Some(self.limits_changed(limits)),
            EventBody::HarnessStatus { harnesses } => Some(self.harness_status(harnesses)),
            EventBody::NodeStatusChanged { node } => {
                let message = self.event("node.status_changed", json!({ "node": node }));
                auxp::validate(&message).ok()?;
                Some(message)
            }
            EventBody::NodeAlertChanged { alert } => {
                let message = self.event("node.alert", json!({ "alert": alert }));
                auxp::validate(&message).ok()?;
                Some(message)
            }
            EventBody::Session { session } => {
                if session.state == SessionState::Ended {
                    self.state.sessions.remove(&session.id);
                } else {
                    // A session event comes with every state or usage change,
                    // also mid-call: keep the kinds of the calls in flight.
                    self.state
                        .sessions
                        .entry(session.id.clone())
                        .and_modify(|context| {
                            context.run_id.clone_from(&session.run_id);
                            context.role_id.clone_from(&session.role);
                        })
                        .or_insert_with(|| SessionContext {
                            run_id: session.run_id.clone(),
                            role_id: session.role.clone(),
                            active_tool_kinds: BTreeMap::new(),
                        });
                }
                None
            }
            EventBody::SessionEvent {
                session_id,
                event: session_event,
            } => self.activity_from_session_event(event.seq, session_id, session_event),
            EventBody::TaskChanged { task } => self.task_activity(task),
            EventBody::ArtifactAvailable { artifact } => self.artifact_activity(artifact, false),
            EventBody::ArtifactRemoved { artifact } => self.artifact_activity(artifact, true),
            _ => None,
        }
    }

    fn activity_from_session_event(
        &mut self,
        sequence: i64,
        session_id: &str,
        event: &SessionEvent,
    ) -> Option<Value> {
        if !self
            .state
            .accepted_capabilities
            .iter()
            .any(|capability| capability == "execution.activity.v1")
        {
            return None;
        }
        let run_id = {
            let context = self.state.sessions.get(session_id)?;
            context.run_id.clone()
        };
        let origin = self.state.run_origins.get(&run_id)?;
        let SessionEvent::ToolCall {
            tool_call_id,
            tool,
            status,
            ..
        } = event
        else {
            return None;
        };
        let context = self.state.sessions.get_mut(session_id)?;
        if let Some(tool) = tool {
            context
                .active_tool_kinds
                .insert(tool_call_id.clone(), *tool);
        }
        let status = status.as_ref()?;
        let tool_kind = context
            .active_tool_kinds
            .get(tool_call_id)
            .copied()
            .unwrap_or(agentux_api::ToolKind::Other);
        if matches!(status, ToolStatus::Ok | ToolStatus::Error) {
            context.active_tool_kinds.remove(tool_call_id);
        }
        let tool_name = tool_kind.as_str().to_string();
        let summary = match status {
            ToolStatus::Running => format!("Agent started a {tool_name} operation"),
            ToolStatus::Ok => format!("Agent completed a {tool_name} operation"),
            ToolStatus::Error => format!("Agent failed a {tool_name} operation"),
        };
        let kind = match status {
            ToolStatus::Running => ActivityKind::ToolStarted {
                tool_name: tool_name.clone(),
                summary: summary.clone(),
            },
            ToolStatus::Ok => ActivityKind::ToolCompleted {
                tool_name: tool_name.clone(),
                summary: summary.clone(),
            },
            ToolStatus::Error => ActivityKind::ToolFailed {
                tool_name: tool_name.clone(),
                summary: summary.clone(),
            },
        };
        let activity = Activity {
            schema_version: ACTIVITY_SCHEMA_VERSION.into(),
            activity_id: activity_id(&self.config.node_id, sequence),
            mission_id: origin.mission_id.clone(),
            run_id: origin.command_run_id.clone(),
            agent_id: session_id.to_string(),
            role_id: context.role_id.clone(),
            session_id: Some(session_id.to_string()),
            task_id: None,
            parent_task_id: None,
            attempt: None,
            causation_id: None,
            delegation_id: None,
            tool_call_id: Some(tool_call_id.clone()),
            kind,
        };
        if activity.validate().is_err() {
            return None;
        }
        let value = serde_json::to_value(activity).ok()?;
        Some(self.event("execution.activity", json!({ "activity": value })))
    }

    /// A Core-owned task change as `execution.activity` (docs/task-activity.md).
    /// Identity and actor come from Core's persisted task; the activity id
    /// is the one Core committed, so a replay sends the same one.
    fn task_activity(&mut self, task: &agentux_api::TaskActivity) -> Option<Value> {
        if !self
            .state
            .accepted_capabilities
            .iter()
            .any(|capability| capability == "execution.activity.v1")
            || task.organization_id != self.config.organization_id
        {
            return None;
        }
        let status = match task.status {
            agentux_api::TaskStatus::Pending => auxp::activity::TaskStatus::Pending,
            agentux_api::TaskStatus::Running => auxp::activity::TaskStatus::Running,
            agentux_api::TaskStatus::Blocked => auxp::activity::TaskStatus::Blocked,
            agentux_api::TaskStatus::Completed => auxp::activity::TaskStatus::Completed,
            agentux_api::TaskStatus::Failed => auxp::activity::TaskStatus::Failed,
            agentux_api::TaskStatus::Cancelled => auxp::activity::TaskStatus::Cancelled,
        };
        let summary = task.summary.clone();
        let kind = match task.change {
            agentux_api::TaskChange::Created => ActivityKind::TaskCreated {
                task_name: task.task_name.clone(),
                status,
                summary,
            },
            agentux_api::TaskChange::StatusChanged => {
                ActivityKind::TaskStatusChanged { status, summary }
            }
            agentux_api::TaskChange::Completed => ActivityKind::TaskCompleted { summary },
            agentux_api::TaskChange::Failed => ActivityKind::TaskFailed { summary },
        };
        let activity = Activity {
            schema_version: ACTIVITY_SCHEMA_VERSION.into(),
            activity_id: task.activity_id.clone(),
            mission_id: task.mission_id.clone(),
            run_id: task.run_id.clone(),
            agent_id: task.agent_id.clone(),
            role_id: task.role_id.clone(),
            session_id: task.session_id.clone(),
            task_id: Some(task.task_id.clone()),
            parent_task_id: None,
            attempt: Some(task.attempt),
            causation_id: None,
            delegation_id: None,
            tool_call_id: None,
            kind,
        };
        activity.validate().ok()?;
        let value = serde_json::to_value(activity).ok()?;
        Some(self.event("execution.activity", json!({ "activity": value })))
    }

    /// A Core artifact change as `artifact_available` or `artifact_removed`,
    /// only once Command accepted the whole artifact lifecycle (Protocol
    /// ADR 0020) and only for this enrollment's organization. The reference
    /// names the exact revision on this node, which `artifact.get` serves.
    fn artifact_activity(
        &mut self,
        artifact: &agentux_api::ArtifactActivity,
        removed: bool,
    ) -> Option<Value> {
        let negotiated = ARTIFACT_LIFECYCLE.iter().all(|capability| {
            self.state
                .accepted_capabilities
                .iter()
                .any(|accepted| accepted == capability)
        });
        if !negotiated || artifact.organization_id != self.config.organization_id {
            return None;
        }
        let summary = artifact.summary.clone();
        let kind = if removed {
            ActivityKind::ArtifactRemoved {
                summary,
                artifact_id: artifact.artifact_id.clone(),
            }
        } else {
            ActivityKind::ArtifactAvailable {
                summary,
                artifacts: vec![auxp::activity::ArtifactRef {
                    artifact_id: artifact.artifact_id.clone(),
                    media_type: artifact.media_type.clone(),
                    byte_length: artifact.byte_length,
                    sha256: artifact.revision.clone(),
                    uri: format!(
                        "artifact://{}/{}/{}",
                        self.config.node_id, artifact.artifact_id, artifact.revision
                    ),
                }],
            }
        };
        let activity = Activity {
            schema_version: ACTIVITY_SCHEMA_VERSION.into(),
            activity_id: artifact.activity_id.clone(),
            mission_id: artifact.mission_id.clone(),
            run_id: artifact.command_run_id.clone(),
            agent_id: artifact.agent_id.clone(),
            role_id: artifact.role_id.clone(),
            session_id: Some(artifact.session_id.clone()),
            task_id: None,
            parent_task_id: None,
            attempt: None,
            causation_id: None,
            delegation_id: None,
            tool_call_id: None,
            kind,
        };
        activity.validate().ok()?;
        let value = serde_json::to_value(activity).ok()?;
        let message = self.event("execution.activity", json!({ "activity": value }));
        let accepted: Vec<&str> = self
            .state
            .accepted_capabilities
            .iter()
            .map(String::as_str)
            .collect();
        auxp::validate_with_capabilities(&message, &accepted).ok()?;
        Some(message)
    }

    fn commit_local_event(&mut self, seq: i64, outbox: &Outbox) -> Result<(), String> {
        self.state.last_local_event_sequence = seq;
        self.state.pending_outbox = outbox.queue.clone();
        self.persist()
    }

    fn commit_outbox(&mut self, outbox: &Outbox) -> Result<(), String> {
        self.state.pending_outbox = outbox.queue.clone();
        self.persist()
    }

    fn accept_capabilities(&mut self, capabilities: Vec<String>) -> Result<(), String> {
        self.state.accepted_capabilities = capabilities
            .into_iter()
            .filter(|capability| {
                CAPABILITIES.contains(&capability.as_str())
                    || capability == auxp::certificate::CAPABILITY
            })
            .collect();
        if let Some(negotiated) = &self.negotiated {
            negotiated.set(self.state.accepted_capabilities.clone());
        }
        self.persist()
    }

    fn commit_acknowledgement(&mut self, through: i64, outbox: &Outbox) -> Result<(), String> {
        self.state.acknowledged_sequence = self.state.acknowledged_sequence.max(through);
        self.state.pending_outbox = outbox.queue.clone();
        self.persist()
    }

    fn replay_result(&self, after: i64, outbox: &mut Outbox) -> Result<ReplayResult, String> {
        let high_water = self.state.last_sequence;
        if after < 0 || after > high_water {
            return Err(format!("replay cursor {after} is outside 0..={high_water}"));
        }
        let queued_sequences: Vec<i64> = outbox
            .queue
            .iter()
            .filter_map(|message| message["params"]["sequence"].as_i64())
            .collect();
        let oldest_queued = queued_sequences.iter().copied().min();
        let oldest_available = self
            .state
            .acknowledged_sequence
            .saturating_add(1)
            .max(oldest_queued.unwrap_or(high_water.saturating_add(1)));
        let expired = after.saturating_add(1) < oldest_available;
        let replayed = if expired {
            0
        } else {
            outbox.replay_after(after).len() as i64
        };
        let result = ReplayResult {
            status: if expired {
                ReplayStatus::CursorExpired
            } else {
                ReplayStatus::Replay
            },
            node_id: self.config.node_id.clone(),
            requested_after_sequence: after,
            oldest_available_sequence: oldest_available,
            high_water_sequence: high_water,
            events_replayed: replayed,
            snapshot_required: expired,
        };
        result.validate()?;
        Ok(result)
    }

    fn persist(&self) -> Result<(), String> {
        if let Some(path) = &self.state_path {
            self.state
                .save(path)
                .map_err(|e| format!("cannot persist gateway state: {e}"))?;
        }
        Ok(())
    }

    fn snapshot_checkpoint_enabled(&self) -> bool {
        ["node.event_replay.v1", "node.snapshot_checkpoint.v1"]
            .iter()
            .all(|needed| self.state.accepted_capabilities.iter().any(|c| c == needed))
    }

    fn artifact_lifecycle_enabled(&self) -> bool {
        ARTIFACT_LIFECYCLE
            .iter()
            .all(|needed| self.state.accepted_capabilities.iter().any(|c| c == needed))
    }

    fn record_served_page(
        &mut self,
        checkpoint_id: &str,
        page: &Value,
        index: usize,
    ) -> Result<(), String> {
        checkpoint::record_served(
            &mut self.state.checkpoints,
            checkpoint_id,
            page,
            index,
            jiff::Timestamp::now().as_millisecond(),
        );
        self.persist()
    }

    fn replay_cursor(&self) -> i64 {
        self.state.last_local_event_sequence
    }

    fn replay_enabled(&self) -> bool {
        self.state
            .accepted_capabilities
            .iter()
            .any(|capability| capability == "node.event_replay.v1")
    }

    fn pending_outbox(&self) -> Outbox {
        Outbox {
            queue: self.state.pending_outbox.clone(),
            dropped: 0,
            sent_event_ids: HashSet::new(),
        }
    }
}

fn activity_id(node_id: &str, local_sequence: i64) -> String {
    let suffix = format!("-event-{local_sequence}");
    let prefix_limit = 128usize.saturating_sub(suffix.chars().count());
    let prefix = node_id.chars().take(prefix_limit).collect::<String>();
    format!("{prefix}{suffix}")
}

/// A captured limit in the shape of `harness.limits_changed`.
pub(crate) fn limit_value(limit: &Value) -> Value {
    serde_json::from_value::<HarnessLimit>(limit.clone())
        .map(|limit| limit_json(&limit))
        .unwrap_or_else(|_| limit.clone())
}

fn limit_json(l: &HarnessLimit) -> Value {
    json!({
        "harness": l.harness,
        "model": l.model,
        "kind": l.kind,
        "until": l.until.map(rfc3339),
        "untilKnown": l.until_known,
        "message": l.message,
    })
}

/// What Command sees of a run: its state, never the prompt's files or
/// transcripts. The prompt itself is the human's request, so it is included.
fn run_json(run: &Run) -> Value {
    let mut value = json!({
        "runId": run.id,
        "localProjectId": run.project_id,
        "title": run.title,
        "state": run.status,
        "step": run.step,
        "stepIndex": run.step_index,
        "steps": run.steps,
        "roles": run.roles,
        "models": run.models,
        "activity": run.activity,
        "costUsd": run.cost_usd,
        "budgetUsd": run.budget_usd,
        "branch": run.branch,
        "pullRequest": run.pull_request,
        "error": run.error,
        "startedAt": rfc3339(run.started_at),
        "finishedAt": run.finished_at.map(rfc3339),
    });
    // So Command can see runs whose agents ran unconfined (ADR 0023).
    if let Some(isolation) = &run.agent_isolation {
        value["agentIsolation"] = json!(isolation);
    }
    // A run Command started for a mission: correlated with Command's run,
    // so Office follows the work across both (ADR 0015).
    if let Some(origin) = &run.origin {
        value["missionId"] = json!(origin.mission_id);
        value["correlationId"] = json!(origin.command_run_id);
        if let Some(version) = &origin.definition_version {
            value["definitionVersion"] = json!(version);
        }
        value["origin"] = json!(origin);
    }
    value
}

fn request_json(request: &PermissionRequest) -> Value {
    json!({
        "runId": request.run_id,
        "requestId": request.id,
        "kind": request.kind,
        "title": request.title,
        "detail": request.detail.chars().take(4_000).collect::<String>(),
        "options": request.options,
        "step": request.step,
    })
}

/// Where messages go. [`Http`] in the daemon; tests plug in their own.
pub trait Sink {
    fn send(
        &self,
        message: &Value,
    ) -> impl std::future::Future<Output = Result<Option<Value>, String>> + Send;

    /// Presents `config`'s certificate, and sends its credential, from now
    /// on (after a renewal, or once the credential is deleted).
    fn reload(&self, _config: &NodeConfig) -> Result<(), String> {
        Ok(())
    }

    /// Sends `message` with the node's certificate and without its
    /// credential: whether Command accepted it.
    fn probe(
        &self,
        _message: &Value,
    ) -> impl std::future::Future<Output = Result<bool, String>> + Send {
        async { Ok(false) }
    }
}

/// POSTs to Command's `/v1/protocol/messages` with the node token.
pub struct Http {
    client: std::sync::RwLock<reqwest::Client>,
    url: String,
    /// Empty when the node has none (certificate only).
    token: std::sync::RwLock<String>,
    pinned: Option<String>,
}

impl Http {
    pub fn new(config: &NodeConfig) -> Result<Self, String> {
        Ok(Self {
            client: std::sync::RwLock::new(Self::client(config)?),
            url: config.endpoint(),
            token: std::sync::RwLock::new(config.token.clone()),
            pinned: config.command_instance_id.clone(),
        })
    }

    /// POSTs `message`, with the credential when `with_credential` and the
    /// node has one.
    async fn post(
        &self,
        message: &Value,
        with_credential: bool,
    ) -> Result<reqwest::Response, String> {
        let client = self
            .client
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let token = self.token.read().unwrap_or_else(|e| e.into_inner()).clone();
        let mut request = client.post(&self.url).json(message);
        if with_credential && !token.is_empty() {
            request = request.bearer_auth(token);
        }
        request
            .send()
            .await
            .map_err(|e| format!("cannot reach Command: {e}"))
    }

    /// A client presenting the node's certificate, when it has one.
    fn client(config: &NodeConfig) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("agentux-gateway/", env!("CARGO_PKG_VERSION")))
            .use_preconfigured_tls((*certificate::tls_config(config)?).clone())
            .build()
            .map_err(|e| e.to_string())
    }
}

impl Sink for Http {
    fn reload(&self, config: &NodeConfig) -> Result<(), String> {
        let client = Self::client(config)?;
        *self.client.write().unwrap_or_else(|e| e.into_inner()) = client;
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = config.token.clone();
        Ok(())
    }

    async fn probe(&self, message: &Value) -> Result<bool, String> {
        // Command must refuse the message with neither (it does not take
        // anything from anyone), and take it with the certificate alone.
        let anonymous = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("agentux-gateway/", env!("CARGO_PKG_VERSION")))
            .use_preconfigured_tls((*agentux_tls::client_config()?).clone())
            .build()
            .map_err(|e| e.to_string())?
            .post(&self.url)
            .json(message)
            .send()
            .await
            .map_err(|e| format!("cannot reach Command: {e}"))?;
        if anonymous.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(false);
        }
        Ok(self.post(message, false).await?.status().is_success())
    }

    async fn send(&self, message: &Value) -> Result<Option<Value>, String> {
        let response = self.post(message, true).await?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        // A pinned node checks every answer that names the server.
        if let Some(pinned) = &self.pinned {
            let answer: Value = serde_json::from_str(&body).unwrap_or_default();
            let named = answer["result"]["instanceId"]
                .as_str()
                .or_else(|| answer["instanceId"].as_str());
            if let Some(named) = named
                && named != pinned
            {
                return Err(format!(
                    "{INSTANCE_MISMATCH}: {} answers as {named}, this node enrolled with {pinned}",
                    self.url
                ));
            }
        }
        if status.is_success() {
            return Ok(serde_json::from_str(&body).ok());
        }
        Err(format!("Command answered {status}: {}", body.trim()))
    }
}

/// Messages waiting for Command, oldest first.
#[derive(Default)]
pub struct Outbox {
    queue: VecDeque<Value>,
    pub dropped: u64,
    sent_event_ids: HashSet<String>,
}

impl Outbox {
    pub fn push(&mut self, message: Value) {
        if self.queue.len() >= OUTBOX_MAX {
            self.queue.pop_front();
            self.dropped += 1;
        }
        self.queue.push_back(message);
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Sends in order until one fails. When replay is negotiated, sequenced
    /// events remain queued until Command acknowledges their durable cursor.
    pub async fn flush(
        &mut self,
        sink: &impl Sink,
        retain_events: bool,
    ) -> Result<(usize, Option<Vec<String>>), String> {
        let mut sent = 0;
        let mut accepted_capabilities = None;
        let mut index = 0;
        while index < self.queue.len() {
            let message = self.queue[index].clone();
            let event_id = message["params"]["eventId"].as_str();
            if retain_events && event_id.is_some_and(|id| self.sent_event_ids.contains(id)) {
                index += 1;
                continue;
            }
            let response = sink.send(&message).await?;
            if message["method"] == "node.hello" {
                accepted_capabilities = Some(
                    response
                        .as_ref()
                        .and_then(|value| value["result"]["acceptedCapabilities"].as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                );
            }
            if let Some(event_id) = event_id.filter(|_| retain_events) {
                self.sent_event_ids.insert(event_id.to_string());
                index += 1;
            } else {
                if let Some(event_id) = event_id {
                    self.sent_event_ids.remove(event_id);
                }
                self.queue.remove(index);
            }
            sent += 1;
        }
        Ok((sent, accepted_capabilities))
    }

    fn acknowledge_through(&mut self, through: i64) {
        let sent_event_ids = &mut self.sent_event_ids;
        self.queue.retain(|message| {
            let sequence = message["params"]["sequence"].as_i64();
            if sequence.is_some_and(|sequence| sequence <= through) {
                if let Some(event_id) = message["params"]["eventId"].as_str() {
                    sent_event_ids.remove(event_id);
                }
                false
            } else {
                true
            }
        });
    }

    fn replay_after(&mut self, after: i64) -> Vec<Value> {
        let mut replay = Vec::new();
        let sent_event_ids = &mut self.sent_event_ids;
        for message in &self.queue {
            let sequence = message["params"]["sequence"].as_i64().unwrap_or_default();
            if sequence > after {
                replay.push(message.clone());
                if let Some(event_id) = message["params"]["eventId"].as_str() {
                    sent_event_ids.remove(event_id);
                }
            }
        }
        replay.sort_by_key(|message| message["params"]["sequence"].as_i64().unwrap_or_default());
        replay
    }
}

/// Gets the node a certificate, or a new one, when Command accepted
/// `node.certificates.v1` and one is due (agentux ADR 0031): the new key
/// and request are written to `node.json` before they are sent, and sent
/// again until a certificate for them comes back; then the key and the
/// certificate replace the old ones together, and `sink` presents it.
async fn renew_if_due(
    config: &mut NodeConfig,
    path: &Path,
    sink: &impl Sink,
    messages: &Messages,
    log: &mut impl FnMut(&str),
) {
    if !messages
        .state
        .accepted_capabilities
        .iter()
        .any(|c| c == auxp::certificate::CAPABILITY)
    {
        return;
    }
    let due = config.pending_certificate.is_some()
        || config
            .certificate
            .as_ref()
            .is_none_or(|held| certificate::renewal_due(held, jiff_auxp::Timestamp::now()));
    if !due {
        return;
    }
    let pending = match config.pending_certificate.clone() {
        Some(pending) => pending,
        None => {
            let pending = match certificate::new_key() {
                Ok(pending) => pending,
                Err(e) => return log(&format!("cannot renew the node certificate: {e}")),
            };
            match update_config(path, |saved| {
                saved.pending_certificate = Some(pending.clone())
            }) {
                Ok(saved) => *config = saved,
                Err(e) => return log(&format!("cannot keep the new node key: {e}")),
            }
            pending
        }
    };
    let answer = match sink
        .send(&certificate::renew_message(config, &pending))
        .await
    {
        Ok(Some(answer)) => answer,
        Ok(None) => return,
        Err(e) => return log(&format!("cannot renew the node certificate: {e}")),
    };
    if let Some(issued) = answer["result"]["certificate"].as_str() {
        let held = match certificate::take(config, &pending, issued) {
            Ok(held) => held,
            Err(e) => return log(&format!("refused the renewed node certificate: {e}")),
        };
        let not_after = held.not_after.clone();
        match update_config(path, |saved| {
            saved.certificate = Some(held);
            saved.pending_certificate = None;
        }) {
            Ok(saved) => *config = saved,
            Err(e) => return log(&format!("cannot keep the node certificate: {e}")),
        }
        if let Err(e) = sink.reload(config) {
            log(&format!("cannot present the node certificate: {e}"));
        }
        log(&format!(
            "node certificate renewed, valid until {not_after}"
        ));
        return;
    }
    let reason = answer["error"]["data"]["reason"].as_str().unwrap_or("");
    log(&format!(
        "Command refused to renew the node certificate: {}",
        answer["error"]["message"].as_str().unwrap_or(reason)
    ));
    // A request Command can not use is not sent again.
    if reason == auxp::certificate::REASON_REQUEST_INVALID
        && let Ok(saved) = update_config(path, |saved| saved.pending_certificate = None)
    {
        *config = saved;
    }
}

/// How often a node with a certificate and a credential checks whether
/// Command takes the certificate alone.
const CREDENTIAL_PROBE_EVERY: Duration = Duration::from_secs(3600);

/// Deletes the node's credential once Command takes its certificate alone
/// (agentux ADR 0031): from then on, nothing that works without the node's
/// key is left on disk. A node behind a proxy that terminates TLS never
/// gets there and keeps its credential. Nodes with a static token (no
/// pinned Command) keep it.
async fn drop_credential_if_unneeded(
    config: &mut NodeConfig,
    path: &Path,
    sink: &impl Sink,
    messages: &mut Messages,
    last_probe: &mut Option<std::time::Instant>,
    log: &mut impl FnMut(&str),
) {
    if config.token.is_empty()
        || config.certificate.is_none()
        || config.pending_certificate.is_some()
        || config.command_instance_id.is_none()
        || last_probe.is_some_and(|at| at.elapsed() < CREDENTIAL_PROBE_EVERY)
    {
        return;
    }
    *last_probe = Some(std::time::Instant::now());
    let heartbeat = messages.heartbeat(NodeOperationalStatus::Ready, 0, 0);
    match sink.probe(&heartbeat).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            return log(&format!(
                "cannot check whether Command takes the certificate alone: {e}"
            ));
        }
    }
    match update_config(path, |saved| saved.token.clear()) {
        Ok(saved) => *config = saved,
        Err(e) => return log(&format!("cannot delete the node credential: {e}")),
    }
    if let Err(e) = sink.reload(config) {
        log(&format!("cannot stop sending the node credential: {e}"));
    }
    log("Command takes this node's certificate alone: its credential is deleted");
}

/// Runs the gateway until `agentuxd` goes away for good or `stop` fires.
/// Reconnects to `agentuxd` and retries Command with backoff.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    config: NodeConfig,
    socket: PathBuf,
    sink: impl Sink,
    state_path: Option<PathBuf>,
    agentux_version: &str,
    commands: Option<channel::CommandOptions>,
    log: impl FnMut(&str),
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    let metadata = NodeMetadata::from_env().unwrap_or_default();
    run_with_metadata(
        config,
        socket,
        sink,
        state_path,
        agentux_version,
        commands,
        metadata,
        log,
        stop,
    )
    .await
}

/// Shutdown draining behavior for [`run_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainOptions {
    /// When true, wait for active (non-terminal) runs to finish after entering
    /// `draining` state, up to `drain_timeout`, before returning.
    pub drain_until_idle: bool,
    /// Maximum duration to wait for active runs to finish during drain.
    pub drain_timeout: Duration,
}

impl Default for DrainOptions {
    fn default() -> Self {
        Self {
            drain_until_idle: false,
            drain_timeout: Duration::from_secs(90),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_with_metadata(
    config: NodeConfig,
    socket: PathBuf,
    sink: impl Sink,
    state_path: Option<PathBuf>,
    agentux_version: &str,
    commands: Option<channel::CommandOptions>,
    metadata: NodeMetadata,
    log: impl FnMut(&str),
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    run_with_options(
        config,
        socket,
        sink,
        state_path,
        agentux_version,
        commands,
        metadata,
        DrainOptions::default(),
        log,
        stop,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_with_options(
    config: NodeConfig,
    socket: PathBuf,
    sink: impl Sink,
    state_path: Option<PathBuf>,
    agentux_version: &str,
    commands: Option<channel::CommandOptions>,
    metadata: NodeMetadata,
    drain: DrainOptions,
    mut log: impl FnMut(&str),
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    metadata.validate()?;
    let mut metadata = metadata;
    if let Some(options) = commands.as_ref()
        && options.policy.decide(auxp::intake::METHOD) == policy::Decision::Deny
    {
        metadata.allow_intake_draft = false;
    }
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<channel::Out>();
    let negotiated = Negotiated::default();
    let draining = commands
        .as_ref()
        .map(|options| options.draining.clone())
        .unwrap_or_default();
    let config_path = commands
        .as_ref()
        .and_then(|options| options.config_path.clone());
    let command_task = commands.map(|mut options| {
        options.accepted = negotiated.clone();
        options.draining = draining.clone();
        tokio::spawn(channel::command_loop(
            config.clone(),
            socket.clone(),
            options,
            out_tx.clone(),
        ))
    });
    drop(out_tx);
    let result = run_loop(
        config,
        config_path,
        socket,
        sink,
        state_path,
        agentux_version,
        metadata,
        drain,
        draining,
        negotiated,
        &mut out_rx,
        &mut log,
        stop,
    )
    .await;
    if let Some(task) = command_task {
        task.abort();
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    config: NodeConfig,
    config_path: Option<PathBuf>,
    socket: PathBuf,
    sink: impl Sink,
    state_path: Option<PathBuf>,
    agentux_version: &str,
    metadata: NodeMetadata,
    drain: DrainOptions,
    draining: std::sync::Arc<std::sync::atomic::AtomicBool>,
    negotiated: Negotiated,
    out_rx: &mut tokio::sync::mpsc::UnboundedReceiver<channel::Out>,
    log: &mut impl FnMut(&str),
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    let mut identity = config.clone();
    let initial_capacity = match metadata.max_active_runs {
        Some(max) => json!({ "maxActiveRuns": max }),
        None => json!({}),
    };
    let mut messages = Messages::new(config, state_path)?.with_metadata(metadata);
    messages.share_capabilities(negotiated);
    let mut outbox = messages.pending_outbox();
    outbox.push(messages.hello(agentux_version));
    messages.commit_outbox(&outbox)?;
    if let Ok((_, Some(capabilities))) = outbox.flush(&sink, messages.replay_enabled()).await {
        messages.accept_capabilities(capabilities)?;
    }
    messages.commit_outbox(&outbox)?;
    let mut last_probe = None;
    if let Some(path) = &config_path {
        renew_if_due(&mut identity, path, &sink, &messages, log).await;
        drop_credential_if_unneeded(
            &mut identity,
            path,
            &sink,
            &mut messages,
            &mut last_probe,
            log,
        )
        .await;
    }
    tokio::pin!(stop);

    let mut heartbeat = tokio::time::interval(HEARTBEAT_EVERY);
    let mut harness_poll = tokio::time::interval(HARNESSES_EVERY);
    let mut retry = tokio::time::interval(Duration::from_secs(5));
    let mut reachable = true;

    loop {
        let mut client = match agentux_api::Client::connect(&socket).await {
            Ok(client) => client,
            Err(e) => {
                log(&format!(
                    "agentuxd is not reachable ({e}); trying again in 5 s"
                ));
                tokio::select! {
                    _ = &mut stop => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                    Some(out) = out_rx.recv() => {
                        handle_gateway_out(out, &mut messages, &mut outbox, log)?;
                        continue;
                    }
                }
            }
        };
        let mut events = match agentux_api::Client::connect(&socket).await {
            Ok(c) => c
                .subscribe(&agentux_api::rpc::Subscribe {
                    since: Some(messages.replay_cursor()),
                    ..Default::default()
                })
                .await
                .map_err(|e| e.to_string())?,
            Err(e) => return Err(format!("cannot subscribe to agentuxd: {e}")),
        };
        let mut node_state = NodeState {
            node_id: messages.config.node_id.clone(),
            status: NodeOperationalStatus::Ready,
            capacity: initial_capacity.clone(),
        };
        if let Err(error) = client.replace_node_state(&node_state).await {
            log(&format!("cannot persist node readiness: {error}"));
        }
        loop {
            tokio::select! {
                _ = &mut stop => {
                    draining.store(true, std::sync::atomic::Ordering::Release);
                    node_state.status = NodeOperationalStatus::Draining;
                    if let Err(error) = client.replace_node_state(&node_state).await {
                        log(&format!("cannot persist node shutdown state: {error}"));
                    }
                    let runs = client.list_runs().await.unwrap_or_default();
                    let mut active = runs.iter().filter(|r| !r.status.is_terminal()).count();
                    let mut waiting = runs.iter().filter(|r| r.status == RunStatus::Waiting).count();
                    outbox.push(messages.heartbeat(node_state.status, active, waiting));
                    let _ = messages.commit_outbox(&outbox);
                    let _ = outbox.flush(&sink, messages.replay_enabled()).await;
                    let _ = messages.commit_outbox(&outbox);

                    if drain.drain_until_idle && active > 0 {
                        log(&format!(
                            "draining until idle: waiting for {active} active run(s) (timeout {}s)",
                            drain.drain_timeout.as_secs()
                        ));
                        let deadline = tokio::time::Instant::now() + drain.drain_timeout;
                        let mut poll = tokio::time::interval(Duration::from_millis(500));
                        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        let mut last_hb = tokio::time::Instant::now();
                        while active > 0 {
                            if tokio::time::Instant::now() >= deadline {
                                log(&format!(
                                    "drain timeout reached after {}s with {active} active run(s) remaining",
                                    drain.drain_timeout.as_secs()
                                ));
                                break;
                            }
                            tokio::select! {
                                _ = tokio::time::sleep_until(deadline) => {
                                    log(&format!(
                                        "drain timeout reached after {}s with {active} active run(s) remaining",
                                        drain.drain_timeout.as_secs()
                                    ));
                                    break;
                                }
                                event = events.next() => match event {
                                    Ok(Some(event)) => {
                                        if let Some(message) = messages.from_event(&event) {
                                            outbox.push(message);
                                        }
                                        let _ = messages.commit_local_event(event.seq, &outbox);
                                    }
                                    Ok(None) | Err(_) => {
                                        log("agentuxd closed the event stream while draining");
                                        break;
                                    }
                                },
                                Some(out) = out_rx.recv() => match out {
                                    channel::Out::Snapshot { params, id, reply } => {
                                        let (response, stream_open) = serve_snapshot(
                                            &mut client,
                                            &mut events,
                                            &mut messages,
                                            &mut outbox,
                                            &params,
                                            &id,
                                        )
                                        .await;
                                        let _ = reply.send(response);
                                        if !stream_open {
                                            log("agentuxd closed the event stream while draining");
                                            break;
                                        }
                                    }
                                    out => {
                                        let _ = handle_gateway_out(out, &mut messages, &mut outbox, log);
                                    }
                                },
                                _ = poll.tick() => {
                                    if let Ok(runs) = client.list_runs().await {
                                        active = runs.iter().filter(|r| !r.status.is_terminal()).count();
                                        waiting = runs.iter().filter(|r| r.status == RunStatus::Waiting).count();
                                    }
                                    if active == 0 || last_hb.elapsed() >= Duration::from_secs(5) {
                                        outbox.push(messages.heartbeat(node_state.status, active, waiting));
                                        let _ = messages.commit_outbox(&outbox);
                                        last_hb = tokio::time::Instant::now();
                                    }
                                }
                            }
                            if !outbox.is_empty() {
                                let _ = outbox.flush(&sink, messages.replay_enabled()).await;
                                let _ = messages.commit_outbox(&outbox);
                            }
                        }
                    }

                    if let Ok(Ok(Some(event))) =
                        tokio::time::timeout(Duration::from_millis(250), events.next()).await
                    {
                        if let Some(message) = messages.from_event(&event) {
                            outbox.push(message);
                        }
                        let _ = messages.commit_local_event(event.seq, &outbox);
                    }
                    while let Ok(out) = out_rx.try_recv() {
                        if let channel::Out::Snapshot { .. } = out {
                            continue;
                        }
                        let _ = handle_gateway_out(out, &mut messages, &mut outbox, log);
                    }
                    let _ = messages.commit_outbox(&outbox);
                    let _ = outbox.flush(&sink, messages.replay_enabled()).await;
                    let _ = messages.commit_outbox(&outbox);
                    return Ok(());
                }
                _ = heartbeat.tick() => {
                    if let Some(path) = &config_path {
                        renew_if_due(&mut identity, path, &sink, &messages, log).await;
                        drop_credential_if_unneeded(&mut identity, path, &sink, &mut messages, &mut last_probe, log)
                            .await;
                    }
                    let runs = client.list_runs().await.unwrap_or_default();
                    let active = runs.iter().filter(|r| !r.status.is_terminal()).count();
                    let waiting = runs.iter().filter(|r| r.status == RunStatus::Waiting).count();
                    outbox.push(messages.heartbeat(node_state.status, active, waiting));
                    messages.commit_outbox(&outbox)?;
                }
                _ = harness_poll.tick() => {
                    if let Ok(harnesses) = client.harnesses().await
                        && let Err(error) = client.replace_harness_inventory(&harnesses).await {
                        log(&format!("cannot persist harness inventory: {error}"));
                    }
                }
                event = events.next() => match event {
                    Ok(Some(event)) => {
                        if let Some(message) = messages.from_event(&event) {
                            outbox.push(message);
                        }
                        messages.commit_local_event(event.seq, &outbox)?;
                        if matches!(event.body, EventBody::Limits { .. }) {
                            // Limits change what harness.list shows too.
                            harness_poll.reset_immediately();
                        }
                    }
                    Ok(None) | Err(_) => {
                        log("agentuxd closed the event stream; reconnecting");
                        break;
                    }
                },
                Some(out) = out_rx.recv() => match out {
                    channel::Out::Snapshot { params, id, reply } => {
                        let (response, stream_open) = serve_snapshot(
                            &mut client,
                            &mut events,
                            &mut messages,
                            &mut outbox,
                            &params,
                            &id,
                        )
                        .await;
                        let _ = reply.send(response);
                        if !stream_open {
                            log("agentuxd closed the event stream; reconnecting");
                            break;
                        }
                    }
                    out => handle_gateway_out(out, &mut messages, &mut outbox, log)?,
                },
                _ = retry.tick() => {}
            }
            if !outbox.is_empty() {
                match outbox.flush(&sink, messages.replay_enabled()).await {
                    Ok((_, accepted)) => {
                        if let Some(accepted) = accepted {
                            messages.accept_capabilities(accepted)?;
                        }
                        messages.commit_outbox(&outbox)?;
                        if !reachable {
                            reachable = true;
                            log("Command is reachable again");
                        }
                    }
                    Err(e) if e.starts_with(INSTANCE_MISMATCH) => {
                        messages.commit_outbox(&outbox)?;
                        log(&e);
                        return Err(e);
                    }
                    Err(e) if reachable => {
                        messages.commit_outbox(&outbox)?;
                        reachable = false;
                        log(&format!(
                            "{e}; keeping {} message(s) to send later",
                            outbox.len()
                        ));
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

/// Applies one local event in the serial event loop: what Command sees of
/// it is queued and the local cursor moves past it.
fn sequence_event(
    event: &Event,
    messages: &mut Messages,
    outbox: &mut Outbox,
) -> Result<(), String> {
    if let Some(message) = messages.from_event(event) {
        outbox.push(message);
    }
    messages.commit_local_event(event.seq, outbox)
}

/// Answers one `node.snapshot` page (Protocol ADR 0016). The first request
/// of a checkpoint captures Core's projections in one transaction, then
/// sequences every local event up to the captured head, so the capture and
/// `highWaterSequence` name the same boundary; the pages built from it are
/// pinned in Core's store before the first one goes out. Later requests,
/// also after a restart, serve the pinned pages. Returns the answer and
/// whether the event stream is still open.
async fn serve_snapshot(
    client: &mut agentux_api::Client,
    events: &mut agentux_api::Subscription,
    messages: &mut Messages,
    outbox: &mut Outbox,
    params: &Value,
    id: &Value,
) -> (Value, bool) {
    let checkpoint_id = params["checkpointId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if !messages.snapshot_checkpoint_enabled() {
        return (
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "node.snapshot_checkpoint.v1 was not negotiated" } }),
            true,
        );
    }
    let request = match checkpoint::Request::parse(params) {
        Ok(request) => request,
        Err(error) => {
            return (
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": error } }),
                true,
            );
        }
    };
    let mut stream_open = true;
    let pinned = match pinned_checkpoint(client, messages, &request).await {
        Ok(Some(pinned)) => Ok(pinned),
        Ok(None) if request.page_token.is_some() => Err(checkpoint::Failure::expired(
            "the checkpoint's pages are no longer pinned; start a new checkpoint",
        )),
        Ok(None) => {
            let (built, open) =
                capture_checkpoint(client, events, messages, outbox, &request).await;
            stream_open = open;
            built
        }
        Err(failure) => Err(failure),
    };
    let response = pinned.and_then(|pinned| {
        let (index, page) = pinned.page(&request)?;
        messages
            .record_served_page(&request.checkpoint_id, page, index)
            .map_err(checkpoint::Failure::unavailable)?;
        Ok(json!({ "jsonrpc": "2.0", "id": id, "result": page }))
    });
    (
        response.unwrap_or_else(|failure| failure.response(id, &checkpoint_id)),
        stream_open,
    )
}

/// The pages pinned for a checkpoint, if it was opened already.
async fn pinned_checkpoint(
    client: &mut agentux_api::Client,
    messages: &Messages,
    request: &checkpoint::Request,
) -> Result<Option<checkpoint::Pinned>, checkpoint::Failure> {
    let stored = client
        .snapshot_materialization(
            &messages.config.organization_id,
            &messages.config.node_id,
            &request.checkpoint_id,
        )
        .await
        .map_err(|error| {
            checkpoint::Failure::unavailable(format!("cannot read pinned pages: {error}"))
        })?;
    stored
        .map(|stored| {
            serde_json::from_value(stored.payload).map_err(|error| {
                checkpoint::Failure::unavailable(format!("pinned pages are unreadable: {error}"))
            })
        })
        .transpose()
}

async fn capture_checkpoint(
    client: &mut agentux_api::Client,
    events: &mut agentux_api::Subscription,
    messages: &mut Messages,
    outbox: &mut Outbox,
    request: &checkpoint::Request,
) -> (Result<checkpoint::Pinned, checkpoint::Failure>, bool) {
    let organization_id = messages.config.organization_id.clone();
    let node_id = messages.config.node_id.clone();
    let capture = match client
        .snapshot_source_capture(&organization_id, &node_id)
        .await
    {
        Ok(capture) => capture,
        Err(error) => {
            return (
                Err(checkpoint::Failure::unavailable(format!(
                    "cannot capture Core's projections: {error}"
                ))),
                true,
            );
        }
    };
    let Some(head) = capture.get("capturedEventHead").and_then(Value::as_i64) else {
        return (
            Err(checkpoint::Failure::unavailable(
                "the capture has no event head",
            )),
            true,
        );
    };
    // The barrier: every event up to the captured head gets its sequence
    // before the high-water mark is read.
    while messages.state.last_local_event_sequence < head {
        match tokio::time::timeout(Duration::from_secs(10), events.next()).await {
            Ok(Ok(Some(event))) => {
                if let Err(error) = sequence_event(&event, messages, outbox) {
                    return (Err(checkpoint::Failure::unavailable(error)), true);
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) => {
                return (
                    Err(checkpoint::Failure::unavailable(
                        "agentuxd closed the event stream",
                    )),
                    false,
                );
            }
            Err(_) => {
                return (
                    Err(checkpoint::Failure::unavailable(
                        "the event stream did not reach the captured head",
                    )),
                    true,
                );
            }
        }
    }
    let now = jiff::Timestamp::now().as_millisecond();
    let snapshot_id = format!("snapshot-{head}-{now}");
    let high_water = messages.last_sequence();
    let built = checkpoint::build(
        &capture,
        &checkpoint::Scope {
            organization_id: &organization_id,
            node_id: &node_id,
            checkpoint_id: &request.checkpoint_id,
            snapshot_id: &snapshot_id,
            requested_after: request.requested_after,
            high_water,
            page_size: request.page_size,
            artifact_lifecycle: messages.artifact_lifecycle_enabled(),
        },
    );
    let pinned = match built {
        Ok(pinned) => pinned,
        Err(failure) => return (Err(failure), true),
    };
    let payload = match serde_json::to_value(&pinned) {
        Ok(payload) => payload,
        Err(error) => {
            return (
                Err(checkpoint::Failure::unavailable(error.to_string())),
                true,
            );
        }
    };
    let materialization = agentux_api::rpc::SnapshotMaterialization {
        organization_id,
        node_id,
        checkpoint_id: request.checkpoint_id.clone(),
        snapshot_id,
        captured_event_head: head,
        created_at_ms: now,
        expires_at_ms: now + checkpoint::RETENTION_MS,
        high_water_sequence: high_water,
        payload,
    };
    match messages
        .materialize_and_bind_snapshot(client, materialization)
        .await
    {
        Ok(_) => (Ok(pinned), true),
        Err(error) => (Err(checkpoint::Failure::unavailable(error)), true),
    }
}

fn handle_gateway_out(
    out: channel::Out,
    messages: &mut Messages,
    outbox: &mut Outbox,
    log: &mut impl FnMut(&str),
) -> Result<(), String> {
    match out {
        channel::Out::Event {
            method,
            payload,
            completion_ack,
        } => {
            let result = {
                outbox.push(messages.custom_event(&method, payload));
                messages.commit_outbox(outbox)
            };
            if let Some((_, acknowledgement)) = completion_ack {
                let _ = acknowledgement.send(result.clone());
            }
            result?;
        }
        channel::Out::Log(line) => log(&line),
        channel::Out::Resume { after, id, reply } => {
            let response = if !messages.replay_enabled() {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "node.event_replay.v1 was not negotiated" } })
            } else {
                if (0..=messages.last_sequence()).contains(&after) {
                    outbox.acknowledge_through(after);
                    messages.commit_acknowledgement(after, outbox)?;
                }
                match messages
                    .replay_result(after, outbox)
                    .and_then(|result| serde_json::to_value(result).map_err(|e| e.to_string()))
                {
                    Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    Err(error) => {
                        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": error } })
                    }
                }
            };
            let _ = reply.send(response);
        }
        channel::Out::Snapshot { params, id, reply } => {
            // Without agentuxd there is no capture to serve.
            let checkpoint_id = params["checkpointId"].as_str().unwrap_or_default();
            let _ = reply.send(
                checkpoint::Failure::unavailable("agentuxd is not reachable")
                    .response(&id, checkpoint_id),
            );
        }
        channel::Out::Acknowledge {
            through,
            checkpoint_id: Some(checkpoint_id),
            id,
            reply,
        } => {
            let response = if !messages.snapshot_checkpoint_enabled() {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "node.snapshot_checkpoint.v1 was not negotiated" } })
            } else {
                match checkpoint::check_ack(
                    &messages.state.checkpoints,
                    &checkpoint_id,
                    through,
                    messages.state.acknowledged_sequence,
                ) {
                    Ok(()) => {
                        outbox.acknowledge_through(through);
                        messages.state.checkpoints.remove(&checkpoint_id);
                        messages.commit_acknowledgement(through, outbox)?;
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "throughSequence": through, "checkpointId": checkpoint_id } })
                    }
                    Err(failure) => failure.response(&id, &checkpoint_id),
                }
            };
            let _ = reply.send(response);
        }
        channel::Out::Acknowledge {
            through, id, reply, ..
        } => {
            let response = if !messages.replay_enabled() {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "node.event_replay.v1 was not negotiated" } })
            } else if through > messages.last_sequence() {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": "acknowledgement exceeds the highest emitted sequence" } })
            } else {
                outbox.acknowledge_through(through);
                messages.commit_acknowledgement(through, outbox)?;
                json!({ "jsonrpc": "2.0", "id": id, "result": { "throughSequence": through } })
            };
            let _ = reply.send(response);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeats_carry_an_auxp_operational_state() {
        let mut messages = Messages::new(config(), None).unwrap();
        for (status, wire) in [
            (NodeOperationalStatus::Ready, "ready"),
            (NodeOperationalStatus::Draining, "draining"),
            (NodeOperationalStatus::Error, "error"),
        ] {
            let heartbeat = messages.heartbeat(status, 2, 1);
            assert_eq!(heartbeat["params"]["status"], wire);
            auxp::validate(&heartbeat).unwrap();
        }
    }

    #[test]
    fn metadata_populates_hello_and_heartbeat_and_validates() {
        let metadata = NodeMetadata {
            node_kind: Some("autonomous_container".into()),
            max_active_runs: Some(2),
            auto_approve_permissions: Some(false),
            ..Default::default()
        };
        metadata.validate().unwrap();

        let mut messages = Messages::new(config(), None)
            .unwrap()
            .with_metadata(metadata);
        let hello = messages.hello("0.5.6");
        assert_eq!(hello["params"]["nodeKind"], "autonomous_container");
        assert_eq!(hello["params"]["autoApprovePermissions"], false);

        let hb = messages.heartbeat(NodeOperationalStatus::Ready, 1, 0);
        assert_eq!(hb["params"]["capacity"]["maxActiveRuns"], 2);
        assert_eq!(hb["params"]["capacity"]["activeRuns"], 1);
        auxp::validate(&hb).unwrap();

        let plain = Messages::new(config(), None).unwrap().hello("0.5.6");
        assert!(plain["params"].get("nodeKind").is_none());
        assert!(plain["params"].get("autoApprovePermissions").is_none());

        assert!(
            NodeMetadata {
                node_kind: Some("invalid".into()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            NodeMetadata {
                max_active_runs: Some(0),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn snapshot_checkpoints_and_the_artifact_lifecycle_are_advertised_together() {
        assert!(CAPABILITIES.contains(&"node.snapshot_checkpoint.v1"));
        assert!(CAPABILITIES.contains(&"artifact.lifecycle.v1"));
        for needed in ARTIFACT_LIFECYCLE {
            assert!(CAPABILITIES.contains(&needed), "{needed}");
        }
    }

    #[test]
    fn durable_harness_inventory_events_relay_as_harness_status() {
        let mut messages = Messages::new(config(), None).unwrap();
        let event = Event {
            seq: 1,
            at: 1,
            run_id: None,
            body: EventBody::HarnessStatus {
                harnesses: vec![HarnessInfo {
                    id: "codex".into(),
                    command: "codex".into(),
                    installed: true,
                    signed_in: Some(true),
                    experimental: false,
                    limits: vec![],
                    version: Some("1.2.3".into()),
                    usage: Default::default(),
                    quota: vec![],
                }],
            },
        };
        let message = messages.from_event(&event).unwrap();
        assert_eq!(message["method"], "harness.status");
        assert_eq!(message["params"]["sequence"], 1);
        assert_eq!(message["params"]["harnesses"][0]["id"], "codex");
    }

    #[test]
    fn hello_reports_the_applied_catalog_of_this_organization_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("organization-catalog.json");
        assert_eq!(applied_catalog_at(&path, "org-demo"), None);
        agentux_config::organization::write(
            &path,
            &agentux_config::organization::Stored {
                organization_id: "org-demo".into(),
                apply_revision: 7,
                catalog_version: 4,
                sha256: "a".repeat(64),
                content: "{}".into(),
            },
        )
        .unwrap();
        let applied = applied_catalog_at(&path, "org-demo").unwrap();
        assert_eq!(
            applied,
            json!({"organizationId": "org-demo", "applyRevision": 7, "catalogVersion": 4,
                "sha256": "a".repeat(64)})
        );
        assert_eq!(applied_catalog_at(&path, "another-org"), None);
        let mut messages = Messages::new(config(), None).unwrap();
        let mut hello = messages.hello("0.0.0");
        hello["params"]["appliedCatalog"] = applied;
        auxp::validate(&hello).unwrap();
        assert!(CAPABILITIES.contains(&"organization.catalog.v1"));
    }

    #[test]
    fn command_completion_acknowledges_only_after_durable_outbox_commit() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("gateway-state.json");
        let mut messages = Messages::new(config(), Some(state_path.clone())).unwrap();
        let mut outbox = Outbox::default();
        let (acknowledge, mut acknowledged) = tokio::sync::oneshot::channel();

        handle_gateway_out(
            channel::Out::Event {
                method: "command.completed".into(),
                payload: json!({"commandId": "c1", "ok": true}),
                completion_ack: Some(("c1".into(), acknowledge)),
            },
            &mut messages,
            &mut outbox,
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(acknowledged.try_recv().unwrap(), Ok(()));
        let restored = Messages::new(config(), Some(state_path)).unwrap();
        assert_eq!(restored.state.pending_outbox.len(), 1);
        assert_eq!(
            restored.state.pending_outbox[0]["method"],
            "command.completed"
        );
    }

    #[test]
    fn command_completion_is_not_acknowledged_when_outbox_commit_fails() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_directory = dir.path().join("file");
        std::fs::write(&not_a_directory, "x").unwrap();
        let mut messages = Messages::new(config(), None).unwrap();
        messages.state_path = Some(not_a_directory.join("state.json"));
        let mut outbox = Outbox::default();
        let (acknowledge, mut acknowledged) = tokio::sync::oneshot::channel();

        assert!(
            handle_gateway_out(
                channel::Out::Event {
                    method: "command.completed".into(),
                    payload: json!({"commandId": "c1", "ok": true}),
                    completion_ack: Some(("c1".into(), acknowledge)),
                },
                &mut messages,
                &mut outbox,
                &mut |_| {},
            )
            .is_err()
        );
        assert!(acknowledged.try_recv().unwrap().is_err());
    }

    #[test]
    fn snapshot_binding_candidate_requires_the_local_event_stream_to_reach_the_capture_head() {
        let mut messages = Messages::new(config(), None).unwrap();
        assert!(
            messages
                .snapshot_binding_candidate("cp", "snap", 3)
                .is_err()
        );
        for seq in 1..=3 {
            let outbox = messages.pending_outbox();
            messages.commit_local_event(seq, &outbox).unwrap();
        }
        let binding = messages
            .snapshot_binding_candidate("cp", "snap", 3)
            .unwrap();
        assert_eq!(binding.high_water_sequence, 0);
        assert_eq!(
            messages
                .snapshot_binding_candidate("cp", "snap", 3)
                .unwrap(),
            binding
        );
        assert!(messages.snapshot_binding_candidate("", "snap", 3).is_err());
        let after = messages.custom_event("run.updated", json!({"runId":"r1"}));
        assert_eq!(after["params"]["sequence"], 1);
        let later = messages
            .snapshot_binding_candidate("cp", "snap", 3)
            .unwrap();
        assert_ne!(later.high_water_sequence, binding.high_water_sequence);
    }

    #[test]
    fn enrollment_keeps_commands_keys_only_when_they_match_the_token() {
        use auxp::signature::{Ed25519Signer, TrustMaterial};
        let key = Ed25519Signer::from_seed("k", &[7; 32]).unwrap();
        let material = TrustMaterial {
            ca_certificates: vec![],
            command_keys: vec![key.public_key()],
        };
        let anchor = material.anchor().unwrap();
        let instance = "cmd-0123456789abcdef";
        let secret = "a".repeat(64);
        let enrolled = |trust: TrustMaterial| auxp::enrollment::Enrolled {
            instance_id: instance.into(),
            organization_id: "org".into(),
            node_id: "node-01".into(),
            node_secret: auxp::enrollment::credential(&"b".repeat(64)),
            approved: true,
            trust,
            ..Default::default()
        };
        let v2 = auxp::enrollment::token_v2(instance, &anchor, &secret);
        let v1 = auxp::enrollment::token(instance, &secret);

        let trust = trust_from(&enrolled(material.clone()), &v2)
            .unwrap()
            .unwrap();
        assert!(trust.confirmed, "an auxe2_ token confirms the keys");
        let other = auxp::enrollment::token_v2(instance, &"d".repeat(64), &secret);
        assert!(trust_from(&enrolled(material.clone()), &other).is_err());
        assert!(trust_from(&enrolled(TrustMaterial::default()), &v2).is_err());

        let unconfirmed = trust_from(&enrolled(material), &v1).unwrap().unwrap();
        assert!(!unconfirmed.confirmed, "trust on first use");
        assert_eq!(
            trust_from(&enrolled(TrustMaterial::default()), &v1).unwrap(),
            None
        );
    }

    fn config() -> NodeConfig {
        NodeConfig {
            command_url: "https://command.example.org/".into(),
            organization_id: "org-demo".into(),
            node_id: "node-01".into(),
            token: "secret".into(),
            command_instance_id: Some("cmd-0123456789abcdef".into()),
            trust: None,
            ..Default::default()
        }
    }

    #[test]
    fn a_mission_runs_events_are_correlated_with_command() {
        let mut run: Run = serde_json::from_value(serde_json::json!({
            "id": "local-7", "projectId": "p", "title": "Ship", "prompt": null, "issue": null,
            "branch": null, "worktree": null, "steps": ["plan"], "stepIndex": 0, "step": "plan",
            "status": "running", "roles": {}, "checks": [], "gateAttempt": 0, "gateMaxAttempts": 0,
            "reviewRound": 0, "reviewMaxRounds": 0, "budgetUsd": null, "startedAt": 1, "updatedAt": 1,
            "finishedAt": null, "pullRequest": null, "activity": "", "error": null
        }))
        .unwrap();
        let plain = run_json(&run);
        assert!(
            plain.get("correlationId").is_none(),
            "a run of its own: nothing to correlate"
        );
        run.origin = Some(agentux_api::RunOrigin {
            organization_id: "acme".into(),
            mission_id: "ship".into(),
            command_run_id: "run-1a2b".into(),
            definition_version: Some("definition-3".into()),
        });
        let json = run_json(&run);
        assert_eq!(
            json["runId"], "local-7",
            "the node's own id stays the runId"
        );
        assert_eq!(json["correlationId"], "run-1a2b");
        assert_eq!(json["missionId"], "ship");
        assert_eq!(json["definitionVersion"], "definition-3");
        assert_eq!(json["origin"]["commandRunId"], "run-1a2b");
    }

    #[test]
    fn enrollment_tokens_name_their_server() {
        let token = format!("auxe1_cmd-0123456789abcdef_{}", "a".repeat(64));
        assert_eq!(token_instance(&token), Some("cmd-0123456789abcdef"));
        assert_eq!(token_instance("auxn1_abc"), None);
        assert_eq!(token_instance("auxe1_cmd-0123456789abcdef_short"), None);
        assert_eq!(token_instance("a static token"), None);
    }

    #[test]
    fn command_is_reached_over_https_or_locally() {
        assert!(config().validate().is_ok());
        assert_eq!(
            config().endpoint(),
            "https://command.example.org/v1/protocol/messages"
        );
        let with = |url: &str| NodeConfig {
            command_url: url.into(),
            ..config()
        };
        assert!(with("http://localhost:8080").validate().is_ok());
        assert!(with("http://127.0.0.1").validate().is_ok());
        assert!(with("http://command.example.org").validate().is_err());
        assert!(with("http://localhost.evil.org").validate().is_err());
        assert!(
            NodeConfig {
                token: " ".into(),
                ..config()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn config_round_trips_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agentux/node.json");
        assert_eq!(load_config(&path).unwrap(), None);
        save_config(&path, &config()).unwrap();
        assert_eq!(load_config(&path).unwrap(), Some(config()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_durable_write_replaces_the_file_whole_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/provisioned.json");
        write_durably(&path, b"first", 0o644).unwrap();
        write_durably(&path, b"second", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["provisioned.json"], "no temporary file is left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn messages_carry_the_envelope_and_sequences_survive_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("gateway.json");
        let mut messages = Messages::new(config(), Some(state.clone())).unwrap();
        let hello = messages.hello("0.4.8");
        assert_eq!(hello["method"], "node.hello");
        assert_eq!(hello["params"]["protocolVersion"], "v1");
        assert_eq!(hello["params"]["organizationId"], "org-demo");
        assert_eq!(hello["id"], hello["params"]["messageId"]);
        assert!(hello["params"].get("sequence").is_none());

        let first = messages.limits_changed(&[]);
        let second = messages.limits_changed(&[]);
        assert_eq!(first["params"]["sequence"], 1);
        assert_eq!(second["params"]["sequence"], 2);
        assert_eq!(second["params"]["eventId"], "node-01-2");
        assert!(first.get("id").is_none());
        let mut outbox = Outbox::default();
        outbox.push(first);
        outbox.push(second);
        messages.commit_outbox(&outbox).unwrap();

        let mut again = Messages::new(config(), Some(state)).unwrap();
        assert_eq!(again.last_sequence(), 2);
        assert_eq!(again.limits_changed(&[])["params"]["sequence"], 3);
        // The token never goes into a message.
        assert!(!hello.to_string().contains("secret"));
    }

    #[test]
    fn node_state_and_alert_events_are_relayed_as_typed_auxp_events() {
        let mut messages = Messages::new(config(), None).unwrap();
        let status = Event {
            seq: 41,
            at: 1_794_000_000_000,
            run_id: None,
            body: EventBody::NodeStatusChanged {
                node: agentux_api::NodeState {
                    node_id: "node-01".into(),
                    status: agentux_api::NodeOperationalStatus::Ready,
                    capacity: json!({"slots": 2}),
                },
            },
        };
        let status_message = messages.from_event(&status).unwrap();
        assert_eq!(status_message["method"], "node.status_changed");
        assert_eq!(status_message["params"]["sequence"], 1);
        assert_eq!(status_message["params"]["node"]["nodeId"], "node-01");
        auxp::validate(&status_message).unwrap();

        let alert = agentux_api::NodeAlertState {
            alert_id: "disk-low".into(),
            producer: "system-monitor".into(),
            code: "disk.low".into(),
            condition_key: "root".into(),
            summary: "Root filesystem usage is high".into(),
            first_observed_at: "2026-11-05T12:00:00Z".into(),
            last_observed_at: "2026-11-05T12:00:00Z".into(),
            status: agentux_api::NodeAlertStatus::Active,
        };
        let state = Event {
            seq: 42,
            at: 1_794_000_001_000,
            run_id: None,
            body: EventBody::NodeAlertChanged {
                alert: agentux_api::NodeAlertChange::State {
                    alert: alert.clone(),
                },
            },
        };
        let state_message = messages.from_event(&state).unwrap();
        assert_eq!(state_message["method"], "node.alert");
        assert_eq!(state_message["params"]["sequence"], 2);
        assert_eq!(state_message["params"]["alert"]["kind"], "state");
        auxp::validate(&state_message).unwrap();

        let removed = Event {
            seq: 43,
            at: 1_794_000_002_000,
            run_id: None,
            body: EventBody::NodeAlertChanged {
                alert: agentux_api::NodeAlertChange::Removed {
                    alert_id: alert.alert_id,
                },
            },
        };
        let removed_message = messages.from_event(&removed).unwrap();
        assert_eq!(removed_message["params"]["sequence"], 3);
        assert_eq!(removed_message["params"]["alert"]["kind"], "removed");
        auxp::validate(&removed_message).unwrap();
    }

    #[test]
    fn core_artifact_changes_are_sent_only_with_the_negotiated_lifecycle() {
        let mut messages = Messages::new(config(), None).unwrap();
        let artifact = |organization_id: String| agentux_api::ArtifactActivity {
            activity_id: "artifact-a1".into(),
            organization_id,
            mission_id: "mission-1".into(),
            run_id: "local-run".into(),
            command_run_id: "command-run-1".into(),
            agent_id: "agent-5e6f7a8b".into(),
            role_id: "implementer".into(),
            session_id: "session-1".into(),
            artifact_id: "art-1".into(),
            revision: "a".repeat(64),
            name: "Report".into(),
            media_type: "text/markdown".into(),
            byte_length: 12,
            summary: "Artifact Report is available".into(),
        };
        let available = |artifact| Event {
            seq: 8,
            at: 0,
            run_id: Some("local-run".into()),
            body: EventBody::ArtifactAvailable { artifact },
        };
        let removed = |artifact| Event {
            seq: 9,
            at: 0,
            run_id: Some("local-run".into()),
            body: EventBody::ArtifactRemoved { artifact },
        };
        let ours = available(artifact(messages_org()));
        for partial in [
            Vec::<&str>::new(),
            vec!["execution.activity.v1"],
            ARTIFACT_LIFECYCLE[..3].to_vec(),
        ] {
            messages.state.accepted_capabilities = partial.iter().map(|c| c.to_string()).collect();
            assert!(messages.from_event(&ours).is_none(), "{partial:?}");
        }

        messages.state.accepted_capabilities =
            ARTIFACT_LIFECYCLE.iter().map(|c| c.to_string()).collect();
        let message = messages.from_event(&ours).unwrap();
        assert_eq!(message["method"], "execution.activity");
        let activity = &message["params"]["activity"];
        assert_eq!(activity["type"], "artifact_available");
        assert_eq!(activity["activityId"], "artifact-a1");
        assert_eq!(activity["runId"], "command-run-1", "the run Command knows");
        assert_eq!(activity["agentId"], "agent-5e6f7a8b");
        assert_eq!(activity["sessionId"], "session-1");
        let reference = &activity["artifacts"][0];
        assert_eq!(reference["artifactId"], "art-1");
        assert_eq!(reference["sha256"], "a".repeat(64));
        assert_eq!(reference["byteLength"], 12);
        assert_eq!(
            reference["uri"],
            format!("artifact://{}/art-1/{}", config().node_id, "a".repeat(64))
        );
        let parsed: Activity = serde_json::from_value(activity.clone()).unwrap();
        parsed.validate().unwrap();

        let message = messages
            .from_event(&removed(artifact(messages_org())))
            .unwrap();
        assert_eq!(message["params"]["activity"]["type"], "artifact_removed");
        assert_eq!(message["params"]["activity"]["artifactId"], "art-1");
        assert!(
            messages
                .from_event(&available(artifact("another-org".into())))
                .is_none(),
            "another organization's artifact is not this enrollment's"
        );
    }

    #[test]
    fn core_task_changes_are_task_activity_with_their_committed_ids() {
        let mut messages = Messages::new(config(), None).unwrap();
        let task = |change, status| agentux_api::TaskActivity {
            activity_id: "task-run-1-a1b2c3d4-2".into(),
            organization_id: messages_org(),
            mission_id: "mission-1".into(),
            run_id: "command-run-1".into(),
            task_id: "task-run-1-a1b2c3d4".into(),
            agent_id: "agent-5e6f7a8b".into(),
            role_id: "implementer".into(),
            session_id: Some("session-1".into()),
            attempt: 2,
            change,
            status,
            task_name: "implement".into(),
            summary: "Core retried the implement step".into(),
        };
        let event = |task| Event {
            seq: 7,
            at: 0,
            run_id: Some("local-run".into()),
            body: EventBody::TaskChanged { task },
        };
        use agentux_api::{TaskChange, TaskStatus};
        let running = event(task(TaskChange::StatusChanged, TaskStatus::Running));
        assert!(
            messages.from_event(&running).is_none(),
            "nothing before Command accepts execution.activity.v1"
        );
        messages
            .state
            .accepted_capabilities
            .push("execution.activity.v1".into());

        let message = messages.from_event(&running).unwrap();
        assert_eq!(message["method"], "execution.activity");
        let activity = &message["params"]["activity"];
        assert_eq!(activity["type"], "task_status_changed");
        assert_eq!(activity["status"], "running");
        assert_eq!(activity["activityId"], "task-run-1-a1b2c3d4-2");
        assert_eq!(activity["taskId"], "task-run-1-a1b2c3d4");
        assert_eq!(activity["agentId"], "agent-5e6f7a8b");
        assert_eq!(activity["roleId"], "implementer");
        assert_eq!(activity["sessionId"], "session-1");
        assert_eq!(activity["attempt"], 2);
        assert_eq!(activity["runId"], "command-run-1");
        assert!(
            activity.get("organizationId").is_none(),
            "scope is the session's"
        );
        let parsed: Activity = serde_json::from_value(activity.clone()).unwrap();
        parsed.validate().unwrap();

        for (change, status, kind) in [
            (TaskChange::Created, TaskStatus::Running, "task_created"),
            (
                TaskChange::Completed,
                TaskStatus::Completed,
                "task_completed",
            ),
            (TaskChange::Failed, TaskStatus::Failed, "task_failed"),
        ] {
            let message = messages.from_event(&event(task(change, status))).unwrap();
            assert_eq!(message["params"]["activity"]["type"], kind);
        }

        // Another organization's task never leaves this node's session.
        let mut foreign = task(TaskChange::Created, TaskStatus::Running);
        foreign.organization_id = "org-other".into();
        assert!(messages.from_event(&event(foreign)).is_none());
    }

    fn messages_org() -> String {
        config().organization_id
    }

    #[test]
    fn acp_tool_lifecycle_fixtures_emit_ordered_safe_replayable_activity() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("gateway.json");
        let mut messages = Messages::new(config(), Some(state_path.clone())).unwrap();
        messages
            .state
            .accepted_capabilities
            .push("execution.activity.v1".into());
        messages.state.sessions.insert(
            "session-1".into(),
            SessionContext {
                run_id: "local-run".into(),
                role_id: "implementer".into(),
                active_tool_kinds: BTreeMap::new(),
            },
        );
        messages.state.run_origins.insert(
            "local-run".into(),
            RunOrigin {
                organization_id: "org-demo".into(),
                mission_id: "mission-1".into(),
                command_run_id: "command-run-1".into(),
                definition_version: None,
            },
        );
        let fixtures: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/acp-tool-lifecycle.json"))
                .unwrap();
        let mut emitted = Vec::new();
        let mut outbox = Outbox::default();
        for fixture in fixtures {
            let event: Event = serde_json::from_value(fixture["event"].clone()).unwrap();
            let message = messages.from_event(&event).unwrap();
            let activity = &message["params"]["activity"];
            assert_eq!(message["method"], "execution.activity");
            assert_eq!(message["params"]["sequence"], emitted.len() + 1);
            assert_eq!(activity["schemaVersion"], "v1");
            assert_eq!(
                activity["activityId"],
                format!("node-01-event-{}", event.seq)
            );
            assert_eq!(activity["missionId"], "mission-1");
            assert_eq!(activity["runId"], "command-run-1");
            assert_eq!(activity["roleId"], "implementer");
            assert_eq!(activity["type"], fixture["expectedType"]);
            assert_eq!(activity["toolName"], fixture["expectedToolName"]);
            assert_eq!(activity["toolCallId"], fixture["expectedToolCallId"]);
            assert!(!message.to_string().contains("PRIVATE"));
            assert!(!message.to_string().contains("fixture-secret"));
            auxp::validate(&message).unwrap();
            emitted.push(message.clone());
            outbox.push(message);
            messages.commit_local_event(event.seq, &outbox).unwrap();
            // A daemon restart between ACP updates must retain the tool kind
            // associated with each still-active call ID.
            messages = Messages::new(config(), Some(state_path.clone())).unwrap();
        }
        assert_eq!(
            emitted
                .iter()
                .map(|message| message["params"]["activity"]["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "tool_started",
                "tool_completed",
                "tool_started",
                "tool_failed"
            ]
        );
        assert_eq!(
            emitted
                .iter()
                .map(|message| message["params"]["sequence"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        let restored = Messages::new(config(), Some(state_path)).unwrap();
        assert_eq!(restored.pending_outbox().replay_after(0), emitted);
    }

    #[test]
    fn a_session_update_mid_call_keeps_the_calls_tool_kind() {
        let mut messages = Messages::new(config(), None).unwrap();
        messages
            .state
            .accepted_capabilities
            .push("execution.activity.v1".into());
        messages.state.run_origins.insert(
            "local-run".into(),
            RunOrigin {
                organization_id: "org-demo".into(),
                mission_id: "mission-1".into(),
                command_run_id: "command-run-1".into(),
                definition_version: None,
            },
        );
        let session = |seq: i64, state: &str| -> Event {
            serde_json::from_value(json!({
                "seq": seq, "at": 1_794_000_000_000_i64, "runId": "local-run", "kind": "session",
                "session": {
                    "id": "session-1", "runId": "local-run", "projectId": "p", "role": "implementer",
                    "harness": "codex", "state": state, "cwd": "/w",
                    "usage": { "usedTokens": seq, "contextTokens": 1000 },
                    "startedAt": 1, "updatedAt": seq
                }
            }))
            .unwrap()
        };
        let tool = |seq: i64, kind: Option<&str>, status: &str| -> Event {
            let mut call = json!({ "kind": "tool_call", "toolCallId": "tool-9", "status": status });
            if let Some(kind) = kind {
                call["tool"] = json!(kind);
            }
            serde_json::from_value(json!({
                "seq": seq, "at": 1_794_000_000_000_i64, "runId": "local-run",
                "kind": "session_event", "sessionId": "session-1", "event": call
            }))
            .unwrap()
        };
        assert!(messages.from_event(&session(1, "active")).is_none());
        let started = messages
            .from_event(&tool(2, Some("execute"), "running"))
            .unwrap();
        assert_eq!(started["params"]["activity"]["toolName"], "execute");
        // Usage and state changes during the call.
        assert!(messages.from_event(&session(3, "waiting")).is_none());
        assert!(messages.from_event(&session(4, "active")).is_none());
        let done = messages.from_event(&tool(5, None, "ok")).unwrap();
        assert_eq!(done["params"]["activity"]["type"], "tool_completed");
        assert_eq!(done["params"]["activity"]["toolName"], "execute");
        assert!(
            messages.state.sessions["session-1"]
                .active_tool_kinds
                .is_empty()
        );
        // An ended session takes its context with it.
        assert!(messages.from_event(&session(6, "ended")).is_none());
        assert!(!messages.state.sessions.contains_key("session-1"));
    }

    #[test]
    fn execution_activity_is_suppressed_until_the_capability_is_accepted() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/acp-tool-lifecycle.json"))
                .unwrap();
        let event: Event = serde_json::from_value(fixture[0]["event"].clone()).unwrap();
        let mut messages = Messages::new(config(), None).unwrap();

        assert!(messages.from_event(&event).is_none());
        assert_eq!(messages.last_sequence(), 0);
    }

    #[test]
    fn acp_initial_and_replacement_plans_do_not_become_activity() {
        let mut messages = Messages::new(config(), None).unwrap();
        messages
            .state
            .accepted_capabilities
            .push("execution.activity.v1".into());
        messages.state.sessions.insert(
            "session-1".into(),
            SessionContext {
                run_id: "local-run".into(),
                role_id: "implementer".into(),
                active_tool_kinds: BTreeMap::new(),
            },
        );
        messages.state.run_origins.insert(
            "local-run".into(),
            RunOrigin {
                organization_id: "org-demo".into(),
                mission_id: "mission-1".into(),
                command_run_id: "command-run-1".into(),
                definition_version: None,
            },
        );
        let plans: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/acp-plan-snapshots.json"))
                .unwrap();
        for fixture in plans {
            let event: Event = serde_json::from_value(fixture).unwrap();
            assert!(messages.from_event(&event).is_none());
        }
        assert_eq!(messages.last_sequence(), 0);
        for (seq, session_event) in [
            (
                52,
                SessionEvent::Diff {
                    tool_call_id: "tool-9".into(),
                    path: "private.txt".into(),
                    old_text: None,
                    new_text: "PRIVATE file contents".into(),
                },
            ),
            (
                53,
                SessionEvent::Message {
                    from: agentux_api::MessageFrom::Agent,
                    text: "PRIVATE response".into(),
                },
            ),
            (
                54,
                SessionEvent::Usage {
                    usage: agentux_api::SessionUsage {
                        used_tokens: 1,
                        context_tokens: 2,
                        cost_usd: None,
                    },
                },
            ),
            (
                55,
                SessionEvent::Permission {
                    request_id: "request-1".into(),
                },
            ),
        ] {
            let event = Event {
                seq,
                at: 1_794_000_000_000,
                run_id: Some("local-run".into()),
                body: EventBody::SessionEvent {
                    session_id: "session-1".into(),
                    event: session_event,
                },
            };
            assert!(messages.from_event(&event).is_none());
        }
        assert_eq!(messages.last_sequence(), 0);
    }

    #[test]
    fn local_event_cursor_and_outbox_survive_restart_together() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("gateway.json");
        let mut messages = Messages::new(config(), Some(state_path.clone())).unwrap();
        let mut outbox = Outbox::default();
        outbox.push(messages.limits_changed(&[]));
        messages.commit_local_event(17, &outbox).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let restored = Messages::new(config(), Some(state_path)).unwrap();
        assert_eq!(restored.replay_cursor(), 17);
        let restored_outbox = restored.pending_outbox();
        assert_eq!(restored_outbox.len(), 1);
        assert_eq!(restored_outbox.queue[0]["params"]["eventId"], "node-01-1");
    }

    #[test]
    fn unreadable_gateway_state_fails_closed_instead_of_reusing_sequences() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("gateway.json");
        fs::write(&state_path, "{corrupt").unwrap();
        assert!(Messages::new(config(), Some(state_path)).is_err());
    }

    #[test]
    fn replay_is_contiguous_and_acknowledgement_retires_only_committed_prefix() {
        let mut messages = Messages::new(config(), None).unwrap();
        let mut outbox = Outbox::default();
        for _ in 0..3 {
            outbox.push(messages.limits_changed(&[]));
        }
        messages.commit_outbox(&outbox).unwrap();

        let replay = messages.replay_result(0, &mut outbox).unwrap();
        assert_eq!(replay.status, ReplayStatus::Replay);
        assert_eq!(replay.events_replayed, 3);

        outbox.acknowledge_through(1);
        messages.commit_acknowledgement(1, &outbox).unwrap();
        let replay = messages.replay_result(1, &mut outbox).unwrap();
        assert_eq!(replay.events_replayed, 2);

        let expired = messages.replay_result(0, &mut outbox).unwrap();
        assert_eq!(expired.status, ReplayStatus::CursorExpired);
        assert!(expired.snapshot_required);
        assert_eq!(expired.events_replayed, 0);
    }

    struct Failing;
    /// Command answering renewals: the first answer is lost, then each
    /// request gets a certificate for this node.
    struct Renewing {
        requests: std::sync::Mutex<Vec<String>>,
    }

    impl Sink for Renewing {
        async fn send(&self, message: &Value) -> Result<Option<Value>, String> {
            assert_eq!(message["method"], auxp::certificate::RENEW);
            let request = message["params"]["certificateRequest"]
                .as_str()
                .unwrap()
                .to_string();
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.clone());
            if requests.len() == 1 {
                return Err("the answer was lost".into());
            }
            let uri = "agentux://cmd-0123456789abcdef/org-demo/node-01";
            Ok(Some(
                json!({"jsonrpc": "2.0", "id": message["id"], "result": {
                    "certificate": certificate::issue(&request, uri, 30),
                    "certificateNotAfter": "2026-12-31T00:00:00Z",
                }}),
            ))
        }
    }

    #[tokio::test]
    async fn a_lost_renewal_is_asked_again_with_the_same_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.json");
        let mut identity = config();
        save_config(&path, &identity).unwrap();
        let mut messages = Messages::new(identity.clone(), None).unwrap();
        let command = Renewing {
            requests: Default::default(),
        };
        let mut logged = Vec::new();
        let mut log = |line: &str| logged.push(line.to_string());

        // Without the capability, nothing is asked.
        renew_if_due(&mut identity, &path, &command, &messages, &mut log).await;
        assert!(command.requests.lock().unwrap().is_empty());

        messages
            .accept_capabilities(vec![auxp::certificate::CAPABILITY.into()])
            .unwrap();
        renew_if_due(&mut identity, &path, &command, &messages, &mut log).await;
        let saved = load_config(&path).unwrap().unwrap();
        let pending = saved
            .pending_certificate
            .clone()
            .expect("kept before sending");
        assert_eq!(saved.certificate, None);

        renew_if_due(&mut identity, &path, &command, &messages, &mut log).await;
        let requests = command.requests.lock().unwrap().clone();
        assert_eq!(requests, [pending.request.clone(), pending.request.clone()]);
        let saved = load_config(&path).unwrap().unwrap();
        assert_eq!(saved.pending_certificate, None);
        let held = saved.certificate.expect("the certificate, with its key");
        assert_eq!(held.key, pending.key);
        assert_eq!(identity, load_config(&path).unwrap().unwrap());
        assert!(logged.iter().any(|l| l.contains("renewed")), "{logged:?}");
    }

    /// Command answering credential probes with `takes`.
    struct Probed {
        takes: bool,
        probes: std::sync::Mutex<usize>,
        reloaded_token: std::sync::Mutex<Option<String>>,
    }

    impl Sink for Probed {
        async fn send(&self, _message: &Value) -> Result<Option<Value>, String> {
            Ok(None)
        }

        fn reload(&self, config: &NodeConfig) -> Result<(), String> {
            *self.reloaded_token.lock().unwrap() = Some(config.token.clone());
            Ok(())
        }

        async fn probe(&self, message: &Value) -> Result<bool, String> {
            assert_eq!(message["method"], "node.heartbeat");
            *self.probes.lock().unwrap() += 1;
            Ok(self.takes)
        }
    }

    #[tokio::test]
    async fn the_credential_goes_once_command_takes_the_certificate_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.json");
        let pending = certificate::new_key().unwrap();
        let held = NodeCertificate {
            certificate: "AA".into(),
            key: pending.key,
            not_before: "2026-12-01T00:00:00Z".into(),
            not_after: "2026-12-31T00:00:00Z".into(),
        };
        let with_certificate = NodeConfig {
            certificate: Some(held),
            ..config()
        };
        let mut log = |_: &str| {};
        let command = |takes| Probed {
            takes,
            probes: Default::default(),
            reloaded_token: Default::default(),
        };

        // Behind a proxy that terminates TLS: kept, and asked again only an
        // hour later.
        let mut identity = with_certificate.clone();
        save_config(&path, &identity).unwrap();
        let mut messages = Messages::new(identity.clone(), None).unwrap();
        let mut last_probe = None;
        let proxied = command(false);
        for _ in 0..2 {
            drop_credential_if_unneeded(
                &mut identity,
                &path,
                &proxied,
                &mut messages,
                &mut last_probe,
                &mut log,
            )
            .await;
        }
        assert_eq!(*proxied.probes.lock().unwrap(), 1);
        assert_eq!(load_config(&path).unwrap().unwrap().token, "secret");

        // Command's own TLS: deleted on disk, and no longer sent.
        let direct = command(true);
        let mut last_probe = None;
        drop_credential_if_unneeded(
            &mut identity,
            &path,
            &direct,
            &mut messages,
            &mut last_probe,
            &mut log,
        )
        .await;
        let saved = load_config(&path).unwrap().unwrap();
        assert_eq!(saved.token, "");
        assert!(saved.certificate.is_some());
        assert_eq!(identity, saved);
        assert_eq!(direct.reloaded_token.lock().unwrap().as_deref(), Some(""));

        // Not without a certificate, nor with a static token.
        for kept in [
            config(),
            NodeConfig {
                command_instance_id: None,
                ..with_certificate.clone()
            },
        ] {
            let mut kept = kept;
            save_config(&path, &kept).unwrap();
            let never = command(true);
            drop_credential_if_unneeded(
                &mut kept,
                &path,
                &never,
                &mut messages,
                &mut None,
                &mut log,
            )
            .await;
            assert_eq!(*never.probes.lock().unwrap(), 0);
            assert_eq!(load_config(&path).unwrap().unwrap().token, "secret");
        }

        // A node with neither is not a valid config.
        assert!(
            NodeConfig {
                token: String::new(),
                ..config()
            }
            .validate()
            .is_err()
        );
    }

    impl Sink for Failing {
        async fn send(&self, _: &Value) -> Result<Option<Value>, String> {
            Err("down".into())
        }
    }

    struct Accepting;
    impl Sink for Accepting {
        async fn send(&self, _: &Value) -> Result<Option<Value>, String> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn replay_mode_keeps_sent_events_until_ack_and_reuses_the_same_message() {
        let mut messages = Messages::new(config(), None).unwrap();
        let message = messages.limits_changed(&[]);
        let mut outbox = Outbox::default();
        outbox.push(message.clone());

        assert_eq!(outbox.flush(&Accepting, true).await.unwrap().0, 1);
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox.flush(&Accepting, true).await.unwrap().0, 0);
        let replay = outbox.replay_after(0);
        assert_eq!(replay, vec![message.clone()]);
        assert_eq!(outbox.flush(&Accepting, true).await.unwrap().0, 1);
        assert_eq!(outbox.queue.front(), Some(&message));

        outbox.acknowledge_through(1);
        assert!(outbox.is_empty());

        outbox.push(messages.limits_changed(&[]));
        assert_eq!(outbox.flush(&Accepting, true).await.unwrap().0, 1);
        assert_eq!(outbox.flush(&Accepting, false).await.unwrap().0, 1);
        assert!(outbox.is_empty());
    }

    #[tokio::test]
    async fn the_outbox_keeps_order_and_a_bound() {
        let mut outbox = Outbox::default();
        for i in 0..OUTBOX_MAX + 2 {
            outbox.push(json!(i));
        }
        assert_eq!(outbox.len(), OUTBOX_MAX);
        assert_eq!(outbox.dropped, 2);
        assert!(outbox.flush(&Failing, true).await.is_err());
        assert_eq!(outbox.queue.front(), Some(&json!(2)));
    }

    #[test]
    fn drain_options_defaults_match_adr_0032() {
        let opts = DrainOptions::default();
        assert!(!opts.drain_until_idle);
        assert_eq!(opts.drain_timeout, Duration::from_secs(90));
    }
}
