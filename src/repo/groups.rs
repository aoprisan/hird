//! Groups: a tree of named groups of tasks — a release, a feature — that can
//! be tracked at whatever level someone chooses.
//!
//! A group is deliberately not a task. Nothing claims it, leases it or hands
//! it out, and it has no status: what state it has is read off the tasks
//! under it, the same way *blocked* is read off dependencies rather than
//! stored. That keeps the status machine, dispatch and every query that hands
//! out work exactly as they were — none of them can see a group at all.
//!
//! A task belongs to at most one group, which is what makes membership a
//! tree: a task in `v1.2/serde-migration` is in `v1.2` by being under it, not
//! by a second row. Labels that cut across the tree are a different thing.
//!
//! Membership is current state in `task_group_members`; every change also
//! lands on the task's append-only trail as a `grouped` event, as links do.
//! Work agents file while the plan is running — split pieces, reviews — joins
//! the group of the task it came from (see [`inherit_in_tx`]), so a group
//! does not read as finished while its newest work sits outside it.
//!
//! See HIERARCHY.md for the assessment this implements.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use super::tasks::{fetch_task_by_seq, insert_event};
use super::{new_id, ProjectScope};
use crate::error::{Error, Result};
use crate::model::{now_ts, EventKind, Group};

/// The longest a single path segment may be.
const SEGMENT_MAX: usize = 64;
/// The most levels a path may have. Far more than anyone needs — a release,
/// a feature, a sub-feature — and a bound on what a typo can build.
const DEPTH_MAX: usize = 8;
/// The longest a group's title may be.
const TITLE_MAX: usize = 200;

/// Check and normalize a group path: `v1.2/serde-migration`.
///
/// Each segment starts with a letter or digit and continues with letters,
/// digits, `.`, `-` or `_`, so a path is safe in a shell, a URL and a TOML
/// string without quoting. Surrounding slashes and whitespace are dropped.
pub fn normalize_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err(Error::invalid(
            "a group path is not empty: name the group, e.g. `v1.2` or `v1.2/serde-migration`",
        ));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.len() > DEPTH_MAX {
        return Err(Error::invalid(format!(
            "group path {trimmed:?} is {} levels deep; the limit is {DEPTH_MAX}",
            segments.len()
        )));
    }
    for segment in &segments {
        check_segment(trimmed, segment)?;
    }
    Ok(segments.join("/"))
}

fn check_segment(path: &str, segment: &str) -> Result<()> {
    if segment.is_empty() {
        return Err(Error::invalid(format!(
            "group path {path:?} has an empty level (two slashes in a row)"
        )));
    }
    if segment.len() > SEGMENT_MAX {
        return Err(Error::invalid(format!(
            "group name {segment:?} is longer than {SEGMENT_MAX} characters"
        )));
    }
    let first_ok = segment
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = segment
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !first_ok || !rest_ok {
        return Err(Error::invalid(format!(
            "group name {segment:?} in {path:?} is refused: a level starts with a \
             letter or digit and uses only letters, digits, '.', '-' and '_'"
        )));
    }
    Ok(())
}

/// A group, with how much work sits in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSummary {
    pub group: Group,
    /// Tasks filed directly in this group.
    pub direct: usize,
    /// Tasks in this group or any group under it.
    pub total: usize,
}

/// What [`Groups::put`] did to one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// The task was in no group and now is in this one.
    Joined,
    /// The task left the named group for this one.
    Moved { from: String },
    /// The task was already here; nothing was written.
    Already,
}

/// Repository over `task_groups` and `task_group_members`.
pub struct Groups<'a> {
    conn: &'a Connection,
}

impl<'a> Groups<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Groups<'a> {
        Groups { conn }
    }

    /// Create the group at `path`. Its parent must already exist unless
    /// `parents` is set, in which case missing levels are created too, like
    /// `mkdir -p`. A group that already exists is refused rather than
    /// silently reused, so a title is never quietly ignored.
    pub fn add(
        &self,
        project: &str,
        path: &str,
        title: &str,
        body: &str,
        actor: &str,
        parents: bool,
    ) -> Result<Group> {
        let path = normalize_path(path)?;
        let title = title.trim();
        if title.chars().count() > TITLE_MAX {
            return Err(Error::invalid(format!(
                "a group title is at most {TITLE_MAX} characters"
            )));
        }
        let tx = super::immediate_tx(self.conn)?;
        if resolve(&tx, project, &path)?.is_some() {
            return Err(Error::invalid(format!(
                "group {path} already exists in this project"
            )));
        }
        let parent_id = match path.rsplit_once('/') {
            None => None,
            Some((parent, _)) => match resolve(&tx, project, parent)? {
                Some(id) => Some(id),
                None if parents => Some(ensure_in_tx(&tx, project, parent, actor)?),
                None => {
                    return Err(Error::invalid(format!(
                        "group {parent} does not exist, so {path} has nowhere to go; \
                         add {parent} first, or pass --parents to create every \
                         missing level"
                    )))
                }
            },
        };
        let slug = path
            .rsplit('/')
            .next()
            .expect("a normalized path has a segment");
        let id = insert_group(&tx, project, parent_id.as_deref(), slug, title, body, actor)?;
        let group = fetch_group(&tx, &id)?;
        tx.commit()?;
        Ok(group)
    }

    /// The group at `path` in `project`, if there is one.
    pub fn get(&self, project: &str, path: &str) -> Result<Option<Group>> {
        let path = normalize_path(path)?;
        match resolve(self.conn, project, &path)? {
            Some(id) => Ok(Some(fetch_group(self.conn, &id)?)),
            None => Ok(None),
        }
    }

    /// The group at `path`, or a refusal that says what does exist.
    pub fn require(&self, project: &str, path: &str) -> Result<Group> {
        let path = normalize_path(path)?;
        match resolve(self.conn, project, &path)? {
            Some(id) => fetch_group(self.conn, &id),
            None => Err(unknown_group(self.conn, project, &path)?),
        }
    }

    /// Every group in `project`, parents before children, with how many
    /// tasks sit in each.
    pub fn list(&self, project: &str) -> Result<Vec<GroupSummary>> {
        let groups = all_groups(self.conn, &ProjectScope::Only(project.to_string()))?;
        let mut direct: BTreeMap<String, usize> = BTreeMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT m.group_id, COUNT(*) FROM task_group_members m
             JOIN task_groups g ON g.id = m.group_id
             WHERE g.project = ?1 GROUP BY m.group_id",
        )?;
        for row in stmt.query_map([project], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
        })? {
            let (id, n) = row?;
            direct.insert(id, n);
        }
        let summaries = groups
            .iter()
            .map(|group| {
                let prefix = format!("{}/", group.path);
                let total = groups
                    .iter()
                    .filter(|g| g.path == group.path || g.path.starts_with(&prefix))
                    .map(|g| direct.get(&g.id).copied().unwrap_or(0))
                    .sum();
                GroupSummary {
                    group: group.clone(),
                    direct: direct.get(&group.id).copied().unwrap_or(0),
                    total,
                }
            })
            .collect();
        Ok(summaries)
    }

    /// Put tasks into the group at `path`, moving any that were elsewhere.
    ///
    /// All or nothing: every task is checked before any is moved, so a bad
    /// number in the middle of a list leaves the board as it was.
    pub fn put(
        &self,
        project: &str,
        path: &str,
        seqs: &[i64],
        actor: &str,
    ) -> Result<Vec<(i64, Placement)>> {
        let path = normalize_path(path)?;
        let tx = super::immediate_tx(self.conn)?;
        let group_id = match resolve(&tx, project, &path)? {
            Some(id) => id,
            None => return Err(unknown_group(&tx, project, &path)?),
        };
        let mut tasks = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            let task = fetch_task_by_seq(&tx, seq)?.ok_or(Error::TaskNotFound { seq })?;
            if task.project != project {
                return Err(Error::invalid(format!(
                    "task {seq} belongs to project {}; groups are per project, and \
                     {path} is in {project}",
                    task.project
                )));
            }
            tasks.push(task);
        }
        let now = now_ts();
        let mut placed = Vec::with_capacity(tasks.len());
        for task in tasks {
            let placement = join_in_tx(&tx, &task.id, &group_id, actor, &now, None)?;
            placed.push((task.seq, placement));
        }
        tx.commit()?;
        Ok(placed)
    }

    /// Take tasks out of whatever group they are in. Returns, for each task
    /// that was in one, the group it left; tasks in no group are skipped.
    pub fn take(&self, seqs: &[i64], actor: &str) -> Result<Vec<(i64, String)>> {
        let tx = super::immediate_tx(self.conn)?;
        let mut ids = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            let task = fetch_task_by_seq(&tx, seq)?.ok_or(Error::TaskNotFound { seq })?;
            ids.push((seq, task.id));
        }
        let now = now_ts();
        let mut left = Vec::new();
        for (seq, id) in ids {
            let Some(from) = path_of_task(&tx, &id)? else {
                continue;
            };
            tx.execute("DELETE FROM task_group_members WHERE task_id = ?1", [&id])?;
            insert_event(
                &tx,
                &id,
                &now,
                actor,
                EventKind::Grouped,
                &format!("left group {from}"),
            )?;
            left.push((seq, from));
        }
        tx.commit()?;
        Ok(left)
    }

    /// Move or rename the group at `from` so it sits at `to`, taking every
    /// group and task under it along. `to`'s parent must exist unless
    /// `parents` is set; `to` itself must not, and may not be inside `from`.
    ///
    /// Membership rows do not change — they point at the group, not its
    /// path — but every task whose group path changed gets a `grouped` event
    /// saying so, so the trail can still say where a task was at any moment.
    pub fn move_to(
        &self,
        project: &str,
        from: &str,
        to: &str,
        actor: &str,
        parents: bool,
    ) -> Result<Group> {
        let from = normalize_path(from)?;
        let to = normalize_path(to)?;
        if from == to {
            return Err(Error::invalid(format!("group {from} is already at {to}")));
        }
        if to.starts_with(&format!("{from}/")) {
            return Err(Error::invalid(format!(
                "group {from} cannot move to {to}: that is inside it, and a group \
                 cannot contain itself"
            )));
        }
        let tx = super::immediate_tx(self.conn)?;
        let id = match resolve(&tx, project, &from)? {
            Some(id) => id,
            None => return Err(unknown_group(&tx, project, &from)?),
        };
        if resolve(&tx, project, &to)?.is_some() {
            return Err(Error::invalid(format!(
                "group {to} already exists; move {from} somewhere free, or move its \
                 tasks with `hird group put {to} …`"
            )));
        }
        let parent_id = match to.rsplit_once('/') {
            None => None,
            Some((parent, _)) => match resolve(&tx, project, parent)? {
                Some(id) => Some(id),
                None if parents => Some(ensure_in_tx(&tx, project, parent, actor)?),
                None => {
                    return Err(Error::invalid(format!(
                        "group {parent} does not exist, so {from} cannot move to {to}; \
                         add {parent} first, or pass --parents"
                    )))
                }
            },
        };

        // Every task under the group, with the path it has before the move.
        let mut stmt = tx.prepare(
            "WITH RECURSIVE sub(id) AS (
               SELECT ?1
               UNION ALL
               SELECT g.id FROM task_groups g JOIN sub ON g.parent_id = sub.id
             )
             SELECT m.task_id, m.group_id FROM task_group_members m
             JOIN sub ON sub.id = m.group_id",
        )?;
        let members: Vec<(String, String)> = stmt
            .query_map([&id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let mut before: BTreeMap<String, String> = BTreeMap::new();
        for (_, group_id) in &members {
            if !before.contains_key(group_id) {
                before.insert(group_id.clone(), path_of_group(&tx, group_id)?);
            }
        }

        let slug = to
            .rsplit('/')
            .next()
            .expect("a normalized path has a segment");
        tx.execute(
            "UPDATE task_groups SET parent_id = ?1, slug = ?2 WHERE id = ?3",
            params![parent_id, slug, id],
        )?;

        let now = now_ts();
        for (task_id, group_id) in &members {
            let old = &before[group_id];
            let new = format!("{to}{}", &old[from.len()..]);
            insert_event(
                &tx,
                task_id,
                &now,
                actor,
                EventKind::Grouped,
                &format!("group {old} moved to {new}"),
            )?;
        }
        let group = fetch_group(&tx, &id)?;
        tx.commit()?;
        Ok(group)
    }

    /// Remove an empty group. A group with tasks or groups under it is
    /// refused, naming what is in the way: removing it would orphan them.
    pub fn remove(&self, project: &str, path: &str) -> Result<()> {
        let path = normalize_path(path)?;
        let tx = super::immediate_tx(self.conn)?;
        let id = match resolve(&tx, project, &path)? {
            Some(id) => id,
            None => return Err(unknown_group(&tx, project, &path)?),
        };
        let children: i64 = tx.query_row(
            "SELECT COUNT(*) FROM task_groups WHERE parent_id = ?1",
            [&id],
            |row| row.get(0),
        )?;
        let members: i64 = tx.query_row(
            "SELECT COUNT(*) FROM task_group_members WHERE group_id = ?1",
            [&id],
            |row| row.get(0),
        )?;
        if children > 0 || members > 0 {
            return Err(Error::invalid(format!(
                "group {path} is not empty: it holds {members} task{} and {children} \
                 group{}. Move or take the tasks out first (`hird group take`), and \
                 remove the groups under it",
                if members == 1 { "" } else { "s" },
                if children == 1 { "" } else { "s" },
            )));
        }
        tx.execute("DELETE FROM task_groups WHERE id = ?1", [&id])?;
        tx.commit()?;
        Ok(())
    }

    /// The path of the group task `seq` is in, if any.
    pub fn of_task(&self, seq: i64) -> Result<Option<String>> {
        let task = fetch_task_by_seq(self.conn, seq)?.ok_or(Error::TaskNotFound { seq })?;
        path_of_task(self.conn, &task.id)
    }

    /// Every grouped task in `scope`, as seq → group path. One query, for
    /// readers that label a whole board.
    pub fn membership(&self, scope: &ProjectScope) -> Result<BTreeMap<i64, String>> {
        let paths: BTreeMap<String, String> = all_groups(self.conn, scope)?
            .into_iter()
            .map(|g| (g.id, g.path))
            .collect();
        let (clause, value) = scope.clause("g.project");
        let sql = format!(
            "SELECT t.seq, m.group_id FROM task_group_members m
             JOIN tasks t ON t.id = m.task_id
             JOIN task_groups g ON g.id = m.group_id
             WHERE {clause}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let map = |row: &rusqlite::Row<'_>| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?));
        let rows = match value {
            Some(v) => stmt
                .query_map([v], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map([], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows
            .into_iter()
            .filter_map(|(seq, id)| paths.get(&id).map(|p| (seq, p.clone())))
            .collect())
    }

    /// Every task in the group at `path` or any group under it.
    pub fn tasks_under(&self, project: &str, path: &str) -> Result<BTreeSet<i64>> {
        let group = self.require(project, path)?;
        let mut stmt = self.conn.prepare(
            "WITH RECURSIVE sub(id) AS (
               SELECT ?1
               UNION ALL
               SELECT g.id FROM task_groups g JOIN sub ON g.parent_id = sub.id
             )
             SELECT t.seq FROM task_group_members m
             JOIN sub ON sub.id = m.group_id
             JOIN tasks t ON t.id = m.task_id",
        )?;
        let rows = stmt.query_map([&group.id], |row| row.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
    }
}

// ------------------------------------------------------------------ helpers

/// The id of the group at an already-normalized `path`, walking from the root.
fn resolve(conn: &Connection, project: &str, path: &str) -> Result<Option<String>> {
    let mut parent: Option<String> = None;
    for slug in path.split('/') {
        let found: Option<String> = conn
            .query_row(
                "SELECT id FROM task_groups
                 WHERE project = ?1 AND COALESCE(parent_id, '') = COALESCE(?2, '')
                   AND slug = ?3",
                params![project, parent, slug],
                |row| row.get(0),
            )
            .optional()?;
        match found {
            Some(id) => parent = Some(id),
            None => return Ok(None),
        }
    }
    Ok(parent)
}

/// The group at `path`, creating it and any missing level above it. For
/// filers that name a group as a destination — a plan file — rather than
/// asking for one to be made.
pub(crate) fn ensure_in_tx(
    tx: &Transaction<'_>,
    project: &str,
    path: &str,
    actor: &str,
) -> Result<String> {
    let path = normalize_path(path)?;
    let mut parent: Option<String> = None;
    let mut so_far = String::new();
    for slug in path.split('/') {
        if !so_far.is_empty() {
            so_far.push('/');
        }
        so_far.push_str(slug);
        let id = match resolve(tx, project, &so_far)? {
            Some(id) => id,
            None => insert_group(tx, project, parent.as_deref(), slug, "", "", actor)?,
        };
        parent = Some(id);
    }
    Ok(parent.expect("a normalized path has a segment"))
}

fn insert_group(
    tx: &Transaction<'_>,
    project: &str,
    parent_id: Option<&str>,
    slug: &str,
    title: &str,
    body: &str,
    actor: &str,
) -> Result<String> {
    let id = new_id();
    tx.execute(
        "INSERT INTO task_groups
           (id, project, parent_id, slug, title, body, created_by, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![id, project, parent_id, slug, title, body, actor, now_ts()],
    )?;
    Ok(id)
}

/// Put one task in one group, writing a `grouped` event if anything moved.
/// `because` names where the membership came from, for inherited joins.
pub(crate) fn join_in_tx(
    tx: &Transaction<'_>,
    task_id: &str,
    group_id: &str,
    actor: &str,
    now: &str,
    because: Option<&str>,
) -> Result<Placement> {
    let current: Option<String> = tx
        .query_row(
            "SELECT group_id FROM task_group_members WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .optional()?;
    if current.as_deref() == Some(group_id) {
        return Ok(Placement::Already);
    }
    let to = path_of_group(tx, group_id)?;
    let placement = match &current {
        Some(old) => Placement::Moved {
            from: path_of_group(tx, old)?,
        },
        None => Placement::Joined,
    };
    tx.execute(
        "INSERT INTO task_group_members (task_id, group_id, actor, at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (task_id) DO UPDATE SET
           group_id = excluded.group_id, actor = excluded.actor, at = excluded.at",
        params![task_id, group_id, actor, now],
    )?;
    let mut detail = match &placement {
        Placement::Moved { from } => format!("moved from group {from} to group {to}"),
        _ => format!("joined group {to}"),
    };
    if let Some(because) = because {
        detail.push_str(&format!(" ({because})"));
    }
    insert_event(tx, task_id, now, actor, EventKind::Grouped, &detail)?;
    Ok(placement)
}

/// Give `to` the group `from` is in, if it is in one. This is how work an
/// agent files mid-flight — split pieces, a review — stays inside the feature
/// it belongs to without anyone filing it there.
pub(crate) fn inherit_in_tx(
    tx: &Transaction<'_>,
    from_task_id: &str,
    from_seq: i64,
    to_task_id: &str,
    actor: &str,
    now: &str,
) -> Result<()> {
    let group: Option<String> = tx
        .query_row(
            "SELECT group_id FROM task_group_members WHERE task_id = ?1",
            [from_task_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(group_id) = group {
        join_in_tx(
            tx,
            to_task_id,
            &group_id,
            actor,
            now,
            Some(&format!("with task {from_seq}")),
        )?;
    }
    Ok(())
}

/// The path of the group a task is in, by the task's id.
pub(crate) fn path_of_task(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    let group: Option<String> = conn
        .query_row(
            "SELECT group_id FROM task_group_members WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .optional()?;
    group.map(|id| path_of_group(conn, &id)).transpose()
}

/// A group's full path, walking up to its root.
fn path_of_group(conn: &Connection, id: &str) -> Result<String> {
    let mut segments = Vec::new();
    let mut cursor = Some(id.to_string());
    while let Some(id) = cursor {
        let (slug, parent): (String, Option<String>) = conn.query_row(
            "SELECT slug, parent_id FROM task_groups WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        segments.push(slug);
        cursor = parent;
        if segments.len() > DEPTH_MAX {
            // Unreachable through this module; refuse rather than loop on a
            // hand-edited database.
            return Err(Error::invalid(format!(
                "group {id} is nested more than {DEPTH_MAX} deep, or its parents form a ring"
            )));
        }
    }
    segments.reverse();
    Ok(segments.join("/"))
}

fn fetch_group(conn: &Connection, id: &str) -> Result<Group> {
    let path = path_of_group(conn, id)?;
    Ok(conn.query_row(
        "SELECT id, project, slug, title, body, created_by, created_at
         FROM task_groups WHERE id = ?1",
        [id],
        |row| {
            Ok(Group {
                id: row.get(0)?,
                project: row.get(1)?,
                path: path.clone(),
                slug: row.get(2)?,
                title: row.get(3)?,
                body: row.get(4)?,
                created_by: row.get(5)?,
                created_at: row.get(6)?,
            })
        },
    )?)
}

/// Every group in `scope`, with full paths, parents before children.
fn all_groups(conn: &Connection, scope: &ProjectScope) -> Result<Vec<Group>> {
    let (clause, value) = scope.clause("project");
    let sql = format!(
        "WITH RECURSIVE tree(id, path) AS (
           SELECT id, slug FROM task_groups WHERE parent_id IS NULL AND {clause}
           UNION ALL
           SELECT g.id, tree.path || '/' || g.slug
           FROM task_groups g JOIN tree ON g.parent_id = tree.id
         )
         SELECT g.id, g.project, tree.path, g.slug, g.title, g.body,
                g.created_by, g.created_at
         FROM tree JOIN task_groups g ON g.id = tree.id
         ORDER BY g.project, tree.path"
    );
    let mut stmt = conn.prepare(&sql)?;
    let map = |row: &rusqlite::Row<'_>| {
        Ok(Group {
            id: row.get(0)?,
            project: row.get(1)?,
            path: row.get(2)?,
            slug: row.get(3)?,
            title: row.get(4)?,
            body: row.get(5)?,
            created_by: row.get(6)?,
            created_at: row.get(7)?,
        })
    };
    let rows = match value {
        Some(v) => stmt
            .query_map([v], map)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => stmt
            .query_map([], map)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(rows)
}

/// The refusal for a path that names no group: what does exist, and how to
/// make the one that was meant.
fn unknown_group(conn: &Connection, project: &str, path: &str) -> Result<Error> {
    let known: Vec<String> = all_groups(conn, &ProjectScope::Only(project.to_string()))?
        .into_iter()
        .map(|g| g.path)
        .collect();
    let listed = match known.len() {
        0 => "there are no groups in this project yet".to_string(),
        n if n <= 12 => format!("groups here: {}", known.join(", ")),
        n => format!("{n} groups here; `hird group ls` lists them"),
    };
    Ok(Error::invalid(format!(
        "no group {path} in this project ({listed}). `hird group add {path}` creates it"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    const P: &str = "/p";

    fn piece(title: &str) -> super::super::Subtask<'_> {
        super::super::Subtask {
            title,
            body: "",
            priority: None,
            paths: &[],
            requirements: &[],
        }
    }

    fn grouped_events(db: &Db, seq: i64) -> Vec<String> {
        db.audit()
            .for_task(seq)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "grouped")
            .map(|e| e.detail)
            .collect()
    }

    #[test]
    fn paths_are_normalized_and_bad_ones_refused() {
        assert_eq!(
            normalize_path(" /v1.2/serde-migration/ ").unwrap(),
            "v1.2/serde-migration"
        );
        assert_eq!(normalize_path("R_2").unwrap(), "R_2");
        for bad in [
            "",
            "/",
            "a//b",
            "-lead",
            "a/.hidden",
            "sp ace",
            "a/b?",
            &"x".repeat(65),
        ] {
            assert!(normalize_path(bad).is_err(), "{bad:?}");
        }
        let deep = ["a"; DEPTH_MAX + 1].join("/");
        assert!(normalize_path(&deep).is_err());
    }

    #[test]
    fn a_group_needs_its_parent_unless_asked_to_make_it() {
        let db = Db::open_in_memory().unwrap();
        let err = db
            .groups()
            .add(P, "v1.2/serde", "", "", "cli", false)
            .unwrap_err();
        assert!(err.to_string().contains("--parents"), "{err}");

        let serde = db
            .groups()
            .add(P, "v1.2/serde", "Port to serde", "", "cli", true)
            .unwrap();
        assert_eq!(serde.path, "v1.2/serde");
        assert_eq!(serde.slug, "serde");
        assert_eq!(serde.parent_path(), Some("v1.2"));
        assert_eq!(serde.depth(), 1);
        assert!(db.groups().get(P, "v1.2").unwrap().is_some());

        // A second add of the same path is refused, not merged.
        assert!(db.groups().add(P, "v1.2", "", "", "cli", false).is_err());
        // Groups are per project: the same path elsewhere is a different group.
        db.groups().add("/q", "v1.2", "", "", "cli", false).unwrap();
    }

    #[test]
    fn two_roots_cannot_share_a_name() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1", "", "", "cli", false).unwrap();
        // The index, not just the check in `add`, refuses a second root: a
        // NULL parent must not make two rows distinct.
        let err = db.conn().execute(
            "INSERT INTO task_groups (id, project, parent_id, slug, created_by, created_at)
             VALUES ('x', '/p', NULL, 'v1', 'cli', 'now')",
            [],
        );
        assert!(err.is_err());
    }

    #[test]
    fn tasks_join_move_and_leave_with_every_change_on_the_trail() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1/a", "", "", "cli", true).unwrap();
        db.groups().add(P, "v1/b", "", "", "cli", false).unwrap();
        let seq = db.tasks().create(P, "t", "", 0, "cli").unwrap().seq;

        let placed = db.groups().put(P, "v1/a", &[seq], "cli").unwrap();
        assert_eq!(placed, vec![(seq, Placement::Joined)]);
        let placed = db.groups().put(P, "v1/a", &[seq], "cli").unwrap();
        assert_eq!(placed, vec![(seq, Placement::Already)]);
        let placed = db.groups().put(P, "v1/b", &[seq], "cli").unwrap();
        assert_eq!(
            placed,
            vec![(
                seq,
                Placement::Moved {
                    from: "v1/a".into()
                }
            )]
        );
        assert_eq!(db.groups().of_task(seq).unwrap().as_deref(), Some("v1/b"));

        assert_eq!(
            db.groups().take(&[seq], "cli").unwrap(),
            vec![(seq, "v1/b".to_string())]
        );
        assert!(db.groups().take(&[seq], "cli").unwrap().is_empty());
        assert_eq!(db.groups().of_task(seq).unwrap(), None);
        assert_eq!(
            grouped_events(&db, seq),
            vec![
                "joined group v1/a",
                "moved from group v1/a to group v1/b",
                "left group v1/b",
            ]
        );
    }

    #[test]
    fn put_is_all_or_nothing() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1", "", "", "cli", false).unwrap();
        let a = db.tasks().create(P, "a", "", 0, "cli").unwrap().seq;
        let elsewhere = db.tasks().create("/q", "q", "", 0, "cli").unwrap().seq;

        assert!(matches!(
            db.groups().put(P, "v1", &[a, 99], "cli"),
            Err(Error::TaskNotFound { seq: 99 })
        ));
        let err = db
            .groups()
            .put(P, "v1", &[a, elsewhere], "cli")
            .unwrap_err();
        assert!(err.to_string().contains("per project"), "{err}");
        assert_eq!(db.groups().of_task(a).unwrap(), None);

        let err = db.groups().put(P, "v2", &[a], "cli").unwrap_err();
        assert!(err.to_string().contains("groups here: v1"), "{err}");
    }

    #[test]
    fn a_subtree_holds_every_task_under_it_and_counts_roll_up() {
        let db = Db::open_in_memory().unwrap();
        db.groups()
            .add(P, "v1/a/deep", "", "", "cli", true)
            .unwrap();
        db.groups().add(P, "v1/b", "", "", "cli", false).unwrap();
        db.groups().add(P, "v2", "", "", "cli", false).unwrap();
        let t = |title| db.tasks().create(P, title, "", 0, "cli").unwrap().seq;
        let (top, a, deep, b, other, loose) =
            (t("top"), t("a"), t("deep"), t("b"), t("v2"), t("x"));
        db.groups().put(P, "v1", &[top], "cli").unwrap();
        db.groups().put(P, "v1/a", &[a], "cli").unwrap();
        db.groups().put(P, "v1/a/deep", &[deep], "cli").unwrap();
        db.groups().put(P, "v1/b", &[b], "cli").unwrap();
        db.groups().put(P, "v2", &[other], "cli").unwrap();

        let under = db.groups().tasks_under(P, "v1").unwrap();
        assert_eq!(under, BTreeSet::from([top, a, deep, b]));
        assert!(!under.contains(&loose));
        assert_eq!(
            db.groups().tasks_under(P, "v1/a").unwrap(),
            BTreeSet::from([a, deep])
        );

        let listed: Vec<(String, usize, usize)> = db
            .groups()
            .list(P)
            .unwrap()
            .into_iter()
            .map(|s| (s.group.path, s.direct, s.total))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("v1".into(), 1, 4),
                ("v1/a".into(), 1, 2),
                ("v1/a/deep".into(), 1, 1),
                ("v1/b".into(), 1, 1),
                ("v2".into(), 1, 1),
            ]
        );
        let map = db
            .groups()
            .membership(&ProjectScope::Only(P.into()))
            .unwrap();
        assert_eq!(map.get(&deep).map(String::as_str), Some("v1/a/deep"));
        assert_eq!(map.get(&loose), None);
    }

    #[test]
    fn a_group_moves_with_everything_under_it() {
        let db = Db::open_in_memory().unwrap();
        db.groups()
            .add(P, "v1.2/serde/deep", "", "", "cli", true)
            .unwrap();
        db.groups().add(P, "v1.3", "", "", "cli", false).unwrap();
        let top = db.tasks().create(P, "top", "", 0, "cli").unwrap().seq;
        let deep = db.tasks().create(P, "deep", "", 0, "cli").unwrap().seq;
        db.groups().put(P, "v1.2/serde", &[top], "cli").unwrap();
        db.groups()
            .put(P, "v1.2/serde/deep", &[deep], "cli")
            .unwrap();

        // Re-parent and rename in one move.
        let moved = db
            .groups()
            .move_to(P, "v1.2/serde", "v1.3/config", "cli", false)
            .unwrap();
        assert_eq!(moved.path, "v1.3/config");
        assert_eq!(
            db.groups().of_task(top).unwrap().as_deref(),
            Some("v1.3/config")
        );
        assert_eq!(
            db.groups().of_task(deep).unwrap().as_deref(),
            Some("v1.3/config/deep")
        );
        assert!(db.groups().tasks_under(P, "v1.2").unwrap().is_empty());
        assert_eq!(db.groups().tasks_under(P, "v1.3").unwrap().len(), 2);
        assert_eq!(
            grouped_events(&db, deep).last().map(String::as_str),
            Some("group v1.2/serde/deep moved to v1.3/config/deep")
        );

        // A move to the root, and one that needs --parents.
        db.groups()
            .move_to(P, "v1.3/config", "config", "cli", false)
            .unwrap();
        assert!(db
            .groups()
            .move_to(P, "config", "v2/config", "cli", false)
            .is_err());
        db.groups()
            .move_to(P, "config", "v2/config", "cli", true)
            .unwrap();
        assert_eq!(
            db.groups().of_task(deep).unwrap().as_deref(),
            Some("v2/config/deep")
        );
    }

    #[test]
    fn a_group_cannot_move_into_itself_or_onto_another() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "a/b", "", "", "cli", true).unwrap();
        db.groups().add(P, "c", "", "", "cli", false).unwrap();
        let err = db
            .groups()
            .move_to(P, "a", "a/b/a", "cli", true)
            .unwrap_err();
        assert!(err.to_string().contains("inside it"), "{err}");
        assert!(
            db.groups().list(P).unwrap().len() == 3,
            "nothing was created"
        );
        let err = db
            .groups()
            .move_to(P, "a/b", "c", "cli", false)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(db.groups().move_to(P, "a", "a", "cli", false).is_err());
        assert!(db.groups().move_to(P, "nope", "x", "cli", false).is_err());
    }

    #[test]
    fn only_an_empty_group_can_be_removed() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1/a", "", "", "cli", true).unwrap();
        let seq = db.tasks().create(P, "t", "", 0, "cli").unwrap().seq;
        db.groups().put(P, "v1/a", &[seq], "cli").unwrap();

        assert!(db.groups().remove(P, "v1").is_err());
        let err = db.groups().remove(P, "v1/a").unwrap_err();
        assert!(err.to_string().contains("1 task"), "{err}");
        db.groups().take(&[seq], "cli").unwrap();
        db.groups().remove(P, "v1/a").unwrap();
        db.groups().remove(P, "v1").unwrap();
        assert!(db.groups().list(P).unwrap().is_empty());
    }

    #[test]
    fn split_pieces_join_the_group_of_the_task_they_came_from() {
        let db = Db::open_in_memory().unwrap();
        db.groups().add(P, "v1/serde", "", "", "cli", true).unwrap();
        let seq = db.tasks().create(P, "big", "", 0, "cli").unwrap().seq;
        db.groups().put(P, "v1/serde", &[seq], "cli").unwrap();
        db.tasks()
            .claim(seq, "codex:1", std::time::Duration::from_secs(900))
            .unwrap();
        let pieces = [piece("one"), piece("two")];
        let (_, children) = db.tasks().split(seq, "codex:1", &pieces, false).unwrap();
        for child in &children {
            assert_eq!(
                db.groups().of_task(child.seq).unwrap().as_deref(),
                Some("v1/serde")
            );
            assert_eq!(
                grouped_events(&db, child.seq),
                vec![format!("joined group v1/serde (with task {seq})")]
            );
        }
        assert_eq!(db.groups().tasks_under(P, "v1").unwrap().len(), 3);
    }

    #[test]
    fn ungrouped_work_splits_into_ungrouped_pieces() {
        let db = Db::open_in_memory().unwrap();
        let seq = db.tasks().create(P, "big", "", 0, "cli").unwrap().seq;
        db.tasks()
            .claim(seq, "codex:1", std::time::Duration::from_secs(900))
            .unwrap();
        let pieces = [piece("one")];
        let (_, children) = db.tasks().split(seq, "codex:1", &pieces, false).unwrap();
        assert_eq!(db.groups().of_task(children[0].seq).unwrap(), None);
    }
}
