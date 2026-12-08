//! Self-installation helpers for the hird binary, agent skill, and the
//! optional Claude Code token-usage hook.
//!
//! The binary is copied rather than symlinked, following dyad's installer: the
//! installed command remains usable if the checkout or target directory moves.
//! Re-running `--install` refreshes that standalone snapshot.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;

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

/// The subcommand the usage hook runs; also how an installed entry is
/// recognised, so reinstalling refreshes it and uninstalling finds it.
const USAGE_HOOK_ARGS: &str = "hook claude-usage";

/// Install the token-usage hook into Claude Code's user settings. Opt-in:
/// nothing else installs it.
pub fn install_usage_hook(out: &mut impl Write) -> anyhow::Result<()> {
    let path = claude_settings_path(&home_dir()?);
    let command = format!("{} {USAGE_HOOK_ARGS}", shell_quote(&this_binary()));
    install_usage_hook_at(&path, &command, out)
}

/// Remove the token-usage hook from Claude Code's user settings.
pub fn uninstall_usage_hook(out: &mut impl Write) -> anyhow::Result<()> {
    uninstall_usage_hook_at(&claude_settings_path(&home_dir()?), out)
}

fn claude_settings_path(home: &Path) -> PathBuf {
    home.join(".claude/settings.json")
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

fn is_usage_hook(handler: &serde_json::Value) -> bool {
    handler
        .get("command")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|c| c.trim_end().ends_with(USAGE_HOOK_ARGS))
}

/// Drop every hird usage-hook handler from `PreToolUse`, and any matcher
/// group left with no handlers. Returns how many handlers went.
fn remove_usage_hooks(settings: &mut serde_json::Map<String, serde_json::Value>) -> usize {
    let Some(groups) = settings
        .get_mut("hooks")
        .and_then(|h| h.get_mut("PreToolUse"))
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

fn install_usage_hook_at(path: &Path, command: &str, out: &mut impl Write) -> anyhow::Result<()> {
    let mut settings = read_settings(path)?;
    let entry = serde_json::json!({
        "matcher": crate::usage_hook::MATCHER,
        "hooks": [{"type": "command", "command": command, "timeout": 10}],
    });
    let already = settings
        .get("hooks")
        .and_then(|h| h.get("PreToolUse"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|groups| groups.contains(&entry));
    if already {
        writeln!(
            out,
            "hird token-usage hook is already installed in {}",
            path.display()
        )?;
        return Ok(());
    }
    remove_usage_hooks(&mut settings);
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        anyhow::bail!(
            "`hooks` in {} is not an object; leaving it alone",
            path.display()
        );
    };
    let pre = hooks
        .entry("PreToolUse")
        .or_insert_with(|| serde_json::json!([]));
    let Some(pre) = pre.as_array_mut() else {
        anyhow::bail!(
            "`hooks.PreToolUse` in {} is not a list; leaving it alone",
            path.display()
        );
    };
    pre.push(entry);
    write_settings(path, settings)?;
    writeln!(out, "installed hird token-usage hook in {}", path.display())?;
    writeln!(
        out,
        "  Claude Code now adds input_tokens and output_tokens to hird's task_update,"
    )?;
    writeln!(
        out,
        "  task_complete and task_fail calls. Remove it with: hird --uninstall-usage-hook"
    )?;
    Ok(())
}

fn uninstall_usage_hook_at(path: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    if !path.exists() {
        writeln!(
            out,
            "no hird token-usage hook to remove ({} does not exist)",
            path.display()
        )?;
        return Ok(());
    }
    let mut settings = read_settings(path)?;
    if remove_usage_hooks(&mut settings) == 0 {
        writeln!(out, "no hird token-usage hook in {}", path.display())?;
        return Ok(());
    }
    write_settings(path, settings)?;
    writeln!(out, "removed hird token-usage hook from {}", path.display())?;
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
        let mut out = Vec::new();
        install_usage_hook_at(&path, "/bin/hird hook claude-usage", &mut out).unwrap();
        install_usage_hook_at(&path, "/bin/hird hook claude-usage", &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("already installed"));

        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(settings["model"], "x");
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["matcher"], "Bash");
        assert_eq!(pre[1]["matcher"], crate::usage_hook::MATCHER);
        assert_eq!(pre[1]["hooks"][0]["command"], "/bin/hird hook claude-usage");

        // A binary that moved replaces the old entry rather than adding one.
        install_usage_hook_at(&path, "/new/hird hook claude-usage", &mut Vec::new()).unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[1]["hooks"][0]["command"], "/new/hird hook claude-usage");

        uninstall_usage_hook_at(&path, &mut Vec::new()).unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0]["matcher"], "Bash");
    }

    #[test]
    fn usage_hook_install_creates_settings_and_refuses_a_file_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude/settings.json");
        install_usage_hook_at(&path, "hird hook claude-usage", &mut Vec::new()).unwrap();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("claude-usage"));

        std::fs::write(&path, "{ not json").unwrap();
        let err =
            install_usage_hook_at(&path, "hird hook claude-usage", &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("leaving it alone"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn a_binary_path_with_spaces_is_one_shell_word() {
        assert_eq!(shell_quote("/usr/bin/hird"), "/usr/bin/hird");
        assert_eq!(shell_quote("/My Tools/hird"), "'/My Tools/hird'");
        assert_eq!(shell_quote("/a'b/hird"), "'/a'\\''b/hird'");
    }
}
