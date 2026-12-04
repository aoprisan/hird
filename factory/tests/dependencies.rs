//! F4: in the factory, a dependency clears only once it is merged — not when
//! it is built, and not when it is approved.

mod common;

use common::*;
use hird::error::Error;
use hird::model::Clearance;
use hird::repo::ProjectScope;
use hird_factory::transitions::Action;
use hird_factory::{Role, Stage};

/// A work task filed with dependencies on `on`.
fn dependent(world: &World, on: &[i64]) -> i64 {
    let seq = world
        .db
        .tasks()
        .create(PROJECT, "build on it", "the brief", 0, "cli")
        .unwrap()
        .seq;
    for &dep in on {
        world.db.deps().add(seq, dep, "cli").unwrap();
    }
    seq
}

fn claim(world: &World, seq: i64) -> hird::error::Result<()> {
    attempt(world, seq, Action::Claim, Role::Builder)
}

fn refusal(world: &World, seq: i64) -> String {
    match claim(world, seq).unwrap_err() {
        Error::Gated { reason, .. } => reason,
        other => panic!("expected the factory to hold task {seq}, got: {other}"),
    }
}

#[test]
fn a_dependent_waits_through_built_and_approved_and_clears_once_merged() {
    let world = World::new();
    let dep = world.work_at(Stage::Ready);
    let next = dependent(&world, &[dep]);

    claim(&world, dep).unwrap();
    attempt(&world, dep, Action::Complete, Role::Builder).unwrap();
    assert_eq!(world.stage(dep), Stage::Built);
    assert!(refusal(&world, next).contains("not merged"));

    attempt(&world, dep, Action::ReportPass, Role::Ci).unwrap();
    attempt(&world, dep, Action::ClaimReview, Role::Reviewer).unwrap();
    attempt(&world, dep, Action::Uphold, Role::Reviewer).unwrap();
    assert_eq!(world.stage(dep), Stage::Approved);
    assert!(refusal(&world, next).contains("not merged"));

    attempt(&world, dep, Action::Merge, Role::Ci).unwrap();
    assert_eq!(world.stage(dep), Stage::Merged);
    claim(&world, next).unwrap();
    assert_eq!(world.stage(next), Stage::Claimed);
}

#[test]
fn the_refusal_names_every_unmerged_dependency_and_only_those() {
    let world = World::new();
    let merged = world.work_at(Stage::Merged);
    let built = world.work_at(Stage::Built);
    let approved = world.work_at(Stage::Approved);
    let next = dependent(&world, &[merged, built, approved]);

    let reason = refusal(&world, next);
    assert!(
        reason.contains(&format!("{built} (build the thing)")),
        "{reason}"
    );
    assert!(
        reason.contains(&format!("{approved} (build the thing)")),
        "{reason}"
    );
    assert!(!reason.contains(&format!("{merged} (")), "{reason}");
    assert!(reason.contains("clears only once it is merged"), "{reason}");
}

/// Core's own rule still answers first: a dependency nobody has finished is
/// a blocker, as it is without a factory.
#[test]
fn an_unfinished_dependency_is_still_core_s_blocker() {
    let world = World::new();
    let dep = world.work_at(Stage::Claimed);
    let next = dependent(&world, &[dep]);
    let err = claim(&world, next).unwrap_err();
    assert!(matches!(err, Error::Blocked { .. }), "{err}");
}

#[test]
fn task_next_routes_around_work_waiting_on_an_unmerged_dependency() {
    let world = World::new();
    let dep = world.work_at(Stage::Approved);
    let held = dependent(&world, &[dep]);
    let free = world.work_at(Stage::Ready);
    let gate = world.gate(&[Role::Builder]);

    let dispatch = tasks(&world, &gate)
        .claim_next(
            actor(Role::Builder),
            TTL,
            &ProjectScope::resolve(PROJECT, false),
            false,
            Clearance::Done,
        )
        .unwrap();
    assert_eq!(dispatch.claim.unwrap().task.seq, free);
    let (gated, reason) = dispatch
        .gated
        .iter()
        .find(|(seq, _)| *seq == held)
        .expect("the held task is reported as gated");
    assert_eq!(*gated, held);
    assert!(reason.contains("not merged"), "{reason}");
}

/// Merges are append-only, so "merged" must mean this round of work was
/// merged — work reopened and built again is not in until it is merged again,
/// and what depends on it waits again.
#[test]
fn merged_work_reopened_and_rebuilt_is_not_merged_until_merged_again() {
    let world = World::new();
    let dep = world.work_at(Stage::Merged);
    let next = dependent(&world, &[dep]);

    attempt(&world, dep, Action::Reopen, Role::Human).unwrap();
    assert_eq!(world.stage(dep), Stage::Ready);
    claim(&world, dep).unwrap();
    attempt(&world, dep, Action::Complete, Role::Builder).unwrap();
    assert_eq!(world.stage(dep), Stage::Built);
    assert!(refusal(&world, next).contains("not merged"));

    attempt(&world, dep, Action::ReportPass, Role::Ci).unwrap();
    attempt_as(
        &world,
        dep,
        Action::ClaimReview,
        &[Role::Reviewer],
        "copilot:r2",
    )
    .unwrap();
    attempt_as(&world, dep, Action::Uphold, &[Role::Reviewer], "copilot:r2").unwrap();
    attempt(&world, dep, Action::Merge, Role::Ci).unwrap();
    assert_eq!(world.stage(dep), Stage::Merged);
    claim(&world, next).unwrap();
}

#[test]
fn the_board_says_what_each_task_waits_on() {
    let world = World::new();
    let merged = world.work_at(Stage::Merged);
    let built = world.work_at(Stage::Built);
    let next = dependent(&world, &[merged, built]);

    let board = world.factory().board(Some(PROJECT)).unwrap();
    let row = |seq| board.iter().find(|r| r.seq == seq).unwrap();
    assert_eq!(row(next).waiting_on, vec![built]);
    assert!(row(merged).waiting_on.is_empty());
}

#[test]
fn a_dependency_cycle_is_still_refused() {
    let world = World::new();
    let a = world.work_at(Stage::Ready);
    let b = dependent(&world, &[a]);
    let c = dependent(&world, &[b]);
    let err = world.db.deps().add(a, c, "cli").unwrap_err();
    assert!(err.to_string().contains("cycle"), "{err}");
}

/// A merge and claims of its dependent race on separate connections. Whatever
/// the order, a claim wins only against a committed merge, and at most one
/// claim wins.
#[test]
fn claims_racing_a_merge_win_only_after_it_and_only_once() {
    for _ in 0..8 {
        let (_dir, path) = file_world();
        let (dep, next) = {
            let world = World::on(&path);
            let dep = world.work_at(Stage::Approved);
            (dep, dependent(&world, &[dep]))
        };
        let results = race(&path, 5, move |world, i| {
            if i == 0 {
                attempt(world, dep, Action::Merge, Role::Ci).map(|_| "merged")
            } else {
                attempt_as(
                    world,
                    next,
                    Action::Claim,
                    &[Role::Builder],
                    &format!("claude-code:b{i}"),
                )
                .map(|_| "claimed")
            }
        });
        assert!(results[0].is_ok(), "the merge must go through");
        let claims = results[1..].iter().filter(|r| r.is_ok()).count();
        assert!(claims <= 1, "{claims} claims won");

        let world = World::on(&path);
        assert_eq!(world.stage(dep), Stage::Merged);
        // A winner's claim was written after the merge. The trail's own
        // order says so; the clock cannot, since a claim stamps its time
        // before it waits for the lock.
        if claims == 1 {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let order = |seq: i64, kind: &str| -> i64 {
                conn.query_row(
                    "SELECT e.rowid FROM task_events e JOIN tasks t ON t.id = e.task_id
                     WHERE t.seq = ?1 AND e.kind = ?2",
                    rusqlite::params![seq, kind],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert!(order(next, "claimed") > order(dep, "merged"));
        } else {
            claim(&world, next).unwrap();
        }
    }
}
