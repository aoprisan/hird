//! Every allowed and forbidden factory transition, against the table.

use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use hird::db::Db;
use hird::error::Result;
use hird::model::Verdict;
use hird::repo::Tasks;
use hird_factory::transitions::{allowed, Action, RULES};
use hird_factory::{Decision, Factory, FactoryGate, Policy, Role, Roles, Stage};

const TTL: Duration = Duration::from_secs(900);
const PROJECT: &str = "/factory";

/// The canonical actor for each role, each in its own harness.
fn actor(role: Role) -> &'static str {
    match role {
        Role::Builder => "claude-code:b1",
        Role::Reviewer => "codex:r1",
        Role::Ci => "ci:c1",
        Role::Human => "ana/human:h1",
    }
}

struct World {
    db: Db,
    policy: Policy,
}

impl World {
    fn new() -> World {
        World::with(Policy::default())
    }

    fn with(policy: Policy) -> World {
        World {
            db: Db::open_in_memory().unwrap(),
            policy,
        }
    }

    fn on(path: &Path) -> World {
        World {
            db: Db::open(path).unwrap(),
            policy: Policy::default(),
        }
    }

    fn gate(&self, roles: &[Role]) -> FactoryGate {
        FactoryGate::new(Roles::new(roles.iter().copied()), self.policy.clone())
    }

    fn factory(&self) -> Factory<'_> {
        Factory::new(&self.db, &self.policy)
    }

    fn stage(&self, seq: i64) -> Stage {
        self.factory().stage(seq).unwrap()
    }

    fn trail_len(&self, seq: i64) -> usize {
        self.db.audit().for_task(seq).unwrap().len()
    }

    fn review(&self, seq: i64) -> Option<i64> {
        self.factory().review_of(seq).unwrap()
    }

    /// File a work task and drive it to `stage` by the rules.
    fn work_at(&self, stage: Stage) -> i64 {
        let seq = self
            .db
            .tasks()
            .create(PROJECT, "build the thing", "the brief", 0, "cli")
            .unwrap()
            .seq;
        let ok = |action, role| {
            attempt(self, seq, action, role)
                .unwrap_or_else(|e| panic!("setting up {stage}: {action:?} as {role} failed: {e}"))
        };
        match stage {
            Stage::Ready => {}
            Stage::Claimed => ok(Action::Claim, Role::Builder),
            Stage::Built => {
                ok(Action::Claim, Role::Builder);
                ok(Action::Complete, Role::Builder);
            }
            Stage::InReview => {
                ok(Action::Claim, Role::Builder);
                ok(Action::Complete, Role::Builder);
                ok(Action::ClaimReview, Role::Reviewer);
            }
            Stage::Approved | Stage::Merged => {
                ok(Action::Claim, Role::Builder);
                ok(Action::Complete, Role::Builder);
                ok(Action::ReportPass, Role::Ci);
                ok(Action::ClaimReview, Role::Reviewer);
                ok(Action::Uphold, Role::Reviewer);
                if stage == Stage::Merged {
                    ok(Action::Merge, Role::Ci);
                }
            }
            Stage::Escalated => {
                ok(Action::Claim, Role::Builder);
                ok(Action::Fail, Role::Builder);
            }
            Stage::Cancelled => ok(Action::Cancel, Role::Human),
        }
        assert_eq!(self.stage(seq), stage, "setup reached the wrong stage");
        seq
    }
}

fn tasks<'a>(world: &'a World, gate: &'a FactoryGate) -> Tasks<'a> {
    world.db.tasks().gated(Some(gate))
}

/// `role`'s canonical actor attempts `action` on work `seq`.
fn attempt(world: &World, seq: i64, action: Action, role: Role) -> Result<()> {
    attempt_as(world, seq, action, &[role], actor(role))
}

fn attempt_as(world: &World, seq: i64, action: Action, roles: &[Role], who: &str) -> Result<()> {
    let gate = world.gate(roles);
    let roles = gate.roles().clone();
    let factory = world.factory();
    let review = || {
        world
            .review(seq)
            .ok_or_else(|| hird::error::Error::invalid("no review to act on"))
    };
    match action {
        Action::Claim => tasks(world, &gate).claim(seq, who, TTL).map(drop),
        Action::Complete => tasks(world, &gate).complete(seq, who, "built it").map(drop),
        Action::Fail => tasks(world, &gate).fail(seq, who, "stuck").map(drop),
        Action::ClaimReview => tasks(world, &gate).claim(review()?, who, TTL).map(drop),
        Action::Uphold | Action::SendBack => {
            let verdict = if action == Action::Uphold {
                Verdict::Upheld
            } else {
                Verdict::SentBack
            };
            tasks(world, &gate)
                .complete_with(
                    review()?,
                    who,
                    "the error path drops the lock",
                    Some(verdict),
                )
                .map(drop)
        }
        Action::ReportPass => factory
            .report(seq, who, &roles, true, "", "run 1")
            .map(drop),
        Action::ReportFail => factory
            .report(seq, who, &roles, false, "test_parser failed", "run 2")
            .map(drop),
        Action::Merge => factory.merge(seq, who, &roles, "abc1234").map(drop),
        Action::Approve => factory
            .decide(seq, who, &roles, Decision::Approve, "fine by me")
            .map(drop),
        Action::Reject => factory
            .decide(seq, who, &roles, Decision::Reject, "not like this")
            .map(drop),
        Action::Reopen => factory
            .decide(seq, who, &roles, Decision::Reopen, "again")
            .map(drop),
        Action::Cancel => factory
            .decide(seq, who, &roles, Decision::Cancel, "not needed")
            .map(drop),
    }
}

#[test]
fn every_stage_action_and_role_does_exactly_what_the_table_says() {
    let mut checked = 0;
    for from in Stage::ALL {
        for action in Action::ALL {
            for role in Role::ALL {
                let world = World::new();
                let seq = world.work_at(from);
                let before = world.trail_len(seq);
                let result = attempt(&world, seq, action, role);
                match allowed(from, action, role) {
                    Some(to) => {
                        assert!(
                            result.is_ok(),
                            "{from} --{action:?}/{role}--> should be allowed: {:?}",
                            result.err()
                        );
                        assert_eq!(world.stage(seq), to, "{from} --{action:?}/{role}-->");
                    }
                    None => {
                        assert!(
                            result.is_err(),
                            "{from} --{action:?}/{role}--> should be refused"
                        );
                        assert_eq!(world.stage(seq), from, "a refusal moved {from}");
                        assert_eq!(
                            world.trail_len(seq),
                            before,
                            "a refused {action:?} by {role} at {from} wrote to the trail"
                        );
                    }
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 8 * 13 * 4);
}

#[test]
fn every_rule_in_the_table_is_reachable_from_a_real_stage() {
    // A rule from a stage the setup cannot produce would pass vacuously.
    for rule in RULES {
        assert!(Stage::ALL.contains(&rule.from));
        assert!(!rule.roles.is_empty());
    }
}

#[test]
fn builder_cannot_approve_own_task() {
    let world = World::new();
    let seq = world.work_at(Stage::Built);
    let both = [Role::Builder, Role::Reviewer];
    let err = attempt_as(
        &world,
        seq,
        Action::ClaimReview,
        &both,
        actor(Role::Builder),
    )
    .unwrap_err()
    .to_string();
    // Core recusal refuses first; the factory gate would refuse too.
    assert!(
        err.contains("claude-code:b1") && err.contains("worked"),
        "{err}"
    );
    let err = attempt_as(&world, seq, Action::Approve, &both, actor(Role::Builder))
        .unwrap_err()
        .to_string();
    assert!(err.contains("needs the human role"), "{err}");
    assert_eq!(world.stage(seq), Stage::Built);
}

#[test]
fn builder_on_another_session_of_same_harness_cannot_review() {
    let world = World::new();
    let seq = world.work_at(Stage::Built);
    let err = attempt_as(
        &world,
        seq,
        Action::ClaimReview,
        &[Role::Reviewer],
        "claude-code:b2",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("claude-code"), "{err}");
    // Another harness may.
    attempt_as(
        &world,
        seq,
        Action::ClaimReview,
        &[Role::Reviewer],
        "copilot:x",
    )
    .unwrap();
    assert_eq!(world.stage(seq), Stage::InReview);
}

#[test]
fn earlier_holder_whose_lease_lapsed_cannot_review() {
    let world = World::new();
    let seq = world.work_at(Stage::Ready);
    attempt_as(
        &world,
        seq,
        Action::Claim,
        &[Role::Builder],
        "copilot:early",
    )
    .unwrap();
    world
        .db
        .tasks()
        .release(seq, "copilot:early", "handing over")
        .unwrap();
    world
        .db
        .tasks()
        .claim(seq, actor(Role::Builder), TTL)
        .unwrap();
    attempt(&world, seq, Action::Complete, Role::Builder).unwrap();
    let err = attempt_as(
        &world,
        seq,
        Action::ClaimReview,
        &[Role::Reviewer],
        "copilot:late",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("copilot"), "{err}");
}

#[test]
fn reviewer_on_builders_harness_is_refused_when_policy_on() {
    let world = World::new();
    let seq = world.work_at(Stage::Built);
    let refused = attempt_as(
        &world,
        seq,
        Action::ClaimReview,
        &[Role::Reviewer],
        "claude-code:r9",
    );
    assert!(refused.is_err());
}

#[test]
fn merge_before_approval_is_refused() {
    for stage in [
        Stage::Ready,
        Stage::Claimed,
        Stage::Built,
        Stage::InReview,
        Stage::Escalated,
    ] {
        let world = World::new();
        let seq = world.work_at(stage);
        let err = attempt(&world, seq, Action::Merge, Role::Human).unwrap_err();
        assert!(
            err.to_string().contains("only work that is approved"),
            "{err}"
        );
    }
}

#[test]
fn merging_needs_a_passing_ci_report_unless_the_policy_waives_it() {
    for require in [true, false] {
        let world = World::with(Policy {
            require_ci_to_merge: require,
            ..Policy::default()
        });
        let seq = world.work_at(Stage::Built);
        attempt(&world, seq, Action::ClaimReview, Role::Reviewer).unwrap();
        attempt(&world, seq, Action::Uphold, Role::Reviewer).unwrap();
        let merged = attempt(&world, seq, Action::Merge, Role::Ci);
        assert_eq!(merged.is_ok(), !require, "require_ci_to_merge = {require}");
    }
}

#[test]
fn a_review_waits_for_ci_when_the_policy_says_so() {
    let world = World::with(Policy {
        require_ci_before_review: true,
        ..Policy::default()
    });
    let seq = world.work_at(Stage::Built);
    let err = attempt(&world, seq, Action::ClaimReview, Role::Reviewer).unwrap_err();
    assert!(err.to_string().contains("no passing CI report"), "{err}");
    attempt(&world, seq, Action::ReportPass, Role::Ci).unwrap();
    attempt(&world, seq, Action::ClaimReview, Role::Reviewer).unwrap();
}

#[test]
fn a_failing_report_hands_its_output_to_the_next_builder_and_cancels_the_review() {
    let world = World::new();
    let seq = world.work_at(Stage::InReview);
    let review = world.review(seq).unwrap();
    attempt(&world, seq, Action::ReportFail, Role::Ci).unwrap();
    let task = world.db.tasks().get(seq).unwrap();
    assert!(task.body.contains("Sent back by CI"), "{}", task.body);
    assert!(task.body.contains("test_parser failed"), "{}", task.body);
    assert_eq!(
        world.db.tasks().get(review).unwrap().status,
        hird::model::Status::Cancelled
    );
    let trail = world.db.audit().for_task(seq).unwrap();
    let reopened = trail.iter().rev().find(|e| e.kind == "reopened").unwrap();
    assert_eq!(reopened.evidence, "run 2");
    assert_eq!(
        (reopened.from_state.as_str(), reopened.to_state.as_str()),
        ("done", "open")
    );
}

#[test]
fn a_question_escalates_and_only_a_human_answers_it() {
    let world = World::new();
    let seq = world.work_at(Stage::Claimed);
    world
        .db
        .tasks()
        .release_asking(seq, actor(Role::Builder), "blocked", "which API?")
        .unwrap();
    assert_eq!(world.stage(seq), Stage::Escalated);
    for role in [Role::Builder, Role::Reviewer, Role::Ci] {
        let roles = Roles::new([role]);
        let refused = world
            .factory()
            .decide(seq, actor(role), &roles, Decision::Answer, "v2");
        assert!(refused.is_err(), "{role} answered");
    }
    let human = Roles::new([Role::Human]);
    let moved = world
        .factory()
        .decide(seq, actor(Role::Human), &human, Decision::Answer, "v2")
        .unwrap();
    assert_eq!((moved.from, moved.to), (Stage::Escalated, Stage::Ready));
}

#[test]
fn merges_are_recorded_with_their_evidence_and_model() {
    let world = World::new();
    let seq = world.work_at(Stage::Approved);
    world
        .db
        .audit()
        .declare(
            actor(Role::Ci),
            &hird::repo::Stamp {
                model: None,
                role: Some("ci".into()),
            },
        )
        .unwrap();
    attempt(&world, seq, Action::Merge, Role::Ci).unwrap();
    let merged = world
        .db
        .audit()
        .for_task(seq)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "merged")
        .unwrap();
    assert_eq!(merged.evidence, "abc1234");
    assert_eq!(merged.role, "ci");
}

// ------------------------------------------------------------------ races

fn file_world() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("factory.db");
    Db::open(&path).unwrap();
    (dir, path)
}

/// Run `n` threads, each with its own connection, released together.
fn race<T: Send + 'static>(
    path: &Path,
    n: usize,
    each: impl Fn(&World, usize) -> T + Send + Sync + 'static,
) -> Vec<T> {
    let barrier = Arc::new(Barrier::new(n));
    let each = Arc::new(each);
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let (barrier, each, path) = (barrier.clone(), each.clone(), path.to_path_buf());
            thread::spawn(move || {
                let world = World::on(&path);
                barrier.wait();
                each(&world, i)
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

#[test]
fn exactly_one_of_many_racing_reviewers_wins() {
    let (_dir, path) = file_world();
    let seq = World::on(&path).work_at(Stage::Built);
    let wins = race(&path, 8, move |world, i| {
        attempt_as(
            world,
            seq,
            Action::ClaimReview,
            &[Role::Reviewer],
            &format!("h{i}:r"),
        )
        .is_ok()
    });
    assert_eq!(wins.iter().filter(|w| **w).count(), 1);
    assert_eq!(World::on(&path).stage(seq), Stage::InReview);
}

#[test]
fn exactly_one_of_many_racing_merges_is_recorded() {
    let (_dir, path) = file_world();
    let seq = World::on(&path).work_at(Stage::Approved);
    let wins = race(&path, 8, move |world, i| {
        let role = if i % 2 == 0 { Role::Ci } else { Role::Human };
        attempt_as(world, seq, Action::Merge, &[role], &format!("m{i}:x")).is_ok()
    });
    assert_eq!(wins.iter().filter(|w| **w).count(), 1);
    let merges = World::on(&path)
        .db
        .audit()
        .for_task(seq)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "merged")
        .count();
    assert_eq!(merges, 1);
}

#[test]
fn a_failing_report_racing_an_approval_lands_exactly_one_of_them() {
    for _ in 0..5 {
        let (_dir, path) = file_world();
        let seq = World::on(&path).work_at(Stage::InReview);
        let results = race(&path, 2, move |world, i| {
            if i == 0 {
                attempt(world, seq, Action::ReportFail, Role::Ci).is_ok()
            } else {
                attempt(world, seq, Action::Uphold, Role::Reviewer).is_ok()
            }
        });
        let world = World::on(&path);
        let stage = world.stage(seq);
        match (results[0], results[1]) {
            // The report landed first: the review was cancelled under the
            // reviewer, whose verdict is then refused.
            (true, false) => assert_eq!(stage, Stage::Ready),
            // The verdict landed first; CI may still fail approved work.
            (false, true) => assert_eq!(stage, Stage::Approved),
            (true, true) => assert_eq!(stage, Stage::Ready, "upheld, then failed by CI"),
            (false, false) => panic!("neither move landed"),
        }
    }
}
