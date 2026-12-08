//! Task tags: free-form labels that cut across groups — `security`, `perf`.
//!
//! A tag decides nothing. Claiming, readiness, priority and `task_next` never
//! read one; tags exist so a human can find and read work across the tree
//! that groups (§34) arrange it in. Humans write them — on the command line
//! and in plans — and agents read them on the task results they already get.

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::error::{Error, Result};
use crate::model::{now_ts, EventKind};

/// Normalize, validate, sort and deduplicate tags. The grammar is the one
/// capability labels use, so a tag reads the same in a plan, a flag or a list.
pub fn normalize_all<I, S>(tags: I) -> Result<Vec<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    crate::capability::normalize_tokens(tags, "tag")
}

/// Repository over `task_tags`.
pub struct Tags<'a> {
    conn: &'a Connection,
}

impl<'a> Tags<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Tags<'a> {
        Tags { conn }
    }

    /// Add `add` to a task's tags and take `remove` off them, in one step.
    /// Returns the tags the task now has.
    ///
    /// Removing a tag the task does not have is refused before anything is
    /// written: on the command line that is nearly always a typo, and saying
    /// nothing would leave the human believing the tag is gone.
    pub fn change(
        &self,
        seq: i64,
        add: &[String],
        remove: &[String],
        actor: &str,
    ) -> Result<Vec<String>> {
        let add = normalize_all(add)?;
        let remove = normalize_all(remove)?;
        if let Some(both) = add.iter().find(|t| remove.contains(t)) {
            return Err(Error::invalid(format!(
                "tag {both:?} is both added and removed; say which one you mean"
            )));
        }
        let tx = Transaction::new_unchecked(self.conn, TransactionBehavior::Immediate)?;
        let id = id_for_seq(&tx, seq)?;
        let current = for_id(&tx, &id)?;
        if let Some(absent) = remove.iter().find(|t| !current.contains(t)) {
            return Err(Error::invalid(format!(
                "task {seq} has no tag {absent:?}; `hird tag {seq}` lists the ones it has"
            )));
        }
        let mut next: Vec<String> = current
            .into_iter()
            .filter(|t| !remove.contains(t))
            .chain(add)
            .collect();
        next.sort();
        next.dedup();
        set_in_tx(&tx, &id, &next, actor, &now_ts())?;
        tx.commit()?;
        Ok(next)
    }

    /// Replace a task's tags with `tags`. Returns them, normalized.
    pub fn set(&self, seq: i64, tags: &[String], actor: &str) -> Result<Vec<String>> {
        let normalized = normalize_all(tags)?;
        let tx = Transaction::new_unchecked(self.conn, TransactionBehavior::Immediate)?;
        let id = id_for_seq(&tx, seq)?;
        set_in_tx(&tx, &id, &normalized, actor, &now_ts())?;
        tx.commit()?;
        Ok(normalized)
    }

    /// Tags on one task, sorted.
    pub fn for_task(&self, seq: i64) -> Result<Vec<String>> {
        let id = id_for_seq(self.conn, seq)?;
        for_id(self.conn, &id)
    }
}

/// Make `tags` (already normalized) a task's whole tag set, recording what
/// changed on its trail. Writing the set it already has records nothing.
pub(crate) fn set_in_tx(
    tx: &Transaction<'_>,
    task_id: &str,
    tags: &[String],
    actor: &str,
    now: &str,
) -> Result<()> {
    let current = for_id(tx, task_id)?;
    if current == tags {
        return Ok(());
    }
    tx.execute("DELETE FROM task_tags WHERE task_id = ?1", [task_id])?;
    for tag in tags {
        tx.execute(
            "INSERT INTO task_tags (task_id, tag) VALUES (?1, ?2)",
            params![task_id, tag],
        )?;
    }
    let added: Vec<&str> = tags
        .iter()
        .filter(|t| !current.contains(t))
        .map(String::as_str)
        .collect();
    let removed: Vec<&str> = current
        .iter()
        .filter(|t| !tags.contains(t))
        .map(String::as_str)
        .collect();
    let mut parts = Vec::new();
    if !added.is_empty() {
        parts.push(format!("tagged {}", added.join(", ")));
    }
    if !removed.is_empty() {
        parts.push(format!("untagged {}", removed.join(", ")));
    }
    super::tasks::insert_event(
        tx,
        task_id,
        now,
        actor,
        EventKind::Tagged,
        &parts.join("; "),
    )?;
    Ok(())
}

pub(crate) fn for_id(conn: &Connection, task_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT tag FROM task_tags WHERE task_id = ?1 ORDER BY tag")?;
    let rows = stmt.query_map([task_id], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn id_for_seq(conn: &Connection, seq: i64) -> Result<String> {
    conn.query_row("SELECT id FROM tasks WHERE seq = ?1", [seq], |row| {
        row.get(0)
    })
    .optional()?
    .ok_or(Error::TaskNotFound { seq })
}

#[cfg(test)]
mod tests {
    use crate::db::Db;
    use crate::model::EventKind;

    fn task(db: &Db) -> i64 {
        db.tasks().create("/tmp/p", "t", "", 0, "cli").unwrap().seq
    }

    #[test]
    fn tags_are_normalized_and_replaceable() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        let tags = db
            .tags()
            .set(
                seq,
                &[" Security ".into(), "perf".into(), "perf".into()],
                "cli",
            )
            .unwrap();
        assert_eq!(tags, vec!["perf", "security"]);
        assert_eq!(db.tags().for_task(seq).unwrap(), tags);
        db.tags().set(seq, &[], "cli").unwrap();
        assert!(db.tags().for_task(seq).unwrap().is_empty());
    }

    #[test]
    fn a_change_adds_and_removes_in_one_trail_event() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        db.tags().set(seq, &["perf".into()], "cli").unwrap();
        let now = db
            .tags()
            .change(seq, &["security".into()], &["perf".into()], "cli")
            .unwrap();
        assert_eq!(now, vec!["security"]);

        let id = db.tasks().get(seq).unwrap().id;
        // Both events can land in the same instant, so compare them unordered.
        let mut tagged: Vec<String> = db
            .tasks()
            .events(&id, 50)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EventKind::Tagged)
            .map(|e| e.detail)
            .collect();
        tagged.sort();
        assert_eq!(
            tagged,
            vec!["tagged perf", "tagged security; untagged perf"]
        );
    }

    #[test]
    fn removing_a_tag_the_task_lacks_is_refused_and_changes_nothing() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        db.tags().set(seq, &["security".into()], "cli").unwrap();
        let err = db
            .tags()
            .change(seq, &["perf".into()], &["secrity".into()], "cli")
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no tag \"secrity\""), "{err}");
        assert_eq!(db.tags().for_task(seq).unwrap(), vec!["security"]);
    }

    #[test]
    fn a_bad_tag_is_refused_by_name() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        let err = db
            .tags()
            .set(seq, &["has space".into()], "cli")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("tag \"has space\""), "{err}");
    }

    #[test]
    fn rewriting_the_same_tags_records_nothing() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        db.tags().set(seq, &["perf".into()], "cli").unwrap();
        db.tags().set(seq, &["perf".into()], "cli").unwrap();
        let id = db.tasks().get(seq).unwrap().id;
        let count = db
            .tasks()
            .events(&id, 50)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EventKind::Tagged)
            .count();
        assert_eq!(count, 1);
    }

    const TTL: std::time::Duration = std::time::Duration::from_secs(900);

    #[test]
    fn split_pieces_carry_the_tags_of_the_task_they_came_from() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        db.tags().set(seq, &["security".into()], "cli").unwrap();
        db.tasks().claim(seq, "codex:1", TTL).unwrap();
        let piece = |title| crate::repo::Subtask {
            title,
            body: "",
            priority: None,
            paths: &[],
            requirements: &[],
        };
        let (_, children) = db
            .tasks()
            .split(seq, "codex:1", &[piece("one"), piece("two")], false)
            .unwrap();
        for child in &children {
            assert_eq!(db.tags().for_task(child.seq).unwrap(), vec!["security"]);
        }
    }

    #[test]
    fn a_claim_carries_the_tags_and_lists_show_them() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        db.tags()
            .set(seq, &["perf".into(), "security".into()], "cli")
            .unwrap();
        let listed = db
            .tasks()
            .list(&crate::repo::ProjectScope::All, None)
            .unwrap();
        assert_eq!(listed[0].tags, vec!["perf", "security"]);
        let claim = db
            .tasks()
            .claim_scoped_with_capabilities(
                seq,
                "codex:1",
                TTL,
                &[],
                crate::repo::OnConflict::Report,
                crate::model::Clearance::Done,
                &[],
            )
            .unwrap();
        assert_eq!(claim.tags, vec!["perf", "security"]);
    }

    #[test]
    fn a_filed_review_carries_the_tags_of_the_work_it_judges() {
        let db = Db::open_in_memory().unwrap();
        let seq = task(&db);
        db.scopes()
            .declare(
                seq,
                &["src/auth.rs".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )
            .unwrap();
        db.tags().set(seq, &["security".into()], "cli").unwrap();
        db.tasks().set_review(seq, true, "cli").unwrap();
        db.tasks().claim(seq, "codex:9f2c", TTL).unwrap();
        let review = db
            .tasks()
            .complete(seq, "codex:9f2c", "hardened the login")
            .unwrap()
            .review
            .unwrap();
        assert_eq!(db.tags().for_task(review).unwrap(), vec!["security"]);
    }
}
