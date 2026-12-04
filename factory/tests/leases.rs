//! Leases in the factory: a claim lives only as long as its heartbeat, a
//! lapsed claim puts the work back where it was before the claim, and a lapse
//! is not a rejection.
//!
//! Every test here runs on a file database so a second connection can age a
//! lease the way the clock would, by moving `lease_expires_at` into the past.
//! Nothing sleeps.

mod common;

use std::path::Path;

use common::*;
use hird_factory::transitions::Action;
use hird_factory::{Role, Stage};

/// Make the lease on `seq` one the clock has already passed.
fn lapse(path: &Path, seq: i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let changed = conn
        .execute(
            "UPDATE tasks SET lease_expires_at = '2000-01-01T00:00:00Z'
             WHERE seq = ?1 AND lease_expires_at IS NOT NULL",
            [seq],
        )
        .unwrap();
    assert_eq!(changed, 1, "task {seq} holds no lease to lapse");
}

fn sweep(world: &World) -> Vec<i64> {
    world.db.tasks().sweep_leases().unwrap().expired
}

fn kinds(world: &World, seq: i64) -> Vec<String> {
    world
        .db
        .audit()
        .for_task(seq)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

#[test]
fn a_lapsed_build_lease_returns_the_work_to_ready() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::Claimed);
    lapse(&path, seq);
    assert_eq!(sweep(&world), vec![seq]);
    assert_eq!(world.stage(seq), Stage::Ready);
    let last = world.db.audit().for_task(seq).unwrap().pop().unwrap();
    assert_eq!(last.kind, "lease_expired");
    assert_eq!(
        (last.from_state.as_str(), last.to_state.as_str()),
        ("claimed", "open")
    );
}

#[test]
fn a_lapsed_review_lease_returns_the_work_to_built() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::InReview);
    let review = world.review(seq).unwrap();
    lapse(&path, review);
    assert_eq!(sweep(&world), vec![review]);
    assert_eq!(world.stage(seq), Stage::Built);
    // The review is still the work's review, and still barred to its author.
    assert_eq!(world.review(seq), Some(review));
    assert!(attempt(&world, seq, Action::ClaimReview, Role::Builder).is_err());
    // Any eligible reviewer may take it up — the one whose lease lapsed too.
    attempt(&world, seq, Action::ClaimReview, Role::Reviewer).unwrap();
    assert_eq!(world.stage(seq), Stage::InReview);
}

#[test]
fn a_lapse_is_not_a_rejection() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::Claimed);
    let body = world.db.tasks().get(seq).unwrap().body;
    lapse(&path, seq);
    sweep(&world);
    // Nothing judged the work: no findings in the brief, no verdict, no
    // report, and the builder whose lease lapsed may simply take it again.
    assert_eq!(world.db.tasks().get(seq).unwrap().body, body);
    assert!(world.db.verdicts().for_task(seq).unwrap().is_empty());
    assert!(
        world.db.attempts().for_task(seq).unwrap().is_empty(),
        "a lapse counted as an attempt"
    );
    let trail = kinds(&world, seq);
    assert!(
        !trail.iter().any(|k| k == "reported" || k == "reopened"),
        "{trail:?}"
    );
    attempt(&world, seq, Action::Claim, Role::Builder).unwrap();
    assert_eq!(world.stage(seq), Stage::Claimed);
}

#[test]
fn the_holder_whose_lease_lapsed_cannot_finish_the_work() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::Claimed);
    lapse(&path, seq);
    let err = attempt(&world, seq, Action::Complete, Role::Builder).unwrap_err();
    assert!(err.to_string().contains("claim"), "{err}");
    assert_eq!(world.stage(seq), Stage::Ready);
}

#[test]
fn a_heartbeat_moves_the_lease_forward_and_keeps_the_claim() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::Claimed);
    let before = world.db.tasks().get(seq).unwrap().lease_expires_at.unwrap();
    world
        .db
        .tasks()
        .update(seq, actor(Role::Builder), true, "still going", TTL)
        .unwrap();
    let after = world.db.tasks().get(seq).unwrap().lease_expires_at.unwrap();
    assert!(after >= before, "{after} < {before}");
    assert!(sweep(&world).is_empty());
    assert_eq!(world.stage(seq), Stage::Claimed);
    assert!(kinds(&world, seq).iter().any(|k| k == "lease_renewed"));
}

#[test]
fn a_review_heartbeat_keeps_the_work_in_review() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::InReview);
    let review = world.review(seq).unwrap();
    world
        .db
        .tasks()
        .update(review, actor(Role::Reviewer), true, "reading", TTL)
        .unwrap();
    assert!(sweep(&world).is_empty());
    assert_eq!(world.stage(seq), Stage::InReview);
}

// ------------------------------------------------------------------ races

#[test]
fn builders_racing_for_lapsed_work_have_exactly_one_winner_and_one_expiry() {
    let (_dir, path) = file_world();
    let seq = World::on(&path).work_at(Stage::Claimed);
    lapse(&path, seq);
    let wins = race(&path, 8, move |world, i| {
        attempt_as(
            world,
            seq,
            Action::Claim,
            &[Role::Builder],
            &format!("h{i}:b"),
        )
        .is_ok()
    });
    assert_eq!(wins.iter().filter(|w| **w).count(), 1);
    let world = World::on(&path);
    assert_eq!(world.stage(seq), Stage::Claimed);
    let expiries = kinds(&world, seq)
        .iter()
        .filter(|k| *k == "lease_expired")
        .count();
    assert_eq!(expiries, 1, "the lapse was swept more than once");
}

#[test]
fn reviewers_racing_for_a_lapsed_review_have_exactly_one_winner() {
    let (_dir, path) = file_world();
    let world = World::on(&path);
    let seq = world.work_at(Stage::InReview);
    let review = world.review(seq).unwrap();
    lapse(&path, review);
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
fn a_heartbeat_racing_the_sweep_either_renews_or_loses_never_both() {
    for _ in 0..10 {
        let (_dir, path) = file_world();
        let seq = World::on(&path).work_at(Stage::Claimed);
        lapse(&path, seq);
        let results = race(&path, 4, move |world, i| {
            if i == 0 {
                world
                    .db
                    .tasks()
                    .update(seq, actor(Role::Builder), true, "still here", TTL)
                    .is_ok()
            } else {
                !world.db.tasks().sweep_leases().unwrap().expired.is_empty()
            }
        });
        let world = World::on(&path);
        let renewed = results[0];
        let expiries = kinds(&world, seq)
            .iter()
            .filter(|k| *k == "lease_expired")
            .count();
        // A lapsed lease is gone whoever looks first: the heartbeat sweeps
        // before it renews. What must never happen is a renewal of a lease
        // that was also expired, or an expiry recorded twice.
        assert!(!renewed, "a lapsed lease was renewed");
        assert_eq!(expiries, 1);
        assert_eq!(world.stage(seq), Stage::Ready);
    }
}
