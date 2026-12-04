//! The server's own behaviour: who gets in, and as whom.

use crate::roster::Roster;

/// A roster with one worker, for tests that only care about the HTTP edge.
fn one_worker() -> Roster {
    Roster::parse(
        r#"
project = "/srv/acme"
[[worker]]
token = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
identity = "ana"
"#,
    )
    .unwrap()
}

/// The roster is the whole authorization story, so the thing worth pinning is
/// that a token resolves to exactly one person and nothing else does.
#[test]
fn only_a_rostered_token_names_anybody() {
    let roster = one_worker();
    assert_eq!(
        roster
            .worker("aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap()
            .identity,
        "ana"
    );
    assert!(roster.worker("").is_none());
    assert!(roster.worker("aaaaaaaaaaaaaaaaaaaaaaaaaaa").is_none());
    assert!(roster
        .worker("Bearer aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .is_none());
}

fn factory_roster(extra: &str) -> anyhow::Result<Roster> {
    Roster::parse(&format!(
        r#"
project = "/srv/acme"
{extra}
"#
    ))
}

#[test]
fn a_roster_without_roles_runs_no_factory() {
    assert!(one_worker().factory().is_none());
    assert!(one_worker()
        .worker("aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .unwrap()
        .roles
        .is_empty());
}

#[test]
fn roles_and_the_model_come_from_the_roster() {
    let roster = factory_roster(
        r#"
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
harness = "claude-code"
roles = ["builder", "reviewer"]
model = "some-model-1"
"#,
    )
    .unwrap();
    let worker = roster.worker("bbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
    assert_eq!(worker.roles.to_string(), "builder+reviewer");
    assert_eq!(worker.model.as_deref(), Some("some-model-1"));
    // Any role turns the factory on, with the approved defaults.
    assert_eq!(roster.factory().unwrap().max_attempts, 3);
}

#[test]
fn a_builder_or_reviewer_must_pin_its_harness() {
    for role in ["builder", "reviewer"] {
        let err = factory_roster(&format!(
            r#"
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
roles = ["{role}"]
"#
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("pins no harness"), "{role}: {err}");
    }
    // CI and humans do not review, so need not pin one.
    factory_roster(
        r#"
[[worker]]
token = "cccccccccccccccccccccccccccc"
identity = "ci"
roles = ["ci"]
"#,
    )
    .unwrap();
}

#[test]
fn an_unknown_role_or_policy_key_is_refused() {
    let err = factory_roster(
        r#"
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
harness = "codex"
roles = ["admin"]
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown role"), "{err}");
    assert!(factory_roster(
        r#"
[factory]
max_attempt = 2
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
"#,
    )
    .is_err());
}

#[test]
fn a_factory_table_sets_the_policy() {
    let roster = factory_roster(
        r#"
[factory]
max_attempts = 5
require_ci_before_review = true
[[worker]]
token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
identity = "bo"
"#,
    )
    .unwrap();
    let policy = roster.factory().unwrap();
    assert_eq!(policy.max_attempts, 5);
    assert!(policy.require_ci_before_review);
}

// ------------------------------------------------- the two lifecycles over HTTP

mod http {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use hird::config::Config;
    use hird::mcp::Shared;
    use hird::Db;
    use serde_json::{json, Value};
    use tower_service::Service;

    use crate::roster::Roster;
    use crate::{is_stateless, route, Fleet};

    const TOKEN: &str = "builder-token-0123456789abcdef";

    fn app() -> (axum::Router, Arc<Shared>) {
        let roster = Roster::parse(&format!(
            r#"
project = "/srv/acme"
[[worker]]
token = "{TOKEN}"
identity = "ana"
harness = "claude-code"
"#
        ))
        .unwrap();
        let shared = Arc::new(Shared::new(
            Db::open_in_memory().unwrap(),
            Config::default(),
        ));
        let fleet = Fleet::assemble(&roster, shared.clone(), &Config::default()).unwrap();
        let app = axum::Router::new()
            .fallback(axum::routing::any(route))
            .with_state(fleet);
        (app, shared)
    }

    struct Answer {
        session: Option<String>,
        message: Value,
    }

    async fn post(app: &axum::Router, headers: &[(&str, &str)], body: Value) -> Answer {
        let mut request = Request::post("/mcp")
            .header("host", "127.0.0.1:7474")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = app.clone().call(request).await.unwrap();
        let session = response
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        // An event stream may open with an empty priming event.
        let message = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .unwrap_or_else(|| serde_json::from_str(&text).unwrap_or(Value::Null));
        Answer { session, message }
    }

    /// The tool's answer, or its refusal as `Err`.
    fn result(answer: &Answer) -> Result<Value, String> {
        let result = &answer.message["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no tool result: {}", answer.message))
            .to_string();
        if result["isError"].as_bool().unwrap_or(false) {
            return Err(text);
        }
        Ok(serde_json::from_str(&text).unwrap())
    }

    async fn stateless(app: &axum::Router, tool: &str, args: Value) -> Result<Value, String> {
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let answer = post(
            app,
            &[
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "tools/call"),
                ("mcp-name", tool),
            ],
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": tool, "arguments": args, "_meta": meta}}),
        )
        .await;
        assert!(answer.session.is_none(), "2026-07-28 has no session");
        result(&answer)
    }

    /// A classic session: `initialize`, then calls carrying its id.
    struct Classic {
        id: String,
        next: i64,
    }

    impl Classic {
        async fn open(app: &axum::Router) -> Classic {
            let answer = post(
                app,
                &[],
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}}}),
            )
            .await;
            let id = answer.session.expect("initialize opens a session");
            post(
                app,
                &[
                    ("mcp-session-id", &id),
                    ("mcp-protocol-version", "2025-06-18"),
                ],
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            )
            .await;
            Classic { id, next: 1 }
        }

        async fn call(
            &mut self,
            app: &axum::Router,
            tool: &str,
            args: Value,
        ) -> Result<Value, String> {
            self.next += 1;
            let answer = post(
                app,
                &[
                    ("mcp-session-id", &self.id),
                    ("mcp-protocol-version", "2025-06-18"),
                ],
                json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/call",
                       "params": {"name": tool, "arguments": args}}),
            )
            .await;
            result(&answer)
        }
    }

    fn seed(shared: &Shared, title: &str) -> i64 {
        shared.with_db(|db| {
            db.tasks()
                .create("/srv/acme", title, "", 0, "cli")
                .unwrap()
                .seq
        })
    }

    /// The gap this closes: each 2026-07-28 request used to be a new agent,
    /// so a claim could never be followed by its own check-in.
    #[tokio::test]
    async fn a_stateless_client_keeps_one_identity_from_claim_to_complete() {
        let (app, shared) = app();
        let seq = seed(&shared, "port the loader");
        let claimed = stateless(&app, "task_claim", json!({"seq": seq}))
            .await
            .unwrap();
        let holder = claimed["holder"].as_str().unwrap().to_string();
        assert!(holder.starts_with("ana/claude-code:"), "{holder}");

        let updated = stateless(&app, "task_update", json!({"seq": seq, "note": "halfway"}))
            .await
            .expect("the holder may check in on its own claim");
        assert_eq!(updated["seq"], seq);
        stateless(
            &app,
            "task_complete",
            json!({"seq": seq, "result": "ported"}),
        )
        .await
        .expect("and finish it");
        let task = shared.with_db(|db| db.tasks().get(seq)).unwrap();
        assert_eq!(task.status, hird::model::Status::Done);
    }

    /// Classic sessions are unchanged: each `initialize` is its own agent, so
    /// one session cannot check in on another's claim, nor on the stateless
    /// session's.
    #[tokio::test]
    async fn each_classic_session_is_still_its_own_agent() {
        let (app, shared) = app();
        let (a, b) = (seed(&shared, "a"), seed(&shared, "b"));
        let mut first = Classic::open(&app).await;
        let mut second = Classic::open(&app).await;
        let held = first
            .call(&app, "task_claim", json!({"seq": a}))
            .await
            .unwrap();
        first
            .call(&app, "task_update", json!({"seq": a, "note": "mine"}))
            .await
            .expect("a session keeps its identity between calls");
        let err = second
            .call(&app, "task_update", json!({"seq": a, "note": "not mine"}))
            .await
            .unwrap_err();
        assert!(err.contains("only the lease holder"), "{err}");

        let stateless_holder = stateless(&app, "task_claim", json!({"seq": b}))
            .await
            .unwrap()["holder"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(stateless_holder, held["holder"].as_str().unwrap());
        let err = first
            .call(&app, "task_update", json!({"seq": b, "note": "not mine"}))
            .await
            .unwrap_err();
        assert!(err.contains("only the lease holder"), "{err}");
    }

    #[test]
    fn a_request_is_stateless_when_it_names_2026_07_28_and_carries_no_session() {
        let with = |headers: &[(&str, &str)]| {
            let mut r = Request::post("/mcp");
            for (n, v) in headers {
                r = r.header(*n, *v);
            }
            is_stateless(&r.body(Body::empty()).unwrap())
        };
        assert!(with(&[("mcp-protocol-version", "2026-07-28")]));
        assert!(with(&[("mcp-protocol-version", "2027-01-01")]));
        assert!(!with(&[("mcp-protocol-version", "2025-06-18")]));
        assert!(!with(&[]));
        assert!(!with(&[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-session-id", "abc")
        ]));
    }
}
