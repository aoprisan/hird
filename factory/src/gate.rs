//! The factory in front of the twelve core tools.

use hird::gate::{Finish, Gate};
use hird::identity::actor_harness;
use hird::model::Task;
use hird::repo::moves;
use rusqlite::Connection;

use crate::policy::Policy;
use crate::role::{needed, Role, Roles};
use crate::stage::{self, StageOf};

/// One connection's roles under one policy, consulted by core inside the
/// transaction of every claim and finish that connection attempts.
#[derive(Debug, Clone)]
pub struct FactoryGate {
    roles: Roles,
    policy: Policy,
}

impl FactoryGate {
    pub fn new(roles: Roles, policy: Policy) -> FactoryGate {
        FactoryGate { roles, policy }
    }

    pub fn roles(&self) -> &Roles {
        &self.roles
    }

    fn require(&self, role: Role, what: &str) -> Result<(), String> {
        if self.roles.has(role) {
            return Ok(());
        }
        Err(format!(
            "{what} needs {}, and this connection is {}",
            needed(&[role]),
            self.roles
        ))
    }

    /// The self-review rule, checked here as well as by core recusal so it
    /// holds even for a review filed by hand: no hand that held the work may
    /// review it, and under the policy no harness that held it either.
    fn may_review(&self, conn: &Connection, work: i64, actor: &str) -> Result<(), String> {
        let holders = moves::holders_in(conn, work).map_err(|e| e.to_string())?;
        if holders.iter().any(|holder| holder == actor) {
            return Err(format!(
                "{actor} worked task {work}, and nobody reviews their own work"
            ));
        }
        if self.policy.reviewer_harness_differs {
            let mine = actor_harness(actor);
            if let Some(holder) = holders.iter().find(|h| actor_harness(h) == mine) {
                return Err(format!(
                    "{holder} worked task {work} in the {mine} harness; its review needs a \
                     different harness"
                ));
            }
        }
        if self.policy.require_ci_before_review {
            let passed = moves::latest_report_in(conn, work).map_err(|e| e.to_string())?;
            if passed != Some(true) {
                return Err(format!(
                    "task {work} has no passing CI report yet, and this factory reviews only \
                     work CI has passed"
                ));
            }
        }
        Ok(())
    }
}

impl Gate for FactoryGate {
    fn may_claim(&self, conn: &Connection, task: &Task, actor: &str) -> Result<(), String> {
        match stage::of(conn, task).map_err(|e| e.to_string())? {
            StageOf::Review { of } => {
                self.require(Role::Reviewer, "taking a review")?;
                self.may_review(conn, of, actor)
            }
            StageOf::Work(_) => {
                self.require(Role::Builder, "building")?;
                match self.holds(conn, task) {
                    Some(reason) => Err(reason),
                    None => Ok(()),
                }
            }
        }
    }

    /// Work waits until everything it depends on is merged — not merely
    /// built, nor approved: until then the ground can still be sent back.
    /// Core's own clearance (`done`) has already been met by the time this
    /// is asked, so what is left to name is the gap between done and in.
    fn holds(&self, conn: &Connection, task: &Task) -> Option<String> {
        // A review is never held here: what it waits on is the work it
        // reviews, and that is reached through recusal, not dependencies.
        let unmerged = match crate::repo::reviewed_work(conn, &task.id) {
            Ok(Some(_)) => return None,
            Ok(None) => crate::repo::unmerged_dependencies(conn, &task.id),
            Err(e) => return Some(e.to_string()),
        };
        let unmerged = match unmerged {
            Ok(unmerged) if unmerged.is_empty() => return None,
            Ok(unmerged) => unmerged,
            Err(e) => return Some(e.to_string()),
        };
        let named: Vec<String> = unmerged
            .iter()
            .map(|(seq, title)| format!("{seq} ({title})"))
            .collect();
        Some(format!(
            "task {} depends on work that is not merged yet: {}; in this factory a \
             dependency clears only once it is merged",
            task.seq,
            named.join(", ")
        ))
    }

    fn may_finish(
        &self,
        conn: &Connection,
        task: &Task,
        _: &str,
        how: Finish,
    ) -> Result<(), String> {
        let what = match how {
            Finish::Complete => "completing",
            Finish::Fail => "failing",
        };
        match stage::of(conn, task).map_err(|e| e.to_string())? {
            StageOf::Review { .. } => self.require(Role::Reviewer, &format!("{what} a review")),
            StageOf::Work(_) => self.require(Role::Builder, &format!("{what} work")),
        }
    }

    fn requires_review(&self) -> bool {
        true
    }

    fn escalate_after(&self) -> Option<u32> {
        Some(self.policy.max_attempts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hird::db::Db;
    use std::time::Duration;

    /// The gate checks the self-review rule itself rather than trusting core
    /// recusal to have done it, so the two are independent guards.
    #[test]
    fn the_gate_refuses_a_reviewer_who_held_the_work_on_its_own() {
        let db = Db::open_in_memory().unwrap();
        let ttl = Duration::from_secs(900);
        let gate = FactoryGate::new(
            Roles::new([Role::Builder, Role::Reviewer]),
            Policy::default(),
        );
        let work = db.tasks().create("/p", "w", "", 0, "cli").unwrap().seq;
        db.tasks().claim(work, "codex:1", ttl).unwrap();
        db.tasks().complete(work, "codex:1", "done").unwrap();
        let review = db.tasks().create("/p", "r", "", 0, "cli").unwrap().seq;
        db.recusals().add(review, work, "", "cli").unwrap();
        let task = db.tasks().get(review).unwrap();
        let tx = db.moves().begin().unwrap();
        let err = gate.may_claim(&tx, &task, "codex:1").unwrap_err();
        assert!(err.contains("nobody reviews their own work"), "{err}");
        let err = gate.may_claim(&tx, &task, "codex:2").unwrap_err();
        assert!(err.contains("different harness"), "{err}");
        gate.may_claim(&tx, &task, "copilot:1").unwrap();
    }
}
