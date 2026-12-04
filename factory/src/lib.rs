//! `hird-factory` — the factory policy over the hird queue.
//!
//! Core hird is a queue: tasks, leases, dependencies, reviews that file
//! themselves, verdicts that act. It has no roles and no notion of a change
//! being *in*. A software factory needs both: builders build, reviewers who
//! did not build review, CI gates, humans decide, and work is finished when it
//! is merged rather than when its author says so.
//!
//! This crate is that policy and nothing else. It stores no state of its own
//! that core could not also read: a task's [`Stage`] is *derived* from core
//! status, the review tasks recused from it, its verdicts, its gate reports and
//! its merge. Roles come from whoever serves the connection — `hird-server`
//! reads them from the operator's roster — and are enforced two ways:
//!
//! - [`FactoryGate`] sits in front of the twelve core tools, inside the
//!   transactions that claim and finish work.
//! - [`Factory`] performs the moves no core tool offers — a CI report, a merge,
//!   a human's decision — each in one `IMMEDIATE` transaction that checks the
//!   stage it moves from.
//!
//! The rules themselves are data: [`transitions::RULES`] is the table every
//! allowed and forbidden move is tested against.

pub mod gate;
pub mod ops;
pub mod policy;
mod repo;
pub mod role;
pub mod stage;
pub mod transitions;

pub use gate::FactoryGate;
pub use ops::{Decision, Factory, Moved};
pub use policy::Policy;
pub use role::{Role, Roles};
pub use stage::{Stage, StageOf};
