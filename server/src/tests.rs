//! The server's own behaviour: who gets in, and as whom.

use crate::roster::Roster;

/// A roster with one worker, for tests that only care about the HTTP edge.
fn one_worker() -> Roster {
    Roster::parse(
        r#"
project = "/srv/acme"
[[worker]]
token = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
identity = "ana"
"#,
    )
    .unwrap()
}

/// The roster is the whole authorization story, so the thing worth pinning is
/// that a token resolves to exactly one person and nothing else does.
#[test]
fn only_a_rostered_token_names_anybody() {
    let roster = one_worker();
    assert_eq!(
        roster
            .worker("aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap()
            .identity,
        "ana"
    );
    assert!(roster.worker("").is_none());
    assert!(roster.worker("aaaaaaaaaaaaaaaaaaaaaaaaaaa").is_none());
    assert!(roster
        .worker("Bearer aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .is_none());
}

fn factory_roster(extra: &str) -> anyhow::Result<Roster> {
    Roster::parse(&format!(
        r#"
project = "/srv/acme"
{extra}
"#
    ))
}

#[test]
fn a_roster_without_roles_runs_no_factory() {
    assert!(one_worker().factory().is_none());
    assert!(one_worker()
        .worker("aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .unwrap()
        .roles
        .is_empty());
}

#[test]
fn roles_and_the_model_come_from_the_roster() {
    let roster = factory_roster(
        r#"
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
harness = "claude-code"
roles = ["builder", "reviewer"]
model = "some-model-1"
"#,
    )
    .unwrap();
    let worker = roster.worker("bbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
    assert_eq!(worker.roles.to_string(), "builder+reviewer");
    assert_eq!(worker.model.as_deref(), Some("some-model-1"));
    // Any role turns the factory on, with the approved defaults.
    assert_eq!(roster.factory().unwrap().max_attempts, 3);
}

#[test]
fn a_builder_or_reviewer_must_pin_its_harness() {
    for role in ["builder", "reviewer"] {
        let err = factory_roster(&format!(
            r#"
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
roles = ["{role}"]
"#
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("pins no harness"), "{role}: {err}");
    }
    // CI and humans do not review, so need not pin one.
    factory_roster(
        r#"
[[worker]]
token = "cccccccccccccccccccccccccccc"
identity = "ci"
roles = ["ci"]
"#,
    )
    .unwrap();
}

#[test]
fn an_unknown_role_or_policy_key_is_refused() {
    let err = factory_roster(
        r#"
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
harness = "codex"
roles = ["admin"]
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown role"), "{err}");
    assert!(factory_roster(
        r#"
[factory]
max_attempt = 2
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
"#,
    )
    .is_err());
}

#[test]
fn a_factory_table_sets_the_policy() {
    let roster = factory_roster(
        r#"
[factory]
max_attempts = 5
require_ci_before_review = true
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
"#,
    )
    .unwrap();
    let policy = roster.factory().unwrap();
    assert_eq!(policy.max_attempts, 5);
    assert!(policy.require_ci_before_review);
}
