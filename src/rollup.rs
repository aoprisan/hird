//! A group's state, read off the tasks under it.
//!
//! A group stores no status (DESIGN.md §34): whatever state it has is computed
//! here, on read, from every task in its subtree, from the same readings the
//! board already makes — dependencies, unanswered questions, standing
//! verdicts, and the dispatch waves `hird graph` prints. Nothing is cached, so
//! nothing can drift: a reopened task simply makes its feature unfinished
//! again.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::db::Db;
use crate::error::Result;
use crate::model::{Clearance, Status, TaskSummary, Verdict};
use crate::repo::{dispatch_waves, ProjectScope};

/// How many tasks in a subtree stand in each status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub open: usize,
    pub claimed: usize,
    pub in_progress: usize,
    pub done: usize,
    pub failed: usize,
    pub cancelled: usize,
}

impl Counts {
    fn add(&mut self, status: Status) {
        match status {
            Status::Open => self.open += 1,
            Status::Claimed => self.claimed += 1,
            Status::InProgress => self.in_progress += 1,
            Status::Done => self.done += 1,
            Status::Failed => self.failed += 1,
            Status::Cancelled => self.cancelled += 1,
        }
    }

    /// Every task counted, cancelled ones included.
    pub fn total(&self) -> usize {
        self.open + self.claimed + self.in_progress + self.done + self.failed + self.cancelled
    }

    /// The tasks still in scope: a cancelled task is out of scope, not
    /// unfinished, so it counts toward neither side of the progress.
    pub fn in_scope(&self) -> usize {
        self.total() - self.cancelled
    }
}

/// The one-word answer to "how is this group doing", most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupState {
    /// No tasks under it at all.
    Empty,
    /// Every task in scope is done (and at least one was).
    Done,
    /// Every task was cancelled.
    Cancelled,
    /// Something under it failed, waits on a human answer, or was sent back
    /// by a review.
    NeedsAttention,
    /// Somebody is working on something under it.
    Active,
    /// Nobody is, but something under it could be picked up now.
    Ready,
    /// Nothing under it can start until other work finishes.
    Blocked,
}

impl GroupState {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupState::Empty => "empty",
            GroupState::Done => "done",
            GroupState::Cancelled => "cancelled",
            GroupState::NeedsAttention => "needs attention",
            GroupState::Active => "active",
            GroupState::Ready => "ready",
            GroupState::Blocked => "blocked",
        }
    }
}

/// A task that needs a human, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attention {
    pub seq: i64,
    pub title: String,
    /// `failed`, `awaits answer` or `sent back`.
    pub why: &'static str,
}

/// A task somebody holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Held {
    pub seq: i64,
    pub title: String,
    pub holder: String,
}

/// One group, rolled up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rollup {
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// What "done" means for this group, in prose.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// Levels above it; a root is 0.
    pub depth: usize,
    pub state: GroupState,
    /// Tasks filed directly in this group.
    pub direct: usize,
    /// Tasks in this group or any group under it.
    pub total: usize,
    pub counts: Counts,
    /// Done tasks, out of the tasks still in scope.
    pub done: usize,
    pub of: usize,
    /// `done / of`, rounded down; absent when nothing is in scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    /// Rounds of work left, as `hird graph` counts them: the longest chain of
    /// unfinished tasks under it. Work it waits for outside the group is not
    /// counted, and is listed in `waits_outside` instead.
    pub waves_to_go: usize,
    /// Open tasks that could be claimed now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ready: Vec<i64>,
    /// Open tasks that are waiting for other work.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<i64>,
    /// Unfinished tasks outside this group that something inside waits for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waits_outside: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub active: Vec<Held>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attention: Vec<Attention>,
}

impl Rollup {
    /// `34/50 done (68%)`, or `nothing in scope`.
    pub fn progress(&self) -> String {
        match self.percent {
            Some(p) => format!("{}/{} done ({p}%)", self.done, self.of),
            None => "nothing in scope".to_string(),
        }
    }
}

/// Every group in `project`, rolled up, parents before children.
pub fn rollups(db: &Db, project: &str, clearance: Clearance) -> Result<Vec<Rollup>> {
    let scope = ProjectScope::Only(project.to_string());
    let groups = db.groups().list(project)?;
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    let membership = db.groups().membership(&scope)?;
    let tasks: BTreeMap<i64, TaskSummary> = db
        .tasks()
        .list(&scope, None)?
        .into_iter()
        .map(|t| (t.seq, t))
        .collect();
    let unmet = db.deps().unmet_map(&scope, clearance)?;
    let questions = db.questions().unanswered_map(&scope)?;
    let standing = db.verdicts().standing(&scope)?;
    let edges = db.deps().edges(&scope)?;

    let mut out = Vec::with_capacity(groups.len());
    for summary in groups {
        let group = summary.group;
        let prefix = format!("{}/", group.path);
        let under: BTreeSet<i64> = membership
            .iter()
            .filter(|(_, path)| **path == group.path || path.starts_with(&prefix))
            .map(|(seq, _)| *seq)
            .collect();
        let members: Vec<&TaskSummary> = under.iter().filter_map(|s| tasks.get(s)).collect();

        let mut counts = Counts::default();
        let mut ready = Vec::new();
        let mut blocked = Vec::new();
        let mut outside: BTreeSet<i64> = BTreeSet::new();
        let mut active = Vec::new();
        let mut attention = Vec::new();
        for task in &members {
            counts.add(task.status);
            let waits = unmet.get(&task.seq).map(Vec::as_slice).unwrap_or(&[]);
            match task.status {
                Status::Open => {
                    if questions.contains_key(&task.seq) {
                        attention.push(Attention {
                            seq: task.seq,
                            title: task.title.clone(),
                            why: "awaits answer",
                        });
                    } else if waits.is_empty() {
                        ready.push(task.seq);
                    } else {
                        blocked.push(task.seq);
                    }
                    outside.extend(waits.iter().filter(|w| !under.contains(w)));
                    if standing.get(&task.seq) == Some(&Verdict::SentBack) {
                        attention.push(Attention {
                            seq: task.seq,
                            title: task.title.clone(),
                            why: "sent back",
                        });
                    }
                }
                Status::Claimed | Status::InProgress => active.push(Held {
                    seq: task.seq,
                    title: task.title.clone(),
                    holder: task.claimed_by.clone().unwrap_or_default(),
                }),
                Status::Failed => attention.push(Attention {
                    seq: task.seq,
                    title: task.title.clone(),
                    why: "failed",
                }),
                Status::Done | Status::Cancelled => {}
            }
        }

        let subset: Vec<TaskSummary> = members.iter().map(|t| (*t).clone()).collect();
        let waves_to_go = dispatch_waves(&subset, &edges).len();
        let of = counts.in_scope();
        let percent = (of > 0).then(|| (counts.done * 100 / of) as u8);
        let state = if members.is_empty() {
            GroupState::Empty
        } else if of == 0 {
            GroupState::Cancelled
        } else if counts.done == of {
            GroupState::Done
        } else if !attention.is_empty() {
            GroupState::NeedsAttention
        } else if !active.is_empty() {
            GroupState::Active
        } else if !ready.is_empty() {
            GroupState::Ready
        } else {
            GroupState::Blocked
        };

        out.push(Rollup {
            depth: group.depth(),
            path: group.path,
            title: group.title,
            body: group.body,
            state,
            direct: summary.direct,
            total: summary.total,
            counts,
            done: counts.done,
            of,
            percent,
            waves_to_go,
            ready,
            blocked,
            waits_outside: outside.into_iter().collect(),
            active,
            attention,
        });
    }
    Ok(out)
}

/// The groups at `path` and under it, down to `depth` levels (1 is the group
/// alone), or the roots and their descendants when `path` is `None`.
pub fn select(all: Vec<Rollup>, path: Option<&str>, depth: Option<usize>) -> Vec<Rollup> {
    let base = path.map(|p| p.matches('/').count()).unwrap_or(0);
    all.into_iter()
        .filter(|r| match path {
            Some(p) => r.path == p || r.path.starts_with(&format!("{p}/")),
            None => true,
        })
        .filter(|r| depth.is_none_or(|d| r.depth < base + d))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const P: &str = "/p";
    const TTL: Duration = Duration::from_secs(900);

    fn rollup_of(db: &Db, path: &str) -> Rollup {
        rollups(db, P, Clearance::Done)
            .unwrap()
            .into_iter()
            .find(|r| r.path == path)
            .unwrap()
    }

    fn task(db: &Db, title: &str, group: &str) -> i64 {
        let seq = db.tasks().create(P, title, "", 0, "cli").unwrap().seq;
        db.groups().put(P, group, &[seq], "cli").unwrap();
        seq
    }

    #[test]
    fn a_release_rolls_up_every_feature_under_it() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1/a", "", "", "cli", true).unwrap();
        db.groups().add(P, "v1/b", "", "", "cli", false).unwrap();
        db.groups().add(P, "v2", "", "", "cli", false).unwrap();
        let schema = task(&db, "schema", "v1/a");
        let loader = task(&db, "loader", "v1/a");
        db.deps().add(loader, schema, "cli").unwrap();
        let docs = task(&db, "docs", "v1/b");
        let dropped = task(&db, "dropped", "v1/b");
        db.tasks().cancel(dropped, "cli", "out of scope").unwrap();
        db.tasks().claim(docs, "codex:1", TTL).unwrap();
        db.tasks().complete(docs, "codex:1", "ok").unwrap();

        let v1 = rollup_of(&db, "v1");
        assert_eq!(v1.total, 4);
        assert_eq!(v1.direct, 0);
        // The cancelled task is out of scope, not unfinished.
        assert_eq!((v1.done, v1.of, v1.percent), (1, 3, Some(33)));
        assert_eq!(v1.progress(), "1/3 done (33%)");
        assert_eq!(v1.state, GroupState::Ready);
        assert_eq!(v1.ready, vec![schema]);
        assert_eq!(v1.blocked, vec![loader]);
        assert_eq!(v1.waves_to_go, 2);

        assert_eq!(rollup_of(&db, "v1/b").state, GroupState::Done);
        assert_eq!(rollup_of(&db, "v2").state, GroupState::Empty);

        db.tasks().claim(schema, "claude-code:9", TTL).unwrap();
        let v1 = rollup_of(&db, "v1");
        assert_eq!(v1.state, GroupState::Active);
        assert_eq!(v1.active[0].holder, "claude-code:9");
        db.tasks().fail(schema, "claude-code:9", "stuck").unwrap();
        let v1 = rollup_of(&db, "v1");
        assert_eq!(v1.state, GroupState::NeedsAttention);
        assert_eq!(v1.attention[0].why, "failed");
    }

    #[test]
    fn work_waited_for_outside_the_group_is_named_not_counted() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1", "", "", "cli", false).unwrap();
        let outside = db.tasks().create(P, "infra", "", 0, "cli").unwrap().seq;
        let inside = task(&db, "feature", "v1");
        db.deps().add(inside, outside, "cli").unwrap();

        let v1 = rollup_of(&db, "v1");
        assert_eq!(v1.state, GroupState::Blocked);
        assert_eq!(v1.waits_outside, vec![outside]);
        assert_eq!(v1.waves_to_go, 1);
    }

    #[test]
    fn a_reopened_task_makes_its_group_unfinished_again() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1", "", "", "cli", false).unwrap();
        let seq = task(&db, "only", "v1");
        db.tasks().claim(seq, "codex:1", TTL).unwrap();
        db.tasks().complete(seq, "codex:1", "ok").unwrap();
        assert_eq!(rollup_of(&db, "v1").state, GroupState::Done);
        db.tasks().reopen(seq, "cli", "not really").unwrap();
        assert_eq!(rollup_of(&db, "v1").state, GroupState::Ready);
    }

    #[test]
    fn selection_takes_a_subtree_to_a_depth() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1/a/x", "", "", "cli", true).unwrap();
        db.groups().add(P, "v2", "", "", "cli", false).unwrap();
        let all = rollups(&db, P, Clearance::Done).unwrap();
        let paths = |rs: Vec<Rollup>| rs.into_iter().map(|r| r.path).collect::<Vec<_>>();
        assert_eq!(paths(select(all.clone(), None, Some(1))), vec!["v1", "v2"]);
        assert_eq!(
            paths(select(all.clone(), None, Some(2))),
            vec!["v1", "v1/a", "v2"]
        );
        assert_eq!(paths(select(all.clone(), Some("v1"), Some(1))), vec!["v1"]);
        assert_eq!(
            paths(select(all, Some("v1/a"), None)),
            vec!["v1/a", "v1/a/x"]
        );
    }
}
