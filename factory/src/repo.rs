//! The factory's reads. Every query the policy needs lives here and nowhere
//! else in the crate; writes go through core's `hird::repo::moves`.

use hird::error::Result;
use rusqlite::{Connection, OptionalExtension};

/// The work a review task reviews, if it is one. Being a review is having a
/// recusal edge (core §15).
pub fn reviewed_work(conn: &Connection, task_id: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT t.seq FROM task_recusals r JOIN tasks t ON t.id = r.from_task_id
             WHERE r.task_id = ?1 ORDER BY t.seq LIMIT 1",
            [task_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// The statuses of every review of `work_id`, newest first.
pub fn review_statuses(conn: &Connection, work_id: &str) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT t.seq, t.status FROM task_recusals r JOIN tasks t ON t.id = r.task_id
         WHERE r.from_task_id = ?1 ORDER BY t.seq DESC",
    )?;
    let rows = stmt.query_map([work_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Whether the latest verdict on the work upheld it *and* came after the
/// work's latest completion — a verdict on an earlier round says nothing
/// about the current one.
pub fn upheld_since_completion(conn: &Connection, work_id: &str) -> Result<bool> {
    let verdict: Option<(String, String)> = conn
        .query_row(
            "SELECT verdict, at FROM task_verdicts WHERE task_id = ?1
             ORDER BY at DESC, rowid DESC LIMIT 1",
            [work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((verdict, at)) = verdict else {
        return Ok(false);
    };
    let completed: Option<String> = conn
        .query_row(
            "SELECT MAX(at) FROM task_events WHERE task_id = ?1 AND kind = 'completed'",
            [work_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(verdict == "upheld" && completed.is_none_or(|c| at >= c))
}

/// How many times the work has been rejected.
pub fn attempt_count(conn: &Connection, task_id: &str) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_attempts WHERE task_id = ?1",
        [task_id],
        |row| row.get(0),
    )?;
    Ok(n as usize)
}

/// Whether the task waits on a human's answer.
pub fn awaiting_answer(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM task_questions WHERE task_id = ?1 AND answer IS NULL)",
        [task_id],
        |row| row.get(0),
    )?)
}

/// Every work task (not a review) in `project`, or everywhere, by seq.
pub fn work_seqs(conn: &Connection, project: Option<&str>) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT seq FROM tasks t
         WHERE (?1 IS NULL OR project = ?1)
           AND NOT EXISTS (SELECT 1 FROM task_recusals r WHERE r.task_id = t.id)
         ORDER BY seq",
    )?;
    let rows = stmt.query_map([project], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The dependencies of `task_id`, by seq, with their titles.
pub fn dependencies(conn: &Connection, task_id: &str) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT t.seq, t.title FROM task_deps d JOIN tasks t ON t.id = d.depends_on_id
         WHERE d.task_id = ?1 ORDER BY t.seq",
    )?;
    let rows = stmt.query_map([task_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The dependencies of `task_id` that are not merged, by seq: in a factory,
/// work is not ground to build on until it is in.
pub fn unmerged_dependencies(conn: &Connection, task_id: &str) -> Result<Vec<(i64, String)>> {
    let mut unmerged = Vec::new();
    for (seq, title) in dependencies(conn, task_id)? {
        if !hird::repo::moves::merged_in(conn, seq)? {
            unmerged.push((seq, title));
        }
    }
    Ok(unmerged)
}
