//! The MCP server: `hird mcp`.
//!
//! One process per harness session, speaking JSON-RPC over stdio. Every tool
//! result is compact JSON; every error is a sentence the model can relay to the
//! human verbatim.
//!
//! Both lifecycles are served. A client may handshake with `initialize`, or —
//! from MCP 2026-07-28, which has no handshake — open with `server/discover` or
//! with the request it wanted to make, carrying the protocol version, its own
//! name and its capabilities in `_meta` on each one. Nothing below depends on
//! which: the session is a process, the identity and the project scope are read
//! from the environment when it starts, and there is no protocol-level session
//! state to keep either way.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, DiscoverResult, ErrorCode, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::Db;
use crate::error::Error;

use crate::footing;
use crate::herald::{Announcement, Cause, Herald};
use crate::identity::{self, AgentId};
use crate::model::{
    Assertion, Blocker, Conflict, Contention, Footprint, Ground, Observed, Question, Recusal,
    Shifted, Standing, Status, Task, TaskEvent, TaskLinks, TaskSummary, TaskUsage, Verdict,
    VerdictRecord,
};
use crate::repo::{
    Claim, Claimable, Delivered, Dispatch, Finished, LinkChange, MemoryQuery, NewAssertion,
    Placement, ProjectScope, Recalled, Subtask, UsageReport,
};
use crate::witness::{self, Witness};

/// Number of trailing events `task_get` returns.
const EVENT_WINDOW: usize = 20;

/// What a 2026-07-28 client must put in `_meta` to open a connection without
/// an `initialize` handshake, said the way the client's author would fix it.
const SELF_CONTAINED: &str =
    "a connection now opens either with an `initialize` request or with a \
     self-contained one, and a self-contained request carries \
     io.modelcontextprotocol/protocolVersion, io.modelcontextprotocol/clientInfo and \
     io.modelcontextprotocol/clientCapabilities in its `params._meta`";

/// Serve the MCP protocol on stdio until the client disconnects.
pub async fn serve(db_path: &Path, config: Config) -> anyhow::Result<()> {
    serve_session(db_path, config, &Attributes::default()).await
}

/// Serve one connection whose session `attributes` describe.
pub async fn serve_session(
    db_path: &Path,
    config: Config,
    attributes: &Attributes,
) -> anyhow::Result<()> {
    let session = Session::resolve(attributes, &config)?;
    let shared = Arc::new(Shared::new(Db::open(db_path)?, config));
    let server = HirdMcp::connect(shared, session);
    let running = match server.serve(rmcp::transport::stdio()).await {
        Ok(running) => running,
        Err(rmcp::service::ServerInitializeError::ExpectedInitializeRequest(opener)) => {
            refuse_opener(opener.as_ref());
            anyhow::bail!("this connection was never opened: {SELF_CONTAINED}");
        }
        // The client hung up before opening a session: after `server/discover`
        // alone, which is a whole conversation in 2026-07-28, or after the SDK
        // answered a malformed opener with the field it lacks. Neither is a
        // failure of this process.
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(other) => return Err(other.into()),
    };
    running.waiting().await?;
    Ok(())
}

/// Answer an opening message that could not open anything.
///
/// The SDK hands back the offending message and drops the transport, which
/// would leave the client reading a closed pipe and reporting that hird
/// crashed. It did not crash; the request was malformed, and a request with an
/// id is owed an answer saying so. Written straight to stdout because on this
/// transport that is what the connection is. Best-effort: a client that has
/// already hung up is exactly the case where there is nothing left to say.
fn refuse_opener(opener: Option<&rmcp::model::ClientJsonRpcMessage>) {
    use std::io::Write;

    let Some(rmcp::model::JsonRpcMessage::Request(request)) = opener else {
        return;
    };
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "error": {
            "code": ErrorCode::INVALID_REQUEST.0,
            "message": format!("this request cannot open a connection: {SELF_CONTAINED}"),
        },
    });
    let Ok(line) = serde_json::to_string(&response) else {
        return;
    };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

/// What one process holds however many connections it serves.
///
/// The database handle, the configuration, and the two hooks: everything whose
/// answer is the same whoever is asking. One `rusqlite::Connection` behind one
/// mutex serializes every session's writes, which is what the claim CAS wanted
/// anyway — a second connection would buy concurrency the queue then has to
/// take back.
pub struct Shared {
    // `rusqlite::Connection` is `Send` but not `Sync`; the mutex is only ever
    // held inside synchronous closures, never across an await.
    db: Mutex<Db>,
    config: Config,
    /// The dispatch hook, if one is configured, ready to announce tasks a
    /// session's calls make claimable.
    herald: Option<Herald>,
    /// The dispatch hook's twin for the other audience: the question hook, if
    /// one is configured, ready to tell a human a task now waits on them.
    question_herald: Option<crate::herald::QuestionHerald>,
}

impl Shared {
    /// Open the database and resolve everything that does not depend on who
    /// is connecting.
    pub fn new(db: Db, config: Config) -> Shared {
        let herald = config.herald(db.path());
        let question_herald = config.question_herald(db.path());
        Shared {
            db: Mutex::new(db),
            config,
            herald,
            question_herald,
        }
    }

    /// Read the shared database, for a process that serves something beside
    /// the sessions: a viewer. Held only inside `f`, never across an await.
    pub fn with_db<T>(&self, f: impl FnOnce(&Db) -> T) -> T {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        f(&db)
    }

    /// Sweep expired leases, announcing what comes back when a dispatch hook
    /// is configured — what a viewer polling the board does, so a board left
    /// open never shows a dead lease as live, nor swallows a summons.
    pub fn sweep(&self) {
        self.with_db(|db| {
            if self.herald.is_some() {
                crate::herald::sweep_announcing(db, &self.config, self.herald.as_ref());
            } else {
                let _ = db.tasks().sweep_leases();
            }
        });
    }
}

/// What one connection is: who is calling, from where, and with what.
///
/// Until now these lived on the server, because one process served exactly one
/// session and the two were the same thing. They are separated so a process
/// can serve more than one — the identity a connection acts under, the project
/// its calls scope to, the capabilities it may claim against, and the tree, if
/// any, its evidence is read from.
///
/// Every field is fixed for the life of the connection. An identity that
/// changed mid-session would leave a caller unable to find its own leases; a
/// project or capability set that changed would make two calls from one agent
/// obey different rules.
pub struct Session {
    agent: AgentId,
    project: String,
    /// Human-controlled labels this connection may claim against.
    capabilities: Vec<String>,
    /// Whether this connection's project is somewhere the working tree can be
    /// watched. `None` is an ordinary state, not a degraded one — and it is
    /// the ordinary state for a connection whose tree is on another machine.
    witness: Option<Witness>,
    /// The role an operator granted this connection, when one did. Locally
    /// there is none; `hird-server` sets it from the roster.
    role: Option<String>,
    /// The policy in front of this connection's claims and finishes, when the
    /// process serving it put one there. Locally there is none.
    gate: Option<Arc<dyn crate::gate::Gate>>,
    /// The actor whose model and role were last declared to the audit, so a
    /// session declares once rather than on every call.
    declared: Mutex<Option<String>>,
}

impl Session {
    /// Resolve a connection's session against `config`.
    pub fn new(
        agent: AgentId,
        project: String,
        capabilities: Vec<String>,
        config: &Config,
    ) -> crate::Result<Session> {
        let witness = config.witness(Path::new(&project));
        Ok(Session {
            agent,
            project,
            capabilities: crate::capability::normalize_all(&capabilities)?,
            witness,
            role: None,
            gate: None,
            declared: Mutex::new(None),
        })
    }

    /// Grant this connection a role. Only an operator's roster may do this; no
    /// client-supplied value ever reaches it.
    pub fn with_role(mut self, role: impl Into<String>) -> Session {
        self.role = Some(role.into());
        self
    }

    /// Put a policy in front of this connection's claims and finishes.
    pub fn with_gate(mut self, gate: Arc<dyn crate::gate::Gate>) -> Session {
        self.gate = Some(gate);
        self
    }

    /// The policy in front of this connection's claims and finishes, if any.
    pub fn gate(&self) -> Option<&dyn crate::gate::Gate> {
        self.gate.as_deref()
    }

    /// The role this connection was granted, if any.
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }

    /// What this connection declares to the audit: its model and its role.
    pub fn stamp(&self) -> crate::repo::Stamp {
        crate::repo::Stamp {
            model: self.agent.model().map(str::to_string),
            role: self.role.clone(),
        }
    }

    /// The session a process's own environment describes — one harness, one
    /// checkout, one set of labels. The stdio case, and the only case before
    /// a connection could say anything about itself.
    pub fn from_env(config: &Config) -> crate::Result<Session> {
        Session::resolve(&Attributes::default(), config)
    }

    /// The session `attributes` describe, with the environment answering
    /// whatever they leave unsaid.
    pub fn resolve(attributes: &Attributes, config: &Config) -> crate::Result<Session> {
        let agent = match &attributes.harness {
            Some(harness) => AgentId::fresh(harness.clone()),
            None => AgentId::from_env(),
        };
        let agent = match &attributes.identity {
            Some(who) => agent.acting_for(who.clone()),
            None => agent,
        };
        let agent = agent.running(std::env::var(identity::MODEL_ENV).unwrap_or_default());
        let project = match &attributes.project {
            Some(project) => identity::resolve_project(Path::new(project)),
            None => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
                identity::resolve_project(&cwd)
            }
        };
        let capabilities = if attributes.capabilities.is_empty() {
            crate::capability::from_env()?
        } else {
            attributes.capabilities.clone()
        };
        Session::new(agent, project, capabilities, config)
    }

    /// Who this session acts for, if anybody said.
    pub fn principal(&self) -> Option<&str> {
        self.agent.principal()
    }
}

/// What a connection is told it is, ahead of the environment.
///
/// Every field is optional and the environment answers what is left unsaid, so
/// a harness that sets `HIRD_HARNESS` and nothing else behaves exactly as it
/// did. The point of saying it explicitly is that it can then be said by
/// somebody other than the harness — an SSH `authorized_keys` forced command
/// pins the identity of the person on the far end of the key, which is the one
/// arrangement where a remote caller cannot name itself.
#[derive(Debug, Default, Clone)]
pub struct Attributes {
    /// The person this connection acts for.
    pub identity: Option<String>,
    /// The harness name, when it is not coming from the environment.
    pub harness: Option<String>,
    /// The project directory this connection's calls scope to.
    pub project: Option<String>,
    /// Capability labels this connection may claim against.
    pub capabilities: Vec<String>,
}

/// The MCP server state for one connection: what everybody shares, and what
/// only this caller is.
pub struct HirdMcp {
    shared: Arc<Shared>,
    session: Session,
}

impl HirdMcp {
    pub fn new(db: Db, agent: AgentId, project: String, config: Config) -> HirdMcp {
        HirdMcp::with_capabilities(db, agent, project, config, Vec::new())
            .expect("an empty capability set is valid")
    }

    pub fn with_capabilities(
        db: Db,
        agent: AgentId,
        project: String,
        config: Config,
        capabilities: Vec<String>,
    ) -> crate::Result<HirdMcp> {
        let session = Session::new(agent, project, capabilities, &config)?;
        Ok(HirdMcp::connect(Arc::new(Shared::new(db, config)), session))
    }

    /// One connection onto an already-open process.
    pub fn connect(shared: Arc<Shared>, session: Session) -> HirdMcp {
        HirdMcp { shared, session }
    }

    /// The identity recorded on this session's claims and assertions.
    pub fn actor(&self) -> String {
        self.session.agent.as_actor()
    }

    /// The usage a call reported, checked before anything is written, or
    /// `None` when it reported none.
    fn usage_report(
        &self,
        input: Option<u64>,
        output: Option<u64>,
    ) -> Result<Option<UsageReport>, String> {
        UsageReport::from_parts(input, output)
            .map(UsageReport::checked)
            .transpose()
            .map_err(stringify)
    }

    /// Record `spent` against task `seq` for this connection, with its model.
    fn report_usage(
        &self,
        db: &Db,
        seq: i64,
        actor: &str,
        spent: UsageReport,
    ) -> crate::Result<TaskUsage> {
        db.usage()
            .report(seq, actor, self.session.agent.model(), spent)
    }

    /// Who this connection is, and what it may do.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Offer a client's name for itself to this session's identity, as every
    /// tool call does. For a server wrapping this one with tools of its own.
    pub fn name_from_client(&self, client_name: &str) -> bool {
        self.session.agent.name_from_client(client_name)
    }

    /// The project scope this session defaults to.
    pub fn project(&self) -> &str {
        &self.session.project
    }

    /// Run a closure against the database.
    ///
    /// Deliberately a synchronous function: the guard is created and dropped
    /// entirely inside it, so it never lands in an async state machine.
    pub fn with_db<T>(&self, f: impl FnOnce(&Db) -> T) -> T {
        let db = self.shared.db.lock().unwrap_or_else(|e| e.into_inner());
        self.declare(&db);
        f(&db)
    }

    /// Tell the audit what this session runs as, once per actor string. The
    /// actor can change once — when a client names the harness late — so the
    /// check is against the string, not a flag. Best effort: the audit missing
    /// a model must never fail the call that would have recorded it.
    fn declare(&self, db: &Db) {
        let stamp = self.session.stamp();
        if stamp.is_empty() {
            return;
        }
        let actor = self.actor();
        let mut declared = self
            .session
            .declared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if declared.as_deref() == Some(actor.as_str()) {
            return;
        }
        if db.audit().declare(&actor, &stamp).is_ok() {
            *declared = Some(actor);
        }
    }

    fn scope(&self, all_projects: Option<bool>) -> ProjectScope {
        ProjectScope::resolve(
            &self.session.project,
            self.shared.config.all_projects(all_projects),
        )
    }

    /// Run the dispatch hook for each announcement, if a hook is configured.
    ///
    /// Called after `with_db` returns, never inside it: the hook's own `hird`
    /// invocations read the same database, and must find both the lock free
    /// and the write they are being told about already committed.
    fn announce(&self, list: &[Announcement]) {
        crate::herald::announce(self.shared.herald.as_ref(), list);
    }

    /// Task `seq` as an announcement with `cause`, if it is claimable now.
    ///
    /// Read against the committed board, so a task another agent has taken in
    /// the meantime — or one that still waits for something — stays quiet.
    fn dispatchable(&self, db: &Db, cause: Cause, seq: i64) -> Option<Announcement> {
        self.shared.herald.as_ref()?;
        let claimable = db
            .deps()
            .claimable(seq, self.shared.config.clearance())
            .ok()
            .flatten()?;
        if self.held(db, seq) {
            return None;
        }
        Some(announcement(cause, claimable))
    }

    /// Whether this session's gate holds task `seq` against every claimant,
    /// so announcing it would summon an agent only to be refused.
    fn held(&self, db: &Db, seq: i64) -> bool {
        let Some(gate) = self.session.gate() else {
            return false;
        };
        !matches!(db.tasks().held_by(seq, gate), Ok(None))
    }

    /// Announce the open dependents of `seq` that now wait for nothing, as
    /// unblocked: for a move outside the core tools that clears ground — a
    /// factory's merge — after its transaction has committed.
    pub fn announce_unblocked_by(&self, seq: i64) {
        if self.shared.herald.is_none() {
            return;
        }
        let clearance = self.shared.config.clearance();
        let announcements = self.with_db(|db| {
            db.deps()
                .released_by(seq, clearance)
                .unwrap_or_default()
                .into_iter()
                .filter(|c| !self.held(db, c.seq))
                .map(|c| announcement(Cause::Unblocked, c))
                .collect::<Vec<_>>()
        });
        self.announce(&announcements);
    }

    /// Announcements for tasks a sweep just returned to the pool.
    ///
    /// The claimable check screens each one: a task that came back with a
    /// dependency meanwhile unmet, or that another agent grabbed already, is
    /// not waiting for hands.
    fn expired_announcements(&self, db: &Db, expired: &[i64]) -> Vec<Announcement> {
        expired
            .iter()
            .filter_map(|&seq| self.dispatchable(db, Cause::LeaseExpired, seq))
            .collect()
    }

    /// Sweep expired leases and announce what the sweep put back in the pool.
    ///
    /// Every queue-touching tool runs this before its real work. The repo
    /// method it is about to call would sweep anyway; sweeping here first
    /// keeps the outcome, so an expiry is announced by the call that notices
    /// it — including a call that then goes on to fail. The cost is a small
    /// window on `task_claim`: a task whose own lease just expired is
    /// announced in the instant before this call re-claims it, and the agent
    /// the hook summons finds `task_next` empty-handed. That is the race the
    /// skill's fallback exists for, and cheaper than an expiry nobody hears.
    fn sweep_announcing(&self) {
        if self.shared.herald.is_none() {
            return;
        }
        let announcements = self.with_db(|db| {
            let expired = db
                .tasks()
                .sweep_leases()
                .map(|s| s.expired)
                .unwrap_or_default();
            self.expired_announcements(db, &expired)
        });
        self.announce(&announcements);
    }

    /// Everything `finished` just made claimable, ready for the herald.
    ///
    /// Three kinds of becoming: dependents whose last unmet blocker this
    /// finish cleared — through `done` itself, or through an `upheld` verdict
    /// where `under_review = "holds"` had dependents waiting on it; work a
    /// `sent_back` verdict reopened; and the review the finish filed, which
    /// is itself an open task waiting for a harness that did not do the work.
    fn dispatched(&self, db: &Db, finished: &Finished) -> Vec<Announcement> {
        if self.shared.herald.is_none() {
            return Vec::new();
        }
        let clearance = self.shared.config.clearance();
        let mut released = db
            .deps()
            .released_by(finished.task.seq, clearance)
            .unwrap_or_default();
        for delivered in &finished.verdicts {
            if delivered.verdict == Verdict::Upheld {
                released.extend(
                    db.deps()
                        .released_by(delivered.seq, clearance)
                        .unwrap_or_default(),
                );
            }
        }
        released.sort_by_key(|c| c.seq);
        released.dedup_by_key(|c| c.seq);
        released.retain(|c| !self.held(db, c.seq));

        let mut out: Vec<Announcement> = released
            .into_iter()
            .map(|c| announcement(Cause::Unblocked, c))
            .collect();
        for delivered in &finished.verdicts {
            if delivered.reopened {
                out.extend(self.dispatchable(db, Cause::SentBack, delivered.seq));
            }
        }
        if let Some(review) = finished.review {
            out.extend(self.dispatchable(db, Cause::ReviewFiled, review));
        }
        out
    }

    /// Look at the working tree on this task's behalf and report what it says.
    ///
    /// The order is the point. The sweep brings every live task's footprint up
    /// to date without confirming anything; the report is read off that; and
    /// only then is this task's holder recorded as having been shown those
    /// versions. Confirming first would mark the agent's copy current in the
    /// same breath as telling it the file had moved, which is to say it would
    /// never tell it anything.
    ///
    /// Best-effort in the strongest sense: a sweep that fails costs the agent a
    /// report it did not ask for, while propagating the failure would cost it
    /// the call it did make. Nothing here can turn a completed task into an
    /// error, and there is no configuration in which it can.
    fn witnessed(&self, db: &Db, seq: i64) -> Evidence {
        let Some(witness) = &self.session.witness else {
            return Evidence::default();
        };
        let swept = witness::sweep(db, witness, &self.session.project, &self.actor()).ok();
        let mut evidence = self.evidence(db, seq);
        if let Some(swept) = swept {
            let _ = db.witnessed().confirm(seq, swept.changes_for(seq));
            if swept.tree.truncated {
                evidence.partial = Some(
                    "the working tree has more uncommitted files than hird will fingerprint \
                     in one go, so `changed` is a floor and not the whole story"
                        .to_string(),
                );
            }
        }
        evidence
    }

    /// Who this session acts for, when a human has said.
    ///
    /// Silent on a queue with one person on it, where an unattributed actor is
    /// the whole truth and a sentence about identity is noise in a context
    /// window. Said plainly where it matters, because an agent whose claims
    /// carry a name should be able to report that name to the human.
    fn identity_instructions(&self) -> String {
        match self.session.agent.principal() {
            Some(who) => format!(
                "\nThis session acts for {who}, and every claim, review and assertion it \
                 makes is recorded under that name alongside the harness. More than one \
                 person files into this queue: work you did not do may be waiting, and \
                 work you do will be read back to somebody else.\n"
            ),
            None => String::new(),
        }
    }

    /// The witness memory may read the tree through, if the configuration
    /// lets it. Narrower than `self.session.witness` by one flag.
    fn footing(&self) -> Option<&Witness> {
        self.shared.config.footing(self.session.witness.as_ref())
    }

    /// The memory relevant to a task, each fact carrying whether the code it
    /// was learned from still says what it said.
    ///
    /// Recall is a courtesy on top of the real answer, so it never turns a
    /// successful claim into an error: a failure here costs the agent some
    /// context, while propagating it would cost it the task it just took.
    fn recall(&self, db: &Db, seq: i64, limit: usize) -> Vec<Recalled> {
        let recalled = db.recall().for_task(seq, limit).unwrap_or_default();
        footing::decorate(db, self.footing(), recalled)
    }

    /// Start watching the tree on behalf of a task this session just claimed.
    fn begin_witnessing(&self, db: &Db, seq: i64) {
        let Some(witness) = &self.session.witness else {
            return;
        };
        let _ = witness::begin(db, witness, &self.session.project, seq, &self.actor());
    }

    /// What happened to this task before it was this claimant's, if it has
    /// ever changed hands under the witness.
    ///
    /// Read after [`HirdMcp::begin_witnessing`], which is what archives the
    /// previous holding — so on the claim where a task changes hands, the
    /// newest tenure is exactly the holding that just ended, and its holder's
    /// uncommitted leavings are sitting in the tree the new baseline was read
    /// off. Nobody but the queue is positioned to say so: the previous
    /// holder's session is gone, the new holder was not there, and the human
    /// sees two claims on a board that look like one continuous task.
    fn inheritance(&self, db: &Db, seq: i64) -> Option<String> {
        self.session.witness.as_ref()?;
        let held = db.witnessed().tenures(seq).ok()?;
        let last = held.last()?;
        let mut sentence = last.describe(seq);
        if held.len() > 1 {
            sentence = format!(
                "{sentence}. This task has changed hands {} times — `hird show {seq}` \
                 lists every holding",
                held.len()
            );
        }
        Some(sentence)
    }

    /// What the witness has to say about a task, as the tools report it.
    fn evidence(&self, db: &Db, seq: i64) -> Evidence {
        if self.session.witness.is_none() {
            return Evidence::default();
        }
        let live = db
            .tasks()
            .get(seq)
            .map(|task| task.status.is_active())
            .unwrap_or(false);
        let watched = db.witnessed().footprint(seq).unwrap_or_default();
        Evidence {
            footprint: watched.describe(live),
            watched,
            changed: db
                .witnessed()
                .touched(seq)
                .map(|seen| seen.iter().map(Observed::describe).collect())
                .unwrap_or_default(),
            contended: db
                .witnessed()
                .contention(seq)
                .map(|seen| seen.iter().map(Contention::describe).collect())
                .unwrap_or_default(),
            undeclared: db.witnessed().undeclared(seq).unwrap_or_default(),
            partial: None,
            alone: db
                .witnessed()
                .baselines(&self.session.project)
                .map(|live| live.len() <= 1)
                .unwrap_or(true),
        }
    }

    /// How often an agent should call `task_update` to keep its lease.
    fn heartbeat_minutes(&self) -> u64 {
        (self.shared.config.lease_ttl_minutes / 2).max(1)
    }

    /// What a harness sees in `initialize`.
    ///
    /// This is the only chance to tell the model the queue's rules, so it
    /// states them plainly: how to be handed work, claim before working,
    /// heartbeat before the lease runs out, say which files you are in, and
    /// write down what you learn.
    fn instructions(&self) -> String {
        format!(
            "hird is a shared work queue and memory, used at the same time by other agents \
             in other harnesses and by a human watching a TUI. Assume you are not alone.\n\
             \n\
             Tasks are referred to by their number (`seq`), the way the human says them: \
             \"pick up task 42\" means seq 42. Always quote that number back.\n\
             \n\
             Getting work:\n\
             - Told a number (\"pick up task 42\") → `task_claim`.\n\
             - Told to work the queue, with no number → `task_next`. It picks the most \
             important task that is actually workable and claims it for you. Call it again \
             when you finish; keep going until it comes back with nothing.\n\
             \n\
             Working a task:\n\
             1. `task_get` to read the full instructions.\n\
             2. Claim BEFORE doing any work. Claims are atomic — if another agent holds the \
             task the call fails and tells you who has it; relay that to the human instead of \
             working the task anyway.\n\
             3. `task_scope` with the files you are about to change, as soon as you know \
             them. This is how the queue keeps two agents out of the same file: it answers \
             with any overlap with work already under way. If it reports one, say so and \
             coordinate rather than editing over someone.\n\
             4. `task_update` with a short note as you go. A claim is a lease of {ttl} minutes \
             and every update renews it, so call it at least every {heartbeat} minutes or the \
             task returns to the pool and another agent may take it.\n\
             5. `task_complete` with a result summary, or `task_fail` with a reason. \
             Only the lease holder may do either.\n\
             \n\
             Token usage: `task_update`, `task_complete` and `task_fail` take optional \
             `input_tokens` and `output_tokens` — what you spent since your last report, \
             not a running total. Pass them only when your harness gives you real figures; \
             never estimate. Leave them off otherwise.\n\
             \n\
             When a task turns out to be bigger than one job, `task_split` files the pieces \
             as real tasks, makes the original wait for them, and puts it back in the pool — \
             so the other agents can work the pieces in parallel while it waits. When you \
             simply cannot do a task, `task_release` hands it back without marking it failed. \
             When no agent can continue until a human decides or supplies something, pass the \
             exact `question`: the task stays out of dispatch until `hird answer` records the \
             response, and the next claim receives that question and answer.\n\
             \n\
             Tasks can depend on other tasks. A task whose dependencies are unfinished \
             cannot be claimed, and the refusal names what it is waiting for. When you do \
             claim, `built_on` carries each finished dependency's own result — the work \
             this task was ordered after, summarised by whoever did it. Read it before \
             the body: it is the context the dependency existed to produce. A `built_on` \
             entry marked provisional is done but still under review; if its verdict \
             sends that work back while you hold this task, your next `task_update` \
             answers with `ground_shifted` — stop and re-read the reopened task before \
             building further on what it made.\n\
             \n\
             A task may require capabilities such as `browser` or `network`. This session \
             advertises [{capabilities}]. Named claims are refused when those do not fit, \
             and `task_next` routes around incompatible work. That is not a transient race: \
             relay it to the human, who must use a suitably configured harness.\n\
             \n\
             Some tasks are reviews, and a review is barred to the harness whose work it \
             reviews — including this one. If a claim comes back saying the task is recused, \
             that is not a race you can retry: relay it to the human, who needs to point a \
             different tool at it. When a task you finish was marked for review, the answer \
             names the review it filed; say that number out loud too. You are not being \
             distrusted, you are being read by somebody who was not in the room, which is \
             the whole reason the human is running more than one of us.\n\
             \n\
             A review ends in a verdict, not just prose: `task_complete` on a review \
             requires `verdict` — \"upheld\" if the work stands, \"sent_back\" if it does \
             not. Sending work back acts immediately: the queue reopens it with your \
             findings appended to its brief, any agent (its author included) may pick it \
             up, and completing it again files a fresh review — so write the result as \
             instructions for whoever redoes it. Upholding is a signature: the board marks \
             the work upheld on your harness's word, on the record.\n\
             \n\
             Memory: `mem_store` durable facts you learn — where something lives, why a \
             decision was made, what a command is — one assertion per call, in plain prose \
             that will still make sense to a different agent next week. Pass `task_seq` when \
             you learned it working a task. `mem_search` before exploring from scratch; \
             another agent may already have found the answer.\n\
             \n\
             Groups: tasks can sit in a tree of groups — a release, the features in it — \
             named by path like `v1.2/serde`. A task's `group` says which. `group_list` \
             shows how far each group has got and what in it needs attention; \
             `task_list` takes `group` to list one subtree. When you file or split work \
             that belongs to a feature, keep it there: split pieces and reviews inherit \
             their task's group on their own, and `group_put` places anything else. A \
             group is a label for tracking, never a task — you claim and finish tasks, \
             not groups.\n\
             \n\
             Recall: a claimed task comes back with `recalled` — facts earlier agents \
             recorded while working the same files, each with a `why` saying where it came \
             from. Read those before you start; they are the reason to declare your paths \
             early, because file scope is how the queue knows what to hand you. They are \
             assertions, not gospel: if one turns out to be wrong, `mem_store` the truth.\n\
             {footing}\
             {witness}\n\
             {identity}\
             Everything is scoped to the current project ({project}) unless you pass \
             `all_projects: true`.",
            ttl = self.shared.config.lease_ttl_minutes,
            heartbeat = self.heartbeat_minutes(),
            capabilities = self.session.capabilities.join(", "),
            identity = self.identity_instructions(),
            project = self.session.project,
            footing = self.footing_instructions(),
            witness = self.witness_instructions(),
        )
    }

    /// The paragraph about memory's footing, or nothing where there is none.
    ///
    /// Left out for the same reason as the witness paragraph: a model told to
    /// read a `standing` field that nothing will ever populate has been handed
    /// a rule it cannot use and a reason to doubt the ones it can.
    fn footing_instructions(&self) -> &'static str {
        if self.footing().is_none() {
            return "";
        }
        "\nHow much to trust a fact: assertions carry a `standing`, because hird records \
         which files each one was read off and what those files said at the time. `firm` \
         means the code has not moved since; `shaky` means it has, so the fact is \
         unverified rather than wrong — re-read the file before you act on it; `orphaned` \
         means the file is gone. Nothing marks a fact false; that is your call after \
         looking. When you check a shaky fact and it still holds, `mem_store` it again \
         word for word: that does not duplicate it, it re-anchors it to today's code and \
         records you as another voice for it, and the next agent gets it marked firm. When \
         it does not hold, `mem_store` the truth instead. Pass `paths` (or `task_seq`) so \
         what you record gets a footing of its own.\n"
    }

    /// The paragraph about the witness, or nothing at all where there is none.
    ///
    /// Left out entirely rather than hedged: a model told about `contended` in
    /// a project where nothing will ever populate it has been given a rule it
    /// cannot use and a reason to doubt the ones it can.
    fn witness_instructions(&self) -> &'static str {
        if self.session.witness.is_none() {
            return "";
        }
        "\nThe working tree: hird watches it. A claim fingerprints the repository, and \
         every task_update, task_scope and finishing call compares it again, so results \
         come back with `changed` — the files that moved while you held the task, off the \
         disk rather than out of anyone's summary. Two things there are worth acting on. \
         `undeclared` lists files you have changed that you never declared: call \
         task_scope with them, because the other agents' collision checks are reading \
         your declaration and not your edits. `contended` means a file you declared has \
         moved under another agent that declared it too — whoever read it first is \
         holding a copy that no longer matches, so re-read it before your next write and \
         tell the human. hird watched the file change; it cannot see who typed, so treat \
         `changed` as what happened in your window, not as a list of your own edits. \
         `footprint` is the same evidence in one sentence — `read-only` when nothing has \
         moved, `modified 3 files` when something has — and it is what to tell the human \
         when they ask whether the work changed anything. A claim that answers with \
         `previously` is handing you a task that has been held before — a lease that \
         expired, work released or sent back — and whatever that holder left uncommitted \
         is in your working tree now, looking exactly like code that was always there. \
         The sentence says who held it, how it ended and which files moved; re-read \
         those files before building on or over them.\n"
    }
}

// ------------------------------------------------------------------ arguments

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskListArgs {
    /// Only tasks in this status: open, claimed, in_progress, done, failed or cancelled.
    #[serde(default)]
    pub status: Option<String>,
    /// Include tasks from every project rather than just the current one.
    #[serde(default)]
    pub all_projects: Option<bool>,
    /// Only tasks in this group or any group under it, e.g. "v1.2". Groups
    /// are per project, so this cannot be combined with `all_projects`.
    #[serde(default)]
    pub group: Option<String>,
    /// Only tasks carrying every one of these tags, e.g. ["security"]. `*`
    /// searches: ["deploy.*"] finds any deploy tag. Tags are labels a human
    /// put on tasks for finding them across groups.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// `group_list`'s input.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupListArgs {
    /// Only this group and the groups under it, e.g. "v1.2". Omit for every
    /// group in the project.
    #[serde(default)]
    pub path: Option<String>,
    /// How many levels to include: 1 is just the named group (or just the
    /// roots), 2 adds the level below, and so on. Omit for all of them.
    #[serde(default)]
    pub depth: Option<usize>,
}

/// `group_add`'s input.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupAddArgs {
    /// Where the new group sits: "v1.2" is a root, "v1.2/serde" sits under
    /// v1.2. Each level is letters, digits, '.', '-' or '_'.
    pub path: String,
    /// What to call it on the board.
    #[serde(default)]
    pub title: Option<String>,
    /// What "done" means for this group, in prose.
    #[serde(default)]
    pub body: Option<String>,
    /// Create any missing level above it too. Without this, a missing parent
    /// is refused.
    #[serde(default)]
    pub parents: Option<bool>,
}

/// `group_put`'s input.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupPutArgs {
    /// The group to put the tasks in. It must exist.
    pub path: String,
    /// The task numbers. All of them move, or none do.
    pub seqs: Vec<i64>,
}

/// `group_take`'s input.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupTakeArgs {
    /// The task numbers to take out of whatever group they are in.
    pub seqs: Vec<i64>,
}

/// `group_move`'s input.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupMoveArgs {
    /// The group's path now.
    pub from: String,
    /// Its new path: a new name, a new parent, or both.
    pub to: String,
    /// Create any missing level above the destination.
    #[serde(default)]
    pub parents: Option<bool>,
}

/// `group_remove`'s input.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupPathArgs {
    /// The group's path, e.g. "v1.2/serde".
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SeqArgs {
    /// The task number, as the human refers to it.
    pub seq: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskClaimArgs {
    /// The task number.
    pub seq: i64,
    /// Files you expect to change, as paths or globs relative to the project
    /// root, e.g. ["src/config.rs", "tests/**"]. Declaring them is how the
    /// queue can warn you that another agent is already in there.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskNextArgs {
    /// Consider tasks from every project rather than just the current one.
    #[serde(default)]
    pub all_projects: Option<bool>,
    /// Pass over tasks whose files overlap work another agent holds.
    /// On by default.
    #[serde(default)]
    pub avoid_conflicts: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskScopeArgs {
    /// The task number. You must hold its lease.
    pub seq: i64,
    /// Paths or globs relative to the project root, e.g. ["src/**/*.rs"].
    pub paths: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskSplitArgs {
    /// The task to break up. You must hold its lease.
    pub seq: i64,
    /// The pieces, in the order they should be worked.
    pub subtasks: Vec<SubtaskArgs>,
    /// Make each piece wait for the one before it. Leave this off when the
    /// pieces can be worked at the same time by different agents.
    #[serde(default)]
    pub sequential: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SubtaskArgs {
    /// Short title, as a human would say it.
    pub title: String,
    /// Full instructions for whichever agent picks this up. Write it for
    /// someone who has not seen your session.
    #[serde(default)]
    pub body: Option<String>,
    /// Higher sorts first. Defaults to the parent task's priority.
    #[serde(default)]
    pub priority: Option<i64>,
    /// Files this piece is expected to touch.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Capabilities a claimant must advertise for this piece.
    #[serde(default)]
    pub requires: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskReleaseArgs {
    /// The task number. You must hold its lease.
    pub seq: i64,
    /// Why you are handing it back, for the next agent and the human.
    pub reason: String,
    /// The answer this task needs before any agent can continue. When present,
    /// the task stays out of dispatch until a human runs `hird answer`.
    #[serde(default)]
    pub question: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TaskUpdateArgs {
    /// The task number.
    pub seq: i64,
    /// What you have done or found. Recorded in the task's history.
    pub note: String,
    /// Pass "in_progress" the first time you actually start work.
    #[serde(default)]
    pub status: Option<String>,
    /// The git branch the work is on. An empty string clears it.
    #[serde(default)]
    pub branch: Option<String>,
    /// The worktree the work is done in. An empty string clears it.
    #[serde(default)]
    pub worktree: Option<String>,
    /// The pull request that carries the work, as an http(s) URL. An empty
    /// string clears it.
    #[serde(default)]
    pub pr_url: Option<String>,
    /// Tokens your model read since you last reported, if your harness tells
    /// you. A delta, not a running total. Recorded against you as holder.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    /// Tokens your model wrote since you last reported. A delta, as above.
    #[serde(default)]
    pub output_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TaskCompleteArgs {
    /// The task number.
    pub seq: i64,
    /// A summary of what was done, for the human reading the board. On a
    /// review, this is your findings — written for whoever redoes the work if
    /// you send it back.
    pub result: String,
    /// Required when the task is a review, refused when it is not.
    /// "upheld" — the work stands. "sent_back" — the work is reopened with
    /// your findings appended to its brief, and a fresh review will be filed
    /// when it is completed again.
    #[serde(default)]
    pub verdict: Option<String>,
    /// Tokens your model read since you last reported, if your harness tells
    /// you. A delta, not a running total. Recorded against you as holder.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    /// Tokens your model wrote since you last reported. A delta, as above.
    #[serde(default)]
    pub output_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TaskFailArgs {
    /// The task number.
    pub seq: i64,
    /// Why the task could not be completed.
    pub reason: String,
    /// Tokens your model read since you last reported, if your harness tells
    /// you. A delta, not a running total. Recorded against you as holder.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    /// Tokens your model wrote since you last reported. A delta, as above.
    #[serde(default)]
    pub output_tokens: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemStoreArgs {
    /// One factual assertion, in plain prose.
    pub content: String,
    /// Optional comma-separated tags, e.g. "build,ci".
    #[serde(default)]
    pub tags: Option<String>,
    /// The task you learned this while working, if any.
    #[serde(default)]
    pub task_seq: Option<i64>,
    /// The files this fact is about, as literal paths relative to the project
    /// root, e.g. ["src/config.rs"]. hird records what they say right now, so
    /// a later reader can be told if the code has moved under this fact.
    /// Leave it off when you passed `task_seq` — the files that task is in are
    /// used instead.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemSearchArgs {
    /// Search text. Full-text syntax is supported; plain words are fine.
    pub query: String,
    /// Maximum results to return. Defaults to 20.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Search every project rather than just the current one.
    #[serde(default)]
    pub all_projects: Option<bool>,
    /// Include assertions that have since been replaced.
    #[serde(default)]
    pub include_superseded: Option<bool>,
}

// -------------------------------------------------------------------- results

#[derive(Debug, Serialize)]
struct GroupListResult<'a> {
    project: &'a str,
    count: usize,
    groups: Vec<crate::rollup::Rollup>,
}

#[derive(Debug, Serialize)]
struct GroupPutResult {
    group: String,
    placed: Vec<PlacedRow>,
}

#[derive(Debug, Serialize)]
struct GroupTakeResult {
    left: Vec<PlacedRow>,
    /// Tasks that were in no group, so nothing changed for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_grouped: Vec<i64>,
}

/// What happened to one task: `joined`, `moved`, `already` or `left`.
#[derive(Debug, Serialize)]
struct PlacedRow {
    seq: i64,
    placement: &'static str,
    /// The group it was in before, for `moved` and `left`.
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
}

#[derive(Debug, Serialize)]
struct TaskListResult<'a> {
    project: &'a str,
    all_projects: bool,
    count: usize,
    tasks: Vec<TaskRow>,
    /// Tasks whose leases expired during this call and are open again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    released: Vec<i64>,
}

#[derive(Debug, Serialize)]
struct TaskRow {
    seq: i64,
    title: String,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    holder: Option<String>,
    priority: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requires: Vec<String>,
    /// Required capabilities this MCP session did not advertise. A non-empty
    /// value means the task may be ready globally but cannot be claimed here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_capabilities: Vec<String>,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    /// Unfinished tasks this one waits for. An `open` task with any of these
    /// cannot be claimed yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blocked_by: Vec<i64>,
    /// The question keeping this otherwise-open task out of dispatch.
    #[serde(skip_serializing_if = "Option::is_none")]
    awaiting_answer: Option<String>,
    /// Set when this task is a review of work *you* did, so you cannot claim
    /// it however open it looks. Same reason `blocked_by` is here: a list that
    /// shows unclaimable work as available is lying to whoever reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    recused_from_you: Option<String>,
    /// True on `done` work a review has upheld: finished, and seen to be
    /// finished by a harness that did not do it. Done without this just means
    /// nobody has judged it — or a round of review is still under way.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    upheld: bool,
    /// The group this task is part of, e.g. "v1.2/serde".
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// Labels a human put on this task, e.g. "security". They say what the
    /// work is about; they never affect who may claim it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
}

impl TaskRow {
    fn from_summary(
        summary: TaskSummary,
        show_project: bool,
        blocked_by: Vec<i64>,
        awaiting_answer: Option<Question>,
        recused: Option<Recusal>,
        verdict: Option<Verdict>,
        capabilities: &[String],
    ) -> TaskRow {
        let missing_capabilities = crate::capability::missing(&summary.requirements, capabilities);
        TaskRow {
            seq: summary.seq,
            title: summary.title,
            upheld: summary.status == Status::Done && verdict == Some(Verdict::Upheld),
            status: summary.status,
            holder: summary.claimed_by,
            priority: summary.priority,
            requires: summary.requirements,
            missing_capabilities,
            updated_at: summary.updated_at,
            project: show_project.then_some(summary.project),
            blocked_by,
            awaiting_answer: awaiting_answer.map(|q| q.question),
            recused_from_you: recused.map(|r| r.describe()),
            group: None,
            tags: summary.tags,
        }
    }
}

#[derive(Debug, Serialize)]
struct TaskDetail {
    seq: i64,
    project: String,
    title: String,
    body: String,
    status: Status,
    priority: i64,
    /// Capabilities a claimant must advertise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requires: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
    /// Where the work lives: branch, worktree, pull request.
    #[serde(skip_serializing_if = "Option::is_none")]
    links: Option<TaskLinks>,
    /// The group this task is part of — a feature, a release — if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// Labels a human put on this task, e.g. "security".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// Tokens its holders reported spending on it, in total and per holder.
    #[serde(skip_serializing_if = "TaskUsage::is_empty")]
    usage: TaskUsage,
    /// Questions earlier holders asked, including the answer that resumed
    /// each completed round and the current unanswered one, when present.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    questions: Vec<QuestionRow>,
    created_at: String,
    updated_at: String,
    /// Tasks that must finish before this one can be claimed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    waiting_for: Vec<BlockerRow>,
    /// The finished dependencies this task builds on — each one's own summary
    /// of what it did, and whether that answer is upheld, done, or still
    /// provisional under an unfinished review.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    built_on: Vec<GroundRow>,
    /// Tasks that are waiting for this one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blocks: Vec<i64>,
    /// The files this task has said it will touch.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    /// Overlaps between those files and work other agents hold right now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overlaps: Vec<String>,
    /// Who cannot claim this task, and why. Present on reviews.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recused_from: Vec<String>,
    /// True when finishing this task will file a review of what it changed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    review_on_finish: bool,
    /// The newest verdict delivered on this task's work, when a review has
    /// judged it: who upheld it or sent it back, and after how many rounds.
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<String>,
    /// When this task is a review that has been completed: what it concluded,
    /// per task it judged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    verdicts_delivered: Vec<String>,
    /// What earlier work in the same territory learned. Read before exploring.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recalled: Vec<RecallRow>,
    /// What the working tree was seen to do while this task was held, as
    /// against `paths`, which is what somebody said it would do.
    #[serde(flatten)]
    witness: Evidence,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    events: Vec<EventRow>,
}

/// A dependency, with enough context to act on without another lookup.
#[derive(Debug, Serialize)]
struct BlockerRow {
    seq: i64,
    title: String,
    status: Status,
    /// The unfinished review holding this `done` blocker short of clearing —
    /// present only under `under_review = "holds"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_review: Option<i64>,
}

impl From<Blocker> for BlockerRow {
    fn from(b: Blocker) -> BlockerRow {
        BlockerRow {
            seq: b.seq,
            title: b.title,
            status: b.status,
            pending_review: b.pending_review,
        }
    }
}

/// One finished dependency, handed over with the claim: the summary its own
/// finisher wrote, and how far that word can currently be trusted.
#[derive(Debug, Serialize)]
struct GroundRow {
    seq: i64,
    title: String,
    /// What finishing it said it did — the context this task was ordered
    /// after it to have.
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
    /// `done`, `upheld`, or `under review N, provisional`. Provisional means a
    /// sent-back verdict could reopen that work while this task runs; a
    /// check-in will say so if it happens.
    standing: String,
}

impl From<Ground> for GroundRow {
    fn from(g: Ground) -> GroundRow {
        GroundRow {
            seq: g.seq,
            title: g.title,
            result: g.result,
            standing: g.standing.describe(),
        }
    }
}

fn ground_rows(ground: Vec<Ground>) -> Vec<GroundRow> {
    ground.into_iter().map(GroundRow::from).collect()
}

/// Everything about a task other than its own row.
struct TaskContext {
    waiting_for: Vec<Blocker>,
    ground: Vec<Ground>,
    blocks: Vec<i64>,
    paths: Vec<String>,
    conflicts: Vec<Conflict>,
    recusals: Vec<Recusal>,
    /// Verdicts delivered on this task's work, oldest first.
    verdicts: Vec<VerdictRecord>,
    /// Verdicts this task delivered, when it is a completed review.
    delivered: Vec<VerdictRecord>,
    recalled: Vec<Recalled>,
    witness: Evidence,
    events: Vec<TaskEvent>,
    questions: Vec<Question>,
    requirements: Vec<String>,
    links: Option<TaskLinks>,
    group: Option<String>,
    tags: Vec<String>,
    usage: TaskUsage,
}

impl TaskDetail {
    fn new(task: Task, context: TaskContext) -> TaskDetail {
        TaskDetail {
            seq: task.seq,
            project: task.project,
            title: task.title,
            body: task.body,
            status: task.status,
            priority: task.priority,
            requires: context.requirements,
            holder: task.claimed_by,
            lease_expires_at: task.lease_expires_at,
            result: task.result,
            links: context.links,
            group: context.group,
            tags: context.tags,
            usage: context.usage,
            questions: context
                .questions
                .into_iter()
                .map(QuestionRow::from)
                .collect(),
            created_at: task.created_at,
            updated_at: task.updated_at,
            waiting_for: context
                .waiting_for
                .into_iter()
                .map(BlockerRow::from)
                .collect(),
            built_on: ground_rows(context.ground),
            blocks: context.blocks,
            paths: context.paths,
            overlaps: describe_all(&context.conflicts),
            recused_from: context.recusals.iter().map(Recusal::describe).collect(),
            review_on_finish: task.review,
            verdict: verdict_sentence(&context.verdicts),
            verdicts_delivered: context
                .delivered
                .iter()
                .map(|v| format!("task {}: {}", v.task_seq, v.verdict))
                .collect(),
            recalled: recall_rows(context.recalled),
            witness: context.witness,
            events: context.events.into_iter().map(EventRow::from).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct QuestionRow {
    n: i64,
    question: String,
    asked_by: String,
    asked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answered_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answered_at: Option<String>,
}

impl From<Question> for QuestionRow {
    fn from(q: Question) -> QuestionRow {
        QuestionRow {
            n: q.n,
            question: q.question,
            asked_by: q.asked_by,
            asked_at: q.asked_at,
            answer: q.answer,
            answered_by: q.answered_by,
            answered_at: q.answered_at,
        }
    }
}

/// Conflicts as the sentences a model can relay without rewording them.
fn describe_all(conflicts: &[Conflict]) -> Vec<String> {
    conflicts.iter().map(Conflict::describe).collect()
}

/// The newest verdict on a task's work as one sentence, with the round count
/// when there has been more than one — "sent back once already" is exactly the
/// context the next reader of this task needs.
fn verdict_sentence(verdicts: &[VerdictRecord]) -> Option<String> {
    let latest = verdicts.last()?;
    Some(if verdicts.len() > 1 {
        format!(
            "{}, verdict {} on this work",
            latest.describe(),
            verdicts.len()
        )
    } else {
        latest.describe()
    })
}

#[derive(Debug, Serialize)]
struct EventRow {
    at: String,
    actor: String,
    kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    detail: String,
}

impl From<TaskEvent> for EventRow {
    fn from(e: TaskEvent) -> EventRow {
        EventRow {
            at: e.at,
            actor: e.actor,
            kind: e.kind.as_str().to_string(),
            detail: e.detail,
        }
    }
}

/// One assertion the queue volunteered, and why.
///
/// `why` is a sentence rather than a code: the agent that reads this is a
/// language model, and "learned on task 4 (Port the config loader), working
/// src/config.rs" tells it how much to trust the fact and who to ask.
#[derive(Debug, Serialize)]
struct RecallRow {
    content: String,
    why: String,
    actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_seq: Option<i64>,
    created_at: String,
    /// Pass to `mem_search` results or quote to the human; assertions are
    /// never edited, so an id stays valid.
    id: String,
    /// `firm`, `shaky` or `orphaned`: whether the code this was learned from is
    /// still the code on disk. Absent means hird has no footing for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    standing: Option<&'static str>,
    /// Present only when there is something to do about it — the files have
    /// moved, or the agent that wrote this is not the only one who has said it.
    #[serde(skip_serializing_if = "Option::is_none")]
    caution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    corroboration: Option<String>,
}

impl RecallRow {
    fn new(r: Recalled) -> RecallRow {
        let standing = r.standing.filter(|s| *s != Standing::Unanchored);
        RecallRow {
            why: r.reason.describe(),
            content: r.assertion.content,
            actor: r.assertion.actor,
            task_seq: r.task_seq,
            created_at: r.assertion.created_at,
            id: r.assertion.id,
            standing: standing.as_ref().map(|s| s.as_str()),
            // Only the standings worth acting on carry their sentence here. A
            // claim's recall is the smallest budget in hird and it lands in an
            // agent's context unasked; "this file is unchanged" spent on all
            // five rows would crowd out the one row that says otherwise.
            caution: standing
                .filter(Standing::needs_checking)
                .and_then(|s| s.describe()),
            corroboration: r.corroboration,
        }
    }
}

fn recall_rows(recalled: Vec<Recalled>) -> Vec<RecallRow> {
    recalled.into_iter().map(RecallRow::new).collect()
}

#[derive(Debug, Serialize)]
struct ClaimResult {
    claimed: i64,
    holder: String,
    lease_expires_at: String,
    title: String,
    body: String,
    priority: i64,
    project: String,
    /// The group this task is part of — the feature or release it serves.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// Labels a human put on this task, e.g. "security".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// Capabilities this session proved it had when the claim landed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requires: Vec<String>,
    /// The files this task is on record as touching.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    /// Overlaps with work other agents hold. Non-empty means someone else is
    /// already in these files.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overlaps: Vec<String>,
    /// What earlier agents recorded about this task or these files. Nobody
    /// asked for it; the queue knew it was relevant and sent it along.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recalled: Vec<RecallRow>,
    /// The finished tasks this one builds on: each one's own summary of what
    /// it did, and how far that word can be trusted. The dependency order
    /// existed because this task needs to know what that work turned out to
    /// be — so here it is, unasked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    built_on: Vec<GroundRow>,
    /// Decisions earlier holders stopped to ask for. Every row here is
    /// answered — an unresolved one would have prevented this claim.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    questions: Vec<QuestionRow>,
    /// Every earlier attempt at this work that was rejected: whose, by what
    /// judge, and what the judge said, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attempts: Vec<crate::model::Attempt>,
    /// What happened to this task before this claim, when it has changed
    /// hands: who held it, how that holding ended, and what moved under them
    /// — because whatever they left uncommitted is in the tree this claim
    /// starts from, indistinguishable from code that was always there.
    #[serde(skip_serializing_if = "Option::is_none")]
    previously: Option<String>,
    /// Restated so the model does not have to remember the initialize text.
    reminder: String,
}

impl ClaimResult {
    fn new(
        claim: Claim,
        holder: String,
        heartbeat: u64,
        recalled: Vec<Recalled>,
        previously: Option<String>,
    ) -> ClaimResult {
        let overlaps = describe_all(&claim.conflicts);
        let questions: Vec<QuestionRow> = claim
            .questions
            .iter()
            .cloned()
            .map(QuestionRow::from)
            .collect();
        let provisional: Vec<i64> = claim
            .ground
            .iter()
            .filter(|g| g.standing.is_provisional())
            .map(|g| g.seq)
            .collect();
        let heartbeat_rule = format!(
            "call task_update at least every {heartbeat} minutes to keep this lease, \
             then task_complete or task_fail when you are done"
        );
        let mut reminder = if overlaps.is_empty() {
            heartbeat_rule
        } else {
            format!(
                "another agent is already in some of these files — say so before you edit \
                 them. Otherwise: {heartbeat_rule}"
            )
        };
        if !provisional.is_empty() {
            let listed = provisional
                .iter()
                .map(|seq| format!("task {seq}"))
                .collect::<Vec<_>>()
                .join(", ");
            reminder = format!(
                "{listed} in `built_on` {} finished but still under review — a sent-back \
                 verdict would reopen {}, and your next check-in will say so if it happens. \
                 {reminder}",
                plural(provisional.len(), "is", "are"),
                plural(provisional.len(), "it", "them"),
            );
        }
        if !recalled.is_empty() {
            reminder = format!(
                "read `recalled` first — earlier agents left those notes about this work, \
                 and each says where it came from. Then: {reminder}"
            );
        }
        if previously.is_some() {
            reminder = format!(
                "this task has been held before — `previously` says by whom and what moved \
                 under them; re-read those files rather than assuming the tree is untouched. \
                 {reminder}"
            );
        }
        if let Some(last) = claim.attempts.last() {
            reminder = format!(
                "this work has been rejected {} time{} — read `attempts`, newest last, and \
                 fix what the latest one ({} by {}) says before anything else. {reminder}",
                claim.attempts.len(),
                if claim.attempts.len() == 1 { "" } else { "s" },
                last.outcome,
                last.source,
            );
        }
        if !questions.is_empty() {
            reminder = format!(
                "read `questions` before continuing — an earlier holder stopped for those \
                 decisions, and the answers are part of this task's brief. Then: {reminder}"
            );
        }
        ClaimResult {
            claimed: claim.task.seq,
            holder,
            lease_expires_at: claim.task.lease_expires_at.unwrap_or_default(),
            title: claim.task.title,
            body: claim.task.body,
            priority: claim.task.priority,
            project: claim.task.project,
            group: claim.group,
            tags: claim.tags,
            requires: claim.requirements,
            paths: claim.paths,
            overlaps,
            recalled: recall_rows(recalled),
            built_on: ground_rows(claim.ground),
            questions,
            attempts: claim.attempts,
            previously,
            reminder,
        }
    }
}

/// What `task_next` answers with: a claim, or the reason there wasn't one.
#[derive(Debug, Serialize)]
struct NextResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    claimed: Option<ClaimResult>,
    /// One sentence explaining an empty-handed answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    idle: Option<String>,
    /// The queue is in recess: the human stood it down, and nothing is handed
    /// out until they lift it. Not idle — standing by is the correct move.
    #[serde(skip_serializing_if = "Option::is_none")]
    recess: Option<String>,
    /// Open tasks that are waiting on unfinished dependencies.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blocked: Vec<i64>,
    /// Tasks whose every dependency is finished but for a verdict — the queue
    /// is configured to hold their dependents until the named review
    /// concludes. Different from `blocked`: the fix is a review being read,
    /// not work being done.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    held: Vec<HeldRow>,
    /// Open tasks parked until a human answers the named question.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    awaiting_answer: Vec<AwaitingAnswerRow>,
    /// Ready tasks passed over because another agent is in their files.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    deferred: Vec<DeferredRow>,
    /// Ready tasks this harness is barred from, and why. Usually a review of
    /// work this harness did: say so to the human, because the task is waiting
    /// for a different tool and not for time to pass.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recused: Vec<RecusedRow>,
    /// Ready tasks the policy serving this connection would not let it take.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    gated: Vec<RecusedRow>,
    /// Ready tasks this session is not equipped to perform.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    incompatible: Vec<IncompatibleRow>,
}

#[derive(Debug, Serialize)]
struct DeferredRow {
    seq: i64,
    overlaps: Vec<String>,
}

#[derive(Debug, Serialize)]
struct HeldRow {
    seq: i64,
    /// The unfinished review whose verdict this task waits on.
    review: i64,
}

#[derive(Debug, Serialize)]
struct AwaitingAnswerRow {
    seq: i64,
    question: String,
}

#[derive(Debug, Serialize)]
struct RecusedRow {
    seq: i64,
    why: String,
}

#[derive(Debug, Serialize)]
struct IncompatibleRow {
    seq: i64,
    missing: Vec<String>,
}

impl NextResult {
    fn new(
        dispatch: Dispatch,
        holder: String,
        heartbeat: u64,
        recalled: Vec<Recalled>,
        previously: Option<String>,
    ) -> NextResult {
        let idle = dispatch.claim.is_none().then(|| idle_reason(&dispatch));
        NextResult {
            claimed: dispatch
                .claim
                .map(|claim| ClaimResult::new(claim, holder, heartbeat, recalled, previously)),
            idle,
            recess: dispatch.recess.map(|r| r.describe()),
            blocked: dispatch.blocked,
            held: dispatch
                .held
                .into_iter()
                .map(|(seq, review)| HeldRow { seq, review })
                .collect(),
            awaiting_answer: dispatch
                .awaiting_answer
                .into_iter()
                .map(|(seq, question)| AwaitingAnswerRow {
                    seq,
                    question: question.question,
                })
                .collect(),
            deferred: dispatch
                .deferred
                .into_iter()
                .map(|(seq, conflicts)| DeferredRow {
                    seq,
                    overlaps: describe_all(&conflicts),
                })
                .collect(),
            recused: dispatch
                .recused
                .into_iter()
                .map(|(seq, recusal)| RecusedRow {
                    seq,
                    why: recusal.describe(),
                })
                .collect(),
            gated: dispatch
                .gated
                .into_iter()
                .map(|(seq, why)| RecusedRow { seq, why })
                .collect(),
            incompatible: dispatch
                .incompatible
                .into_iter()
                .map(|(seq, missing)| IncompatibleRow { seq, missing })
                .collect(),
        }
    }
}

/// Why the queue had nothing to hand out, in the terms the agent can act on.
fn idle_reason(dispatch: &Dispatch) -> String {
    // A recess outranks every other sentence, because it is the one answer
    // under which nothing else was even considered: the human stood the queue
    // down, and standing by — not retrying, not escalating — is the move.
    if let Some(recess) = &dispatch.recess {
        return format!(
            "in recess, not idle: {}. Stand by rather than retrying; the human \
             decides when claims resume",
            recess.describe()
        );
    }
    // Like a recusal, a role is not something waiting will change.
    if dispatch.claim.is_none()
        && dispatch.recused.is_empty()
        && dispatch.held.is_empty()
        && dispatch.awaiting_answer.is_empty()
        && dispatch.blocked.is_empty()
        && dispatch.deferred.is_empty()
        && dispatch.incompatible.is_empty()
    {
        if let Some((seq, why)) = dispatch.gated.first() {
            return format!(
                "{} task{} ready, but this connection may not take {}: task {seq}: {why}",
                dispatch.gated.len(),
                plural(dispatch.gated.len(), " is", "s are"),
                if dispatch.gated.len() == 1 {
                    "it"
                } else {
                    "them"
                }
            );
        }
    }
    let recused = dispatch.recused.len();
    let held = dispatch.held.len();
    let awaiting = dispatch.awaiting_answer.len();
    let blocked = dispatch.blocked.len();
    let deferred = dispatch.deferred.len();
    let incompatible = dispatch.incompatible.len();

    // Named first when it is the only thing left, because it is the only one
    // of the four that waiting will not fix: a review of this harness's own
    // work stays unclaimable until somebody opens a different tool.
    if recused > 0
        && held == 0
        && awaiting == 0
        && blocked == 0
        && deferred == 0
        && incompatible == 0
    {
        return format!(
            "{recused} task{} ready, but every one of them is a review of work this harness \
             did — they need an agent in another harness. Tell the human; waiting will not \
             change it",
            plural(recused, " is", "s are")
        );
    }
    // Held gets its own sentence when it is the whole story: "the work is done
    // and its review has not concluded" points at a review to work or chase,
    // where "waiting on dependencies" points at work that has not happened.
    if held > 0
        && recused == 0
        && awaiting == 0
        && blocked == 0
        && deferred == 0
        && incompatible == 0
    {
        let mut reviews: Vec<i64> = dispatch.held.iter().map(|(_, review)| *review).collect();
        reviews.sort_unstable();
        reviews.dedup();
        let listed = reviews
            .iter()
            .map(|s| format!("{s}"))
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "{held} task{} finished but for a verdict: this queue holds dependents until \
             review {listed} concludes. The way forward is that review, not waiting",
            plural(held, " is", "s are")
        );
    }
    if awaiting > 0
        && recused == 0
        && held == 0
        && blocked == 0
        && deferred == 0
        && incompatible == 0
    {
        return format!(
            "{awaiting} open task{} awaiting a human answer; `awaiting_answer` names the \
             question{}. No agent can make progress on {} until the answer is recorded",
            plural(awaiting, " is", "s are"),
            plural(awaiting, "", "s"),
            plural(awaiting, "it", "them"),
        );
    }
    let mut tail = String::new();
    if held > 0 {
        tail.push_str(&format!(
            ", and {held} held until a review delivers its verdict"
        ));
    }
    if recused > 0 {
        tail.push_str(&format!(
            ", and {recused} that this harness is recused from (they need another harness)"
        ));
    }
    if awaiting > 0 {
        tail.push_str(&format!(
            ", and {awaiting} awaiting a human answer before any agent can continue"
        ));
    }
    if incompatible > 0 {
        tail.push_str(&format!(
            ", and {incompatible} requiring capabilities this session does not advertise"
        ));
    }
    let standing_down = dispatch.in_recess.len();
    if standing_down > 0 {
        tail.push_str(&format!(
            ", and {standing_down} in a project whose queue the human stood down"
        ));
    }
    match (blocked, deferred) {
        // Both zero with a tail means everything left is held or recused; the
        // tail carries the counts.
        (0, 0) if !tail.is_empty() => {
            format!("nothing is workable: {}", tail.trim_start_matches(", and "))
        }
        (0, 0) => "nothing is open in this project; the queue is empty".to_string(),
        (0, n) => format!(
            "{n} task{} ready, but every one of them touches files another agent is \
             working right now; try again once they finish{tail}",
            plural(n, " is", "s are")
        ),
        (n, 0) => format!(
            "{n} task{} open, but all of them are waiting on unfinished dependencies{tail}",
            plural(n, " is", "s are")
        ),
        (blocked, deferred) => format!(
            "nothing is workable: {blocked} task{} waiting on dependencies and \
             {deferred} overlapping files another agent is in{tail}",
            plural(blocked, " is", "s are")
        ),
    }
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
}

/// What the witness saw, in the shape every tool that reports it uses.
///
/// Flattened into the results rather than nested, so an agent reading a
/// `task_update` reply sees `contended` at the top level next to its own note
/// instead of having to know there is a witness at all. Every field disappears
/// when it is empty, which is the ordinary case and the quiet one.
#[derive(Debug, Default, Serialize)]
struct Evidence {
    /// Whether this task has changed anything at all: `read-only` when the
    /// tree has not moved since it was claimed, `modified 3 files` when it
    /// has. Absent where hird was not watching, which is not the same as
    /// nothing having happened — say which of the two you are reporting.
    #[serde(skip_serializing_if = "Option::is_none")]
    footprint: Option<String>,
    /// Files that moved while you held this task, as `path (modified)`. Not a
    /// claim about who moved them — one checkout, several agents.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changed: Vec<String>,
    /// Files you and another live agent both declared, which have since moved.
    /// Somebody's copy is out of date; the sentence says whose and what to do.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    contended: Vec<String>,
    /// Files that moved under you that none of your declared patterns covers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    undeclared: Vec<String>,
    /// Set when the working tree was too dirty to fingerprint in full, so
    /// `changed` is a floor rather than the whole story. Reported rather than
    /// swallowed: a list that silently stops short reads exactly like a list
    /// that found everything.
    #[serde(skip_serializing_if = "Option::is_none")]
    partial: Option<String>,
    /// Whether another agent held a task in this project at the same time.
    /// Not reported — it only decides how confidently the advice can speak.
    #[serde(skip)]
    alone: bool,
    /// The same answer `footprint` is written from, kept in its typed form so
    /// a result assembled after the task has stopped being worked can re-say
    /// it without the hedge a task still in flight needs.
    #[serde(skip)]
    watched: Footprint,
}

impl Evidence {
    /// The same evidence, re-said for a task that has just stopped being
    /// worked.
    ///
    /// The last look has to be taken while the task is still live, or its
    /// footprint would miss whatever it did on the way out — so by the time
    /// the reply is written the hedge in "read-only so far" is one call out
    /// of date. There is no more work coming: it is the whole story now.
    fn settled(mut self) -> Evidence {
        self.footprint = self.watched.describe(false);
        self
    }

    /// The one thing to do about it, or nothing.
    ///
    /// Ordered by cost of ignoring it: losing another agent's work beats
    /// leaving the board's picture of your file scope wrong.
    fn advice(&self) -> Option<String> {
        if !self.contended.is_empty() {
            return Some(
                "a file you declared has changed under another agent that declared it too — \
                 re-read it before your next write, and tell the human"
                    .to_string(),
            );
        }
        if !self.undeclared.is_empty() {
            let listed = self.undeclared.join(", ");
            // Alone in the project, a file that moved moved because of you.
            // With another agent live, hird watched the file and not the
            // keyboard, and the advice has to leave room for that.
            return Some(if self.alone {
                format!(
                    "you have changed {} nobody was told about: {listed}. Call task_scope \
                     with {} so the other agents' collision checks can see it",
                    plural(self.undeclared.len(), "a file", "files"),
                    plural(self.undeclared.len(), "it", "them"),
                )
            } else {
                format!(
                    "{listed} moved while you held this task and nobody has declared {}. If \
                     the edit was yours, call task_scope so the other agents can see it; if \
                     it was not, another agent is working outside what it declared",
                    plural(self.undeclared.len(), "it", "them"),
                )
            });
        }
        None
    }
}

#[derive(Debug, Serialize)]
struct ScopeResult {
    seq: i64,
    paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overlaps: Vec<String>,
    #[serde(flatten)]
    witness: Evidence,
    /// What to do about it, in one sentence.
    advice: String,
}

#[derive(Debug, Serialize)]
struct SplitResult {
    seq: i64,
    status: Status,
    /// The pieces, in the order they were filed.
    subtasks: Vec<SubtaskRow>,
    note: String,
}

#[derive(Debug, Serialize)]
struct SubtaskRow {
    seq: i64,
    title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    waiting_for: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requires: Vec<String>,
}

#[derive(Debug, Serialize)]
struct UpdateResult {
    seq: i64,
    status: Status,
    lease_expires_at: String,
    note_recorded: String,
    /// The task's links after this update, when it set any.
    #[serde(skip_serializing_if = "Option::is_none")]
    links: Option<TaskLinks>,
    /// The task's token totals after this update, when it reported any.
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<TaskUsage>,
    /// Dependencies of this task that have stopped being `done` since the
    /// claim let it through — sent back by a review, reopened, cancelled or
    /// failed. One sentence each; the first also lands in `advice`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ground_shifted: Vec<String>,
    #[serde(flatten)]
    witness: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    advice: Option<String>,
}

#[derive(Debug, Serialize)]
struct FinishResult {
    seq: i64,
    status: Status,
    result: String,
    /// What the working tree says this task did, which is not the same source
    /// as `result` — that is the agent's own account of itself.
    #[serde(flatten)]
    witness: Evidence,
    /// The review task this completion filed, if the work was marked for one.
    /// It is scoped to the files that moved and recused from your harness, so
    /// another agent will pick it up. Tell the human its number.
    #[serde(skip_serializing_if = "Option::is_none")]
    review_filed: Option<i64>,
    /// When the finished task was a review: what your verdict did, per task
    /// judged. Relay these sentences to the human as they stand.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    verdicts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    advice: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReleaseResult {
    #[serde(flatten)]
    finish: FinishResult,
    /// Present when this was not an ordinary handoff: no agent can claim the
    /// task until the human records an answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    awaiting_answer: Option<String>,
}

impl FinishResult {
    fn new(
        seq: i64,
        status: Status,
        result: String,
        witness: Evidence,
        review_filed: Option<i64>,
        delivered: &[Delivered],
    ) -> FinishResult {
        let witness = witness.settled();
        // A filed review outranks the witness's advice: it is the thing the
        // agent has to say out loud, and it is about to stop being this
        // agent's business entirely. A delivered verdict outranks the witness
        // for the same reason: the queue already acted on it.
        let advice = match (review_filed, delivered) {
            (Some(review), _) => Some(format!(
                "this work was marked for review, so task {review} is now open for an agent in \
                 another harness — you cannot take it yourself. Tell the human."
            )),
            (None, [.., _]) if delivered.iter().any(|d| d.reopened) => Some(
                "the work you sent back is open again carrying your findings; any agent — \
                 its author included — may pick it up, and completing it will file a fresh \
                 review. Tell the human the verdict."
                    .to_string(),
            ),
            (None, [.., _]) => Some(
                "your verdict is on the record. Tell the human what you concluded.".to_string(),
            ),
            (None, []) => witness.advice(),
        };
        FinishResult {
            seq,
            status,
            result,
            advice,
            witness,
            review_filed,
            verdicts: delivered.iter().map(Delivered::describe).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct MemStoreResult {
    id: String,
    project: String,
    content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_seq: Option<i64>,
    created_at: String,
    /// True when this exact sentence was already on file. Nothing was
    /// duplicated: the original assertion keeps its id and its author, you have
    /// been recorded as another voice for it, and its footing has been re-taken
    /// against the code as it stands now.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    affirmed: bool,
    /// The files this fact is now on record as having been read off.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    anchored_to: Vec<String>,
    /// Who has stated it, if more than one agent has.
    #[serde(skip_serializing_if = "Option::is_none")]
    corroboration: Option<String>,
}

#[derive(Debug, Serialize)]
struct MemSearchResult<'a> {
    query: &'a str,
    project: &'a str,
    all_projects: bool,
    count: usize,
    assertions: Vec<AssertionRow>,
}

#[derive(Debug, Serialize)]
struct AssertionRow {
    id: String,
    content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    actor: String,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    superseded: bool,
    /// `firm`, `shaky` or `orphaned` — how the files this was learned against
    /// compare with the ones on disk right now. Absent means hird has no
    /// footing for it and is not guessing.
    #[serde(skip_serializing_if = "Option::is_none")]
    standing: Option<&'static str>,
    /// The same, as a sentence you can relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    footing: Option<String>,
}

impl AssertionRow {
    fn new(a: Assertion, show_project: bool, standing: Option<&Standing>) -> AssertionRow {
        let tags = a.tag_list().into_iter().map(str::to_string).collect();
        let standing = standing.filter(|s| **s != Standing::Unanchored);
        AssertionRow {
            id: a.id,
            tags,
            content: a.content,
            actor: a.actor,
            created_at: a.created_at,
            project: show_project.then_some(a.project),
            superseded: a.superseded_by.is_some(),
            standing: standing.map(Standing::as_str),
            footing: standing.and_then(Standing::describe),
        }
    }
}

// ---------------------------------------------------------------------- tools

#[tool_router]
impl HirdMcp {
    /// List tasks in the queue. Run this first to see what work exists.
    #[tool(name = "task_list")]
    async fn task_list(
        &self,
        Parameters(args): Parameters<TaskListArgs>,
    ) -> Result<String, String> {
        let status = match args
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(raw.parse::<Status>().map_err(|e| e.to_string())?),
            None => None,
        };
        let scope = self.scope(args.all_projects);
        let show_project = scope.is_all();
        let group = args
            .group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty());
        if group.is_some() && scope.is_all() {
            return Err(
                "`group` and `all_projects` do not combine: groups belong to one project"
                    .to_string(),
            );
        }
        let wanted = crate::repo::TagPattern::parse_all(args.tags.as_deref().unwrap_or_default())
            .map_err(stringify)?;
        let (under, membership) = self
            .with_db(|db| {
                let under = group
                    .map(|g| db.groups().tasks_under(&self.session.project, g))
                    .transpose()?;
                Ok::<_, Error>((under, db.groups().membership(&scope)?))
            })
            .map_err(stringify)?;

        let actor = self.actor();
        let (released, dispatched, tasks, unmet, questions, recused, standing) =
            self.with_db(|db| {
                let released = db
                    .tasks()
                    .sweep_leases()
                    .map(|s| s.expired)
                    .unwrap_or_default();
                // Expiry is enforced lazily, so this sweep is the moment the
                // queue first knows these tasks are back in the pool — which
                // makes it the herald's moment too.
                let dispatched = self.expired_announcements(db, &released);
                let listed = db.tasks().list(&scope, status);
                // Which of these this session is barred from. Only the open ones
                // are worth asking about: a claimed or finished task's claimability
                // is not the reader's question.
                let recused: BTreeMap<i64, Recusal> = listed
                    .as_ref()
                    .map(|tasks| {
                        tasks
                            .iter()
                            .filter(|t| t.status == Status::Open)
                            .filter_map(|t| {
                                db.recusals()
                                    .bars(t.seq, &actor)
                                    .ok()
                                    .flatten()
                                    .map(|r| (t.seq, r))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (
                    released,
                    dispatched,
                    listed,
                    db.deps()
                        .unmet_map(&scope, self.shared.config.clearance())
                        .unwrap_or_default(),
                    db.questions().unanswered_map(&scope).unwrap_or_default(),
                    recused,
                    db.verdicts().standing(&scope).unwrap_or_default(),
                )
            });
        self.announce(&dispatched);
        let mut tasks = tasks.map_err(stringify)?;
        if let Some(under) = &under {
            tasks.retain(|t| under.contains(&t.seq));
        }
        if !wanted.is_empty() {
            tasks.retain(|t| wanted.iter().all(|w| w.matches_any(&t.tags)));
        }

        json(&TaskListResult {
            project: &self.session.project,
            all_projects: scope.is_all(),
            count: tasks.len(),
            tasks: tasks
                .into_iter()
                .map(|t| {
                    let blocked = unmet.get(&t.seq).cloned().unwrap_or_default();
                    let question = questions.get(&t.seq).cloned();
                    let barred = recused.get(&t.seq).cloned();
                    let verdict = standing.get(&t.seq).copied();
                    let group = membership.get(&t.seq).cloned();
                    let mut row = TaskRow::from_summary(
                        t,
                        show_project,
                        blocked,
                        question,
                        barred,
                        verdict,
                        &self.session.capabilities,
                    );
                    row.group = group;
                    row
                })
                .collect(),
            released,
        })
    }

    /// Read one task in full: instructions, dependencies, file scope and history.
    #[tool(name = "task_get")]
    async fn task_get(&self, Parameters(args): Parameters<SeqArgs>) -> Result<String, String> {
        self.sweep_announcing();
        let recall_limit = self.shared.config.recall_limit();
        let detail = self.with_db(|db| {
            let task = db.tasks().get(args.seq)?;
            let (waiting_for, conflicts) = db
                .tasks()
                .readiness(args.seq, self.shared.config.clearance())?;
            Ok::<_, Error>(TaskDetail::new(
                task.clone(),
                TaskContext {
                    waiting_for,
                    ground: db.deps().ground(args.seq)?,
                    blocks: db
                        .deps()
                        .dependents(args.seq)?
                        .into_iter()
                        .map(|b| b.seq)
                        .collect(),
                    paths: db.scopes().for_task(args.seq)?,
                    conflicts,
                    recusals: db.recusals().for_task(args.seq)?,
                    verdicts: db.verdicts().for_task(args.seq)?,
                    delivered: db.verdicts().of_review(args.seq)?,
                    recalled: self.recall(db, args.seq, recall_limit),
                    witness: self.evidence(db, args.seq),
                    events: db.tasks().events(&task.id, EVENT_WINDOW)?,
                    questions: db.questions().for_task(args.seq)?,
                    requirements: db.requirements().for_task(args.seq)?,
                    links: db.links().for_task(args.seq)?,
                    group: db.groups().of_task(args.seq)?,
                    tags: db.tags().for_task(args.seq)?,
                    usage: db.usage().for_task(args.seq)?,
                },
            ))
        });
        json(&detail.map_err(stringify)?)
    }

    /// Claim a task before working on it. Fails if someone else already holds
    /// it, or if it is still waiting on another task.
    #[tool(name = "task_claim")]
    async fn task_claim(
        &self,
        Parameters(args): Parameters<TaskClaimArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let actor = self.actor();
        let ttl = self.shared.config.lease_ttl();
        let paths = args.paths.unwrap_or_default();
        let policy = self.shared.config.on_conflict();
        let recall_limit = self.shared.config.recall_limit();
        // Recall runs after the claim, so it sees the paths this call just
        // declared — claiming with `paths` is what makes the file-scope half
        // of recall work on the very first call.
        let (claim, recalled, previously) = self
            .with_db(|db| {
                let claim = db
                    .tasks()
                    .gated(self.session.gate.as_deref())
                    .escalating_after(self.shared.config.max_attempts)
                    .claim_scoped_with_capabilities(
                        args.seq,
                        &actor,
                        ttl,
                        &paths,
                        policy,
                        self.shared.config.clearance(),
                        &self.session.capabilities,
                    )?;
                // The tree as it stands is this task's baseline, so anything
                // that moves from here is inside its window and everything
                // already dirty is not.
                self.begin_witnessing(db, args.seq);
                Ok::<_, Error>((
                    claim,
                    self.recall(db, args.seq, recall_limit),
                    self.inheritance(db, args.seq),
                ))
            })
            .map_err(stringify)?;

        json(&ClaimResult::new(
            claim,
            actor,
            self.heartbeat_minutes(),
            recalled,
            previously,
        ))
    }

    /// Be handed the next task worth doing, already claimed. Use this when the
    /// human says to work the queue without naming a task number.
    #[tool(name = "task_next")]
    async fn task_next(
        &self,
        Parameters(args): Parameters<TaskNextArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let actor = self.actor();
        let ttl = self.shared.config.lease_ttl();
        let scope = self.scope(args.all_projects);
        let avoid = self.shared.config.avoid_conflicts(args.avoid_conflicts);
        let recall_limit = self.shared.config.recall_limit();
        let (dispatch, recalled, previously) = self
            .with_db(|db| {
                let dispatch = db
                    .tasks()
                    .gated(self.session.gate.as_deref())
                    .escalating_after(self.shared.config.max_attempts)
                    .claim_next_with_capabilities(
                        &actor,
                        ttl,
                        &scope,
                        avoid,
                        self.shared.config.clearance(),
                        &self.session.capabilities,
                    )?;
                let (recalled, previously) = match &dispatch.claim {
                    Some(claim) => {
                        self.begin_witnessing(db, claim.task.seq);
                        (
                            self.recall(db, claim.task.seq, recall_limit),
                            self.inheritance(db, claim.task.seq),
                        )
                    }
                    None => (Vec::new(), None),
                };
                Ok::<_, Error>((dispatch, recalled, previously))
            })
            .map_err(stringify)?;

        json(&NextResult::new(
            dispatch,
            actor,
            self.heartbeat_minutes(),
            recalled,
            previously,
        ))
    }

    /// Say which files a task you hold is going to change, and find out
    /// whether another agent is already working in them.
    #[tool(name = "task_scope")]
    async fn task_scope(
        &self,
        Parameters(args): Parameters<TaskScopeArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let actor = self.actor();
        let policy = self.shared.config.on_conflict();
        let (paths, conflicts, evidence) = self
            .with_db(|db| {
                // Holder-only, like every other write to a claimed task.
                let task = db.tasks().get(args.seq)?;
                if !task.status.is_active() || task.claimed_by.as_deref() != Some(actor.as_str()) {
                    return Err(Error::NotHolder {
                        seq: args.seq,
                        status: task.status,
                        holder: task.claimed_by,
                        actor: actor.clone(),
                    });
                }
                let conflicts = db.scopes().declare(args.seq, &args.paths, &actor, policy)?;
                // Declaring is the moment the witness has something to say:
                // these patterns are what the contention detector needs, and
                // the tree may already have moved under them.
                Ok::<_, Error>((
                    db.scopes().for_task(args.seq)?,
                    conflicts,
                    self.witnessed(db, args.seq),
                ))
            })
            .map_err(stringify)?;

        let overlaps = describe_all(&conflicts);
        let advice = match (evidence.advice(), overlaps.is_empty()) {
            (Some(urgent), _) => urgent,
            (None, false) => "tell the human about the overlap before editing those files, \
                              and prefer to work elsewhere until it clears"
                .to_string(),
            (None, true) => "no other agent is in these files; go ahead".to_string(),
        };
        json(&ScopeResult {
            seq: args.seq,
            paths,
            overlaps,
            witness: evidence,
            advice,
        })
    }

    /// Break a task you hold into pieces other agents can work in parallel.
    /// The original waits for them and goes back in the pool.
    #[tool(name = "task_split")]
    async fn task_split(
        &self,
        Parameters(args): Parameters<TaskSplitArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let actor = self.actor();
        let empty: Vec<String> = Vec::new();
        let subtasks: Vec<Subtask<'_>> = args
            .subtasks
            .iter()
            .map(|s| Subtask {
                title: &s.title,
                body: s.body.as_deref().unwrap_or(""),
                priority: s.priority,
                paths: s.paths.as_ref().unwrap_or(&empty),
                requirements: s.requires.as_ref().unwrap_or(&empty),
            })
            .collect();
        let sequential = args.sequential.unwrap_or(false);

        let (parent, children, dispatched) = self
            .with_db(|db| {
                let (parent, children) =
                    db.tasks().split(args.seq, &actor, &subtasks, sequential)?;
                // The pieces are open the moment the split commits — all of
                // them workable at once, or only the first of a sequence.
                let dispatched: Vec<Announcement> = children
                    .iter()
                    .filter_map(|child| self.dispatchable(db, Cause::Filed, child.seq))
                    .collect();
                Ok::<_, Error>((parent, children, dispatched))
            })
            .map_err(stringify)?;
        self.announce(&dispatched);

        let mut previous: Option<i64> = None;
        let rows = children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                let waiting_for = match previous.replace(child.seq) {
                    Some(prior) if sequential => vec![prior],
                    _ => Vec::new(),
                };
                SubtaskRow {
                    seq: child.seq,
                    title: child.title.clone(),
                    waiting_for,
                    requires: args.subtasks[index]
                        .requires
                        .as_ref()
                        .map(|r| {
                            crate::capability::normalize_all(r)
                                .expect("subtask requirements were validated before filing")
                        })
                        .unwrap_or_default(),
                }
            })
            .collect();

        json(&SplitResult {
            seq: parent.seq,
            status: parent.status,
            subtasks: rows,
            note: format!(
                "task {} is back in the pool and now waits for {} piece{}; you no longer \
                 hold it. Call task_next for your own next piece of work",
                parent.seq,
                children.len(),
                if children.len() == 1 { "" } else { "s" }
            ),
        })
    }

    /// Hand back a task you hold without finishing it, so another agent can
    /// take it. Prefer task_fail when the task itself is the problem.
    #[tool(name = "task_release")]
    async fn task_release(
        &self,
        Parameters(args): Parameters<TaskReleaseArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let actor = self.actor();
        let question = args.question.as_deref().map(str::trim);
        let (task, evidence, dispatched, asked) = self
            .with_db(|db| {
                // Before the release, while this session still holds the lease
                // and the record of what moved under it is still its own.
                let evidence = self.witnessed(db, args.seq);
                let (task, asked) = match question {
                    Some(question) => {
                        let (task, asked) =
                            db.tasks()
                                .release_asking(args.seq, &actor, &args.reason, question)?;
                        (task, Some(asked))
                    }
                    None => (db.tasks().release(args.seq, &actor, &args.reason)?, None),
                };
                // An ordinary release is back in the pool. A question release
                // is deliberately not announced: it is waiting for a human,
                // not another agent.
                let dispatched = asked
                    .is_none()
                    .then(|| self.dispatchable(db, Cause::Released, task.seq))
                    .flatten();
                Ok::<_, Error>((task, evidence, dispatched, asked))
            })
            .map_err(stringify)?;
        self.announce(dispatched.as_slice());
        // The question hook is the announcement's mirror: it fires exactly
        // when dispatch stays quiet, because the one being summoned is the
        // human the task now waits on. After the commit, like every hook, so
        // its own `hird` calls find the question already on the board.
        if let (Some(hook), Some(asked)) = (self.shared.question_herald.as_ref(), asked.as_ref()) {
            hook.announce(&crate::herald::RaisedQuestion {
                seq: task.seq,
                title: task.title.clone(),
                project: task.project.clone(),
                question: asked.question.clone(),
                asked_by: asked.asked_by.clone(),
            });
        }
        json(&ReleaseResult {
            finish: FinishResult::new(
                task.seq,
                task.status,
                args.reason.trim().to_string(),
                evidence,
                // Releasing is not finishing, so nothing is filed to review.
                None,
                &[],
            ),
            awaiting_answer: asked.map(|q| q.question),
        })
    }

    /// Record progress and renew your lease. Only the holder may call this.
    /// Optionally record where the work lives: `branch`, `worktree`, `pr_url`,
    /// and the tokens spent since your last report: `input_tokens`,
    /// `output_tokens`.
    #[tool(name = "task_update")]
    async fn task_update(
        &self,
        Parameters(args): Parameters<TaskUpdateArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let start = match args
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => false,
            Some(raw) => match raw.parse::<Status>() {
                Ok(Status::InProgress) => true,
                _ => {
                    return Err(format!(
                        "task_update can only set status to \"in_progress\" (got {raw:?}); \
                         use task_complete or task_fail to finish a task"
                    ))
                }
            },
        };
        let actor = self.actor();
        let ttl = self.shared.config.lease_ttl();
        let change = LinkChange {
            branch: args.branch,
            worktree: args.worktree,
            pr_url: args.pr_url,
        };
        let asked_to_link = !change.is_empty();
        let spent = self.usage_report(args.input_tokens, args.output_tokens)?;
        let (task, links, usage, evidence, shifted) = self
            .with_db(|db| {
                let (task, links) = db
                    .tasks()
                    .update_linked(args.seq, &actor, start, &args.note, ttl, &change)?;
                let usage = spent
                    .map(|spent| self.report_usage(db, args.seq, &actor, spent))
                    .transpose()?;
                // The heartbeat is the natural place to look: the agent is
                // between edits, and this is the last chance to tell it a file
                // moved before it writes the next one. The same goes for the
                // ground: readiness was checked at the claim and never again,
                // so this is where a blocker that has stopped being done —
                // sent back, reopened, cancelled — reaches the one agent
                // building on it. Best-effort like every rider: a failure here
                // may not cost the agent the update it actually asked for.
                let shifted = db.deps().shifted(args.seq).unwrap_or_default();
                Ok::<_, Error>((task, links, usage, self.witnessed(db, args.seq), shifted))
            })
            .map_err(stringify)?;

        let ground_shifted: Vec<String> = shifted.iter().map(Shifted::describe).collect();
        // Shifted ground outranks the witness's advice: a contended file costs
        // an edit, a sent-back foundation costs the task.
        let advice = ground_shifted
            .first()
            .cloned()
            .or_else(|| evidence.advice());
        json(&UpdateResult {
            seq: task.seq,
            status: task.status,
            lease_expires_at: task.lease_expires_at.unwrap_or_default(),
            note_recorded: args.note.trim().to_string(),
            // Echoed only when asked for, so a plain check-in reads as before.
            links: links.filter(|_| asked_to_link),
            usage,
            ground_shifted,
            advice,
            witness: evidence,
        })
    }

    /// Finish a task you hold, with a summary of what was done. A review must
    /// also carry a verdict: upheld, or sent_back. Report the tokens spent
    /// since your last report in `input_tokens` and `output_tokens`.
    #[tool(name = "task_complete")]
    async fn task_complete(
        &self,
        Parameters(args): Parameters<TaskCompleteArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let verdict = match args
            .verdict
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(raw) => Some(raw.parse::<Verdict>().map_err(|e| e.to_string())?),
            None => None,
        };
        let actor = self.actor();
        let spent = self.usage_report(args.input_tokens, args.output_tokens)?;
        let (task, evidence, dispatched) = self
            .with_db(|db| {
                // Reported while the task is still held: once it is finished
                // there is no holder left to charge it to.
                if let Some(spent) = spent {
                    self.report_usage(db, args.seq, &actor, spent)?;
                }
                // Last look, taken while the task is still live so its
                // footprint is complete and any contention is still true.
                let evidence = self.witnessed(db, args.seq);
                // If finishing will file a review, resolve the diff of the
                // work now — the sweep above has just brought the record and
                // the kept versions up to date, and the reviewer should be
                // handed the change itself rather than a list of file names.
                let exhibit = self.session.witness.as_ref().and_then(|witness| {
                    let marked = db.tasks().get(args.seq).map(|t| t.review).unwrap_or(false);
                    if !marked {
                        return None;
                    }
                    let shown = crate::exhibit::assemble(db, witness, args.seq).ok()?;
                    let text = crate::exhibit::render(&shown);
                    if text.trim().is_empty() {
                        return None;
                    }
                    Some(crate::exhibit::clipped(
                        &text,
                        crate::exhibit::BRIEF_MAX_BYTES,
                        args.seq,
                    ))
                });
                // And the last word on what this task learned: its facts are
                // statements about the tree it is leaving behind, not the one
                // it found halfway through its own edits.
                footing::settle(db, self.footing(), args.seq);
                let task = db
                    .tasks()
                    .gated(self.session.gate.as_deref())
                    .escalating_after(self.shared.config.max_attempts)
                    .complete_showing(
                        args.seq,
                        &actor,
                        &args.result,
                        verdict,
                        exhibit.as_deref(),
                    )?;
                let dispatched = self.dispatched(db, &task);
                Ok::<_, Error>((task, evidence, dispatched))
            })
            .map_err(stringify)?;
        self.announce(&dispatched);
        json(&FinishResult::new(
            task.task.seq,
            task.task.status,
            task.task.result.unwrap_or_default(),
            evidence,
            task.review,
            &task.verdicts,
        ))
    }

    /// Give up on a task you hold, saying why. The human can reopen it later.
    /// Report the tokens spent since your last report in `input_tokens` and
    /// `output_tokens`.
    #[tool(name = "task_fail")]
    async fn task_fail(
        &self,
        Parameters(args): Parameters<TaskFailArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let actor = self.actor();
        let spent = self.usage_report(args.input_tokens, args.output_tokens)?;
        let (task, evidence) = self
            .with_db(|db| {
                if let Some(spent) = spent {
                    self.report_usage(db, args.seq, &actor, spent)?;
                }
                let evidence = self.witnessed(db, args.seq);
                footing::settle(db, self.footing(), args.seq);
                let task = db
                    .tasks()
                    .gated(self.session.gate.as_deref())
                    .escalating_after(self.shared.config.max_attempts)
                    .fail(args.seq, &actor, &args.reason)?;
                Ok::<_, Error>((task, evidence))
            })
            .map_err(stringify)?;
        json(&FinishResult::new(
            task.task.seq,
            task.task.status,
            task.task.result.unwrap_or_default(),
            evidence,
            task.review,
            &task.verdicts,
        ))
    }

    /// See how far each group of tasks has got — a release, the features in
    /// it. Each group is rolled up from every task under it: progress, who is
    /// working on what, what is ready, and what needs a human.
    #[tool(name = "group_list")]
    async fn group_list(
        &self,
        Parameters(args): Parameters<GroupListArgs>,
    ) -> Result<String, String> {
        self.sweep_announcing();
        let clearance = self.shared.config.clearance();
        let path = args
            .path
            .as_deref()
            .map(crate::repo::normalize_group_path)
            .transpose()
            .map_err(stringify)?;
        let groups = self
            .with_db(|db| {
                if let Some(p) = &path {
                    db.groups().require(&self.session.project, p)?;
                }
                crate::rollup::rollups(db, &self.session.project, clearance)
            })
            .map_err(stringify)?;
        let groups = crate::rollup::select(groups, path.as_deref(), args.depth);
        json(&GroupListResult {
            project: &self.session.project,
            count: groups.len(),
            groups,
        })
    }

    /// Create a group to track a release or a feature, e.g. "v1.2" or
    /// "v1.2/serde". A group is a label for tracking, not work: nobody claims
    /// it. Put tasks in it with `group_put`.
    #[tool(name = "group_add")]
    async fn group_add(
        &self,
        Parameters(args): Parameters<GroupAddArgs>,
    ) -> Result<String, String> {
        let actor = self.actor();
        let group = self
            .with_db(|db| {
                db.groups().add(
                    &self.session.project,
                    &args.path,
                    args.title.as_deref().unwrap_or(""),
                    args.body.as_deref().unwrap_or(""),
                    &actor,
                    args.parents.unwrap_or(false),
                )
            })
            .map_err(stringify)?;
        json(&group)
    }

    /// Put tasks into a group, moving any that were in another. All of them
    /// move, or none do.
    #[tool(name = "group_put")]
    async fn group_put(
        &self,
        Parameters(args): Parameters<GroupPutArgs>,
    ) -> Result<String, String> {
        if args.seqs.is_empty() {
            return Err("name at least one task in `seqs`".to_string());
        }
        let actor = self.actor();
        let placed = self
            .with_db(|db| {
                db.groups()
                    .put(&self.session.project, &args.path, &args.seqs, &actor)
            })
            .map_err(stringify)?;
        let group = crate::repo::normalize_group_path(&args.path).map_err(stringify)?;
        json(&GroupPutResult {
            group,
            placed: placed
                .into_iter()
                .map(|(seq, placement)| match placement {
                    Placement::Joined => PlacedRow {
                        seq,
                        placement: "joined",
                        from: None,
                    },
                    Placement::Moved { from } => PlacedRow {
                        seq,
                        placement: "moved",
                        from: Some(from),
                    },
                    Placement::Already => PlacedRow {
                        seq,
                        placement: "already",
                        from: None,
                    },
                })
                .collect(),
        })
    }

    /// Take tasks out of whatever group they are in.
    #[tool(name = "group_take")]
    async fn group_take(
        &self,
        Parameters(args): Parameters<GroupTakeArgs>,
    ) -> Result<String, String> {
        if args.seqs.is_empty() {
            return Err("name at least one task in `seqs`".to_string());
        }
        let actor = self.actor();
        let left = self
            .with_db(|db| db.groups().take(&args.seqs, &actor))
            .map_err(stringify)?;
        let not_grouped = args
            .seqs
            .iter()
            .copied()
            .filter(|seq| !left.iter().any(|(s, _)| s == seq))
            .collect();
        json(&GroupTakeResult {
            left: left
                .into_iter()
                .map(|(seq, from)| PlacedRow {
                    seq,
                    placement: "left",
                    from: Some(from),
                })
                .collect(),
            not_grouped,
        })
    }

    /// Move or rename a group, taking every group and task under it along —
    /// e.g. slip "v1.2/serde" to "v1.3/serde".
    #[tool(name = "group_move")]
    async fn group_move(
        &self,
        Parameters(args): Parameters<GroupMoveArgs>,
    ) -> Result<String, String> {
        let actor = self.actor();
        let group = self
            .with_db(|db| {
                db.groups().move_to(
                    &self.session.project,
                    &args.from,
                    &args.to,
                    &actor,
                    args.parents.unwrap_or(false),
                )
            })
            .map_err(stringify)?;
        json(&group)
    }

    /// Remove an empty group. A group that still holds tasks or groups is
    /// refused: take or move them out first.
    #[tool(name = "group_remove")]
    async fn group_remove(
        &self,
        Parameters(args): Parameters<GroupPathArgs>,
    ) -> Result<String, String> {
        self.with_db(|db| db.groups().remove(&self.session.project, &args.path))
            .map_err(stringify)?;
        let removed = crate::repo::normalize_group_path(&args.path).map_err(stringify)?;
        json(&serde_json::json!({ "removed": removed }))
    }

    /// Record one durable fact so other agents and sessions can find it later.
    #[tool(name = "mem_store")]
    async fn mem_store(
        &self,
        Parameters(args): Parameters<MemStoreArgs>,
    ) -> Result<String, String> {
        let actor = self.actor();
        let (recorded, anchored, corroboration) = self
            .with_db(|db| {
                let recorded = db.memory().record(NewAssertion {
                    project: &self.session.project,
                    content: &args.content,
                    tags: args.tags.as_deref().unwrap_or(""),
                    actor: &actor,
                    task_seq: args.task_seq,
                })?;
                // Anchoring runs on both paths, and that is the whole
                // re-grounding loop: an agent that rediscovers a fact says it
                // again, and saying it again is what re-takes its footing
                // against the code as it stands today.
                let ground = footing::ground(db, args.task_seq, args.paths.as_deref());
                let anchored =
                    footing::anchor(db, self.footing(), &recorded.assertion().id, &ground)
                        .unwrap_or_default();
                let corroboration = footing::corroboration(db, recorded.assertion());
                Ok::<_, Error>((recorded, anchored, corroboration))
            })
            .map_err(stringify)?;

        let affirmed = recorded.was_affirmed();
        let assertion = recorded.into_assertion();
        let tags = assertion
            .tag_list()
            .into_iter()
            .map(str::to_string)
            .collect();
        json(&MemStoreResult {
            id: assertion.id,
            project: assertion.project,
            tags,
            content: assertion.content,
            actor: assertion.actor,
            task_seq: args.task_seq,
            created_at: assertion.created_at,
            affirmed,
            anchored_to: anchored.into_iter().map(|a| a.path).collect(),
            corroboration,
        })
    }

    /// Search recorded facts before working something out from scratch.
    #[tool(name = "mem_search")]
    async fn mem_search(
        &self,
        Parameters(args): Parameters<MemSearchArgs>,
    ) -> Result<String, String> {
        let scope = self.scope(args.all_projects);
        let show_project = scope.is_all();
        let query = MemoryQuery::new(&args.query, scope.clone())
            .limit(args.limit.unwrap_or(20).clamp(1, 200))
            .include_superseded(args.include_superseded.unwrap_or(false));

        let (hits, standings) = self
            .with_db(|db| {
                let hits = db.memory().search(&query)?;
                let ids: Vec<String> = hits.iter().map(|a| a.id.clone()).collect();
                let standings = footing::standings(db, self.footing(), &self.session.project, &ids);
                Ok::<_, Error>((hits, standings))
            })
            .map_err(stringify)?;

        json(&MemSearchResult {
            query: &args.query,
            project: &self.session.project,
            all_projects: scope.is_all(),
            count: hits.len(),
            assertions: hits
                .into_iter()
                .map(|a| {
                    let standing = standings.get(&a.id).cloned();
                    AssertionRow::new(a, show_project, standing.as_ref())
                })
                .collect(),
        })
    }
}

#[tool_handler]
impl ServerHandler for HirdMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("hird", env!("CARGO_PKG_VERSION"))
                    .with_title("hird work queue & memory"),
            )
            .with_instructions(self.instructions())
    }

    /// Every call is a chance to learn who is calling.
    ///
    /// Written out rather than left to `#[tool_handler]` for one reason: under
    /// the 2026-07-28 lifecycle there is no `initialize`, so this is where a
    /// client's name for itself arrives. It is offered to the identity, which
    /// keeps it only if the environment left the harness unnamed. Nothing here
    /// can fail the call — a session whose client will not say who it is works
    /// exactly as it did before, filed as `unknown`.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Some(client) = context.client_info() {
            self.session.agent.name_from_client(&client.name);
        }
        Self::tool_router()
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    /// List tools with the cache hints required by MCP 2026-07-28.
    ///
    /// Tool definitions are fixed for the lifetime of this binary, but the
    /// answer is private to this hird process and cheap to rebuild. A zero TTL
    /// also keeps legacy and modern clients from retaining stale definitions
    /// across an upgrade.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(
            ListToolsResult::with_all_items(Self::tool_router().list_all())
                .with_ttl_ms(0)
                .with_cache_scope(CacheScope::Private),
        )
    }

    /// What `server/discover` answers, for clients that never call `initialize`.
    ///
    /// The default answer is right and this states why, so that a later SDK
    /// default cannot quietly change it: these instructions name this project
    /// and are shaped by this machine's configuration, so they are nobody
    /// else's to reuse. Private, and stale the moment they are read.
    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private))
    }
}

/// A claimable task as the herald will tell it.
fn announcement(cause: Cause, claimable: Claimable) -> Announcement {
    Announcement {
        cause,
        seq: claimable.seq,
        title: claimable.title,
        project: claimable.project,
        recused: claimable.recused,
        requirements: claimable.requirements,
    }
}

/// Render a payload as compact JSON.
fn json<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("failed to encode result: {e}"))
}

/// Repository errors are already written as sentences for the model.
fn stringify(err: Error) -> String {
    err.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const PROJECT: &str = "/tmp/project";

    fn server() -> HirdMcp {
        HirdMcp::new(
            Db::open_in_memory().unwrap(),
            AgentId::new("claude-code", "af31"),
            PROJECT.to_string(),
            Config::default(),
        )
    }

    fn capable_server(capabilities: &[&str]) -> HirdMcp {
        HirdMcp::with_capabilities(
            Db::open_in_memory().unwrap(),
            AgentId::new("codex", "fit1"),
            PROJECT.to_string(),
            Config::default(),
            capabilities.iter().map(|c| c.to_string()).collect(),
        )
        .unwrap()
    }

    /// A claim with no declared file scope, which is most of these tests.
    fn just(seq: i64) -> TaskClaimArgs {
        TaskClaimArgs { seq, paths: None }
    }

    fn parse(raw: Result<String, String>) -> Value {
        serde_json::from_str(&raw.expect("tool call succeeded")).unwrap()
    }

    fn seed(server: &HirdMcp, title: &str, body: &str) -> i64 {
        server
            .with_db(|db| db.tasks().create(PROJECT, title, body, 0, "cli"))
            .unwrap()
            .seq
    }

    /// Refuses every claim, so a test can see the core tools obey a gate.
    struct Closed;

    impl crate::gate::Gate for Closed {
        fn may_claim(&self, _: &rusqlite::Connection, _: &Task, _: &str) -> Result<(), String> {
            Err("this connection only reviews".into())
        }
    }

    fn gated_server() -> HirdMcp {
        let config = Config::default();
        let session = Session::new(
            AgentId::new("codex", "g1"),
            PROJECT.to_string(),
            Vec::new(),
            &config,
        )
        .unwrap()
        .with_role("reviewer")
        .with_gate(Arc::new(Closed));
        HirdMcp::connect(
            Arc::new(Shared::new(Db::open_in_memory().unwrap(), config)),
            session,
        )
    }

    #[tokio::test]
    async fn the_existing_tools_obey_the_gate_a_session_carries() {
        let s = gated_server();
        let seq = seed(&s, "write the parser", "");
        let err = s.task_claim(Parameters(just(seq))).await.unwrap_err();
        assert!(err.contains("this connection only reviews"), "{err}");

        let out = parse(
            s.task_next(Parameters(TaskNextArgs {
                all_projects: None,
                avoid_conflicts: None,
            }))
            .await,
        );
        assert!(out["claimed"].is_null(), "{out}");
        assert_eq!(out["gated"][0]["seq"], seq);
        assert!(
            out["idle"].as_str().unwrap().contains("may not take"),
            "{out}"
        );

        // The role it declared is stamped on what it does.
        s.with_db(|db| db.tasks().create(PROJECT, "x", "", 0, &s.actor()))
            .unwrap();
        let trail = s.with_db(|db| db.audit().for_task(2)).unwrap();
        assert_eq!(trail[0].role, "reviewer");
    }

    /// Holds every task whose title starts with "held", whoever asks.
    struct Holding;

    impl crate::gate::Gate for Holding {
        fn holds(&self, _: &rusqlite::Connection, task: &Task) -> Option<String> {
            task.title
                .starts_with("held")
                .then(|| "it waits on something the queue cannot see".into())
        }
    }

    /// The herald consults the session's gate before it summons anyone: a
    /// task every connection would be refused is not announced, while one the
    /// same finish released and the gate lets go is.
    #[tokio::test]
    async fn the_herald_stays_quiet_about_work_the_gate_holds() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("herald.log");
        let config = Config {
            dispatch_hook: format!("echo \"$HIRD_EVENT $HIRD_TASK\" >> {}", log.display()),
            ..Config::default()
        };
        let session = Session::new(
            AgentId::new("claude-code", "h1"),
            PROJECT.to_string(),
            Vec::new(),
            &config,
        )
        .unwrap()
        .with_gate(Arc::new(Holding));
        let s = HirdMcp::connect(
            Arc::new(Shared::new(Db::open_in_memory().unwrap(), config)),
            session,
        );
        let dep = seed(&s, "lay the ground", "");
        let held = seed(&s, "held on the ground", "");
        let free = seed(&s, "free on the ground", "");
        s.with_db(|db| {
            db.deps().add(held, dep, "cli").unwrap();
            db.deps().add(free, dep, "cli").unwrap();
        });
        s.task_claim(Parameters(just(dep))).await.unwrap();
        s.task_complete(Parameters(TaskCompleteArgs {
            seq: dep,
            result: "laid".into(),
            verdict: None,
            ..Default::default()
        }))
        .await
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let contents = loop {
            let contents = std::fs::read_to_string(&log).unwrap_or_default();
            if contents.contains(&format!("unblocked {free}")) {
                break contents;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the hook never heard the release; log so far:\n{contents}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // Hooks run detached and in no promised order: give a stray
        // announcement of the held task time to land before saying it never
        // did.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let contents = std::fs::read_to_string(&log).unwrap_or(contents);
        assert!(!contents.contains(&format!(" {held}")), "{contents}");
        s.with_db(|db| {
            let reason = db.tasks().held_by(held, &Holding).unwrap().unwrap();
            assert!(reason.contains("cannot see"), "{reason}");
            assert!(db.tasks().held_by(free, &Holding).unwrap().is_none());
        });
    }

    #[tokio::test]
    async fn a_claim_hands_over_every_rejected_attempt_and_says_to_read_them() {
        let s = server();
        let seq = seed(&s, "write the parser", "");
        s.with_db(|db| {
            let ttl = std::time::Duration::from_secs(900);
            db.tasks().set_review(seq, true, "cli").unwrap();
            db.scopes()
                .declare(
                    seq,
                    &["src/p.rs".into()],
                    "cli",
                    crate::repo::OnConflict::Report,
                )
                .unwrap();
            db.tasks().claim(seq, "codex:b", ttl).unwrap();
            let review = db.tasks().complete(seq, "codex:b", "built").unwrap();
            let review = review.review.unwrap();
            db.tasks().claim(review, "copilot:r", ttl).unwrap();
            db.tasks()
                .complete_with(
                    review,
                    "copilot:r",
                    "the lexer drops tabs",
                    Some(Verdict::SentBack),
                )
                .unwrap();
        });
        let out = parse(s.task_claim(Parameters(just(seq))).await);
        assert_eq!(out["attempts"][0]["outcome"], "sent_back");
        assert_eq!(out["attempts"][0]["output"], "the lexer drops tabs");
        assert!(
            out["reminder"]
                .as_str()
                .unwrap()
                .contains("read `attempts`"),
            "{out}"
        );
        // A first claim carries no attempts field at all.
        let fresh = seed(&s, "another", "");
        let out = parse(s.task_claim(Parameters(just(fresh))).await);
        assert!(out.get("attempts").is_none(), "{out}");
    }

    #[tokio::test]
    async fn tags_ride_along_on_task_readings_and_narrow_the_list() {
        let s = server();
        let login = seed(&s, "Harden the login", "");
        let cache = seed(&s, "Cache the index", "");
        seed(&s, "Untagged chore", "");
        s.with_db(|db| {
            db.tags()
                .set(login, &["security".into(), "auth".into()], "cli")?;
            db.tags().set(cache, &["perf".into()], "cli")
        })
        .unwrap();

        let listed = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: Some(vec!["Security".into()]),
            }))
            .await,
        );
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["tasks"][0]["seq"], login);
        assert_eq!(
            listed["tasks"][0]["tags"],
            serde_json::json!(["auth", "security"])
        );

        let everything = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );
        let untagged = everything["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["title"] == "Untagged chore")
            .unwrap();
        assert!(untagged.get("tags").is_none(), "{untagged}");

        let searched = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: Some(vec!["*ec*".into()]),
            }))
            .await,
        );
        assert_eq!(searched["count"], 1, "{searched}");
        assert_eq!(searched["tasks"][0]["seq"], login);

        let got = parse(s.task_get(Parameters(SeqArgs { seq: cache })).await);
        assert_eq!(got["tags"], serde_json::json!(["perf"]));
        let claimed = parse(
            s.task_claim(Parameters(TaskClaimArgs {
                seq: login,
                paths: None,
            }))
            .await,
        );
        assert_eq!(claimed["tags"], serde_json::json!(["auth", "security"]));

        let refused = s
            .task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: Some(vec!["two words".into()]),
            }))
            .await
            .unwrap_err();
        assert!(refused.contains("tag \"two words\""), "{refused}");
    }

    #[tokio::test]
    async fn an_agent_can_build_a_release_and_track_it() {
        let s = server();
        let schema = seed(&s, "Design the schema", "");
        let loader = seed(&s, "Port the loader", "");
        s.with_db(|db| db.deps().add(loader, schema, "cli"))
            .unwrap();

        let added = parse(
            s.group_add(Parameters(GroupAddArgs {
                path: "v1.2/serde".into(),
                title: Some("Port config to serde".into()),
                body: None,
                parents: Some(true),
            }))
            .await,
        );
        assert_eq!(added["path"], "v1.2/serde");
        assert!(added.get("id").is_none(), "ids stay internal");

        let put = parse(
            s.group_put(Parameters(GroupPutArgs {
                path: "v1.2/serde".into(),
                seqs: vec![schema, loader],
            }))
            .await,
        );
        assert_eq!(put["placed"][0]["placement"], "joined");

        // The group rides along on every task reading.
        let listed = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: Some("v1.2".into()),
                tags: None,
            }))
            .await,
        );
        assert_eq!(listed["count"], 2);
        assert_eq!(listed["tasks"][0]["group"], "v1.2/serde");
        let got = parse(s.task_get(Parameters(SeqArgs { seq: loader })).await);
        assert_eq!(got["group"], "v1.2/serde");
        let claimed = parse(
            s.task_claim(Parameters(TaskClaimArgs {
                seq: schema,
                paths: None,
            }))
            .await,
        );
        assert_eq!(claimed["group"], "v1.2/serde");

        let rolled = parse(
            s.group_list(Parameters(GroupListArgs {
                path: None,
                depth: None,
            }))
            .await,
        );
        assert_eq!(rolled["count"], 2);
        let release = &rolled["groups"][0];
        assert_eq!(release["path"], "v1.2");
        assert_eq!(release["state"], "active");
        assert_eq!(release["total"], 2);
        assert_eq!(release["waves_to_go"], 2);
        assert_eq!(release["active"][0]["seq"], schema);

        let moved = parse(
            s.group_move(Parameters(GroupMoveArgs {
                from: "v1.2/serde".into(),
                to: "v1.3/serde".into(),
                parents: Some(true),
            }))
            .await,
        );
        assert_eq!(moved["path"], "v1.3/serde");

        let loose = seed(&s, "Unrelated", "");
        let taken = parse(
            s.group_take(Parameters(GroupTakeArgs {
                seqs: vec![loader, loose],
            }))
            .await,
        );
        assert_eq!(taken["left"][0]["seq"], loader);
        assert_eq!(taken["left"][0]["from"], "v1.3/serde");
        assert_eq!(taken["not_grouped"], serde_json::json!([loose]));
    }

    #[tokio::test]
    async fn group_refusals_come_back_as_sentences() {
        let s = server();
        let seq = seed(&s, "t", "");
        let err = s
            .group_put(Parameters(GroupPutArgs {
                path: "v9".into(),
                seqs: vec![seq],
            }))
            .await
            .unwrap_err();
        assert!(err.contains("no group v9"), "{err}");
        let err = s
            .task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: Some(true),
                group: Some("v1".into()),
                tags: None,
            }))
            .await
            .unwrap_err();
        assert!(err.contains("do not combine"), "{err}");
        s.group_add(Parameters(GroupAddArgs {
            path: "v1".into(),
            title: None,
            body: None,
            parents: None,
        }))
        .await
        .unwrap();
        s.group_put(Parameters(GroupPutArgs {
            path: "v1".into(),
            seqs: vec![seq],
        }))
        .await
        .unwrap();
        let err = s
            .group_remove(Parameters(GroupPathArgs { path: "v1".into() }))
            .await
            .unwrap_err();
        assert!(err.contains("not empty"), "{err}");
    }

    #[tokio::test]
    async fn task_list_reports_scope_and_rows() {
        let s = server();
        seed(&s, "write the parser", "full instructions here");

        let out = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );

        assert_eq!(out["project"], PROJECT);
        assert_eq!(out["all_projects"], false);
        assert_eq!(out["count"], 1);
        assert_eq!(out["tasks"][0]["seq"], 1);
        assert_eq!(out["tasks"][0]["status"], "open");
        // Absent fields are omitted rather than serialized as null.
        assert!(out["tasks"][0].get("holder").is_none());
        assert!(out["tasks"][0].get("project").is_none());
    }

    #[tokio::test]
    async fn task_list_rejects_an_unknown_status_with_the_valid_set() {
        let s = server();
        let err = s
            .task_list(Parameters(TaskListArgs {
                status: Some("blocked".into()),
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await
            .unwrap_err();
        assert!(err.contains("unknown status"), "{err}");
        assert!(err.contains("in_progress"), "{err}");
    }

    #[tokio::test]
    async fn task_list_can_widen_to_every_project() {
        let s = server();
        seed(&s, "here", "");
        s.with_db(|db| db.tasks().create("/elsewhere", "there", "", 0, "cli"))
            .unwrap();

        let scoped = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );
        assert_eq!(scoped["count"], 1);

        let wide = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: Some(true),
                group: None,
                tags: None,
            }))
            .await,
        );
        assert_eq!(wide["count"], 2);
        // Cross-project listings say which project each task belongs to.
        assert!(wide["tasks"][0]["project"].is_string());
    }

    #[tokio::test]
    async fn task_get_returns_the_body_and_history() {
        let s = server();
        let seq = seed(&s, "write the parser", "start with the lexer");

        let out = parse(s.task_get(Parameters(SeqArgs { seq })).await);
        assert_eq!(out["body"], "start with the lexer");
        assert_eq!(out["events"][0]["kind"], "created");
        assert_eq!(out["events"][0]["actor"], "cli");
    }

    #[tokio::test]
    async fn task_get_on_a_missing_task_is_a_plain_sentence() {
        let s = server();
        assert_eq!(
            s.task_get(Parameters(SeqArgs { seq: 99 }))
                .await
                .unwrap_err(),
            "task 99 not found"
        );
    }

    #[tokio::test]
    async fn claiming_returns_the_body_and_the_heartbeat_reminder() {
        let s = server();
        let seq = seed(&s, "write the parser", "start with the lexer");

        let out = parse(s.task_claim(Parameters(just(seq))).await);
        assert_eq!(out["claimed"], seq);
        assert_eq!(out["holder"], "claude-code:af31");
        assert_eq!(out["body"], "start with the lexer");
        assert!(out["lease_expires_at"].as_str().unwrap().ends_with('Z'));
        assert!(out["reminder"].as_str().unwrap().contains("task_update"));
    }

    #[tokio::test]
    async fn a_losing_claim_names_the_holder_and_the_deadline() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.with_db(|db| {
            db.tasks()
                .claim(seq, "codex:9f2c", Config::default().lease_ttl())
        })
        .unwrap();

        let err = s.task_claim(Parameters(just(seq))).await.unwrap_err();
        assert!(
            err.starts_with("task 1 is claimed by codex:9f2c until "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn update_starts_work_and_renews_the_lease() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.task_claim(Parameters(just(seq))).await.unwrap();

        let out = parse(
            s.task_update(Parameters(TaskUpdateArgs {
                seq,
                note: "  read the lexer  ".into(),
                status: Some("in_progress".into()),
                ..Default::default()
            }))
            .await,
        );
        assert_eq!(out["status"], "in_progress");
        assert_eq!(out["note_recorded"], "read the lexer");
        assert!(out["lease_expires_at"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn update_refuses_to_be_used_as_a_finishing_move() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.task_claim(Parameters(just(seq))).await.unwrap();

        let err = s
            .task_update(Parameters(TaskUpdateArgs {
                seq,
                note: "n".into(),
                status: Some("done".into()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.contains("task_complete or task_fail"), "{err}");
    }

    #[tokio::test]
    async fn only_the_holder_can_update_or_finish() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.with_db(|db| {
            db.tasks()
                .claim(seq, "codex:9f2c", Config::default().lease_ttl())
        })
        .unwrap();

        for err in [
            s.task_update(Parameters(TaskUpdateArgs {
                seq,
                note: "n".into(),
                status: None,
                ..Default::default()
            }))
            .await
            .unwrap_err(),
            s.task_complete(Parameters(TaskCompleteArgs {
                seq,
                result: "r".into(),
                verdict: None,
                ..Default::default()
            }))
            .await
            .unwrap_err(),
            s.task_fail(Parameters(TaskFailArgs {
                seq,
                reason: "r".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err(),
        ] {
            assert!(err.contains("held by codex:9f2c"), "{err}");
        }
    }

    #[tokio::test]
    async fn completing_and_failing_report_the_final_state() {
        let s = server();
        let done = seed(&s, "a", "");
        s.task_claim(Parameters(just(done))).await.unwrap();
        let out = parse(
            s.task_complete(Parameters(TaskCompleteArgs {
                seq: done,
                result: "merged".into(),
                verdict: None,
                ..Default::default()
            }))
            .await,
        );
        assert_eq!(out["status"], "done");
        assert_eq!(out["result"], "merged");

        let bad = seed(&s, "b", "");
        s.task_claim(Parameters(just(bad))).await.unwrap();
        let out = parse(
            s.task_fail(Parameters(TaskFailArgs {
                seq: bad,
                reason: "no credentials".into(),
                ..Default::default()
            }))
            .await,
        );
        assert_eq!(out["status"], "failed");
        assert_eq!(out["result"], "no credentials");
    }

    /// Work another harness finished and this one reviews: the completion is
    /// refused until it carries a verdict, and `sent_back` puts the work back
    /// on the board carrying the findings.
    async fn reviewed_work(s: &HirdMcp) -> (i64, i64) {
        let seq = seed(s, "port the loader", "keep the precedence");
        let review = s
            .with_db(|db| {
                db.tasks().set_review(seq, true, "cli")?;
                db.scopes().declare(
                    seq,
                    &["src/loader.rs".to_string()],
                    "cli",
                    crate::repo::OnConflict::Report,
                )?;
                db.tasks()
                    .claim(seq, "codex:9f2c", Config::default().lease_ttl())?;
                db.tasks().complete(seq, "codex:9f2c", "ported")
            })
            .unwrap()
            .review
            .expect("a review was filed");
        s.task_claim(Parameters(just(review))).await.unwrap();
        (seq, review)
    }

    #[tokio::test]
    async fn a_review_must_end_in_a_verdict_and_sent_back_reopens_the_work() {
        let s = server();
        let (seq, review) = reviewed_work(&s).await;

        let err = s
            .task_complete(Parameters(TaskCompleteArgs {
                seq: review,
                result: "the empty case is missed".into(),
                verdict: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.contains("upheld"), "{err}");
        assert!(err.contains("sent_back"), "{err}");

        let out = parse(
            s.task_complete(Parameters(TaskCompleteArgs {
                seq: review,
                result: "the empty case is missed; handle it in parse()".into(),
                verdict: Some("sent_back".into()),
                ..Default::default()
            }))
            .await,
        );
        assert_eq!(out["status"], "done");
        assert!(
            out["verdicts"][0].as_str().unwrap().contains("sent back"),
            "{out}"
        );
        assert!(
            out["advice"].as_str().unwrap().contains("findings"),
            "{out}"
        );

        let detail = parse(s.task_get(Parameters(SeqArgs { seq })).await);
        assert_eq!(detail["status"], "open");
        assert!(
            detail["body"].as_str().unwrap().contains("empty case"),
            "the findings travel in the brief: {detail}"
        );
        assert!(
            detail["verdict"]
                .as_str()
                .unwrap()
                .contains("sent back by claude-code"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn a_claim_arrives_knowing_what_it_builds_on() {
        let s = server();
        let schema = seed(&s, "design the schema", "");
        let api = seed(&s, "port the api", "");
        s.with_db(|db| {
            db.deps().add(api, schema, "cli")?;
            db.tasks()
                .claim(schema, "codex:9f2c", Config::default().lease_ttl())?;
            db.tasks()
                .complete(schema, "codex:9f2c", "the schema lives in db.rs")
        })
        .unwrap();

        let out = parse(s.task_claim(Parameters(just(api))).await);
        assert_eq!(out["built_on"][0]["seq"], schema);
        assert_eq!(out["built_on"][0]["result"], "the schema lives in db.rs");
        assert_eq!(out["built_on"][0]["standing"], "done");
        // Nothing provisional, so the reminder spends no words on it.
        assert!(
            !out["reminder"].as_str().unwrap().contains("under review"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn provisional_ground_is_flagged_on_the_claim_and_shifts_at_the_check_in() {
        let s = server();
        let (work, review) = reviewed_work(&s).await;
        let dependent = seed(&s, "use the loader", "");
        s.with_db(|db| db.deps().add(dependent, work, "cli"))
            .unwrap();

        // Claimed while the review is open: the handover says the ground is
        // provisional, and the reminder says what that means.
        let out = parse(s.task_claim(Parameters(just(dependent))).await);
        let standing = out["built_on"][0]["standing"].as_str().unwrap();
        assert!(
            standing.contains(&format!("under review {review}")),
            "{out}"
        );
        assert!(standing.contains("provisional"), "{out}");
        assert!(
            out["reminder"]
                .as_str()
                .unwrap()
                .contains("still under review"),
            "{out}"
        );

        // The verdict takes the ground away; the next heartbeat says so.
        parse(
            s.task_complete(Parameters(TaskCompleteArgs {
                seq: review,
                result: "the empty case is missed".into(),
                verdict: Some("sent_back".into()),
                ..Default::default()
            }))
            .await,
        );
        let out = parse(
            s.task_update(Parameters(TaskUpdateArgs {
                seq: dependent,
                note: "wiring the loader in".into(),
                status: None,
                ..Default::default()
            }))
            .await,
        );
        let shifted = out["ground_shifted"][0].as_str().unwrap();
        assert!(
            shifted.contains(&format!("sent back by review {review}")),
            "{out}"
        );
        assert_eq!(out["advice"].as_str().unwrap(), shifted, "{out}");
    }

    #[tokio::test]
    async fn holds_keeps_dependents_off_the_board_until_the_verdict() {
        let s = HirdMcp::new(
            Db::open_in_memory().unwrap(),
            AgentId::new("claude-code", "af31"),
            PROJECT.to_string(),
            Config {
                under_review: crate::config::UnderReview::Holds,
                ..Config::default()
            },
        );
        // Work finished by this same harness, so the review that filed itself
        // is recused from us and the dependent is held — the queue has
        // nothing for this session, and has to say why.
        let work = seed(&s, "port the loader", "");
        let dependent = seed(&s, "use the loader", "");
        let review = s
            .with_db(|db| {
                db.deps().add(dependent, work, "cli")?;
                db.tasks().set_review(work, true, "cli")?;
                db.scopes().declare(
                    work,
                    &["src/loader.rs".to_string()],
                    "cli",
                    crate::repo::OnConflict::Report,
                )?;
                db.tasks()
                    .claim(work, "claude-code:9x9x", Config::default().lease_ttl())?;
                db.tasks().complete(work, "claude-code:9x9x", "ported")
            })
            .unwrap()
            .review
            .expect("a review was filed");

        let err = s.task_claim(Parameters(just(dependent))).await.unwrap_err();
        assert!(err.contains(&format!("under review {review}")), "{err}");
        assert!(err.contains("verdict"), "{err}");

        let out = parse(
            s.task_next(Parameters(TaskNextArgs {
                all_projects: None,
                avoid_conflicts: None,
            }))
            .await,
        );
        assert!(out.get("claimed").is_none(), "{out}");
        assert_eq!(out["held"][0]["seq"], dependent);
        assert_eq!(out["held"][0]["review"], review);
        assert!(out["idle"].as_str().unwrap().contains("verdict"), "{out}");
    }

    #[tokio::test]
    async fn an_upheld_verdict_marks_the_work_on_the_board() {
        let s = server();
        let (seq, review) = reviewed_work(&s).await;
        parse(
            s.task_complete(Parameters(TaskCompleteArgs {
                seq: review,
                result: "read it; it holds".into(),
                verdict: Some("upheld".into()),
                ..Default::default()
            }))
            .await,
        );

        let list = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );
        let row = list["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["seq"] == seq)
            .unwrap();
        assert_eq!(row["upheld"], true, "{row}");

        let detail = parse(s.task_get(Parameters(SeqArgs { seq: review })).await);
        assert!(
            detail["verdicts_delivered"][0]
                .as_str()
                .unwrap()
                .contains("upheld"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn a_verdict_on_ordinary_work_is_refused() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.task_claim(Parameters(just(seq))).await.unwrap();
        let err = s
            .task_complete(Parameters(TaskCompleteArgs {
                seq,
                result: "done".into(),
                verdict: Some("upheld".into()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.contains("not a review"), "{err}");
    }

    #[tokio::test]
    async fn mem_store_records_provenance_and_the_task_link() {
        let s = server();
        let seq = seed(&s, "t", "");

        let out = parse(
            s.mem_store(Parameters(MemStoreArgs {
                content: "the lexer lives in src/lex.rs".into(),
                tags: Some(" parser , code ".into()),
                task_seq: Some(seq),
                paths: None,
            }))
            .await,
        );
        assert_eq!(out["actor"], "claude-code:af31");
        assert_eq!(out["project"], PROJECT);
        assert_eq!(out["tags"], serde_json::json!(["parser", "code"]));
        assert_eq!(out["task_seq"], seq);
    }

    #[tokio::test]
    async fn mem_store_rejects_a_link_to_a_task_that_does_not_exist() {
        let s = server();
        let err = s
            .mem_store(Parameters(MemStoreArgs {
                content: "x".into(),
                tags: None,
                task_seq: Some(404),
                paths: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(err, "task 404 not found");
    }

    #[tokio::test]
    async fn mem_search_finds_what_mem_store_wrote() {
        let s = server();
        s.mem_store(Parameters(MemStoreArgs {
            content: "the lexer lives in src/lex.rs".into(),
            tags: None,
            task_seq: None,
            paths: None,
        }))
        .await
        .unwrap();

        let out = parse(
            s.mem_search(Parameters(MemSearchArgs {
                query: "lexer".into(),
                limit: None,
                all_projects: None,
                include_superseded: None,
            }))
            .await,
        );
        assert_eq!(out["count"], 1);
        assert_eq!(
            out["assertions"][0]["content"],
            "the lexer lives in src/lex.rs"
        );
        assert_eq!(out["assertions"][0]["actor"], "claude-code:af31");
    }

    #[tokio::test]
    async fn mem_search_clamps_absurd_limits() {
        let s = server();
        for i in 0..5 {
            s.mem_store(Parameters(MemStoreArgs {
                content: format!("fact {i} about widgets"),
                tags: None,
                task_seq: None,
                paths: None,
            }))
            .await
            .unwrap();
        }
        let out = parse(
            s.mem_search(Parameters(MemSearchArgs {
                query: "widgets".into(),
                limit: Some(0),
                all_projects: None,
                include_superseded: None,
            }))
            .await,
        );
        assert_eq!(out["count"], 1, "limit 0 is clamped to 1, not to nothing");
    }

    /// The autonomous gap the herald must not have: a swarm working entirely
    /// through claim/next/complete never calls `task_list`, so the sweep
    /// those calls already perform has to be the one that announces.
    #[tokio::test]
    async fn an_expiry_noticed_by_task_next_is_announced() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("herald.log");
        let s = HirdMcp::new(
            Db::open_in_memory().unwrap(),
            AgentId::new("claude-code", "af31"),
            PROJECT.to_string(),
            Config {
                dispatch_hook: format!("echo \"$HIRD_EVENT $HIRD_TASK\" >> {}", log.display()),
                ..Config::default()
            },
        );
        let dead = seed(&s, "abandoned", "");
        let other = seed(&s, "other work", "");
        s.with_db(|db| {
            db.tasks()
                .claim(dead, "codex:dead", Config::default().lease_ttl())
                .unwrap();
            db.conn()
                .execute(
                    "UPDATE tasks SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE seq = ?1",
                    [dead],
                )
                .unwrap();
        });

        // The agent asking for work is handed one task; the sweep inside the
        // same call is what noticed the other one coming back.
        let out = parse(
            s.task_next(Parameters(TaskNextArgs {
                all_projects: None,
                avoid_conflicts: None,
            }))
            .await,
        );
        assert!(out["claimed"]["claimed"].is_i64(), "{out}");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let contents = loop {
            let contents = std::fs::read_to_string(&log).unwrap_or_default();
            if contents.contains("lease_expired") {
                break contents;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the hook never heard the expiry; log so far:\n{contents}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // Exactly one of the two open tasks expired; the herald names it and
        // does not announce the one the sweep never touched.
        assert!(
            contents.contains(&format!("lease_expired {dead}")),
            "{contents}"
        );
        assert!(!contents.contains(&format!(" {other}")), "{contents}");
    }

    #[tokio::test]
    async fn task_list_reports_leases_it_released() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.with_db(|db| {
            db.tasks()
                .claim(seq, "codex:dead", Config::default().lease_ttl())
                .unwrap();
            db.conn()
                .execute(
                    "UPDATE tasks SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE seq = ?1",
                    [seq],
                )
                .unwrap();
        });

        let out = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );
        assert_eq!(out["released"], serde_json::json!([seq]));
        assert_eq!(out["tasks"][0]["status"], "open");
    }

    // ------------------------------------------------- dispatch, scope, split

    fn claim_with(seq: i64, paths: &[&str]) -> TaskClaimArgs {
        TaskClaimArgs {
            seq,
            paths: Some(paths.iter().map(|p| p.to_string()).collect()),
        }
    }

    fn next_args() -> TaskNextArgs {
        TaskNextArgs {
            all_projects: None,
            avoid_conflicts: None,
        }
    }

    #[tokio::test]
    async fn next_claims_the_best_available_task_and_reads_like_a_claim() {
        let s = server();
        seed(&s, "low priority", "");
        let important = s
            .with_db(|db| db.tasks().create(PROJECT, "important", "do it", 5, "cli"))
            .unwrap()
            .seq;

        let out = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(out["claimed"]["claimed"], important);
        assert_eq!(out["claimed"]["body"], "do it");
        assert_eq!(out["claimed"]["holder"], "claude-code:af31");
        assert!(out.get("idle").is_none());
    }

    #[tokio::test]
    async fn capability_matching_is_visible_on_named_and_next_claims() {
        let s = capable_server(&["network"]);
        let browser = s
            .with_db(|db| db.tasks().create(PROJECT, "visual QA", "", 5, "cli"))
            .unwrap()
            .seq;
        s.with_db(|db| {
            db.requirements()
                .set(browser, &["browser".into()], "cli")
                .unwrap()
        });
        let ordinary = seed(&s, "write docs", "");

        let listed = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );
        let browser_row = listed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["seq"] == browser)
            .unwrap();
        assert_eq!(browser_row["requires"][0], "browser");
        assert_eq!(browser_row["missing_capabilities"][0], "browser");

        let refused = s.task_claim(Parameters(just(browser))).await.unwrap_err();
        assert!(refused.contains("requires browser"), "{refused}");
        assert!(refused.contains("advertises network"), "{refused}");

        let handed = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(handed["claimed"]["claimed"], ordinary);
        assert_eq!(handed["incompatible"][0]["seq"], browser);
        assert_eq!(handed["incompatible"][0]["missing"][0], "browser");
    }

    #[tokio::test]
    async fn next_explains_an_empty_queue_rather_than_going_quiet() {
        let s = server();
        let out = parse(s.task_next(Parameters(next_args())).await);
        assert!(out.get("claimed").is_none());
        assert_eq!(
            out["idle"],
            "nothing is open in this project; the queue is empty"
        );
    }

    #[tokio::test]
    async fn next_names_the_dependencies_that_left_it_empty_handed() {
        let s = server();
        let gate = seed(&s, "gate", "");
        let waiting = seed(&s, "waiting", "");
        s.with_db(|db| db.deps().add(waiting, gate, "cli")).unwrap();
        // Someone else is already on the only unblocked task.
        s.with_db(|db| {
            db.tasks()
                .claim(gate, "codex:9f2c", Config::default().lease_ttl())
        })
        .unwrap();

        let out = parse(s.task_next(Parameters(next_args())).await);
        assert!(out.get("claimed").is_none());
        assert_eq!(out["blocked"], serde_json::json!([waiting]));
        assert!(
            out["idle"]
                .as_str()
                .unwrap()
                .contains("waiting on unfinished dependencies"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn next_reports_the_files_that_made_it_hold_back() {
        let s = server();
        let held = seed(&s, "held", "");
        let overlapping = seed(&s, "overlapping", "");
        s.with_db(|db| {
            db.scopes().declare(
                held,
                &["src/**".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )?;
            db.scopes().declare(
                overlapping,
                &["src/db.rs".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )?;
            db.tasks()
                .claim(held, "codex:9f2c", Config::default().lease_ttl())
        })
        .unwrap();

        let out = parse(s.task_next(Parameters(next_args())).await);
        assert!(out.get("claimed").is_none());
        assert_eq!(out["deferred"][0]["seq"], overlapping);
        let overlap = out["deferred"][0]["overlaps"][0].as_str().unwrap();
        assert!(overlap.contains("src/db.rs overlaps src/**"), "{overlap}");
        assert!(overlap.contains("codex:9f2c"), "{overlap}");
    }

    #[tokio::test]
    async fn a_blocked_task_cannot_be_claimed_and_the_error_says_what_to_wait_for() {
        let s = server();
        let gate = seed(&s, "write the schema", "");
        let waiting = seed(&s, "write the api", "");
        s.with_db(|db| db.deps().add(waiting, gate, "cli")).unwrap();

        let err = s.task_claim(Parameters(just(waiting))).await.unwrap_err();
        assert!(err.contains("task 2 is blocked by task 1"), "{err}");
        assert!(err.contains("write the schema"), "{err}");
    }

    #[tokio::test]
    async fn claiming_with_paths_records_them_and_warns_about_overlaps() {
        let s = server();
        let held = seed(&s, "held", "");
        let mine = seed(&s, "mine", "");
        s.with_db(|db| {
            db.scopes().declare(
                held,
                &["src/**".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )?;
            db.tasks()
                .claim(held, "codex:9f2c", Config::default().lease_ttl())
        })
        .unwrap();

        let out = parse(
            s.task_claim(Parameters(claim_with(mine, &["src/db.rs"])))
                .await,
        );
        assert_eq!(out["paths"], serde_json::json!(["src/db.rs"]));
        assert!(out["overlaps"][0].as_str().unwrap().contains("codex:9f2c"));
        // The reminder changes shape so the model cannot skim past a collision.
        assert!(out["reminder"]
            .as_str()
            .unwrap()
            .contains("already in some of these files"));
    }

    /// Seed a finished piece of work in `paths` that left a fact behind.
    fn earlier_work(s: &HirdMcp, title: &str, paths: &[&str], learned: &str) -> i64 {
        let seq = seed(s, title, "");
        s.with_db(|db| {
            let owned: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            db.scopes()
                .declare(seq, &owned, "cli", crate::repo::OnConflict::Report)?;
            db.memory().store(NewAssertion {
                project: PROJECT,
                content: learned,
                tags: "",
                actor: "codex:9f2c",
                task_seq: Some(seq),
            })?;
            // Done and gone: recall reaches back through finished work, which
            // is the only kind that has anything to teach.
            db.tasks()
                .claim(seq, "codex:9f2c", Config::default().lease_ttl())?;
            db.tasks().complete(seq, "codex:9f2c", "done")
        })
        .unwrap();
        seq
    }

    /// Claiming with a file scope is enough to be told what the last agent in
    /// those files learned — without anyone calling `mem_search`.
    #[tokio::test]
    async fn a_claim_arrives_with_what_earlier_work_in_those_files_learned() {
        let s = server();
        let earlier = earlier_work(
            &s,
            "Port the config loader",
            &["src/config.rs"],
            "env vars beat the config file",
        );
        let mine = seed(&s, "Audit the loader", "");

        let out = parse(
            s.task_claim(Parameters(claim_with(mine, &["src/*.rs"])))
                .await,
        );
        let recalled = &out["recalled"][0];
        assert_eq!(recalled["content"], "env vars beat the config file");
        assert_eq!(recalled["task_seq"], earlier);
        assert_eq!(recalled["actor"], "codex:9f2c");
        let why = recalled["why"].as_str().unwrap();
        assert!(why.contains(&format!("task {earlier}")), "{why}");
        assert!(why.contains("src/config.rs"), "{why}");
        // And the model is told to read it before anything else.
        assert!(out["reminder"]
            .as_str()
            .unwrap()
            .starts_with("read `recalled` first"));
    }

    #[tokio::test]
    async fn self_dispatch_carries_the_same_recall_as_a_named_claim() {
        let s = server();
        earlier_work(
            &s,
            "Rewrite the renderer",
            &["src/tui/**"],
            "the renderer redraws on every poll",
        );
        let mine = seed(&s, "Speed up the renderer", "");
        s.with_db(|db| {
            db.scopes().declare(
                mine,
                &["src/tui/view.rs".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )
        })
        .unwrap();

        let out = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(out["claimed"]["claimed"], mine);
        assert_eq!(
            out["claimed"]["recalled"][0]["content"],
            "the renderer redraws on every poll"
        );
    }

    /// Recall is a courtesy, not a promise: a task nothing relates to simply
    /// leaves the field out rather than sending an empty list.
    #[tokio::test]
    async fn a_claim_with_nothing_to_recall_says_nothing() {
        let s = server();
        let seq = seed(&s, "Xyzzy", "");
        let out = parse(s.task_claim(Parameters(just(seq))).await);
        assert!(out.get("recalled").is_none(), "{out}");
        assert!(out["reminder"]
            .as_str()
            .unwrap()
            .starts_with("call task_update"));
    }

    #[tokio::test]
    async fn task_get_shows_the_same_recall_without_claiming_anything() {
        let s = server();
        earlier_work(
            &s,
            "Port the config loader",
            &["src/config.rs"],
            "env vars beat the config file",
        );
        let mine = seed(&s, "Audit the loader", "");
        s.with_db(|db| {
            db.scopes().declare(
                mine,
                &["src/config.rs".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )
        })
        .unwrap();

        let out = parse(s.task_get(Parameters(SeqArgs { seq: mine })).await);
        assert_eq!(
            out["recalled"][0]["content"],
            "env vars beat the config file"
        );
        assert_eq!(out["status"], "open");
    }

    #[tokio::test]
    async fn recall_can_be_switched_off_in_the_configuration() {
        let s = HirdMcp::new(
            Db::open_in_memory().unwrap(),
            AgentId::new("claude-code", "af31"),
            PROJECT.to_string(),
            Config {
                recall_limit: 0,
                ..Config::default()
            },
        );
        earlier_work(&s, "Port the loader", &["src/config.rs"], "a fact");
        let mine = seed(&s, "Audit the loader", "");
        let out = parse(
            s.task_claim(Parameters(claim_with(mine, &["src/config.rs"])))
                .await,
        );
        assert!(out.get("recalled").is_none(), "{out}");
    }

    #[tokio::test]
    async fn scope_is_holder_only_and_answers_with_advice() {
        let s = server();
        let seq = seed(&s, "t", "");

        let err = s
            .task_scope(Parameters(TaskScopeArgs {
                seq,
                paths: vec!["src/lib.rs".into()],
            }))
            .await
            .unwrap_err();
        assert!(err.contains("must claim it first"), "{err}");

        s.task_claim(Parameters(just(seq))).await.unwrap();
        let out = parse(
            s.task_scope(Parameters(TaskScopeArgs {
                seq,
                paths: vec!["./src/lib.rs".into(), "tests/".into()],
            }))
            .await,
        );
        assert_eq!(out["paths"], serde_json::json!(["src/lib.rs", "tests/**"]));
        assert!(out.get("overlaps").is_none());
        assert!(out["advice"].as_str().unwrap().contains("go ahead"));
    }

    #[tokio::test]
    async fn splitting_files_the_pieces_and_hands_the_parent_back() {
        let s = server();
        let seq = seed(&s, "port the loader", "big job");
        s.task_claim(Parameters(just(seq))).await.unwrap();

        let out = parse(
            s.task_split(Parameters(TaskSplitArgs {
                seq,
                sequential: None,
                subtasks: vec![
                    SubtaskArgs {
                        title: "extract the parser".into(),
                        body: Some("start with the lexer".into()),
                        priority: None,
                        paths: Some(vec!["src/parse.rs".into()]),
                        requires: None,
                    },
                    SubtaskArgs {
                        title: "port the tests".into(),
                        body: None,
                        priority: Some(3),
                        paths: None,
                        requires: None,
                    },
                ],
            }))
            .await,
        );

        assert_eq!(out["seq"], seq);
        assert_eq!(out["status"], "open", "the parent goes back in the pool");
        assert_eq!(out["subtasks"][0]["title"], "extract the parser");
        assert_eq!(out["subtasks"][1]["seq"], 3);
        assert!(out["subtasks"][0].get("waiting_for").is_none());

        // The parent is now blocked by both pieces, so nobody can take it.
        let err = s.task_claim(Parameters(just(seq))).await.unwrap_err();
        assert!(err.contains("is blocked by task 2"), "{err}");

        // And the pieces are ordinary tasks any agent can be handed.
        let handed = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(handed["claimed"]["claimed"], 3, "priority 3 goes first");
    }

    #[tokio::test]
    async fn a_sequential_split_queues_the_pieces_behind_each_other() {
        let s = server();
        let seq = seed(&s, "migrate", "");
        s.task_claim(Parameters(just(seq))).await.unwrap();

        let out = parse(
            s.task_split(Parameters(TaskSplitArgs {
                seq,
                sequential: Some(true),
                subtasks: vec![
                    SubtaskArgs {
                        title: "write the migration".into(),
                        body: None,
                        priority: None,
                        paths: None,
                        requires: None,
                    },
                    SubtaskArgs {
                        title: "backfill".into(),
                        body: None,
                        priority: None,
                        paths: None,
                        requires: None,
                    },
                ],
            }))
            .await,
        );
        assert_eq!(out["subtasks"][1]["waiting_for"], serde_json::json!([2]));

        // Only the first piece is workable.
        let handed = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(handed["claimed"]["claimed"], 2);
        let nothing = parse(s.task_next(Parameters(next_args())).await);
        assert!(nothing.get("claimed").is_none());
        assert_eq!(nothing["blocked"], serde_json::json!([1, 3]));
    }

    #[tokio::test]
    async fn splitting_is_holder_only_and_needs_at_least_one_piece() {
        let s = server();
        let seq = seed(&s, "t", "");
        let err = s
            .task_split(Parameters(TaskSplitArgs {
                seq,
                sequential: None,
                subtasks: vec![SubtaskArgs {
                    title: "a piece".into(),
                    body: None,
                    priority: None,
                    paths: None,
                    requires: None,
                }],
            }))
            .await
            .unwrap_err();
        assert!(err.contains("must claim it first"), "{err}");

        s.task_claim(Parameters(just(seq))).await.unwrap();
        let err = s
            .task_split(Parameters(TaskSplitArgs {
                seq,
                sequential: None,
                subtasks: vec![],
            }))
            .await
            .unwrap_err();
        assert!(err.contains("at least one subtask"), "{err}");
    }

    #[tokio::test]
    async fn releasing_puts_a_task_back_without_marking_it_failed() {
        let s = server();
        let seq = seed(&s, "t", "");
        s.task_claim(Parameters(just(seq))).await.unwrap();

        let out = parse(
            s.task_release(Parameters(TaskReleaseArgs {
                seq,
                reason: "needs credentials I do not have".into(),
                question: None,
            }))
            .await,
        );
        assert_eq!(out["status"], "open");
        assert_eq!(out["result"], "needs credentials I do not have");

        // Straight back on the ready list, no human intervention needed.
        let handed = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(handed["claimed"]["claimed"], seq);
    }

    #[tokio::test]
    async fn a_question_parks_work_until_its_answer_is_handed_to_the_next_claim() {
        let s = server();
        let seq = seed(&s, "choose compatibility", "implement after the decision");
        s.task_claim(Parameters(just(seq))).await.unwrap();

        let released = parse(
            s.task_release(Parameters(TaskReleaseArgs {
                seq,
                reason: "the implementation point is isolated".into(),
                question: Some("Preserve the legacy config format?".into()),
            }))
            .await,
        );
        assert_eq!(
            released["awaiting_answer"],
            "Preserve the legacy config format?"
        );

        let refused = s.task_claim(Parameters(just(seq))).await.unwrap_err();
        assert!(refused.contains("awaiting an answer"), "{refused}");
        let idle = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(idle["awaiting_answer"][0]["seq"], seq);
        assert!(idle["idle"].as_str().unwrap().contains("human answer"));

        let detail = parse(s.task_get(Parameters(SeqArgs { seq })).await);
        assert_eq!(
            detail["questions"][0]["question"],
            "Preserve the legacy config format?"
        );
        assert!(detail["questions"][0].get("answer").is_none());

        s.with_db(|db| db.questions().answer(seq, "cli", "No; migrate it."))
            .unwrap();
        let claimed = parse(s.task_claim(Parameters(just(seq))).await);
        assert_eq!(claimed["questions"][0]["answer"], "No; migrate it.");
        assert!(claimed["reminder"]
            .as_str()
            .unwrap()
            .contains("`questions`"));
    }

    /// During a recess the queue is standing, not idle — the reply says
    /// which, names no other work, and a claim by number is refused in the
    /// human's own words. Lifting it puts everything back exactly as it was.
    #[tokio::test]
    async fn a_recess_answers_task_next_with_standing_by_not_idle() {
        let s = server();
        let seq = seed(&s, "ready work", "");
        s.with_db(|db| db.recesses().call(PROJECT, "rebasing main", "cli"))
            .unwrap();

        let out = parse(s.task_next(Parameters(next_args())).await);
        assert!(out.get("claimed").is_none());
        let recess = out["recess"].as_str().unwrap();
        assert!(recess.contains("rebasing main"), "{recess}");
        let idle = out["idle"].as_str().unwrap();
        assert!(idle.starts_with("in recess, not idle"), "{idle}");
        assert!(idle.contains("Stand by"), "{idle}");
        assert!(
            out.get("blocked").is_none() && out.get("deferred").is_none(),
            "a recess enumerates nothing: {out}"
        );

        let refused = s.task_claim(Parameters(just(seq))).await.unwrap_err();
        assert!(refused.contains("in recess"), "{refused}");
        assert!(refused.contains("rebasing main"), "{refused}");

        s.with_db(|db| db.recesses().lift(PROJECT)).unwrap();
        let handed = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(handed["claimed"]["claimed"], seq);
    }

    /// A parked question is not the whole story when the task is also waiting
    /// on work. Told only about the question, a human answers it and watches
    /// nothing move — so the task is named in both buckets, and the idle
    /// sentence stops claiming the answer is all that stands in the way.
    #[tokio::test]
    async fn a_task_both_blocked_and_parked_is_reported_as_both() {
        let s = server();
        let groundwork = seed(&s, "land the migration", "");
        let seq = seed(&s, "choose compatibility", "");

        s.task_claim(Parameters(just(seq))).await.unwrap();
        s.task_release(Parameters(TaskReleaseArgs {
            seq,
            reason: "the implementation point is isolated".into(),
            question: Some("Preserve the legacy config format?".into()),
        }))
        .await
        .unwrap();
        // The graph learns what this work waits on only after the holder let
        // go of it — which is the ordinary way both gates end up on one task.
        s.with_db(|db| db.deps().add(seq, groundwork, "cli"))
            .unwrap();
        // And somebody is already on the groundwork, so it is not what the
        // queue would hand out instead.
        s.with_db(|db| {
            db.tasks().claim(
                groundwork,
                "codex:other",
                std::time::Duration::from_secs(900),
            )
        })
        .unwrap();

        let idle = parse(s.task_next(Parameters(next_args())).await);
        assert_eq!(idle["awaiting_answer"][0]["seq"], seq);
        let reason = idle["idle"].as_str().unwrap();
        assert!(reason.contains("awaiting a human answer"), "{reason}");
        assert!(
            !reason.contains("No agent can make progress"),
            "the answer is not the only thing in the way: {reason}"
        );
    }

    #[tokio::test]
    async fn task_get_shows_dependencies_scope_and_overlaps() {
        let s = server();
        let gate = seed(&s, "gate", "");
        let held = seed(&s, "held", "");
        let mine = seed(&s, "mine", "");
        s.with_db(|db| {
            db.deps().add(mine, gate, "cli")?;
            db.scopes().declare(
                held,
                &["src/**".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )?;
            db.scopes().declare(
                mine,
                &["src/db.rs".into()],
                "cli",
                crate::repo::OnConflict::Report,
            )?;
            db.tasks()
                .claim(held, "codex:9f2c", Config::default().lease_ttl())
        })
        .unwrap();

        let out = parse(s.task_get(Parameters(SeqArgs { seq: mine })).await);
        assert_eq!(out["waiting_for"][0]["seq"], gate);
        assert_eq!(out["waiting_for"][0]["status"], "open");
        assert_eq!(out["paths"], serde_json::json!(["src/db.rs"]));
        assert!(out["overlaps"][0].as_str().unwrap().contains("codex:9f2c"));

        let gate_view = parse(s.task_get(Parameters(SeqArgs { seq: gate })).await);
        assert_eq!(gate_view["blocks"], serde_json::json!([mine]));
    }

    #[tokio::test]
    async fn task_list_marks_the_tasks_nobody_can_start_yet() {
        let s = server();
        let gate = seed(&s, "gate", "");
        let waiting = seed(&s, "waiting", "");
        s.with_db(|db| db.deps().add(waiting, gate, "cli")).unwrap();

        let out = parse(
            s.task_list(Parameters(TaskListArgs {
                status: None,
                all_projects: None,
                group: None,
                tags: None,
            }))
            .await,
        );
        let rows = out["tasks"].as_array().unwrap();
        let blocked = rows.iter().find(|r| r["seq"] == waiting).unwrap();
        assert_eq!(blocked["blocked_by"], serde_json::json!([gate]));
        let ready = rows.iter().find(|r| r["seq"] == gate).unwrap();
        assert!(ready.get("blocked_by").is_none());
    }

    #[test]
    fn the_instructions_state_the_queue_rules() {
        let text = server().instructions();
        for expected in [
            "seq",
            "task_claim",
            "BEFORE",
            "task_update",
            "task_complete",
            "mem_store",
            "mem_search",
            "all_projects",
            PROJECT,
        ] {
            assert!(text.contains(expected), "instructions omit {expected:?}");
        }
        // The heartbeat interval must be derived from the configured TTL.
        assert!(text.contains("15 minutes"), "{text}");
        assert!(text.contains("every 7 minutes"), "{text}");
    }

    #[test]
    fn server_info_advertises_tools_and_carries_the_instructions() {
        let s = server();
        let info = s.get_info();
        assert!(info.capabilities.tools.is_some());
        assert_eq!(info.server_info.name, "hird");
        assert_eq!(
            info.instructions.as_deref(),
            Some(s.instructions().as_str())
        );
    }

    /// The tool surface is a promise to every harness that has registered
    /// `hird`, so it changes deliberately or not at all.
    #[test]
    fn exactly_the_designed_tools_are_exposed() {
        let mut names: Vec<String> = HirdMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "group_add",
                "group_list",
                "group_move",
                "group_put",
                "group_remove",
                "group_take",
                "mem_search",
                "mem_store",
                "task_claim",
                "task_complete",
                "task_fail",
                "task_get",
                "task_list",
                "task_next",
                "task_release",
                "task_scope",
                "task_split",
                "task_update",
            ]
        );
    }

    #[test]
    fn every_tool_has_a_description_and_an_input_schema() {
        for tool in HirdMcp::tool_router().list_all() {
            let name = &tool.name;
            assert!(
                tool.description.as_ref().is_some_and(|d| d.len() > 20),
                "{name} needs a real description"
            );
            assert!(
                tool.input_schema.contains_key("properties")
                    || tool.input_schema.contains_key("type"),
                "{name} has no input schema"
            );
        }
    }
}
