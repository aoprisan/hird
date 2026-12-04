//! The moves no core tool offers: a CI report, a merge, a human's decision.
//!
//! Each is one `IMMEDIATE` transaction that checks the caller's roles, reads
//! the stage it moves from, and writes through core's `moves` primitives — so
//! two callers racing for the same move cannot both win, and a refused move
//! writes nothing.

use hird::db::Db;
use hird::error::{Error, Result};
use hird::model::{Attempt, Status, Task, TaskLinks, Verdict};
use hird::repo::moves::{self, task_in};
use hird::repo::AuditEntry;
use rusqlite::Transaction;
use serde::Serialize;

use crate::policy::Policy;
use crate::repo;
use crate::role::{needed, Role, Roles};
use crate::stage::{self, Stage, StageOf};

/// What a human may decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Close the work's review as upheld, on the human's word.
    Approve,
    /// Close the work's review as sent back, on the human's word.
    Reject,
    /// Answer the question an escalated task waits on.
    Answer,
    /// Put failed, approved or merged work back in the pool.
    Reopen,
    /// Abandon work nobody has finished.
    Cancel,
}

impl std::str::FromStr for Decision {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Decision, String> {
        Ok(match s.trim() {
            "approve" => Decision::Approve,
            "reject" => Decision::Reject,
            "answer" => Decision::Answer,
            "reopen" => Decision::Reopen,
            "cancel" => Decision::Cancel,
            other => {
                return Err(format!(
                    "unknown action {other:?}; the actions are approve, reject, answer, \
                     reopen and cancel"
                ))
            }
        })
    }
}

/// A move's result: where the work stood, and where it stands now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Moved {
    pub seq: i64,
    pub from: Stage,
    pub to: Stage,
    /// Rejected attempts at the work so far, this move's included.
    pub attempts: usize,
}

/// One line of the factory board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BoardRow {
    pub seq: i64,
    pub title: String,
    pub stage: Stage,
    pub builders: Vec<String>,
    /// How many times the work has been rejected.
    pub attempts: usize,
    /// The dependencies it waits on that are not merged yet, by seq.
    pub waiting_on: Vec<i64>,
    pub priority: i64,
    /// Who holds the work now, and until when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<String>,
    /// The review in flight, if one is: open and waiting, or held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewRef>,
    /// The latest CI report on the work: pass (`true`) or fail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci: Option<bool>,
    /// Where the work lives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<TaskLinks>,
    pub updated_at: String,
}

/// A review of the work, as the board shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewRef {
    pub seq: i64,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<String>,
}

/// One work task in full, as a viewer opens it: its row, every review of it,
/// every rejected attempt, and its whole trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskView {
    #[serde(flatten)]
    pub row: BoardRow,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub reviews: Vec<ReviewRef>,
    /// Every rejected attempt in full; the row's `attempts` is their count.
    pub attempts_detail: Vec<Attempt>,
    pub trail: Vec<AuditEntry>,
}

/// The factory over one database, under one policy.
pub struct Factory<'a> {
    db: &'a Db,
    policy: &'a Policy,
}

impl<'a> Factory<'a> {
    pub fn new(db: &'a Db, policy: &'a Policy) -> Factory<'a> {
        Factory { db, policy }
    }

    /// The stage of work task `seq`, or a refusal naming what it is instead.
    pub fn stage(&self, seq: i64) -> Result<Stage> {
        let tx = self.db.moves().begin()?;
        let stage = work_stage(&tx, seq)?;
        tx.commit()?;
        Ok(stage)
    }

    /// CI reports on finished work. A failure sends the work back to the
    /// pool with the output appended to its brief.
    pub fn report(
        &self,
        seq: i64,
        actor: &str,
        roles: &Roles,
        passed: bool,
        output: &str,
        evidence: &str,
    ) -> Result<Moved> {
        refuse_unless(seq, roles, &[Role::Ci], "reporting a gate")?;
        if !passed && output.trim().is_empty() {
            return Err(Error::invalid(
                "a failing report needs the output: the next builder has to know what broke",
            ));
        }
        let tx = self.db.moves().begin()?;
        let from = work_stage(&tx, seq)?;
        expect(
            seq,
            from,
            &[Stage::Built, Stage::InReview, Stage::Approved],
            "report on",
        )?;
        moves::report_in(&tx, seq, actor, passed, output, evidence)?;
        if !passed {
            moves::send_back_in(
                &tx,
                seq,
                actor,
                "CI",
                output,
                evidence,
                self.policy.max_attempts,
            )?;
        }
        finish(tx, seq, from)
    }

    /// Record that approved work is in.
    pub fn merge(&self, seq: i64, actor: &str, roles: &Roles, evidence: &str) -> Result<Moved> {
        refuse_unless(seq, roles, &[Role::Ci, Role::Human], "recording a merge")?;
        let tx = self.db.moves().begin()?;
        let from = work_stage(&tx, seq)?;
        expect(seq, from, &[Stage::Approved], "merge")?;
        if self.policy.require_ci_to_merge && moves::latest_report_in(&tx, seq)? != Some(true) {
            return Err(gated(
                seq,
                "the latest CI report on it is not a pass, and this factory merges only work \
                 CI has passed",
            ));
        }
        moves::merge_in(&tx, seq, actor, evidence)?;
        finish(tx, seq, from)
    }

    /// A human's decision.
    pub fn decide(
        &self,
        seq: i64,
        actor: &str,
        roles: &Roles,
        decision: Decision,
        text: &str,
    ) -> Result<Moved> {
        refuse_unless(seq, roles, &[Role::Human], "deciding")?;
        let from = self.stage(seq)?;
        match decision {
            Decision::Approve | Decision::Reject => {
                let tx = self.db.moves().begin()?;
                let from = work_stage(&tx, seq)?;
                expect(seq, from, &[Stage::Built, Stage::InReview], "rule on")?;
                let work = task_in(&tx, seq)?;
                let review = repo::review_statuses(&tx, &work.id)?
                    .into_iter()
                    .find(|(_, status)| {
                        matches!(status.as_str(), "open" | "claimed" | "in_progress")
                    })
                    .map(|(review, _)| review)
                    .ok_or_else(|| gated(seq, "it has no unfinished review to rule on"))?;
                let verdict = match decision {
                    Decision::Approve => Verdict::Upheld,
                    _ => Verdict::SentBack,
                };
                moves::rule_in(&tx, review, actor, verdict, text, self.policy.max_attempts)?;
                return finish(tx, seq, from);
            }
            Decision::Answer => {
                self.db.questions().answer(seq, actor, text)?;
            }
            Decision::Reopen => {
                expect(
                    seq,
                    from,
                    &[
                        Stage::Approved,
                        Stage::Merged,
                        Stage::Escalated,
                        Stage::Cancelled,
                    ],
                    "reopen",
                )?;
                self.db.tasks().reopen(seq, actor, text)?;
            }
            Decision::Cancel => {
                expect(
                    seq,
                    from,
                    &[Stage::Ready, Stage::Claimed, Stage::Escalated],
                    "cancel",
                )?;
                self.db.tasks().cancel(seq, actor, text)?;
            }
        }
        Ok(Moved {
            seq,
            from,
            to: self.stage(seq)?,
            attempts: self.db.attempts().for_task(seq)?.len(),
        })
    }

    /// The work's review still waiting to be finished, if there is one.
    pub fn review_of(&self, seq: i64) -> Result<Option<i64>> {
        let tx = self.db.moves().begin()?;
        let work = task_in(&tx, seq)?;
        let review = repo::review_statuses(&tx, &work.id)?
            .into_iter()
            .find(|(_, status)| matches!(status.as_str(), "open" | "claimed" | "in_progress"))
            .map(|(review, _)| review);
        tx.commit()?;
        Ok(review)
    }

    /// Every work task's stage, in `project` or everywhere.
    pub fn board(&self, project: Option<&str>) -> Result<Vec<BoardRow>> {
        let tx = self.db.moves().begin()?;
        let mut rows = Vec::new();
        for seq in repo::work_seqs(&tx, project)? {
            rows.push(self.row_in(&tx, seq)?);
        }
        tx.commit()?;
        Ok(rows)
    }

    /// One work task in full, for a viewer.
    pub fn view(&self, seq: i64) -> Result<TaskView> {
        let tx = self.db.moves().begin()?;
        let row = self.row_in(&tx, seq)?;
        let task = task_in(&tx, seq)?;
        let reviews = repo::review_statuses(&tx, &task.id)?
            .into_iter()
            .map(|(review, _)| review_ref(&tx, review))
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(TaskView {
            row,
            body: task.body,
            result: task.result,
            reviews,
            attempts_detail: self.db.attempts().for_task(seq)?,
            trail: self.db.audit().for_task(seq)?,
        })
    }

    fn row_in(&self, tx: &Transaction<'_>, seq: i64) -> Result<BoardRow> {
        let task: Task = task_in(tx, seq)?;
        let review = repo::review_statuses(tx, &task.id)?
            .into_iter()
            .find(|(_, status)| matches!(status.as_str(), "open" | "claimed" | "in_progress"))
            .map(|(review, _)| review_ref(tx, review))
            .transpose()?;
        Ok(BoardRow {
            seq,
            title: task.title.clone(),
            stage: work_stage(tx, seq)?,
            builders: moves::holders_in(tx, seq)?,
            attempts: attempts_in(tx, seq)?,
            waiting_on: repo::unmerged_dependencies(tx, &task.id)?
                .into_iter()
                .map(|(dep, _)| dep)
                .collect(),
            priority: task.priority,
            holder: task.claimed_by,
            lease_expires_at: task.lease_expires_at,
            review,
            ci: moves::latest_report_in(tx, seq)?,
            links: self.db.links().for_task(seq)?,
            updated_at: task.updated_at,
        })
    }
}

fn review_ref(tx: &Transaction<'_>, seq: i64) -> Result<ReviewRef> {
    let review = task_in(tx, seq)?;
    Ok(ReviewRef {
        seq,
        status: review.status,
        holder: review.claimed_by,
        lease_expires_at: review.lease_expires_at,
    })
}

fn work_stage(tx: &Transaction<'_>, seq: i64) -> Result<Stage> {
    let task = task_in(tx, seq)?;
    match stage::of(tx, &task)? {
        StageOf::Work(stage) => Ok(stage),
        StageOf::Review { of } => Err(gated(
            seq,
            &format!("it is the review of task {of}; factory moves act on the work itself"),
        )),
    }
}

fn finish(tx: Transaction<'_>, seq: i64, from: Stage) -> Result<Moved> {
    let to = work_stage(&tx, seq)?;
    let attempts = attempts_in(&tx, seq)?;
    tx.commit()?;
    Ok(Moved {
        seq,
        from,
        to,
        attempts,
    })
}

fn attempts_in(tx: &Transaction<'_>, seq: i64) -> Result<usize> {
    let work = task_in(tx, seq)?;
    repo::attempt_count(tx, &work.id)
}

fn refuse_unless(seq: i64, roles: &Roles, allowed: &[Role], what: &str) -> Result<()> {
    if roles.any(allowed) {
        return Ok(());
    }
    Err(gated(
        seq,
        &format!(
            "{what} needs {}, and this connection is {roles}",
            needed(allowed)
        ),
    ))
}

fn expect(seq: i64, stage: Stage, allowed: &[Stage], what: &str) -> Result<()> {
    if allowed.contains(&stage) {
        return Ok(());
    }
    let names: Vec<&str> = allowed.iter().map(|s| s.as_str()).collect();
    Err(gated(
        seq,
        &format!(
            "it is {stage}, and only work that is {} can {what}",
            names.join(" or ")
        ),
    ))
}

fn gated(seq: i64, reason: &str) -> Error {
    Error::Gated {
        seq,
        reason: reason.to_string(),
    }
}
