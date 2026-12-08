//! An optional Claude Code hook that reports the tokens a task cost.
//!
//! hird cannot count tokens; the harness can. Claude Code writes each model
//! response's usage into the session transcript, and runs a `PreToolUse` hook
//! before every tool call. Installed with `hird --install-usage-hook`, this
//! hook runs before the agent's own `task_update`, `task_complete` and
//! `task_fail` calls and adds `input_tokens` and `output_tokens` to them: what
//! the session spent since the hook last reported. The report still travels
//! inside the holder's own call, so the MCP server needs no new way in and
//! nobody but the holder can charge a task.
//!
//! The transcript format is internal to Claude Code and may change. So the
//! hook never stands in the way: whenever it cannot read a figure it trusts —
//! no transcript, no usage in it, a subagent's call, a call that already
//! reports usage — it prints nothing, and the call goes through untouched.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The tool calls the hook adds usage to, after the `mcp__<server>__` prefix.
const REPORTING_TOOLS: [&str; 3] = ["task_update", "task_complete", "task_fail"];

/// The `matcher` the hook is registered under: hird's reporting tools on an
/// MCP server of any name, since `hird register` lets the human choose it.
pub const MATCHER: &str = "mcp__.*__task_(update|complete|fail)";

/// What the hook has already reported for one Claude Code session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reported {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Run the hook on the JSON Claude Code sent on stdin. Returns what to print
/// on stdout, or `None` to leave the call as it is.
///
/// `state_dir` keeps, per session, what has been reported so far. It is
/// advanced before the call runs: a call that then fails loses its share
/// rather than risking the same tokens being charged twice.
pub fn run(stdin: &str, state_dir: &Path) -> Option<String> {
    let input: Value = serde_json::from_str(stdin).ok()?;
    let tool = input.get("tool_name")?.as_str()?;
    if !is_reporting_tool(tool) {
        return None;
    }
    // A subagent's transcript is not the one named here; charging it the main
    // session's tokens would be a confident wrong answer.
    if input.get("agent_id").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let tool_input = input.get("tool_input")?.as_object()?;
    if !tool_input.contains_key("seq")
        || tool_input.contains_key("input_tokens")
        || tool_input.contains_key("output_tokens")
    {
        return None;
    }
    let session = input.get("session_id")?.as_str()?;
    let transcript = input.get("transcript_path")?.as_str()?;
    let total = transcript_usage(Path::new(transcript))?;

    let state = state_path(state_dir, session)?;
    let before = read_state(&state);
    let spent = Reported {
        input_tokens: total.input_tokens.saturating_sub(before.input_tokens),
        output_tokens: total.output_tokens.saturating_sub(before.output_tokens),
    };
    if spent == Reported::default() {
        return None;
    }
    write_state(&state, total)?;

    let mut updated: Map<String, Value> = tool_input.clone();
    updated.insert("input_tokens".into(), json!(spent.input_tokens));
    updated.insert("output_tokens".into(), json!(spent.output_tokens));
    // No `permissionDecision`: the hook changes what the call says, never
    // whether it is allowed. The human's permission settings still decide.
    Some(
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "updatedInput": Value::Object(updated),
            }
        })
        .to_string(),
    )
}

fn is_reporting_tool(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("mcp__") else {
        return false;
    };
    let Some((_server, tool)) = rest.rsplit_once("__") else {
        return false;
    };
    REPORTING_TOOLS.contains(&tool)
}

/// The session's usage so far, summed over the transcript, or `None` when the
/// transcript holds no usage this hook knows how to read.
///
/// Input counts what the model read: fresh input plus cache writes and cache
/// reads, since all three were tokens put in front of it. A response can be
/// written as several lines that repeat one `message.id` and its usage; each
/// id is counted once, at its last line.
pub fn transcript_usage(path: &Path) -> Option<Reported> {
    let file = std::fs::File::open(path).ok()?;
    let mut by_message: HashMap<String, Reported> = HashMap::new();
    let mut anonymous = Reported::default();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        let this = Reported {
            input_tokens: count("input_tokens")
                + count("cache_creation_input_tokens")
                + count("cache_read_input_tokens"),
            output_tokens: count("output_tokens"),
        };
        match message.get("id").and_then(Value::as_str) {
            Some(id) => {
                by_message.insert(id.to_string(), this);
            }
            None => {
                anonymous.input_tokens += this.input_tokens;
                anonymous.output_tokens += this.output_tokens;
            }
        }
    }
    if by_message.is_empty() && anonymous == Reported::default() {
        return None;
    }
    Some(by_message.values().fold(anonymous, |sum, r| Reported {
        input_tokens: sum.input_tokens + r.input_tokens,
        output_tokens: sum.output_tokens + r.output_tokens,
    }))
}

/// The state file for `session`, or `None` for an id that is not a plain
/// name — it becomes a file name, so it may not climb out of `state_dir`.
fn state_path(state_dir: &Path, session: &str) -> Option<PathBuf> {
    let plain = !session.is_empty()
        && session.len() <= 128
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    plain.then(|| state_dir.join(format!("{session}.json")))
}

fn read_state(path: &Path) -> Reported {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_state(path: &Path, reported: Reported) -> Option<()> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(&reported).ok()?).ok()?;
    std::fs::rename(&tmp, path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript(dir: &Path, lines: &[Value]) -> PathBuf {
        let path = dir.join("t.jsonl");
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, text.join("\n") + "\nnot json\n").unwrap();
        path
    }

    fn assistant(id: &str, input: u64, cache_read: u64, output: u64) -> Value {
        json!({"type": "assistant", "message": {"id": id, "usage": {
            "input_tokens": input,
            "cache_read_input_tokens": cache_read,
            "output_tokens": output,
        }}})
    }

    fn call(tool: &str, transcript: &Path, tool_input: Value) -> String {
        json!({
            "session_id": "s-1",
            "transcript_path": transcript,
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": tool_input,
        })
        .to_string()
    }

    fn updated(out: &str) -> Value {
        let out: Value = serde_json::from_str(out).unwrap();
        out["hookSpecificOutput"]["updatedInput"].clone()
    }

    #[test]
    fn a_message_repeated_across_lines_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(
            dir.path(),
            &[
                json!({"type": "user", "message": {"content": "hi"}}),
                assistant("m1", 10, 90, 5),
                assistant("m1", 10, 90, 5),
                assistant("m2", 3, 0, 7),
            ],
        );
        let usage = transcript_usage(&path).unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (103, 12));
    }

    #[test]
    fn each_report_carries_only_what_was_spent_since_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let path = transcript(dir.path(), &[assistant("m1", 100, 0, 10)]);
        let args = json!({"seq": 4, "note": "lexer reads"});

        let first = run(&call("mcp__hird__task_update", &path, args.clone()), &state).unwrap();
        let first = updated(&first);
        assert_eq!(first["input_tokens"], 100);
        assert_eq!(first["output_tokens"], 10);
        // Replaces the whole input, so every field the agent sent survives.
        assert_eq!(first["note"], "lexer reads");
        assert_eq!(first["seq"], 4);

        // Nothing new spent: the call goes through untouched.
        assert!(run(&call("mcp__hird__task_update", &path, args.clone()), &state).is_none());

        let path = transcript(
            dir.path(),
            &[assistant("m1", 100, 0, 10), assistant("m2", 20, 0, 2)],
        );
        let done = json!({"seq": 4, "result": "parser lands"});
        let second = run(&call("mcp__work__task_complete", &path, done), &state).unwrap();
        let second = updated(&second);
        assert_eq!(second["input_tokens"], 20);
        assert_eq!(second["output_tokens"], 2);
    }

    #[test]
    fn calls_it_cannot_vouch_for_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let path = transcript(dir.path(), &[assistant("m1", 100, 0, 10)]);
        let args = json!({"seq": 1, "note": "n"});

        // Not hird's reporting tools.
        assert!(run(&call("mcp__hird__task_claim", &path, args.clone()), &state).is_none());
        assert!(run(&call("Bash", &path, json!({"command": "ls"})), &state).is_none());
        // The agent already said.
        let said = json!({"seq": 1, "note": "n", "input_tokens": 5});
        assert!(run(&call("mcp__hird__task_update", &path, said), &state).is_none());
        // No transcript, or one without usage.
        let missing = dir.path().join("missing.jsonl");
        assert!(run(
            &call("mcp__hird__task_update", &missing, args.clone()),
            &state
        )
        .is_none());
        let bare = transcript(dir.path(), &[json!({"type": "user"})]);
        assert!(run(&call("mcp__hird__task_update", &bare, args.clone()), &state).is_none());
        // A subagent's call.
        let mut sub: Value =
            serde_json::from_str(&call("mcp__hird__task_fail", &path, args)).unwrap();
        sub["agent_id"] = json!("a1");
        assert!(run(&sub.to_string(), &state).is_none());
        // Not JSON at all.
        assert!(run("{", &state).is_none());
        // And none of that moved the counter.
        assert!(!state.exists());
    }

    #[test]
    fn a_session_id_cannot_name_a_file_outside_the_state_dir() {
        let dir = Path::new("/state");
        assert!(state_path(dir, "../../etc/passwd").is_none());
        assert!(state_path(dir, "").is_none());
        assert_eq!(
            state_path(dir, "abc-123_x"),
            Some(dir.join("abc-123_x.json"))
        );
    }
}
