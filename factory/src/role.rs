//! Roles: what an operator lets a connection do.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// One thing a connection may be trusted to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Claims work and builds it.
    Builder,
    /// Claims reviews of work it never held, and delivers verdicts.
    Reviewer,
    /// Reports what the tests said, and may record a merge.
    Ci,
    /// Decides what nobody else may: escalations, overrides, merges.
    Human,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Builder, Role::Reviewer, Role::Ci, Role::Human];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Builder => "builder",
            Role::Reviewer => "reviewer",
            Role::Ci => "ci",
            Role::Human => "human",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Role, String> {
        Role::ALL
            .into_iter()
            .find(|role| role.as_str() == s.trim())
            .ok_or_else(|| {
                format!("unknown role {s:?}; the roles are builder, reviewer, ci and human")
            })
    }
}

/// The roles one connection holds. A worker may build and review — just
/// never review what it built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roles(BTreeSet<Role>);

impl Roles {
    pub fn new(roles: impl IntoIterator<Item = Role>) -> Roles {
        Roles(roles.into_iter().collect())
    }

    pub fn has(&self, role: Role) -> bool {
        self.0.contains(&role)
    }

    pub fn any(&self, roles: &[Role]) -> bool {
        roles.iter().any(|role| self.has(*role))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Role> + '_ {
        self.0.iter().copied()
    }
}

impl fmt::Display for Roles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("no role");
        }
        let names: Vec<&str> = self.0.iter().map(|r| r.as_str()).collect();
        f.write_str(&names.join("+"))
    }
}

/// "a builder", "a ci or human" — for refusals.
pub fn needed(roles: &[Role]) -> String {
    let names: Vec<&str> = roles.iter().map(|r| r.as_str()).collect();
    match names.as_slice() {
        [one] => format!("the {one} role"),
        _ => format!("one of the {} roles", names.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_parse_by_name_and_refuse_anything_else() {
        assert_eq!("reviewer".parse::<Role>().unwrap(), Role::Reviewer);
        assert!("admin".parse::<Role>().is_err());
    }

    #[test]
    fn a_role_set_prints_in_a_stable_order() {
        let roles = Roles::new([Role::Reviewer, Role::Builder]);
        assert_eq!(roles.to_string(), "builder+reviewer");
        assert_eq!(Roles::default().to_string(), "no role");
    }
}
