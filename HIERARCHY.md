# Assessment: grouping tasks into features and releases

> **Status.** All four steps are built. Step 1 (v3.5, DESIGN.md §34) is
> the groups, membership, inheritance by split pieces, reviews and plans,
> `hird group` (including `mv`) and `hird ls --group`. Step 2 (v3.6, §35) is
> the rollup: `hird show <group>`, `hird ls --rollup --depth N` and
> `hird graph --group`. Step 4 went further than planned below: the owner
> lifted the twelve-tool limit, so agents get six `group_*` tools to arrange
> groups themselves, as well as the group on their task results. Step 3
> (v3.7, §36) is the pictures: a Groups screen in the TUI that can focus the
> whole board on one group, a group selector and rollup chips in `hird web`,
> and `hird graph --json --group`.
>
> **Question.** Could hird group tasks into logical components — a feature, a
> release — so that the leaves stay workable exactly as now, but someone can
> track the whole thing at whatever level they choose?
>
> **Short answer.** Yes. The clean way is a **group**: a named node with an
> optional parent group. Groups form a tree, every task belongs to at most one
> group, and the status of a group is **derived from its leaves, never
> stored**. That is the same move §11 made for *blocked*. A group is not a task.
> It is never claimed, never leased and never handed out, so dispatch, the
> status machine, the six statuses and the twelve MCP tools all stay as they
> are. Most of the feature is reading: `ls`, `show`, `graph`, the TUI and the
> web viewer each learn to roll a subtree up into one row. Turning the existing
> parent-task pattern (`task_split`) into containers is the tempting
> alternative, and it is the wrong one. It is rejected below.

## What is there now

Two existing features already cover part of this. Neither one is a hierarchy.

**`task_split` makes a parent that waits for its pieces** (`src/repo/tasks.rs`,
`Tasks::split`). The children are real tasks. The parent gains a dependency on
each one and goes back to the pool, where it stays blocked until every piece is
`done`. Then it becomes claimable again. So a split parent is not a container:
it is the *integration step* that runs last, and someone has to claim and
complete it. That suits "do these pieces, then stitch them together". It does
not suit "Release 1.2". A release has no final unit of work, and nobody should
be offered it by `task_next`. The link is also only an edge in `task_deps`.
Nothing records that task 57 was *split out of* task 42, as opposed to a
dependency someone added by hand.

**Plans name a flat set of tasks** (`task_plan_nodes`, §13). Every task a plan
file filed remembers the plan's name. `hird graph --plan NAME` and the web
viewer's plan selector already filter to it, and the web viewer keeps finished
tasks in view "so a picture can show how far a plan has got". So a plan is a
working one-level grouping for work filed from a file. But it has three limits:

- `task_id` is the primary key of `task_plan_nodes`, so a task belongs to
  exactly one plan, and a plan cannot contain a plan.
- A plan's name is its *filing identity*: it is what lets `hird plan apply` run
  twice without filing duplicates. Renaming or regrouping a plan would break
  re-apply.
- Tasks filed by hand, pieces from `task_split`, and reviews filed by recusal
  (§15) belong to no plan. Grouping by plan therefore silently loses exactly
  the work agents create while the plan is running.

**Tags exist only on memory.** `assertions.tags` is a comma-separated string.
Tasks have no tags.

## The options

| Option | What it is | Verdict |
|---|---|---|
| **A. Tags on tasks** | A free-form label set per task | Cheap, but flat. Nothing rolls up and there are no levels. A good *separate* feature for cross-cutting labels (`security`, `perf`), but it does not answer this question. |
| **B. Tasks as containers** | `tasks.parent_id`; an "epic" is a task with children | **Rejected.** See below. |
| **C. Groups** | A `task_groups` tree plus one group per task; group status derived from the leaves | **Recommended.** |
| **D. Nested plans** | Let a plan name a parent plan | Overloads the filing identity (see above), and still misses split pieces, reviews and tasks filed by hand. C absorbs D instead: a plan names the group it files into. |

### Why tasks must not be containers (B)

Making a container a row in `tasks` means it inherits everything a task is:

- **It needs a status.** It must be one of the six, so either a seventh state
  is added (breaking §11's "no seventh state to keep consistent"), or the
  container is kept in sync with its children. That sync is a write on every
  leaf transition, and it can drift: what happens if a leaf is reopened under
  a `done` epic?
- **Every reader must learn to skip it.** That includes `task_next`,
  `task_claim`, the lease sweep, collision checks, recall, the witness,
  `dispatch_waves`, the herald's "something became claimable", and the
  factory's stages on `hird-server`. Missing one filter means an agent claims
  "Release 1.2". With a separate table, no existing query can see a group.
- **`task_split` already covers the case where a parent is real work.** If the
  feature *does* have a final step (integrate, write the changelog, cut the
  tag), that step is a leaf that depends on the others. It is not the container.

## The recommendation, in detail

### Schema (migration 16)

```sql
CREATE TABLE task_groups (
  id         TEXT PRIMARY KEY,               -- ulid
  project    TEXT NOT NULL,
  parent_id  TEXT REFERENCES task_groups(id),-- NULL = a root (e.g. a release)
  slug       TEXT NOT NULL,                  -- "v1.2", "serde-migration"
  title      TEXT NOT NULL DEFAULT '',
  body       TEXT NOT NULL DEFAULT '',       -- what "done" means for this group
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL
);
-- Not a table UNIQUE: SQLite treats NULLs as distinct, which would let two
-- roots share a slug. The expression index closes that.
CREATE UNIQUE INDEX task_groups_path
  ON task_groups(project, COALESCE(parent_id, ''), slug);

CREATE TABLE task_group_members (
  task_id  TEXT PRIMARY KEY REFERENCES tasks(id),  -- at most one group per task
  group_id TEXT NOT NULL REFERENCES task_groups(id),
  actor    TEXT NOT NULL,
  at       TEXT NOT NULL
);
CREATE INDEX task_group_members_group ON task_group_members(group_id);
```

The design is sparse, in the same way `task_plan_nodes` is. A task outside any
group has no row, and a board that never uses groups looks exactly as it does
today.

Some notes on the shape:

- **One group per task is what makes it a hierarchy.** A task sits in
  *serde-migration*, which sits in *v1.2*, so it is in v1.2 by inheritance. It
  does not need a second membership row. Labels that cut across the tree are
  tags (option A), not more parents.
- **A group is addressed by its path**: `v1.2/serde-migration`. The CLI and the
  plan file use paths. Storage keeps `parent_id`, so moving a feature to another
  release is one `UPDATE` on the group. Its members' rows are untouched.
- **Depth is free and the levels are untyped.** There is no `kind` column with
  `release > feature > epic` enforced. The user decides what a level means, and
  hird only knows "contains". A team that needs only features uses one level.
  A team with releases, features and sub-features uses three. ("Group" is the
  working name for the concept here.)
- **Acyclic by construction.** Moving a group under one of its own descendants
  is refused, and the refusal prints the chain, the same way `Deps::add`
  refuses a dependency cycle.
- **History lands on the trail.** Membership changes append a `grouped` event
  to the task, and group moves append to the group, just as `task_links`
  (migration 15) does. This lets `hird ls --at` and `hird replay` say whether
  they are showing present-day membership, the way `Snapshot::live` already
  owns up to present-day dependencies.

### Derived state: the rollup

A group's state is computed from every task in its subtree, on read, and stored
nowhere:

| Reading | From |
|---|---|
| counts by status | every leaf in the subtree |
| **progress** | `done / (total − cancelled)`. A cancelled task is out of scope, not unfinished. |
| **needs attention** | any `failed` leaf, any leaf with an unanswered question (§24), any review sent back (§16) |
| **active** | any leaf `claimed` / `in_progress`, and by whom |
| **blocked** | open leaves that are not ready, and what they wait for (possibly something *outside* the group) |
| **waves to go** | `dispatch_waves` restricted to the subtree's unfinished leaves |
| **done** | non-empty, and every leaf is terminal and `done` or `cancelled` |

*Waves to go* is the most useful reading, and it costs almost nothing because
`dispatch_waves` already exists. "v1.2: 34/50 done, at least 3 more rounds of
work" is an honest statement. A percentage on its own hides a long tail.

Because the state is derived, the awkward cases need no handling. If a leaf is
reopened, the group simply stops being done. A task moved between groups moves
its counts with it. Nothing can drift.

### Membership is inherited where agents create work

This is the part that keeps a group accurate without the human filing
everything:

- **`task_split`**: each piece joins its parent's group. Without this, a
  feature would look finished while its split-out pieces sat ungrouped.
- **Reviews filed by recusal (§15)**: a review joins the group of the task it
  reviews. Otherwise a release would read as done while reviews are still open.
- **`hird plan apply`**: the plan file gains an optional `group = "v1.2/serde"`
  (and per-task overrides). This keeps to §13's rule, *nothing in a plan that is
  not stored task state*, because after this change group membership *is*
  stored task state. `hird plan export` writes it back out, and the round trip
  still holds. Applying a plan creates any missing groups on its path.
- **`hird add --group PATH`**, and `hird group put SEQ... PATH` to move
  existing tasks.

### What it deliberately does not do

- **It does not touch dispatch.** Group membership has no effect on readiness,
  priority, claiming or `task_next`. There is no group-level priority that
  cascades to leaves, and no "release 2 waits for release 1" edge. An ordering
  between groups is an ordering between their leaves, and those are
  dependencies, which already exist. A later convenience such as
  `hird dep add --group` could add the leaf edges for you, but the stored truth
  stays leaf-to-leaf. This is the ROADMAP's *never a scheduler* line, applied
  directly.
- **No thirteenth MCP tool.** Agents work leaves, and nothing about the leaves
  changes. Two additions fit existing tools: the `group` path appears on
  `task_get` / `task_claim` results (useful context: "you are working on
  v1.2/serde-migration"), and `task_list` gains an optional `group` filter.
  Creating and arranging groups stays a human action, the same way filing
  plans does.
- **No cross-project groups.** Groups are per project, as tasks are. A release
  that spans repositories is a real need, but it belongs with the central queue
  (`hird-server`). It is out of scope here.

### Tracking at the level you choose

This follows the ROADMAP's consolidation rule: *a new reading is a flag on
`show`, `ls`, `events` or `agents` before it is a command.* The only new verb is
the one that writes.

```sh
hird group add v1.2 --title "Release 1.2"
hird group add v1.2/serde-migration --title "Port config to serde"
hird add "Port the loader" --group v1.2/serde-migration

hird ls --group v1.2                 # leaves under v1.2, at any depth
hird ls --rollup                     # one row per root group
hird ls --rollup --depth 2           # releases and their features, no leaves
hird show v1.2                       # the rollup: counts, progress, waves to go,
                                     # what needs attention, who is on it
hird graph --group v1.2 [--json]     # the picture, cut to a subtree
hird events --group v1.2             # the feed, cut to a subtree
```

- **TUI**: the board gains a grouped mode. Groups are collapsible rows showing
  progress and attention markers, and they expand down to leaves. Moving to a
  group shows its rollup in the detail pane.
- **Web viewer**: the existing plan selector becomes a group-tree selector.
  `Snapshot` gains `group` per node and a `groups` list carrying the rollups, so
  `graph --json`, `web` and the TUI keep reading the same snapshot (§28).
- **`hird-server`**: it uses the same library, so it gets groups for free. With
  the factory on, the rollup should count `merged` as the finished state rather
  than `done`, which means one extra column in the server's view.

## Cost

This is about the size of v1.3 (plans), and like v1.3 it is mostly reading
code:

| Piece | Rough size |
|---|---|
| Migration 16, `src/repo/groups.rs` (create, move, put, path resolution, rollup query, cycle refusal) + unit tests | ~600 lines |
| Inheritance in `Tasks::split`, `recusal::file_review`, `Plans::apply` / export, plan format | ~150 |
| CLI: `group` verb, `--group` / `--rollup` / `--depth` on `add`, `ls`, `show`, `graph`, `events` | ~300 |
| `graph.rs` snapshot fields; web selector | ~200 |
| TUI grouped board | ~300 |
| MCP: `group` on results, filter on `task_list` | ~80 |
| `tests/cli.rs`, `tests/mcp_stdio.rs`, DESIGN §33, README, ROADMAP | ~400 |

### Suggested order, each step shippable

1. **Schema, repository layer and inheritance** (split, reviews, plans). With
   only `hird group add/put` and `hird ls --group`, this is already useful,
   because membership starts accumulating correctly from day one.
2. **Rollup readings**: `show <group>`, `ls --rollup --depth`, `graph --group`.
3. **Pictures**: TUI grouped board and web tree selector.
4. **Agent context**: `group` on MCP results and the `task_list` filter.

## Decisions

Settled with the owner after the assessment:

1. **One group per task.** Membership forms a tree, so rollups never double
   count. Labels that cut across the tree (`security`, `perf`) are a separate,
   smaller feature: tags on tasks. These shipped in v3.8 (DESIGN.md §37).
2. **A group's definition of done is prose.** It goes in the `body` column. A
   checkable form, reusing the factory's gates, can come later if prose proves
   too loose.
3. **No closing groups in the first version.** A finished release stays open
   to filing, and a group has no stored state of its own. A *closed* flag can
   be added later if filing into finished releases turns out to be a real
   problem.
