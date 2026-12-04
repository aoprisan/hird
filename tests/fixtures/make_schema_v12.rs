//! How `schema-v12.db` was made — kept for the record, not compiled.
//!
//! Run once against the hird library at schema version 12 (commit e232026 plus
//! the Step 0 plan), from a scratch crate with `hird = { path = "..." }`, then
//! checkpointed, switched to `journal_mode=DELETE` and vacuumed at a 512-byte
//! page size so the fixture is one small file. Regenerating it from a newer
//! hird would defeat the point: it must stay a database an *old* binary wrote.

use hird::db::Db;
use hird::model::Verdict;
use hird::repo::{NewAssertion, OnConflict};
use std::time::Duration;

fn main() {
    let path = std::env::args().nth(1).unwrap();
    let db = Db::open(&path).unwrap();
    let p = "/work/acme";
    let ttl = Duration::from_secs(60 * 60 * 24 * 365 * 50);
    let (a, b) = ("claude-code:aa11", "codex:bb22");
    let t = db.tasks();
    let mk = |title: &str| t.create(p, title, "brief", 1, "cli").unwrap().seq;

    let open = mk("open task");                       // 1
    let claimed = mk("claimed task");                 // 2
    t.claim(claimed, a, ttl).unwrap();
    let progress = mk("in progress task");            // 3
    t.claim(progress, b, ttl).unwrap();
    t.update(progress, b, true, "started", ttl).unwrap();
    let done = mk("done task");                       // 4
    t.claim(done, a, ttl).unwrap();
    t.complete_with(done, a, "did it", None).unwrap();
    let failed = mk("failed task");                   // 5
    t.claim(failed, b, ttl).unwrap();
    t.fail(failed, b, "could not").unwrap();
    let cancelled = mk("cancelled task");             // 6
    t.cancel(cancelled, "cli", "not needed").unwrap();
    let blocked = mk("blocked task");                 // 7
    db.deps().add(blocked, open, "cli").unwrap();
    db.deps().add(blocked, done, "cli").unwrap();

    // Reviewed work: sent back once, then upheld.
    let work = mk("reviewed work");                   // 8
    t.set_review(work, true, "cli").unwrap();
    db.scopes().declare(work, &["src/lib.rs".to_string()], "cli", OnConflict::Report).unwrap();
    t.claim(work, a, ttl).unwrap();
    let r1 = t.complete_with(work, a, "first try", None).unwrap().review.unwrap(); // 9
    t.claim(r1, b, ttl).unwrap();
    t.complete_with(r1, b, "the error path drops the lock", Some(Verdict::SentBack)).unwrap();
    t.claim(work, a, ttl).unwrap();
    let r2 = t.complete_with(work, a, "second try", None).unwrap().review.unwrap(); // 10
    t.claim(r2, b, ttl).unwrap();
    t.complete_with(r2, b, "looks right", Some(Verdict::Upheld)).unwrap();

    // A question waiting on a human, and one answered.
    let asking = mk("asking task");                   // 11
    t.claim(asking, a, ttl).unwrap();
    t.release_asking(asking, a, "need input", "which API version?").unwrap();
    let answered = mk("answered task");               // 12
    t.claim(answered, b, ttl).unwrap();
    t.release_asking(answered, b, "need input", "keep the old flag?").unwrap();
    db.questions().answer(answered, "cli", "yes").unwrap();

    db.requirements().set(open, &["browser".to_string()], "cli").unwrap();
    db.recusals().add(open, failed, "second pair of eyes", "cli").unwrap();
    db.memory().store(NewAssertion { project: p, content: "migrations apply on open", tags: "schema", actor: a, task_seq: Some(done) }).unwrap();
    db.recesses().call("/work/other", "stood down", "cli").unwrap();
    println!("schema {}", db.schema_version().unwrap());
}
