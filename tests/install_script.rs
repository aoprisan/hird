//! Behavior of the release-build/install/clean shell wrapper.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn executable(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_script(install_exit: i32) -> (std::process::Output, String) {
    let dir = tempfile::tempdir().unwrap();
    let (output, calls) = run_script_in(dir.path(), install_exit, &["--install-skill"]);
    (output, calls)
}

fn run_script_in(dir: &Path, install_exit: i32, args: &[&str]) -> (std::process::Output, String) {
    let bin = dir.join("bin");
    let target = dir.join("target");
    let log = dir.join("calls");
    std::fs::create_dir_all(target.join("release")).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    executable(
        &bin.join("cargo"),
        "#!/bin/sh\nprintf 'cargo:%s\\n' \"$*\" >> \"$HIRD_INSTALL_TEST_LOG\"\n",
    );
    executable(
        &target.join("release/hird"),
        &format!(
            "#!/bin/sh\nprintf 'hird:%s\\n' \"$*\" >> \"$HIRD_INSTALL_TEST_LOG\"\nexit {install_exit}\n"
        ),
    );
    executable(
        &target.join("release/hird-server"),
        "#!/bin/sh\necho server\n",
    );

    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let output = Command::new("bash")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh"))
        .args(args)
        .env("HOME", dir.join("home"))
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("CARGO_TARGET_DIR", &target)
        .env("HIRD_INSTALL_TEST_LOG", &log)
        .output()
        .unwrap();
    let calls = std::fs::read_to_string(log).unwrap();
    (output, calls)
}

#[test]
fn install_script_builds_installs_then_cleans() {
    let (output, calls) = run_script(0);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        calls,
        "cargo:build --release --locked\n\
         hird:--install --install-skill\n\
         cargo:clean --release --locked\n"
    );
}

#[test]
fn install_script_cleans_when_installation_fails() {
    let (output, calls) = run_script(7);
    assert_eq!(output.status.code(), Some(7));
    assert!(
        calls.ends_with("cargo:clean --release --locked\n"),
        "{calls}"
    );
}

#[test]
fn install_script_with_server_builds_and_installs_hird_server_too() {
    let dir = tempfile::tempdir().unwrap();
    let (output, calls) = run_script_in(dir.path(), 0, &["--server", "--install-skill"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        calls,
        "cargo:build --release --locked -p hird -p hird-server\n\
         hird:--install --install-skill\n\
         cargo:clean --release --locked\n",
        "--server is the script's own and is not forwarded to hird"
    );
    let server = dir.path().join("home/.local/bin/hird-server");
    let mode = std::fs::metadata(&server).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert!(!dir.path().join("home/.local/bin/.hird-server.new").exists());
}

#[test]
fn install_script_without_server_installs_no_server() {
    let dir = tempfile::tempdir().unwrap();
    let (output, _) = run_script_in(dir.path(), 0, &[]);
    assert!(output.status.success());
    assert!(!dir.path().join("home/.local/bin/hird-server").exists());
}
