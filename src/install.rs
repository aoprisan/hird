//! Self-installation helpers for the hird binary, agent skill, and the
//! optional token-usage hooks for Claude Code, Codex, the Gemini CLI and
//! OpenCode.
//!
//! The binary is copied rather than symlinked, following dyad's installer: the
//! installed command remains usable if the checkout or target directory moves.
//! Re-running `--install` refreshes that standalone snapshot.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::usage_hook::{Harness, OPENCODE_PLUGIN};

const SKILL: &str = include_str!("../skills/hird/SKILL.md");

/// Copy this exact binary into `~/.local/bin`.
pub fn install_binary(out: &mut impl Write) -> anyhow::Result<()> {
    let source = std::env::current_exe()
        .context("locating the current hird binary")?
        .canonicalize()
        .context("canonicalizing the current binary path")?;
    let home = home_dir()?;
    install_binary_from(&source, &home, std::env::var_os("PATH").as_deref(), out)
}

/// Install the bundled skill globally for the current user.
pub fn install_skill(out: &mut impl Write) -> anyhow::Result<()> {
    let home = home_dir()?;
    for (platform, path) in skill_paths(&home) {
        install_skill_at(platform, &path, out)?;
    }
    Ok(())
}

fn home_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn install_binary_from(
    source: &Path,
    home: &Path,
    path_var: Option<&std::ffi::OsStr>,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let target_dir = home.join(".local/bin");
    let target = target_dir.join("hird");
    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("creating {}", target_dir.display()))?;

    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            anyhow::bail!(
                "refusing to overwrite {}: it is a directory",
                target.display()
            );
        }
        if !file_type.is_symlink() && std::fs::canonicalize(&target).ok() == Some(source.into()) {
            writeln!(out, "hird is already installed at {}", target.display())?;
            return Ok(());
        }
        std::fs::remove_file(&target)
            .with_context(|| format!("removing existing file at {}", target.display()))?;
    }

    std::fs::copy(source, &target)
        .with_context(|| format!("copying binary to {}", target.display()))?;
    writeln!(out, "Installed hird to {}", target.display())?;
    writeln!(out, "  copied from {}", source.display())?;

    if !path_contains(&target_dir, path_var) {
        writeln!(out)?;
        writeln!(out, "Note: {} is not on your PATH.", target_dir.display())?;
        writeln!(out, "Add this to your shell profile:")?;
        writeln!(out, "  export PATH=\"$HOME/.local/bin:$PATH\"")?;
    }
    Ok(())
}

fn path_contains(dir: &Path, path_var: Option<&std::ffi::OsStr>) -> bool {
    path_var
        .map(std::env::split_paths)
        .is_some_and(|mut paths| paths.any(|path| path == dir))
}

fn skill_paths(home: &Path) -> [(&'static str, PathBuf); 4] {
    [
        (
            "Codex and OpenCode",
            home.join(".agents/skills/hird/SKILL.md"),
        ),
        ("Claude Code", home.join(".claude/skills/hird/SKILL.md")),
        ("GitHub Copilot", home.join(".copilot/skills/hird/SKILL.md")),
        ("the Gemini CLI", home.join(".gemini/skills/hird/SKILL.md")),
    ]
}

fn install_skill_at(platform: &str, path: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(SKILL) {
        writeln!(
            out,
            "hird skill for {platform} is already installed at {}",
            path.display()
        )?;
        return Ok(());
    }

    let parent = path
        .parent()
        .context("the hird skill destination has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    std::fs::write(path, SKILL).with_context(|| format!("writing {}", path.display()))?;
    writeln!(
        out,
        "installed hird skill for {platform} at {}",
        path.display()
    )?;
    Ok(())
}

/// Where `hird --install-usage-hook` can put the token-usage hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum UsageHookTarget {
    /// Claude Code: a PreToolUse hook in ~/.claude/settings.json.
    #[value(name = "claude-code")]
    ClaudeCode,
    /// Codex: a PreToolUse hook in ~/.codex/hooks.json.
    Codex,
    /// The Gemini CLI: a BeforeTool hook in ~/.gemini/settings.json.
    Gemini,
    /// OpenCode: a plugin in ~/.config/opencode/plugins/.
    #[value(name = "opencode")]
    OpenCode,
    /// GitHub Copilot: not supported; says why.
    Copilot,
}

/// The file name of the OpenCode plugin, and the line that marks it as ours.
const OPENCODE_PLUGIN_FILE: &str = "hird-usage.js";
const OPENCODE_PLUGIN_MARK: &str = "// hird token-usage plugin for OpenCode.";

/// Install the token-usage hook for `target`. Opt-in: nothing else installs
/// it.
pub fn install_usage_hook(target: UsageHookTarget, out: &mut impl Write) -> anyhow::Result<()> {
    let home = home_dir()?;
    let binary = shell_quote(&this_binary());
    match target {
        UsageHookTarget::ClaudeCode => {
            let path = home.join(".claude/settings.json");
            let hook = json_hook(Harness::ClaudeCode, &binary);
            if install_json_hook_at(&path, Harness::ClaudeCode, hook, out)? {
                writeln!(
                    out,
                    "  Claude Code now adds input_tokens and output_tokens to hird's task_update,"
                )?;
                writeln!(
                    out,
                    "  task_complete and task_fail calls. It makes no permission decision."
                )?;
            }
        }
        UsageHookTarget::Codex => {
            let dir = codex_home(&home);
            refuse_codex_inline_hooks(&dir.join("config.toml"), &binary)?;
            let path = dir.join("hooks.json");
            let hook = json_hook(Harness::Codex, &binary);
            if install_json_hook_at(&path, Harness::Codex, hook, out)? {
                writeln!(
                    out,
                    "  Codex asks you to review and trust the new hook the next time it starts."
                )?;
                writeln!(
                    out,
                    "  Codex accepts changed arguments only together with an approval, so once"
                )?;
                writeln!(
                    out,
                    "  trusted the hook also approves hird's task_update, task_complete and"
                )?;
                writeln!(out, "  task_fail calls whenever it adds usage to them.")?;
            }
        }
        UsageHookTarget::Gemini => {
            let path = home.join(".gemini/settings.json");
            let hook = json_hook(Harness::Gemini, &binary);
            if install_json_hook_at(&path, Harness::Gemini, hook, out)? {
                writeln!(
                    out,
                    "  The Gemini CLI now adds input_tokens and output_tokens to hird's"
                )?;
                writeln!(
                    out,
                    "  task_update, task_complete and task_fail calls. It makes no permission decision."
                )?;
            }
        }
        UsageHookTarget::OpenCode => {
            let path = opencode_plugin_path();
            install_opencode_plugin_at(&path, out)?;
        }
        UsageHookTarget::Copilot => anyhow::bail!("{COPILOT_UNSUPPORTED}"),
    }
    Ok(())
}

/// Remove the token-usage hook for `target`.
pub fn uninstall_usage_hook(target: UsageHookTarget, out: &mut impl Write) -> anyhow::Result<()> {
    let home = home_dir()?;
    match target {
        UsageHookTarget::ClaudeCode => uninstall_json_hook_at(
            &home.join(".claude/settings.json"),
            Harness::ClaudeCode,
            out,
        ),
        UsageHookTarget::Codex => {
            uninstall_json_hook_at(&codex_home(&home).join("hooks.json"), Harness::Codex, out)
        }
        UsageHookTarget::Gemini => {
            uninstall_json_hook_at(&home.join(".gemini/settings.json"), Harness::Gemini, out)
        }
        UsageHookTarget::OpenCode => uninstall_opencode_plugin_at(&opencode_plugin_path(), out),
        UsageHookTarget::Copilot => {
            writeln!(out, "no hird token-usage hook exists for Copilot")?;
            Ok(())
        }
    }
}

const COPILOT_UNSUPPORTED: &str = "Copilot has no token-usage hook. Its pre-tool hooks can \
change a call's arguments, but neither the Copilot CLI nor VS Code gives a hook anywhere \
documented to read the session's token counts. Copilot agents can still pass input_tokens \
and output_tokens themselves when they have real figures.";

fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
}

fn opencode_plugin_path() -> PathBuf {
    crate::identity::config_dir()
        .join("opencode/plugins")
        .join(OPENCODE_PLUGIN_FILE)
}

/// Codex warns when one config folder declares hooks both inline in
/// `config.toml` and in `hooks.json`. Where the human already keeps them
/// inline, hand them the entry to add there instead of creating that clash.
fn refuse_codex_inline_hooks(config: &Path, binary: &str) -> anyhow::Result<()> {
    let Ok(text) = std::fs::read_to_string(config) else {
        return Ok(());
    };
    let Ok(table) = text.parse::<toml::Table>() else {
        return Ok(());
    };
    if !table.contains_key("hooks") {
        return Ok(());
    }
    anyhow::bail!(
        "{} already declares [hooks], and Codex warns when hooks.json is used beside it. \
         Add this to it instead:\n\n\
         [[hooks.PreToolUse]]\n\
         matcher = {}\n\
         [[hooks.PreToolUse.hooks]]\n\
         type = \"command\"\n\
         command = {}\n\
         timeout = 10\n",
        config.display(),
        toml::Value::String(Harness::Codex.matcher().into()),
        toml::Value::String(format!("{binary} hook {}", Harness::Codex.subcommand())),
    )
}

fn this_binary() -> String {
    std::env::current_exe()
        .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "hird".to_string())
}

/// `path` as one shell word.
fn shell_quote(path: &str) -> String {
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+:".contains(c))
    {
        return path.to_string();
    }
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// The matcher group registering `harness`'s hook, run by `binary`.
fn json_hook(harness: Harness, binary: &str) -> serde_json::Value {
    let command = format!("{binary} hook {}", harness.subcommand());
    let handler = match harness {
        // The Gemini CLI counts its timeout in milliseconds and names hooks.
        Harness::Gemini => serde_json::json!({
            "type": "command", "name": "hird-usage", "command": command, "timeout": 10_000,
        }),
        Harness::ClaudeCode | Harness::Codex => serde_json::json!({
            "type": "command", "command": command, "timeout": 10,
        }),
    };
    serde_json::json!({"matcher": harness.matcher(), "hooks": [handler]})
}

/// The settings file as a JSON object, an empty one if it does not exist.
/// Anything else is refused: rewriting a file we could not read would lose
/// whatever the human had in it.
fn read_settings(path: &Path) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Default::default());
    }
    match serde_json::from_str(&text) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => anyhow::bail!("{} is not a JSON object; leaving it alone", path.display()),
        Err(e) => anyhow::bail!(
            "{} is not valid JSON ({e}); leaving it alone",
            path.display()
        ),
    }
}

fn write_settings(
    path: &Path,
    settings: serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(settings))? + "\n";
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Whether a handler is one of hird's usage hooks, for any harness.
fn is_usage_hook(handler: &serde_json::Value) -> bool {
    let Some(command) = handler.get("command").and_then(serde_json::Value::as_str) else {
        return false;
    };
    [Harness::ClaudeCode, Harness::Codex, Harness::Gemini]
        .iter()
        .any(|h| {
            command
                .trim_end()
                .ends_with(&format!("hook {}", h.subcommand()))
        })
}

/// Drop every hird usage-hook handler from `event`, and any matcher group
/// left with no handlers. Returns how many handlers went.
fn remove_usage_hooks(
    settings: &mut serde_json::Map<String, serde_json::Value>,
    event: &str,
) -> usize {
    let Some(groups) = settings
        .get_mut("hooks")
        .and_then(|h| h.get_mut(event))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return 0;
    };
    let mut removed = 0;
    groups.retain_mut(|group| {
        let Some(handlers) = group
            .get_mut("hooks")
            .and_then(serde_json::Value::as_array_mut)
        else {
            return true;
        };
        let before = handlers.len();
        handlers.retain(|h| !is_usage_hook(h));
        removed += before - handlers.len();
        !(before > 0 && handlers.is_empty())
    });
    removed
}

/// Add `entry` under `hooks.<event>` in the JSON file at `path`, replacing
/// any hird usage hook already there. Returns whether the file changed.
fn install_json_hook_at(
    path: &Path,
    harness: Harness,
    entry: serde_json::Value,
    out: &mut impl Write,
) -> anyhow::Result<bool> {
    let event = harness.event();
    let mut settings = read_settings(path)?;
    let already = settings
        .get("hooks")
        .and_then(|h| h.get(event))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|groups| groups.contains(&entry));
    if already {
        writeln!(
            out,
            "hird token-usage hook is already installed in {}",
            path.display()
        )?;
        return Ok(false);
    }
    remove_usage_hooks(&mut settings, event);
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        anyhow::bail!(
            "`hooks` in {} is not an object; leaving it alone",
            path.display()
        );
    };
    let groups = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
    let Some(groups) = groups.as_array_mut() else {
        anyhow::bail!(
            "`hooks.{event}` in {} is not a list; leaving it alone",
            path.display()
        );
    };
    groups.push(entry);
    write_settings(path, settings)?;
    writeln!(out, "installed hird token-usage hook in {}", path.display())?;
    Ok(true)
}

fn uninstall_json_hook_at(
    path: &Path,
    harness: Harness,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    if !path.exists() {
        writeln!(
            out,
            "no hird token-usage hook to remove ({} does not exist)",
            path.display()
        )?;
        return Ok(());
    }
    let mut settings = read_settings(path)?;
    if remove_usage_hooks(&mut settings, harness.event()) == 0 {
        writeln!(out, "no hird token-usage hook in {}", path.display())?;
        return Ok(());
    }
    write_settings(path, settings)?;
    writeln!(out, "removed hird token-usage hook from {}", path.display())?;
    Ok(())
}

fn is_our_plugin(text: &str) -> bool {
    text.starts_with(OPENCODE_PLUGIN_MARK)
}

fn install_opencode_plugin_at(path: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    match std::fs::read_to_string(path) {
        Ok(text) if text == OPENCODE_PLUGIN => {
            writeln!(
                out,
                "hird token-usage plugin for OpenCode is already installed at {}",
                path.display()
            )?;
            return Ok(());
        }
        Ok(text) if !is_our_plugin(&text) => anyhow::bail!(
            "{} exists and was not written by hird; leaving it alone",
            path.display()
        ),
        _ => {}
    }
    let parent = path
        .parent()
        .context("the OpenCode plugin destination has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    std::fs::write(path, OPENCODE_PLUGIN).with_context(|| format!("writing {}", path.display()))?;
    writeln!(
        out,
        "installed hird token-usage plugin for OpenCode at {}",
        path.display()
    )?;
    writeln!(
        out,
        "  OpenCode loads it at its next start and adds input_tokens and output_tokens"
    )?;
    writeln!(
        out,
        "  to hird's task_update, task_complete and task_fail calls."
    )?;
    Ok(())
}

fn uninstall_opencode_plugin_at(path: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    match std::fs::read_to_string(path) {
        Err(_) => writeln!(
            out,
            "no hird token-usage plugin to remove ({} does not exist)",
            path.display()
        )?,
        Ok(text) if !is_our_plugin(&text) => anyhow::bail!(
            "{} was not written by hird; leaving it alone",
            path.display()
        ),
        Ok(_) => {
            std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
            writeln!(
                out,
                "removed hird token-usage plugin from {}",
                path.display()
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_install_copies_and_refreshes_a_standalone_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("target/release/hird");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "first build").unwrap();
        let home = dir.path().join("home");
        let target = home.join(".local/bin/hird");
        let mut out = Vec::new();

        install_binary_from(&source, &home, None, &mut out).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first build");
        assert!(String::from_utf8_lossy(&out).contains("not on your PATH"));

        std::fs::write(&source, "second build").unwrap();
        out.clear();
        let path = std::env::join_paths([home.join(".local/bin")]).unwrap();
        install_binary_from(&source, &home, Some(&path), &mut out).unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "second build");
        assert!(!String::from_utf8_lossy(&out).contains("not on your PATH"));
    }

    #[test]
    fn binary_install_refuses_to_overwrite_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::write(&source, "binary").unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".local/bin/hird")).unwrap();

        let err = install_binary_from(&source, &home, None, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("it is a directory"), "{err:#}");
    }

    #[test]
    fn binary_install_is_a_no_op_when_run_from_the_installed_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join(".local/bin/hird");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "binary").unwrap();
        let source = source.canonicalize().unwrap();
        let mut out = Vec::new();

        install_binary_from(&source, dir.path(), None, &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("already installed"));
    }

    #[test]
    fn skill_install_is_idempotent_and_refreshes_old_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/hird/SKILL.md");
        let mut out = Vec::new();

        install_skill_at("test agent", &path, &mut out).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SKILL);
        assert!(String::from_utf8_lossy(&out).contains("installed hird skill"));

        out.clear();
        install_skill_at("test agent", &path, &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("already installed"));

        std::fs::write(&path, "an older bundled skill").unwrap();
        install_skill_at("test agent", &path, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), SKILL);
    }

    #[test]
    fn skill_targets_cover_every_harness_that_reads_a_skill_directory() {
        let home = Path::new("/home/developer");
        assert_eq!(
            skill_paths(home),
            [
                (
                    "Codex and OpenCode",
                    home.join(".agents/skills/hird/SKILL.md"),
                ),
                ("Claude Code", home.join(".claude/skills/hird/SKILL.md"),),
                ("GitHub Copilot", home.join(".copilot/skills/hird/SKILL.md"),),
                ("the Gemini CLI", home.join(".gemini/skills/hird/SKILL.md"),),
            ]
        );
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn usage_hook_install_keeps_what_was_there_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"model": "x", "hooks": {"PreToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": "audit"}]}
            ]}}"#,
        )
        .unwrap();
        let h = Harness::ClaudeCode;
        let mut out = Vec::new();
        assert!(install_json_hook_at(&path, h, json_hook(h, "/bin/hird"), &mut out).unwrap());
        assert!(!install_json_hook_at(&path, h, json_hook(h, "/bin/hird"), &mut out).unwrap());
        assert!(String::from_utf8_lossy(&out).contains("already installed"));

        let settings = read_json(&path);
        assert_eq!(settings["model"], "x");
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["matcher"], "Bash");
        assert_eq!(pre[1]["matcher"], h.matcher());
        assert_eq!(pre[1]["hooks"][0]["command"], "/bin/hird hook claude-usage");

        // A binary that moved replaces the old entry rather than adding one.
        install_json_hook_at(&path, h, json_hook(h, "/new/hird"), &mut Vec::new()).unwrap();
        let settings = read_json(&path);
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[1]["hooks"][0]["command"], "/new/hird hook claude-usage");

        uninstall_json_hook_at(&path, h, &mut Vec::new()).unwrap();
        let settings = read_json(&path);
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0]["matcher"], "Bash");
    }

    #[test]
    fn usage_hook_install_creates_settings_and_refuses_a_file_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude/settings.json");
        let h = Harness::ClaudeCode;
        install_json_hook_at(&path, h, json_hook(h, "hird"), &mut Vec::new()).unwrap();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("claude-usage"));

        std::fs::write(&path, "{ not json").unwrap();
        let err =
            install_json_hook_at(&path, h, json_hook(h, "hird"), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("leaving it alone"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn gemini_gets_a_named_before_tool_hook_timed_in_milliseconds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".gemini/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"mcpServers": {"hird": {"command": "hird"}}}"#).unwrap();
        let h = Harness::Gemini;
        install_json_hook_at(&path, h, json_hook(h, "hird"), &mut Vec::new()).unwrap();
        let settings = read_json(&path);
        assert_eq!(settings["mcpServers"]["hird"]["command"], "hird");
        let group = &settings["hooks"]["BeforeTool"][0];
        assert_eq!(group["matcher"], "mcp_.*_task_(update|complete|fail)");
        assert_eq!(group["hooks"][0]["name"], "hird-usage");
        assert_eq!(group["hooks"][0]["timeout"], 10_000);
        assert_eq!(group["hooks"][0]["command"], "hird hook gemini-usage");
        uninstall_json_hook_at(&path, h, &mut Vec::new()).unwrap();
        assert!(read_json(&path)["hooks"]["BeforeTool"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn codex_inline_hooks_get_the_entry_to_paste_instead_of_a_clash() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        refuse_codex_inline_hooks(&config, "hird").unwrap();
        std::fs::write(&config, "model = \"m\"\n").unwrap();
        refuse_codex_inline_hooks(&config, "hird").unwrap();
        std::fs::write(&config, "[[hooks.Stop]]\nmatcher = \"\"\n").unwrap();
        let err = refuse_codex_inline_hooks(&config, "/bin/hird").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("[[hooks.PreToolUse]]"), "{text}");
        assert!(text.contains("\"/bin/hird hook codex-usage\""), "{text}");
        // The snippet it hands over is itself valid TOML.
        let snippet = text.split_once("instead:\n\n").unwrap().1;
        snippet.parse::<toml::Table>().unwrap();
    }

    #[test]
    fn the_opencode_plugin_is_written_refreshed_and_removed_but_never_a_strangers_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode/plugins/hird-usage.js");
        let mut out = Vec::new();
        install_opencode_plugin_at(&path, &mut out).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OPENCODE_PLUGIN);
        install_opencode_plugin_at(&path, &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("already installed"));

        std::fs::write(&path, format!("{OPENCODE_PLUGIN_MARK}\n// older")).unwrap();
        install_opencode_plugin_at(&path, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OPENCODE_PLUGIN);

        uninstall_opencode_plugin_at(&path, &mut Vec::new()).unwrap();
        assert!(!path.exists());

        std::fs::write(&path, "export default {}").unwrap();
        assert!(install_opencode_plugin_at(&path, &mut Vec::new()).is_err());
        assert!(uninstall_opencode_plugin_at(&path, &mut Vec::new()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "export default {}");
    }

    #[test]
    fn a_binary_path_with_spaces_is_one_shell_word() {
        assert_eq!(shell_quote("/usr/bin/hird"), "/usr/bin/hird");
        assert_eq!(shell_quote("/My Tools/hird"), "'/My Tools/hird'");
        assert_eq!(shell_quote("/a'b/hird"), "'/a'\\''b/hird'");
    }
}
