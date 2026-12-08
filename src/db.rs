//! Database handle: connection setup, pragmas and schema migrations.
//!
//! One SQLite file backs every `hird` process on the machine. Concurrency is
//! handled by WAL plus a busy timeout; every write is a short transaction and
//! there is no daemon holding the file open.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::error::Result;
use crate::repo::{
    Bookmarks, Deps, Events, Footings, Memory, Plans, Questions, Recall, Recesses, Recusals,
    Requirements, Scopes, Tags, Tasks, Verdicts, Witnessed,
};

/// Numbered migrations, applied in order and recorded in `meta.schema_version`.
const MIGRATIONS: &[&str] = &[
    // 1 — initial schema
    r#"
CREATE TABLE tasks (
  id          TEXT PRIMARY KEY,
  seq         INTEGER UNIQUE NOT NULL,
  project     TEXT NOT NULL,
  title       TEXT NOT NULL,
  body        TEXT NOT NULL DEFAULT '',
  status      TEXT NOT NULL DEFAULT 'open'
              CHECK (status IN ('open','claimed','in_progress','done','failed','cancelled')),
  priority    INTEGER NOT NULL DEFAULT 0,
  claimed_by  TEXT,
  lease_expires_at TEXT,
  result      TEXT,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);

CREATE TABLE task_events (
  id         TEXT PRIMARY KEY,
  task_id    TEXT NOT NULL REFERENCES tasks(id),
  at         TEXT NOT NULL,
  actor      TEXT NOT NULL,
  kind       TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT ''
);

CREATE TABLE assertions (
  id         TEXT PRIMARY KEY,
  project    TEXT NOT NULL,
  content    TEXT NOT NULL,
  tags       TEXT NOT NULL DEFAULT '',
  actor      TEXT NOT NULL,
  task_id    TEXT REFERENCES tasks(id),
  superseded_by TEXT REFERENCES assertions(id),
  created_at TEXT NOT NULL
);

CREATE VIRTUAL TABLE assertions_fts USING fts5(
  content, tags, content='assertions', content_rowid='rowid'
);

CREATE TRIGGER assertions_fts_ai AFTER INSERT ON assertions BEGIN
  INSERT INTO assertions_fts(rowid, content, tags)
  VALUES (new.rowid, new.content, new.tags);
END;

CREATE TRIGGER assertions_fts_ad AFTER DELETE ON assertions BEGIN
  INSERT INTO assertions_fts(assertions_fts, rowid, content, tags)
  VALUES ('delete', old.rowid, old.content, old.tags);
END;

CREATE TRIGGER assertions_fts_au AFTER UPDATE ON assertions BEGIN
  INSERT INTO assertions_fts(assertions_fts, rowid, content, tags)
  VALUES ('delete', old.rowid, old.content, old.tags);
  INSERT INTO assertions_fts(rowid, content, tags)
  VALUES (new.rowid, new.content, new.tags);
END;

CREATE INDEX idx_tasks_project_status ON tasks(project, status);
CREATE INDEX idx_tasks_status_lease ON tasks(status, lease_expires_at);
CREATE INDEX idx_task_events_task_at ON task_events(task_id, at);
CREATE INDEX idx_assertions_project_current ON assertions(project, superseded_by);

INSERT INTO meta(key, value) VALUES ('next_seq', '1');
"#,
    // 2 — dependencies between tasks, and the file scopes tasks declare
    r#"
CREATE TABLE task_deps (
  task_id       TEXT NOT NULL REFERENCES tasks(id),
  depends_on_id TEXT NOT NULL REFERENCES tasks(id),
  actor         TEXT NOT NULL,
  created_at    TEXT NOT NULL,
  PRIMARY KEY (task_id, depends_on_id),
  CHECK (task_id <> depends_on_id)
);

CREATE INDEX idx_task_deps_depends_on ON task_deps(depends_on_id);

CREATE TABLE task_paths (
  id          TEXT PRIMARY KEY,
  task_id     TEXT NOT NULL REFERENCES tasks(id),
  pattern     TEXT NOT NULL,
  declared_by TEXT NOT NULL,
  at          TEXT NOT NULL,
  UNIQUE (task_id, pattern)
);

CREATE INDEX idx_task_paths_task ON task_paths(task_id);
"#,
    // 3 — the witness: what the working tree says actually happened
    r#"
CREATE TABLE task_witness (
  task_id    TEXT PRIMARY KEY REFERENCES tasks(id),
  head       TEXT NOT NULL DEFAULT '',
  tree       TEXT NOT NULL DEFAULT '{}',
  at         TEXT NOT NULL
);

CREATE TABLE task_changes (
  id         TEXT PRIMARY KEY,
  task_id    TEXT NOT NULL REFERENCES tasks(id),
  path       TEXT NOT NULL,
  kind       TEXT NOT NULL CHECK (kind IN ('added','modified','deleted')),
  hash       TEXT NOT NULL DEFAULT '',
  first_seen TEXT NOT NULL,
  last_seen  TEXT NOT NULL,
  UNIQUE (task_id, path)
);

CREATE INDEX idx_task_changes_path ON task_changes(path);
CREATE INDEX idx_task_changes_task ON task_changes(task_id);
"#,
    // 4 — the name a plan file gave a task, so a plan can be applied twice
    r#"
CREATE TABLE task_plan_nodes (
  task_id    TEXT PRIMARY KEY REFERENCES tasks(id),
  project    TEXT NOT NULL,
  plan       TEXT NOT NULL,
  node       TEXT NOT NULL,
  at         TEXT NOT NULL,
  UNIQUE (project, plan, node)
);
"#,
    // 5 — the footing under an assertion: the files it was read off, the
    //     versions they were in, and everyone who has said it since
    r#"
CREATE TABLE assertion_footing (
  assertion_id TEXT NOT NULL REFERENCES assertions(id),
  path         TEXT NOT NULL,
  hash         TEXT NOT NULL DEFAULT '',
  -- 1 when the author named this file rather than hird deriving it from the
  -- task. A named footing is never overruled by settling.
  named        INTEGER NOT NULL DEFAULT 0,
  at           TEXT NOT NULL,
  PRIMARY KEY (assertion_id, path)
);

CREATE INDEX idx_assertion_footing_path ON assertion_footing(path);

CREATE TABLE assertion_affirmations (
  assertion_id TEXT NOT NULL REFERENCES assertions(id),
  actor        TEXT NOT NULL,
  at           TEXT NOT NULL,
  PRIMARY KEY (assertion_id, actor)
);
"#,
    // 6 — recusal: work one harness must not be the one to check
    r#"
CREATE TABLE task_recusals (
  task_id      TEXT NOT NULL REFERENCES tasks(id),
  -- Whoever worked this task is barred from working task_id.
  from_task_id TEXT NOT NULL REFERENCES tasks(id),
  reason       TEXT NOT NULL DEFAULT '',
  actor        TEXT NOT NULL,
  at           TEXT NOT NULL,
  PRIMARY KEY (task_id, from_task_id),
  CHECK (task_id <> from_task_id)
);

CREATE INDEX idx_task_recusals_from ON task_recusals(from_task_id);

-- 1 when finishing this task should put its work in front of somebody else.
ALTER TABLE tasks ADD COLUMN review INTEGER NOT NULL DEFAULT 0;
"#,
    // 7 — the verdict: what a review concluded, on the record, acted on
    r#"
CREATE TABLE task_verdicts (
  id        TEXT PRIMARY KEY,
  -- The review that delivered the verdict.
  review_id TEXT NOT NULL REFERENCES tasks(id),
  -- The work it judged.
  task_id   TEXT NOT NULL REFERENCES tasks(id),
  verdict   TEXT NOT NULL CHECK (verdict IN ('upheld','sent_back')),
  -- Whoever's work was judged: the holder of record when the verdict landed.
  worker    TEXT NOT NULL DEFAULT '',
  -- Whoever delivered it.
  reviewer  TEXT NOT NULL,
  at        TEXT NOT NULL,
  CHECK (review_id <> task_id)
);

CREATE INDEX idx_task_verdicts_task ON task_verdicts(task_id);
CREATE INDEX idx_task_verdicts_review ON task_verdicts(review_id);
"#,
    // 8 — the exhibit: the file versions the witness saw, kept by content
    r#"
CREATE TABLE witness_blobs (
  -- The same content hash the witness records everywhere else, so a hash in
  -- a baseline or a change row is also the key to what the file said.
  hash    TEXT PRIMARY KEY,
  content BLOB NOT NULL,
  size    INTEGER NOT NULL,
  -- When this version was last seen, not first: re-sighting refreshes it,
  -- which is what keeps pruning from throwing away versions still in play.
  at      TEXT NOT NULL
);
"#,
    // 9 — the tenure: a task remembers every hand that held it. A fresh claim
    //     used to overwrite the previous holder's baseline and footprint; now
    //     it archives them first, one row per holding.
    r#"
-- Who the baseline was taken for, so an archived tenure can say whose
-- holding it describes without replaying the event trail.
ALTER TABLE task_witness ADD COLUMN holder TEXT NOT NULL DEFAULT '';

CREATE TABLE task_tenures (
  id       TEXT PRIMARY KEY,
  task_id  TEXT NOT NULL REFERENCES tasks(id),
  -- 1-based per task, in the order the holdings ended.
  n        INTEGER NOT NULL,
  holder   TEXT NOT NULL DEFAULT '',
  began_at TEXT NOT NULL,
  -- How the holding ended: completed, failed, released, lease_expired or
  -- cancelled. Empty when the trail could not say.
  ended    TEXT NOT NULL DEFAULT '',
  ended_at TEXT NOT NULL DEFAULT '',
  -- The baseline the holding was measured against, verbatim from
  -- task_witness: the commit and the fingerprint of what was dirty.
  head     TEXT NOT NULL DEFAULT '',
  tree     TEXT NOT NULL DEFAULT '{}',
  archived_at TEXT NOT NULL,
  UNIQUE (task_id, n)
);

CREATE INDEX idx_task_tenures_task ON task_tenures(task_id);

CREATE TABLE tenure_changes (
  tenure_id  TEXT NOT NULL REFERENCES task_tenures(id),
  path       TEXT NOT NULL,
  kind       TEXT NOT NULL CHECK (kind IN ('added','modified','deleted')),
  hash       TEXT NOT NULL DEFAULT '',
  first_seen TEXT NOT NULL,
  last_seen  TEXT NOT NULL,
  PRIMARY KEY (tenure_id, path)
);

CREATE INDEX idx_tenure_changes_hash ON tenure_changes(hash);
"#,
    // 10 — the question: work that waits for an answer rather than churning
    //      through agents that cannot supply it
    r#"
CREATE TABLE task_questions (
  id          TEXT PRIMARY KEY,
  task_id     TEXT NOT NULL REFERENCES tasks(id),
  n           INTEGER NOT NULL,
  asked_by    TEXT NOT NULL,
  question    TEXT NOT NULL,
  asked_at    TEXT NOT NULL,
  answer      TEXT,
  answered_by TEXT,
  answered_at TEXT,
  UNIQUE (task_id, n)
);

CREATE INDEX idx_task_questions_task ON task_questions(task_id, n);
CREATE UNIQUE INDEX idx_task_questions_one_open
  ON task_questions(task_id) WHERE answer IS NULL;
"#,
    // 11 — the fit: work states what a claimant must be equipped to do
    r#"
CREATE TABLE task_requirements (
  task_id    TEXT NOT NULL REFERENCES tasks(id),
  capability TEXT NOT NULL,
  PRIMARY KEY (task_id, capability)
);

CREATE INDEX idx_task_requirements_capability
  ON task_requirements(capability, task_id);
"#,
    // 12 — the recess: a project's queue stood down by the human. A row here
    //      is the whole state: while it exists nothing is handed out, and
    //      `hird resume` deletes it.
    r#"
CREATE TABLE project_recess (
  project TEXT PRIMARY KEY,
  reason  TEXT NOT NULL DEFAULT '',
  actor   TEXT NOT NULL,
  at      TEXT NOT NULL
);
"#,
    // 13 — the audit: every event says which model and role acted, which
    //      state it moved the task between and on what evidence; the trail
    //      becomes append-only by construction rather than by convention; and
    //      a merge is a fact the queue can hold.
    r#"
ALTER TABLE task_events ADD COLUMN model      TEXT NOT NULL DEFAULT '';
ALTER TABLE task_events ADD COLUMN role       TEXT NOT NULL DEFAULT '';
ALTER TABLE task_events ADD COLUMN from_state TEXT NOT NULL DEFAULT '';
ALTER TABLE task_events ADD COLUMN to_state   TEXT NOT NULL DEFAULT '';
-- JSON when present: whatever the actor offered to justify the move.
ALTER TABLE task_events ADD COLUMN evidence   TEXT NOT NULL DEFAULT '';

-- What an actor string was running as. Written once per session, the first
-- time it acts with a model or role to declare; events are stamped from it.
CREATE TABLE agent_sessions (
  actor      TEXT PRIMARY KEY,
  model      TEXT NOT NULL DEFAULT '',
  role       TEXT NOT NULL DEFAULT '',
  first_seen TEXT NOT NULL
);

CREATE TABLE task_merges (
  id       TEXT PRIMARY KEY,
  task_id  TEXT NOT NULL REFERENCES tasks(id),
  actor    TEXT NOT NULL,
  model    TEXT NOT NULL DEFAULT '',
  -- A commit SHA or a PR URL: what says the work is in.
  evidence TEXT NOT NULL,
  at       TEXT NOT NULL
);

CREATE INDEX idx_task_merges_task ON task_merges(task_id);

CREATE TRIGGER task_events_no_update BEFORE UPDATE ON task_events
BEGIN SELECT RAISE(ABORT, 'task_events is append-only'); END;
CREATE TRIGGER task_events_no_delete BEFORE DELETE ON task_events
BEGIN SELECT RAISE(ABORT, 'task_events is append-only'); END;
CREATE TRIGGER task_merges_no_update BEFORE UPDATE ON task_merges
BEGIN SELECT RAISE(ABORT, 'task_merges is append-only'); END;
CREATE TRIGGER task_merges_no_delete BEFORE DELETE ON task_merges
BEGIN SELECT RAISE(ABORT, 'task_merges is append-only'); END;
CREATE TRIGGER agent_sessions_no_update BEFORE UPDATE ON agent_sessions
BEGIN SELECT RAISE(ABORT, 'agent_sessions is written once per session'); END;
"#,
    // 14 — attempts: every time a task's work was rejected, by whom, and what
    //      the gate said. Backfilled from the verdicts that sent work back
    //      before this table existed, so no history is lost to the upgrade.
    r#"
CREATE TABLE task_attempts (
  id       TEXT PRIMARY KEY,
  task_id  TEXT NOT NULL REFERENCES tasks(id),
  -- 1-based per task, in the order the rejections landed.
  n        INTEGER NOT NULL,
  -- Whose work was rejected, and what it ran.
  holder   TEXT NOT NULL DEFAULT '',
  model    TEXT NOT NULL DEFAULT '',
  outcome  TEXT NOT NULL
           CHECK (outcome IN ('sent_back','ci_failed','failed','human_rejected')),
  -- Who rejected it: a review's seq, `CI`, or the holder itself.
  source   TEXT NOT NULL DEFAULT '',
  actor    TEXT NOT NULL,
  -- What the gate said: findings, test output, the failure reason.
  output   TEXT NOT NULL DEFAULT '',
  at       TEXT NOT NULL,
  UNIQUE (task_id, n)
);

CREATE INDEX idx_task_attempts_task ON task_attempts(task_id, n);

CREATE TRIGGER task_attempts_no_update BEFORE UPDATE ON task_attempts
BEGIN SELECT RAISE(ABORT, 'task_attempts is append-only'); END;
CREATE TRIGGER task_attempts_no_delete BEFORE DELETE ON task_attempts
BEGIN SELECT RAISE(ABORT, 'task_attempts is append-only'); END;

INSERT INTO task_attempts (id, task_id, n, holder, outcome, source, actor, output, at)
SELECT v.id,
       v.task_id,
       ROW_NUMBER() OVER (PARTITION BY v.task_id ORDER BY v.at, v.rowid),
       v.worker,
       'sent_back',
       'review ' || r.seq,
       v.reviewer,
       COALESCE(r.result, ''),
       v.at
FROM task_verdicts v JOIN tasks r ON r.id = v.review_id
WHERE v.verdict = 'sent_back';
"#,
    // 15 — links: where a task's work lives — its branch, its worktree, its
    //      pull request. Current state only; every change also lands on the
    //      append-only trail as a `linked` event, so the history is kept there.
    r#"
CREATE TABLE task_links (
  task_id    TEXT PRIMARY KEY REFERENCES tasks(id),
  branch     TEXT NOT NULL DEFAULT '',
  worktree   TEXT NOT NULL DEFAULT '',
  pr_url     TEXT NOT NULL DEFAULT '',
  updated_by TEXT NOT NULL,
  at         TEXT NOT NULL
);
"#,
    // 16 — groups: a tree of named groups (a release, a feature) and at most
    //      one group per task. A group is not a task: nothing claims it, and
    //      its state is derived from the tasks under it, never stored.
    //      Membership changes land on the trail as `grouped` events.
    r#"
CREATE TABLE task_groups (
  id         TEXT PRIMARY KEY,
  project    TEXT NOT NULL,
  parent_id  TEXT REFERENCES task_groups(id),
  slug       TEXT NOT NULL,
  title      TEXT NOT NULL DEFAULT '',
  body       TEXT NOT NULL DEFAULT '',
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL
);
-- Not a table UNIQUE: SQLite treats NULLs as distinct, which would let two
-- roots share a slug.
CREATE UNIQUE INDEX task_groups_path
  ON task_groups(project, COALESCE(parent_id, ''), slug);
CREATE INDEX task_groups_parent ON task_groups(parent_id);

CREATE TABLE task_group_members (
  task_id  TEXT PRIMARY KEY REFERENCES tasks(id),
  group_id TEXT NOT NULL REFERENCES task_groups(id),
  actor    TEXT NOT NULL,
  at       TEXT NOT NULL
);
CREATE INDEX task_group_members_group ON task_group_members(group_id);
"#,
    // 17 — tags: free-form labels that cut across groups (`security`, `perf`).
    //      A tag decides nothing about who works what; it is for finding and
    //      reading work. Changes land on the trail as `tagged` events.
    r#"
CREATE TABLE task_tags (
  task_id  TEXT NOT NULL REFERENCES tasks(id),
  tag      TEXT NOT NULL,
  PRIMARY KEY (task_id, tag)
);
CREATE INDEX task_tags_tag ON task_tags(tag, task_id);
"#,
    // 18 — usage: the tokens each holder reports spending on a task. One row
    //      per report, append-only; a task's total is the sum, never stored.
    r#"
CREATE TABLE task_usage (
  id            TEXT PRIMARY KEY,
  task_id       TEXT NOT NULL REFERENCES tasks(id),
  holder        TEXT NOT NULL,
  model         TEXT NOT NULL DEFAULT '',
  input_tokens  INTEGER NOT NULL CHECK (input_tokens >= 0),
  output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
  at            TEXT NOT NULL
);
CREATE INDEX idx_task_usage_task ON task_usage(task_id);

CREATE TRIGGER task_usage_no_update BEFORE UPDATE ON task_usage
BEGIN SELECT RAISE(ABORT, 'task_usage is append-only'); END;
CREATE TRIGGER task_usage_no_delete BEFORE DELETE ON task_usage
BEGIN SELECT RAISE(ABORT, 'task_usage is append-only'); END;
"#,
];

/// An open connection to the hird database.
///
/// All SQL lives behind this handle's repositories; the MCP, CLI and TUI
/// layers only ever touch [`Db::tasks`] and [`Db::memory`].
pub struct Db {
    conn: Connection,
    path: PathBuf,
}

impl Db {
    /// Open (creating if needed) the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Db> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    crate::error::Error::invalid(format!(
                        "cannot create database directory {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let conn = Connection::open(&path)?;
        Self::from_connection(conn, path)
    }

    /// Open a private in-memory database. Used by tests.
    pub fn open_in_memory() -> Result<Db> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, PathBuf::from(":memory:"))
    }

    fn from_connection(conn: Connection, path: PathBuf) -> Result<Db> {
        // `journal_mode` returns a row, so it needs `query_row` rather than
        // `execute_batch` on some builds; pragma_update_and_check handles both.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Db { conn, path };
        db.migrate()?;
        Ok(db)
    }

    /// The path this handle was opened from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Raw connection access, for tests that need to set up states the
    /// repository layer deliberately refuses to create.
    #[cfg(test)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Where a human reader last looked at the trail.
    pub fn bookmarks(&self) -> Bookmarks<'_> {
        Bookmarks::new(&self.conn)
    }

    /// Task and task-event repository.
    pub fn tasks(&self) -> Tasks<'_> {
        Tasks::new(&self.conn)
    }

    /// Questions that keep otherwise-open tasks waiting for human input.
    pub fn questions(&self) -> Questions<'_> {
        Questions::new(&self.conn)
    }

    /// Capabilities a worker must advertise before claiming a task.
    pub fn requirements(&self) -> Requirements<'_> {
        Requirements::new(&self.conn)
    }

    /// Free-form labels on tasks, for finding work across groups.
    pub fn tags(&self) -> Tags<'_> {
        Tags::new(&self.conn)
    }

    /// The event trail read across tasks, in the order things happened.
    pub fn events(&self) -> Events<'_> {
        Events::new(&self.conn)
    }

    /// Assertion repository.
    pub fn memory(&self) -> Memory<'_> {
        Memory::new(&self.conn)
    }

    /// Task dependency graph repository.
    pub fn deps(&self) -> Deps<'_> {
        Deps::new(&self.conn)
    }

    /// Declared file scope repository.
    pub fn scopes(&self) -> Scopes<'_> {
        Scopes::new(&self.conn)
    }

    /// Plan filing: a whole graph of tasks in one transaction.
    pub fn plans(&self) -> Plans<'_> {
        Plans::new(&self.conn)
    }

    /// What the working tree was seen to do while tasks were held.
    pub fn witnessed(&self) -> Witnessed<'_> {
        Witnessed::new(&self.conn)
    }

    /// What assertions were learned against, and who else has said them.
    pub fn footings(&self) -> Footings<'_> {
        Footings::new(&self.conn)
    }

    /// Who must not work a task, because of what they already worked.
    pub fn recusals(&self) -> Recusals<'_> {
        Recusals::new(&self.conn)
    }

    /// Projects the human has stood down, and the standing down of them.
    pub fn recesses(&self) -> Recesses<'_> {
        Recesses::new(&self.conn)
    }

    /// Every rejected attempt at a task.
    pub fn attempts(&self) -> crate::repo::Attempts<'_> {
        crate::repo::Attempts::new(&self.conn)
    }

    /// Where each task's work lives: branch, worktree, pull request.
    pub fn links(&self) -> crate::repo::Links<'_> {
        crate::repo::Links::new(&self.conn)
    }

    /// Groups of tasks — a release, a feature — and which task is in which.
    pub fn groups(&self) -> crate::repo::Groups<'_> {
        crate::repo::Groups::new(&self.conn)
    }

    /// Tokens each holder reported spending on a task.
    pub fn usage(&self) -> crate::repo::Usage<'_> {
        crate::repo::Usage::new(&self.conn)
    }

    /// The primitives a policy layer composes its transitions from.
    pub fn moves(&self) -> crate::repo::moves::Moves<'_> {
        crate::repo::moves::Moves::new(&self.conn)
    }

    /// The trail read as a record of transitions, and what sessions run as.
    pub fn audit(&self) -> crate::repo::Audit<'_> {
        crate::repo::Audit::new(&self.conn)
    }

    /// What reviews concluded, and what the queue did about it.
    pub fn verdicts(&self) -> Verdicts<'_> {
        Verdicts::new(&self.conn)
    }

    /// The memory relevant to a task, derived from the other three.
    pub fn recall(&self) -> Recall<'_> {
        Recall::new(&self.conn)
    }

    /// The schema version currently applied.
    pub fn schema_version(&self) -> Result<u32> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .ok();
        Ok(raw.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    fn migrate(&self) -> Result<()> {
        // `meta` must exist before we can read the version out of it.
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        )?;
        let applied = self.schema_version()?;
        let known = MIGRATIONS.len() as u32;
        if applied > known {
            return Err(crate::error::Error::invalid(schema_from_the_future(
                &self.path, applied, known,
            )));
        }
        for (idx, sql) in MIGRATIONS.iter().enumerate() {
            let version = idx as u32 + 1;
            if version <= applied {
                continue;
            }
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [version.to_string()],
            )?;
            tx.commit()?;
        }
        Ok(())
    }
}

/// The refusal for a database migrated by a hird newer than this binary.
///
/// Left to run on, an old binary would fail later, mid-call, on a table or
/// column it has never heard of — an error indistinguishable from corruption.
/// Refusing at open costs nothing (no migration has run yet, so nothing has
/// been written) and can name both versions and the fix.
fn schema_from_the_future(path: &Path, found: u32, known: u32) -> String {
    let binary = std::env::current_exe()
        .ok()
        .map(|p| format!(" ({})", p.display()))
        .unwrap_or_default();
    format!(
        "database {} is at schema version {found}, but this hird binary{binary} only \
         knows versions up to {known} — a newer hird has migrated it. Upgrade this \
         binary (re-run scripts/install.sh) and try again; the database was not changed",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_applies_every_migration() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as u32);
    }

    #[test]
    fn reopening_an_existing_file_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("hird.db");
        let first = Db::open(&path).unwrap();
        let seq = first.tasks().create("/p", "t", "", 0, "cli").unwrap().seq;
        drop(first);

        let second = Db::open(&path).unwrap();
        assert_eq!(second.schema_version().unwrap(), MIGRATIONS.len() as u32);
        assert_eq!(second.tasks().get(seq).unwrap().title, "t");
    }

    #[test]
    fn a_database_from_a_newer_hird_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hird.db");
        let ahead = (MIGRATIONS.len() as u32 + 5).to_string();
        {
            let db = Db::open(&path).unwrap();
            db.conn()
                .execute(
                    "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                    [&ahead],
                )
                .unwrap();
        }

        let err = match Db::open(&path) {
            Ok(_) => panic!("a database from the future must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains(&format!("schema version {ahead}")), "{err}");
        assert!(
            err.contains(&format!("up to {}", MIGRATIONS.len())),
            "{err}"
        );
        assert!(err.contains("hird.db"), "{err}");

        // The refusal must not have moved the version it refused over.
        let reread = Connection::open(&path).unwrap();
        let stored: String = reread
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, ahead);
    }

    #[test]
    fn fts5_is_available_in_the_bundled_sqlite() {
        let db = Db::open_in_memory().unwrap();
        db.conn()
            .execute_batch("CREATE VIRTUAL TABLE probe USING fts5(x)")
            .expect("bundled SQLite must be built with FTS5");
    }

    #[test]
    fn wal_and_foreign_keys_are_on_for_file_databases() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("hird.db")).unwrap();
        let mode: String = db
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        let fk: i64 = db
            .conn()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }
}
