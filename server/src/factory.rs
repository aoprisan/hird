//! The factory's tools, served beside the twelve.
//!
//! Core `hird mcp` serves exactly twelve tools and keeps them. A factory needs
//! four more that no local agent has a use for — CI reporting, a merge, a
//! human's decision, the board — so they live here, in the binary that has a
//! roster to say who may call them. [`FactoryMcp`] wraps a connection's
//! [`HirdMcp`]: it lists the core tools and its own, and routes a call to
//! whichever owns the name. Without a factory policy it is the core server and
//! nothing more.

use std::sync::Arc;

use hird::mcp::HirdMcp;
use hird_factory::{Decision, Factory, Policy, Roles, Stage};
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, DiscoverResult, ListToolsResult,
    PaginatedRequestParams, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_router, ErrorData, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The factory a connection belongs to: the policy, and what this token may do.
#[derive(Clone)]
pub struct Membership {
    pub policy: Arc<Policy>,
    pub roles: Roles,
}

/// One connection: the core server, and the factory it belongs to, if any.
#[derive(Clone)]
pub struct FactoryMcp {
    core: Arc<HirdMcp>,
    member: Option<Membership>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GateArgs {
    /// The work task the report is about.
    pub seq: i64,
    /// `pass` or `fail`.
    pub outcome: String,
    /// What the gate printed. Required on a failure: the next builder is
    /// handed it as the reason the work came back.
    #[serde(default)]
    pub output: Option<String>,
    /// A link or id for the run: a CI URL, a job number.
    #[serde(default)]
    pub evidence: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MergeArgs {
    /// The approved work task that is now merged.
    pub seq: i64,
    /// The commit SHA or PR URL that proves it.
    pub evidence: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DecideArgs {
    /// The work task the decision is about.
    pub seq: i64,
    /// `approve`, `reject`, `answer`, `reopen` or `cancel`.
    pub action: String,
    /// The reason, the findings, or the answer.
    pub text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BoardArgs {
    /// Only work at this stage: ready, claimed, built, in_review, approved,
    /// merged, escalated or cancelled.
    #[serde(default)]
    pub stage: Option<String>,
}

#[derive(Serialize)]
struct BoardAnswer {
    roles: String,
    tasks: Vec<hird_factory::ops::BoardRow>,
}

impl FactoryMcp {
    pub fn new(core: HirdMcp, member: Option<Membership>) -> FactoryMcp {
        FactoryMcp {
            core: Arc::new(core),
            member,
        }
    }

    fn member(&self) -> Result<&Membership, String> {
        self.member
            .as_ref()
            .ok_or_else(|| "this queue does not run a factory".to_string())
    }

    /// Run a factory move with this connection's identity and roles.
    fn act<T: Serialize>(
        &self,
        f: impl FnOnce(&Factory<'_>, &str, &Roles) -> hird::error::Result<T>,
    ) -> Result<String, String> {
        let member = self.member()?;
        let actor = self.core.actor();
        let out = self
            .core
            .with_db(|db| f(&Factory::new(db, &member.policy), &actor, &member.roles))
            .map_err(|e| e.to_string())?;
        serde_json::to_string(&out).map_err(|e| format!("failed to encode result: {e}"))
    }

    fn is_factory_tool(name: &str) -> bool {
        Self::tool_router()
            .list_all()
            .iter()
            .any(|t| t.name == name)
    }
}

#[tool_router]
impl FactoryMcp {
    /// CI only. Report a test run on built, in-review or approved work. A
    /// failure sends the work back to the pool with the output in its brief.
    #[tool(name = "factory_gate")]
    async fn factory_gate(&self, Parameters(args): Parameters<GateArgs>) -> Result<String, String> {
        let passed = match args.outcome.trim() {
            "pass" => true,
            "fail" => false,
            other => return Err(format!("outcome must be pass or fail, not {other:?}")),
        };
        let output = args.output.unwrap_or_default();
        let evidence = args.evidence.unwrap_or_default();
        self.act(|factory, actor, roles| {
            factory.report(args.seq, actor, roles, passed, &output, &evidence)
        })
    }

    /// CI or a human. Record that approved work is merged, with the commit SHA
    /// or PR URL that proves it.
    #[tool(name = "factory_merge")]
    async fn factory_merge(
        &self,
        Parameters(args): Parameters<MergeArgs>,
    ) -> Result<String, String> {
        self.act(|factory, actor, roles| factory.merge(args.seq, actor, roles, &args.evidence))
    }

    /// Humans only. Approve or reject work under review, answer an escalated
    /// task's question, reopen failed, approved or merged work, or cancel.
    #[tool(name = "factory_decide")]
    async fn factory_decide(
        &self,
        Parameters(args): Parameters<DecideArgs>,
    ) -> Result<String, String> {
        let decision: Decision = args.action.parse()?;
        self.act(|factory, actor, roles| {
            factory.decide(args.seq, actor, roles, decision, &args.text)
        })
    }

    /// Every work task in this project with its factory stage and builders.
    #[tool(name = "factory_board")]
    async fn factory_board(
        &self,
        Parameters(args): Parameters<BoardArgs>,
    ) -> Result<String, String> {
        let want: Option<Stage> = match args.stage.as_deref() {
            None => None,
            Some(name) => Some(
                Stage::ALL
                    .into_iter()
                    .find(|s| s.as_str() == name.trim())
                    .ok_or_else(|| format!("unknown stage {name:?}"))?,
            ),
        };
        let project = self.core.project().to_string();
        self.act(|factory, _, roles| {
            let tasks = factory
                .board(Some(&project))?
                .into_iter()
                .filter(|row| want.is_none_or(|s| row.stage == s))
                .collect();
            Ok(BoardAnswer {
                roles: roles.to_string(),
                tasks,
            })
        })
    }
}

impl ServerHandler for FactoryMcp {
    fn get_info(&self) -> ServerInfo {
        let info = self.core.get_info();
        match &self.member {
            None => info,
            Some(member) => {
                let core = info.instructions.clone().unwrap_or_default();
                info.with_instructions(format!(
                    "{core}\n\nThis queue runs a factory. You hold {}. Work moves ready → \
                     claimed → built → in_review → approved → merged; nobody reviews work \
                     they or their harness ever held. factory_board shows every task's stage.",
                    member.roles
                ))
            }
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if self.member.is_some() && Self::is_factory_tool(&request.name) {
            if let Some(client) = context.client_info() {
                self.core.name_from_client(&client.name);
            }
            return Self::tool_router()
                .call(ToolCallContext::new(self, request, context))
                .await;
        }
        self.core.call_tool(request, context).await
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut listed = self.core.list_tools(request, context).await?;
        if self.member.is_some() {
            listed.tools.extend(Self::tool_router().list_all());
        }
        Ok(listed)
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(0)
        .with_cache_scope(rmcp::model::CacheScope::Private))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hird::config::Config;
    use hird::mcp::Shared;
    use hird::Db;
    use hird_factory::Role;
    use serde_json::Value;
    use std::time::Duration;

    const PROJECT: &str = "/srv/acme";
    const TTL: Duration = Duration::from_secs(900);

    fn shared() -> Arc<Shared> {
        Arc::new(Shared::new(
            Db::open_in_memory().unwrap(),
            Config::default(),
        ))
    }

    fn worker(identity: &str, harness: &str, roles: &[Role]) -> crate::roster::Worker {
        crate::roster::Worker {
            identity: identity.into(),
            harness: Some(harness.into()),
            project: PROJECT.into(),
            capabilities: Vec::new(),
            roles: Roles::new(roles.iter().copied()),
            model: Some(format!("{harness}-model")),
        }
    }

    fn connect(shared: &Arc<Shared>, w: &crate::roster::Worker) -> FactoryMcp {
        let policy = Some(Arc::new(Policy::default()));
        crate::connect(w, policy, shared.clone(), &Config::default()).unwrap()
    }

    fn parse(raw: Result<String, String>) -> Value {
        serde_json::from_str(&raw.expect("tool call succeeded")).unwrap()
    }

    /// Claim and finish the way the core tools do: through the session's gate.
    fn claim(m: &FactoryMcp, seq: i64) -> hird::Result<()> {
        let actor = m.core.actor();
        m.core.with_db(|db| {
            db.tasks()
                .gated(m.core.session().gate())
                .claim(seq, &actor, TTL)
                .map(drop)
        })
    }

    fn complete(m: &FactoryMcp, seq: i64, verdict: Option<hird::model::Verdict>) {
        let actor = m.core.actor();
        m.core
            .with_db(|db| {
                db.tasks()
                    .gated(m.core.session().gate())
                    .complete_with(seq, &actor, "done", verdict)
            })
            .unwrap();
    }

    struct Team {
        builder: FactoryMcp,
        reviewer: FactoryMcp,
        ci: FactoryMcp,
        human: FactoryMcp,
    }

    fn team() -> Team {
        let shared = shared();
        Team {
            builder: connect(&shared, &worker("bo", "claude-code", &[Role::Builder])),
            reviewer: connect(&shared, &worker("rae", "codex", &[Role::Reviewer])),
            ci: connect(&shared, &worker("ci", "ci", &[Role::Ci])),
            human: connect(&shared, &worker("ana", "human", &[Role::Human])),
        }
    }

    #[tokio::test]
    async fn work_moves_from_ready_to_merged_through_the_server_and_its_roles() {
        let t = team();
        let seq = t
            .human
            .core
            .with_db(|db| db.tasks().create(PROJECT, "port the loader", "", 0, "cli"))
            .unwrap()
            .seq;

        // Only the builder may build.
        assert!(claim(&t.reviewer, seq).is_err());
        claim(&t.builder, seq).unwrap();
        complete(&t.builder, seq, None);

        let board = parse(
            t.human
                .factory_board(Parameters(BoardArgs { stage: None }))
                .await,
        );
        assert_eq!(board["tasks"][0]["stage"], "built");
        assert_eq!(board["roles"], "human");

        // CI passes it; the builder may not report.
        let pass = || GateArgs {
            seq,
            outcome: "pass".into(),
            output: None,
            evidence: Some("run 7".into()),
        };
        let refused = t
            .builder
            .factory_gate(Parameters(pass()))
            .await
            .unwrap_err();
        assert!(refused.contains("needs the ci role"), "{refused}");
        t.ci.factory_gate(Parameters(pass())).await.unwrap();

        // The review: the builder may not take it, the reviewer may.
        let review = t.human.core.with_db(|db| {
            Factory::new(db, &Policy::default())
                .review_of(seq)
                .unwrap()
                .unwrap()
        });
        assert!(claim(&t.builder, review).is_err());
        claim(&t.reviewer, review).unwrap();
        complete(&t.reviewer, review, Some(hird::model::Verdict::Upheld));

        // Merging needs ci or human, and evidence.
        let merged = parse(
            t.ci.factory_merge(Parameters(MergeArgs {
                seq,
                evidence: "abc1234".into(),
            }))
            .await,
        );
        assert_eq!(
            (merged["from"].as_str(), merged["to"].as_str()),
            (Some("approved"), Some("merged"))
        );

        // Every move is on the trail with its role and the operator's model.
        let trail = t.human.core.with_db(|db| db.audit().for_task(seq)).unwrap();
        let claimed = trail.iter().find(|e| e.kind == "claimed").unwrap();
        assert_eq!(
            (claimed.role.as_str(), claimed.model.as_str()),
            ("builder", "claude-code-model")
        );
        let merge = trail.iter().find(|e| e.kind == "merged").unwrap();
        assert_eq!(
            (merge.role.as_str(), merge.evidence.as_str()),
            ("ci", "abc1234")
        );
    }

    #[tokio::test]
    async fn a_role_comes_from_the_roster_and_never_from_the_client() {
        let t = team();
        let seq = t
            .human
            .core
            .with_db(|db| db.tasks().create(PROJECT, "w", "", 0, "cli"))
            .unwrap()
            .seq;
        // The builder's client calls itself "human"; its harness is pinned,
        // and nothing a client says reaches its roles.
        assert!(!t.builder.core.name_from_client("human"));
        let refused = t
            .builder
            .factory_decide(Parameters(DecideArgs {
                seq,
                action: "cancel".into(),
                text: "mine now".into(),
            }))
            .await
            .unwrap_err();
        assert!(refused.contains("needs the human role"), "{refused}");
        let moved = parse(
            t.human
                .factory_decide(Parameters(DecideArgs {
                    seq,
                    action: "cancel".into(),
                    text: "not needed".into(),
                }))
                .await,
        );
        assert_eq!(moved["to"], "cancelled");
    }

    #[tokio::test]
    async fn a_token_without_a_role_reads_the_board_and_does_nothing_else() {
        let shared = shared();
        let nobody = connect(&shared, &worker("guest", "codex", &[]));
        let seq = nobody
            .core
            .with_db(|db| db.tasks().create(PROJECT, "w", "", 0, "cli"))
            .unwrap()
            .seq;
        assert!(claim(&nobody, seq).is_err());
        let board = parse(
            nobody
                .factory_board(Parameters(BoardArgs { stage: None }))
                .await,
        );
        assert_eq!(board["roles"], "no role");
        assert_eq!(board["tasks"][0]["stage"], "ready");
    }

    #[tokio::test]
    async fn without_a_factory_the_extra_tools_answer_that_there_is_none() {
        let shared = shared();
        let w = worker("ana", "codex", &[]);
        let plain = crate::connect(&w, None, shared, &Config::default()).unwrap();
        let err = plain
            .factory_board(Parameters(BoardArgs { stage: None }))
            .await
            .unwrap_err();
        assert!(err.contains("does not run a factory"), "{err}");
        assert!(plain.core.session().gate().is_none());
    }

    #[test]
    fn the_server_adds_exactly_four_tools_and_none_collide_with_core() {
        let names: Vec<String> = FactoryMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            names.len(),
            4,
            "factory_board, factory_decide, factory_gate, factory_merge: {names:?}"
        );
        assert!(names.iter().all(|n| n.starts_with("factory_")));
    }
}
