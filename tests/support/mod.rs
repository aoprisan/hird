//! Shared helpers for the integration tests, which drive the real binary.
//!
//! Each test binary includes this module, so not every helper is used by
//! every one of them.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use serde_json::{json, Value};
use tempfile::TempDir;

/// A scratch home + project + database for one test.
pub struct Sandbox {
    pub dir: TempDir,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        Sandbox { dir }
    }

    pub fn db(&self) -> PathBuf {
        self.dir.path().join("hird.db")
    }

    pub fn project(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    /// A command with the environment pinned so tests never touch the real
    /// user's config or data directories.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(bin());
        cmd.current_dir(self.project())
            .env_remove("HIRD_HARNESS")
            .env_remove("HIRD_MODEL")
            .env_remove("CODEX_HOME")
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("HIRD_DB", self.db())
            .env("HIRD_PROJECT", self.project());
        cmd
    }

    /// The command that starts the MCP server, ready for its flags.
    ///
    /// `HIRD_MCP_BIN` names another implementation of `hird mcp` to put
    /// through the same tests, such as the one in `blood/`. Everything else
    /// still runs the Rust binary, which also creates the database: the other
    /// server only ever opens one that exists.
    pub fn mcp_command(&self) -> Command {
        let mut cmd = self.command();
        if let Some(other) = std::env::var_os("HIRD_MCP_BIN") {
            self.run(&["ls"]);
            let mut swapped = Command::new(other);
            swapped.current_dir(self.project());
            for (name, value) in cmd.get_envs() {
                match value {
                    Some(value) => swapped.env(name, value),
                    None => swapped.env_remove(name),
                };
            }
            cmd = swapped;
        }
        cmd.arg("mcp");
        cmd
    }

    /// Run a `hird` subcommand and require success.
    pub fn run(&self, args: &[&str]) -> String {
        let output = self.command().args(args).output().expect("spawn hird");
        assert!(
            output.status.success(),
            "hird {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf-8 stdout")
    }

    /// Run a `hird` subcommand and require failure, returning stderr.
    pub fn run_failing(&self, args: &[&str]) -> String {
        let output: Output = self.command().args(args).output().expect("spawn hird");
        assert!(
            !output.status.success(),
            "hird {args:?} unexpectedly succeeded"
        );
        String::from_utf8(output.stderr).expect("utf-8 stderr")
    }

    /// Write a config file into the sandbox's XDG config home.
    pub fn write_config(&self, contents: &str) {
        let dir = self.dir.path().join("config").join("hird");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), contents).unwrap();
    }

    /// Turn the sandbox project into a git repository with one commit, so the
    /// witness has something to watch. Without this a sandbox is a plain
    /// directory and witnessing stays off, which is also a case worth testing.
    pub fn git_init(&self) {
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@example.com"][..],
            &["config", "user.name", "t"][..],
        ] {
            self.git(args);
        }
        self.write_file("README.md", "# sandbox\n");
        self.write_file("src/config.rs", "// config\n");
        self.commit("initial");
    }

    pub fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(self.project())
            .output()
            .expect("git must be runnable in tests");
        assert!(
            out.status.success(),
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// Write a file inside the project, creating parent directories.
    pub fn write_file(&self, rel: &str, contents: &str) {
        let path = self.project().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
}

/// Path to the binary under test, as produced by cargo for this test run.
///
/// Cargo hands integration tests the path of every binary in the package.
/// Guessing it from where the test executable sits stopped working when
/// cargo moved test executables out of `target/<profile>/deps`.
pub fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hird"))
}

/// Assert a path exists, with a message naming it.
pub fn assert_exists(path: &Path) {
    assert!(path.exists(), "{} does not exist", path.display());
}

/// How a session opens, and therefore what every later request has to carry.
#[derive(Clone, Copy)]
pub enum Lifecycle {
    /// `initialize` first; the negotiated state lives in the connection.
    Handshake(&'static str),
    /// MCP 2026-07-28: no handshake, and `_meta` on every request instead.
    Stateless(&'static str),
    /// Nothing is sent or added for you. For tests about opening a connection.
    Raw,
}

/// A live `hird mcp` subprocess.
pub struct McpSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    lifecycle: Lifecycle,
}

/// The `_meta` a 2026-07-28 request must carry in place of a handshake.
pub fn request_meta(client: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": client, "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// The name a test client gives for itself in `clientInfo`.
pub const CLIENT_NAME: &str = "integration-test";

impl McpSession {
    pub fn start(sandbox: &Sandbox, harness: &str) -> McpSession {
        McpSession::spawn(sandbox, Some(harness), Lifecycle::Handshake(CLIENT_NAME))
    }

    /// A session whose registration advertises capability labels.
    pub fn start_capable(sandbox: &Sandbox, harness: &str, capabilities: &str) -> McpSession {
        McpSession::spawn_capable(
            sandbox,
            Some(harness),
            Lifecycle::Handshake(CLIENT_NAME),
            Some(capabilities),
            None,
        )
    }

    /// A session whose attributes are given on the command line rather than
    /// in the environment — the arrangement an SSH forced command uses, where
    /// the far end does not get to say who it is.
    pub fn start_with_flags(sandbox: &Sandbox, flags: &[&str]) -> McpSession {
        let mut command = sandbox.mcp_command();
        for flag in flags {
            command.arg(flag);
        }
        McpSession::from_command(command, Lifecycle::Handshake(CLIENT_NAME))
    }

    /// A session on a queue more than one person files into: the registration
    /// names the harness and the human it is acting for.
    pub fn start_as(sandbox: &Sandbox, harness: &str, principal: &str) -> McpSession {
        McpSession::spawn_capable(
            sandbox,
            Some(harness),
            Lifecycle::Handshake(CLIENT_NAME),
            None,
            Some(principal),
        )
    }

    /// A session started the way a harness that forgot to set `HIRD_HARNESS`
    /// starts one.
    /// A session that says which model it runs, the way `HIRD_MODEL` does.
    pub fn start_running(sandbox: &Sandbox, harness: &str, model: &str) -> McpSession {
        let mut command = sandbox.mcp_command();
        command
            .env("HIRD_HARNESS", harness)
            .env("HIRD_MODEL", model);
        McpSession::from_command(command, Lifecycle::Handshake(CLIENT_NAME))
    }

    pub fn start_unnamed(sandbox: &Sandbox) -> McpSession {
        McpSession::spawn(sandbox, None, Lifecycle::Handshake(CLIENT_NAME))
    }

    /// A session with neither `HIRD_HARNESS` nor a client willing to name
    /// itself: the last case in which hird has to invent an identity.
    pub fn start_anonymous(sandbox: &Sandbox) -> McpSession {
        McpSession::spawn(sandbox, None, Lifecycle::Handshake(""))
    }

    /// A 2026-07-28 session: no `initialize`, every request self-contained.
    pub fn start_stateless(sandbox: &Sandbox, harness: Option<&str>) -> McpSession {
        McpSession::spawn(sandbox, harness, Lifecycle::Stateless(CLIENT_NAME))
    }

    /// A 2026-07-28 session whose client names itself something in particular.
    pub fn start_stateless_as(sandbox: &Sandbox, client: &'static str) -> McpSession {
        McpSession::spawn(sandbox, None, Lifecycle::Stateless(client))
    }

    /// A subprocess that has been sent nothing at all, so a test can say
    /// exactly what the first message on the connection is.
    pub fn start_raw(sandbox: &Sandbox) -> McpSession {
        McpSession::spawn(sandbox, Some("claude-code"), Lifecycle::Raw)
    }

    fn spawn(sandbox: &Sandbox, harness: Option<&str>, lifecycle: Lifecycle) -> McpSession {
        McpSession::spawn_capable(sandbox, harness, lifecycle, None, None)
    }

    fn spawn_capable(
        sandbox: &Sandbox,
        harness: Option<&str>,
        lifecycle: Lifecycle,
        capabilities: Option<&str>,
        principal: Option<&str>,
    ) -> McpSession {
        let mut command = sandbox.mcp_command();
        if let Some(harness) = harness {
            command.env("HIRD_HARNESS", harness);
        }
        if let Some(capabilities) = capabilities {
            command.env("HIRD_CAPABILITIES", capabilities);
        }
        if let Some(principal) = principal {
            command.env("HIRD_IDENTITY", principal);
        }
        McpSession::from_command(command, lifecycle)
    }

    /// Drive an already-configured `hird mcp` command as a session.
    pub fn from_command(mut command: Command, lifecycle: Lifecycle) -> McpSession {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hird mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut session = McpSession {
            child,
            stdin,
            stdout,
            next_id: 0,
            lifecycle,
        };
        if let Lifecycle::Handshake(client) = session.lifecycle {
            session.initialize_as(client);
        }
        session
    }

    pub fn send(&mut self, message: &Value) {
        let line = serde_json::to_string(message).unwrap();
        writeln!(self.stdin, "{line}").expect("write to hird mcp");
        self.stdin.flush().expect("flush");
    }

    /// Read lines until one carries the id we are waiting for.
    pub fn read_response(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            let read = self
                .stdout
                .read_line(&mut line)
                .expect("read from hird mcp");
            assert!(read > 0, "hird mcp closed stdout while awaiting id {id}");
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|e| panic!("not JSON-RPC: {line:?} ({e})"));
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
            // Notifications and unrelated traffic are ignored.
        }
    }

    /// Send a request, adding whatever this session's lifecycle requires.
    ///
    /// A stateless session has no negotiated state to lean on, so every
    /// request carries the protocol version and the client's own name.
    pub fn request(&mut self, method: &str, mut params: Value) -> Value {
        if let Lifecycle::Stateless(client) = self.lifecycle {
            params["_meta"] = request_meta(client);
        }
        self.request_verbatim(method, params)
    }

    /// Send a request exactly as given, adding nothing.
    pub fn request_verbatim(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        self.read_response(id)
    }

    pub fn initialize(&mut self) -> Value {
        self.initialize_as("integration-test")
    }

    pub fn initialize_as(&mut self, client: &str) -> Value {
        let response = self.request_verbatim(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": client, "version": "0"},
            }),
        );
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        response
    }

    /// Call a tool and return the parsed JSON of its text content.
    pub fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(error) = response.get("error") {
            panic!("{name} returned a protocol error: {error}");
        }
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} returned no text content: {result}"))
            .to_string();
        if result["isError"].as_bool().unwrap_or(false) {
            return Err(text);
        }
        Ok(serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{name} result is not JSON: {text:?} ({e})")))
    }

    /// Claim a task, with whatever it was filed as expecting to touch.
    ///
    /// The shortcut most tests want: they need a live lease held by a real
    /// session, not a particular claim payload.
    pub fn claim(&mut self, seq: i64) -> Value {
        self.call("task_claim", json!({"seq": seq})).expect("claim")
    }

    pub fn shutdown(mut self) {
        drop(self.stdin);
        let _ = self.child.wait();
    }

    /// Wait for the subprocess to end on its own, and return what it said on
    /// the way out. Used where hird refuses a connection rather than serving it.
    pub fn wait_for_exit(mut self) -> String {
        use std::io::Read;

        drop(self.stdin);
        let _ = self.child.wait().expect("wait for hird mcp");
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        stderr
    }
}
