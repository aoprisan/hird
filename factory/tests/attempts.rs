//! Attempts in the factory: every rejection is on the record with the judge's
//! own words, the next builder is handed that record when it claims, and work
//! rejected `max_attempts` times goes to a human.

mod common;

use common::*;
use hird_factory::transitions::Action;
use hird_factory::{Decision, Policy, Role, Roles, Stage};

/// One build-and-review round that ends in `rejection`.
fn rejected_round(world: &World, seq: i64, rejection: Action) {
    attempt(world, seq, Action::Claim, Role::Builder).unwrap();
    attempt(world, seq, Action::Complete, Role::Builder).unwrap();
    match rejection {
        Action::ReportFail => attempt(world, seq, Action::ReportFail, Role::Ci).unwrap(),
        Action::Reject => attempt(world, seq, Action::Reject, Role::Human).unwrap(),
        Action::SendBack => {
            attempt(world, seq, Action::ClaimReview, Role::Reviewer).unwrap();
            attempt(world, seq, Action::SendBack, Role::Reviewer).unwrap();
        }
        other => panic!("{other:?} is not a rejection"),
    }
}

#[test]
fn each_kind_of_rejection_is_recorded_with_its_judge_and_its_words() {
    let world = World::new();
    let seq = world.work_at(Stage::Ready);
    rejected_round(&world, seq, Action::ReportFail);
    rejected_round(&world, seq, Action::SendBack);
    let attempts = world.db.attempts().for_task(seq).unwrap();
    let summary: Vec<(i64, &str, &str, &str)> = attempts
        .iter()
        .map(|a| (a.n, a.outcome.as_str(), a.actor.as_str(), a.output.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (1, "ci_failed", actor(Role::Ci), "test_parser failed"),
            (
                2,
                "sent_back",
                actor(Role::Reviewer),
                "the error path drops the lock"
            ),
        ]
    );
    assert!(attempts.iter().all(|a| a.holder == actor(Role::Builder)));
    assert_eq!(attempts[0].source, "CI");
    assert!(attempts[1].source.starts_with("review "));
    // A human rejection is told apart from a reviewer's.
    rejected_round(&world, seq, Action::Reject);
    let last = world.db.attempts().for_task(seq).unwrap().pop().unwrap();
    assert_eq!(
        (last.outcome.as_str(), last.output.as_str()),
        ("human_rejected", "not like this")
    );
}

#[test]
fn the_next_builder_is_handed_every_rejection_when_it_claims() {
    let world = World::new();
    let seq = world.work_at(Stage::Ready);
    rejected_round(&world, seq, Action::ReportFail);
    rejected_round(&world, seq, Action::SendBack);
    let gate = world.gate(&[Role::Builder]);
    let claim = world
        .db
        .tasks()
        .gated(Some(&gate))
        .claim_scoped(
            seq,
            "copilot:next",
            TTL,
            &[],
            hird::repo::OnConflict::Report,
            hird::model::Clearance::Done,
        )
        .unwrap();
    let outputs: Vec<&str> = claim.attempts.iter().map(|a| a.output.as_str()).collect();
    assert_eq!(
        outputs,
        ["test_parser failed", "the error path drops the lock"]
    );
}

#[test]
fn the_third_rejection_escalates_to_a_human_and_nobody_else_can_move_it() {
    let world = World::new();
    assert_eq!(world.policy.max_attempts, 3);
    let seq = world.work_at(Stage::Ready);
    rejected_round(&world, seq, Action::ReportFail);
    rejected_round(&world, seq, Action::SendBack);
    assert_eq!(world.stage(seq), Stage::Ready);
    rejected_round(&world, seq, Action::SendBack);
    assert_eq!(world.stage(seq), Stage::Escalated);

    let question = world.db.questions().unanswered(seq).unwrap().unwrap();
    assert!(
        question.question.contains("rejected 3 times"),
        "{}",
        question.question
    );
    assert!(attempt(&world, seq, Action::Claim, Role::Builder).is_err());
    for role in [Role::Builder, Role::Reviewer, Role::Ci] {
        let refused = world.factory().decide(
            seq,
            actor(role),
            &Roles::new([role]),
            Decision::Answer,
            "go on",
        );
        assert!(refused.is_err(), "{role} answered an escalation");
    }

    let moved = world
        .factory()
        .decide(
            seq,
            actor(Role::Human),
            &Roles::new([Role::Human]),
            Decision::Answer,
            "one more try, smaller scope",
        )
        .unwrap();
    assert_eq!(
        (moved.from, moved.to, moved.attempts),
        (Stage::Escalated, Stage::Ready, 3)
    );
    // The count goes on: the next escalation is three rejections away.
    rejected_round(&world, seq, Action::ReportFail);
    assert_eq!(world.stage(seq), Stage::Ready);
}

#[test]
fn the_policy_sets_the_limit_and_zero_turns_it_off() {
    for (max, escalated_after_two) in [(2, true), (0, false)] {
        let world = World::with(Policy {
            max_attempts: max,
            ..Policy::default()
        });
        let seq = world.work_at(Stage::Ready);
        rejected_round(&world, seq, Action::SendBack);
        rejected_round(&world, seq, Action::ReportFail);
        assert_eq!(
            world.stage(seq) == Stage::Escalated,
            escalated_after_two,
            "max_attempts = {max}"
        );
    }
}

#[test]
fn a_builder_giving_up_is_an_attempt_and_already_the_humans_to_reopen() {
    let world = World::new();
    let seq = world.work_at(Stage::Claimed);
    attempt(&world, seq, Action::Fail, Role::Builder).unwrap();
    let attempts = world.db.attempts().for_task(seq).unwrap();
    assert_eq!(attempts[0].outcome, "failed");
    assert_eq!(world.stage(seq), Stage::Escalated);
    // No question is asked of a failed task: reopening it is the decision.
    assert!(world.db.questions().unanswered(seq).unwrap().is_none());
}

#[test]
fn the_board_counts_rejections() {
    let world = World::new();
    let seq = world.work_at(Stage::Ready);
    rejected_round(&world, seq, Action::ReportFail);
    let row = world
        .factory()
        .board(None)
        .unwrap()
        .into_iter()
        .find(|r| r.seq == seq)
        .unwrap();
    assert_eq!(row.attempts, 1);
}

#[test]
fn a_ci_failure_racing_a_send_back_is_counted_once() {
    for _ in 0..5 {
        let (_dir, path) = file_world();
        let seq = World::on(&path).work_at(Stage::InReview);
        let results = race(&path, 2, move |world, i| {
            let action = if i == 0 {
                (Action::ReportFail, Role::Ci)
            } else {
                (Action::SendBack, Role::Reviewer)
            };
            attempt(world, seq, action.0, action.1).is_ok()
        });
        // Whichever lands first reopens the work; the other then finds
        // nothing to reject — the review is cancelled, or the work is open.
        assert_eq!(results.iter().filter(|r| **r).count(), 1, "{results:?}");
        let world = World::on(&path);
        assert_eq!(world.db.attempts().for_task(seq).unwrap().len(), 1);
        assert_eq!(world.stage(seq), Stage::Ready);
    }
}

/// What a viewer opens: the row as the board draws it, every review of the
/// work, and every rejected attempt in full beside the count.
#[test]
fn the_view_of_rejected_work_carries_its_reviews_attempts_and_ci() {
    let world = World::new();
    let seq = world.work_at(Stage::InReview);
    let row = world.factory().board(Some(PROJECT)).unwrap().remove(0);
    let review = row.review.clone().expect("the review in flight");
    assert_eq!(review.holder.as_deref(), Some(actor(Role::Reviewer)));
    assert!(review.lease_expires_at.is_some());
    assert_eq!(row.ci, None);

    attempt(&world, seq, Action::ReportFail, Role::Ci).unwrap();
    let view = world.factory().view(seq).unwrap();
    assert_eq!(view.row.stage, Stage::Ready);
    assert_eq!(view.row.ci, Some(false));
    assert_eq!(view.row.attempts, 1);
    assert_eq!(view.attempts_detail.len(), 1);
    assert_eq!(view.attempts_detail[0].outcome, "ci_failed");
    assert_eq!(view.reviews.len(), 1);
    assert_eq!(view.reviews[0].status, hird::model::Status::Cancelled);
    assert!(
        view.row.review.is_none(),
        "a cancelled review is not in flight"
    );
    assert!(view.trail.iter().any(|e| e.kind == "reported"));

    // A review's own number is not work: the view refuses it by name.
    let err = world.factory().view(review.seq).unwrap_err();
    assert!(err.to_string().contains("review of task"), "{err}");
}
