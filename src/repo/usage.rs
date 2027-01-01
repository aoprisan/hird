//! Tokens spent on a task, as each holder reports them.
//!
//! hird cannot count tokens itself: only the harness running the model can.
//! So usage is reported, by the holder, while it holds the task — through
//! its check-in, its completion or its failure. Each report is one
//! append-only row in `task_usage`; a task's totals are always a sum, so a
//! task worked by three agents in turn still says who spent what.

use rusqlite::{params, Connection};

use super::tasks::{fetch_task_by_seq, require_holder};
use crate::error::{Error, Result};
use crate::model::{now_ts, HolderUsage, TaskUsage};

/// The most one report may claim for either count. Far above any real
/// session, low enough that a sum over many reports cannot overflow.
pub const REPORT_MAX: u64 = 1_000_000_000_000;

/// One report of tokens spent. Both counts are deltas: what was spent since
/// the reporter last reported, not a running total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageReport {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl UsageReport {
    /// A report from two optional counts, or `None` when neither was given.
    pub fn from_parts(input: Option<u64>, output: Option<u64>) -> Option<UsageReport> {
        if input.is_none() && output.is_none() {
            return None;
        }
        Some(UsageReport {
            input_tokens: input.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
        })
    }

    /// The report checked before any transaction opens, so an absurd number
    /// never costs the caller the rest of its call.
    pub fn checked(self) -> Result<UsageReport> {
        for (name, value) in [
            ("input_tokens", self.input_tokens),
            ("output_tokens", self.output_tokens),
        ] {
            if value > REPORT_MAX {
                return Err(Error::invalid(format!(
                    "{name} {value} is more than one report may claim ({REPORT_MAX})"
                )));
            }
        }
        Ok(self)
    }

    /// Whether the report says nothing was spent.
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0
    }
}

pub struct Usage<'a> {
    conn: &'a Connection,
}

impl<'a> Usage<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Usage<'a> {
        Usage { conn }
    }

    /// Record `report` against task `seq` for `actor`, who must hold it.
    /// A report of zero tokens records nothing. Returns the task's totals.
    pub fn report(
        &self,
        seq: i64,
        actor: &str,
        model: Option<&str>,
        report: UsageReport,
    ) -> Result<TaskUsage> {
        let report = report.checked()?;
        let tx = super::immediate_tx(self.conn)?;
        let task = require_holder(&tx, seq, actor)?;
        if !report.is_zero() {
            tx.execute(
                "INSERT INTO task_usage
                   (id, task_id, holder, model, input_tokens, output_tokens, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    super::new_id(),
                    task.id,
                    actor,
                    model.unwrap_or(""),
                    report.input_tokens as i64,
                    report.output_tokens as i64,
                    now_ts(),
                ],
            )?;
        }
        let totals = for_id(&tx, &task.id)?;
        tx.commit()?;
        Ok(totals)
    }

    /// Task `seq`'s totals; empty when nobody has reported.
    pub fn for_task(&self, seq: i64) -> Result<TaskUsage> {
        let task = fetch_task_by_seq(self.conn, seq)?.ok_or(Error::TaskNotFound { seq })?;
        for_id(self.conn, &task.id)
    }
}

fn for_id(conn: &Connection, task_id: &str) -> Result<TaskUsage> {
    let mut stmt = conn.prepare(
        "SELECT holder, model, SUM(input_tokens), SUM(output_tokens), COUNT(*)
           FROM task_usage
          WHERE task_id = ?1
          GROUP BY holder, model
          ORDER BY MIN(rowid)",
    )?;
    let rows = stmt.query_map([task_id], |row| {
        Ok((
            HolderUsage {
                holder: row.get(0)?,
                model: row.get(1)?,
                input_tokens: row.get(2)?,
                output_tokens: row.get(3)?,
            },
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut usage = TaskUsage::default();
    for row in rows {
        let (holder, reports) = row?;
        usage.input_tokens += holder.input_tokens;
        usage.output_tokens += holder.output_tokens;
        usage.reports += reports;
        usage.by_holder.push(holder);
    }
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::db::Db;

    const TTL: Duration = Duration::from_secs(600);

    fn db_with_task() -> (Db, i64) {
        let db = Db::open_in_memory().unwrap();
        let seq = db.tasks().create("/p", "t", "", 0, "cli").unwrap().seq;
        (db, seq)
    }

    fn spent(input: u64, output: u64) -> UsageReport {
        UsageReport {
            input_tokens: input,
            output_tokens: output,
        }
    }

    #[test]
    fn reports_from_the_holder_add_up() {
        let (db, seq) = db_with_task();
        db.tasks().claim(seq, "a", TTL).unwrap();
        db.usage()
            .report(seq, "a", Some("m1"), spent(100, 10))
            .unwrap();
        let usage = db
            .usage()
            .report(seq, "a", Some("m1"), spent(50, 5))
            .unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (150, 15));
        assert_eq!(usage.reports, 2);
        assert_eq!(usage.by_holder.len(), 1);
        assert_eq!(usage.by_holder[0].model, "m1");
        assert_eq!(db.usage().for_task(seq).unwrap(), usage);
    }

    #[test]
    fn only_the_holder_may_report_usage() {
        let (db, seq) = db_with_task();
        assert!(db.usage().report(seq, "a", None, spent(1, 1)).is_err());
        db.tasks().claim(seq, "a", TTL).unwrap();
        assert!(db.usage().report(seq, "b", None, spent(1, 1)).is_err());
        assert!(db.usage().for_task(seq).unwrap().is_empty());
    }

    #[test]
    fn each_holder_keeps_its_own_share() {
        let (db, seq) = db_with_task();
        db.tasks().claim(seq, "a", TTL).unwrap();
        db.usage()
            .report(seq, "a", Some("m1"), spent(100, 10))
            .unwrap();
        db.tasks().release(seq, "a", "handing over").unwrap();
        db.tasks().claim(seq, "b", TTL).unwrap();
        let usage = db
            .usage()
            .report(seq, "b", Some("m2"), spent(7, 3))
            .unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (107, 13));
        let holders: Vec<_> = usage.by_holder.iter().map(|h| h.holder.as_str()).collect();
        assert_eq!(holders, ["a", "b"]);
    }

    /// Ids made in the same millisecond sort at random, so they can't give the order.
    #[test]
    fn holders_are_listed_in_the_order_they_first_reported() {
        let (db, seq) = db_with_task();
        let names: Vec<String> = (0..20).map(|i| format!("holder-{i}")).collect();
        for name in &names {
            db.tasks().claim(seq, name, TTL).unwrap();
            db.usage().report(seq, name, None, spent(1, 1)).unwrap();
            db.tasks().release(seq, name, "handing over").unwrap();
        }
        let usage = db.usage().for_task(seq).unwrap();
        let holders: Vec<_> = usage.by_holder.iter().map(|h| &h.holder).collect();
        assert_eq!(holders, names.iter().collect::<Vec<_>>());
    }

    #[test]
    fn a_zero_report_records_nothing_and_an_absurd_one_is_refused() {
        let (db, seq) = db_with_task();
        db.tasks().claim(seq, "a", TTL).unwrap();
        assert!(db
            .usage()
            .report(seq, "a", None, spent(0, 0))
            .unwrap()
            .is_empty());
        assert!(db
            .usage()
            .report(seq, "a", None, spent(REPORT_MAX + 1, 0))
            .is_err());
        assert!(db.usage().for_task(seq).unwrap().is_empty());
    }
}
