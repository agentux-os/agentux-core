//! The organization's layer (protocol ADR 0021): the bundle AgentUX Command
//! applied with `catalog.apply`, kept as the exact text it sent next to the
//! revision, version and digest. The gateway writes it; the daemon reads its
//! tools and permissions, the gateway its node policy.
//!
//! The file is `$XDG_STATE_HOME/agentux/organization-catalog.json` (else
//! `~/.local/state/agentux/...`), readable by the user only, and replaced
//! whole by a rename, so a crash leaves the previous bundle or the new one.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Permissions, ToolCatalog, ToolSource};

pub const FILE_NAME: &str = "organization-catalog.json";

/// What is applied: the bundle's identity and its exact text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Stored {
    pub organization_id: String,
    pub apply_revision: u64,
    pub catalog_version: u64,
    pub sha256: String,
    /// The bundle as Command sent it.
    pub content: String,
}

/// A bundle's sections, as this node uses them. A section the bundle leaves
/// out is empty: the organization sets nothing there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Organization {
    pub tools: ToolCatalog,
    /// Command method to `allow`, `confirm` or `deny`.
    pub node_policy: BTreeMap<String, String>,
    pub permissions: Option<Permissions>,
}

impl Organization {
    /// A bundle's sections, with the tools checked as this node's catalog
    /// checks its own (from Git only, never a path on this machine).
    pub fn parse(content: &str) -> Result<Self, String> {
        let bundle: Value =
            serde_json::from_str(content).map_err(|e| format!("invalid bundle: {e}"))?;
        let tools = match bundle.get("tools") {
            None | Some(Value::Null) => ToolCatalog::default(),
            // JSON is YAML: the catalog file's parser reads it as is.
            Some(tools) => ToolCatalog::from_yaml(&tools.to_string(), ToolSource::Organization)
                .map_err(|e| format!("tools: {e}"))?,
        };
        let node_policy = match bundle.pointer("/nodePolicy/commands") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(commands) => {
                serde_json::from_value(commands.clone()).map_err(|e| format!("nodePolicy: {e}"))?
            }
        };
        let permissions = match bundle.get("permissions") {
            None | Some(Value::Null) => None,
            Some(permissions) => Some(
                serde_json::from_value(permissions.clone())
                    .map_err(|e| format!("permissions: {e}"))?,
            ),
        };
        Ok(Self {
            tools,
            node_policy,
            permissions,
        })
    }
}

/// `$XDG_STATE_HOME/agentux/organization-catalog.json`, else under
/// `~/.local/state`.
pub fn file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(base.join("agentux").join(FILE_NAME))
}

/// What is applied at `path`; `None` when nothing is.
pub fn read(path: &Path) -> Result<Option<Stored>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// The applied bundle's sections at `path`; empty when nothing is applied.
pub fn load(path: &Path) -> Result<Organization, String> {
    match read(path)? {
        Some(stored) => {
            Organization::parse(&stored.content).map_err(|e| format!("{}: {e}", path.display()))
        }
        None => Ok(Organization::default()),
    }
}

/// [`load`] at [`file`]; empty without a home directory.
pub fn load_default() -> Result<Organization, String> {
    file().map_or(Ok(Organization::default()), |path| load(&path))
}

/// Replaces what is applied at `path`: written beside it, flushed, then
/// renamed over it, readable by the user only.
pub fn write(path: &Path, stored: &Stored) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".{FILE_NAME}.{}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&temporary)?;
    out.write_all(&serde_json::to_vec_pretty(stored).map_err(io::Error::other)?)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&temporary, path)?;
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Access;

    const BUNDLE: &str = r#"{"schemaVersion":"v1","organizationId":"acme","catalogVersion":2,
        "tools":{"mcp":[{"name":"github","command":"github-mcp-server","locked":true,
            "env":{"TOKEN":{"secret":"GITHUB_TOKEN"}}}],
          "instructions":[{"name":"style","text":"Be brief."}]},
        "nodePolicy":{"commands":{"run.start":"deny"}},
        "permissions":{"default":"ask","roles":{"reviewer":{"edit":"deny"}}}}"#;

    #[test]
    fn a_bundle_becomes_the_organization_layer() {
        let org = Organization::parse(BUNDLE).unwrap();
        let github = &org.tools.mcp["github"];
        assert_eq!(github.source, ToolSource::Organization);
        assert!(github.locked, "an organization may lock its entries");
        assert_eq!(org.node_policy["run.start"], "deny");
        let permissions = org.permissions.unwrap();
        assert_eq!(permissions.default, Some(Access::Ask));
        assert_eq!(permissions.decide("reviewer", "edit").access, Access::Deny);

        let empty = Organization::parse(
            r#"{"schemaVersion":"v1","organizationId":"acme","catalogVersion":1}"#,
        )
        .unwrap();
        assert_eq!(empty, Organization::default());
    }

    #[test]
    fn an_organization_skill_never_names_a_path_here() {
        let bundle = r#"{"tools":{"skills":[{"name":"review","path":"/etc/agentux"}]}}"#;
        assert!(
            Organization::parse(bundle)
                .unwrap_err()
                .contains("never a path")
        );
    }

    #[test]
    fn what_is_applied_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(FILE_NAME);
        assert_eq!(read(&path).unwrap(), None);
        assert_eq!(load(&path).unwrap(), Organization::default());
        let stored = Stored {
            organization_id: "acme".into(),
            apply_revision: 3,
            catalog_version: 2,
            sha256: "a".repeat(64),
            content: BUNDLE.into(),
        };
        write(&path, &stored).unwrap();
        assert_eq!(read(&path).unwrap(), Some(stored.clone()));
        assert_eq!(load(&path).unwrap().node_policy["run.start"], "deny");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let newer = Stored {
            apply_revision: 4,
            ..stored
        };
        write(&path, &newer).unwrap();
        assert_eq!(read(&path).unwrap().unwrap().apply_revision, 4);
        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "no temporary file is left behind"
        );
    }
}
