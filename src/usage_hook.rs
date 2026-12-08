//! Optional harness hooks that report the tokens a task cost.
//!
//! hird cannot count tokens; the harness can. Three harnesses record each
//! session's usage in a local transcript and run a hook before every tool
//! call — MCP tools included — that may rewrite the call's arguments:
//!
//! | harness     | hook event   | tool name               | usage in the transcript            |
//! |-------------|--------------|-------------------------|------------------------------------|
//! | Claude Code | `PreToolUse` | `mcp__<server>__<tool>` | `message.usage` per response       |
//! | Codex       | `PreToolUse` | `mcp__<server>__<tool>` | running `total_token_usage`        |
//! | Gemini CLI  | `BeforeTool` | `mcp_<server>_<tool>`   | `tokens` per message               |
//!
//! Installed with `hird --install-usage-hook <harness>`, the hook runs before
//! the agent's own `task_update`, `task_complete` and `task_fail` calls and
//! adds `input_tokens` and `output_tokens` to them: what the session spent
//! since the hook last reported. The report still travels inside the holder's
//! own call, so the MCP server needs no new way in and nobody but the holder
//! can charge a task. OpenCode gets the same behaviour from a plugin
//! ([`OPENCODE_PLUGIN`]), since its hooks are code rather than commands.
//!
//! Transcript formats are internal to each harness and change. So the hook
//! never stands in the way: whenever it cannot read a figure it trusts — no
//! transcript, no usage in it, a subagent's call, a call that already reports
//! usage — it prints nothing, and the call goes through untouched.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The tool calls the hook adds usage to, after the MCP server prefix.
const REPORTING_TOOLS: [&str; 3] = ["task_update", "task_complete", "task_fail"];

/// The OpenCode plugin, installed verbatim. Plain JavaScript exporting the
/// plugin object, so it loads without resolving any package.
pub const OPENCODE_PLUGIN: &str = include_str!("usage_hook/opencode.js");

/// Which harness's hook protocol to speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    ClaudeCode,
    Codex,
    Gemini,
}

impl Harness {
    /// The subcommand the installed hook runs, after `hird hook`.
    pub fn subcommand(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude-usage",
            Harness::Codex => "codex-usage",
            Harness::Gemini => "gemini-usage",
        }
    }

    /// The hook event the hook is registered under.
    pub fn event(self) -> &'static str {
        match self {
            Harness::ClaudeCode | Harness::Codex => "PreToolUse",
            Harness::Gemini => "BeforeTool",
        }
    }

    /// The `matcher` the hook is registered under: hird's reporting tools on
    /// an MCP server of any name, since `hird register` lets the human
    /// choose it.
    pub fn matcher(self) -> &'static str {
        match self {
            Harness::ClaudeCode | Harness::Codex => "mcp__.*__task_(update|complete|fail)",
            Harness::Gemini => "mcp_.*_task_(update|complete|fail)",
        }
    }

    fn is_reporting_tool(self, name: &str) -> bool {
        let server_and_tool = match self {
            Harness::ClaudeCode | Harness::Codex => name
                .strip_prefix("mcp__")
                .and_then(|rest| rest.rsplit_once("__")),
            // A server name may itself hold underscores, so only the tool
            // name, which hird chose, can anchor the split.
            Harness::Gemini => name.strip_prefix("mcp_").and_then(|rest| {
                REPORTING_TOOLS.iter().find_map(|tool| {
                    let server = rest.strip_suffix(tool)?.strip_suffix('_')?;
                    Some((server, *tool))
                })
            }),
        };
        server_and_tool
            .is_some_and(|(server, tool)| !server.is_empty() && REPORTING_TOOLS.contains(&tool))
    }

    fn transcript_usage(self, path: &Path) -> Option<Reported> {
        match self {
            Harness::ClaudeCode => claude_usage(path),
            Harness::Codex => codex_usage(path),
            Harness::Gemini => gemini_usage(path),
        }
    }

    /// What to print so the harness sends `updated` as the call's input.
    fn reply(self, args: &Map<String, Value>, spent: Reported) -> Value {
        let tokens = |mut map: Map<String, Value>| {
            map.insert("input_tokens".into(), json!(spent.input_tokens));
            map.insert("output_tokens".into(), json!(spent.output_tokens));
            Value::Object(map)
        };
        match self {
            // Replaces the whole input. No `permissionDecision`: the hook
            // changes what the call says, never whether it is allowed.
            Harness::ClaudeCode => json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "updatedInput": tokens(args.clone()),
            }}),
            // Codex accepts a rewritten input only alongside "allow", so on
            // Codex the hook does approve these three calls. The installer
            // says so.
            Harness::Codex => json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": tokens(args.clone()),
            }}),
            // Merged over the model's arguments, so only the two keys.
            Harness::Gemini => json!({"hookSpecificOutput": {
                "tool_input": tokens(Map::new()),
            }}),
        }
    }
}

/// What the hook has already reported for one session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reported {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Run `harness`'s hook on the JSON it sent on stdin. Returns what to print
/// on stdout, or `None` to leave the call as it is.
///
/// `state_dir` keeps, per session, what has been reported so far. It is
/// advanced before the call runs: a call that then fails loses its share
/// rather than risking the same tokens being charged twice.
pub fn run(harness: Harness, stdin: &str, state_dir: &Path) -> Option<String> {
    let input: Value = serde_json::from_str(stdin).ok()?;
    let tool = input.get("tool_name")?.as_str()?;
    if !harness.is_reporting_tool(tool) {
        return None;
    }
    // A subagent's transcript is not the one named here; charging it the main
    // session's tokens would be a confident wrong answer.
    if input.get("agent_id").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let args = input.get("tool_input")?.as_object()?;
    if !args.contains_key("seq")
        || args.contains_key("input_tokens")
        || args.contains_key("output_tokens")
    {
        return None;
    }
    let session = input.get("session_id")?.as_str()?;
    let transcript = input.get("transcript_path")?.as_str()?;
    let total = harness.transcript_usage(Path::new(transcript))?;

    let state = state_path(state_dir, harness, session)?;
    let before = read_state(&state);
    let spent = Reported {
        input_tokens: total.input_tokens.saturating_sub(before.input_tokens),
        output_tokens: total.output_tokens.saturating_sub(before.output_tokens),
    };
    if spent == Reported::default() {
        return None;
    }
    write_state(&state, total)?;
    Some(harness.reply(args, spent).to_string())
}

/// Every line of a JSONL file that parses, skipping the ones that do not.
fn json_lines(path: &Path) -> Option<impl Iterator<Item = Value>> {
    let file = std::fs::File::open(path).ok()?;
    Some(
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok()),
    )
}

fn count(object: &Value, key: &str) -> u64 {
    object.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Sum per-record usage, counting each record id once at its last line —
/// harnesses write a record again as it fills in — and records without an
/// id every time.
fn sum_by_id(records: impl Iterator<Item = (Option<String>, Reported)>) -> Option<Reported> {
    let mut by_id: HashMap<String, Reported> = HashMap::new();
    let mut anonymous = Reported::default();
    let mut seen = false;
    for (id, usage) in records {
        seen = true;
        match id {
            Some(id) => {
                by_id.insert(id, usage);
            }
            None => {
                anonymous.input_tokens += usage.input_tokens;
                anonymous.output_tokens += usage.output_tokens;
            }
        }
    }
    seen.then(|| {
        by_id.values().fold(anonymous, |sum, r| Reported {
            input_tokens: sum.input_tokens + r.input_tokens,
            output_tokens: sum.output_tokens + r.output_tokens,
        })
    })
}

/// Claude Code: `{"type":"assistant","message":{"id","usage":{…}}}` per
/// response. Input counts fresh input plus cache writes and cache reads,
/// since all three were tokens put in front of the model.
pub fn claude_usage(path: &Path) -> Option<Reported> {
    sum_by_id(json_lines(path)?.filter_map(|entry| {
        if entry.get("type").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        let message = entry.get("message")?;
        let usage = message.get("usage").filter(|u| u.is_object())?;
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
        Some((
            id,
            Reported {
                input_tokens: count(usage, "input_tokens")
                    + count(usage, "cache_creation_input_tokens")
                    + count(usage, "cache_read_input_tokens"),
                output_tokens: count(usage, "output_tokens"),
            },
        ))
    }))
}

/// Codex: the rollout's last `token_count` event carries the session's
/// running `total_token_usage`. Its `input_tokens` already include cached
/// input, and `output_tokens` already include reasoning. A compressed rollout
/// is an archived one, never the live session's.
pub fn codex_usage(path: &Path) -> Option<Reported> {
    if path.extension().is_some_and(|ext| ext == "zst") {
        return None;
    }
    json_lines(path)?
        .filter_map(|entry| {
            if entry.get("type").and_then(Value::as_str) != Some("event_msg") {
                return None;
            }
            let payload = entry.get("payload")?;
            if payload.get("type").and_then(Value::as_str) != Some("token_count") {
                return None;
            }
            let total = payload.get("info")?.get("total_token_usage")?;
            total.is_object().then(|| Reported {
                input_tokens: count(total, "input_tokens"),
                output_tokens: count(total, "output_tokens"),
            })
        })
        .last()
}

/// Gemini CLI: one message record per line (an older whole-JSON session file
/// holds them under `messages`), each model message with `tokens` filled in
/// once its response lands. `input` is the whole prompt, cached part
/// included; output counts the answer and the thinking.
pub fn gemini_usage(path: &Path) -> Option<Reported> {
    fn usage(record: &Value) -> Option<(Option<String>, Reported)> {
        let tokens = record.get("tokens").filter(|t| t.is_object())?;
        let id = record.get("id").and_then(Value::as_str).map(str::to_string);
        Some((
            id,
            Reported {
                input_tokens: count(tokens, "input"),
                output_tokens: count(tokens, "output") + count(tokens, "thoughts"),
            },
        ))
    }
    let text = std::fs::read_to_string(path).ok()?;
    if let Ok(Value::Object(whole)) = serde_json::from_str::<Value>(&text) {
        if let Some(Value::Array(messages)) = whole.get("messages") {
            return sum_by_id(messages.iter().filter_map(usage));
        }
    }
    sum_by_id(
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|record| usage(&record)),
    )
}

/// The state file for `session`, or `None` for an id that is not a plain
/// name — it becomes a file name, so it may not climb out of `state_dir`.
fn state_path(state_dir: &Path, harness: Harness, session: &str) -> Option<PathBuf> {
    let plain = !session.is_empty()
        && session.len() <= 128
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    plain.then(|| state_dir.join(format!("{}-{session}.json", harness.subcommand())))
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

    fn write_lines(dir: &Path, name: &str, lines: &[Value]) -> PathBuf {
        let path = dir.join(name);
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, text.join("\n") + "\nnot json\n").unwrap();
        path
    }

    fn claude_line(id: &str, input: u64, cache_read: u64, output: u64) -> Value {
        json!({"type": "assistant", "message": {"id": id, "usage": {
            "input_tokens": input,
            "cache_read_input_tokens": cache_read,
            "output_tokens": output,
        }}})
    }

    fn codex_line(input: u64, output: u64) -> Value {
        json!({"timestamp": "t", "type": "event_msg", "payload": {"type": "token_count",
        "info": {
            "total_token_usage": {"input_tokens": input, "cached_input_tokens": input / 2,
                "output_tokens": output, "reasoning_output_tokens": 1, "total_tokens": input + output},
            "last_token_usage": {"input_tokens": 1, "output_tokens": 1},
        }}})
    }

    fn gemini_line(id: &str, input: u64, output: u64, thoughts: u64) -> Value {
        json!({"id": id, "type": "gemini", "content": "",
            "tokens": {"input": input, "output": output, "cached": 0, "thoughts": thoughts, "total": 0}})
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

    fn reply(out: &str) -> Value {
        serde_json::from_str::<Value>(out).unwrap()["hookSpecificOutput"].clone()
    }

    #[test]
    fn each_harness_recognises_only_hirds_reporting_tools() {
        use Harness::*;
        assert!(ClaudeCode.is_reporting_tool("mcp__hird__task_update"));
        assert!(Codex.is_reporting_tool("mcp__my_queue__task_fail"));
        assert!(!ClaudeCode.is_reporting_tool("mcp__hird__task_claim"));
        assert!(!ClaudeCode.is_reporting_tool("mcp____task_update"));
        assert!(!ClaudeCode.is_reporting_tool("task_update"));
        assert!(Gemini.is_reporting_tool("mcp_hird_task_complete"));
        assert!(Gemini.is_reporting_tool("mcp_my_queue_task_update"));
        assert!(!Gemini.is_reporting_tool("mcp__task_update"));
        assert!(!Gemini.is_reporting_tool("mcp_hird_task_claim"));
        assert!(!Gemini.is_reporting_tool("mcp__hird__task_update_x"));
    }

    #[test]
    fn a_claude_message_repeated_across_lines_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(
            dir.path(),
            "t.jsonl",
            &[
                json!({"type": "user", "message": {"content": "hi"}}),
                claude_line("m1", 10, 90, 5),
                claude_line("m1", 10, 90, 5),
                claude_line("m2", 3, 0, 7),
            ],
        );
        let usage = claude_usage(&path).unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (103, 12));
    }

    #[test]
    fn codex_reads_the_last_running_total() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(
            dir.path(),
            "rollout.jsonl",
            &[
                codex_line(100, 10),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}),
                codex_line(250, 30),
                json!({"type": "response_item", "payload": {}}),
            ],
        );
        let usage = codex_usage(&path).unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (250, 30));
        assert!(codex_usage(&dir.path().join("rollout.jsonl.zst")).is_none());
    }

    #[test]
    fn gemini_counts_each_message_once_in_either_file_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(
            dir.path(),
            "session.jsonl",
            &[
                json!({"sessionId": "s", "projectHash": "h"}),
                json!({"id": "u1", "type": "user", "content": "hi"}),
                json!({"id": "g1", "type": "gemini", "content": ""}),
                gemini_line("g1", 100, 10, 5),
                json!({"$set": {"lastUpdated": "t"}}),
                gemini_line("g2", 120, 4, 0),
            ],
        );
        let usage = gemini_usage(&path).unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (220, 19));

        let whole = dir.path().join("session.json");
        std::fs::write(
            &whole,
            json!({"sessionId": "s", "messages": [gemini_line("g1", 7, 2, 1)]}).to_string(),
        )
        .unwrap();
        let usage = gemini_usage(&whole).unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (7, 3));
    }

    #[test]
    fn each_report_carries_only_what_was_spent_since_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let path = write_lines(dir.path(), "t.jsonl", &[claude_line("m1", 100, 0, 10)]);
        let args = json!({"seq": 4, "note": "lexer reads"});
        let tool = "mcp__hird__task_update";

        let first = run(
            Harness::ClaudeCode,
            &call(tool, &path, args.clone()),
            &state,
        )
        .unwrap();
        let first = reply(&first);
        assert!(first.get("permissionDecision").is_none());
        let first = &first["updatedInput"];
        assert_eq!(first["input_tokens"], 100);
        assert_eq!(first["output_tokens"], 10);
        // Replaces the whole input, so every field the agent sent survives.
        assert_eq!(first["note"], "lexer reads");
        assert_eq!(first["seq"], 4);

        // Nothing new spent: the call goes through untouched.
        assert!(run(
            Harness::ClaudeCode,
            &call(tool, &path, args.clone()),
            &state
        )
        .is_none());

        let path = write_lines(
            dir.path(),
            "t.jsonl",
            &[claude_line("m1", 100, 0, 10), claude_line("m2", 20, 0, 2)],
        );
        let done = json!({"seq": 4, "result": "parser lands"});
        let second = run(
            Harness::ClaudeCode,
            &call("mcp__work__task_complete", &path, done),
            &state,
        )
        .unwrap();
        let second = &reply(&second)["updatedInput"];
        assert_eq!(second["input_tokens"], 20);
        assert_eq!(second["output_tokens"], 2);
    }

    #[test]
    fn codex_gets_the_whole_input_and_the_allow_it_requires() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(dir.path(), "rollout.jsonl", &[codex_line(500, 50)]);
        let out = run(
            Harness::Codex,
            &call(
                "mcp__hird__task_fail",
                &path,
                json!({"seq": 2, "reason": "r"}),
            ),
            &dir.path().join("state"),
        )
        .unwrap();
        let out = reply(&out);
        assert_eq!(out["hookEventName"], "PreToolUse");
        assert_eq!(out["permissionDecision"], "allow");
        assert_eq!(out["updatedInput"]["reason"], "r");
        assert_eq!(out["updatedInput"]["input_tokens"], 500);
        assert_eq!(out["updatedInput"]["output_tokens"], 50);
    }

    #[test]
    fn gemini_gets_only_the_two_keys_to_merge() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(dir.path(), "s.jsonl", &[gemini_line("g1", 40, 6, 2)]);
        let out = run(
            Harness::Gemini,
            &call(
                "mcp_hird_task_update",
                &path,
                json!({"seq": 2, "note": "n"}),
            ),
            &dir.path().join("state"),
        )
        .unwrap();
        let merged = &reply(&out)["tool_input"];
        assert_eq!(merged, &json!({"input_tokens": 40, "output_tokens": 8}));
    }

    #[test]
    fn harnesses_keep_separate_counters_for_one_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let claude = write_lines(dir.path(), "c.jsonl", &[claude_line("m1", 10, 0, 1)]);
        let codex = write_lines(dir.path(), "x.jsonl", &[codex_line(10, 1)]);
        let args = json!({"seq": 1, "note": "n"});
        assert!(run(
            Harness::ClaudeCode,
            &call("mcp__hird__task_update", &claude, args.clone()),
            &state
        )
        .is_some());
        assert!(run(
            Harness::Codex,
            &call("mcp__hird__task_update", &codex, args),
            &state
        )
        .is_some());
    }

    #[test]
    fn calls_it_cannot_vouch_for_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let path = write_lines(dir.path(), "t.jsonl", &[claude_line("m1", 100, 0, 10)]);
        let args = json!({"seq": 1, "note": "n"});
        let h = Harness::ClaudeCode;

        // Not hird's reporting tools.
        assert!(run(
            h,
            &call("mcp__hird__task_claim", &path, args.clone()),
            &state
        )
        .is_none());
        assert!(run(h, &call("Bash", &path, json!({"command": "ls"})), &state).is_none());
        // The agent already said.
        let said = json!({"seq": 1, "note": "n", "input_tokens": 5});
        assert!(run(h, &call("mcp__hird__task_update", &path, said), &state).is_none());
        // No transcript, or one without usage.
        let missing = dir.path().join("missing.jsonl");
        assert!(run(
            h,
            &call("mcp__hird__task_update", &missing, args.clone()),
            &state
        )
        .is_none());
        let bare = write_lines(dir.path(), "bare.jsonl", &[json!({"type": "user"})]);
        assert!(run(
            h,
            &call("mcp__hird__task_update", &bare, args.clone()),
            &state
        )
        .is_none());
        // A subagent's call.
        let mut sub: Value =
            serde_json::from_str(&call("mcp__hird__task_fail", &path, args)).unwrap();
        sub["agent_id"] = json!("a1");
        assert!(run(h, &sub.to_string(), &state).is_none());
        // Not JSON at all.
        assert!(run(h, "{", &state).is_none());
        // And none of that moved the counter.
        assert!(!state.exists());
    }

    #[test]
    fn a_session_id_cannot_name_a_file_outside_the_state_dir() {
        let dir = Path::new("/state");
        let h = Harness::Gemini;
        assert!(state_path(dir, h, "../../etc/passwd").is_none());
        assert!(state_path(dir, h, "").is_none());
        assert_eq!(
            state_path(dir, h, "abc-123_x"),
            Some(dir.join("gemini-usage-abc-123_x.json"))
        );
    }
}
