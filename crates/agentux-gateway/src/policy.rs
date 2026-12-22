//! What AgentUX Command may do on this node: `/etc/agentux/node-policy.yaml`,
//! set by whoever administers the machine. Each AUXP command method is
//! `allow` (runs), `confirm` (waits for someone at the node) or `deny`.
//!
//! ```yaml
//! commands:
//!   run.start: confirm
//!   preferences.set: deny
//! ```
//!
//! Methods the file does not name keep [`Policy::default`]'s decision;
//! methods this gateway does not know are denied. The file's `agents`
//! section is `agentuxd`'s ([`agentux_config::NodeAgents`]).
//!
//! An organization's bundle (protocol ADR 0021) may name decisions too; the
//! stricter of the two holds ([`Policy::with_organization`]). Whether this
//! node takes bundles at all (`catalog.apply`) is this file's alone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::Deserialize;

pub const SYSTEM_POLICY: &str = agentux_config::NODE_POLICY;

/// A policy's answer, and every command method with its default decision
/// (AUXP's): what does not change code or settings runs; starting runs and
/// changing preferences wait for someone at the node.
pub use auxp::policy::{DEFAULTS, Decision};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy(BTreeMap<String, Decision>, Option<PathBuf>, Vec<String>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    commands: BTreeMap<String, Decision>,
    #[serde(default)]
    #[allow(dead_code)]
    agents: agentux_config::NodeAgents,
    #[serde(default, alias = "repositoryAllowlist")]
    repository_allowlist: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self(
            DEFAULTS.iter().map(|(m, d)| (m.to_string(), *d)).collect(),
            agentux_config::organization::file(),
            Vec::new(),
        )
    }
}

impl Policy {
    /// The defaults with `path` on top; the defaults when there is no file.
    pub fn load(path: &Path) -> Result<Policy, String> {
        let policy = Policy::default();
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(policy),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The defaults with a policy file's text (YAML or JSON) on top.
    pub fn parse(text: &str) -> Result<Policy, String> {
        let mut policy = Policy::default();
        if text.trim().is_empty() {
            return Ok(policy);
        }
        let file: File =
            serde_saphyr::from_str(text).map_err(|e| format!("invalid policy: {e}"))?;
        for (method, decision) in file.commands {
            if !policy.0.contains_key(&method) {
                return Err(format!("unknown command `{method}`"));
            }
            policy.0.insert(method, decision);
        }
        for entry in file.repository_allowlist {
            let trimmed = entry.trim();
            if trimmed.is_empty()
                || trimmed.contains("..")
                || trimmed.chars().any(|c| c.is_control())
            {
                return Err(format!("invalid repository_allowlist entry `{entry}`"));
            }
            policy.2.push(trimmed.to_string());
        }
        Ok(policy)
    }

    /// Whether `repository` is permitted by `repository_allowlist`. An empty
    /// allowlist permits any repository (default behavior).
    pub fn allows_repository(&self, repository: &str) -> bool {
        if self.2.is_empty() {
            return true;
        }
        let url = repository.trim();
        if url.is_empty() || url.contains("..") || url.chars().any(|c| c.is_control()) {
            return false;
        }
        self.2.iter().any(|prefix| {
            if prefix.ends_with('/') || prefix.ends_with(':') {
                url.starts_with(prefix.as_str())
            } else {
                match url.strip_prefix(prefix.as_str()) {
                    Some("" | ".git") => true,
                    Some(rest) => rest.starts_with('/') || rest.starts_with(".git/"),
                    None => false,
                }
            }
        })
    }

    /// Configured repository URL allowlist prefixes (empty means unrestricted).
    pub fn repository_allowlist(&self) -> &[String] {
        &self.2
    }

    pub fn decide(&self, method: &str) -> Decision {
        self.0.get(method).copied().unwrap_or(Decision::Deny)
    }

    /// Where `catalog.apply` keeps the organization's layer
    /// ([`agentux_config::organization::file`] unless set).
    pub fn organization_file(&self) -> Option<&Path> {
        self.1.as_deref()
    }

    /// This policy with the organization's layer kept at `path`.
    pub fn with_organization_file(mut self, path: PathBuf) -> Policy {
        self.1 = Some(path);
        self
    }

    /// The organization's node policy over this one: per method, the
    /// stricter decision. It never decides `catalog.apply`.
    pub fn with_organization(&self, organization: &BTreeMap<String, String>) -> Policy {
        let mut policy = self.clone();
        for (method, theirs) in organization_decisions(organization) {
            if let Some(mine) = policy.0.get_mut(method) {
                *mine = stricter(*mine, theirs);
            }
        }
        policy
    }

    /// This policy when the organization's cannot be read: nothing runs
    /// without someone at the node.
    pub fn confirming_everything(&self) -> Policy {
        let mut policy = self.clone();
        for decision in policy.0.values_mut() {
            *decision = stricter(*decision, Decision::Confirm);
        }
        policy
    }

    /// The methods where this node's own decision overrides the
    /// organization's, for `catalog.apply`'s result.
    pub fn conflicts(
        &self,
        organization: &BTreeMap<String, String>,
    ) -> Vec<auxp::catalog::Conflict> {
        organization_decisions(organization)
            .filter_map(|(method, theirs)| {
                let mine = self.0.get(method).copied()?;
                (strictness(mine) > strictness(theirs)).then(|| auxp::catalog::Conflict {
                    section: "nodePolicy".into(),
                    key: method.to_string(),
                    organization: name(theirs).into(),
                    local: name(mine).into(),
                    effective: name(mine).into(),
                })
            })
            .collect()
    }

    /// Every method and its decision, for `aux node status`.
    pub fn entries(&self) -> impl Iterator<Item = (&str, Decision)> {
        self.0.iter().map(|(m, d)| (m.as_str(), *d))
    }
}

fn strictness(decision: Decision) -> u8 {
    match decision {
        Decision::Allow => 0,
        Decision::Confirm => 1,
        Decision::Deny => 2,
    }
}

fn stricter(a: Decision, b: Decision) -> Decision {
    if strictness(b) > strictness(a) { b } else { a }
}

fn name(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "allow",
        Decision::Confirm => "confirm",
        Decision::Deny => "deny",
    }
}

/// The organization's decisions this gateway reads; a word it does not know
/// counts as `confirm`, and `catalog.apply` is never the organization's.
fn organization_decisions(
    organization: &BTreeMap<String, String>,
) -> impl Iterator<Item = (&str, Decision)> {
    organization
        .iter()
        .filter(|(method, _)| method.as_str() != "catalog.apply")
        .map(|(method, decision)| {
            let decision = match decision.as_str() {
                "allow" => Decision::Allow,
                "deny" => Decision::Deny,
                _ => Decision::Confirm,
            };
            (method.as_str(), decision)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let policy = Policy::default();
        assert_eq!(policy.decide("harness.list"), Decision::Allow);
        assert_eq!(policy.decide("run.start"), Decision::Confirm);
        assert_eq!(policy.decide("shell.exec"), Decision::Deny);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-policy.yaml");
        assert_eq!(Policy::load(&path).unwrap(), Policy::default());
        fs::write(
            &path,
            "commands:\n  run.start: allow\n  limits.clear: deny\n",
        )
        .unwrap();
        let policy = Policy::load(&path).unwrap();
        assert_eq!(policy.decide("run.start"), Decision::Allow);
        assert_eq!(policy.decide("limits.clear"), Decision::Deny);
        assert_eq!(policy.decide("preferences.set"), Decision::Confirm);

        fs::write(&path, "commands:\n  shell.exec: allow\n").unwrap();
        assert!(
            Policy::load(&path)
                .unwrap_err()
                .contains("unknown command `shell.exec`")
        );
    }

    #[test]
    fn the_stricter_of_the_node_and_the_organization_holds() {
        let local =
            Policy::parse("commands:\n  limits.clear: deny\n  harness.test: allow\n").unwrap();
        let organization: BTreeMap<String, String> = [
            ("run.start", "deny"),
            ("limits.clear", "allow"),
            ("harness.test", "confirm"),
            ("catalog.apply", "allow"),
        ]
        .into_iter()
        .map(|(m, d)| (m.to_string(), d.to_string()))
        .collect();
        let effective = local.with_organization(&organization);
        assert_eq!(effective.decide("run.start"), Decision::Deny);
        assert_eq!(effective.decide("limits.clear"), Decision::Deny);
        assert_eq!(effective.decide("harness.test"), Decision::Confirm);
        assert_eq!(
            effective.decide("catalog.apply"),
            Decision::Confirm,
            "only this node decides whether it takes bundles"
        );
        let conflicts = local.conflicts(&organization);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].key, "limits.clear");
        assert_eq!(
            (
                conflicts[0].organization.as_str(),
                conflicts[0].local.as_str(),
                conflicts[0].effective.as_str()
            ),
            ("allow", "deny", "deny")
        );
        let unreadable = local.confirming_everything();
        assert_eq!(unreadable.decide("harness.list"), Decision::Confirm);
        assert_eq!(unreadable.decide("limits.clear"), Decision::Deny);
    }

    #[test]
    fn repository_allowlist_enforces_prefix_boundaries_and_rejects_traversal() {
        let unrestricted = Policy::default();
        assert!(unrestricted.allows_repository("https://github.com/any/repo.git"));

        let policy = Policy::parse(
            "repository_allowlist:\n  - https://github.com/acme/\n  - https://gitlab.example.org/core\n",
        )
        .unwrap();
        assert!(policy.allows_repository("https://github.com/acme/app.git"));
        assert!(policy.allows_repository("https://gitlab.example.org/core"));
        assert!(policy.allows_repository("https://gitlab.example.org/core.git"));
        assert!(policy.allows_repository("https://gitlab.example.org/core/service.git"));
        assert!(!policy.allows_repository("https://github.com/acme-evil/app.git"));
        assert!(!policy.allows_repository("https://gitlab.example.org/core-evil/service.git"));
        assert!(!policy.allows_repository("https://github.com/acme/../other/app.git"));
        assert!(!policy.allows_repository("https://example.org/acme/app.git"));

        let camel = Policy::parse("repositoryAllowlist:\n  - https://github.com/org/\n").unwrap();
        assert!(camel.allows_repository("https://github.com/org/repo"));
        assert!(!camel.allows_repository("https://github.com/other/repo"));

        assert!(Policy::parse("repository_allowlist:\n  - \"\"\n").is_err());
        assert!(Policy::parse("repository_allowlist:\n  - https://github.com/a/../b\n").is_err());
    }
}
