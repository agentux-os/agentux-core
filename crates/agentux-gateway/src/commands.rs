//! Running AUXP commands from Command on this node: each one through the
//! local agentuxd API, after the node's [`Policy`]. Commands held for
//! confirmation wait in [`Pending`] until someone at the node accepts or
//! rejects them (`aux node confirm`, the cockpit's Settings).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::{env, fs};

use agentux_api::rpc::{self, BusPost, ClearLimit, StartRun, TestHarness};
use agentux_api::{BusEndpoint, Client};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::{Decision, Policy};
use auxp::catalog::FailureCode;

/// JSON-RPC error codes of the AUXP command channel.
pub use auxp::codes::{DENIED, FAILED, HELD, INVALID_PARAMS, METHOD_NOT_FOUND as NOT_IMPLEMENTED};
use auxp::policy::{REASON_AWAITING_CONFIRMATION, REASON_DENIED_BY_POLICY};

/// A command's error: code and message.
pub type Failure = (i64, String);

fn param<'a>(params: &'a Value, name: &str) -> Result<&'a str, Failure> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| (INVALID_PARAMS, format!("`{name}` is required")))
}

fn failed(e: impl std::fmt::Display) -> Failure {
    (FAILED, e.to_string())
}

fn value<T: Serialize>(v: T) -> Result<Value, Failure> {
    serde_json::to_value(v).map_err(failed)
}

/// Runs one command against agentuxd. No policy decision here: see
/// [`handle`]. `local` is this node's own policy, which `catalog.apply`
/// reports conflicts against and keeps the organization's layer by.
pub async fn execute(
    client: &mut Client,
    local: &Policy,
    method: &str,
    params: &Value,
) -> Result<Value, Failure> {
    match method {
        "run.snapshot" => value(
            client
                .get_run(param(params, "runId")?)
                .await
                .map_err(failed)?,
        ),
        "run.cancel" => value(
            client
                .cancel_run(param(params, "runId")?)
                .await
                .map_err(failed)?,
        ),
        "run.pause" | "run.resume" => {
            Err((NOT_IMPLEMENTED, "this node cannot pause runs yet".into()))
        }
        "request.resolve" => {
            let id = param(params, "requestId")?;
            let answer = params
                .get("answer")
                .and_then(Value::as_str)
                .map(str::to_string);
            let request = match param(params, "resolution")? {
                "approve" | "approved" | "allow" | "answer" => client.approve(id, answer).await,
                "deny" | "denied" | "reject" | "decline" => client.deny(id, answer).await,
                other => return Err((INVALID_PARAMS, format!("unknown resolution `{other}`"))),
            };
            value(request.map_err(failed)?)
        }
        "bus.post" => {
            let message = params
                .get("message")
                .ok_or((INVALID_PARAMS, "`message` is required".to_string()))?;
            let (body, to, subject) = match message {
                Value::String(body) => (body.clone(), None, None),
                _ => (
                    message
                        .get("body")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    message.get("to").cloned(),
                    message
                        .get("subject")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                ),
            };
            if body.trim().is_empty() {
                return Err((INVALID_PARAMS, "the message is empty".into()));
            }
            let to: Option<BusEndpoint> = match to {
                Some(to) => Some(
                    serde_json::from_value(to)
                        .map_err(|e| (INVALID_PARAMS, format!("`message.to`: {e}")))?,
                ),
                None => Some(BusEndpoint::Run),
            };
            value(
                client
                    .post_bus(&BusPost {
                        run_id: param(params, "runId")?.to_string(),
                        to,
                        body,
                        subject,
                        in_reply_to: None,
                    })
                    .await
                    .map_err(failed)?,
            )
        }
        "harness.list" => value(client.harnesses().await.map_err(failed)?),
        "harness.test" => value(
            client
                .test_harness(&TestHarness {
                    harness: param(params, "harness")?.to_string(),
                    model: params
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
                .await
                .map_err(failed)?,
        ),
        "limits.clear" => value(
            client
                .clear_limit(&ClearLimit {
                    harness: param(params, "harness")?.to_string(),
                    model: params
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
                .await
                .map_err(failed)?,
        ),
        "preferences.set" => {
            let prefs: rpc::AgentPrefs = serde_json::from_value(
                params
                    .get("preferences")
                    .cloned()
                    .ok_or((INVALID_PARAMS, "`preferences` is required".to_string()))?,
            )
            .map_err(|e| (INVALID_PARAMS, format!("`preferences`: {e}")))?;
            let saved: rpc::AgentPrefs = client
                .call(rpc::method::PREFERENCES_SET, &prefs)
                .await
                .map_err(failed)?;
            value(saved)
        }
        "run.start" => start_run(client, local, params).await,
        "catalog.apply" => {
            let path = local.organization_file().ok_or_else(|| {
                catalog_failure(FailureCode::CatalogUnavailable, "HOME is not set")
            })?;
            apply_catalog(params, path, local)
        }
        other => Err((NOT_IMPLEMENTED, format!("this node does not run `{other}`"))),
    }
}

/// A refused `catalog.apply`: the message starts with the protocol's code,
/// which [`catalog_error_data`] turns back into `error.data`.
fn catalog_failure(code: FailureCode, message: &str) -> Failure {
    let wire = serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    let rpc = if code.retryable() {
        FAILED
    } else {
        INVALID_PARAMS
    };
    (rpc, format!("{wire}: {message}"))
}

/// `error.data` of a refused `catalog.apply` (protocol ADR 0021): its code,
/// the revision Command sent and whether to send it again.
fn catalog_error_data(method: &str, params: &Value, message: &str) -> Option<Value> {
    if method != "catalog.apply" {
        return None;
    }
    let code = [
        FailureCode::CatalogInvalid,
        FailureCode::CatalogDigestMismatch,
        FailureCode::CatalogStale,
        FailureCode::CatalogUnavailable,
    ]
    .into_iter()
    .find(|code| {
        serde_json::to_value(code)
            .ok()
            .and_then(|v| {
                v.as_str()
                    .map(|wire| message.starts_with(&format!("{wire}: ")))
            })
            .unwrap_or(false)
    })
    .unwrap_or(FailureCode::CatalogUnavailable);
    let revision = params.get("applyRevision").and_then(Value::as_u64)?;
    Some(json!({ "code": code, "applyRevision": revision, "retryable": code.retryable() }))
}

/// A JSON-RPC error for `method`, with `error.data` when it has one.
fn command_error(id: &Value, method: &str, params: &Value, code: i64, message: &str) -> Value {
    let mut response = error(id, code, message);
    if let Some(data) = catalog_error_data(method, params, message) {
        response["error"]["data"] = data;
    }
    response
}

/// `catalog.apply` (protocol ADR 0021): checks the bundle against its digest,
/// this organization and the revision in force, then makes it the
/// organization's layer at `path` in one rename. `local` is this node's own
/// policy, for the result's conflicts.
pub fn apply_catalog(params: &Value, path: &Path, local: &Policy) -> Result<Value, Failure> {
    let organization_id = param(params, "organizationId")?;
    let stored = agentux_config::organization::read(path)
        .map_err(|e| catalog_failure(FailureCode::CatalogUnavailable, &e))?;
    let in_force = stored
        .as_ref()
        .filter(|s| s.organization_id == organization_id)
        .map(|s| auxp::catalog::Applied {
            organization_id: s.organization_id.clone(),
            apply_revision: s.apply_revision,
            catalog_version: s.catalog_version,
            sha256: s.sha256.clone(),
        });
    let apply = auxp::catalog::validate_apply(params, organization_id, in_force.as_ref())
        .map_err(|f| catalog_failure(f.code, &f.message))?;
    let content = param(params, "content")?;
    // What this node's own catalog checks, past the protocol's.
    let organization = agentux_config::organization::Organization::parse(content)
        .map_err(|e| catalog_failure(FailureCode::CatalogInvalid, &e))?;
    if !apply.unchanged {
        agentux_config::organization::write(
            path,
            &agentux_config::organization::Stored {
                organization_id: organization_id.into(),
                apply_revision: apply.applied.apply_revision,
                catalog_version: apply.applied.catalog_version,
                sha256: apply.applied.sha256.clone(),
                content: content.into(),
            },
        )
        .map_err(|e| {
            catalog_failure(
                FailureCode::CatalogUnavailable,
                &format!("cannot write {}: {e}", path.display()),
            )
        })?;
    }
    value(auxp::catalog::ApplyResult {
        organization_id: organization_id.into(),
        apply_revision: apply.applied.apply_revision,
        catalog_version: apply.applied.catalog_version,
        sha256: apply.applied.sha256,
        status: if apply.unchanged {
            auxp::catalog::ApplyStatus::Unchanged
        } else {
            auxp::catalog::ApplyStatus::Applied
        },
        conflicts: local.conflicts(&organization.node_policy),
    })
}

/// This node's policy with the organization's over it (the stricter holds).
/// When the applied bundle cannot be read, nothing runs without someone at
/// the node.
fn effective_policy(policy: &Policy) -> Policy {
    let organization = match policy.organization_file() {
        Some(path) => agentux_config::organization::load(path),
        None => Ok(Default::default()),
    };
    match organization {
        Ok(organization) => policy.with_organization(&organization.node_policy),
        Err(e) => {
            eprintln!("agentux-gateway: the organization's policy is not readable: {e}");
            policy.confirming_everything()
        }
    }
}

/// `artifact.get`: one chunk of a revision the enrolled organization may
/// read, checked against the protocol's chunk bounds before it is sent.
async fn artifact_chunk(
    client: &mut Client,
    organization_id: &str,
    params: &Value,
) -> Result<Value, Failure> {
    let number = |name: &str| {
        params.get(name).and_then(Value::as_u64).ok_or((
            INVALID_PARAMS,
            format!("`{name}` must be a non-negative integer"),
        ))
    };
    let request = rpc::ReadArtifactChunk {
        organization_id: organization_id.into(),
        artifact_id: param(params, "artifactId")?.into(),
        sha256: param(params, "sha256")?.into(),
        offset: number("offset")?,
        max_bytes: number("maxBytes")?,
    };
    let chunk = client.read_artifact_chunk(&request).await.map_err(failed)?;
    auxp::artifact::ArtifactChunk {
        artifact_id: chunk.artifact_id.clone(),
        sha256: chunk.sha256.clone(),
        media_type: chunk.media_type.clone(),
        byte_length: chunk.byte_length,
        offset: chunk.offset,
        data_base64: chunk.data_base64.clone(),
    }
    .validate(
        &request.artifact_id,
        &request.sha256,
        request.offset,
        usize::try_from(request.max_bytes).unwrap_or(usize::MAX),
    )
    .map_err(|e| (FAILED, e))?;
    value(chunk)
}

/// `run.start`: the project the node has for `repository` (a registered
/// project whose origin is that URL), or a fresh clone into ~/src.
async fn start_run(client: &mut Client, policy: &Policy, params: &Value) -> Result<Value, Failure> {
    let repository = param(params, "repository")?;
    if !policy.allows_repository(repository) {
        return Err((
            DENIED,
            format!("repository is not permitted by node policy allowlist: {repository}"),
        ));
    }
    let prompt = param(params, "prompt")?;
    let path = match local_project(client, repository).await? {
        Some(path) => path,
        None => clone(repository).await?,
    };
    let project = client
        .register_project(&path.to_string_lossy())
        .await
        .map_err(failed)?;
    let map = |name: &str| -> BTreeMap<String, String> {
        params
            .get(name)
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    };
    let run = client
        .start_run(&StartRun {
            project_id: project.id,
            prompt: Some(prompt.to_string()),
            title: params
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            roles: map("agents"),
            models: map("models"),
            origin: origin(params),
            ..Default::default()
        })
        .await
        .map_err(failed)?;
    value(json!({ "localRunId": run.id, "run": run }))
}

/// The organization's mission run a `run.start` from Command belongs to
/// (ADR 0015): Command sends its mission, its run id and the definition
/// version; a run.start without a mission has none.
fn origin(params: &Value) -> Option<agentux_api::RunOrigin> {
    let text = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };
    Some(agentux_api::RunOrigin {
        organization_id: text("organizationId")?,
        mission_id: text("missionId")?,
        command_run_id: text("runId")?,
        definition_version: text("definitionVersion"),
    })
}

/// host/owner/repo of a remote URL, the same for its https and SSH forms.
fn repo_key(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let url = url.split_once("://").map_or(url, |(_, rest)| rest);
    let url = url.split_once('@').map_or(url, |(_, rest)| rest);
    url.replacen(':', "/", 1).to_lowercase()
}

async fn local_project(client: &mut Client, repository: &str) -> Result<Option<PathBuf>, Failure> {
    let want = repo_key(repository);
    for project in client.list_projects().await.map_err(failed)? {
        let output = tokio::process::Command::new("git")
            .args(["-C", &project.path, "remote", "get-url", "origin"])
            .stdin(Stdio::null())
            .output()
            .await;
        if let Ok(output) = output
            && output.status.success()
            && repo_key(&String::from_utf8_lossy(&output.stdout)) == want
        {
            return Ok(Some(PathBuf::from(project.path)));
        }
    }
    Ok(None)
}

async fn clone(repository: &str) -> Result<PathBuf, Failure> {
    let url = repository.trim();
    if url.starts_with('-')
        || !(url.starts_with("https://") || url.starts_with("ssh://") || url.starts_with("git@"))
    {
        return Err((INVALID_PARAMS, format!("not a repository URL: {url}")));
    }
    let name = repo_key(url)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err((INVALID_PARAMS, format!("no repository name in {url}")));
    }
    let home = env::var_os("HOME").ok_or_else(|| failed("HOME is not set"))?;
    let dir = PathBuf::from(home).join("src").join(&name);
    if dir.exists() {
        return Err(failed(format!(
            "{} exists but is not a project of {url}",
            dir.display()
        )));
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let output = tokio::process::Command::new("git")
        .args(["clone", "--quiet", "--", url])
        .arg(&dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new",
        )
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(failed)?;
    if !output.status.success() {
        let _ = fs::remove_dir_all(&dir);
        return Err(failed(format!(
            "cannot clone {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(dir)
}

/// A command held for someone at the node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Held {
    pub command_id: String,
    pub method: String,
    pub params: Value,
    pub received_at: String,
    /// `accept` or `reject`, set by `aux node confirm` / `reject`.
    #[serde(default)]
    pub decision: Option<String>,
    /// A durable claim means a prior gateway process may have started the
    /// effect. It is retained separately from the human decision.
    #[serde(default)]
    pub claimed: bool,
    /// Safe result awaiting durable insertion into the gateway event outbox.
    #[serde(default)]
    pub completion: Option<Value>,
}

/// Commands waiting for confirmation, in `~/.local/state/agentux/gateway-pending.json`.
pub struct Pending {
    path: PathBuf,
}

impl Pending {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn list(&self) -> Vec<Held> {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, held: &[Held]) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(
            &tmp,
            serde_json::to_string_pretty(held).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }

    /// Holds a command, once per commandId.
    pub fn hold(&self, command_id: &str, method: &str, params: &Value) -> Result<(), String> {
        let mut held = self.list();
        if let Some(existing) = held.iter().find(|h| h.command_id == command_id) {
            if existing.method == method && existing.params == *params {
                return Ok(());
            }
            return Err("commandId was reused with different command content".into());
        }
        held.push(Held {
            command_id: command_id.into(),
            method: method.into(),
            params: params.clone(),
            received_at: jiff::Timestamp::now().to_string(),
            decision: None,
            claimed: false,
            completion: None,
        });
        self.save(&held)
    }

    /// Records someone's decision (`accept` or `reject`) on a held command.
    pub fn decide(&self, command_id: &str, accept: bool) -> Result<Held, String> {
        let mut held = self.list();
        let entry = held
            .iter_mut()
            .find(|h| h.command_id == command_id)
            .ok_or_else(|| format!("no command {command_id} is waiting"))?;
        if entry.decision.is_some() {
            return Err(format!(
                "command {command_id} already has a decision; reconcile its local state"
            ));
        }
        entry.decision = Some(if accept { "accept" } else { "reject" }.into());
        let decided = entry.clone();
        self.save(&held)?;
        Ok(decided)
    }

    /// Claims decided commands durably before execution. A claimed non-idempotent
    /// effect stays blocked after a crash; `run.start` may be retried only with
    /// its stable mission run ID.
    pub fn take_decided(&self) -> Vec<Held> {
        let mut held = self.list();
        let mut decided = Vec::new();
        for item in &mut held {
            let safe_retry = (item.decision.as_deref() == Some("reject")
                && item.completion.is_none())
                || (item.method == "run.start"
                    && item.completion.is_none()
                    && item
                        .params
                        .get("organizationId")
                        .and_then(Value::as_str)
                        .is_some_and(|organization_id| {
                            operation_idempotency_key(&item.method, &item.params, organization_id)
                                .is_some()
                        }));
            if (!item.claimed || safe_retry)
                && matches!(item.decision.as_deref(), Some("accept" | "reject"))
            {
                item.claimed = true;
                decided.push(item.clone());
            }
        }
        if decided.is_empty() {
            return decided;
        }
        if self.save(&held).is_err() {
            return Vec::new();
        }
        decided
    }

    /// Removes a claimed command after its local outcome has been recorded.
    pub fn complete(&self, command_id: &str) -> Result<(), String> {
        let mut held = self.list();
        held.retain(|item| item.command_id != command_id);
        self.save(&held)
    }

    /// Stores the decided command's completion before it is handed to the
    /// gateway event outbox, so a restart can retry delivery without rerunning
    /// its effect.
    pub fn save_completion(&self, command_id: &str, completion: &Value) -> Result<(), String> {
        let mut held = self.list();
        let item = held
            .iter_mut()
            .find(|item| item.command_id == command_id)
            .ok_or_else(|| format!("no pending command {command_id}"))?;
        if !item.claimed {
            return Err(format!("command {command_id} was not claimed"));
        }
        if item
            .completion
            .as_ref()
            .is_some_and(|existing| existing != completion)
        {
            return Err(format!(
                "command {command_id} already has another completion"
            ));
        }
        item.completion = Some(completion.clone());
        self.save(&held)
    }

    /// Completions remain available across restarts until the event outbox
    /// durably commits them and the caller removes the pending entry.
    pub fn completions(&self) -> Vec<(String, Value)> {
        self.list()
            .into_iter()
            .filter_map(|item| {
                item.completion
                    .map(|completion| (item.command_id, completion))
            })
            .collect()
    }
}

/// `$XDG_STATE_HOME/agentux/gateway-pending.json`.
pub fn pending_path() -> Option<PathBuf> {
    crate::state_path().map(|p| p.with_file_name("gateway-pending.json"))
}

/// What handling one command produced: the JSON-RPC answer, and the event
/// to report when the command was held or denied.
pub struct Handled {
    pub response: Value,
    pub event: Option<(String, Value)>,
    pub gateway_command: Option<GatewayCommand>,
}

pub enum GatewayCommand {
    Resume {
        after: i64,
    },
    Acknowledge {
        through: i64,
        checkpoint_id: Option<String>,
    },
    Snapshot {
        params: Value,
    },
    /// `node.keys` (agentux-protocol ADR 0022): the trust material to keep
    /// from now on, which the connection's worker saves in `node.json`.
    Keys {
        trust: crate::Trust,
    },
}

/// The trust material a `node.keys` command carries, as the node keeps it.
/// A node that holds keys has verified the command with them already, and
/// keeps its confirmation. A node without keys takes it on first use,
/// unconfirmed, and only if the command is signed by one of the keys it
/// carries.
fn keys_from(
    node: &crate::NodeConfig,
    request: &Value,
    params: &Value,
) -> Result<crate::Trust, String> {
    let material: auxp::signature::TrustMaterial = serde_json::from_value(json!({
        "caCertificates": params.get("caCertificates"),
        "commandKeys": params.get("commandKeys"),
    }))
    .map_err(|e| format!("node.keys: {e}"))?;
    material.check().map_err(|e| format!("node.keys: {e}"))?;
    if material.command_keys.is_empty() {
        return Err("node.keys carries no command-signing key".into());
    }
    let confirmed = match &node.trust {
        Some(trust) => trust.confirmed,
        None => {
            auxp::signature::verify_command(
                request,
                &material.command_keys,
                &auxp::signature::Target {
                    organization_id: &node.organization_id,
                    node_id: &node.node_id,
                    command_instance_id: node.command_instance_id.as_deref(),
                },
                jiff_auxp::Timestamp::now(),
                auxp::signature::DEFAULT_SKEW,
            )
            .map_err(|e| format!("node.keys is not signed by the keys it carries: {e}"))?;
            false
        }
    };
    Ok(crate::Trust {
        material,
        confirmed,
    })
}

async fn record_lifecycle(
    client: &mut Client,
    organization_id: &str,
    command_id: &str,
    method: &str,
    operation_idempotency_key: Option<&str>,
    status: agentux_api::rpc::CommandLifecycleStatus,
    run_id: Option<String>,
) -> Result<(), Failure> {
    client
        .update_command_projection(&rpc::CommandProjectionUpdate {
            organization_id: organization_id.into(),
            command_id: command_id.into(),
            method: method.into(),
            status,
            run_id,
            operation_idempotency_key: operation_idempotency_key.map(str::to_string),
        })
        .await
        .map(|_| ())
        .map_err(failed)
}

fn command_owned_run_id(result: &Value, organization_id: &str) -> Option<String> {
    let run = result.get("run")?;
    if run
        .get("origin")
        .and_then(|origin| origin.get("organizationId"))
        .and_then(Value::as_str)
        != Some(organization_id)
    {
        return None;
    }
    result
        .get("localRunId")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn operation_idempotency_key(
    method: &str,
    params: &Value,
    organization_id: &str,
) -> Option<String> {
    if method != "run.start" {
        return None;
    }
    let origin = origin(params)?;
    (origin.organization_id == organization_id).then_some(origin.command_run_id)
}

fn outcome_status(outcome: &Result<Value, Failure>) -> agentux_api::rpc::CommandLifecycleStatus {
    match outcome {
        Ok(_) => agentux_api::rpc::CommandLifecycleStatus::Completed,
        Err((INVALID_PARAMS | DENIED | NOT_IMPLEMENTED, _)) => {
            agentux_api::rpc::CommandLifecycleStatus::Failed
        }
        Err(_) => agentux_api::rpc::CommandLifecycleStatus::Interrupted,
    }
}

/// The answers given by commandId, so that a command sent again gets the
/// same answer instead of running twice. Kept on disk, one file per
/// commandId, for [`Answers::RETAIN`]: Command resends a commandId for at
/// most 24 hours, and a gateway restart must not forget what it answered
/// (agentux-core#161, agentux-protocol ADR 0022).
pub struct Answers {
    dir: Option<PathBuf>,
    by_id: BTreeMap<String, (Value, jiff::Timestamp)>,
    pruned: jiff::Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredAnswer {
    command_id: String,
    /// RFC 3339, as the held commands' `receivedAt`.
    answered_at: String,
    answer: Value,
}

impl Default for Answers {
    /// Answers kept in memory only (tests).
    fn default() -> Self {
        Self {
            dir: None,
            by_id: BTreeMap::new(),
            pruned: jiff::Timestamp::now(),
        }
    }
}

impl Answers {
    /// Command's resend window (24 hours) and a margin.
    pub const RETAIN: jiff::SignedDuration = jiff::SignedDuration::from_hours(25);

    /// The answers kept in `dir`, without those older than [`Self::RETAIN`].
    /// An unreadable file is skipped: it can only be one a crash cut short,
    /// since files are replaced whole.
    pub fn open(dir: PathBuf) -> Self {
        let mut answers = Self {
            dir: Some(dir),
            ..Self::default()
        };
        answers.load();
        answers
    }

    fn load(&mut self) {
        let Some(dir) = &self.dir else { return };
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let oldest = jiff::Timestamp::now() - Self::RETAIN;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let stored = fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<StoredAnswer>(&b).ok());
            let Some(stored) = stored else { continue };
            match stored.answered_at.parse::<jiff::Timestamp>() {
                Ok(at) if at >= oldest => {
                    self.by_id.insert(stored.command_id, (stored.answer, at));
                }
                _ => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    fn file(dir: &Path, id: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(id.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        dir.join(format!("{name}.json"))
    }

    fn get(&self, id: &str) -> Option<&Value> {
        let oldest = jiff::Timestamp::now() - Self::RETAIN;
        self.by_id
            .get(id)
            .filter(|(_, at)| *at >= oldest)
            .map(|(answer, _)| answer)
    }

    /// Records an answer, on disk before it is sent. A failed write is
    /// returned: the caller still answers, but a resend after a restart
    /// could then run the command again.
    fn put(&mut self, id: &str, answer: Value) -> Result<(), String> {
        let now = jiff::Timestamp::now();
        self.prune(now);
        let written = match &self.dir {
            Some(dir) => {
                let stored = StoredAnswer {
                    command_id: id.to_string(),
                    answered_at: now.to_string(),
                    answer: answer.clone(),
                };
                serde_json::to_vec(&stored)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| {
                        crate::write_durably(&Self::file(dir, id), &bytes, 0o600)
                            .map_err(|e| e.to_string())
                    })
            }
            None => Ok(()),
        };
        self.by_id.insert(id.to_string(), (answer, now));
        written
    }

    /// Forgets answers older than [`Self::RETAIN`], at most once an hour.
    fn prune(&mut self, now: jiff::Timestamp) {
        if now - self.pruned < jiff::SignedDuration::from_hours(1) {
            return;
        }
        self.pruned = now;
        let oldest = now - Self::RETAIN;
        let dir = self.dir.clone();
        self.by_id.retain(|id, (_, at)| {
            let keep = *at >= oldest;
            if !keep && let Some(dir) = &dir {
                let _ = fs::remove_file(Self::file(dir, id));
            }
            keep
        });
    }
}

/// `gateway-answers/` beside the held commands' file: where [`Answers`]
/// keeps what the gateway answered.
pub fn answers_dir(pending: &Path) -> PathBuf {
    pending.with_file_name("gateway-answers")
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The refusal of a command whose signature does not verify: error
/// `command_signature_invalid`, kept in the node's log and reported to
/// Command as `command.denied`, which shows it to operators.
fn refuse_unsigned(id: &Value, command_id: &str, method: &str, reason: &str) -> Handled {
    eprintln!("agentux-gateway: refused {method} {command_id}: {reason}");
    let mut response = error(id, DENIED, auxp::signature::REASON_INVALID);
    response["error"]["data"] = json!({ "reason": reason });
    Handled {
        response,
        event: Some((
            "command.denied".to_string(),
            json!({
                "commandId": command_id,
                "method": method,
                "reason": auxp::signature::REASON_INVALID,
                "detail": reason,
            }),
        )),
        gateway_command: None,
    }
}

/// Answers one JSON-RPC request from Command: checks it is for this node,
/// applies the policy, and runs, holds or refuses it.
pub async fn handle(
    client: &mut Client,
    node: &crate::NodeConfig,
    policy: &Policy,
    accepted: &crate::Negotiated,
    pending: &Pending,
    answers: &mut Answers,
    request: &Value,
) -> Handled {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let command_id = params
        .get("commandId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let none = |response| Handled {
        response,
        event: None,
        gateway_command: None,
    };
    if command_id.is_empty() {
        return none(error(&id, INVALID_PARAMS, "commandId is required"));
    }
    // Only commands for this node, from its organization and, once pinned,
    // from the Command server it enrolled with.
    if let Some(pinned) = &node.command_instance_id
        && params.get("commandInstanceId").and_then(Value::as_str) != Some(pinned.as_str())
    {
        return none(error(
            &id,
            DENIED,
            "the command comes from another Command server",
        ));
    }
    if params.get("organizationId").and_then(Value::as_str) != Some(node.organization_id.as_str()) {
        return none(error(
            &id,
            DENIED,
            "the command is for another organization",
        ));
    }
    if params.get("nodeId").and_then(Value::as_str) != Some(node.node_id.as_str()) {
        return none(error(
            &id,
            INVALID_PARAMS,
            "the command is for another node",
        ));
    }
    if params.get("apiKey").is_some() || params.get("providerToken").is_some() {
        return none(error(
            &id,
            INVALID_PARAMS,
            "provider credentials are not protocol payloads",
        ));
    }
    // Signed commands (agentux-protocol ADR 0022): a node that holds
    // Command's keys verifies every command, whatever the hello result says,
    // so a proxy can not switch it off. Before the record of answers: a
    // captured command finds nothing there once it has expired.
    if let Some(trust) = &node.trust
        && let Err(refusal) = auxp::signature::verify_command(
            request,
            &trust.material.command_keys,
            &auxp::signature::Target {
                organization_id: &node.organization_id,
                node_id: &node.node_id,
                command_instance_id: node.command_instance_id.as_deref(),
            },
            jiff_auxp::Timestamp::now(),
            auxp::signature::DEFAULT_SKEW,
        )
    {
        return refuse_unsigned(&id, &command_id, method, &refusal.to_string());
    }
    let local = policy;
    let organization_policy = effective_policy(policy);
    let policy = &organization_policy;
    let operation_idempotency_key =
        operation_idempotency_key(method, &params, &node.organization_id);
    if let Some(answer) = answers.get(&command_id).cloned() {
        // A resend: the same answer, kept for the resend window counted
        // from this one.
        if node.trust.is_some()
            && let Err(e) = answers.put(&command_id, answer.clone())
        {
            eprintln!("agentux-gateway: could not keep the answer to {command_id}: {e}");
        }
        return none(answer);
    }
    let gateway_command = match method {
        "node.resume" => match params
            .get("lastAcknowledgedSequence")
            .and_then(Value::as_i64)
        {
            Some(after) if after >= 0 => Some(GatewayCommand::Resume { after }),
            _ => {
                return none(error(
                    &id,
                    INVALID_PARAMS,
                    "lastAcknowledgedSequence must be a non-negative integer",
                ));
            }
        },
        "node.events.ack" => {
            let Some(through) = params
                .get("throughSequence")
                .and_then(Value::as_i64)
                .filter(|through| *through >= 0)
            else {
                return none(error(
                    &id,
                    INVALID_PARAMS,
                    "throughSequence must be a non-negative integer",
                ));
            };
            let checkpoint_id = params
                .get("checkpointId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            match params.get("acknowledgementType").and_then(Value::as_str) {
                Some("snapshot_checkpoint") if checkpoint_id.is_some() => {}
                None | Some("events") if checkpoint_id.is_none() => {}
                _ => {
                    return none(error(
                        &id,
                        INVALID_PARAMS,
                        "a checkpointId goes only, and always, with a snapshot_checkpoint ACK",
                    ));
                }
            }
            Some(GatewayCommand::Acknowledge {
                through,
                checkpoint_id: checkpoint_id.map(str::to_string),
            })
        }
        // Served by the event loop, which owns the sequence barrier.
        "node.snapshot" => Some(GatewayCommand::Snapshot {
            params: params.clone(),
        }),
        "node.keys" => match keys_from(node, request, &params) {
            Ok(trust) => Some(GatewayCommand::Keys { trust }),
            Err(why) => return none(error(&id, INVALID_PARAMS, &why)),
        },
        _ => None,
    };
    if let Some(gateway_command) = gateway_command {
        return Handled {
            response: json!({ "jsonrpc": "2.0", "id": id, "result": null }),
            event: None,
            gateway_command: Some(gateway_command),
        };
    }
    // Protocol ADR 0020: a read of immutable content, answered only on a
    // connection that negotiated the whole artifact lifecycle. It changes
    // nothing, so it is neither a recorded command lifecycle nor cached.
    if method == auxp::intake::METHOD {
        let accepted = accepted.get();
        let accepted: Vec<&str> = accepted.iter().map(String::as_str).collect();
        if let Err(reason) = auxp::validate_with_capabilities(request, &accepted) {
            return none(error(&id, DENIED, &reason));
        }
        if policy.decide(method) != Decision::Allow {
            return none(error(&id, DENIED, REASON_DENIED_BY_POLICY));
        }
        let parsed: auxp::intake::DraftParams = match serde_json::from_value(params.clone()) {
            Ok(p) => p,
            Err(e) => return none(error(&id, INVALID_PARAMS, &e.to_string())),
        };
        if let Err(reason) = auxp::intake::validate_params(&parsed) {
            return none(error(&id, INVALID_PARAMS, &reason));
        }
        let req = agentux_api::rpc::IntakeDraft {
            goal: parsed.goal,
            missions: parsed
                .missions
                .into_iter()
                .map(|m| agentux_api::rpc::IntakeDraftMission {
                    id: m.id,
                    name: m.name,
                    area: m.area,
                    success_criteria: m.success_criteria,
                    required_harnesses: m.required_harnesses,
                })
                .collect(),
            repositories: parsed.repositories,
            nodes: parsed.nodes,
        };
        return none(match client.draft_intake(&req).await {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(e) => error(&id, FAILED, &e.to_string()),
        });
    }
    if method == "artifact.get" {
        let accepted = accepted.get();
        let accepted: Vec<&str> = accepted.iter().map(String::as_str).collect();
        if let Err(reason) = auxp::validate_with_capabilities(request, &accepted) {
            return none(error(&id, DENIED, &reason));
        }
        if policy.decide(method) != Decision::Allow {
            return none(error(&id, DENIED, REASON_DENIED_BY_POLICY));
        }
        return none(
            match artifact_chunk(client, &node.organization_id, &params).await {
                Ok(chunk) => json!({ "jsonrpc": "2.0", "id": id, "result": chunk }),
                Err((code, message)) => error(&id, code, &message),
            },
        );
    }
    if let Err((code, message)) = record_lifecycle(
        client,
        &node.organization_id,
        &command_id,
        method,
        operation_idempotency_key.as_deref(),
        agentux_api::rpc::CommandLifecycleStatus::Received,
        None,
    )
    .await
    {
        return none(error(&id, code, &message));
    }
    let denied = |reason: &str| {
        Some((
            "command.denied".to_string(),
            json!({ "commandId": command_id, "method": method, "reason": reason }),
        ))
    };
    let handled = match policy.decide(method) {
        Decision::Deny => match record_lifecycle(
            client,
            &node.organization_id,
            &command_id,
            method,
            operation_idempotency_key.as_deref(),
            agentux_api::rpc::CommandLifecycleStatus::Denied,
            None,
        )
        .await
        {
            Ok(()) => Handled {
                response: error(&id, DENIED, REASON_DENIED_BY_POLICY),
                event: denied(REASON_DENIED_BY_POLICY),
                gateway_command: None,
            },
            Err((code, message)) => none(error(&id, code, &message)),
        },
        Decision::Confirm => match record_lifecycle(
            client,
            &node.organization_id,
            &command_id,
            method,
            operation_idempotency_key.as_deref(),
            agentux_api::rpc::CommandLifecycleStatus::AwaitingConfirmation,
            None,
        )
        .await
        {
            Ok(()) => match pending.hold(&command_id, method, &params) {
                Ok(()) => Handled {
                    response: error(&id, HELD, REASON_AWAITING_CONFIRMATION),
                    event: denied(REASON_AWAITING_CONFIRMATION),
                    gateway_command: None,
                },
                Err(e) => none(error(&id, FAILED, &format!("cannot hold the command: {e}"))),
            },
            Err((code, message)) => none(error(&id, code, &message)),
        },
        Decision::Allow => match record_lifecycle(
            client,
            &node.organization_id,
            &command_id,
            method,
            operation_idempotency_key.as_deref(),
            agentux_api::rpc::CommandLifecycleStatus::Executing,
            None,
        )
        .await
        {
            Err((code, message)) => none(error(&id, code, &message)),
            Ok(()) => match execute(client, local, method, &params).await {
                Ok(result) => {
                    let run_id = command_owned_run_id(&result, &node.organization_id);
                    match record_lifecycle(
                        client,
                        &node.organization_id,
                        &command_id,
                        method,
                        operation_idempotency_key.as_deref(),
                        agentux_api::rpc::CommandLifecycleStatus::Completed,
                        run_id,
                    )
                    .await
                    {
                        Ok(()) => none(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                        Err((code, message)) => none(error(&id, code, &message)),
                    }
                }
                Err((code, message)) => {
                    let _ = record_lifecycle(
                        client,
                        &node.organization_id,
                        &command_id,
                        method,
                        operation_idempotency_key.as_deref(),
                        outcome_status(&Err((code, message.clone()))),
                        None,
                    )
                    .await;
                    none(command_error(&id, method, &params, code, &message))
                }
            },
        },
    };
    if let Err(e) = answers.put(&command_id, handled.response.clone()) {
        eprintln!("agentux-gateway: cannot record the answer to {command_id}: {e}");
    }
    handled
}

/// Runs (or drops) the commands someone decided on; each gives a
/// `command.completed` event.
pub async fn run_decided(
    client: &mut Client,
    local: &Policy,
    pending: &Pending,
) -> Result<Vec<(String, String, Value)>, String> {
    for held in pending.take_decided() {
        let accepted = held.decision.as_deref() == Some("accept");
        let mut terminal_status = None;
        let organization_id = held
            .params
            .get("organizationId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let operation_idempotency_key =
            operation_idempotency_key(&held.method, &held.params, organization_id);
        let outcome = if accepted {
            let confirmed = record_lifecycle(
                client,
                organization_id,
                &held.command_id,
                &held.method,
                operation_idempotency_key.as_deref(),
                agentux_api::rpc::CommandLifecycleStatus::Confirmed,
                None,
            )
            .await;
            if let Err(confirmation_error) = confirmed {
                let interrupted = record_lifecycle(
                    client,
                    organization_id,
                    &held.command_id,
                    &held.method,
                    operation_idempotency_key.as_deref(),
                    agentux_api::rpc::CommandLifecycleStatus::Interrupted,
                    None,
                )
                .await;
                let message = if interrupted.is_ok() {
                    "command effect may have run; local reconciliation is required".to_string()
                } else {
                    confirmation_error.1
                };
                Err((FAILED, message))
            } else {
                match record_lifecycle(
                    client,
                    organization_id,
                    &held.command_id,
                    &held.method,
                    operation_idempotency_key.as_deref(),
                    agentux_api::rpc::CommandLifecycleStatus::Executing,
                    None,
                )
                .await
                {
                    Ok(()) => {
                        let outcome = execute(client, local, &held.method, &held.params).await;
                        terminal_status = Some(outcome_status(&outcome));
                        outcome
                    }
                    Err(error) => Err(error),
                }
            }
        } else {
            match record_lifecycle(
                client,
                organization_id,
                &held.command_id,
                &held.method,
                operation_idempotency_key.as_deref(),
                agentux_api::rpc::CommandLifecycleStatus::Denied,
                None,
            )
            .await
            {
                Ok(()) => {
                    terminal_status = Some(agentux_api::rpc::CommandLifecycleStatus::Denied);
                    Err((DENIED, "rejected at the node".into()))
                }
                Err(error) => Err(error),
            }
        };
        let run_id = outcome
            .as_ref()
            .ok()
            .and_then(|result| command_owned_run_id(result, organization_id));
        let lifecycle = if let Some(status) = terminal_status {
            record_lifecycle(
                client,
                organization_id,
                &held.command_id,
                &held.method,
                operation_idempotency_key.as_deref(),
                status,
                run_id,
            )
            .await
        } else {
            Ok(())
        };
        let mut payload = json!({
            "commandId": held.command_id,
            "method": held.method,
            "confirmedBy": "local",
            "ok": outcome.is_ok(),
        });
        match outcome {
            Ok(result) => payload["result"] = result,
            Err((code, message)) => {
                payload["error"] = json!({ "code": code, "message": message });
                if let Some(data) = catalog_error_data(&held.method, &held.params, &message) {
                    payload["error"]["data"] = data;
                }
            }
        }
        if let Err((code, message)) = lifecycle {
            payload["ok"] = false.into();
            payload["error"] = json!({ "code": code, "message": message });
        }
        pending.save_completion(&held.command_id, &payload)?;
    }
    Ok(pending
        .completions()
        .into_iter()
        .map(|(command_id, payload)| (command_id, "command.completed".into(), payload))
        .collect())
}

/// The policy file the gateway uses: `/etc/agentux/node-policy.yaml`.
pub fn policy_path() -> &'static Path {
    Path::new(crate::policy::SYSTEM_POLICY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_survive_a_restart_and_expire_after_the_resend_window() {
        let dir = tempfile::tempdir().unwrap();
        let answers_dir = answers_dir(&dir.path().join("gateway-pending.json"));
        let mut answers = Answers::open(answers_dir.clone());
        answers.put("c-1", json!({"result": "first"})).unwrap();

        // A new process finds what the last one answered.
        let reopened = Answers::open(answers_dir.clone());
        assert_eq!(reopened.get("c-1"), Some(&json!({"result": "first"})));
        assert_eq!(reopened.get("c-2"), None);

        // An answer older than the resend window is forgotten, on disk too.
        let old = StoredAnswer {
            command_id: "c-old".into(),
            answered_at: (jiff::Timestamp::now()
                - Answers::RETAIN
                - jiff::SignedDuration::from_mins(1))
            .to_string(),
            answer: json!({"result": "old"}),
        };
        let old_file = Answers::file(&answers_dir, "c-old");
        fs::write(&old_file, serde_json::to_vec(&old).unwrap()).unwrap();
        // A file a crash cut short is skipped, not fatal.
        fs::write(answers_dir.join("broken.json"), b"{\"commandId\":").unwrap();
        let reopened = Answers::open(answers_dir.clone());
        assert_eq!(reopened.get("c-old"), None);
        assert!(!old_file.exists());
        assert_eq!(reopened.get("c-1"), Some(&json!({"result": "first"})));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(Answers::file(&answers_dir, "c-1"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    fn catalog_params(bundle: &Value, revision: u64) -> Value {
        let content = bundle.to_string();
        json!({
            "organizationId": "acme", "commandId": "c-cat", "applyRevision": revision,
            "catalogVersion": bundle["catalogVersion"],
            "sha256": auxp::catalog::digest(&content), "content": content,
        })
    }

    fn catalog_code(failure: &Failure, params: &Value) -> String {
        catalog_error_data("catalog.apply", params, &failure.1).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn catalog_apply_is_checked_written_once_and_never_runs_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("organization-catalog.json");
        let local = Policy::parse("commands:\n  limits.clear: deny\n").unwrap();
        let bundle = json!({
            "schemaVersion": "v1", "organizationId": "acme", "catalogVersion": 2,
            "tools": {"mcp": [{"name": "github", "command": "github-mcp-server",
                "env": {"TOKEN": {"secret": "GITHUB_TOKEN"}}}]},
            "nodePolicy": {"commands": {"limits.clear": "allow", "run.start": "deny"}},
        });

        let first = apply_catalog(&catalog_params(&bundle, 5), &path, &local).unwrap();
        assert_eq!(first["status"], "applied");
        assert_eq!(first["applyRevision"], 5);
        assert_eq!(
            first["conflicts"],
            json!([{"section": "nodePolicy", "key": "limits.clear",
                "organization": "allow", "local": "deny", "effective": "deny"}])
        );
        let stored = agentux_config::organization::read(&path).unwrap().unwrap();
        assert_eq!(stored.apply_revision, 5);
        assert_eq!(stored.content, bundle.to_string());

        let again = apply_catalog(&catalog_params(&bundle, 5), &path, &local).unwrap();
        assert_eq!(again["status"], "unchanged");

        let older = catalog_params(&bundle, 4);
        let failure = apply_catalog(&older, &path, &local).unwrap_err();
        assert_eq!(catalog_code(&failure, &older), "catalog_stale");
        assert_eq!(
            catalog_error_data("catalog.apply", &older, &failure.1).unwrap(),
            json!({"code": "catalog_stale", "applyRevision": 4, "retryable": false})
        );

        let mut tampered = catalog_params(&bundle, 6);
        tampered["sha256"] = json!("0".repeat(64));
        let failure = apply_catalog(&tampered, &path, &local).unwrap_err();
        assert_eq!(catalog_code(&failure, &tampered), "catalog_digest_mismatch");

        // The protocol allows 64-character names; this node's catalog, 63.
        let mut long = bundle.clone();
        long["tools"]["mcp"][0]["name"] = json!("a".repeat(64));
        let params = catalog_params(&long, 6);
        let failure = apply_catalog(&params, &path, &local).unwrap_err();
        assert_eq!(catalog_code(&failure, &params), "catalog_invalid");
        assert_eq!(
            agentux_config::organization::read(&path)
                .unwrap()
                .unwrap()
                .apply_revision,
            5,
            "a refused bundle leaves the previous one in force"
        );

        let mut rollback = bundle.clone();
        rollback["catalogVersion"] = json!(1);
        let back = apply_catalog(&catalog_params(&rollback, 7), &path, &local).unwrap();
        assert_eq!(
            (back["status"].clone(), back["catalogVersion"].clone()),
            (json!("applied"), json!(1))
        );

        let unwritable = dir.path().join("file");
        std::fs::write(&unwritable, "x").unwrap();
        let params = catalog_params(&bundle, 1);
        let failure = apply_catalog(&params, &unwritable.join("catalog.json"), &local).unwrap_err();
        let data = catalog_error_data("catalog.apply", &params, &failure.1).unwrap();
        assert_eq!(
            (data["code"].clone(), data["retryable"].clone()),
            (json!("catalog_unavailable"), json!(true))
        );
        assert!(catalog_error_data("run.start", &params, &failure.1).is_none());
    }

    #[test]
    fn a_run_start_from_command_carries_its_mission_run() {
        let params = serde_json::json!({
            "organizationId": "acme", "missionId": "ship", "runId": "run-1a2b",
            "definitionVersion": "definition-3", "repository": "r", "prompt": "p",
        });
        let origin = origin(&params).unwrap();
        assert_eq!(
            (
                origin.organization_id.as_str(),
                origin.mission_id.as_str(),
                origin.command_run_id.as_str()
            ),
            ("acme", "ship", "run-1a2b")
        );
        assert_eq!(origin.definition_version.as_deref(), Some("definition-3"));
        // An operator's own run.start (no mission) has none.
        assert!(origin_of(serde_json::json!({"organizationId": "acme", "runId": "x"})).is_none());
        assert!(
            origin_of(
                serde_json::json!({"organizationId": "acme", "missionId": " ", "runId": "x"})
            )
            .is_none()
        );
    }

    fn origin_of(params: Value) -> Option<agentux_api::RunOrigin> {
        origin(&params)
    }

    #[test]
    fn repository_keys_match_across_url_forms() {
        assert_eq!(
            repo_key("https://github.com/Acme/App.git"),
            "github.com/acme/app"
        );
        assert_eq!(
            repo_key("git@github.com:acme/app.git\n"),
            "github.com/acme/app"
        );
        assert_eq!(
            repo_key("ssh://git@github.com/acme/app"),
            "github.com/acme/app"
        );
    }

    #[test]
    fn ambiguous_execution_errors_require_reconciliation() {
        assert_eq!(
            outcome_status(&Err((FAILED, "connection closed".into()))),
            agentux_api::rpc::CommandLifecycleStatus::Interrupted
        );
        assert_eq!(
            outcome_status(&Err((INVALID_PARAMS, "invalid input".into()))),
            agentux_api::rpc::CommandLifecycleStatus::Failed
        );
    }

    #[test]
    fn decided_commands_are_claimed_before_execution_and_removed_after_completion() {
        let dir = tempfile::tempdir().unwrap();
        let pending = Pending::new(dir.path().join("pending.json"));
        pending
            .hold("c1", "run.start", &json!({"prompt": "x"}))
            .unwrap();
        pending
            .hold("c1", "run.start", &json!({"prompt": "x"}))
            .unwrap();
        pending.hold("c2", "preferences.set", &json!({})).unwrap();
        assert_eq!(pending.list().len(), 2);
        assert!(pending.take_decided().is_empty());
        pending.decide("c2", true).unwrap();
        assert!(pending.decide("nope", true).is_err());
        let decided = pending.take_decided();
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0].decision.as_deref(), Some("accept"));
        assert!(decided[0].claimed);
        assert_eq!(pending.list().len(), 2);
        assert!(pending.take_decided().is_empty());
        let restarted = Pending::new(pending.path.clone());
        assert!(restarted.take_decided().is_empty());
        pending.complete("c2").unwrap();
        assert_eq!(pending.take_decided().len(), 0);
        assert_eq!(pending.list().len(), 1);
    }

    #[test]
    fn command_completion_is_durable_until_the_outbox_commits_it() {
        let dir = tempfile::tempdir().unwrap();
        let pending = Pending::new(dir.path().join("pending.json"));
        pending
            .hold(
                "c1",
                "run.start",
                &json!({
                    "organizationId": "org-a",
                    "missionId": "mission-a",
                    "runId": "run-a",
                    "prompt": "x"
                }),
            )
            .unwrap();
        pending.decide("c1", true).unwrap();
        assert_eq!(pending.take_decided().len(), 1);
        let completion = json!({"commandId": "c1", "ok": true, "result": {"localRunId": "r1"}});
        pending.save_completion("c1", &completion).unwrap();

        let restarted = Pending::new(pending.path.clone());
        assert!(restarted.take_decided().is_empty());
        assert_eq!(restarted.completions(), [("c1".into(), completion)]);
        restarted.complete("c1").unwrap();
        assert!(restarted.completions().is_empty());
    }

    #[test]
    fn claimed_run_start_can_recover_with_its_stable_mission_run_id() {
        let dir = tempfile::tempdir().unwrap();
        let pending = Pending::new(dir.path().join("pending.json"));
        pending
            .hold(
                "c1",
                "run.start",
                &json!({
                    "organizationId": "org-a",
                    "missionId": "mission-a",
                    "runId": "run-a",
                    "prompt": "x"
                }),
            )
            .unwrap();
        pending.decide("c1", true).unwrap();
        assert_eq!(pending.take_decided().len(), 1);

        let restarted = Pending::new(pending.path.clone());
        let retry = restarted.take_decided();
        assert_eq!(retry.len(), 1);
        assert!(retry[0].claimed);
    }
}
