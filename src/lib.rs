//! `hird` — a cross-harness agent work queue and shared assertion memory.
//!
//! Several AI coding agents, each in its own harness (Claude Code, Codex CLI,
//! Copilot, …), coordinate through one local SQLite database: a work queue with
//! atomic claiming and lease-based liveness, and an assertion store carrying
//! provenance. A human drives both from a `ratatui` TUI or the CLI.
//!
//! Layering:
//!
//! - [`model`] — domain types and the task status machine
//! - [`db`] — connection setup and schema migrations
//! - [`repo`] — the only place SQL is written
//! - [`witness`] — the only place the working tree is read
//! - [`exhibit`] — reading back the versions the witness kept: diffs of
//!   uncommitted work, and salvage of what was written over
//! - [`footing`] — the second reader of it, on memory's behalf: what an
//!   assertion was learned against, and whether that has moved since
//! - [`plan`] — a dependency graph as a file, which [`repo`] turns into rows
//! - [`graph`] — the board as one value, which every picture is drawn from
//! - [`digest`] — the trail folded into news, for a human coming back to it
//! - [`herald`] — the one push in a pull design: a configured command told
//!   when a task becomes claimable, so idle agents can be summoned
//! - [`mcp`], [`cli`], [`tui`], [`web`] — the front ends, which call [`repo`]

pub mod capability;
pub mod cli;
pub mod config;
pub mod db;
pub mod digest;
pub mod error;
pub mod exhibit;
pub mod fmt;
pub mod footing;
pub mod gate;
pub mod glob;
pub mod graph;
pub mod hash;
pub mod herald;
pub mod identity;
pub mod install;
pub mod mcp;
pub mod model;
pub mod plan;
pub mod register;
pub mod repo;
pub mod rollup;
pub mod tui;
pub mod usage_hook;
pub mod web;
pub mod witness;

pub use config::Config;
pub use db::Db;
pub use error::{Error, Result};
