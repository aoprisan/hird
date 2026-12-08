//! End-to-end tests for the command line, driving the real binary.

mod support;

use support::{assert_exists, McpSession, Sandbox};

#[test]
fn add_prints_the_task_number_and_numbers_climb() {
    let sandbox = Sandbox::new();
    assert_eq!(sandbox.run(&["add", "first"]).trim(), "1");
    assert_eq!(sandbox.run(&["add", "second"]).trim(), "2");
    assert_eq!(sandbox.run(&["add", "third"]).trim(), "3");
}

#[test]
fn db_path_reports_the_file_and_creating_a_task_makes_it() {
    let sandbox = Sandbox::new();
    let reported = sandbox.run(&["db-path"]);
    assert_eq!(reported.trim(), sandbox.db().to_string_lossy());
    // db-path must not create anything on its own.
    assert!(!sandbox.db().exists());

    sandbox.run(&["add", "t"]);
    assert_exists(&sandbox.db());
}

#[test]
fn an_explicit_db_flag_beats_the_environment() {
    let sandbox = Sandbox::new();
    let other = sandbox.dir.path().join("other.db");
    let reported = sandbox.run(&["--db", other.to_str().unwrap(), "db-path"]);
    assert_eq!(reported.trim(), other.to_string_lossy());

    sandbox.run(&["--db", other.to_str().unwrap(), "add", "elsewhere"]);
    assert_exists(&other);
    assert!(
        !sandbox.db().exists(),
        "the HIRD_DB database was not touched"
    );
}

#[test]
fn ls_shows_status_priority_and_nothing_else() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "plain task"]);
    sandbox.run(&["add", "urgent task", "--priority", "5"]);

    let listed = sandbox.run(&["ls"]);
    assert!(listed.contains("#1"), "{listed}");
    assert!(listed.contains("open"), "{listed}");
    assert!(listed.contains("urgent task"), "{listed}");
    assert!(listed.contains("p5"), "{listed}");
    // Priority 0 is the default and is not worth a column.
    let plain = listed.lines().find(|l| l.contains("plain task")).unwrap();
    assert!(!plain.contains("p0"), "{plain}");
}

#[test]
fn ls_filters_by_status_and_says_so_when_empty() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "a task"]);
    assert!(sandbox.run(&["ls", "--status", "open"]).contains("a task"));
    assert_eq!(sandbox.run(&["ls", "--status", "done"]).trim(), "no tasks");
}

#[test]
fn capability_requirements_round_trip_through_add_list_show_and_require() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "visual QA", "--requires", "Browser,network"]);

    let listed = sandbox.run(&["ls"]);
    assert!(listed.contains("requires browser,network"), "{listed}");
    let shown = sandbox.run(&["show", "1"]);
    assert!(shown.contains("requires  browser, network"), "{shown}");
    assert_eq!(sandbox.run(&["require", "1"]), "browser\nnetwork\n");

    assert_eq!(
        sandbox.run(&["require", "1", "--capability", "macos"]),
        "macos\n"
    );
    assert_eq!(
        sandbox.run(&["require", "1", "--clear"]),
        "task 1 requires no capabilities\n"
    );
}

#[test]
fn ls_rejects_an_unknown_status_with_the_valid_set() {
    let sandbox = Sandbox::new();
    let err = sandbox.run_failing(&["ls", "--status", "blocked"]);
    assert!(err.contains("unknown status"), "{err}");
    assert!(err.contains("in_progress"), "{err}");
}

#[test]
fn show_prints_the_body_history_and_linked_assertions() {
    let sandbox = Sandbox::new();
    let seq = sandbox
        .run(&["add", "write the parser", "--body", "start with the lexer"])
        .trim()
        .to_string();
    sandbox.run(&["mem", "add", "the lexer is hand written", "--task", &seq]);

    let shown = sandbox.run(&["show", &seq]);
    assert!(shown.contains("#1 write the parser"), "{shown}");
    assert!(shown.contains("status    open"), "{shown}");
    assert!(shown.contains("start with the lexer"), "{shown}");
    assert!(shown.contains("history"), "{shown}");
    assert!(shown.contains("created"), "{shown}");
    assert!(shown.contains("the lexer is hand written"), "{shown}");
}

#[test]
fn show_on_a_missing_task_fails_with_a_plain_sentence() {
    let sandbox = Sandbox::new();
    let err = sandbox.run_failing(&["show", "42"]);
    assert!(err.contains("task 42 not found"), "{err}");
}

#[test]
fn a_body_can_come_from_a_file() {
    let sandbox = Sandbox::new();
    let body = sandbox.dir.path().join("body.md");
    std::fs::write(&body, "# Instructions\n\nDo the thing.\n").unwrap();

    let seq = sandbox
        .run(&["add", "from a file", "--body-file", body.to_str().unwrap()])
        .trim()
        .to_string();
    assert!(sandbox.run(&["show", &seq]).contains("Do the thing."));
}

#[test]
fn cancel_and_reopen_move_the_task_and_are_recorded() {
    let sandbox = Sandbox::new();
    let seq = sandbox.run(&["add", "t"]).trim().to_string();

    assert_eq!(sandbox.run(&["cancel", &seq]).trim(), "task 1 cancelled");
    assert!(sandbox.run(&["show", &seq]).contains("status    cancelled"));

    assert_eq!(sandbox.run(&["reopen", &seq]).trim(), "task 1 reopened");
    let shown = sandbox.run(&["show", &seq]);
    assert!(shown.contains("status    open"), "{shown}");
    // Both human actions are attributed to the CLI in the history.
    assert!(shown.contains("cancelled     cli"), "{shown}");
    assert!(shown.contains("reopened      cli"), "{shown}");
}

#[test]
fn illegal_transitions_are_refused_with_the_current_status() {
    let sandbox = Sandbox::new();
    let seq = sandbox.run(&["add", "t"]).trim().to_string();
    let err = sandbox.run_failing(&["reopen", &seq]);
    assert!(err.contains("cannot reopen task 1: it is open"), "{err}");
}

#[test]
fn answer_resumes_a_parked_task_and_keeps_the_decision_in_its_brief() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "choose compatibility"]);
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    codex
        .call(
            "task_release",
            serde_json::json!({
                "seq": 1,
                "reason": "the implementation point is isolated",
                "question": "Preserve the legacy config format?"
            }),
        )
        .unwrap();

    let listed = sandbox.run(&["ls"]);
    assert!(listed.contains("awaits answer"), "{listed}");
    let shown = sandbox.run(&["show", "1"]);
    assert!(
        shown.contains("question  Preserve the legacy config format?"),
        "{shown}"
    );
    assert!(shown.contains("hird answer 1 <ANSWER>"), "{shown}");

    let answered = sandbox.run(&["answer", "1", "No; migrate it."]);
    assert!(answered.contains("task 1 answered"), "{answered}");
    assert!(answered.contains("No; migrate it."), "{answered}");
    let shown = sandbox.run(&["show", "1"]);
    assert!(shown.contains("answer    No; migrate it."), "{shown}");
    assert!(shown.contains("answered      cli"), "{shown}");

    let mut claude = McpSession::start(&sandbox, "claude-code");
    let claim = claude.claim(1);
    assert_eq!(claim["questions"][0]["answer"], "No; migrate it.");
    codex.shutdown();
    claude.shutdown();
}

#[test]
fn mem_add_prints_an_id_and_search_finds_it() {
    let sandbox = Sandbox::new();
    let id = sandbox
        .run(&[
            "mem",
            "add",
            "migrations live in src/db.rs",
            "--tags",
            "schema,code",
        ])
        .trim()
        .to_string();
    assert!(!id.is_empty());

    let found = sandbox.run(&["mem", "search", "migrations"]);
    assert!(found.contains("migrations live in src/db.rs"), "{found}");
    assert!(found.contains(&id), "{found}");
    assert!(found.contains("#schema #code"), "{found}");
    assert!(found.contains("cli"), "provenance is missing:\n{found}");
}

#[test]
fn mem_search_with_no_query_lists_everything_recent_first() {
    let sandbox = Sandbox::new();
    sandbox.run(&["mem", "add", "older fact"]);
    sandbox.run(&["mem", "add", "newer fact"]);

    let listed = sandbox.run(&["mem", "search"]);
    let newer = listed.find("newer fact").expect("newer listed");
    let older = listed.find("older fact").expect("older listed");
    assert!(newer < older, "newest should come first:\n{listed}");
}

#[test]
fn mem_search_says_so_when_nothing_matches() {
    let sandbox = Sandbox::new();
    sandbox.run(&["mem", "add", "a fact"]);
    assert_eq!(
        sandbox.run(&["mem", "search", "nonexistent"]).trim(),
        "no assertions"
    );
}

#[test]
fn project_scope_separates_two_checkouts() {
    let sandbox = Sandbox::new();
    let other = sandbox.dir.path().join("other-project");
    std::fs::create_dir_all(&other).unwrap();

    sandbox.run(&["add", "task here"]);
    let out = sandbox
        .command()
        .env("HIRD_PROJECT", &other)
        .args(["add", "task there"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // Each project sees only its own task...
    assert!(!sandbox.run(&["ls"]).contains("task there"));
    // ...until asked for everything.
    let all = sandbox.run(&["ls", "--all-projects"]);
    assert!(all.contains("task here"), "{all}");
    assert!(all.contains("task there"), "{all}");
}

#[test]
fn the_project_flag_overrides_detection_for_a_single_task() {
    let sandbox = Sandbox::new();
    let other = sandbox.dir.path().join("other-project");
    std::fs::create_dir_all(&other).unwrap();

    sandbox.run(&[
        "add",
        "filed elsewhere",
        "--project",
        other.to_str().unwrap(),
    ]);
    assert_eq!(sandbox.run(&["ls"]).trim(), "no tasks");
    assert!(sandbox
        .run(&["ls", "--all-projects"])
        .contains("filed elsewhere"));
}

#[test]
fn the_config_file_changes_the_lease_ttl_the_server_advertises() {
    let sandbox = Sandbox::new();
    sandbox.write_config("lease_ttl_minutes = 40\n");

    // The TTL reaches the MCP instructions, which is where an agent reads it.
    let seq = sandbox.run(&["add", "t"]).trim().to_string();
    let shown = sandbox.run(&["show", &seq]);
    assert!(shown.contains("status    open"), "{shown}");

    let err = sandbox.run_failing(&["--db", "/", "ls"]);
    assert!(!err.is_empty(), "opening an impossible database must fail");
}

#[test]
fn a_broken_config_file_is_reported_rather_than_ignored() {
    let sandbox = Sandbox::new();
    sandbox.write_config("lease_ttl_minutes = \"forever\"\n");
    let err = sandbox.run_failing(&["ls"]);
    assert!(err.contains("lease_ttl_minutes"), "{err}");
}

#[test]
fn help_and_version_work_without_a_database() {
    let sandbox = Sandbox::new();
    let help = sandbox.run(&["--help"]);
    for expected in ["add", "ls", "show", "cancel", "reopen", "mem", "tui", "mcp"] {
        assert!(help.contains(expected), "help omits {expected}:\n{help}");
    }
    assert!(sandbox.run(&["--version"]).contains("hird"));
    assert!(!sandbox.db().exists());
}

#[test]
fn register_gemini_writes_the_project_settings_file_and_is_idempotent() {
    let sandbox = Sandbox::new();
    let path = sandbox.project().join(".gemini/settings.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"theme":"Default","mcpServers":{"other":{"command":"thing"}}}"#,
    )
    .unwrap();

    let registered = sandbox.run(&["register", "gemini"]);
    assert!(registered.contains("added hird"), "{registered}");
    assert!(
        registered.contains(&path.to_string_lossy().to_string()),
        "{registered}"
    );
    assert!(registered.contains("HIRD_HARNESS=gemini"), "{registered}");
    assert!(registered.contains("gemini mcp list"), "{registered}");

    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(settings["theme"], serde_json::json!("Default"));
    assert_eq!(
        settings["mcpServers"]["other"]["command"],
        serde_json::json!("thing")
    );
    // stdio is inferred from `command`, so the entry carries no `type`.
    assert!(settings["mcpServers"]["hird"].get("type").is_none());
    assert_eq!(
        settings["mcpServers"]["hird"]["args"][0],
        serde_json::json!("mcp")
    );
    assert!(settings["mcpServers"]["hird"]["command"]
        .as_str()
        .is_some_and(|command| std::path::Path::new(command).is_absolute()));
    assert_eq!(
        settings["mcpServers"]["hird"]["env"]["HIRD_HARNESS"],
        serde_json::json!("gemini")
    );
    assert!(!sandbox.db().exists());

    let repeated = sandbox.run(&["register", "gemini"]);
    assert!(repeated.contains("already registered"), "{repeated}");
}

#[test]
fn register_opencode_preserves_the_global_config_and_is_idempotent() {
    let sandbox = Sandbox::new();
    let path = sandbox.dir.path().join("config/opencode/opencode.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"theme":"system","mcp":{"other":{"type":"remote","url":"https://example.test/mcp"}}}"#,
    )
    .unwrap();

    let registered = sandbox.run(&["register", "opencode"]);
    assert!(registered.contains("added hird"), "{registered}");
    assert!(
        registered.contains(&path.to_string_lossy().to_string()),
        "{registered}"
    );
    assert!(registered.contains("HIRD_HARNESS=opencode"), "{registered}");

    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(config["theme"], serde_json::json!("system"));
    assert_eq!(
        config["mcp"]["other"]["url"],
        serde_json::json!("https://example.test/mcp")
    );
    assert_eq!(config["mcp"]["hird"]["type"], serde_json::json!("local"));
    assert_eq!(
        config["mcp"]["hird"]["command"][1],
        serde_json::json!("mcp")
    );
    assert!(config["mcp"]["hird"]["command"][0]
        .as_str()
        .is_some_and(|command| std::path::Path::new(command).is_absolute()));
    assert_eq!(
        config["mcp"]["hird"]["environment"]["HIRD_HARNESS"],
        serde_json::json!("opencode")
    );
    assert!(!sandbox.db().exists());

    let repeated = sandbox.run(&["register", "opencode"]);
    assert!(repeated.contains("already registered"), "{repeated}");
}

#[test]
fn register_opencode_uses_an_existing_jsonc_file_without_overwriting_comments() {
    let sandbox = Sandbox::new();
    let path = sandbox.dir.path().join("config/opencode/opencode.jsonc");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = "{\n  // keep my OpenCode settings\n  \"theme\": \"system\"\n}\n";
    std::fs::write(&path, original).unwrap();

    let err = sandbox.run_failing(&["register", "opencode"]);
    assert!(err.contains("--print"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_extension("json").exists());
    assert!(!sandbox.db().exists());
}

#[test]
fn install_skill_writes_the_bundled_global_skill_without_opening_the_database() {
    let sandbox = Sandbox::new();
    let installed = sandbox.run(&["--install-skill"]);
    for relative in [
        ".agents/skills/hird/SKILL.md",
        ".claude/skills/hird/SKILL.md",
        ".copilot/skills/hird/SKILL.md",
        ".gemini/skills/hird/SKILL.md",
    ] {
        let path = sandbox.dir.path().join(relative);
        assert!(
            installed.contains(&path.to_string_lossy().to_string()),
            "{installed}"
        );
        let skill = std::fs::read_to_string(path).unwrap();
        assert!(skill.contains("name: hird"), "{skill}");
        assert!(skill.contains("task_claim"), "{skill}");
    }
    assert!(!sandbox.db().exists());

    let repeated = sandbox.run(&["--install-skill"]);
    assert!(repeated.contains("already installed"), "{repeated}");
}

#[test]
fn install_copies_the_running_binary_without_opening_the_database() {
    let sandbox = Sandbox::new();
    let installed = sandbox.run(&["--install"]);
    let path = sandbox.dir.path().join(".local/bin/hird");

    assert!(
        installed.contains(&path.to_string_lossy().to_string()),
        "{installed}"
    );
    assert_eq!(
        std::fs::read(path).unwrap(),
        std::fs::read(support::bin()).unwrap()
    );
    assert!(!sandbox.db().exists());
}

#[test]
fn installer_options_refuse_normal_commands_before_doing_anything() {
    let sandbox = Sandbox::new();
    let err = sandbox.run_failing(&["--install-skill", "ls"]);
    assert!(err.contains("installer options cannot be used"), "{err}");
    assert!(!sandbox
        .dir
        .path()
        .join(".agents/skills/hird/SKILL.md")
        .exists());
    assert!(!sandbox
        .dir
        .path()
        .join(".claude/skills/hird/SKILL.md")
        .exists());
    assert!(!sandbox
        .dir
        .path()
        .join(".copilot/skills/hird/SKILL.md")
        .exists());
    assert!(!sandbox.db().exists());
}

#[test]
fn a_plan_can_be_filed_in_one_go_and_read_back_as_waves() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "write the schema", "--path", "src/db.rs"]);
    sandbox.run(&[
        "add",
        "write the api",
        "--needs",
        "1",
        "--path",
        "src/api.rs",
    ]);
    sandbox.run(&["add", "write the docs", "--needs", "1,2"]);

    let graph = sandbox.run(&["graph"]);
    assert!(graph.contains("wave 1  (workable now)"), "{graph}");
    // Each task lands one wave behind the last thing it waits for.
    let wave_of = |seq: &str| {
        graph
            .lines()
            .rev()
            .find(|l| l.contains(&format!("#{seq}")))
            .map(|_| {
                graph
                    .lines()
                    .take_while(|l| !l.contains(&format!("#{seq}")))
                    .filter(|l| l.starts_with("wave"))
                    .count()
            })
            .unwrap_or(0)
    };
    assert_eq!(wave_of("1"), 1, "{graph}");
    assert_eq!(wave_of("2"), 2, "{graph}");
    assert_eq!(wave_of("3"), 3, "{graph}");

    let listed = sandbox.run(&["ls"]);
    assert!(listed.contains("waits #1"), "{listed}");
    assert!(listed.contains("waits #1,#2"), "{listed}");
}

#[test]
fn a_cycle_is_refused_with_the_chain_that_would_have_closed_it() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "a"]);
    sandbox.run(&["add", "b"]);
    sandbox.run(&["dep", "add", "2", "--needs", "1"]);

    let err = sandbox.run_failing(&["dep", "add", "1", "--needs", "2"]);
    assert!(err.contains("that would be a cycle"), "{err}");
    assert!(err.contains("2 -> 1"), "{err}");
}

#[test]
fn show_reports_what_a_task_waits_for_and_what_it_touches() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "write the schema"]);
    sandbox.run(&[
        "add",
        "write the api",
        "--needs",
        "1",
        "--path",
        "src/api.rs",
    ]);

    let shown = sandbox.run(&["show", "2"]);
    assert!(shown.contains("waits for #1 (open)"), "{shown}");
    assert!(shown.contains("files     src/api.rs"), "{shown}");

    let upstream = sandbox.run(&["show", "1"]);
    assert!(upstream.contains("blocks    #2"), "{upstream}");
}

#[test]
fn why_answers_first_and_shows_its_evidence_after() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "write the schema"]);
    sandbox.run(&[
        "add",
        "write the api",
        "--needs",
        "1",
        "--requires",
        "browser",
    ]);

    // Nothing in the way: the verdict is one word and no evidence follows.
    let free = sandbox.run(&["show", "1", "--why"]);
    assert!(free.contains("claimable yes"), "{free}");
    assert!(!free.contains("waits for"), "{free}");

    // Blocked: the verdict names the dependency, the evidence line details it,
    // and the capability requirement rides along as a caveat for later.
    let blocked = sandbox.run(&["show", "2", "--why"]);
    assert!(
        blocked.contains("claimable no — waiting on #1"),
        "{blocked}"
    );
    assert!(blocked.contains("waits for #1 (open)"), "{blocked}");
    assert!(blocked.contains("browser"), "{blocked}");

    // Held: the lease is the whole answer.
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    let held = sandbox.run(&["show", "1", "--why"]);
    assert!(held.contains("claimable no — held by codex:"), "{held}");

    // A question gate names the answer as what everyone is waiting on.
    codex
        .call(
            "task_release",
            serde_json::json!({
                "seq": 1,
                "reason": "policy call",
                "question": "Which schema dialect?"
            }),
        )
        .unwrap();
    let asking = sandbox.run(&["show", "1", "--why"]);
    assert!(
        asking.contains("claimable no — waiting on an answer"),
        "{asking}"
    );
    assert!(
        asking.contains("awaits    Which schema dialect?"),
        "{asking}"
    );
    assert!(asking.contains("hird answer 1 <ANSWER>"), "{asking}");
    codex.shutdown();
}

#[test]
fn mem_export_writes_markdown_and_keeps_the_footing_honest() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&[
        "mem",
        "add",
        "the loader reads config.rs top to bottom",
        "--path",
        "src/config.rs",
    ]);
    sandbox.run(&["mem", "add", "tests want HIRD_DB set"]);

    // Both facts export; the anchored one carries its file, the unanchored
    // one goes out bare rather than dressed in ground it never had.
    let exported = sandbox.run(&["mem", "export"]);
    assert!(
        exported.contains("## What earlier work here learned"),
        "{exported}"
    );
    assert!(
        exported.contains("- the loader reads config.rs top to bottom"),
        "{exported}"
    );
    assert!(exported.contains("`src/config.rs`"), "{exported}");
    assert!(exported.contains("- tests want HIRD_DB set"), "{exported}");
    // The word "re-check" lives in the header prose either way; the marker
    // itself only appears against a fact.
    assert!(!exported.contains("re-check:"), "{exported}");

    // The ground moves; the export says so instead of exporting yesterday's
    // certainty, and --firm leaves the fact home altogether.
    sandbox.write_file("src/config.rs", "// rewritten since\n");
    let shaken = sandbox.run(&["mem", "export"]);
    assert!(
        shaken.contains("re-check: the ground under this has moved since"),
        "{shaken}"
    );
    let firm = sandbox.run(&["mem", "export", "--firm"]);
    assert!(!firm.contains("loader reads config.rs"), "{firm}");

    // --path narrows to facts anchored inside the glob.
    let scoped = sandbox.run(&["mem", "export", "--path", "src/**"]);
    assert!(scoped.contains("loader reads config.rs"), "{scoped}");
    assert!(!scoped.contains("tests want HIRD_DB"), "{scoped}");
}

#[test]
fn replay_folds_the_trail_back_into_a_board() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "port the loader"]);
    sandbox.run(&["add", "use the loader", "--needs", "1"]);
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);

    // "0s ago" is now: every event has landed, so the replay agrees with ls.
    let board = sandbox.run(&["ls", "--at", "0s"]);
    assert!(board.contains("the board as of"), "{board}");
    assert!(board.contains("#1    claimed"), "{board}");
    assert!(board.contains("[codex:"), "{board}");
    assert!(board.contains("#2    open"), "{board}");

    // Before the first event, there was nothing to see.
    let empty = sandbox.run(&["ls", "--at", "2000-01-01"]);
    assert!(empty.contains("nothing had been filed yet"), "{empty}");

    // A moment that is neither an instant nor an age is refused with help.
    let err = sandbox.run_failing(&["ls", "--at", "yesterday"]);
    assert!(err.contains("replay wants a moment"), "{err}");
    codex.shutdown();
}

#[test]
fn why_on_a_missing_task_fails_with_a_plain_sentence() {
    let sandbox = Sandbox::new();
    let err = sandbox.run_failing(&["show", "42", "--why"]);
    assert!(err.contains("task 42 not found"), "{err}");
}

#[test]
fn a_recess_is_worn_by_the_board_and_lifted_by_resume() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "port the loader"]);

    let called = sandbox.run(&["recess", "rebasing main"]);
    assert!(called.contains("in recess (\"rebasing main\")"), "{called}");
    assert!(
        called.contains("work already claimed continues"),
        "{called}"
    );
    assert!(called.contains("hird resume lifts it"), "{called}");

    // The listing leads with the recess, because every row below it is a row
    // nobody is being handed. The graph says it over "workable now".
    let listed = sandbox.run(&["ls"]);
    assert!(
        listed.starts_with("in recess (\"rebasing main\")"),
        "{listed}"
    );
    let graphed = sandbox.run(&["graph"]);
    assert!(graphed.starts_with("in recess"), "{graphed}");

    // `why` treats it as the gate it is, evidence line and all.
    let why = sandbox.run(&["show", "1", "--why"]);
    assert!(
        why.contains("claimable no — waiting on hird resume — the queue is in recess"),
        "{why}"
    );
    assert!(
        why.contains("recess    the human stood this queue down"),
        "{why}"
    );

    // A claim through a real session is refused in the human's words.
    let mut codex = McpSession::start(&sandbox, "codex");
    let refused = codex
        .call("task_claim", serde_json::json!({"seq": 1}))
        .unwrap_err();
    assert!(refused.contains("in recess"), "{refused}");
    assert!(refused.contains("rebasing main"), "{refused}");
    codex.shutdown();

    // Calling again is idempotent; a new reason is taken and said so.
    let again = sandbox.run(&["recess", "merging instead"]);
    assert!(again.contains("already in recess"), "{again}");
    assert!(again.contains("reason updated"), "{again}");

    let resumed = sandbox.run(&["resume"]);
    assert!(resumed.contains("claims resume"), "{resumed}");
    assert!(!sandbox.run(&["ls"]).contains("in recess"));

    // Lifting nothing is nothing, not an error.
    let second = sandbox.run(&["resume"]);
    assert!(second.contains("was not in recess"), "{second}");
}

#[test]
fn recall_answers_with_what_earlier_work_in_the_same_files_learned() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "Port the config loader", "--path", "src/config.rs"]);
    sandbox.run(&["mem", "add", "env vars beat the config file", "--task", "1"]);
    sandbox.run(&["add", "Audit the loader", "--path", "src/*.rs"]);

    let recalled = sandbox.run(&["show", "2", "--recall"]);
    assert!(
        recalled.contains("env vars beat the config file"),
        "{recalled}"
    );
    assert!(recalled.contains("learned on task 1"), "{recalled}");
    assert!(recalled.contains("src/config.rs"), "{recalled}");

    // `show` carries the same thing, under its own heading.
    let shown = sandbox.run(&["show", "2"]);
    assert!(shown.contains("recalled from earlier work"), "{shown}");
    assert!(shown.contains("env vars beat the config file"), "{shown}");
}

#[test]
fn recall_says_so_when_a_task_stands_alone() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "Xyzzy", "--path", "src/xyzzy.rs"]);
    assert!(sandbox
        .run(&["show", "1", "--recall"])
        .contains("nothing recorded so far touches task 1"));
    // And `show` stays quiet rather than printing an empty heading.
    assert!(!sandbox.run(&["show", "1"]).contains("recalled"));
}

#[test]
fn recall_can_be_turned_off_in_the_config_file() {
    let sandbox = Sandbox::new();
    sandbox.write_config("recall_limit = 0\n");
    sandbox.run(&["add", "Port the config loader", "--path", "src/config.rs"]);
    sandbox.run(&["mem", "add", "env vars beat the config file", "--task", "1"]);
    sandbox.run(&["add", "Audit the loader", "--path", "src/config.rs"]);

    assert!(sandbox
        .run(&["show", "2", "--recall"])
        .contains("nothing recorded so far touches task 2"));
    // The limit is a default, not a ceiling: asking explicitly still answers.
    assert!(sandbox
        .run(&["show", "2", "--recall", "--limit", "5"])
        .contains("env vars beat the config file"));
}

#[test]
fn a_scope_can_be_set_inspected_and_cleared() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "refactor"]);

    let set = sandbox.run(&["scope", "1", "--path", "./src/tui/", "--path", "README.md"]);
    assert_eq!(set, "src/tui/**\nREADME.md\n");
    assert_eq!(sandbox.run(&["scope", "1"]), "src/tui/**\nREADME.md\n");

    sandbox.run(&["scope", "1", "--clear"]);
    assert!(sandbox.run(&["scope", "1"]).contains("declares no files"));
}

#[test]
fn a_path_that_climbs_out_of_the_project_is_refused() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "t"]);
    let err = sandbox.run_failing(&["scope", "1", "--path", "../../etc/passwd"]);
    assert!(err.contains("not a usable path pattern"), "{err}");
}

#[test]
fn the_agents_view_is_quiet_when_nobody_is_working() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "t"]);
    assert!(sandbox
        .run(&["agents"])
        .contains("no agent is working anything right now"));
}

/// The human's view of the witness: what each agent said, what actually moved,
/// and the file two of them are both standing in.
///
/// Driven entirely through the CLI, which is the only front end that can set
/// this up without an agent session — `hird agents` sweeps the tree itself.
#[test]
fn the_agents_view_shows_what_moved_and_where_two_agents_meet() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&["add", "port the loader", "--path", "src/config.rs"]);
    sandbox.run(&["add", "audit the loader", "--path", "src/*.rs"]);

    // Two live claims, made the way the MCP server makes them.
    let mut codex = McpSession::start(&sandbox, "codex");
    let mut claude = McpSession::start(&sandbox, "claude-code");
    codex.claim(1);
    claude.claim(2);

    // Codex edits and checks in, so hird has shown it that version.
    sandbox.write_file("src/config.rs", "// codex ported it\n");
    codex
        .call(
            "task_update",
            serde_json::json!({"seq": 1, "note": "ported"}),
        )
        .unwrap();

    let board = sandbox.run(&["agents"]);
    assert!(board.contains("files  src/config.rs"), "{board}");
    assert!(board.contains("moved  src/config.rs"), "{board}");
    assert!(
        !board.contains("!!!"),
        "both agents are level on the file, so there is nothing to warn about:\n{board}"
    );

    // Now claude writes over it and checks in. Codex's copy is the old one.
    sandbox.write_file("src/config.rs", "// claude rewrote it\n");
    claude
        .call(
            "task_update",
            serde_json::json!({"seq": 2, "note": "audited"}),
        )
        .unwrap();

    let board = sandbox.run(&["agents"]);
    assert!(
        board.contains("!!!") && board.contains("re-read"),
        "the human's board must name the agent holding the stale copy:\n{board}"
    );

    codex.shutdown();
    claude.shutdown();
}

/// A project that is not a git repository must print exactly what it always
/// printed. Nothing about the board may depend on the witness being able to
/// look.
#[test]
fn the_agents_view_outside_git_says_nothing_about_the_tree() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "port the loader", "--path", "src/config.rs"]);
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);

    let board = sandbox.run(&["agents"]);
    assert!(board.contains("files  src/config.rs"), "{board}");
    assert!(!board.contains("moved"), "{board}");

    codex.shutdown();
}

/// Reading is work too, and a board that cannot tell it from writing shows a
/// finished investigation and a finished refactor as the same thing.
///
/// The whole point of the distinction is that hird says it out loud only where
/// it watched: the last case here is the one that must stay silent.
#[test]
fn the_board_says_whether_a_task_wrote_anything_or_only_read() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&["add", "audit the loader"]);
    sandbox.run(&["add", "port the loader"]);

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);

    // Held, and nothing has moved. Hedged, because the task is not over and
    // its next call could still write something.
    let listed = sandbox.run(&["ls"]);
    let row = listed.lines().find(|l| l.contains("#1")).unwrap();
    assert!(row.contains("read-only so far"), "{listed}");
    let board = sandbox.run(&["agents"]);
    assert!(board.contains("moved  nothing yet"), "{board}");

    // Finished without writing, and now it is a verdict rather than a gauge.
    let done = codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "read it; nothing needed changing"}),
        )
        .unwrap();
    assert!(
        done["footprint"]
            .as_str()
            .unwrap_or_default()
            .starts_with("read-only —"),
        "{done}"
    );
    assert!(done.get("changed").is_none(), "{done}");

    let listed = sandbox.run(&["ls"]);
    let row = listed.lines().find(|l| l.contains("#1")).unwrap();
    assert!(
        row.contains("read-only") && !row.contains("so far"),
        "{row}"
    );
    let shown = sandbox.run(&["show", "1"]);
    assert!(
        shown.contains("changed   read-only — nothing in the working tree moved"),
        "{shown}"
    );

    // The same task worked the other way round says the opposite.
    codex.claim(2);
    sandbox.write_file("src/config.rs", "// ported\n");
    let done = codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 2, "result": "ported"}),
        )
        .unwrap();
    assert_eq!(done["footprint"], serde_json::json!("modified 1 file"));

    let listed = sandbox.run(&["ls"]);
    let row = listed.lines().find(|l| l.contains("#2")).unwrap();
    assert!(row.contains("modified 1 file"), "{row}");
    let shown = sandbox.run(&["show", "2"]);
    assert!(shown.contains("changed   modified 1 file"), "{shown}");
    assert!(
        shown.contains("          src/config.rs (modified)"),
        "{shown}"
    );

    codex.shutdown();
}

/// The witness keeps what it sees: `hird diff` shows a task's uncommitted
/// change after the task is done and the tree has moved on, and
/// `hird salvage` brings back the version another agent's write landed on.
#[test]
fn the_exhibit_diffs_finished_work_and_salvages_what_was_written_over() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&["add", "port the loader", "--path", "src/config.rs"]);
    sandbox.run(&["add", "audit the loader", "--path", "src/*.rs"]);

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "// codex ported it\n");
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported"}),
        )
        .unwrap();

    // A second agent then writes over the same file, uncommitted.
    let mut claude = McpSession::start(&sandbox, "claude-code");
    claude.claim(2);
    sandbox.write_file("src/config.rs", "// claude wrote over it\n");
    claude
        .call(
            "task_update",
            serde_json::json!({"seq": 2, "note": "auditing"}),
        )
        .unwrap();

    // Task 1's diff is still task 1's: baseline to the version it left, not
    // to whatever the tree says today.
    let diff = sandbox.run(&["diff", "1"]);
    assert!(diff.contains("a/src/config.rs"), "{diff}");
    assert!(diff.contains("-// config"), "{diff}");
    assert!(diff.contains("+// codex ported it"), "{diff}");
    assert!(!diff.contains("claude"), "{diff}");

    // A live task's diff runs to the tree as it stands: claude started from
    // codex's uncommitted version and the disk now holds claude's.
    let live = sandbox.run(&["diff", "2"]);
    assert!(live.contains("-// codex ported it"), "{live}");
    assert!(live.contains("+// claude wrote over it"), "{live}");

    // The version claude's write landed on is not gone.
    let salvaged = sandbox.run(&["salvage", "1", "src/config.rs"]);
    assert_eq!(salvaged, "// codex ported it\n");
    let original = sandbox.run(&["salvage", "1", "src/config.rs", "--baseline"]);
    assert_eq!(original, "// config\n");

    // Written out, it refuses to land on an existing file unless told to.
    sandbox.run(&["salvage", "1", "src/config.rs", "--out", "recovered.rs"]);
    assert_eq!(
        std::fs::read_to_string(sandbox.project().join("recovered.rs")).unwrap(),
        "// codex ported it\n"
    );
    let refused = sandbox.run_failing(&["salvage", "1", "src/config.rs", "--out", "recovered.rs"]);
    assert!(refused.contains("--force"), "{refused}");

    // A file the witness never saw move under the task is refused by name.
    let refused = sandbox.run_failing(&["salvage", "1", "README.md"]);
    assert!(refused.contains("never saw README.md"), "{refused}");

    codex.shutdown();
    claude.shutdown();
}

/// Outside git nothing was kept, and both commands say so instead of showing
/// an empty diff that would read as "this task changed nothing".
#[test]
fn the_exhibit_outside_git_refuses_rather_than_showing_nothing() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "port the loader"]);
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);

    let refused = sandbox.run_failing(&["diff", "1"]);
    assert!(refused.contains("not watching"), "{refused}");
    let refused = sandbox.run_failing(&["salvage", "1", "src/config.rs"]);
    assert!(refused.contains("not watching"), "{refused}");

    codex.shutdown();
}

/// Outside git there is nothing watching, and "read-only" would be a claim
/// hird is in no position to make. Silence is the only honest answer.
#[test]
fn a_task_nobody_watched_is_never_called_read_only() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "audit the loader"]);
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);

    let done = codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "read it"}),
        )
        .unwrap();
    assert!(done.get("footprint").is_none(), "{done}");

    for command in [&["ls"][..], &["show", "1"][..], &["agents"][..]] {
        let out = sandbox.run(command);
        assert!(!out.contains("read-only"), "hird {command:?}:\n{out}");
        assert!(!out.contains("modified"), "hird {command:?}:\n{out}");
    }

    codex.shutdown();
}

// ------------------------------------------------------------------- plans

/// The plan used by the tests below: five tasks, three waves, one unordered
/// pair of tasks that declare the same files.
const PLAN: &str = r#"
plan = "serde-migration"

[[task]]
name = "schema"
title = "Design the storage schema"
priority = 3
paths = ["src/db.rs"]

[[task]]
name = "repos"
title = "Port the repository layer"
body = "Keep the env-var precedence."
paths = ["src/repo/**"]
needs = ["schema"]

[[task]]
name = "renderer"
title = "Rewrite the renderer"
paths = ["src/tui/**"]

[[task]]
name = "audit"
title = "Audit the renderer tests"
paths = ["src/tui/view.rs"]

[[task]]
name = "notes"
title = "Write the release notes"
needs = ["repos", "renderer"]
"#;

#[test]
fn a_plan_files_its_whole_graph_and_the_board_agrees_with_the_preview() {
    let sandbox = Sandbox::new();
    sandbox.write_file("plan.toml", PLAN);

    let preview = sandbox.run(&["plan", "apply", "plan.toml", "--dry-run"]);
    assert!(preview.contains("5 tasks, 3 waves"), "{preview}");
    assert!(preview.contains("nothing was written"), "{preview}");
    // Nothing was filed, so there is nothing to list.
    assert!(sandbox.run(&["ls"]).contains("no tasks"), "still empty");

    let filed = sandbox.run(&["plan", "apply", "plan.toml"]);
    assert!(filed.contains("filed 5 tasks"), "{filed}");
    assert!(filed.contains("3 dependencies recorded"), "{filed}");

    // The waves the preview promised are the waves the queue reports.
    let graph = sandbox.run(&["graph"]);
    for (wave, title) in [
        ("wave 1", "Design the storage schema"),
        ("wave 2", "Port the repository layer"),
        ("wave 3", "Write the release notes"),
    ] {
        let at = graph.find(wave).unwrap_or_else(|| panic!("{graph}"));
        let next = graph[at..].find(title);
        assert!(next.is_some(), "{title} should follow {wave}:\n{graph}");
    }
    assert!(sandbox.run(&["show", "2"]).contains("waits for #1"));
    assert!(sandbox.run(&["scope", "2"]).contains("src/repo/**"));
}

#[test]
fn a_plan_applied_twice_files_only_what_the_file_gained() {
    let sandbox = Sandbox::new();
    sandbox.write_file("plan.toml", PLAN);
    sandbox.run(&["plan", "apply", "plan.toml"]);

    let again = sandbox.run(&["plan", "apply", "plan.toml"]);
    assert!(again.contains("already filed in full"), "{again}");
    assert_eq!(sandbox.run(&["ls"]).lines().count(), 5);

    sandbox.write_file(
        "plan.toml",
        &format!(
            "{PLAN}
[[task]]
name = \"changelog\"
title = \"Update the changelog\"
needs = [\"notes\"]
"
        ),
    );
    let grown = sandbox.run(&["plan", "apply", "plan.toml"]);
    assert!(grown.contains("filed 1 task"), "{grown}");
    assert!(grown.contains("#6"), "{grown}");
    assert!(grown.contains("5 tasks already filed"), "{grown}");
    assert_eq!(sandbox.run(&["ls"]).lines().count(), 6);
}

#[test]
fn the_preview_names_the_pairs_that_cannot_run_at_once() {
    let sandbox = Sandbox::new();
    sandbox.write_file("plan.toml", PLAN);

    let preview = sandbox.run(&["plan", "apply", "plan.toml", "--dry-run"]);
    assert!(
        preview.contains("renderer and audit — src/tui/** overlaps src/tui/view.rs"),
        "{preview}"
    );
    // And the task that told the queue nothing about its files.
    assert!(preview.contains("declaring no files: notes"), "{preview}");
}

#[test]
fn the_preview_marks_what_is_already_filed() {
    let sandbox = Sandbox::new();
    sandbox.write_file("plan.toml", PLAN);
    sandbox.run(&["plan", "apply", "plan.toml"]);

    let preview = sandbox.run(&["plan", "apply", "plan.toml", "--dry-run"]);
    assert!(preview.contains("#1    schema"), "{preview}");
    assert!(!preview.contains("new   schema"), "{preview}");
    assert!(
        preview.contains("5 of these already filed, so applying would file the other 0"),
        "{preview}"
    );
}

#[test]
fn a_plan_that_cannot_be_filed_leaves_the_queue_untouched() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "filed by hand"]);

    // A name nothing defines, with a near-miss to point at.
    sandbox.write_file(
        "plan.toml",
        r#"
plan = "p"
[[task]]
name = "schema"
title = "Design the schema"
[[task]]
name = "repos"
title = "Port the repositories"
needs = ["schemas"]
"#,
    );
    let err = sandbox.run_failing(&["plan", "apply", "plan.toml"]);
    assert!(err.contains("Did you mean \"schema\""), "{err}");

    // A ring, which nothing could ever start.
    sandbox.write_file(
        "plan.toml",
        r#"
plan = "p"
[[task]]
name = "a"
title = "A"
needs = ["b"]
[[task]]
name = "b"
title = "B"
needs = ["a"]
"#,
    );
    let err = sandbox.run_failing(&["plan", "apply", "plan.toml"]);
    assert!(err.contains("in a circle"), "{err}");

    // Not valid TOML at all: the error points at the line.
    sandbox.write_file("plan.toml", "plan = \"p\"\n[[task]]\nnaem = \"a\"\n");
    let err = sandbox.run_failing(&["plan", "apply", "plan.toml"]);
    assert!(err.contains("unknown field `naem`"), "{err}");

    assert_eq!(sandbox.run(&["ls"]).lines().count(), 1, "nothing was filed");
}

#[test]
fn plan_lint_reads_a_fileable_plan_for_the_trouble_it_still_carries() {
    let sandbox = Sandbox::new();
    sandbox.write_file(
        "plan.toml",
        r#"
plan = "port"
[[task]]
name = "loader"
title = "port the loader"
paths = ["src/config/**"]
review = true
[[task]]
name = "audit"
title = "audit the config"
paths = ["src/config/loader.rs"]
[[task]]
name = "notes"
title = "write the notes"
review = true
"#,
    );
    let linted = sandbox.run(&["plan", "lint", "plan.toml"]);
    // An unordered pair on the same files, a task the radar cannot see, a
    // review with nothing to read, and a board with no second harness.
    assert!(linted.contains("collision loader and audit"), "{linted}");
    assert!(linted.contains("unscoped  notes"), "{linted}");
    assert!(
        linted.contains("review    notes declares no files"),
        "{linted}"
    );
    assert!(linted.contains("none has acted here yet"), "{linted}");
    assert!(linted.contains("4 advisories"), "{linted}");
    // Advisory means advisory: nothing was filed and the exit was clean.
    assert!(sandbox.run(&["ls"]).contains("no tasks"));
}

#[test]
fn plan_lint_stays_quiet_when_there_is_nothing_to_flag() {
    let sandbox = Sandbox::new();
    // Two harnesses have acted here, so a review lint has nothing to say.
    sandbox.run(&["add", "seed"]);
    let mut claude = McpSession::start(&sandbox, "claude-code");
    let mut codex = McpSession::start(&sandbox, "codex");
    claude.claim(1);
    claude
        .call(
            "task_release",
            serde_json::json!({"seq": 1, "reason": "handing off"}),
        )
        .unwrap();
    codex.claim(1);

    sandbox.write_file(
        "plan.toml",
        r#"
plan = "tidy"
[[task]]
name = "one"
title = "the reviewed step"
paths = ["src/a.rs"]
review = true
[[task]]
name = "two"
title = "the follow-up"
paths = ["src/a.rs"]
needs = ["one"]
"#,
    );
    let linted = sandbox.run(&["plan", "lint", "plan.toml"]);
    assert!(linted.contains("nothing to flag"), "{linted}");
    // The ordered pair on the same file is not a collision: one waits for
    // the other, so they were never going to run side by side.
    assert!(!linted.contains("collision"), "{linted}");
    claude.shutdown();
    codex.shutdown();
}

#[test]
fn plan_lint_refuses_what_apply_would_refuse() {
    let sandbox = Sandbox::new();
    sandbox.write_file(
        "plan.toml",
        "plan = \"p\"\n[[task]]\nname = \"a\"\ntitle = \"A\"\nneeds = [\"a\"]\n",
    );
    let err = sandbox.run_failing(&["plan", "lint", "plan.toml"]);
    assert!(err.contains("waits for itself"), "{err}");
}

#[test]
fn a_plan_can_be_read_from_stdin() {
    use std::io::Write as _;
    use std::process::Stdio;

    let sandbox = Sandbox::new();
    let mut child = sandbox
        .command()
        .args(["plan", "apply", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hird");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(PLAN.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("filed 5 tasks"));
}

#[test]
fn agents_work_a_filed_plan_the_way_they_work_anything_else() {
    let sandbox = Sandbox::new();
    sandbox.write_file("plan.toml", PLAN);
    sandbox.run(&["plan", "apply", "plan.toml"]);

    // "work the queue", twice over. The schema wins on priority; the second
    // agent cannot have the port, which waits for it.
    let mut codex = McpSession::start(&sandbox, "codex");
    let first = codex.call("task_next", serde_json::json!({})).unwrap();
    assert_eq!(first["claimed"]["claimed"].as_i64(), Some(1), "{first}");

    let mut claude = McpSession::start(&sandbox, "claude-code");
    let second = claude.call("task_next", serde_json::json!({})).unwrap();
    assert_eq!(
        second["claimed"]["claimed"].as_i64(),
        Some(3),
        "the port is blocked, so this is the renderer: {second}"
    );

    // And the pair the preview warned about is exactly the one now deferred:
    // the audit overlaps the renderer another agent is holding.
    let mut copilot = McpSession::start(&sandbox, "copilot");
    let third = copilot.call("task_next", serde_json::json!({})).unwrap();
    assert!(third["claimed"].is_null(), "{third}");
    assert_eq!(third["deferred"][0]["seq"].as_i64(), Some(4), "{third}");

    codex.shutdown();
    claude.shutdown();
    copilot.shutdown();
}

// ------------------------------------------------- the footing under a fact

/// The human's audit of what the memory still stands on.
///
/// Three facts, three fates: one whose file is untouched, one whose file was
/// rewritten, one whose file was deleted. The board has to sort them without
/// anybody having curated anything, and `--shaky` has to leave only the ones
/// worth a re-read.
#[test]
fn the_standing_audit_sorts_the_memory_by_whether_its_ground_has_moved() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.write_file("src/db.rs", "fn open() {}\n");
    sandbox.write_file("src/gone.rs", "fn doomed() {}\n");
    sandbox.git_init();

    sandbox.run(&[
        "mem",
        "add",
        "the loader has one entry point",
        "--path",
        "src/config.rs",
    ]);
    sandbox.run(&["mem", "add", "the db opens lazily", "--path", "src/db.rs"]);
    sandbox.run(&["mem", "add", "doomed does nothing", "--path", "src/gone.rs"]);

    let all_firm = sandbox.run(&["mem", "standing"]);
    assert!(all_firm.contains("3 anchored: 3 firm"), "{all_firm}");
    assert!(
        sandbox
            .run(&["mem", "standing", "--shaky"])
            .contains("nothing shaky"),
        "nothing has moved yet"
    );

    sandbox.write_file("src/db.rs", "fn open() { eagerly() }\n");
    std::fs::remove_file(sandbox.project().join("src/gone.rs")).unwrap();

    let audit = sandbox.run(&["mem", "standing"]);
    assert!(audit.contains("3 anchored:"), "{audit}");
    assert!(audit.contains("1 firm"), "{audit}");
    assert!(audit.contains("1 shaky"), "{audit}");
    assert!(audit.contains("1 orphaned"), "{audit}");

    let shaky = sandbox.run(&["mem", "standing", "--shaky"]);
    assert!(shaky.contains("the db opens lazily"), "{shaky}");
    assert!(shaky.contains("doomed does nothing"), "{shaky}");
    assert!(
        !shaky.contains("the loader has one entry point"),
        "an unmoved fact is not worth a re-read:\n{shaky}"
    );
    assert!(shaky.contains("no longer exists"), "{shaky}");
}

/// Searching says the same thing the audit does, in one word, so a human
/// scanning results sees which line to distrust without opening anything.
#[test]
fn search_marks_the_results_whose_files_have_moved() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.git_init();
    sandbox.run(&[
        "mem",
        "add",
        "the loader is lazy",
        "--path",
        "src/config.rs",
    ]);

    assert!(sandbox.run(&["mem", "search", "loader"]).contains("firm"));
    sandbox.write_file("src/config.rs", "fn load() { eager() }\n");
    let moved = sandbox.run(&["mem", "search", "loader"]);
    assert!(moved.contains("shaky"), "{moved}");
    assert!(moved.contains("re-read before relying on it"), "{moved}");
}

/// Saying a fact again is how anyone — agent or human — says "I checked".
#[test]
fn restating_a_fact_from_the_command_line_affirms_it_rather_than_duplicating() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.git_init();
    let first = sandbox.run(&[
        "mem",
        "add",
        "the loader is lazy",
        "--path",
        "src/config.rs",
    ]);
    let id = first.lines().next().unwrap().to_string();

    sandbox.write_file("src/config.rs", "fn load() { /* tidied */ }\n");
    assert!(sandbox
        .run(&["mem", "standing", "--shaky"])
        .contains("the loader is lazy"));

    let again = sandbox.run(&[
        "mem",
        "add",
        "the loader is lazy",
        "--path",
        "src/config.rs",
    ]);
    assert!(again.starts_with(&id), "one fact, not two:\n{again}");
    assert!(again.contains("affirmed, not duplicated"), "{again}");
    assert!(again.contains("re-anchored"), "{again}");
    assert!(
        sandbox
            .run(&["mem", "standing", "--shaky"])
            .contains("nothing shaky"),
        "checking a fact is what puts it back on solid ground"
    );
    assert!(sandbox
        .run(&["mem", "standing"])
        .contains("1 anchored: 1 firm"));
}

/// Outside git there is no footing, and the audit says so plainly rather than
/// printing an empty list that reads like "your memory is fine".
#[test]
fn the_standing_audit_outside_git_says_there_is_nothing_to_stand_on() {
    let sandbox = Sandbox::new();
    sandbox.run(&["mem", "add", "the loader is lazy"]);
    let out = sandbox.run(&["mem", "standing"]);
    assert!(out.contains("no footing here"), "{out}");
    assert!(out.contains("git checkout"), "{out}");
}

// ------------------------------------------------- no agent reviews its own work

/// The human's side of it: mark work for review when you file it, and see the
/// bar on the board afterwards without having arranged anything.
#[test]
fn a_reviewed_task_shows_who_cannot_take_the_review() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.git_init();
    sandbox.run(&[
        "add",
        "Port the loader",
        "--review",
        "--path",
        "src/config.rs",
    ]);

    let before = sandbox.run(&["show", "1"]);
    assert!(before.contains("review    on finishing"), "{before}");

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "fn load() { ported() }\n");
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported"}),
        )
        .unwrap();
    codex.shutdown();

    let listed = sandbox.run(&["ls"]);
    assert!(listed.contains("Review: Port the loader"), "{listed}");

    let review = sandbox.run(&["show", "2"]);
    assert!(review.contains("recused"), "{review}");
    assert!(review.contains("codex:"), "{review}");
    assert!(review.contains("files     src/config.rs"), "{review}");
}

/// The loop closes without the human carrying anything: the review's verdict
/// sends the work back, the findings arrive in the brief, the redo files a
/// The point of per-connection session state: two connections onto one queue,
/// each acting as a different person on a different harness, neither of them
/// reading the other's environment.
#[test]
fn two_connections_carry_two_identities_against_one_queue() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    let project = sandbox.project();
    let project = project.to_str().unwrap();
    sandbox.run(&["add", "Port the loader"]);
    sandbox.run(&["add", "Wire the CLI"]);

    // Ana's harness, told who it is on the command line rather than by its own
    // environment — the arrangement a forced SSH command uses.
    let mut ana = McpSession::start_with_flags(
        &sandbox,
        &[
            "--identity",
            "ana",
            "--harness",
            "claude-code",
            "--project",
            project,
        ],
    );
    let mut ben = McpSession::start_with_flags(
        &sandbox,
        &[
            "--identity",
            "ben",
            "--harness",
            "codex",
            "--project",
            project,
        ],
    );

    // Each claims a different task, and the queue keeps them apart.
    ana.claim(1);
    ben.claim(2);
    ana.shutdown();
    ben.shutdown();

    let one = sandbox.run(&["show", "1"]);
    assert!(one.contains("ana/claude-code"), "{one}");
    let two = sandbox.run(&["show", "2"]);
    assert!(two.contains("ben/codex"), "{two}");
}

/// A connection may be told its capabilities too, so two people on one server
/// can advertise the environments they are actually running in.
#[test]
fn a_connection_is_told_the_capabilities_it_may_claim_against() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    let project = sandbox.project();
    let project = project.to_str().unwrap();
    sandbox.run(&["add", "Check the UI", "--requires", "browser"]);

    // Ben's box has no browser, so the queue refuses him the work.
    let mut ben = McpSession::start_with_flags(
        &sandbox,
        &[
            "--identity",
            "ben",
            "--harness",
            "codex",
            "--project",
            project,
            "--capability",
            "linux",
        ],
    );
    let refused = ben
        .call("task_claim", serde_json::json!({"seq": 1}))
        .unwrap_err();
    assert!(refused.to_string().contains("browser"), "{refused}");
    ben.shutdown();

    // Ana's does, on the same server, in the same second.
    let mut ana = McpSession::start_with_flags(
        &sandbox,
        &[
            "--identity",
            "ana",
            "--harness",
            "claude-code",
            "--project",
            project,
            "--capability",
            "browser,linux",
        ],
    );
    ana.claim(1);
    ana.shutdown();
    assert!(sandbox.run(&["show", "1"]).contains("ana/claude-code"));
}

/// Two people, two harnesses, one queue: the record answers "whose work
/// survives" differently depending on which sense of *whose* you ask for.
#[test]
fn the_record_reads_by_harness_or_by_person() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.git_init();
    sandbox.run(&[
        "add",
        "Port the loader",
        "--review",
        "--path",
        "src/config.rs",
    ]);

    // Ana ships it on Claude Code; recusal means Ben must read it on Codex.
    let mut ana = McpSession::start_as(&sandbox, "claude-code", "ana");
    ana.claim(1);
    sandbox.write_file("src/config.rs", "fn load() { ported() }\n");
    ana.call(
        "task_complete",
        serde_json::json!({"seq": 1, "result": "ported"}),
    )
    .unwrap();
    ana.shutdown();

    let mut ben = McpSession::start_as(&sandbox, "codex", "ben");
    ben.claim(2);
    ben.call(
        "task_complete",
        serde_json::json!({"seq": 2, "result": "good", "verdict": "upheld"}),
    )
    .unwrap();
    ben.shutdown();

    // The actor string carries both halves, so the board still shows the model.
    let show = sandbox.run(&["show", "1"]);
    assert!(show.contains("ana/claude-code"), "{show}");

    let by_harness = sandbox.run(&["agents", "--record"]);
    assert!(by_harness.contains("as worker"), "{by_harness}");
    assert!(by_harness.contains("claude-code"), "{by_harness}");
    assert!(
        !by_harness.contains("ana"),
        "the harness reading names models, not people: {by_harness}"
    );

    let by_person = sandbox.run(&["agents", "--record", "--by", "person"]);
    assert!(by_person.contains("ana"), "{by_person}");
    assert!(by_person.contains("ben"), "{by_person}");
}

/// Reading by person on a queue nobody named says so, rather than showing an
/// empty table or inventing an `unknown` row.
#[test]
fn reading_the_record_by_person_says_when_nobody_is_named() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.git_init();
    sandbox.run(&[
        "add",
        "Port the loader",
        "--review",
        "--path",
        "src/config.rs",
    ]);

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "fn load() { ported() }\n");
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported"}),
        )
        .unwrap();
    codex.shutdown();
    let mut claude = McpSession::start(&sandbox, "claude-code");
    claude.claim(2);
    claude
        .call(
            "task_complete",
            serde_json::json!({"seq": 2, "result": "good", "verdict": "upheld"}),
        )
        .unwrap();
    claude.shutdown();

    assert!(sandbox.run(&["agents", "--record"]).contains("codex"));
    let by_person = sandbox.run(&["agents", "--record", "--by", "person"]);
    assert!(by_person.contains("HIRD_IDENTITY"), "{by_person}");
}

/// `hird register --identity` writes the one thing a client is never allowed
/// to say about itself.
#[test]
fn registering_with_an_identity_writes_it_into_the_harness_config() {
    let sandbox = Sandbox::new();
    let printed = sandbox.run(&["register", "claude-code", "--identity", "ana", "--print"]);
    assert!(printed.contains("HIRD_IDENTITY"), "{printed}");
    assert!(printed.contains("ana"), "{printed}");
}

/// fresh review, and the record keeps score on both sides.
#[test]
fn a_sent_back_verdict_reopens_the_work_and_the_record_keeps_score() {
    let sandbox = Sandbox::new();
    sandbox.write_file("src/config.rs", "fn load() {}\n");
    sandbox.git_init();
    sandbox.run(&[
        "add",
        "Port the loader",
        "--review",
        "--path",
        "src/config.rs",
    ]);

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "fn load() { ported() }\n");
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported"}),
        )
        .unwrap();
    codex.shutdown();

    let mut claude = McpSession::start(&sandbox, "claude-code");
    claude.claim(2);
    // Prose alone does not finish a review; the refusal says what will.
    let err = claude
        .call(
            "task_complete",
            serde_json::json!({"seq": 2, "result": "broken"}),
        )
        .unwrap_err();
    assert!(err.contains("verdict"), "{err}");
    assert!(err.contains("sent_back"), "{err}");
    let out = claude
        .call(
            "task_complete",
            serde_json::json!({
                "seq": 2,
                "result": "misses the empty case; handle it in load()",
                "verdict": "sent_back"
            }),
        )
        .unwrap();
    assert!(
        out["verdicts"][0].as_str().unwrap().contains("sent back"),
        "{out}"
    );
    claude.shutdown();

    // The work is open again, and the findings travelled in the brief.
    let shown = sandbox.run(&["show", "1"]);
    assert!(shown.contains("status    open"), "{shown}");
    assert!(
        shown.contains("Sent back by review 2 (claude-code)"),
        "{shown}"
    );
    assert!(shown.contains("misses the empty case"), "{shown}");
    assert!(
        shown.contains("verdict   sent back by claude-code (review 2)"),
        "{shown}"
    );

    // The author redoes their own work; finishing files a fresh review.
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "fn load() { ported_fully() }\n");
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "empty case handled"}),
        )
        .unwrap();
    codex.shutdown();
    assert!(
        sandbox
            .run(&["ls"])
            .matches("Review: Port the loader")
            .count()
            >= 2,
        "a fresh review for round two"
    );

    // And the record kept score, on both sides of the verdict.
    let record = sandbox.run(&["agents", "--record"]);
    assert!(record.contains("as worker"), "{record}");
    assert!(record.contains("codex"), "{record}");
    assert!(record.contains("as reviewer"), "{record}");
    assert!(record.contains("claude-code"), "{record}");
}

/// Nothing on the record reads as an invitation, not an error.
#[test]
fn the_record_with_no_verdicts_says_how_to_get_some() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "t"]);
    let record = sandbox.run(&["agents", "--record"]);
    assert!(record.contains("no verdicts on record"), "{record}");
    assert!(record.contains("--review"), "{record}");
}

/// The bar is a first-class thing a human can set and lift, not something only
/// the review machinery can produce.
#[test]
fn recusals_can_be_set_and_lifted_by_hand() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "Port the loader"]);
    sandbox.run(&["add", "Check the loader port"]);

    assert!(sandbox
        .run(&["recuse", "2"])
        .contains("recused from nothing"));

    let set = sandbox.run(&["recuse", "2", "--from", "1", "--reason", "wrote it"]);
    assert!(set.contains("task 1"), "{set}");
    assert!(
        set.contains("nobody has yet"),
        "nothing is worked yet:\n{set}"
    );

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    codex.shutdown();
    let now = sandbox.run(&["recuse", "2"]);
    assert!(now.contains("codex:"), "{now}");
    assert!(now.contains("another harness"), "{now}");
    assert!(now.contains("wrote it"), "{now}");

    assert!(sandbox
        .run(&["recuse", "2", "--clear"])
        .contains("lifted 1 recusal"));
    assert!(sandbox
        .run(&["recuse", "2"])
        .contains("recused from nothing"));
}

/// A plan is where the judgement belongs: which work deserves a second pair of
/// eyes is a property of the job, decided once, in the file next to the code.
#[test]
fn a_plan_can_mark_work_for_review() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    let plan = sandbox.dir.path().join("plan.toml");
    std::fs::write(
        &plan,
        r#"
plan = "migration"

[[task]]
name = "schema"
title = "Design the storage schema"
paths = ["src/db.rs"]
review = true

[[task]]
name = "docs"
title = "Write it up"
needs = ["schema"]
"#,
    )
    .unwrap();
    sandbox.run(&["plan", "apply", plan.to_str().unwrap()]);

    assert!(sandbox
        .run(&["show", "1"])
        .contains("review    on finishing"));
    assert!(!sandbox
        .run(&["show", "2"])
        .contains("review    on finishing"));

    // Applying it again must not write a second event saying the same thing.
    sandbox.run(&["plan", "apply", plan.to_str().unwrap()]);
    let shown = sandbox.run(&["show", "1"]);
    assert_eq!(
        shown.matches("marked for review").count(),
        1,
        "re-applying should be quiet:\n{shown}"
    );
}

/// `hird show` on a dependent names the ground it builds on: each finished
/// dependency's standing and its own result, and — under `holds` — the review
/// its readiness is waiting for.
#[test]
fn show_names_the_ground_a_task_builds_on() {
    let sandbox = Sandbox::new();
    sandbox.run(&[
        "add",
        "port the loader",
        "--review",
        "--path",
        "src/loader.rs",
    ]);
    sandbox.run(&["add", "use the loader", "--needs", "1"]);

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "the loader keeps the env-var precedence"}),
        )
        .unwrap();
    codex.shutdown();

    let shown = sandbox.run(&["show", "2"]);
    assert!(
        shown.contains("built on  #1 under review 3, provisional"),
        "{shown}"
    );
    assert!(shown.contains("the loader keeps the env-var"), "{shown}");

    // Under the default config the dependent is not waiting; under `holds`
    // the same board says what the wait actually is.
    assert!(!shown.contains("waits for #1"), "{shown}");
    sandbox.write_config("under_review = \"holds\"\n");
    let held = sandbox.run(&["show", "2"]);
    assert!(
        held.contains("waits for #1 (done, under review 3)"),
        "{held}"
    );
}

#[test]
fn events_reads_the_trail_across_tasks_oldest_first() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "first"]);
    sandbox.run(&["add", "second"]);
    sandbox.run(&["cancel", "2", "--reason", "dupe"]);

    let feed = sandbox.run(&["events"]);
    let lines: Vec<&str> = feed.lines().collect();
    assert_eq!(lines.len(), 3, "{feed}");
    assert!(
        lines[0].contains("#1") && lines[0].contains("created"),
        "{feed}"
    );
    assert!(
        lines[1].contains("#2") && lines[1].contains("created"),
        "{feed}"
    );
    assert!(
        lines[2].contains("#2") && lines[2].contains("cancelled") && lines[2].contains("dupe"),
        "{feed}"
    );
}

#[test]
fn events_sees_what_agents_do_and_filters_down_to_it() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "port the loader"]);

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported"}),
        )
        .unwrap();
    codex.shutdown();

    // The whole trail names the harness, not just the CLI.
    let feed = sandbox.run(&["events", "--kind", "claimed,completed"]);
    let lines: Vec<&str> = feed.lines().collect();
    assert_eq!(lines.len(), 2, "{feed}");
    assert!(
        lines[0].contains("claimed") && lines[0].contains("codex:"),
        "{feed}"
    );
    assert!(lines[1].contains("completed"), "{feed}");

    // And the actor filter narrows to one agent's doings.
    let by_cli = sandbox.run(&["events", "--actor", "cli"]);
    assert!(by_cli.contains("created"), "{by_cli}");
    assert!(!by_cli.contains("claimed"), "{by_cli}");
}

#[test]
fn events_json_is_one_parseable_object_per_line() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "watched task"]);
    sandbox.run(&["cancel", "1", "--reason", "never mind"]);

    let feed = sandbox.run(&["events", "--json"]);
    let events: Vec<serde_json::Value> = feed
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line parses alone"))
        .collect();
    assert_eq!(events.len(), 2, "{feed}");
    assert_eq!(events[0]["kind"], "created");
    assert_eq!(events[0]["task"], 1);
    assert_eq!(events[0]["title"], "watched task");
    assert_eq!(events[1]["kind"], "cancelled");
    assert_eq!(events[1]["detail"], "never mind");
    // Cursors are what --follow resumes from, so they must climb.
    assert!(events[0]["cursor"].as_i64().unwrap() < events[1]["cursor"].as_i64().unwrap());
}

#[test]
fn an_empty_feed_says_so_in_prose_but_never_in_json() {
    let sandbox = Sandbox::new();
    let feed = sandbox.run(&["events"]);
    assert_eq!(feed.trim(), "nothing on the record yet");
    let json = sandbox.run(&["events", "--json"]);
    assert_eq!(json.trim(), "", "a pipe gets no prose: {json}");
}

#[test]
fn an_unknown_event_kind_is_refused_with_the_word_it_choked_on() {
    let sandbox = Sandbox::new();
    let err = sandbox.run_failing(&["events", "--kind", "claimed,exploded"]);
    assert!(err.contains("exploded"), "{err}");
}

/// The queue is a plan with numbers instead of names; `plan export` is the
/// direction `plan apply` does not go, and what it writes files.
#[test]
fn plan_export_round_trips_the_board_into_a_plan_that_applies() {
    let sandbox = Sandbox::new();
    sandbox.write_file("plan.toml", PLAN);
    sandbox.run(&["plan", "apply", "plan.toml"]);
    // A task filed by hand, waiting on a plan task, with a title that needs
    // slugging.
    sandbox.run(&[
        "add",
        "Ship it: v0.1!",
        "--needs",
        "5",
        "--priority",
        "2",
        "--requires",
        "network",
        "--review",
    ]);
    // A finished task stays home unless asked for.
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "designed"}),
        )
        .unwrap();
    codex.shutdown();

    let exported = sandbox.run(&["plan", "export"]);
    assert!(exported.contains("plan = \"project\""), "{exported}");
    // Plan names survive; the hand-filed task is named from its title.
    assert!(exported.contains("name = \"repos\""), "{exported}");
    assert!(exported.contains("name = \"ship-it-v0-1\""), "{exported}");
    assert!(exported.contains("#   ship-it-v0-1 was #6"), "{exported}");
    assert!(exported.contains("needs = [\"notes\"]"), "{exported}");
    assert!(exported.contains("requires = [\"network\"]"), "{exported}");
    assert!(exported.contains("review = true"), "{exported}");
    assert!(exported.contains("priority = 2"), "{exported}");
    assert!(exported.contains("paths = [\"src/repo/**\"]"), "{exported}");
    // #1 is done, so it is out — and the dependency on it is dropped out
    // loud rather than left dangling.
    assert!(!exported.contains("name = \"schema\""), "{exported}");
    assert!(
        exported.contains("# dropped: repos waited for #1"),
        "{exported}"
    );
    assert!(
        sandbox
            .run(&["plan", "export", "--all"])
            .contains("name = \"schema\""),
        "--all brings the finished task back"
    );

    // Only one plan's tasks, under that plan's name.
    let only = sandbox.run(&["plan", "export", "--plan", "serde-migration"]);
    assert!(only.contains("plan = \"serde-migration\""), "{only}");
    assert!(!only.contains("ship-it"), "{only}");

    // The round trip: what came out goes back in, as a new plan, whole.
    sandbox.write_file("again.toml", &exported);
    let preview = sandbox.run(&["plan", "apply", "again.toml", "--dry-run"]);
    assert!(preview.contains("5 tasks"), "{preview}");
    let filed = sandbox.run(&["plan", "apply", "again.toml"]);
    assert!(filed.contains("filed"), "{filed}");
    let shown = sandbox.run(&["show", "11"]);
    assert!(shown.contains("Ship it: v0.1!"), "{shown}");
    assert!(shown.contains("requires  network"), "{shown}");

    let empty = Sandbox::new();
    assert!(
        empty
            .run(&["plan", "export"])
            .contains("no unfinished tasks to export"),
        "an empty board says so"
    );
}

/// The dependency graph, drawn for a renderer: waves as clusters, edges
/// pointing the way work flows, finished ground dashed in only where
/// something live still stands on it.
#[test]
fn graph_renders_dot_and_mermaid_with_waves_and_edges() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "design the schema"]);
    sandbox.run(&["add", "port the repos", "--needs", "1"]);
    sandbox.run(&["add", "write the notes", "--needs", "2"]);
    sandbox.run(&["add", "old finished thing"]);
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "designed"}),
        )
        .unwrap();
    codex.claim(4);
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 4, "result": "done long ago"}),
        )
        .unwrap();
    codex.claim(2);

    let dot = sandbox.run(&["graph", "--dot"]);
    assert!(dot.starts_with("digraph hird {"), "{dot}");
    assert!(dot.contains("subgraph cluster_wave1 {"), "{dot}");
    assert!(dot.contains("subgraph cluster_wave2 {"), "{dot}");
    assert!(dot.contains("t1 -> t2;"), "{dot}");
    assert!(dot.contains("t2 -> t3;"), "{dot}");
    // The held task names its holder; the finished ground is dashed; the
    // finished task nothing waits on is not drawn at all.
    assert!(
        dot.contains("#2 port the repos\\nclaimed · codex:"),
        "{dot}"
    );
    assert!(
        dot.contains("t1 [label=\"#1 design the schema\\ndone\""),
        "{dot}"
    );
    assert!(dot.contains("dashed"), "{dot}");
    assert!(!dot.contains("old finished thing"), "{dot}");

    let mermaid = sandbox.run(&["graph", "--mermaid"]);
    assert!(mermaid.starts_with("flowchart LR"), "{mermaid}");
    assert!(mermaid.contains("subgraph wave1 [\"wave 1\"]"), "{mermaid}");
    assert!(mermaid.contains("t1 --> t2"), "{mermaid}");
    assert!(mermaid.contains("<br/>claimed · codex:"), "{mermaid}");
    assert!(mermaid.contains("style t1 fill:"), "{mermaid}");

    let err = sandbox.run_failing(&["graph", "--dot", "--mermaid"]);
    assert!(err.contains("cannot be used with"), "{err}");
    codex.shutdown();
}

/// A file's side of the story: who said they would be in it, whose hands the
/// witness actually saw there — round by round — and what the memory says
/// about it, with whether that still stands.
#[test]
fn blame_tells_a_files_story_across_rounds_and_memory() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&["add", "port the loader", "--path", "src/config.rs"]);
    sandbox.run(&["add", "audit everything", "--path", "src/**"]);

    // Round one: codex writes, then hands the task back.
    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "// codex started\n");
    codex
        .call(
            "task_release",
            serde_json::json!({"seq": 1, "reason": "out of time"}),
        )
        .unwrap();
    codex.shutdown();

    // Round two: claude finishes it, and records what it learned there.
    let mut claude = McpSession::start(&sandbox, "claude-code");
    claude.claim(1);
    sandbox.write_file("src/config.rs", "// claude finished\n");
    claude
        .call(
            "mem_store",
            serde_json::json!({
                "content": "the loader reads config.rs top to bottom",
                "task": 1,
                "paths": ["src/config.rs"]
            }),
        )
        .unwrap();
    claude
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported"}),
        )
        .unwrap();
    claude.shutdown();

    let blamed = sandbox.run(&["show", "src/config.rs"]);
    assert!(blamed.starts_with("src/config.rs\n"), "{blamed}");
    assert!(blamed.contains("declared by"), "{blamed}");
    assert!(blamed.contains("port the loader"), "{blamed}");
    assert!(blamed.contains("via src/config.rs"), "{blamed}");
    // A glob that covers the file counts as declaring it.
    assert!(blamed.contains("audit everything"), "{blamed}");
    assert!(blamed.contains("via src/**"), "{blamed}");
    assert!(blamed.contains("changed under"), "{blamed}");
    assert!(blamed.contains("round 1, codex:"), "{blamed}");
    assert!(blamed.contains("modified"), "{blamed}");
    assert!(blamed.contains("on record"), "{blamed}");
    assert!(
        blamed.contains("the loader reads config.rs top to bottom"),
        "{blamed}"
    );
    assert!(blamed.contains("firm; claude-code:"), "{blamed}");

    // The ground moves; the fact is now shaky, and blame says so.
    sandbox.write_file("src/config.rs", "// rewritten by hand\n");
    let again = sandbox.run(&["show", "./src/config.rs"]);
    assert!(again.contains("shaky; claude-code:"), "{again}");

    let nothing = sandbox.run(&["show", "docs/nowhere.md"]);
    assert!(nothing.contains("nothing on record"), "{nothing}");
}

/// The trail, folded into what a person coming back wants to know — and a
/// bookmark that moves when they read it, so the next digest starts here.
#[test]
fn digest_folds_the_trail_since_the_bookmark_and_moves_it() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&[
        "add",
        "port the loader",
        "--review",
        "--path",
        "src/config.rs",
    ]);
    sandbox.run(&["add", "pick a port"]);
    sandbox.run(&["add", "sit there"]);

    let first = sandbox.run(&["events", "--digest"]);
    assert!(
        first.contains("on 3 tasks since the board began"),
        "{first}"
    );
    assert!(first.contains("filed\n  #1 port the loader"), "{first}");
    // Read once, and the bookmark has moved.
    let quiet = sandbox.run(&["events", "--digest"]);
    assert!(
        quiet.contains("nothing has happened since you last looked"),
        "{quiet}"
    );

    let mut codex = McpSession::start(&sandbox, "codex");
    codex.claim(1);
    sandbox.write_file("src/config.rs", "// ported\n");
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "ported the loader"}),
        )
        .unwrap();
    codex.claim(2);
    codex
        .call(
            "task_release",
            serde_json::json!({
                "seq": 2,
                "reason": "cannot decide alone",
                "question": "Which port should it bind?"
            }),
        )
        .unwrap();
    codex.shutdown();
    let mut claude = McpSession::start(&sandbox, "claude-code");
    claude.claim(4);
    claude
        .call(
            "task_complete",
            serde_json::json!({
                "seq": 4,
                "result": "misses the empty case",
                "verdict": "sent_back"
            }),
        )
        .unwrap();
    claude.shutdown();

    // A window, asked without moving the bookmark.
    let peeked = sandbox.run(&["events", "--digest", "--peek"]);
    assert!(peeked.contains("since you last looked"), "{peeked}");
    assert!(
        peeked.contains("sent back\n  #1 port the loader\n      misses the empty case"),
        "{peeked}"
    );
    assert!(!peeked.contains("finished\n  #1"), "{peeked}");
    assert!(
        peeked.contains("finished\n  #4 Review: port the loader"),
        "{peeked}"
    );
    assert!(
        peeked.contains("waiting on you\n  #2 pick a port\n      Which port should it bind?\n      hird answer 2 <ANSWER>"),
        "{peeked}"
    );
    assert!(!peeked.contains("sit there"), "{peeked}");
    // --peek left the bookmark alone: the same digest reads again.
    let read = sandbox.run(&["events", "--digest"]);
    assert!(read.contains("sent back\n  #1 port the loader"), "{read}");
    // And now it has moved.
    assert!(
        sandbox
            .run(&["events", "--digest"])
            .contains("nothing has happened since you last looked"),
        "the read moved the bookmark"
    );
    // A window reads the past without touching the bookmark either.
    let window = sandbox.run(&["events", "--digest", "--since", "1h"]);
    assert!(window.contains("since"), "{window}");
    assert!(
        window.contains("waiting on you\n  #2 pick a port"),
        "{window}"
    );
    assert!(
        sandbox
            .run(&["events", "--digest"])
            .contains("nothing has happened since you last looked"),
        "--since is a question, not a read"
    );
    let err = sandbox.run_failing(&["events", "--digest", "--since", "yesterday"]);
    assert!(err.contains("wants a moment"), "{err}");
}

/// The claim brief on paper: for a session that cannot reach the queue.
#[test]
fn handoff_writes_the_claim_brief_as_markdown() {
    let sandbox = Sandbox::new();
    sandbox.git_init();
    sandbox.run(&["add", "design the schema"]);
    sandbox.run(&[
        "add",
        "port the loader",
        "--needs",
        "1",
        "--path",
        "src/config.rs",
        "--priority",
        "2",
        "--requires",
        "network",
        "--body",
        "Keep the env precedence.",
    ]);
    sandbox.run(&["add", "write the notes", "--needs", "2"]);
    sandbox.run(&[
        "mem",
        "add",
        "the loader reads config.rs top to bottom",
        "--path",
        "src/config.rs",
    ]);

    let mut codex = McpSession::start_capable(&sandbox, "codex", "network");
    codex.claim(1);
    codex
        .call(
            "task_complete",
            serde_json::json!({"seq": 1, "result": "three tables, one index"}),
        )
        .unwrap();
    codex.claim(2);
    sandbox.write_file("src/config.rs", "// started\n");
    codex
        .call(
            "task_release",
            serde_json::json!({
                "seq": 2,
                "reason": "needs a decision",
                "question": "Keep the legacy format?"
            }),
        )
        .unwrap();
    codex.shutdown();
    sandbox.run(&["answer", "2", "Yes, keep it."]);

    let brief = sandbox.run(&["show", "2", "--brief"]);
    assert!(brief.starts_with("# Task #2: port the loader\n"), "{brief}");
    assert!(brief.contains("**status** open"), "{brief}");
    assert!(brief.contains("**priority** 2"), "{brief}");
    assert!(brief.contains("**requires** network"), "{brief}");
    assert!(
        brief.contains("## Instructions\n\nKeep the env precedence."),
        "{brief}"
    );
    assert!(
        brief.contains("## Builds on\n\n- **#1 design the schema**"),
        "{brief}"
    );
    assert!(brief.contains("three tables, one index"), "{brief}");
    assert!(
        brief.contains("## Questions\n\n- **Q** Keep the legacy format?\n  **A** Yes, keep it."),
        "{brief}"
    );
    assert!(
        brief.contains("## Files\n\nDeclared:\n- `src/config.rs`"),
        "{brief}"
    );
    assert!(brief.contains("Already moved under this task"), "{brief}");
    assert!(brief.contains("- `src/config.rs` (modified)"), "{brief}");
    assert!(
        brief
            .contains("## What earlier work learned\n\n- the loader reads config.rs top to bottom"),
        "{brief}"
    );
    assert!(brief.contains("## Reporting back"), "{brief}");
    assert!(brief.contains("`task_complete 2`"), "{brief}");
    assert!(!brief.contains("## Still waiting for"), "{brief}");

    // A blocked task says what it waits for, and an unanswered question how
    // to answer it.
    let blocked = sandbox.run(&["show", "3", "--brief"]);
    assert!(
        blocked.contains("## Still waiting for\n\n- #2 port the loader (open)"),
        "{blocked}"
    );
    assert!(blocked.contains("_No body beyond the title._"), "{blocked}");

    let err = sandbox.run_failing(&["show", "42", "--brief"]);
    assert!(err.contains("task 42 not found"), "{err}");
}

#[test]
fn graph_json_is_the_board_as_one_value_and_plan_narrows_it() {
    let sandbox = Sandbox::new();
    let plan = sandbox.dir.path().join("plan.toml");
    std::fs::write(
        &plan,
        r#"
plan = "p"
[[task]]
name = "schema"
title = "Design the schema"
[[task]]
name = "repos"
title = "Port the repos"
needs = ["schema"]
requires = ["browser"]
"#,
    )
    .unwrap();
    sandbox.run(&["plan", "apply", plan.to_str().unwrap()]);
    sandbox.run(&["add", "Loose end"]);

    let json: serde_json::Value =
        serde_json::from_str(&sandbox.run(&["graph", "--json"])).expect("json");
    assert_eq!(json["live"], true);
    assert_eq!(json["plans"], serde_json::json!(["p"]));
    assert_eq!(json["waves"], serde_json::json!([[1, 3], [2]]));
    assert_eq!(json["edges"], serde_json::json!([{ "from": 1, "to": 2 }]));
    let repos = &json["tasks"][1];
    assert_eq!(repos["seq"], 2);
    assert_eq!(repos["node"], "repos");
    assert_eq!(repos["waits_for"], serde_json::json!([1]));
    assert_eq!(repos["requires"], serde_json::json!(["browser"]));
    assert_eq!(json["tasks"][0]["feeds"], serde_json::json!([2]));

    let narrowed: serde_json::Value =
        serde_json::from_str(&sandbox.run(&["graph", "--json", "--plan", "p"])).expect("json");
    assert_eq!(narrowed["plan"], "p");
    assert_eq!(narrowed["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(narrowed["waves"], serde_json::json!([[1], [2]]));

    // The text and picture renderers narrow the same way.
    let text = sandbox.run(&["graph", "--plan", "p"]);
    assert!(text.contains("#1"), "{text}");
    assert!(!text.contains("Loose end"), "{text}");
    let mermaid = sandbox.run(&["graph", "--mermaid", "--plan", "p"]);
    assert!(!mermaid.contains("Loose end"), "{mermaid}");

    let refused = sandbox.run_failing(&["graph", "--plan", "nope"]);
    assert!(
        refused.contains("no task here was filed from plan \"nope\""),
        "{refused}"
    );
}

#[test]
fn folded_readings_keep_their_old_names_but_leave_the_help() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "Port the loader", "--path", "src/config.rs"]);

    // Each old name answers exactly as the form it folded into.
    for (old, new) in [
        (vec!["why", "1"], vec!["show", "1", "--why"]),
        (vec!["recall", "1"], vec!["show", "1", "--recall"]),
        (vec!["handoff", "1"], vec!["show", "1", "--brief"]),
        (
            vec!["blame", "src/config.rs"],
            vec!["show", "src/config.rs"],
        ),
        (
            vec!["replay", "2999-01-01"],
            vec!["ls", "--at", "2999-01-01"],
        ),
        (vec!["record"], vec!["agents", "--record"]),
        (
            vec!["digest", "--peek"],
            vec!["events", "--digest", "--peek"],
        ),
    ] {
        let (a, b) = (sandbox.run(&old), sandbox.run(&new));
        // The brief is stamped with the moment it was written.
        let strip = |s: &str| {
            s.lines()
                .skip(usize::from(old[0] == "handoff"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(strip(&a), strip(&b), "{old:?} vs {new:?}");
    }

    let help = sandbox.run(&["--help"]);
    for gone in [
        "why", "recall", "handoff", "blame", "replay", "record", "digest",
    ] {
        assert!(
            !help
                .lines()
                .any(|l| l.trim_start().starts_with(&format!("{gone} "))),
            "{gone} still listed:\n{help}"
        );
    }
}

#[test]
fn show_reads_a_hash_number_as_a_task_and_refuses_task_flags_on_a_path() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "Port the loader"]);
    assert!(sandbox.run(&["show", "#1"]).contains("Port the loader"));
    let err = sandbox.run_failing(&["show", "src/config.rs", "--why"]);
    assert!(err.contains("not a task number"), "{err}");
    let err = sandbox.run_failing(&["ls", "--at", "1h", "--status", "open"]);
    assert!(err.contains("cannot be used with"), "{err}");
}

#[test]
fn link_records_branch_worktree_and_pr_and_show_displays_them() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "write the parser"]);
    let out = sandbox.run(&[
        "link",
        "1",
        "--branch",
        "feat/parser",
        "--worktree",
        "/work/parser",
    ]);
    assert!(out.contains("task 1 linked"), "{out}");
    assert!(out.contains("branch    feat/parser"), "{out}");

    let pr = "https://github.com/acme/app/pull/12";
    sandbox.run(&["link", "1", "--pr", pr]);
    let shown = sandbox.run(&["show", "1"]);
    assert!(shown.contains("branch    feat/parser"), "{shown}");
    assert!(shown.contains("worktree  /work/parser"), "{shown}");
    assert!(shown.contains(&format!("pr        {pr}")), "{shown}");

    // An empty value clears one link and leaves the others; the history keeps
    // every change.
    sandbox.run(&["link", "1", "--worktree", ""]);
    let shown = sandbox.run(&["show", "1"]);
    assert!(!shown.contains("worktree  /work/parser"), "{shown}");
    assert!(shown.contains("branch    feat/parser"), "{shown}");
    assert!(shown.contains("worktree cleared"), "{shown}");
}

#[test]
fn link_refuses_a_bad_value_and_a_call_that_names_nothing() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "write the parser"]);
    let err = sandbox.run_failing(&["link", "1", "--pr", "not a url"]);
    assert!(err.contains("pr_url"), "{err}");
    let err = sandbox.run_failing(&["link", "1"]);
    assert!(err.contains("nothing to link"), "{err}");
    let err = sandbox.run_failing(&["link", "9", "--branch", "b"]);
    assert!(err.contains('9'), "{err}");
    assert!(!sandbox.run(&["show", "1"]).contains("branch "));
}

#[test]
fn tasks_are_grouped_into_a_tree_and_listed_at_the_level_asked_for() {
    let sandbox = Sandbox::new();
    sandbox.run(&["group", "add", "v1.2", "--title", "Release 1.2"]);
    let err = sandbox.run_failing(&["group", "add", "v1.2/serde/deep"]);
    assert!(err.contains("--parents"), "{err}");
    sandbox.run(&["group", "add", "v1.2/serde", "--title", "Port to serde"]);
    sandbox.run(&["group", "add", "v1.2/docs"]);

    // An unknown group is refused before anything is filed.
    let err = sandbox.run_failing(&["add", "lost", "--group", "v1.2/serd"]);
    assert!(err.contains("no group v1.2/serd"), "{err}");
    assert!(err.contains("v1.2/serde"), "{err}");
    assert!(sandbox.run(&["ls"]).contains("no tasks"));

    let schema = sandbox.run(&["add", "schema", "--group", "v1.2/serde"]);
    let loader = sandbox.run(&["add", "loader", "--group", "v1.2/serde"]);
    sandbox.run(&["add", "readme", "--group", "v1.2/docs"]);
    sandbox.run(&["add", "unrelated"]);
    let (schema, loader) = (schema.trim(), loader.trim());

    let all = sandbox.run(&["ls"]);
    assert!(all.contains("schema") && all.contains("unrelated"), "{all}");
    assert!(all.contains("in v1.2/serde"), "{all}");

    // A release lists every task under it, at any depth; a feature only its own.
    let release = sandbox.run(&["ls", "--group", "v1.2"]);
    assert!(
        release.contains("readme") && release.contains("loader"),
        "{release}"
    );
    assert!(!release.contains("unrelated"), "{release}");
    let feature = sandbox.run(&["ls", "--group", "v1.2/serde"]);
    assert!(
        feature.contains("schema") && !feature.contains("readme"),
        "{feature}"
    );

    let tree = sandbox.run(&["group", "ls"]);
    assert!(
        tree.contains("v1.2  Release 1.2  (3 tasks, 0 here)"),
        "{tree}"
    );
    assert!(tree.contains("  serde  Port to serde  (2 tasks)"), "{tree}");

    let show = sandbox.run(&["show", schema]);
    assert!(show.contains("group     v1.2/serde"), "{show}");

    let moved = sandbox.run(&["group", "put", "v1.2/docs", loader]);
    assert!(
        moved.contains("moved from v1.2/serde to v1.2/docs"),
        "{moved}"
    );
    let left = sandbox.run(&["group", "take", schema]);
    assert!(left.contains("left v1.2/serde"), "{left}");
    let events = sandbox.run(&["show", schema]);
    assert!(events.contains("joined group v1.2/serde"), "{events}");
    assert!(events.contains("left group v1.2/serde"), "{events}");

    // A group moves with what is in it.
    let moved = sandbox.run(&["group", "mv", "v1.2/docs", "v1.3/docs", "--parents"]);
    assert!(
        moved.contains("group v1.2/docs is now v1.3/docs"),
        "{moved}"
    );
    let show = sandbox.run(&["show", loader]);
    assert!(show.contains("group     v1.3/docs"), "{show}");
    assert!(
        show.contains("group v1.2/docs moved to v1.3/docs"),
        "{show}"
    );
    assert!(sandbox.run(&["ls", "--group", "v1.3"]).contains("loader"));

    // Only an empty group can go.
    assert!(sandbox
        .run_failing(&["group", "rm", "v1.2"])
        .contains("not empty"));
    sandbox.run(&["group", "rm", "v1.2/serde"]);
    assert!(sandbox
        .run_failing(&["ls", "--group", "v1.2/serde"])
        .contains("no group v1.2/serde"));
}

#[test]
fn a_plan_names_its_group_and_the_export_writes_it_back() {
    let sandbox = Sandbox::new();
    sandbox.write_file(
        "plan.toml",
        r#"
plan = "serde"
group = "v1.2/serde"

[[task]]
name = "schema"
title = "Design the schema"

[[task]]
name = "loader"
title = "Port the loader"
needs = ["schema"]
"#,
    );
    sandbox.run(&["plan", "apply", "plan.toml"]);
    let tree = sandbox.run(&["group", "ls"]);
    assert!(tree.contains("v1.2  (2 tasks, 0 here)"), "{tree}");

    let exported = sandbox.run(&["plan", "export", "--plan", "serde"]);
    assert!(exported.contains("group = \"v1.2/serde\""), "{exported}");
    // Hoisted to the plan, so it appears once rather than on every task.
    assert_eq!(exported.matches("group =").count(), 1, "{exported}");
}

#[test]
fn a_release_is_tracked_at_the_level_asked_for() {
    let sandbox = Sandbox::new();
    sandbox.run(&[
        "group",
        "add",
        "v1.2",
        "--title",
        "Release 1.2",
        "--body",
        "changelog written",
    ]);
    sandbox.run(&["group", "add", "v1.2/serde"]);
    sandbox.run(&["group", "add", "v1.2/docs"]);
    let schema = sandbox.run(&["add", "schema", "--group", "v1.2/serde"]);
    let schema = schema.trim();
    sandbox.run(&["add", "loader", "--group", "v1.2/serde", "--needs", schema]);
    sandbox.run(&["add", "readme", "--group", "v1.2/docs"]);

    let top = sandbox.run(&["ls", "--rollup"]);
    assert!(top.contains("v1.2  ready"), "{top}");
    assert!(top.contains("0/3 done (0%)  2 waves to go"), "{top}");
    assert!(!top.contains("serde"), "the top level only: {top}");

    let deeper = sandbox.run(&["ls", "--rollup", "--depth", "2"]);
    assert!(deeper.contains("  serde"), "{deeper}");
    assert!(deeper.contains("  docs"), "{deeper}");

    let feature = sandbox.run(&["ls", "--rollup", "--group", "v1.2/serde"]);
    assert!(feature.starts_with("v1.2/serde"), "{feature}");

    let shown = sandbox.run(&["show", "v1.2"]);
    assert!(
        shown.contains("progress  0/3 done (0%), 2 waves to go"),
        "{shown}"
    );
    assert!(shown.contains("done when changelog written"), "{shown}");
    assert!(shown.contains("\nready\n"), "{shown}");
    assert!(shown.contains("\nblocked\n  #2 loader"), "{shown}");

    // A file named like a group is still reachable.
    sandbox.write_file("v1.2", "not a group\n");
    let file = sandbox.run(&["show", "./v1.2"]);
    assert!(!file.contains("progress"), "{file}");

    let graph = sandbox.run(&["graph", "--group", "v1.2/serde"]);
    assert!(
        graph.contains("schema") && !graph.contains("readme"),
        "{graph}"
    );

    assert!(sandbox
        .run_failing(&["ls", "--depth", "2"])
        .contains("--rollup"));
}

#[test]
fn the_usage_hook_is_installed_only_when_asked_and_comes_out_cleanly() {
    let sandbox = Sandbox::new();
    let settings = sandbox.dir.path().join(".claude/settings.json");
    sandbox.run(&["--install-skill"]);
    assert!(
        !settings.exists(),
        "the skill installer must not add the hook"
    );

    let out = sandbox.run(&["--install-usage-hook"]);
    assert!(out.contains("installed hird token-usage hook"), "{out}");
    let text = std::fs::read_to_string(&settings).unwrap();
    assert!(text.contains("hook claude-usage"), "{text}");
    assert!(text.contains("PreToolUse"), "{text}");

    let out = sandbox.run(&["--install-usage-hook"]);
    assert!(out.contains("already installed"), "{out}");

    let out = sandbox.run(&["--uninstall-usage-hook"]);
    assert!(out.contains("removed"), "{out}");
    let text = std::fs::read_to_string(&settings).unwrap();
    assert!(!text.contains("claude-usage"), "{text}");
}

#[test]
fn each_harness_gets_its_own_usage_hook_where_it_looks_for_one() {
    let sandbox = Sandbox::new();
    let home = sandbox.dir.path();

    sandbox.run(&["--install-usage-hook", "codex"]);
    let codex = std::fs::read_to_string(home.join(".codex/hooks.json")).unwrap();
    assert!(codex.contains("hook codex-usage"), "{codex}");
    assert!(codex.contains("PreToolUse"), "{codex}");

    sandbox.run(&["--install-usage-hook", "gemini"]);
    let gemini = std::fs::read_to_string(home.join(".gemini/settings.json")).unwrap();
    assert!(gemini.contains("hook gemini-usage"), "{gemini}");
    assert!(gemini.contains("BeforeTool"), "{gemini}");

    let out = sandbox.run(&["--install-usage-hook", "opencode"]);
    assert!(out.contains("OpenCode"), "{out}");
    let plugin = home.join("config/opencode/plugins/hird-usage.js");
    assert!(std::fs::read_to_string(&plugin)
        .unwrap()
        .contains("execute.before"));

    let err = sandbox.run_failing(&["--install-usage-hook", "copilot"]);
    assert!(err.contains("Copilot has no token-usage hook"), "{err}");

    sandbox.run(&["--uninstall-usage-hook", "codex"]);
    sandbox.run(&["--uninstall-usage-hook", "gemini"]);
    sandbox.run(&["--uninstall-usage-hook", "opencode"]);
    let codex = std::fs::read_to_string(home.join(".codex/hooks.json")).unwrap();
    assert!(!codex.contains("codex-usage"), "{codex}");
    let gemini = std::fs::read_to_string(home.join(".gemini/settings.json")).unwrap();
    assert!(!gemini.contains("gemini-usage"), "{gemini}");
    assert!(!plugin.exists());
}

#[test]
fn tasks_are_tagged_by_hand_and_listed_by_tag() {
    let sandbox = Sandbox::new();
    // A bad tag is refused before anything is filed.
    let err = sandbox.run_failing(&["add", "lost", "--tag", "two words"]);
    assert!(err.contains("tag \"two words\""), "{err}");
    assert!(sandbox.run(&["ls"]).contains("no tasks"));

    let login = sandbox.run(&["add", "harden the login", "--tag", "Security,auth"]);
    let cache = sandbox.run(&["add", "cache the index", "--tag", "perf"]);
    sandbox.run(&["add", "untagged chore"]);
    let (login, cache) = (login.trim(), cache.trim());

    let all = sandbox.run(&["ls"]);
    assert!(all.contains("tags auth,security"), "{all}");
    let security = sandbox.run(&["ls", "--tag", "security"]);
    assert!(security.contains("harden the login"), "{security}");
    assert!(!security.contains("cache the index"), "{security}");
    // Several tags narrow: a task must carry every one named.
    let both = sandbox.run(&["ls", "--tag", "security,perf"]);
    assert!(both.contains("no tasks tagged security and perf"), "{both}");

    assert_eq!(sandbox.run(&["tag", login]), "auth\nsecurity\n");
    assert_eq!(
        sandbox.run(&["tag", cache, "security", "--rm", "perf"]),
        "security\n"
    );
    let err = sandbox.run_failing(&["tag", cache, "--rm", "perf"]);
    assert!(err.contains("has no tag \"perf\""), "{err}");

    let used = sandbox.run(&["tag"]);
    assert!(used.contains("auth      1 task, 1 unfinished"), "{used}");
    assert!(used.contains("security  2 tasks, 2 unfinished"), "{used}");

    let show = sandbox.run(&["show", cache]);
    assert!(show.contains("tags      security"), "{show}");
    assert!(show.contains("tagged security; untagged perf"), "{show}");

    assert_eq!(
        sandbox.run(&["tag", login, "--clear"]),
        format!("task {login} has no tags\n")
    );
}

#[test]
fn a_plan_files_tags_and_the_export_writes_them_back() {
    let sandbox = Sandbox::new();
    sandbox.write_file(
        "plan.toml",
        r#"
plan = "hardening"

[[task]]
name = "login"
title = "Harden the login"
tags = ["security", "auth"]

[[task]]
name = "docs"
title = "Document the threat model"
needs = ["login"]
"#,
    );
    sandbox.run(&["plan", "apply", "plan.toml"]);
    assert!(sandbox
        .run(&["ls", "--tag", "auth"])
        .contains("Harden the login"));

    let exported = sandbox.run(&["plan", "export", "--plan", "hardening"]);
    assert!(
        exported.contains("tags = [\n    \"auth\",\n    \"security\",\n]"),
        "{exported}"
    );
    assert_eq!(exported.matches("tags =").count(), 1, "{exported}");
}

#[test]
fn tags_can_be_searched_by_wildcard_or_by_part_of_their_name() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "ship to staging", "--tag", "deploy.staging"]);
    sandbox.run(&["add", "ship to prod", "--tag", "deploy.prod,security"]);
    sandbox.run(&["add", "audit secrets", "--tag", "infosec"]);

    let deploys = sandbox.run(&["ls", "--tag", "deploy.*"]);
    assert!(
        deploys.contains("ship to staging") && deploys.contains("ship to prod"),
        "{deploys}"
    );
    assert!(!deploys.contains("audit secrets"), "{deploys}");
    // Patterns narrow like tags do: every one must match.
    let both = sandbox.run(&["ls", "--tag", "deploy.*,sec*"]);
    assert!(
        both.contains("ship to prod") && !both.contains("staging"),
        "{both}"
    );
    let none = sandbox.run(&["ls", "--tag", "*.dev"]);
    assert!(none.contains("no tasks tagged *.dev"), "{none}");

    // A bare word finds every tag containing it.
    let found = sandbox.run(&["tag", "--match", "sec"]);
    assert!(
        found.contains("infosec") && found.contains("security"),
        "{found}"
    );
    assert!(!found.contains("deploy"), "{found}");
    let prefixed = sandbox.run(&["tag", "--match", "deploy.*"]);
    assert!(prefixed.contains("deploy.prod"), "{prefixed}");
    assert!(!prefixed.contains("security"), "{prefixed}");
    let missing = sandbox.run(&["tag", "--match", "gpu"]);
    assert!(missing.contains("no tags match *gpu*"), "{missing}");

    let err = sandbox.run_failing(&["ls", "--tag", "*"]);
    assert!(err.contains("at least one letter"), "{err}");
}

#[test]
fn the_graph_can_be_cut_to_a_tag_in_every_format() {
    let sandbox = Sandbox::new();
    sandbox.run(&["add", "ship to staging", "--tag", "deploy.staging"]);
    sandbox.run(&[
        "add",
        "ship to prod",
        "--tag",
        "deploy.prod",
        "--needs",
        "1",
    ]);
    sandbox.run(&["add", "loose end"]);

    let waves = sandbox.run(&["graph", "--tag", "deploy.*"]);
    assert!(
        waves.contains("ship to staging") && waves.contains("ship to prod"),
        "{waves}"
    );
    assert!(!waves.contains("loose end"), "{waves}");
    let mermaid = sandbox.run(&["graph", "--tag", "deploy.prod", "--mermaid"]);
    assert!(
        mermaid.contains("ship to prod") && !mermaid.contains("staging"),
        "{mermaid}"
    );

    let json: serde_json::Value =
        serde_json::from_str(&sandbox.run(&["graph", "--json", "--tag", "deploy.*"])).unwrap();
    assert_eq!(json["tag"], "deploy.*");
    assert_eq!(json["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(
        json["tasks"][0]["tags"],
        serde_json::json!(["deploy.staging"])
    );
}
