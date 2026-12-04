#!/usr/bin/env bash
#
# Links: where a task's work lives.
#
# A task names its branch, its worktree and the pull request that carries it,
# so whoever reads the board — a reviewer, CI, the human about to merge — goes
# straight to the code. The holder sets them on a check-in; the human can fix
# them any time with `hird link`. Every change stays on the task's trail.
#
#   ./examples/links.sh
#
# Runs against a throwaway database, so it cannot touch your real queue.

source "$(dirname "$0")/lib/mcp.sh"
sandbox_db

say "an agent records where its work lives as it goes"

task=$(hird add "Port the config loader")

mcp codex <<JSON
$(call 1 task_claim "{\"seq\": $task}")
$(call 2 task_update "{\"seq\": $task, \"note\": \"started on a branch\", \"branch\": \"feat/config-loader\", \"worktree\": \"/work/config-loader\"}")
$(call 3 task_update "{\"seq\": $task, \"note\": \"opened the PR\", \"pr_url\": \"https://github.com/acme/app/pull/12\"}")
JSON

say "another session may not move them: only the holder checks in"

mcp claude-code <<JSON
$(call 1 task_update "{\"seq\": $task, \"note\": \"mine now\", \"branch\": \"elsewhere\"}")
JSON

say "the human fixes a link after the fact, whoever holds the task"

hird link "$task" --worktree ""
hird show "$task"

say "next"

cat <<EOF
'hird show' lists the links under the task's status, and its history keeps a
'linked' event for every change — the cleared worktree included.

The links ride in task_get as 'links', and task_update echoes them back only
when the check-in set some, so a plain heartbeat reads as it always has.
EOF
