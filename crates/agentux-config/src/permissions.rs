//! Tool permission policies (ADR 0021): what agents may do without asking,
//! per ACP tool category, for the project and per role.
//!
//! ```yaml
//! permissions:
//!   default: ask
//!   read: allow
//!   execute: ask
//!   roles:
//!     reviewer:
//!       edit: deny
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What happens to a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// Runs without asking.
    Allow,
    /// Waits for the human (the inbox).
    Ask,
    /// The agent is told no; the run goes on.
    Deny,
}

impl Access {
    /// `allow` < `ask` < `deny`: where two rules meet, the higher one holds.
    pub fn strictness(self) -> u8 {
        match self {
            Access::Allow => 0,
            Access::Ask => 1,
            Access::Deny => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Access::Allow => "allow",
            Access::Ask => "ask",
            Access::Deny => "deny",
        }
    }
}

/// ACP's tool call categories: what a rule can name.
pub const CATEGORIES: [&str; 9] = [
    "read", "edit", "delete", "move", "search", "execute", "fetch", "think", "other",
];

/// One level of rules: the project's, or a role's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Rules {
    /// For the categories this level does not name.
    pub default: Option<Access>,
    pub read: Option<Access>,
    pub edit: Option<Access>,
    pub delete: Option<Access>,
    #[serde(rename = "move")]
    pub move_: Option<Access>,
    pub search: Option<Access>,
    pub execute: Option<Access>,
    pub fetch: Option<Access>,
    pub think: Option<Access>,
    pub other: Option<Access>,
}

impl Rules {
    /// The rule for `category` at this level, if it names one.
    pub fn get(&self, category: &str) -> Option<Access> {
        match category {
            "read" => self.read,
            "edit" => self.edit,
            "delete" => self.delete,
            "move" => self.move_,
            "search" => self.search,
            "execute" => self.execute,
            "fetch" => self.fetch,
            "think" => self.think,
            "other" => self.other,
            _ => None,
        }
    }
}

/// The `permissions` section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Permissions {
    pub default: Option<Access>,
    pub read: Option<Access>,
    pub edit: Option<Access>,
    pub delete: Option<Access>,
    #[serde(rename = "move")]
    pub move_: Option<Access>,
    pub search: Option<Access>,
    pub execute: Option<Access>,
    pub fetch: Option<Access>,
    pub think: Option<Access>,
    pub other: Option<Access>,
    /// Role name to its own rules, which come before the project's.
    pub roles: BTreeMap<String, Rules>,
}

/// A decision and the rule that made it, for the run's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub access: Access,
    /// `permissions.roles.reviewer.edit`, `permissions.default`, or
    /// `no permissions rule` when nothing in the file applies.
    pub rule: String,
}

impl Permissions {
    fn project(&self) -> Rules {
        Rules {
            default: self.default,
            read: self.read,
            edit: self.edit,
            delete: self.delete,
            move_: self.move_,
            search: self.search,
            execute: self.execute,
            fetch: self.fetch,
            think: self.think,
            other: self.other,
        }
    }

    /// What a tool call of `category` by `role` gets: the role's rule, the
    /// project's, the role's default, the project's default, else `ask`.
    /// A category ACP did not name counts as `other`.
    pub fn decide(&self, role: &str, category: &str) -> Decided {
        self.find(role, category).unwrap_or(Decided {
            access: Access::Ask,
            rule: "no permissions rule".into(),
        })
    }

    /// [`Self::decide`] with the organization's permissions as a floor
    /// (protocol ADR 0021): when both name a rule, the stricter one; when
    /// only one does, that one; when neither does, `ask`.
    pub fn decide_with_floor(
        &self,
        organization: Option<&Permissions>,
        role: &str,
        category: &str,
    ) -> Decided {
        let floor = organization
            .and_then(|o| o.find(role, category))
            .map(|d| Decided {
                access: d.access,
                rule: format!("organization {}", d.rule),
            });
        match (floor, self.find(role, category)) {
            (Some(floor), Some(own)) if floor.access.strictness() > own.access.strictness() => {
                floor
            }
            (_, Some(own)) => own,
            (Some(floor), None) => floor,
            (None, None) => self.decide(role, category),
        }
    }

    fn find(&self, role: &str, category: &str) -> Option<Decided> {
        let category = if CATEGORIES.contains(&category) {
            category
        } else {
            "other"
        };
        let role_rules = self.roles.get(role);
        let project = self.project();
        [
            (
                role_rules.and_then(|r| r.get(category)),
                format!("permissions.roles.{role}.{category}"),
            ),
            (project.get(category), format!("permissions.{category}")),
            (
                role_rules.and_then(|r| r.default),
                format!("permissions.roles.{role}.default"),
            ),
            (self.default, "permissions.default".to_string()),
        ]
        .into_iter()
        .find_map(|(access, rule)| access.map(|access| Decided { access, rule }))
    }

    /// Whether the section says anything at all.
    pub fn is_empty(&self) -> bool {
        *self == Permissions::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(yaml: &str) -> Permissions {
        serde_saphyr::from_str(yaml).unwrap()
    }

    #[test]
    fn the_role_comes_first_then_the_project_then_the_defaults() {
        let p = policy(
            "default: deny\nread: allow\nexecute: ask\nroles:\n  reviewer:\n    edit: deny\n    default: ask\n",
        );
        let d = |role, category| {
            let d = p.decide(role, category);
            (d.access, d.rule)
        };
        assert_eq!(
            d("reviewer", "edit"),
            (Access::Deny, "permissions.roles.reviewer.edit".into())
        );
        assert_eq!(
            d("reviewer", "read"),
            (Access::Allow, "permissions.read".into())
        );
        assert_eq!(
            d("reviewer", "fetch"),
            (Access::Ask, "permissions.roles.reviewer.default".into())
        );
        assert_eq!(
            d("implementer", "fetch"),
            (Access::Deny, "permissions.default".into())
        );
        assert_eq!(
            d("implementer", "execute"),
            (Access::Ask, "permissions.execute".into())
        );
        assert_eq!(
            d("implementer", "teleport"),
            (Access::Deny, "permissions.default".into()),
            "unknown: other"
        );
    }

    #[test]
    fn without_a_policy_everything_is_asked() {
        let p = Permissions::default();
        assert!(p.is_empty());
        assert_eq!(p.decide("any", "execute").access, Access::Ask);
        assert_eq!(p.decide("any", "execute").rule, "no permissions rule");
    }

    #[test]
    fn the_organization_is_a_floor_the_project_cannot_loosen() {
        let org = policy("default: ask\nread: allow\nroles:\n  reviewer:\n    edit: deny\n");
        let d = |project: &str, role, category| {
            let d = policy(project).decide_with_floor(Some(&org), role, category);
            (d.access, d.rule)
        };
        assert_eq!(
            d("edit: allow\n", "reviewer", "edit"),
            (
                Access::Deny,
                "organization permissions.roles.reviewer.edit".into()
            ),
            "the organization's deny holds over the project's allow"
        );
        assert_eq!(
            d("read: deny\n", "implementer", "read"),
            (Access::Deny, "permissions.read".into()),
            "the project may be stricter"
        );
        assert_eq!(
            d("{}\n", "implementer", "fetch"),
            (Access::Ask, "organization permissions.default".into()),
            "only the organization names a rule"
        );
        assert_eq!(
            d("execute: allow\n", "implementer", "execute").0,
            Access::Ask,
            "the organization's default is a floor too"
        );
        assert_eq!(
            policy("read: allow\n")
                .decide_with_floor(None, "r", "read")
                .access,
            Access::Allow
        );
    }

    #[test]
    fn unknown_categories_and_decisions_are_refused() {
        assert!(serde_saphyr::from_str::<Permissions>("teleport: allow\n").is_err());
        assert!(serde_saphyr::from_str::<Permissions>("read: maybe\n").is_err());
        assert!(serde_saphyr::from_str::<Permissions>("roles:\n  r:\n    write: allow\n").is_err());
        assert_eq!(
            policy("move: allow\n").decide("r", "move").access,
            Access::Allow
        );
    }
}
