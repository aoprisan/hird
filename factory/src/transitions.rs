//! The factory's transition table, as data.
//!
//! This is the specification the tests hold the implementation to: every
//! (stage, action, role) not listed here must be refused, and every one listed
//! must succeed and land on the stage it names. The implementation does not
//! read this table — it enforces the same rules where they are decided, in the
//! gate and in [`crate::ops`] — so the table and the code check each other.

use crate::role::Role;
use crate::stage::Stage;

/// Something a connection can attempt on a piece of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// `task_claim` on the work.
    Claim,
    /// `task_complete` on the work.
    Complete,
    /// `task_fail` on the work.
    Fail,
    /// `task_claim` on the work's review.
    ClaimReview,
    /// `task_complete` on the review, verdict `upheld`.
    Uphold,
    /// `task_complete` on the review, verdict `sent_back`.
    SendBack,
    /// `factory_gate`, passing.
    ReportPass,
    /// `factory_gate`, failing.
    ReportFail,
    /// `factory_merge`.
    Merge,
    /// `factory_decide approve`.
    Approve,
    /// `factory_decide reject`.
    Reject,
    /// `factory_decide reopen`.
    Reopen,
    /// `factory_decide cancel`.
    Cancel,
}

impl Action {
    pub const ALL: [Action; 13] = [
        Action::Claim,
        Action::Complete,
        Action::Fail,
        Action::ClaimReview,
        Action::Uphold,
        Action::SendBack,
        Action::ReportPass,
        Action::ReportFail,
        Action::Merge,
        Action::Approve,
        Action::Reject,
        Action::Reopen,
        Action::Cancel,
    ];
}

/// One allowed move.
#[derive(Debug, Clone, Copy)]
pub struct Rule {
    pub from: Stage,
    pub action: Action,
    pub roles: &'static [Role],
    pub to: Stage,
}

use Action::*;
use Role::{Builder, Ci, Human, Reviewer};
use Stage::{Approved, Built, Cancelled, Claimed, Escalated, InReview, Merged, Ready};

const fn rule(from: Stage, action: Action, roles: &'static [Role], to: Stage) -> Rule {
    Rule {
        from,
        action,
        roles,
        to,
    }
}

/// Every allowed move. `Escalated` here is work that failed; work escalated
/// by a question leaves through `hird answer` / `factory_decide answer`.
/// `rejected` is not a stage: a send-back or a failing report *is* the
/// rejection, and the work lands back in `Ready` (or `Escalated`, once the
/// attempt limit is reached — feature 3).
pub const RULES: &[Rule] = &[
    rule(Ready, Claim, &[Builder], Claimed),
    rule(Ready, Cancel, &[Human], Cancelled),
    rule(Claimed, Complete, &[Builder], Built),
    rule(Claimed, Fail, &[Builder], Escalated),
    rule(Claimed, Cancel, &[Human], Cancelled),
    rule(Built, ClaimReview, &[Reviewer], InReview),
    rule(Built, ReportPass, &[Ci], Built),
    rule(Built, ReportFail, &[Ci], Ready),
    rule(Built, Approve, &[Human], Approved),
    rule(Built, Reject, &[Human], Ready),
    rule(InReview, Uphold, &[Reviewer], Approved),
    rule(InReview, SendBack, &[Reviewer], Ready),
    rule(InReview, ReportPass, &[Ci], InReview),
    rule(InReview, ReportFail, &[Ci], Ready),
    rule(InReview, Approve, &[Human], Approved),
    rule(InReview, Reject, &[Human], Ready),
    rule(Approved, Merge, &[Ci, Human], Merged),
    rule(Approved, ReportPass, &[Ci], Approved),
    rule(Approved, ReportFail, &[Ci], Ready),
    rule(Approved, Reopen, &[Human], Ready),
    rule(Merged, Reopen, &[Human], Ready),
    rule(Escalated, Reopen, &[Human], Ready),
    rule(Cancelled, Reopen, &[Human], Ready),
];

/// Where `role` attempting `action` from `from` lands, or `None` if refused.
pub fn allowed(from: Stage, action: Action, role: Role) -> Option<Stage> {
    RULES
        .iter()
        .find(|rule| rule.from == from && rule.action == action && rule.roles.contains(&role))
        .map(|rule| rule.to)
}
