//! The factory's knobs, read from the `[factory]` table of the server config.

use serde::Deserialize;

/// How strict the factory is.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// A reviewer's harness must differ from the harness of every hand that
    /// held the work. Core recusal already bars by harness; this is the
    /// factory saying so itself, so the rule holds even for a review a human
    /// filed by hand without a recusal edge.
    pub reviewer_harness_differs: bool,
    /// After this many rejected attempts the work escalates to a human.
    /// Zero turns escalation off.
    pub max_attempts: u32,
    /// A merge needs the latest CI report on the work to be a pass.
    pub require_ci_to_merge: bool,
    /// A review may only be claimed once CI has passed the work.
    pub require_ci_before_review: bool,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            reviewer_harness_differs: true,
            max_attempts: 3,
            require_ci_to_merge: true,
            require_ci_before_review: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_approved_ones() {
        let policy = Policy::default();
        assert!(policy.reviewer_harness_differs);
        assert_eq!(policy.max_attempts, 3);
        assert!(policy.require_ci_to_merge);
        assert!(!policy.require_ci_before_review);
    }

    #[test]
    fn a_partial_table_keeps_the_other_defaults_and_typos_are_refused() {
        let policy: Policy = toml::from_str("max_attempts = 5").unwrap();
        assert_eq!(policy.max_attempts, 5);
        assert!(policy.require_ci_to_merge);
        assert!(toml::from_str::<Policy>("max_attempt = 5").is_err());
    }
}
