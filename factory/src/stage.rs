//! Stages: where a piece of work stands in the factory, derived from core.

use std::fmt;

use hird::error::Result;
use hird::model::{Status, Task};
use hird::repo::moves;
use rusqlite::Connection;
use serde::Serialize;

use crate::repo;

/// Where a work task stands. Never stored: every stage is a reading of core
/// state, so nothing here can drift from what the queue actually holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Open and claimable, or blocked on dependencies the way core reports.
    Ready,
    /// A builder holds it.
    Claimed,
    /// Completed by its builder; its review has not been taken yet.
    Built,
    /// A reviewer holds its review.
    InReview,
    /// Its latest review upheld it; not merged yet.
    Approved,
    /// The work is in.
    Merged,
    /// A human must act: the work failed, or it waits on an answer.
    Escalated,
    /// Abandoned by a human.
    Cancelled,
}

impl Stage {
    pub const ALL: [Stage; 8] = [
        Stage::Ready,
        Stage::Claimed,
        Stage::Built,
        Stage::InReview,
        Stage::Approved,
        Stage::Merged,
        Stage::Escalated,
        Stage::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Ready => "ready",
            Stage::Claimed => "claimed",
            Stage::Built => "built",
            Stage::InReview => "in_review",
            Stage::Approved => "approved",
            Stage::Merged => "merged",
            Stage::Escalated => "escalated",
            Stage::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a task is to the factory: a stage of work, or the review of some.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageOf {
    Work(Stage),
    /// A review task, and the work it reviews.
    Review {
        of: i64,
    },
}

/// Read a task's place in the factory.
pub fn of(conn: &Connection, task: &Task) -> Result<StageOf> {
    if let Some(work) = repo::reviewed_work(conn, &task.id)? {
        return Ok(StageOf::Review { of: work });
    }
    Ok(StageOf::Work(work_stage(conn, task)?))
}

fn work_stage(conn: &Connection, task: &Task) -> Result<Stage> {
    Ok(match task.status {
        Status::Cancelled => Stage::Cancelled,
        Status::Failed => Stage::Escalated,
        Status::Open if repo::awaiting_answer(conn, &task.id)? => Stage::Escalated,
        Status::Open => Stage::Ready,
        Status::Claimed | Status::InProgress => Stage::Claimed,
        Status::Done if moves::merged_in(conn, task.seq)? => Stage::Merged,
        Status::Done if repo::upheld_since_completion(conn, &task.id)? => Stage::Approved,
        Status::Done => {
            let reviewing = repo::review_statuses(conn, &task.id)?
                .iter()
                .any(|(_, status)| status == "claimed" || status == "in_progress");
            if reviewing {
                Stage::InReview
            } else {
                Stage::Built
            }
        }
    })
}
