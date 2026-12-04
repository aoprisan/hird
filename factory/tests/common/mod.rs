//! What the factory's integration tests share: a world to drive, the
//! canonical actor for each role, and a way to race connections.

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use hird::db::Db;
use hird::error::Result;
use hird::model::Verdict;
use hird::repo::Tasks;
use hird_factory::transitions::Action;
use hird_factory::{Decision, Factory, FactoryGate, Policy, Role, Roles, Stage};

pub const TTL: Duration = Duration::from_secs(900);
pub const PROJECT: &str = "/factory";

/// The canonical actor for each role, each in its own harness.
pub fn actor(role: Role) -> &'static str {
    match role {
        Role::Builder => "claude-code:b1",
        Role::Reviewer => "codex:r1",
        Role::Ci => "ci:c1",
        Role::Human => "ana/human:h1",
    }
}

pub struct World {
    pub db: Db,
    pub policy: Policy,
}

impl World {
    pub fn new() -> World {
        World::with(Policy::default())
    }

    pub fn with(policy: Policy) -> World {
        World {
            db: Db::open_in_memory().unwrap(),
            policy,
        }
    }

    pub fn on(path: &Path) -> World {
        World {
            db: Db::open(path).unwrap(),
            policy: Policy::default(),
        }
    }

    pub fn gate(&self, roles: &[Role]) -> FactoryGate {
        FactoryGate::new(Roles::new(roles.iter().copied()), self.policy.clone())
    }

    pub fn factory(&self) -> Factory<'_> {
        Factory::new(&self.db, &self.policy)
    }

    pub fn stage(&self, seq: i64) -> Stage {
        self.factory().stage(seq).unwrap()
    }

    pub fn trail_len(&self, seq: i64) -> usize {
        self.db.audit().for_task(seq).unwrap().len()
    }

    pub fn review(&self, seq: i64) -> Option<i64> {
        self.factory().review_of(seq).unwrap()
    }

    /// File a work task and drive it to `stage` by the rules.
    pub fn work_at(&self, stage: Stage) -> i64 {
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

pub fn tasks<'a>(world: &'a World, gate: &'a FactoryGate) -> Tasks<'a> {
    world.db.tasks().gated(Some(gate))
}

/// `role`'s canonical actor attempts `action` on work `seq`.
pub fn attempt(world: &World, seq: i64, action: Action, role: Role) -> Result<()> {
    attempt_as(world, seq, action, &[role], actor(role))
}

pub fn attempt_as(
    world: &World,
    seq: i64,
    action: Action,
    roles: &[Role],
    who: &str,
) -> Result<()> {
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

// ------------------------------------------------------------------ races

pub fn file_world() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("factory.db");
    Db::open(&path).unwrap();
    (dir, path)
}

/// Run `n` threads, each with its own connection, released together.
pub fn race<T: Send + 'static>(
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
