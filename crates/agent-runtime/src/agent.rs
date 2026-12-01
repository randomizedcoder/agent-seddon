//! The agent loop — the one place that ties the seams together.
//!
//! It depends only on the `agent-core` traits; every concrete component was
//! chosen by the factory in `builder.rs`. The loop shape is deliberately
//! ordinary (DESIGN.md §2): assemble → complete → dispatch tools → record →
//! compact → repeat until the model stops asking for tools.

use agent_core::{
    CompletionRequest, CompletionResponse, ContextBlock, ContextInput, ContextStrategy, Decision,
    LlmProvider, MemoryEvent, MemoryStore, Message, Observation, Policy, RecallQuery, Role,
    TokenBudget, Tool, ToolContext, ToolRegistry, ToolSchema, WorkingSet,
};
use agent_metrics::{Metrics, SessionMetrics};
use futures_util::StreamExt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::Instrument;

use crate::genai;

#[derive(Clone)]
pub struct Settings {
    pub max_iterations: usize,
    /// Non-convergence guard threshold (`[agent] max_unproductive_iters`): after
    /// this many consecutive iterations that introduce no new tool call, the loop
    /// force-finalizes early rather than spinning to [`max_iterations`](Self::max_iterations).
    /// `0` disables it. See the guard in `run_loop`.
    pub max_unproductive_iters: usize,
    pub max_tokens: u32,
    pub temperature: f32,
    pub context_window: u32,
    pub reserve_output: u32,
    /// The head base resolved at startup (`resolve_system_prompt`). Also the
    /// **fallback** when no live [`active_personality`](Self::active_personality) cell
    /// is wired (feature off / a seam served without a running loop).
    pub system_prompt: String,
    /// The live, swappable head base (docs/design/prompts/10-portal-selector.md). When
    /// `Some`, the loop reads `base()` each turn instead of [`system_prompt`](Self::system_prompt),
    /// so a `PromptService.SetActivePersonality` takes effect on the next turn with no
    /// restart. Seeded byte-identically to `system_prompt`, so an unswitched cell is a
    /// no-op. `None` ⇒ today's immutable-base behaviour.
    pub active_personality: Option<Arc<dyn agent_core::ActivePersonalityCell>>,
    /// Echo streamed assistant text live to stderr.
    pub stream: bool,
    /// Run a turn's parallel-safe tool calls concurrently.
    pub parallel_tools: bool,
    /// Per-tool wall-clock timeout (seconds); a hung tool becomes an error
    /// observation rather than freezing the loop. `0` disables (e.g. relying on
    /// `bash`'s own timeout).
    pub tool_timeout_secs: u64,
    pub recall_limit: usize,
    pub cwd: PathBuf,
    /// Review-fleet workspace root (`[review_fleet] root`). When `Some`, a session's
    /// cwd is its own confined `root/<user>/<session>` (per-session isolation, C4);
    /// when `None`, every session shares [`cwd`](Self::cwd) as before. See
    /// [`resolve_cwd`].
    pub fleet_root: Option<PathBuf>,
    /// Model name, used as a metrics label.
    pub model: String,
    /// The configured provider (`[agent] provider`, e.g. `task-router`), stamped on
    /// model-call spans as `gen_ai.provider.name`.
    pub provider_name: String,
    /// Per-run id, stamped on every recorded event (empty when telemetry is off).
    pub session_id: String,
    /// Always-injected user context (context.d/prepend and /append).
    pub context_prepend: Vec<ContextBlock>,
    pub context_append: Vec<ContextBlock>,
    /// Auto-detect a code-review task mid-conversation and inject grounded facts
    /// (docs/design/code-review/). Off unless `[review] in_loop = true`.
    pub review_in_loop: bool,
    /// Byte budget for the rendered review context (`[review] context_budget_bytes`).
    pub review_context_budget: usize,
    /// A candidate mode must reach this confidence before a switch is considered
    /// (`[mode] confidence_floor`). See docs/design/adaptive-cognition/01-mode.md.
    pub mode_confidence_floor: f32,
    /// Consecutive turns a non-decisive candidate mode must win to switch
    /// (`[mode] hysteresis`); a decisive deterministic signal switches immediately.
    pub mode_hysteresis: usize,
    /// Overload admission cap for served gRPC seams (`[grpc] max_in_flight`): concurrent
    /// in-flight requests before shedding with `RESOURCE_EXHAUSTED`. `0` = unbounded.
    pub grpc_max_in_flight: usize,
    /// Fleet global live-session cap (`[review_fleet] max_total`), applied by
    /// `--serve-fleet`'s `SessionManager::with_limits`. `0` = unbounded.
    pub fleet_max_total: usize,
    /// Fleet per-org live-session cap (`[review_fleet] max_per_user`). `0` = unbounded.
    pub fleet_max_per_user: usize,
    /// Slack app-level token **reference** (`[review_fleet.slack] app_token_ref`) for the
    /// Socket-Mode trigger watch (review-fleet C7). Empty ⇒ no Slack watch. Resolved to a
    /// secret only on the fleet host (never stored raw).
    pub fleet_slack_app_token_ref: String,
    /// `[review_fleet.webhook] listen` — where `--serve-fleet` serves the GitHub webhook
    /// receiver (forge-auth F6). Empty ⇒ no receiver.
    pub fleet_webhook_listen: String,
    /// OIDC/JWT authentication for served gRPC seams (`[auth]`, config C33/B1). Default
    /// (`mode` empty) ⇒ disabled (today's trusted-header path). Read by the serve path
    /// to build the `AuthLayer`.
    pub grpc_auth: GrpcAuthSettings,
    /// TLS for served TCP listeners (`[grpc.tls]`, security-hardening S4). Read by the
    /// serve path; empty `cert` ⇒ plaintext.
    pub grpc_tls: GrpcTlsSettings,
    /// Multi-tenant deployment (`[tenancy] per_tenant`, default `false`). Gates the
    /// per-tenant store routing (builder) and the C29 operator-config write guard on the
    /// served `ConfigService`. Tier-0 (`false`) is byte-identical single-operator behaviour.
    pub per_tenant: bool,
    /// Seam short names the `--serve-all` gateway must NOT host (`[grpc.gateway] exclude`,
    /// docs/design/k8s/08). Empty (native default) ⇒ every enabled seam is hosted. The
    /// serve-all path filters `ALL_SEAMS` by this list so the exec seams
    /// (`sandbox`/`pty`/`forge`) get no network listener on a cluster gateway. Names are
    /// resolved + validated in `agent-cli` (where the seam table lives).
    pub grpc_gateway_exclude: Vec<String>,
}

/// Runtime view of `[auth]` (config C33/B1), flattened from `AuthCfg`. Held codec-free
/// in `agent-runtime` so it is always compiled; the serve path (agent-cli) maps it to
/// `agent_grpc::server::AuthParams`. `mode` empty/`"none"` ⇒ authentication disabled.
#[derive(Debug, Clone, Default)]
pub struct GrpcAuthSettings {
    pub mode: String,
    pub issuer: String,
    pub audience: String,
    pub jwks_url: String,
    pub tenant_claim: String,
    pub roles_claim: String,
    pub leeway_secs: u64,
    /// `[auth] allow_insecure_listen`: permit `mode = "none"` on a non-loopback
    /// listener (warned on every start). Checked by the serve path's listen policy.
    pub allow_insecure_listen: bool,
    /// `[auth] require_identity`; `None` ⇒ the serve path defaults it per listener.
    pub require_identity: Option<bool>,
    /// `[[auth.issuers]]`: login issuers with per-IdP profiles.
    pub issuers: Vec<crate::config::AuthIssuerCfg>,
    /// `[auth.token]`: the agent token service (security-hardening S5).
    pub token: Option<crate::config::AuthTokenCfg>,
    /// `[auth] operator_subjects`: bootstrap operators (S8).
    pub operator_subjects: Vec<String>,
    /// `[auth.mtls]`: service identity from client certificates (S10).
    pub mtls: Option<crate::config::AuthMtlsCfg>,
    /// `[auth] redirect_uris`: browser sign-in's allowed return URIs (S13).
    pub redirect_uris: Vec<String>,
    /// `[auth.gate]`: the front door's gate, served by `--serve-all` (S27b).
    pub gate: Option<crate::config::AuthGateCfg>,
    /// The backend `[auth.token] session_store` resolved to (S6); `None` ⇒ memory.
    #[cfg(feature = "auth")]
    pub sessions: Option<agent_grpc::server::SessionBackend>,
}

/// Runtime view of the server half of `[grpc.tls]` (security-hardening S4): PEM
/// paths, empty ⇒ unset. Validated structurally at load
/// ([`crate::config::GrpcTlsCfg::validate`]); the serve path reads the files.
#[derive(Debug, Clone, Default)]
pub struct GrpcTlsSettings {
    pub cert: String,
    pub key: String,
    /// Set ⇒ client certificates chaining to this CA are required (mTLS).
    pub client_ca: String,
    /// `[grpc.tls] reload_poll_secs`: reload on file change every N seconds; `0` ⇒ off.
    pub reload_poll_secs: u64,
}

/// How the scheduler is wired (config C2c-2). The registry half is served either
/// way; the two variants differ in how due jobs are *driven*.
#[cfg(feature = "scheduler")]
enum SchedulerHandle {
    /// Tier-0: the in-memory `LocalScheduler`, served and ticked directly. Jobs are
    /// lost on restart; there is no tenant fanning.
    Local(Arc<agent_scheduler::LocalScheduler>),
    /// The durable, store-backed scheduler (`[scheduler] store` set): `seam` is the
    /// per-tenant-aware registry served over `--serve-scheduler` and behind the
    /// `schedule` tool; `driver` fans the tick over tenants (config C2c-2).
    #[cfg(feature = "scheduler-store")]
    Store {
        seam: Arc<dyn agent_core::Scheduler>,
        driver: Arc<crate::scheduler_driver::StoreDriver>,
    },
}

pub struct Agent {
    provider: Arc<dyn LlmProvider>,
    tools: ToolRegistry,
    memory: Arc<dyn MemoryStore>,
    context: Arc<dyn ContextStrategy>,
    policy: Arc<dyn Policy>,
    metrics: Metrics,
    settings: Settings,
    /// Live agent-session observation, **one sink per session** keyed by session id
    /// (docs/design/multi-session/03-hazards.md, hazard B). Each `Session` draws its
    /// own [`crate::SessionEvents`] from here at construction and publishes into that;
    /// a served `AgentSessionService` reads this registry via
    /// [`Self::session_source_registry`] and selects by `session_id`, so concurrent
    /// tenants never share a stream. Observe-only.
    events: Arc<crate::SessionEventsRegistry>,
    /// The composed search backend, if the `search` seam is wired. Held so it can
    /// be hosted over gRPC (`agent --serve-search`); the loop reaches search
    /// through the `search` *tool*, not this field.
    search: Option<Arc<dyn agent_core::SearchBackend>>,
    /// The composed code-graph backend (the `AstBackend` seam), if wired. Held so it
    /// can be hosted over gRPC (`agent --serve-ast`); the loop reaches it through the
    /// `find_*` tools.
    ast: Option<Arc<dyn agent_core::AstBackend>>,
    /// The git backend, if the `git` seam is wired. Held so it can be hosted over
    /// gRPC (`agent --serve-git`); the loop reaches it through the `git_*` tools.
    repo: Option<Arc<dyn agent_core::RepoBackend>>,
    /// The health-checked LLM pool, if `[pool] members` is configured. Used by the
    /// review classifier's vote and hosted over gRPC (`agent --serve-llm-pool`).
    llm_pool: Option<Arc<dyn agent_core::LlmPool>>,
    /// The task-mode classifier, if the `review` seam is wired. Detects a review
    /// task for the in-loop hand-off.
    task_classifier: Option<Arc<dyn agent_core::TaskClassifier>>,
    /// The dimensional-memory store, if the `dimensions` seam is wired
    /// (adaptive-cognition 03). Runs a cheap per-turn summarize pass and answers
    /// the mode-switch "pull in fresh" recall; hosted over gRPC
    /// (`agent --serve-dimension`).
    dimension_store: Option<Arc<dyn agent_core::DimensionStore>>,
    /// The prompt-management store, if the `prompt` seam is wired
    /// (docs/design/portal). Operator/portal-facing — the loop does not consume it;
    /// held only so it can be hosted over gRPC (`agent --serve-prompt`).
    prompt_store: Option<Arc<dyn agent_core::PromptStore>>,
    /// The config-management store (portal settings), if the `config` seam is
    /// wired. Operator/portal-facing — the loop does not consume it; held only so
    /// it can be hosted over gRPC (`agent --serve-config`).
    config_store: Option<Arc<dyn agent_core::ConfigStore>>,
    /// The provider-registry control plane (model-router 03), held for
    /// `--serve-provider-registry`; the loop itself does not consume it until
    /// the registry-backed router (increment 04).
    provider_registry: Option<Arc<dyn agent_core::ProviderRegistry>>,
    /// The review-fleet roster store, held for `--serve-fleet` (review-fleet C3);
    /// the full fleet process that admits + drives sessions from it arrives in
    /// review-fleet 3c.
    fleet_registry: Option<Arc<dyn agent_core::FleetRegistry>>,
    /// Tenant discovery for a per-tenant roster (forge-auth F6); `None` ⇒ unscoped.
    fleet_tenants: Option<Arc<dyn agent_core::FleetTenants>>,
    /// The approve→post idempotency lease (review-fleet C17), held for `--serve-fleet`.
    /// A durable, read-your-writes, cross-process compare-and-set that guarantees a review
    /// posts to its forge **at most once** across concurrent/repeated approves. `None` ⇒
    /// the approver falls back to an in-process [`agent_review_fleet::MemoryPostLease`]
    /// (closes same-process double-posts; not durable across restarts/processes).
    fleet_post_lease: Option<Arc<dyn agent_core::FleetPostLease>>,
    /// The RBAC role-card store, held for `--serve-role` (config C1b): the
    /// operator-defined role cards the control-plane gate authorizes against, atop
    /// the three immutable built-ins. Present ⇒ the catalog snapshot was installed at
    /// startup; `None` ⇒ the gate uses the built-ins alone (C1 behaviour).
    role_registry: Option<Arc<dyn agent_core::RoleRegistry>>,
    /// The forge-card store, held for `--serve-forge-registry` (config C36 / D1):
    /// the git-host cards the fleet + in-loop review paths build their forge clients
    /// from. Not consumed by the loop; hosted over gRPC for runtime CRUD.
    forge_registry: Option<Arc<dyn agent_core::ForgeRegistry>>,
    /// The transport-card store, held for `--serve-transport-registry` (config C37 /
    /// D2): the messaging cards the fleet's trigger watch + progress feed build their
    /// clients from. Not consumed by the loop; hosted over gRPC for runtime CRUD.
    transport_registry: Option<Arc<dyn agent_core::TransportRegistry>>,
    /// The per-tenant GitHub-App install-row store, held for
    /// `--serve-github-install-registry` (forge-auth F5b). Hosted over gRPC for runtime
    /// CRUD only — NOT consulted by the `ghapp:` mint gate, since a row is
    /// tenant-self-asserted.
    github_install_registry: Option<Arc<dyn agent_core::GithubInstallRegistry>>,
    /// User themes and each user's active theme (docs/design/visual/03), held for
    /// `--serve-theme`. `None` ⇒ `[themes] store` is off.
    #[cfg(feature = "theme-store")]
    theme_book: Option<Arc<agent_theme::ThemeBook>>,
    /// The ownership-verified install onboarding backend (forge-auth F5c2), served as
    /// `BeginInstall`/`CompleteInstall` on the same registry service. `None` ⇒ onboarding
    /// is not configured (`[github_app] slug` + OAuth client), and those RPCs refuse.
    github_install_onboarding: Option<Arc<dyn agent_core::GithubInstallOnboarding>>,
    /// The webhook-driven install lifecycle (forge-auth F6), over the same store.
    github_install_lifecycle: Option<Arc<dyn agent_core::GithubInstallLifecycle>>,
    /// The resolved `[github_app] webhook_secret_ref` (forge-auth F6). Never logged.
    github_webhook_secret: Option<agent_core::Secret>,
    /// The fleet's persisted review-history reader (review-fleet C16), held for
    /// `--serve-fleet`: the ClickHouse-backed [`agent_core::FleetHistory`] the orchestrator
    /// consults for precise head-oid dedup + cross-round carry-forward. `None` ⇒ telemetry
    /// off / no store, so the FSM reviews without dedup or carry (still runs).
    fleet_history: Option<Arc<dyn agent_core::FleetHistory>>,
    /// Situational system-prompt fragments selected by the current mode
    /// (docs/design/prompts/). Unlike `prompt_store`, the loop **does** consume this:
    /// each turn it selects the fragments whose tags match the situation and injects
    /// them as a system message. Defaults to a no-op resolver (no `prompts` dir ⇒ no
    /// fragments ⇒ byte-identical to today).
    system_fragments: agent_context::system_fragments::SystemFragments,
    /// The metrics proxy, if the `metrics-proxy` seam is wired (docs/design/portal).
    /// Portal-facing PromQL→Prometheus proxy; held only so it can be hosted over
    /// gRPC (`agent --serve-metrics-proxy`). Not consumed by the loop.
    metrics_proxy: Option<Arc<dyn agent_core::MetricsProxy>>,
    /// The review fact collector, if the `review` seam is wired. Produces the
    /// grounded `ReviewFacts`; hosted over gRPC (`agent --serve-fact-collector`).
    review_collector: Option<Arc<dyn agent_core::ReviewCollector>>,
    /// The composed content scanner, if the `scanner` seam is wired. Held so it
    /// can be hosted over gRPC (`agent --serve-scanner`); the loop reaches it
    /// through the policy guard and the `skill_write` / `session_export` tools.
    scanner: Option<Arc<dyn agent_core::Scanner>>,
    /// The tool-call verifier, if the `verifier` seam is wired. See
    /// docs/design/tool-call-verification.md.
    verifier: Option<Arc<dyn agent_core::Verifier>>,
    /// `[verifier] mode = "enforce"`: a `Revise`/`Deny` verdict blocks the call and
    /// feeds its message back. Default (`false`) is shadow — verdict observed only.
    verifier_enforce: bool,
    /// The tokenizer, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-tokenizer`); the loop reaches it through the context
    /// strategy's budget calculation.
    tokenizer: Option<Arc<dyn agent_core::Tokenizer>>,
    /// The web transport, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-web`); the loop reaches it through the `web_fetch` tool
    /// and the `@url` reference route.
    web: Option<Arc<dyn agent_core::WebBackend>>,
    /// The composed web-search dispatch (cache + fusion), if wired. Held so
    /// `agent --serve-web-search` hosts the composite rather than one backend.
    web_search: Option<Arc<dyn agent_core::WebSearch>>,
    /// The sandbox backing `bash`, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-sandbox`).
    sandbox: Option<Arc<dyn agent_core::Sandbox>>,
    /// The pty backend, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-pty`).
    pty: Option<Arc<dyn agent_core::Pty>>,
    /// The forge backend, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-forge`); the loop reaches it through the `forge` tool.
    forge: Option<Arc<dyn agent_core::Forge>>,
    /// The task tracker, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-tasks`); the loop reaches it through `todo_write`.
    tasks: Option<Arc<dyn agent_core::TaskTracker>>,
    /// The LSP backend, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-lsp`); the loop reaches it through the `lsp` tool.
    lsp: Option<Arc<dyn agent_core::LspBackend>>,
    /// The memory layers, when `[memory] semantic` composes them. Held so each
    /// can be hosted over gRPC (`agent --serve-episodic` / `--serve-semantic`);
    /// the loop reaches memory through the composed facade.
    episodic: Option<Arc<dyn agent_core::EpisodicStore>>,
    semantic: Option<Arc<dyn agent_core::SemanticStore>>,
    /// The embedder, if wired. Held so it can be hosted over gRPC
    /// (`agent --serve-embed`); the loop reaches it through the vector search
    /// backend.
    ///
    /// NOT feature-gated, deliberately: `agent-cli` has no `semantic-search`
    /// feature of its own, so a `#[cfg]` here would be always-false there and
    /// would silently disable `--serve-embed`. `None` when the feature is off,
    /// exactly like `search` and `repo`.
    embedder: Option<Arc<dyn agent_core::Embedder>>,
    /// The (metered) structured-output validator, if the `structured` seam is
    /// wired. Reached via [`Agent::complete_structured`] (parity spec 16).
    #[cfg(feature = "structured")]
    validator: Option<Arc<dyn agent_core::OutputSchema>>,
    /// The (metered) session-history store, if the `session` seam is wired. Reached
    /// via [`Agent::checkpoint`] / [`Agent::restore_checkpoint`] (parity spec 19).
    #[cfg(feature = "session")]
    session_store: Option<Arc<dyn agent_core::SessionStore>>,
    /// The (metered) `@`-reference resolver, if the `reference` seam is wired.
    /// Reached via [`Agent::resolve_references`] (parity spec 17).
    #[cfg(feature = "reference")]
    reference: Option<Arc<dyn agent_core::ReferenceResolver>>,
    /// Token budget a prompt's `@`-mentions may expand into (0 ⇒ unbounded).
    #[cfg(feature = "reference")]
    reference_budget: usize,
    /// Lifecycle hooks fired from the loop (parity spec 22). Empty by default,
    /// and every dispatch short-circuits when empty, so an agent without hooks
    /// pays nothing.
    hooks: agent_core::HookRegistry,
    /// Checkpoint the working set after each completed turn (parity spec 19).
    #[cfg(feature = "session")]
    auto_checkpoint: bool,
    /// The scheduler, if wired — held so the `--scheduler` driver can tick it
    /// (parity spec 28; durable/tenant-fanning variant is config C2c-2).
    #[cfg(feature = "scheduler")]
    scheduler: Option<SchedulerHandle>,
    /// The digest ledger the per-session background distiller writes and instant
    /// compaction reads (cognition-graph 02). `None` ⇒ distillation is off.
    digests: Option<Arc<dyn agent_core::DigestStore>>,
    /// `(summary_max_tokens, facts_max_tokens)` for the distiller's completions.
    distill_tokens: (u32, u32),
    /// `(summary, facts)` — which distill kinds run. `(true, true)` under the
    /// TOML wiring; a cognition graph enables only the kinds whose background
    /// nodes exist.
    pub(crate) distill_kinds: (bool, bool),
    /// Role routing (`[digest] provider` / a distill node's `provider`): the
    /// provider the distiller uses. `None` = the main provider — distillation
    /// is background cache work, so a cheap/local model fits here.
    pub(crate) distill_provider: Option<Arc<dyn LlmProvider>>,
    /// Role routing for the campaign planner (`[campaign] planner_model`,
    /// docs/design/campaigns 03): the provider `agent campaign plan` asks for a
    /// node's decision. `None` = the main provider. Not consumed by the loop.
    campaign_planner_provider: Option<Arc<dyn LlmProvider>>,
    /// Role routing for the campaign worker (`[campaign] worker_model`, CP-06b):
    /// the provider a worker session's implement turns run on. `None` = the main
    /// provider. Consumed by the loop only through a worker session's override.
    campaign_worker_provider: Option<Arc<dyn LlmProvider>>,
    /// The cognition-graph document store (cognition-graph 04). `None` ⇒ the
    /// graph-less built-in behavior.
    graph: Option<Arc<dyn agent_core::GraphStore>>,
    /// The per-row fleet review-context factory (review-fleet multi-repo grounding).
    /// `Some` when the `review` feature is compiled in, a local review backend is wired,
    /// and a fleet root is set — then `--serve-fleet` grounds each roster row against its
    /// own repo + forge. `None` ⇒ the single-repo fleet behaviour (the process-global
    /// grounder). Not feature-gated (the seam lives in `agent-core`); only ever populated
    /// under `review`, exactly like `review_collector` gates `review_grounder`.
    fleet_review_factory: Option<Arc<dyn agent_core::FleetReviewFactory>>,
    /// The per-row repo indexer (review-graph 5a); see [`Agent::fleet_indexer`].
    fleet_indexer: Option<Arc<dyn agent_core::FleetIndexer>>,
}

/// The concrete [`agent_core::ReviewGrounder`] (review-fleet C10): runs the wired review
/// engine on a target and renders its facts into a brief for a fleet review session's
/// first turn. A thin wrapper over the [`agent_core::ReviewCollector`] plus the renderer,
/// so the fleet orchestrator depends only on the `agent-core` seam — not on this crate or
/// `agent-review`. Compiled only with the `review` feature (the renderer lives there).
#[cfg(feature = "review")]
pub(crate) struct EngineGrounder {
    pub(crate) engine: Arc<dyn agent_core::ReviewCollector>,
    /// The byte budget handed to the fact renderer (same knob the in-loop review uses).
    pub(crate) budget: usize,
}

#[cfg(feature = "review")]
#[async_trait::async_trait]
impl agent_core::ReviewGrounder for EngineGrounder {
    async fn ground(
        &self,
        _root: &std::path::Path,
        target: agent_core::ReviewTarget,
    ) -> agent_core::Result<agent_core::GroundedReview> {
        // `root` is advisory for this impl and intentionally ignored: it wraps an
        // already-rooted `ReviewCollector` (the process's own working checkout, or a
        // remote gRPC collector with its own disk), fixed at build time — it cannot be
        // re-rooted per call. This impl backs only the single-repo fallback; the fleet's
        // multi-repo path uses `WorktreeGrounder`, which honours `root`.
        //
        // Collect is fail-soft (only an unresolvable target is a hard error); the caller
        // (the orchestrator) is fail-soft on top, falling back to an ungrounded goal. The
        // facts are returned alongside the brief so the FSM can render the C13 draft from
        // this same run rather than collecting twice.
        let facts = self.engine.collect(&target).await?;
        let brief = agent_review::render_facts_with(&facts, self.budget);
        Ok(agent_core::GroundedReview {
            brief,
            facts,
            search: None,
        })
    }

    fn time_budget(&self) -> Option<std::time::Duration> {
        self.engine.time_budget()
    }
}

/// The multi-repo [`agent_core::ReviewGrounder`] for the fleet (fleet-grounding track):
/// unlike [`EngineGrounder`], it does **not** hold a pre-built engine rooted at a fixed
/// path. It captures everything [`crate::builder::build_review_orchestrator`] needs
/// *except* the root, and on each `ground` builds a fresh orchestrator rooted at the
/// per-review **checked-out worktree** the fleet passes in — so the file-reading
/// collectors (call graph, nearby, signatures, language detection) read real files
/// instead of the bare mirror (which has no working tree). Rebuilding per trigger is
/// cheap: the orchestrator only pushes zero-sized collector structs into a `Vec`; the
/// expensive state — the mirror clone + `OidCache` on `repo`, and the `forge` — is
/// `Arc`-captured here and reused across triggers. Compiled only with `review`.
#[cfg(feature = "review")]
pub(crate) struct WorktreeGrounder {
    pub(crate) repo: Arc<dyn agent_core::RepoBackend>,
    pub(crate) forge: Option<Arc<dyn agent_core::Forge>>,
    pub(crate) sandbox: Option<Arc<dyn agent_core::Sandbox>>,
    pub(crate) pool: Option<Arc<dyn agent_core::LlmPool>>,
    /// Static-analysis tool resolver (review-analysis-depth Inc 1), shared with the
    /// process-global review path so the fleet analyzer resolves tools identically.
    pub(crate) tool_provider: Option<Arc<dyn agent_core::ToolProvider>>,
    pub(crate) review: crate::config::ReviewCfg,
    pub(crate) metrics: Metrics,
    /// The byte budget handed to the fact renderer (same knob the in-loop review uses).
    pub(crate) budget: usize,
    /// The row's `knowledge` dir when rows have their own repo index (review-graph 5b-i):
    /// each review searches that index, opened read-only, instead of `search`.
    pub(crate) row_index: Option<std::path::PathBuf>,
}

#[cfg(feature = "review")]
#[async_trait::async_trait]
impl agent_core::ReviewGrounder for WorktreeGrounder {
    async fn ground(
        &self,
        root: &std::path::Path,
        target: agent_core::ReviewTarget,
    ) -> agent_core::Result<agent_core::GroundedReview> {
        // Root the collectors at the per-review checked-out worktree, not the bare mirror.
        // Object reads (diff/log/blobs) still go through `self.repo` (the mirror + its
        // OidCache), which the worktree's `.git` resolves against — so the git-object
        // collectors are unaffected; only the filesystem-reading collectors change from
        // empty to populated.
        // A row with its own index searches that (or nothing until it is built): the
        // shared backend indexes the fleet process's own tree, not this repo.
        let (search, index_note) = self.row_search().await;
        let engine: Arc<dyn agent_core::ReviewCollector> =
            Arc::new(crate::builder::build_review_orchestrator(
                root.to_path_buf(),
                self.repo.clone(),
                search.clone(),
                self.forge.clone(),
                self.sandbox.clone(),
                self.pool.clone(),
                self.tool_provider.clone(),
                &self.review,
                self.metrics.clone(),
            ));
        let facts = engine.collect(&target).await?;
        let mut brief = agent_review::render_facts_with(&facts, self.budget);
        // Outside the fact budget on purpose: one fixed-format line (~150 bytes) that
        // must survive even when the facts fill it.
        if let Some(note) = index_note {
            brief.push('\n');
            brief.push_str(&note);
            brief.push('\n');
        }
        // The same index backs the review session's `search` tool (5b-ii).
        Ok(agent_core::GroundedReview {
            brief,
            facts,
            search,
        })
    }

    /// Every `ground` builds the same collectors (only the root differs), so the
    /// deadline of one built here is the deadline of each run.
    fn time_budget(&self) -> Option<std::time::Duration> {
        Some(
            crate::builder::build_review_orchestrator(
                std::path::PathBuf::new(),
                self.repo.clone(),
                // `ground` may pass a row index here; no collector's deadline depends on
                // whether search is present, so the budget is the same either way.
                None,
                self.forge.clone(),
                self.sandbox.clone(),
                self.pool.clone(),
                self.tool_provider.clone(),
                &self.review,
                self.metrics.clone(),
            )
            .collect_deadline(),
        )
    }
}

#[cfg(feature = "review")]
impl WorktreeGrounder {
    /// The search backend for one review, and the brief's line about the row index.
    pub(crate) async fn row_search(
        &self,
    ) -> (Option<Arc<dyn agent_core::SearchBackend>>, Option<String>) {
        #[cfg(feature = "search")]
        if let Some(knowledge) = &self.row_index {
            let (search, note) = crate::fleet_index::open_row_search(knowledge.clone()).await;
            return (search, Some(note));
        }
        // Rows only get their own index with `search` built in. There is deliberately no
        // other backend to fall back to: the process's shared index is of another tree.
        #[cfg(not(feature = "search"))]
        let _ = &self.row_index;
        (None, None)
    }
}

/// The concrete [`agent_core::ReviewDrafter`] (review-fleet C13/C14): renders a finished
/// review into a redacted `.md` under the session workspace and persists its
/// [`agent_core::ReviewDraftRecord`] through the memory-event funnel (→ `agent_review_drafts`).
/// A thin wrapper over `agent-review`'s renderer + the `Agent`'s event sink, so the fleet
/// orchestrator depends only on the `agent-core` seam. Compiled only with `review`.
#[cfg(feature = "review")]
struct EngineDrafter {
    agent: Arc<Agent>,
}

/// Derive this round's **open** feedback items from the grounded facts (review-fleet C15):
/// one item per deterministic finding across the analysis collectors. `category` names the
/// producing collector so the cross-round item id is stable per (collector, file, rule,
/// message). Deterministic and grounded in the diff — not the model narrative.
#[cfg(feature = "review")]
fn derive_feedback(
    facts: &agent_core::ReviewFacts,
    review_id: &str,
    head_sha: &str,
) -> Vec<agent_core::Feedback> {
    let mut items = Vec::new();
    for (category, report) in [
        ("analyzer", &facts.analysis),
        ("shellcheck", &facts.shellcheck),
        ("go-checks", &facts.go_checks),
        ("nearby", &facts.nearby),
    ] {
        for f in &report.findings {
            items.push(agent_core::Feedback::from_finding(
                review_id, head_sha, category, f,
            ));
        }
    }
    items
}

/// How long one condense call may take before the draft is recorded without it.
#[cfg(feature = "review")]
const CONDENSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// The condensed and one-line reviews for a draft record, from one condense call's outcome.
/// Fail-soft: a timeout, a provider or schema error, or a reply that clamps to nothing
/// leaves both empty (posting then falls back to the full review) and logs why.
#[cfg(feature = "review")]
fn condensed_fields(
    outcome: std::result::Result<anyhow::Result<serde_json::Value>, tokio::time::error::Elapsed>,
    review_id: &str,
) -> (String, String) {
    let value = match outcome {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::warn!(review_id, error = %e, "condense failed (soft; the draft has no condensed review)");
            return (String::new(), String::new());
        }
        Err(_) => {
            tracing::warn!(
                review_id,
                timeout_s = CONDENSE_TIMEOUT.as_secs(),
                "condense timed out (soft; the draft has no condensed review)"
            );
            return (String::new(), String::new());
        }
    };
    match agent_review::condense::clamp_condensed(&value, Default::default()) {
        Ok(c) => (c.markdown(), c.one_line),
        Err(e) => {
            tracing::warn!(review_id, error = %e, "condense reply rejected (soft; the draft has no condensed review)");
            (String::new(), String::new())
        }
    }
}

/// Condense the review narrative into bullets and one line (one structured call, routed as
/// `Summarize`). An empty narrative isn't sent.
#[cfg(feature = "review")]
async fn condense_narrative(agent: &Agent, narrative: &str, review_id: &str) -> (String, String) {
    if narrative.trim().is_empty() {
        return (String::new(), String::new());
    }
    #[cfg(feature = "structured")]
    {
        use agent_review::condense::{condense_request, condense_schema, CondenseParams};
        let p = CondenseParams::default();
        let schema = condense_schema(p);
        let call = agent.complete_structured(condense_request(narrative, p), &schema, 1);
        condensed_fields(
            tokio::time::timeout(CONDENSE_TIMEOUT, call).await,
            review_id,
        )
    }
    #[cfg(not(feature = "structured"))]
    {
        let _ = agent;
        tracing::debug!(
            review_id,
            "condense skipped: built without the `structured` feature"
        );
        (String::new(), String::new())
    }
}

#[cfg(feature = "review")]
#[async_trait::async_trait]
impl agent_core::ReviewDrafter for EngineDrafter {
    async fn draft(
        &self,
        req: agent_core::DraftRequest,
    ) -> agent_core::Result<agent_core::ReviewDraftRecord> {
        let head_sha = req.facts.meta.head_rev.clone();
        // C15/C16: derive this round's open items, then reconcile against the prior round's
        // open items — a carried-over issue keeps its first_seen, a vanished one is marked
        // addressed against the new head. Deterministic (grounded in the re-run engine).
        let current = derive_feedback(&req.facts, &req.review_id, &head_sha);
        let reconciled =
            agent_core::reconcile_feedback(current, &req.prior, &req.review_id, &head_sha);
        // The renderer's "prior feedback status" section shows only the cross-round items
        // (carried-open + newly-addressed) — a brand-new open finding this round is a current
        // finding, not prior feedback. A carried item's first_seen points at an earlier round.
        let prior_status: Vec<agent_core::Feedback> = reconciled
            .iter()
            .filter(|f| f.first_seen_review != req.review_id)
            .cloned()
            .collect();

        // Render (redaction + size cap live in the renderer, C13) and write the `.md`
        // under `<workspace>/reviews/`. `review_id` is a server-minted Uuid and
        // `pr_number` a u64, so the file name is a safe segment; `workspace` is the
        // confined session root (C4).
        // When the review was drafted: in the header, and on the record (later rows of the
        // review copy it, so it stays the drafting time).
        let reviewed_at_ms = now_ms();
        // The condensed and one-line versions, from the model's narrative only (not the
        // grounded-facts appendix). Fail-soft: the draft is recorded either way. The call
        // runs alongside writing the `.md` and the feedback, not after them.
        let condense = condense_narrative(&self.agent, &req.narrative, &req.review_id);
        let write = async {
            let md = agent_review::render_draft(
                &req.facts,
                &req.narrative,
                &prior_status,
                req.elapsed,
                reviewed_at_ms,
            );
            let dir = req.workspace.join("reviews");
            tokio::fs::create_dir_all(&dir).await?;
            let path = dir.join(format!("pr-{}-r{}.md", req.pr_number, req.review_id));
            tokio::fs::write(&path, md.as_bytes()).await?;

            // Persist the reconciled feedback set (→ agent_review_feedback, C15) before the
            // draft row, so a reader that sees the draft also sees its items.
            self.agent
                .record_feedback(agent_core::FeedbackRound {
                    review_id: req.review_id.clone(),
                    repo: req.repo.clone(),
                    pr_number: req.pr_number,
                    items: reconciled,
                })
                .await;
            Ok::<_, agent_core::Error>(path)
        };
        let ((condensed, one_line), path) = tokio::join!(condense, write);
        let path = path?;

        let rec = agent_core::ReviewDraftRecord {
            // Who asked for this round (S19); later rows of the review copy the record.
            requested_by: req.requested_by,
            reviewed_at_ms,
            condensed,
            one_line,
            ..agent_core::ReviewDraftRecord::from_facts(
                req.review_id,
                req.repo,
                req.pr_number,
                &req.facts,
                path.to_string_lossy().into_owned(),
                agent_core::draft_status::DRAFTED,
            )
        };
        // Persist the operational row (→ agent_review_drafts) through the same funnel the
        // anonymized review row uses.
        self.agent.record_draft(rec.clone()).await;
        // Also record the anonymized review-run headline (→ agent_reviews +
        // agent_review_collectors, component 09). The fleet grounds via
        // `ReviewGrounder::ground`, which — unlike the in-loop `auto` path
        // (agent.rs `review_collect`) and the CLI `explicit` path (agent-cli) —
        // never calls `record_review`. Without this the fleet emits drafts/feedback
        // but no per-collector timing telemetry, so `fleet-measure`'s GROUNDING /
        // END-TO-END sections stay empty (CH6). The drafter is the natural home: it
        // already holds the run's `ReviewFacts` and the `Agent` event sink, and runs
        // once per review. `mode_via = "fleet"` labels the trigger.
        self.agent
            .record_review(agent_core::ReviewRecord::from_facts(&req.facts, "fleet"))
            .await;
        Ok(rec)
    }

    async fn supersede(&self, record: agent_core::ReviewDraftRecord) -> agent_core::Result<()> {
        // A status-update row for the prior draft (review-fleet C16); the reader's newest-by-ts
        // wins, so this marks the old round superseded without touching its `.md`.
        self.agent.record_draft(record).await;
        Ok(())
    }
}

/// The concrete [`agent_core::FleetApprover`] (review-fleet C17): the approve→post tail.
/// On `approve`, it looks the persisted draft up by `review_id` (resumable from C14), and
/// unless it is already posted, posts the rendered `.md` to the draft's repo's OPERATIONAL
/// forge and persists `status = "posted"` — the idempotency key. Nothing posts without an
/// explicit `approve`; the model's own in-loop forge stays read-only.
#[cfg(all(feature = "review", feature = "fleet"))]
struct EngineApprover {
    agent: Arc<Agent>,
    /// The roster the control plane serves — used to resolve the draft's repo → its row →
    /// its operational forge.
    roster: Arc<dyn agent_core::FleetRegistry>,
    /// Persisted history: the draft lookup by id + the (eventually-consistent) `status`
    /// used only as a cheap early-out. The AUTHORITATIVE idempotency guard is `post_lease`.
    history: Arc<dyn agent_core::FleetHistory>,
    /// The durable, read-your-writes, cross-process compare-and-set that makes the forge
    /// post idempotent on `review_id` (review-fleet C17). Checked immediately before the
    /// post: exactly one concurrent/repeated approve acquires the lease and posts.
    post_lease: Arc<dyn agent_core::FleetPostLease>,
    /// The fleet workspace root every draft path must resolve under (`[review_fleet] root`).
    /// Mandatory — approve reads the persisted (untrusted) `draft_path` under it via
    /// [`read_confined_body`], so like the reader/editor the approver is only wired when a root
    /// is configured (round8-2; previously it read the path unconfined when the root was unset).
    fleet_root: PathBuf,
}

/// What an approve should do, decided purely from the looked-up draft + the current roster
/// (review-fleet C17). Split out so the decision — not-found, the idempotent already-posted
/// short-circuit, and repo→row resolution — is table-testable without a forge or a store.
#[cfg(all(feature = "review", feature = "fleet"))]
#[derive(Debug)]
enum ApprovePlan {
    NotFound,
    AlreadyPosted,
    /// A human skipped this draft: it is never posted.
    Skipped,
    /// Boxed: the resolved draft + row dwarf the unit variants (clippy `large_enum_variant`).
    Post(Box<PostPlan>),
}

/// The resolved inputs for a post: which draft to post, and the row whose forge posts it.
#[cfg(all(feature = "review", feature = "fleet"))]
#[derive(Debug)]
struct PostPlan {
    record: agent_core::ReviewDraftRecord,
    row: agent_core::FleetSession,
}

/// Record the tenant + repo on a `fleet.*` span, each only when it passes `safe_segment`
/// (defense in depth — the row is validated config, but a label/attribute value is never
/// stamped unchecked). PR is recorded by the caller (a `u64`, always valid).
#[cfg(all(feature = "review", feature = "fleet"))]
fn record_fleet_span(span: &tracing::Span, user: &str, repo: &str) {
    if agent_core::safe_segment(user) {
        span.record("tenant", user);
    }
    if agent_core::safe_segment(repo) {
        span.record("repo", repo);
    }
}

/// Tick `agent_fleet_approvals_total{outcome,user,repo}` for one approval, when both
/// segments are `safe_segment`-valid (a malformed value records nothing, never a poisoned
/// series). Best-effort observability — never on the approval's path.
#[cfg(all(feature = "review", feature = "fleet"))]
fn record_fleet_approval(metrics: &Metrics, user: &str, repo: &str, outcome: &str) {
    if agent_core::safe_segment(user) && agent_core::safe_segment(repo) {
        metrics.for_fleet(user, repo).on_approval(outcome);
    }
}

/// Turn a failed forge post into an error the approver can act on. The forge
/// layer reports only the status (never the body, which can echo the request), and
/// `agent_core::forge_refusal_status` reads it back. A refusal the operator must fix
/// (credential, permission, visibility, a PR the forge won't review) becomes a
/// `forge refused …` error, which the gRPC bridge maps to FAILED_PRECONDITION.
/// Anything else (a rate limit, a timeout, a 5xx) is returned unchanged.
#[cfg(all(feature = "review", feature = "fleet"))]
fn post_failure(e: agent_core::Error, pr: u64) -> agent_core::Error {
    let (code, why) = match agent_core::forge_refusal_status(&e) {
        Some(c @ 401) => (
            c,
            "its credential was rejected (expired or revoked), so refresh it",
        ),
        Some(c @ 403) => (
            c,
            "its credential can't write PR reviews. It needs write access to pull \
             requests (on a GitHub App, set Pull requests to Read and write, then \
             accept the new permissions on the installation)",
        ),
        Some(c @ 404) => (c, "the PR or repo isn't visible to its credential"),
        Some(c @ 422) => (c, "it rejected the review (the PR may be closed or locked)"),
        _ => return e,
    };
    agent_core::Error::Fleet(format!(
        "forge refused to post the review of PR #{pr} (http {code}): {why}"
    ))
}

#[cfg(all(feature = "review", feature = "fleet"))]
fn plan_approve(
    record: Option<agent_core::ReviewDraftRecord>,
    rows: &[agent_core::FleetSession],
) -> agent_core::Result<ApprovePlan> {
    let Some(record) = record else {
        return Ok(ApprovePlan::NotFound);
    };
    // Idempotency: a draft already posted is a no-op (newest-by-ts `status` is the key).
    if record.status == agent_core::draft_status::POSTED {
        return Ok(ApprovePlan::AlreadyPosted);
    }
    // A skipped draft is never posted. (The post lease also stops it, before this status
    // has flushed: a skip commits the lease.)
    if record.status == agent_core::draft_status::SKIPPED {
        return Ok(ApprovePlan::Skipped);
    }
    // Resolve the roster row whose repo this draft belongs to → its operational forge.
    // Prefer an enabled row (the live reviewer) but accept any row for the repo; a draft
    // whose repo has no row at all (deleted after drafting) is a misconfiguration we
    // surface, not a silent skip. This is NOT prefixed `not found` — it maps to
    // InvalidArgument (a bad/stale request), distinct from an absent draft.
    let row = rows
        .iter()
        .find(|r| r.repo == record.repo && r.enabled)
        .or_else(|| rows.iter().find(|r| r.repo == record.repo))
        .cloned()
        .ok_or_else(|| {
            agent_core::Error::Fleet(format!(
                "no roster row for the draft's repo {:?} (deleted after drafting?)",
                record.repo
            ))
        })?;
    Ok(ApprovePlan::Post(Box::new(PostPlan { record, row })))
}

/// What a skip should do, decided purely from the looked-up draft: `Ok(record)` to go on
/// and claim the post lease, `Err(outcome)` when there is nothing to skip.
#[cfg(all(feature = "review", feature = "fleet"))]
fn plan_skip(
    record: Option<agent_core::ReviewDraftRecord>,
) -> std::result::Result<agent_core::ReviewDraftRecord, agent_core::SkipOutcome> {
    use agent_core::{draft_status, SkipOutcome};
    match record {
        None => Err(SkipOutcome::NotFound),
        Some(r) if r.status == draft_status::POSTED => Err(SkipOutcome::AlreadyPosted),
        Some(r) if r.status == draft_status::SKIPPED => Err(SkipOutcome::AlreadySkipped),
        // drafted, superseded, approved (a post that failed or is in flight: the lease
        // decides), or anything else.
        Some(r) => Ok(r),
    }
}

/// Close `review_id`'s post lease for a skip, returning the `skipped` record to persist.
/// The lease is the guard Approve uses, so exactly one of a racing skip and approve wins,
/// and once a skip has committed it every later approve stands down even before the
/// `skipped` status reaches the (eventually-consistent) history. A held lease means a post
/// is in flight: the draft is reported posted and not skipped.
#[cfg(all(feature = "review", feature = "fleet"))]
async fn skip_with_lease(
    lease: &dyn agent_core::FleetPostLease,
    record: agent_core::ReviewDraftRecord,
    skipped_by: Option<&str>,
) -> agent_core::Result<(
    agent_core::SkipOutcome,
    Option<agent_core::ReviewDraftRecord>,
)> {
    match lease.acquire(&record.review_id).await? {
        agent_core::PostLease::Acquired => {}
        agent_core::PostLease::AlreadyPosted | agent_core::PostLease::Held => {
            return Ok((agent_core::SkipOutcome::AlreadyPosted, None));
        }
    }
    // Best-effort, like approve: a lease left `held` still makes every approve stand down.
    if let Err(e) = lease.commit(&record.review_id).await {
        tracing::warn!(review_id = %record.review_id, error = %e,
            "skip: committing the post lease failed (soft; the held lease still blocks a post)");
    }
    // Who decided, in the same column as an approval (S19).
    let skipped = status_row(&record, agent_core::draft_status::SKIPPED, skipped_by);
    Ok((agent_core::SkipOutcome::Skipped, Some(skipped)))
}

/// What an approval posts: its own `post` choice, else the row's, composed from the
/// draft's full body and its short versions. Returns the version asked for and the comment.
#[cfg(all(feature = "review", feature = "fleet"))]
fn compose_post(
    post: Option<agent_core::PostVersion>,
    row: &agent_core::FleetSession,
    body: &str,
    record: &agent_core::ReviewDraftRecord,
) -> (agent_core::PostVersion, agent_review::post::PostBody) {
    let asked = post.unwrap_or_else(|| row.post_version());
    let composed = agent_review::post::post_body(asked, body, &record.condensed, &record.one_line);
    (asked, composed)
}

/// A later row of a review (posted, skipped): a copy of the drafted record with the new
/// `status` and who decided. Everything else, including the drafting time and the
/// condensed and one-line reviews, carries over unchanged.
#[cfg(all(feature = "review", feature = "fleet"))]
fn status_row(
    record: &agent_core::ReviewDraftRecord,
    status: &str,
    by: Option<&str>,
) -> agent_core::ReviewDraftRecord {
    agent_core::ReviewDraftRecord {
        status: status.to_string(),
        approved_by: by.unwrap_or_default().to_string(),
        ..record.clone()
    }
}

/// What [`post_with_lease`] did with one approve's forge post.
#[cfg(all(feature = "review", feature = "fleet"))]
#[derive(Debug)]
enum PostAttempt<T> {
    /// Posted, and the lease committed (best-effort).
    Posted(T),
    /// Another approve posted, or is posting: nothing was sent.
    Already,
    /// The forge post failed: the lease is released so a later approve can retry, and
    /// the error is the operator-facing one from [`post_failure`].
    Failed(agent_core::Error),
}

/// Take `review_id`'s post lease, run `post`, then commit the lease, or release it when
/// the post failed. The lease is acquired immediately before the (irreversible) post.
#[cfg(all(feature = "review", feature = "fleet"))]
async fn post_with_lease<T>(
    lease: &dyn agent_core::FleetPostLease,
    review_id: &str,
    pr: u64,
    post: impl std::future::Future<Output = agent_core::Result<T>>,
) -> agent_core::Result<PostAttempt<T>> {
    match lease.acquire(review_id).await? {
        agent_core::PostLease::Acquired => {}
        agent_core::PostLease::AlreadyPosted | agent_core::PostLease::Held => {
            return Ok(PostAttempt::Already);
        }
    }
    match post.await {
        Ok(posted) => {
            // Best-effort: a post that succeeded but whose commit fails still dedups (a
            // leftover `held` lease makes the next approve stand down as AlreadyPosted),
            // so a commit failure must not fail the (already-succeeded) approve.
            if let Err(e) = lease.commit(review_id).await {
                tracing::warn!(review_id, error = %e,
                    "approve: committing the post lease failed after a successful post (soft)");
            }
            Ok(PostAttempt::Posted(posted))
        }
        Err(e) => {
            tracing::warn!(review_id, pr, error = %e,
                "approve: posting the review to the forge failed");
            if let Err(re) = lease.release(review_id).await {
                tracing::warn!(review_id, error = %re,
                    "approve: releasing the post lease after a failed post failed (soft)");
            }
            Ok(PostAttempt::Failed(post_failure(e, pr)))
        }
    }
}

#[cfg(all(feature = "review", feature = "fleet"))]
#[async_trait::async_trait]
impl agent_core::FleetApprover for EngineApprover {
    async fn skip(
        &self,
        review_id: &str,
        skipped_by: Option<&str>,
    ) -> agent_core::Result<agent_core::SkipOutcome> {
        let span = tracing::info_span!("fleet.skip", outcome = tracing::field::Empty);
        let sp = span.clone();
        async move {
            // Bound query arg — `review_id` is untrusted wire input, never a path.
            let record = match plan_skip(self.history.draft_by_id(review_id).await?) {
                Ok(r) => r,
                Err(outcome) => {
                    sp.record("outcome", format!("{outcome:?}").as_str());
                    return Ok(outcome);
                }
            };
            let (outcome, persist) =
                skip_with_lease(self.post_lease.as_ref(), record, skipped_by).await?;
            if let Some(skipped) = persist {
                self.agent.record_draft(skipped).await;
            }
            sp.record("outcome", format!("{outcome:?}").as_str());
            Ok(outcome)
        }
        .instrument(span)
        .await
    }

    async fn approve(
        &self,
        review_id: &str,
        approved_by: Option<&str>,
        post: Option<agent_core::PostVersion>,
    ) -> agent_core::Result<agent_core::ApproveOutcome> {
        // C19 observability: a `fleet.approve` span carrying tenant/repo/pr/outcome as
        // attributes (pr is never a metric label), and the per-`(user,repo)` approval
        // counter. Values are threaded explicitly from the resolved row (no ambient
        // identity on this path) and re-validated before they are stamped.
        let span = tracing::info_span!(
            "fleet.approve",
            tenant = tracing::field::Empty,
            repo = tracing::field::Empty,
            pr = tracing::field::Empty,
            outcome = tracing::field::Empty,
            post = tracing::field::Empty,
        );
        let sp = span.clone();
        async move {
            // Look the draft up by id (bound query arg — `review_id` is untrusted wire input,
            // never a path) and read the current roster, then decide purely.
            let record = self.history.draft_by_id(review_id).await?;
            let rows = self.roster.list().await?;
            // The draft's repo (when a draft resolved), so an already-posted/absent outcome
            // can still attribute to the owning row where one exists.
            let draft_repo = record.as_ref().map(|r| r.repo.clone());
            let (record, row) = match plan_approve(record, &rows)? {
                ApprovePlan::NotFound => {
                    // No draft resolved ⇒ no `(user, repo)` tenant to attribute; the outcome
                    // rides the span only (per-trace, no metric series).
                    sp.record("outcome", "notfound");
                    return Ok(agent_core::ApproveOutcome::NotFound);
                }
                ApprovePlan::AlreadyPosted => {
                    sp.record("outcome", "already");
                    if let Some(r) = draft_repo.and_then(|rp| rows.iter().find(|r| r.repo == rp)) {
                        record_fleet_span(&sp, &r.user, &r.repo);
                        record_fleet_approval(&self.agent.metrics(), &r.user, &r.repo, "already");
                    }
                    return Ok(agent_core::ApproveOutcome::AlreadyPosted);
                }
                ApprovePlan::Skipped => {
                    sp.record("outcome", "skipped");
                    return Ok(agent_core::ApproveOutcome::Skipped);
                }
                ApprovePlan::Post(plan) => (plan.record, plan.row),
            };
            record_fleet_span(&sp, &row.user, &row.repo);
            sp.record("pr", record.pr_number);

            // Build the row's OPERATIONAL forge (the one that writes — the model's in-loop forge
            // stays read-only) and read the draft rendered + persisted at `drafted`. The body is
            // already redacted (redaction happened at render time, C13); `draft_path` is a
            // server-generated path under the confined session workspace.
            let forge = crate::build_session_forge_async(&row)
                .await
                .map_err(|e| {
                    agent_core::Error::Fleet(format!(
                        "approve: cannot build forge for {:?}: {e}",
                        row.repo
                    ))
                })?
                .ok_or_else(|| {
                    agent_core::Error::Fleet(format!(
                    "approve: row for {:?} has no forge backend configured — nothing to post to",
                    row.repo
                ))
                })?;
            // Defense-in-depth (CLAUDE.md — the persisted `draft_path` is untrusted): confine
            // it under the fleet root before reading, and cap the bytes. The renderer already
            // caps the body at `MAX_DRAFT_BYTES` (64_000) ≪ the read cap, so a legitimate draft
            // is read whole; a tampered/oversized file is bounded rather than posted in full.
            // The root is mandatory (round8-2) — the read is always confined.
            let (body, _truncated) =
                read_confined_body(&self.fleet_root, &record.draft_path, MAX_REVIEW_BODY_BYTES)
                    .await
                    .map_err(|e| agent_core::Error::Fleet(format!("approve: {e}")))?;
            // Post the edited short versions, if any (and record them on the posted row).
            let mut record = record;
            overlay_sidecar(&self.fleet_root, &mut record).await;

            // The authoritative idempotency guard (review-fleet C17). The `plan_approve`
            // short-circuit above reads `status` from the eventually-consistent telemetry
            // funnel, so it CANNOT prevent a double post on its own: two concurrent approves,
            // or a re-approve inside the flush window, both see `drafted`. The lease is a
            // durable, read-your-writes, cross-process compare-and-set — exactly one caller
            // acquires it and posts; the rest stand down.
            //
            // Post as a review COMMENT — the fleet advises; a human decides approve/merge.
            // The future does nothing until `post_with_lease` awaits it, after the lease.
            // What to post: this approval's choice, else the row's. A missing short version
            // falls back (to the condensed, then the full review), logged.
            let (asked, composed) = compose_post(post, &row, &body, &record);
            sp.record("post", composed.posted.as_str());
            if let Some(why) = composed.fallback {
                tracing::info!(
                    review_id,
                    asked = asked.as_str(),
                    posted = composed.posted.as_str(),
                    post_fallback = why,
                    "approve: the asked-for version is empty; posting another"
                );
            }
            let post = forge.review_pr(
                record.pr_number,
                agent_core::ReviewVerdict::Comment,
                &composed.text,
            );
            let comment = match post_with_lease(
                &*self.post_lease,
                review_id,
                record.pr_number,
                post,
            )
            .await?
            {
                PostAttempt::Posted(c) => c,
                // Already posted, or another approve is mid-post — an idempotent no-op.
                // Never post a second comment.
                PostAttempt::Already => {
                    sp.record("outcome", "already");
                    record_fleet_approval(&self.agent.metrics(), &row.user, &row.repo, "already");
                    return Ok(agent_core::ApproveOutcome::AlreadyPosted);
                }
                PostAttempt::Failed(e) => {
                    sp.record("outcome", "post_failed");
                    record_fleet_approval(
                        &self.agent.metrics(),
                        &row.user,
                        &row.repo,
                        "post_failed",
                    );
                    return Err(e);
                }
            };

            // Also persist status=posted through the history funnel — feeds the cheap
            // `plan_approve` early-out, the C16 head-oid dedup, and the operator's history.
            // Who approved it (S19); `requested_by` rides over from the drafted row.
            let posted = status_row(&record, agent_core::draft_status::POSTED, approved_by);
            self.agent.record_draft(posted).await;

            // C18 progress feed (config C37): announce the posted review to the row's progress
            // channels. Announce-only + soft-fail — a post failure never affects the approve
            // outcome. A legacy row (empty `transport_id`) or no transport registry posts
            // nowhere.
            let url = comment.url;
            // The successful approval: one per `(user, repo)`, and the span's terminal outcome.
            record_fleet_approval(&self.agent.metrics(), &row.user, &row.repo, "posted");
            sp.record("outcome", "posted");
            if let Some(progress) = self.agent.fleet_progress() {
                progress
                    .announce(
                        &row.transport_id,
                        agent_core::FleetProgressEvent::Posted {
                            user: row.user.clone(),
                            repo: row.repo.clone(),
                            pr: record.pr_number,
                            url: url.clone(),
                        },
                    )
                    .await;
            }

            Ok(agent_core::ApproveOutcome::Posted { url })
        }
        .instrument(span)
        .await
    }
}

/// Cap on the bytes a draft-body read returns. Well above the renderer's `MAX_DRAFT_BYTES`
/// (64_000, review-fleet C13) so a legitimate draft is never truncated, while a tampered or
/// oversized `.md` on disk stays bounded — the model AND the persisted store are untrusted, so
/// a hostile `draft_path`/file size must not let a read allocate without bound.
const MAX_REVIEW_BODY_BYTES: usize = 256 * 1024;

/// Resolve a persisted (server-minted, but untrusted — CLAUDE.md "every provider/server
/// value") `draft_path` to a real path safe to read/write: reduce it to a path relative to the
/// fleet root, then run it through [`agent_core::confine`] (canonicalize + symlink-escape guard)
/// — a path not under the root, or escaping it via a symlink, is refused. The root is
/// **mandatory** (`&Path`, never optional): the reader, the editor, AND the approver all confine
/// identically, so no draft read/write is ever performed unconfined (the approver used to skip
/// confinement when no root was configured — round8-2). Pure over the real filesystem so the
/// confine logic is table-testable with a `tempdir`.
fn confine_draft_path(fleet_root: &Path, draft_path: &str) -> agent_core::Result<PathBuf> {
    // `resolve_within`/`confine` reject absolute paths, so reduce the stored absolute path to one
    // relative to the root first; a path outside the root fails here.
    let rel = Path::new(draft_path)
        .strip_prefix(fleet_root)
        .map_err(|_| {
            agent_core::Error::Fleet(format!(
                "draft path is not under the fleet root: {draft_path:?}"
            ))
        })?;
    agent_core::confine(fleet_root, &rel.to_string_lossy()).map_err(agent_core::Error::Fleet)
}

/// Read a persisted draft's `.md` body from its (server-minted, but untrusted) `draft_path`,
/// confined under the fleet root via [`confine_draft_path`] and byte-capped. Returns
/// `(body, truncated)` — `truncated` is set when the on-disk file exceeded `cap` (the returned
/// body is then the capped prefix).
async fn read_confined_body(
    fleet_root: &Path,
    draft_path: &str,
    cap: usize,
) -> agent_core::Result<(String, bool)> {
    let safe = confine_draft_path(fleet_root, draft_path)?;
    let bytes = tokio::fs::read(&safe)
        .await
        .map_err(|e| agent_core::Error::Fleet(format!("cannot read draft {draft_path:?}: {e}")))?;
    let truncated = bytes.len() > cap;
    let end = bytes.len().min(cap);
    // Cut at the cap; `from_utf8_lossy` tolerates a multibyte codepoint split at the boundary.
    let body = String::from_utf8_lossy(&bytes[..end]).into_owned();
    Ok((body, truncated))
}

/// Reads a persisted draft's rendered markdown body by id for the operator surfaces
/// (review-fleet C14, `GetReview`). Looks the record up in the persisted history (bound query
/// arg — `review_id` is untrusted wire input, never a path), then reads the body from the
/// record's own `draft_path` via [`read_confined_body`] (confined under the fleet root, capped).
struct EngineDraftReader {
    history: Arc<dyn agent_core::FleetHistory>,
    /// The fleet workspace root every draft path must resolve under (`[review_fleet] root`).
    fleet_root: PathBuf,
}

#[async_trait::async_trait]
impl agent_core::FleetDraftReader for EngineDraftReader {
    async fn read_body(
        &self,
        review_id: &str,
    ) -> agent_core::Result<Option<agent_core::DraftBody>> {
        let Some(record) = self.history.draft_by_id(review_id).await? else {
            return Ok(None);
        };
        // A draft minted under a *different* fleet root (e.g. an earlier run with a different
        // `[review_fleet] root`) is still listed by `ListReviews` — which returns every persisted
        // row regardless of root — but its `.md` body lives outside this instance's workspace and
        // is not readable here. Treat that as "no draft for this instance" (→ `NotFound`) rather
        // than surfacing the confine mismatch as a hard `INVALID_ARGUMENT`, so the operator sees a
        // clean empty state instead of an error. `starts_with` is a path-component (not string)
        // prefix check; `read_confined_body`'s `confine` below still fails closed on a symlink
        // escape from *within* the root.
        if !Path::new(&record.draft_path).starts_with(&self.fleet_root) {
            return Ok(None);
        }
        let (body, truncated) =
            read_confined_body(&self.fleet_root, &record.draft_path, MAX_REVIEW_BODY_BYTES).await?;
        let mut record = record;
        let condensed_stale = overlay_sidecar(&self.fleet_root, &mut record).await;
        Ok(Some(agent_core::DraftBody {
            record,
            body,
            truncated,
            condensed_stale,
        }))
    }
}

/// Cap on the bytes an UpdateReview edit may write. Mirrors the renderer's `MAX_DRAFT_BYTES`
/// (64_000, review-fleet C13): the draft the renderer produces is capped at this, and the
/// edited body is what a later Approve posts, so an over-cap edit is rejected (fail closed —
/// the `body` is untrusted wire input, and a huge write would diverge from what can be posted).
const MAX_EDIT_BODY_BYTES: usize = 64_000;

/// The edited short versions of a draft, kept in a sidecar file next to its `.md`
/// (`<draft>.md.short.json`). Edits are files, like the body, so a read straight after a
/// save sees it (the history is eventually consistent). The sidecar wins over the record.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ShortVersions {
    #[serde(default)]
    condensed: String,
    #[serde(default)]
    one_line: String,
    #[serde(default)]
    condensed_stale: bool,
}

/// Cap on a sidecar's bytes: an edited condensed review plus the one line, with room.
const MAX_SIDECAR_BYTES: usize = 4 * agent_core::MAX_EDIT_CONDENSED_BYTES;

fn sidecar_path(draft_path: &str) -> String {
    format!("{draft_path}.short.json")
}

/// The draft's sidecar, or `None` when there is none. Confined like the draft and capped;
/// an unreadable or malformed one is logged and ignored (the record's versions stand).
async fn read_sidecar(fleet_root: &Path, draft_path: &str) -> Option<ShortVersions> {
    let safe = confine_draft_path(fleet_root, &sidecar_path(draft_path)).ok()?;
    let bytes = match tokio::fs::read(&safe).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(error = %e, "draft sidecar unreadable; using the recorded versions");
            return None;
        }
    };
    if bytes.len() > MAX_SIDECAR_BYTES {
        tracing::warn!(bytes = bytes.len(), "draft sidecar over its cap; ignored");
        return None;
    }
    match serde_json::from_slice::<ShortVersions>(&bytes) {
        // Hold a read to the contract an edit is held to.
        Ok(v) => {
            let as_edit = agent_core::DraftEdit {
                condensed: Some(v.condensed.clone()),
                one_line: Some(v.one_line.clone()),
                ..Default::default()
            };
            match as_edit.validate() {
                Ok(()) => Some(v),
                Err(e) => {
                    tracing::warn!(error = %e, "draft sidecar out of contract; ignored");
                    None
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "draft sidecar malformed; ignored");
            None
        }
    }
}

/// Lay a draft's sidecar over its record: the edited short versions replace the recorded
/// ones. Returns the condensed-stale flag.
async fn overlay_sidecar(fleet_root: &Path, record: &mut agent_core::ReviewDraftRecord) -> bool {
    match read_sidecar(fleet_root, &record.draft_path).await {
        Some(v) => {
            record.condensed = v.condensed;
            record.one_line = v.one_line;
            v.condensed_stale
        }
        None => false,
    }
}

/// Rewrites a persisted draft's `.md` body by id for the portal's edit (review-fleet C14).
/// Looks the record up in the persisted history (bound query arg — `review_id` is untrusted wire
/// input, never a path), rejects a `posted`/`approved` draft (locked) and an over-cap body, then
/// writes to the record's own `draft_path` confined under the fleet root. Editing never posts.
struct EngineDraftEditor {
    history: Arc<dyn agent_core::FleetHistory>,
    /// The fleet workspace root every draft path must resolve under (`[review_fleet] root`).
    fleet_root: PathBuf,
    /// One save at a time: the body check and the writes are one step (in this process).
    lock: tokio::sync::Mutex<()>,
}

#[async_trait::async_trait]
impl agent_core::FleetDraftEditor for EngineDraftEditor {
    async fn update(
        &self,
        review_id: &str,
        edit: &agent_core::DraftEdit,
    ) -> agent_core::Result<agent_core::UpdateOutcome> {
        // Reject an over-cap body or a malformed short version up front (untrusted wire
        // input) before any lookup or write.
        if edit.body.len() > MAX_EDIT_BODY_BYTES {
            return Err(agent_core::Error::Fleet(format!(
                "edit body is {} bytes, over the {MAX_EDIT_BODY_BYTES}-byte cap",
                edit.body.len()
            )));
        }
        edit.validate()?;
        let Some(record) = self.history.draft_by_id(review_id).await? else {
            return Ok(agent_core::UpdateOutcome::NotFound);
        };
        // A draft minted under a *different* fleet root is still listed by `ListReviews` (which
        // returns every persisted row regardless of root) but its `.md` lives outside this
        // instance's workspace. Mirror `EngineDraftReader::read_body` (CH5): return `NotFound`
        // (a clean empty state) rather than the hard confine error `confine_draft_path` would
        // raise below — so the write path is consistent with the read path. Takes precedence over
        // the status gate: a cross-root draft isn't ours to lock or edit. `starts_with` is a
        // path-component prefix check; `confine_draft_path` below still fails closed on a symlink
        // escape from *within* the root.
        if !Path::new(&record.draft_path).starts_with(&self.fleet_root) {
            return Ok(agent_core::UpdateOutcome::NotFound);
        }
        // A posted/approved draft is locked — an edit would diverge from what was posted. A
        // skipped draft is final too (it is never posted), as the portal's editor already treats it.
        if record.status == agent_core::draft_status::POSTED
            || record.status == agent_core::draft_status::APPROVED
            || record.status == agent_core::draft_status::SKIPPED
        {
            return Ok(agent_core::UpdateOutcome::Locked {
                status: record.status,
            });
        }
        let _one_at_a_time = self.lock.lock().await;
        // The body as a reader sees it, so its hash matches `GetReviewReply.body_sha256`.
        let (current, _) =
            read_confined_body(&self.fleet_root, &record.draft_path, MAX_REVIEW_BODY_BYTES).await?;
        if !edit.expected_body_sha256.is_empty()
            && edit.expected_body_sha256 != agent_core::body_sha256(&current)
        {
            return Ok(agent_core::UpdateOutcome::Conflict);
        }
        let mut record = record;
        let was_stale = overlay_sidecar(&self.fleet_root, &mut record).await;
        let (old_condensed, old_one_line) = (record.condensed.clone(), record.one_line.clone());
        let body_changed = edit.body != current;
        if let Some(c) = &edit.condensed {
            record.condensed = c.clone();
        }
        if let Some(o) = &edit.one_line {
            record.one_line = o.clone();
        }
        let short_changed = record.condensed != old_condensed || record.one_line != old_one_line;
        let condensed_stale = edit_staleness(
            was_stale,
            body_changed,
            edit.condensed.is_some(),
            &record.condensed,
        );

        // The sidecar first, then the body: if the body write fails, the body (and so its
        // hash) is unchanged, and the same save can simply be retried. (A stale flag set
        // ahead of a failed body write is cleared by the retry or the next condensed edit.)
        if short_changed || condensed_stale != was_stale {
            let side = ShortVersions {
                condensed: record.condensed.clone(),
                one_line: record.one_line.clone(),
                condensed_stale,
            };
            let side_path = sidecar_path(&record.draft_path);
            let safe = confine_draft_path(&self.fleet_root, &side_path)?;
            // A temp name unique to this process and save, so two writers never share one.
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = confine_draft_path(
                &self.fleet_root,
                &format!("{side_path}.{}.{n}.tmp", std::process::id()),
            )?;
            let json = serde_json::to_vec(&side)
                .map_err(|e| agent_core::Error::Fleet(format!("draft sidecar: {e}")))?;
            // Write then rename, so a reader (Approve) never sees a half-written sidecar.
            tokio::fs::write(&tmp, json).await.map_err(|e| {
                agent_core::Error::Fleet(format!("cannot write draft sidecar: {e}"))
            })?;
            tokio::fs::rename(&tmp, &safe).await.map_err(|e| {
                agent_core::Error::Fleet(format!("cannot write draft sidecar: {e}"))
            })?;
        }
        if body_changed {
            let safe = confine_draft_path(&self.fleet_root, &record.draft_path)?;
            tokio::fs::write(&safe, edit.body.as_bytes())
                .await
                .map_err(|e| {
                    agent_core::Error::Fleet(format!(
                        "cannot write draft {:?}: {e}",
                        record.draft_path
                    ))
                })?;
        }
        // No history row here: it would carry `status` from a read that may predate a post or
        // skip still in flight (the history is eventually consistent), and land newer than it,
        // reverting the status. The sidecar is the record of an edit until Approve, which lays
        // it over the record, so the posted row carries the edited versions.
        Ok(agent_core::UpdateOutcome::Updated { condensed_stale })
    }
}

/// Whether the condensed review may no longer match the body after an edit: editing it
/// clears the flag; changing the body sets it, when there is a condensed review to go stale;
/// anything else keeps it.
fn edit_staleness(was: bool, body_changed: bool, condensed_edited: bool, condensed: &str) -> bool {
    if condensed_edited {
        false
    } else if body_changed && !condensed.is_empty() {
        true
    } else {
        was
    }
}

impl Agent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        tools: ToolRegistry,
        memory: Arc<dyn MemoryStore>,
        context: Arc<dyn ContextStrategy>,
        policy: Arc<dyn Policy>,
        metrics: Metrics,
        settings: Settings,
    ) -> Self {
        let events = Arc::new(crate::SessionEventsRegistry::new(settings.context_window));
        Self {
            provider,
            tools,
            memory,
            context,
            policy,
            metrics,
            settings,
            events,
            search: None,
            ast: None,
            repo: None,
            llm_pool: None,
            task_classifier: None,
            dimension_store: None,
            prompt_store: None,
            config_store: None,
            provider_registry: None,
            fleet_registry: None,
            fleet_tenants: None,
            fleet_post_lease: None,
            role_registry: None,
            forge_registry: None,
            transport_registry: None,
            github_install_registry: None,
            #[cfg(feature = "theme-store")]
            theme_book: None,
            github_install_onboarding: None,
            github_install_lifecycle: None,
            github_webhook_secret: None,
            fleet_history: None,
            system_fragments: agent_context::system_fragments::SystemFragments::defaults(),
            metrics_proxy: None,
            review_collector: None,
            scanner: None,
            verifier: None,
            verifier_enforce: false,
            tokenizer: None,
            web: None,
            web_search: None,
            sandbox: None,
            pty: None,
            forge: None,
            tasks: None,
            lsp: None,
            episodic: None,
            semantic: None,
            embedder: None,
            #[cfg(feature = "structured")]
            validator: None,
            #[cfg(feature = "session")]
            session_store: None,
            #[cfg(feature = "reference")]
            reference: None,
            #[cfg(feature = "reference")]
            reference_budget: 0,
            hooks: agent_core::HookRegistry::new(),
            #[cfg(feature = "session")]
            auto_checkpoint: false,
            #[cfg(feature = "scheduler")]
            scheduler: None,
            digests: None,
            distill_tokens: (512, 256),
            distill_kinds: (true, true),
            distill_provider: None,
            campaign_planner_provider: None,
            campaign_worker_provider: None,
            graph: None,
            fleet_review_factory: None,
            fleet_indexer: None,
        }
    }

    /// Attach the digest ledger + distiller budgets (cognition-graph 02): every
    /// delivered response gets background-summarized into `store`.
    pub fn with_digests(
        mut self,
        store: Arc<dyn agent_core::DigestStore>,
        summary_max_tokens: u32,
        facts_max_tokens: u32,
    ) -> Self {
        self.digests = Some(store);
        self.distill_tokens = (summary_max_tokens, facts_max_tokens);
        self
    }

    /// Attach the cognition-graph document store (cognition-graph 04).
    pub fn with_graph(mut self, store: Arc<dyn agent_core::GraphStore>) -> Self {
        self.graph = Some(store);
        self
    }

    /// Attach the per-row fleet review-context factory (review-fleet multi-repo grounding):
    /// with one set, `--serve-fleet` grounds each roster row against its own repo + forge
    /// (see [`Self::fleet_review_factory`]).
    pub fn with_fleet_review_factory(
        mut self,
        factory: Arc<dyn agent_core::FleetReviewFactory>,
    ) -> Self {
        self.fleet_review_factory = Some(factory);
        self
    }

    /// Attach the per-row repo indexer (review-graph 5a); see [`Self::fleet_indexer`].
    pub fn with_fleet_indexer(mut self, indexer: Arc<dyn agent_core::FleetIndexer>) -> Self {
        self.fleet_indexer = Some(indexer);
        self
    }

    /// Restrict which distill kinds run (cognition-graph 04: with a non-empty
    /// graph, a kind runs only if its background node exists).
    pub fn with_distill_kinds(mut self, summary: bool, facts: bool) -> Self {
        self.distill_kinds = (summary, facts);
        self
    }

    /// Route the distiller's summary/facts calls to a dedicated provider
    /// (`[digest] provider` — role routing).
    pub fn with_distill_provider(mut self, p: Arc<dyn LlmProvider>) -> Self {
        self.distill_provider = Some(p);
        self
    }

    /// Route the campaign planner's decision calls to a dedicated provider
    /// (`[campaign] planner_model` — role routing, docs/design/campaigns 03).
    pub fn with_campaign_planner_provider(mut self, p: Arc<dyn LlmProvider>) -> Self {
        self.campaign_planner_provider = Some(p);
        self
    }

    /// The provider the campaign planner asks: the `[campaign] planner_model`
    /// override when one is pinned, else the main provider (same metrics
    /// decorator, same route hints as the loop).
    pub fn campaign_planner_provider(&self) -> Arc<dyn LlmProvider> {
        self.campaign_planner_provider
            .clone()
            .unwrap_or_else(|| self.provider.clone())
    }

    /// Route the campaign worker's implement sessions to a dedicated provider
    /// (`[campaign] worker_model`, CP-06b).
    pub fn with_campaign_worker_provider(mut self, p: Arc<dyn LlmProvider>) -> Self {
        self.campaign_worker_provider = Some(p);
        self
    }

    /// The provider a campaign worker session runs on: the `[campaign]
    /// worker_model` override when one is pinned, else the main provider.
    pub fn campaign_worker_provider(&self) -> Arc<dyn LlmProvider> {
        self.campaign_worker_provider
            .clone()
            .unwrap_or_else(|| self.provider.clone())
    }

    /// Attach the in-memory scheduler (Tier-0, parity spec 28).
    #[cfg(feature = "scheduler")]
    pub fn with_scheduler(mut self, s: Arc<agent_scheduler::LocalScheduler>) -> Self {
        self.scheduler = Some(SchedulerHandle::Local(s));
        self
    }

    /// Attach the durable, store-backed scheduler (config C2c-2): `seam` is the
    /// per-tenant-aware registry served over gRPC and behind the `schedule` tool;
    /// `driver` fans the tick over tenants. `pub(crate)` because only the builder
    /// wires it (and `StoreDriver` is a crate-internal type).
    #[cfg(feature = "scheduler-store")]
    pub(crate) fn with_scheduler_store(
        mut self,
        seam: Arc<dyn agent_core::Scheduler>,
        driver: Arc<crate::scheduler_driver::StoreDriver>,
    ) -> Self {
        self.scheduler = Some(SchedulerHandle::Store { seam, driver });
        self
    }

    /// The in-memory scheduler, if wired as Tier-0. Returns `None` for the durable
    /// store-backed variant (whose seam is a trait object — use
    /// [`Agent::scheduler_seam`]).
    #[cfg(feature = "scheduler")]
    pub fn scheduler(&self) -> Option<Arc<agent_scheduler::LocalScheduler>> {
        match &self.scheduler {
            Some(SchedulerHandle::Local(s)) => Some(s.clone()),
            _ => None,
        }
    }

    /// The scheduler's **registry** seam, for `agent --serve-scheduler`.
    ///
    /// Separate from driving jobs: `tick_with` takes the executor closure and is
    /// deliberately NOT on the `Scheduler` trait, since a job's executor is this
    /// process. So a remote client can manage the registry (schedule/list/cancel/
    /// history) but only the process that owns the scheduler can fire its jobs. For
    /// the durable variant this seam is per-tenant-aware (config C2c-2).
    #[cfg(feature = "scheduler")]
    pub fn scheduler_seam(&self) -> Option<Arc<dyn agent_core::Scheduler>> {
        match &self.scheduler {
            None => None,
            Some(SchedulerHandle::Local(s)) => Some(s.clone() as Arc<dyn agent_core::Scheduler>),
            #[cfg(feature = "scheduler-store")]
            Some(SchedulerHandle::Store { seam, .. }) => Some(seam.clone()),
        }
    }

    /// Fire every due job once, running each as a fresh headless turn.
    ///
    /// Returns how many ran. For the durable variant this fans over tenants and
    /// fires each tenant's jobs under its own identity (config C2c-2). The executor
    /// is supplied here rather than stored by the scheduler, which is what keeps
    /// agent and scheduler from owning each other.
    #[cfg(feature = "scheduler")]
    pub async fn tick_scheduler(self: &Arc<Self>) -> usize {
        match &self.scheduler {
            None => 0,
            Some(SchedulerHandle::Local(s)) => {
                // Each due job runs as a fresh headless session; clone the `Arc` into
                // the executor so the returned future owns it (no borrow of `self`).
                let this = Arc::clone(self);
                s.tick_with(move |goal| {
                    let this = Arc::clone(&this);
                    async move {
                        this.run(&goal)
                            .await
                            .map_err(|e| agent_core::Error::Scheduler(e.to_string()))
                    }
                })
                .await
            }
            #[cfg(feature = "scheduler-store")]
            Some(SchedulerHandle::Store { driver, .. }) => driver.tick(self).await,
        }
    }

    /// Checkpoint automatically after each completed turn (parity spec 19).
    #[cfg(feature = "session")]
    pub fn with_auto_checkpoint(mut self, yes: bool) -> Self {
        self.auto_checkpoint = yes;
        self
    }

    /// Attach lifecycle hooks (parity spec 22).
    pub fn with_hooks(mut self, hooks: agent_core::HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    /// Attach the composed search backend (so `--serve-search` can host it).
    pub fn with_search(mut self, search: Arc<dyn agent_core::SearchBackend>) -> Self {
        self.search = Some(search);
        self
    }

    /// Attach the composed code-graph backend (so `--serve-ast` can host it).
    pub fn with_ast(mut self, ast: Arc<dyn agent_core::AstBackend>) -> Self {
        self.ast = Some(ast);
        self
    }

    /// Attach the structured-output validator (parity spec 16).
    #[cfg(feature = "structured")]
    pub fn with_validator(mut self, validator: Arc<dyn agent_core::OutputSchema>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Run a schema-constrained completion with a bounded one-shot repair loop:
    /// attach `schema`, validate the model's JSON, and repair up to `max_repairs`
    /// times before erroring. Steers natively when the provider supports it, else
    /// injects the schema into the prompt. See `docs/components/structured-output.md`.
    #[cfg(feature = "structured")]
    pub async fn complete_structured(
        &self,
        request: agent_core::CompletionRequest,
        schema: &serde_json::Value,
        max_repairs: usize,
    ) -> anyhow::Result<serde_json::Value> {
        let validator = self
            .validator
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("structured output is not configured"))?;
        Ok(crate::structured::complete_structured(
            self.provider.as_ref(),
            validator.as_ref(),
            request,
            schema,
            max_repairs,
            &self.metrics,
        )
        .await?)
    }

    /// Attach the session-history store (parity spec 19).
    #[cfg(feature = "session")]
    pub fn with_session_store(mut self, store: Arc<dyn agent_core::SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// The session-history store, if wired (for `agent --serve-session`).
    #[cfg(feature = "session")]
    pub fn session_store(&self) -> Option<Arc<dyn agent_core::SessionStore>> {
        self.session_store.clone()
    }

    /// Checkpoint `ws` as an immutable, content-addressed entry on `session`'s
    /// current branch. See `docs/components/session.md`.
    #[cfg(feature = "session")]
    pub async fn checkpoint(
        &self,
        session: &str,
        ws: &WorkingSet,
        label: &str,
    ) -> anyhow::Result<agent_core::CheckpointId> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session history is not configured"))?;
        Ok(store.checkpoint(session, ws, label).await?)
    }

    /// Rehydrate the working set stored at a checkpoint id.
    #[cfg(feature = "session")]
    pub async fn restore_checkpoint(
        &self,
        id: &agent_core::CheckpointId,
    ) -> anyhow::Result<WorkingSet> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session history is not configured"))?;
        Ok(store.restore(id).await?)
    }

    /// The branch tree for `session` (every checkpoint reachable from a head).
    #[cfg(feature = "session")]
    pub async fn list_checkpoints(
        &self,
        session: &str,
    ) -> anyhow::Result<Vec<agent_core::CheckpointMeta>> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session history is not configured"))?;
        Ok(store.list(session).await?)
    }

    /// Attach the `@`-reference resolver + its token budget (parity spec 17).
    #[cfg(feature = "reference")]
    pub fn with_reference_resolver(
        mut self,
        resolver: Arc<dyn agent_core::ReferenceResolver>,
        budget_tokens: usize,
    ) -> Self {
        self.reference = Some(resolver);
        self.reference_budget = budget_tokens;
        self
    }

    /// The `@`-reference resolver, if wired (for `agent --serve-reference`).
    #[cfg(feature = "reference")]
    pub fn reference_resolver(&self) -> Option<Arc<dyn agent_core::ReferenceResolver>> {
        self.reference.clone()
    }

    /// Expand a prompt's `@file`/`@dir`/`@symbol`/`@url` mentions into context
    /// blocks, using the configured token budget. Returns an empty resolution when
    /// no resolver is wired, so callers can fold this in unconditionally. See
    /// `docs/components/reference.md`.
    #[cfg(feature = "reference")]
    pub async fn resolve_references(&self, prompt: &str) -> agent_core::Resolution {
        match &self.reference {
            Some(r) => r.resolve(prompt, self.reference_budget).await,
            None => agent_core::Resolution {
                blocks: vec![],
                warnings: vec![],
                blocked: false,
            },
        }
    }

    /// Attach the git backend (so `--serve-git` can host it).
    pub fn with_repo(mut self, repo: Arc<dyn agent_core::RepoBackend>) -> Self {
        self.repo = Some(repo);
        self
    }

    /// Attach the health-checked LLM pool.
    pub fn with_llm_pool(mut self, pool: Arc<dyn agent_core::LlmPool>) -> Self {
        self.llm_pool = Some(pool);
        self
    }

    /// Attach the task-mode classifier.
    pub fn with_task_classifier(mut self, c: Arc<dyn agent_core::TaskClassifier>) -> Self {
        self.task_classifier = Some(c);
        self
    }

    /// Attach the prompt-management store (docs/design/portal), so it can be hosted
    /// over gRPC. Not consumed by the loop.
    pub fn with_provider_registry(mut self, r: Arc<dyn agent_core::ProviderRegistry>) -> Self {
        self.provider_registry = Some(r);
        self
    }

    /// Attach the review-fleet roster store (review-fleet C3), so it can be hosted
    /// over gRPC (`--serve-fleet`). Not consumed by the loop.
    pub fn with_fleet_registry(mut self, r: Arc<dyn agent_core::FleetRegistry>) -> Self {
        self.fleet_registry = Some(r);
        self
    }

    /// Attach the roster's tenant discovery (a per-tenant shared store, forge-auth F6).
    pub fn with_fleet_tenants(mut self, t: Arc<dyn agent_core::FleetTenants>) -> Self {
        self.fleet_tenants = Some(t);
        self
    }

    /// Attach the approve→post idempotency lease (review-fleet C17), used by the fleet
    /// approver to post each review at most once. Not consumed by the loop.
    pub fn with_fleet_post_lease(mut self, l: Arc<dyn agent_core::FleetPostLease>) -> Self {
        self.fleet_post_lease = Some(l);
        self
    }

    /// Attach the RBAC role-card store (config C1b), so it can be hosted over gRPC
    /// (`--serve-role`). Not consumed by the loop; the control-plane gate reads the
    /// ambient catalog snapshot the builder installs from this store at startup.
    pub fn with_role_registry(mut self, r: Arc<dyn agent_core::RoleRegistry>) -> Self {
        self.role_registry = Some(r);
        self
    }

    /// Attach the forge-card store (config C36 / D1), so it can be hosted over gRPC
    /// (`--serve-forge-registry`). Not consumed by the loop; the fleet + in-loop
    /// review paths build forge clients through the kind builder, seeded by these cards.
    pub fn with_forge_registry(mut self, r: Arc<dyn agent_core::ForgeRegistry>) -> Self {
        self.forge_registry = Some(r);
        self
    }

    /// Attach the transport-card store (config C37 / D2), so it can be hosted over
    /// gRPC (`--serve-transport-registry`). Not consumed by the loop; the fleet's
    /// trigger watch + progress feed build messaging clients through the kind builder,
    /// seeded by these cards.
    pub fn with_transport_registry(mut self, r: Arc<dyn agent_core::TransportRegistry>) -> Self {
        self.transport_registry = Some(r);
        self
    }

    /// Attach the ownership-verified install onboarding backend (forge-auth F5c2), served
    /// alongside the install registry. Its `complete` is the only path that binds an
    /// installation into the `ghapp:` mint gate.
    pub fn with_github_install_onboarding(
        mut self,
        o: Arc<dyn agent_core::GithubInstallOnboarding>,
    ) -> Self {
        self.github_install_onboarding = Some(o);
        self
    }

    /// Attach the webhook-driven install lifecycle (forge-auth F6).
    pub fn with_github_install_lifecycle(
        mut self,
        l: Arc<dyn agent_core::GithubInstallLifecycle>,
    ) -> Self {
        self.github_install_lifecycle = Some(l);
        self
    }

    /// Attach the resolved GitHub webhook secret (forge-auth F6).
    pub fn with_github_webhook_secret(mut self, secret: agent_core::Secret) -> Self {
        self.github_webhook_secret = Some(secret);
        self
    }

    /// Attach the GitHub-App install-row store (forge-auth F5b), so it can be hosted
    /// over gRPC (`--serve-github-install-registry`). CRUD only: the `ghapp:` mint gate
    /// never reads it (rows are tenant-self-asserted; only the onboarding path binds), so
    /// attaching it grants no minting authority.
    pub fn with_github_install_registry(
        mut self,
        r: Arc<dyn agent_core::GithubInstallRegistry>,
    ) -> Self {
        self.github_install_registry = Some(r);
        self
    }

    /// Attach the themes store (docs/design/visual/03), so it can be hosted over gRPC
    /// (`--serve-theme`).
    #[cfg(feature = "theme-store")]
    pub fn with_theme_book(mut self, book: Arc<agent_theme::ThemeBook>) -> Self {
        self.theme_book = Some(book);
        self
    }

    /// Attach the fleet's persisted review-history reader (review-fleet C16), consulted by
    /// the fleet orchestrator for head-oid dedup + cross-round carry-forward.
    pub fn with_fleet_history(mut self, h: Arc<dyn agent_core::FleetHistory>) -> Self {
        self.fleet_history = Some(h);
        self
    }

    /// The fleet's persisted review-history reader, if wired (review-fleet C16). Read by
    /// `serve_fleet` to attach it to the orchestrator.
    pub fn fleet_history(&self) -> Option<Arc<dyn agent_core::FleetHistory>> {
        self.fleet_history.clone()
    }

    pub fn with_prompt_store(mut self, p: Arc<dyn agent_core::PromptStore>) -> Self {
        self.prompt_store = Some(p);
        self
    }

    /// Attach the config-management store (portal settings), so it can be hosted
    /// over gRPC (`agent --serve-config`). Not consumed by the loop.
    pub fn with_config_store(mut self, c: Arc<dyn agent_core::ConfigStore>) -> Self {
        self.config_store = Some(c);
        self
    }

    /// Attach the situational system-fragment resolver (docs/design/prompts/). The
    /// loop consumes this: it selects the fragments matching the current mode and
    /// injects them as a system message. A no-op resolver (the default) changes
    /// nothing.
    pub fn with_system_fragments(
        mut self,
        sf: agent_context::system_fragments::SystemFragments,
    ) -> Self {
        self.system_fragments = sf;
        self
    }

    /// Attach the metrics proxy (docs/design/portal), so it can be hosted over gRPC.
    /// Not consumed by the loop.
    pub fn with_metrics_proxy(mut self, m: Arc<dyn agent_core::MetricsProxy>) -> Self {
        self.metrics_proxy = Some(m);
        self
    }

    /// Attach the dimensional-memory store (adaptive-cognition 03).
    pub fn with_dimension_store(mut self, d: Arc<dyn agent_core::DimensionStore>) -> Self {
        self.dimension_store = Some(d);
        self
    }

    /// Attach the review fact collector.
    pub fn with_review_collector(mut self, r: Arc<dyn agent_core::ReviewCollector>) -> Self {
        self.review_collector = Some(r);
        self
    }

    /// Run a single goal to completion (one-shot): open a session and send it.
    pub async fn run(self: &Arc<Self>, goal: &str) -> anyhow::Result<String> {
        self.session().send(goal).await
    }

    /// Open a multi-turn session whose working set persists across `send` calls.
    /// The built seams, for hosting one over gRPC (`agent --serve-<seam>`). These
    /// expose the same `Arc`/registry the loop uses, so a serve process reuses the
    /// config-selected impl (e.g. a real `anthropic` provider behind a gateway).
    pub fn provider(&self) -> Arc<dyn LlmProvider> {
        self.provider.clone()
    }
    pub fn memory(&self) -> Arc<dyn MemoryStore> {
        self.memory.clone()
    }
    /// The metrics registry the loop and seams record into — the same instance the
    /// `/metrics` endpoint serves, so a serve process can wire cross-cutting counters
    /// (e.g. the gRPC admission-layer shed count) into the scraped output.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }
    pub fn context(&self) -> Arc<dyn ContextStrategy> {
        self.context.clone()
    }
    pub fn policy(&self) -> Arc<dyn Policy> {
        self.policy.clone()
    }
    pub fn tools(&self) -> ToolRegistry {
        self.tools.clone()
    }
    /// The composed search backend, if wired (for `agent --serve-search`).
    pub fn search(&self) -> Option<Arc<dyn agent_core::SearchBackend>> {
        self.search.clone()
    }
    /// The composed code-graph backend, if wired (for `agent --serve-ast`).
    pub fn ast(&self) -> Option<Arc<dyn agent_core::AstBackend>> {
        self.ast.clone()
    }
    /// The git backend, if wired (for `agent --serve-git`).
    /// The content scanner, if wired (for `agent --serve-scanner`).
    pub fn scanner(&self) -> Option<Arc<dyn agent_core::Scanner>> {
        self.scanner.clone()
    }

    /// The tokenizer, if wired (for `agent --serve-tokenizer`).
    pub fn tokenizer(&self) -> Option<Arc<dyn agent_core::Tokenizer>> {
        self.tokenizer.clone()
    }

    /// Attach the tokenizer so it can be served.
    pub fn with_tokenizer_seam(mut self, t: Option<Arc<dyn agent_core::Tokenizer>>) -> Self {
        self.tokenizer = t;
        self
    }

    /// The web transport, if wired (for `agent --serve-web`).
    pub fn web(&self) -> Option<Arc<dyn agent_core::WebBackend>> {
        self.web.clone()
    }

    /// Attach the web transport so it can be served.
    pub fn with_web(mut self, w: Option<Arc<dyn agent_core::WebBackend>>) -> Self {
        self.web = w;
        self
    }

    /// The composed web-search dispatch, if wired (for `--serve-web-search`).
    pub fn web_search(&self) -> Option<Arc<dyn agent_core::WebSearch>> {
        self.web_search.clone()
    }

    /// Attach the web-search dispatch so it can be served.
    pub fn with_web_search(mut self, w: Option<Arc<dyn agent_core::WebSearch>>) -> Self {
        self.web_search = w;
        self
    }

    /// The sandbox, if wired (for `agent --serve-sandbox`).
    pub fn sandbox(&self) -> Option<Arc<dyn agent_core::Sandbox>> {
        self.sandbox.clone()
    }

    /// Attach the sandbox so it can be served.
    pub fn with_sandbox(mut self, s: Option<Arc<dyn agent_core::Sandbox>>) -> Self {
        self.sandbox = s;
        self
    }

    /// The pty backend, if wired (for `agent --serve-pty`).
    pub fn pty(&self) -> Option<Arc<dyn agent_core::Pty>> {
        self.pty.clone()
    }

    /// Attach the pty backend so it can be served.
    pub fn with_pty(mut self, p: Option<Arc<dyn agent_core::Pty>>) -> Self {
        self.pty = p;
        self
    }

    /// The forge backend, if wired (for `agent --serve-forge`).
    pub fn forge(&self) -> Option<Arc<dyn agent_core::Forge>> {
        self.forge.clone()
    }

    /// Attach the forge backend so it can be served.
    pub fn with_forge(mut self, f: Option<Arc<dyn agent_core::Forge>>) -> Self {
        self.forge = f;
        self
    }

    /// The task tracker, if wired (for `agent --serve-tasks`).
    pub fn tasks(&self) -> Option<Arc<dyn agent_core::TaskTracker>> {
        self.tasks.clone()
    }

    /// Attach the task tracker so it can be served.
    pub fn with_tasks(mut self, t: Option<Arc<dyn agent_core::TaskTracker>>) -> Self {
        self.tasks = t;
        self
    }

    /// The LSP backend, if wired (for `agent --serve-lsp`).
    pub fn lsp(&self) -> Option<Arc<dyn agent_core::LspBackend>> {
        self.lsp.clone()
    }

    /// Attach the LSP backend so it can be served.
    pub fn with_lsp(mut self, l: Option<Arc<dyn agent_core::LspBackend>>) -> Self {
        self.lsp = l;
        self
    }

    /// The episodic layer, when the memory is layered (for `--serve-episodic`).
    pub fn episodic(&self) -> Option<Arc<dyn agent_core::EpisodicStore>> {
        self.episodic.clone()
    }

    /// The semantic layer, when the memory is layered (for `--serve-semantic`).
    pub fn semantic(&self) -> Option<Arc<dyn agent_core::SemanticStore>> {
        self.semantic.clone()
    }

    /// Attach the composed memory layers so each can be served individually.
    pub fn with_memory_layers(
        mut self,
        episodic: Option<Arc<dyn agent_core::EpisodicStore>>,
        semantic: Option<Arc<dyn agent_core::SemanticStore>>,
    ) -> Self {
        self.episodic = episodic;
        self.semantic = semantic;
        self
    }

    /// The embedder, if wired (for `agent --serve-embed`).
    pub fn embedder(&self) -> Option<Arc<dyn agent_core::Embedder>> {
        self.embedder.clone()
    }

    /// Attach the embedder so it can be served.
    pub fn with_embedder(mut self, e: Option<Arc<dyn agent_core::Embedder>>) -> Self {
        self.embedder = e;
        self
    }

    /// Attach the composed content scanner (parity spec 18).
    pub fn with_scanner(mut self, s: Arc<dyn agent_core::Scanner>) -> Self {
        self.scanner = Some(s);
        self
    }

    /// Attach a tool-call verifier (the `verifier` seam). `enforce = false` runs
    /// it in shadow (verdict logged/counted, behaviour unchanged); `true` blocks a
    /// `Revise`/`Deny`'d call and feeds its message back to the model.
    pub fn with_verifier(mut self, v: Arc<dyn agent_core::Verifier>, enforce: bool) -> Self {
        self.verifier = Some(v);
        self.verifier_enforce = enforce;
        self
    }

    pub fn repo(&self) -> Option<Arc<dyn agent_core::RepoBackend>> {
        self.repo.clone()
    }

    pub fn llm_pool(&self) -> Option<Arc<dyn agent_core::LlmPool>> {
        self.llm_pool.clone()
    }

    pub fn task_classifier(&self) -> Option<Arc<dyn agent_core::TaskClassifier>> {
        self.task_classifier.clone()
    }

    pub fn dimension_store(&self) -> Option<Arc<dyn agent_core::DimensionStore>> {
        self.dimension_store.clone()
    }

    /// The digest ledger, if `[digest] store` is configured (`--serve-digest`).
    pub fn digest_store(&self) -> Option<Arc<dyn agent_core::DigestStore>> {
        self.digests.clone()
    }

    /// The cognition-graph document store, if `[graph] store` is configured
    /// (`--serve-graph`).
    pub fn graph_store(&self) -> Option<Arc<dyn agent_core::GraphStore>> {
        self.graph.clone()
    }

    pub fn prompt_store(&self) -> Option<Arc<dyn agent_core::PromptStore>> {
        self.prompt_store.clone()
    }

    /// The live active-personality cell, if the `prompt` seam is wired
    /// (docs/design/prompts/10-portal-selector.md). Shared with the running loop's
    /// `Settings`, so `--serve-prompt` / `--serve-sessions` can switch the head base
    /// live: a `PromptService.SetActivePersonality` re-resolves it for the next turn.
    pub fn active_personality(&self) -> Option<Arc<dyn agent_core::ActivePersonalityCell>> {
        self.settings.active_personality.clone()
    }

    /// The config-management store, if the `config` seam is wired
    /// (`--serve-config`). Portal settings write-back target.
    pub fn config_store(&self) -> Option<Arc<dyn agent_core::ConfigStore>> {
        self.config_store.clone()
    }

    /// The provider-registry store, if `[registry] store` is configured
    /// (`--serve-provider-registry`).
    pub fn provider_registry(&self) -> Option<Arc<dyn agent_core::ProviderRegistry>> {
        self.provider_registry.clone()
    }

    /// The review-fleet roster store, if `[review_fleet] store` is configured
    /// (`--serve-fleet`).
    pub fn fleet_registry(&self) -> Option<Arc<dyn agent_core::FleetRegistry>> {
        self.fleet_registry.clone()
    }

    /// The tenants the fleet process drives (forge-auth F6): `Some` only for a per-tenant
    /// shared roster store, whose background work (reconcile, poll, webhook) must run under
    /// each tenant's scope; `None` ⇒ one unscoped roster.
    pub fn fleet_tenants(&self) -> Option<Arc<dyn agent_core::FleetTenants>> {
        self.fleet_tenants.clone()
    }

    /// The approve→post idempotency lease, if one was resolved from config
    /// (`[review_fleet] store`); `None` ⇒ the approver uses an in-process fallback.
    pub fn fleet_post_lease(&self) -> Option<Arc<dyn agent_core::FleetPostLease>> {
        self.fleet_post_lease.clone()
    }

    /// The RBAC role-card store, if `[role] store` is configured (`--serve-role`).
    pub fn role_registry(&self) -> Option<Arc<dyn agent_core::RoleRegistry>> {
        self.role_registry.clone()
    }

    /// The forge-card store, if `[forge_registry] store` is configured
    /// (`--serve-forge-registry`).
    pub fn forge_registry(&self) -> Option<Arc<dyn agent_core::ForgeRegistry>> {
        self.forge_registry.clone()
    }

    /// The transport-card store, if `[transport_registry] store` is configured
    /// (`--serve-transport-registry`).
    pub fn transport_registry(&self) -> Option<Arc<dyn agent_core::TransportRegistry>> {
        self.transport_registry.clone()
    }

    /// The GitHub-App install-row store, if `[github_install_registry] store` is
    /// configured (`--serve-github-install-registry`).
    pub fn github_install_registry(&self) -> Option<Arc<dyn agent_core::GithubInstallRegistry>> {
        self.github_install_registry.clone()
    }

    /// The themes store, if `[themes] store` is configured (`--serve-theme`).
    #[cfg(feature = "theme-store")]
    pub fn theme_book(&self) -> Option<Arc<agent_theme::ThemeBook>> {
        self.theme_book.clone()
    }

    /// The install onboarding backend, if `[github_app]` enables it (forge-auth F5c2).
    pub fn github_install_onboarding(
        &self,
    ) -> Option<Arc<dyn agent_core::GithubInstallOnboarding>> {
        self.github_install_onboarding.clone()
    }

    /// The review-fleet C18 progress feed (config C37): a [`agent_core::FleetProgress`]
    /// over the configured transport registry, or `None` when no transport registry is
    /// wired (or the build lacks the fleet/transport features). Announce-only + soft-fail
    /// — the orchestrator + the approver post lifecycle beats through it.
    pub fn fleet_progress(&self) -> Option<Arc<dyn agent_core::FleetProgress>> {
        #[cfg(all(feature = "fleet", feature = "transport-registry-store"))]
        {
            self.transport_registry().map(|reg| {
                Arc::new(crate::progress::TransportProgressFeed::new(
                    reg,
                    self.metrics(),
                )) as Arc<dyn agent_core::FleetProgress>
            })
        }
        #[cfg(not(all(feature = "fleet", feature = "transport-registry-store")))]
        {
            None
        }
    }

    /// Fleet capacity caps (`[review_fleet] max_total`, `max_per_user`) for
    /// `--serve-fleet`'s `SessionManager::with_limits`. `0` = unbounded.
    pub fn fleet_limits(&self) -> (usize, usize) {
        (
            self.settings.fleet_max_total,
            self.settings.fleet_max_per_user,
        )
    }

    /// The Slack app-level token **reference** (`[review_fleet.slack] app_token_ref`) for
    /// `--serve-fleet`'s trigger watch (review-fleet C7). Empty ⇒ no Slack watch.
    pub fn fleet_slack_app_token_ref(&self) -> &str {
        &self.settings.fleet_slack_app_token_ref
    }

    /// Where `--serve-fleet` serves the GitHub webhook receiver (forge-auth F6); empty ⇒
    /// none.
    pub fn fleet_webhook_listen(&self) -> &str {
        &self.settings.fleet_webhook_listen
    }

    /// The webhook-driven install lifecycle, when the install store is wired (forge-auth F6).
    pub fn github_install_lifecycle(&self) -> Option<Arc<dyn agent_core::GithubInstallLifecycle>> {
        self.github_install_lifecycle.clone()
    }

    /// The resolved GitHub webhook secret, when `[github_app] webhook_secret_ref` is set.
    pub fn github_webhook_secret(&self) -> Option<&agent_core::Secret> {
        self.github_webhook_secret.as_ref()
    }

    pub fn metrics_proxy(&self) -> Option<Arc<dyn agent_core::MetricsProxy>> {
        self.metrics_proxy.clone()
    }

    /// The overload admission cap for served seams (`[grpc] max_in_flight`); `0` =
    /// unbounded. Read by the serve path when building the router.
    pub fn grpc_max_in_flight(&self) -> usize {
        self.settings.grpc_max_in_flight
    }

    /// Seam short names the `--serve-all` gateway must not host (`[grpc.gateway]
    /// exclude`, docs/design/k8s/08). Read by the serve-all path to filter
    /// `ALL_SEAMS`; empty (native default) hosts every enabled seam.
    pub fn grpc_gateway_exclude(&self) -> &[String] {
        &self.settings.grpc_gateway_exclude
    }

    /// The OIDC/JWT authentication settings for served seams (`[auth]`, config
    /// C33/B1). Read by the serve path to build the `AuthLayer`; `mode` empty ⇒
    /// disabled (today's trusted-header path).
    pub fn grpc_auth(&self) -> &GrpcAuthSettings {
        &self.settings.grpc_auth
    }

    /// TLS for served TCP listeners (`[grpc.tls]`, security-hardening S4).
    pub fn grpc_tls(&self) -> &GrpcTlsSettings {
        &self.settings.grpc_tls
    }

    /// Whether this is a multi-tenant deployment (`[tenancy] per_tenant`, config C29).
    /// Read by the serve path to arm the `ConfigService` operator-config write guard;
    /// `false` (default) is byte-identical single-operator behaviour.
    pub fn per_tenant(&self) -> bool {
        self.settings.per_tenant
    }

    /// The registry a served `AgentSessionService` reads (docs/design/portal +
    /// multi-session/03-hazards.md). Always available; a serve-only process simply
    /// resolves no session until a loop registers one. The service selects by
    /// `session_id` (empty ⇒ the sole live session, for the single-session observer).
    pub fn session_source_registry(&self) -> Arc<dyn agent_core::SessionSourceRegistry> {
        self.events.clone()
    }

    pub fn review_collector(&self) -> Option<Arc<dyn agent_core::ReviewCollector>> {
        self.review_collector.clone()
    }

    /// The fleet workspace root (`[review_fleet] root`, C4/R1a), under which each review
    /// session's confined cwd — and its draft `.md` — lives. `None` ⇒ unset (the shared
    /// `settings.cwd` fallback). Read by `serve_fleet` to place C13 drafts.
    pub fn fleet_root(&self) -> Option<std::path::PathBuf> {
        self.settings.fleet_root.clone()
    }

    /// The review engine exposed as a [`ReviewGrounder`] for the fleet FSM (review-fleet
    /// C10): `Some` when a review collector is wired (the `review` feature + a configured
    /// `[review] backend`), else `None` — the fleet orchestrator then drives an
    /// ungrounded review rather than none at all.
    #[cfg(feature = "review")]
    pub fn review_grounder(&self) -> Option<Arc<dyn agent_core::ReviewGrounder>> {
        let engine = self.review_collector.clone()?;
        Some(Arc::new(EngineGrounder {
            engine,
            budget: self.settings.review_context_budget,
        }))
    }

    /// Without the `review` feature the engine (and its renderer) is not compiled in, so
    /// there is nothing to ground with — the fleet drives ungrounded reviews.
    #[cfg(not(feature = "review"))]
    pub fn review_grounder(&self) -> Option<Arc<dyn agent_core::ReviewGrounder>> {
        None
    }

    /// The per-row review-context factory (review-fleet multi-repo grounding): `Some` when
    /// the builder wired one (local review backend + fleet root), so `--serve-fleet` reviews
    /// each roster row against **its own** repo + forge. `None` ⇒ the single-repo fallback
    /// (the process-global [`Self::review_grounder`]).
    pub fn fleet_review_factory(&self) -> Option<Arc<dyn agent_core::FleetReviewFactory>> {
        self.fleet_review_factory.clone()
    }

    /// The per-row repo indexer (review-graph 5a): `Some` when the per-row review factory,
    /// the search engine and `[review_fleet.index] enabled` are all present. `--serve-fleet`
    /// queues every enabled row on it each roster pass and reports its status on the roster.
    pub fn fleet_indexer(&self) -> Option<Arc<dyn agent_core::FleetIndexer>> {
        self.fleet_indexer.clone()
    }

    /// The review renderer + persistence exposed as a [`ReviewDrafter`] for the fleet FSM
    /// (review-fleet C13/C14): `Some` when the `review` feature is compiled in (the
    /// renderer lives there), else `None` — the fleet then runs a review without producing
    /// a persisted draft. Takes `Arc<Self>` because the drafter records through the
    /// `Agent`'s event sink.
    #[cfg(feature = "review")]
    pub fn review_drafter(self: &Arc<Self>) -> Option<Arc<dyn agent_core::ReviewDrafter>> {
        Some(Arc::new(EngineDrafter {
            agent: self.clone(),
        }))
    }

    /// Without the `review` feature there is no renderer, so no draft is produced.
    #[cfg(not(feature = "review"))]
    pub fn review_drafter(self: &Arc<Self>) -> Option<Arc<dyn agent_core::ReviewDrafter>> {
        None
    }

    /// The approve→post tail exposed as a [`FleetApprover`] for the fleet control plane
    /// (review-fleet C17). `Some` only when persisted history is wired — the approver looks
    /// the draft up by id there, so without a durable store there is nothing to approve and
    /// Approve stays UNIMPLEMENTED. `roster` is the same roster the control plane serves,
    /// used to resolve the draft's repo → its operational forge (the one that actually
    /// posts; the model's own in-loop forge stays read-only).
    #[cfg(all(feature = "review", feature = "fleet"))]
    pub fn fleet_approver(
        self: &Arc<Self>,
        roster: Arc<dyn agent_core::FleetRegistry>,
    ) -> Option<Arc<dyn agent_core::FleetApprover>> {
        let history = self.fleet_history()?;
        // Approve reads the persisted (untrusted) draft body under the fleet root and confines
        // it there, so — like the reader/editor — require a configured root; without one the
        // approver is absent (Approve → UNIMPLEMENTED) rather than reading a draft_path
        // unconfined (round8-2).
        let fleet_root = self.fleet_root()?;
        // The idempotency lease: the durable one resolved from config when present, else an
        // in-process fallback that still closes same-process double-posts.
        let post_lease = self
            .fleet_post_lease()
            .unwrap_or_else(|| Arc::new(agent_review_fleet::MemoryPostLease::new()));
        Some(Arc::new(EngineApprover {
            agent: self.clone(),
            roster,
            history,
            post_lease,
            fleet_root,
        }))
    }

    /// Without the `review`+`fleet` features there is no fleet draft to approve (and no
    /// lease backend), so no approver.
    #[cfg(not(all(feature = "review", feature = "fleet")))]
    pub fn fleet_approver(
        self: &Arc<Self>,
        _roster: Arc<dyn agent_core::FleetRegistry>,
    ) -> Option<Arc<dyn agent_core::FleetApprover>> {
        None
    }

    /// The persisted-draft body reader for the operator surfaces (review-fleet C14,
    /// `GetReview`). `Some` only when persisted history AND a fleet root are wired — a draft
    /// body lives as an `.md` under that root, and the reader confines every read to it; absent
    /// either, `GetReview` stays UNIMPLEMENTED. Read-only (no feature gate: it needs only the
    /// history seam + the filesystem).
    pub fn fleet_draft_reader(self: &Arc<Self>) -> Option<Arc<dyn agent_core::FleetDraftReader>> {
        let history = self.fleet_history()?;
        let fleet_root = self.fleet_root()?;
        Some(Arc::new(EngineDraftReader {
            history,
            fleet_root,
        }))
    }

    /// The persisted-draft body editor for the portal's edit (review-fleet C14, `UpdateReview`).
    /// `Some` only when persisted history AND a fleet root are wired (the body lives as an `.md`
    /// under that root, confined on every write); absent either, `UpdateReview` stays
    /// UNIMPLEMENTED. Editing never posts — posting stays the `Approve` gesture.
    pub fn fleet_draft_editor(self: &Arc<Self>) -> Option<Arc<dyn agent_core::FleetDraftEditor>> {
        let history = self.fleet_history()?;
        let fleet_root = self.fleet_root()?;
        Some(Arc::new(EngineDraftEditor {
            history,
            fleet_root,
            lock: tokio::sync::Mutex::new(()),
        }))
    }

    /// Persist a fleet review-draft record (review-fleet C14): route it through the memory
    /// funnel as a `kind = "draft"` event so the telemetry sink writes an
    /// `agent_review_drafts` row. Mirrors [`Self::record_review`] but for the fleet's
    /// operational (non-anonymized) record.
    pub async fn record_draft(&self, mut rec: agent_core::ReviewDraftRecord) {
        // A record read from a history list carries only a presence marker for its
        // condensed review. Saving it would replace the text with the marker, so refuse.
        if rec.condensed == agent_core::CONDENSED_LIST_MARKER {
            tracing::warn!(review_id = %rec.review_id,
                "review draft recorded from a list read: the condensed review is not saved");
            rec.condensed.clear();
        }
        tracing::info!(
            review_id = %rec.review_id,
            repo = %rec.repo,
            pr = rec.pr_number,
            status = %rec.status,
            "review draft recorded"
        );
        self.append_event(MemoryEvent {
            kind: "draft".to_string(),
            message: Message::assistant(String::new()),
            ts_ms: now_ms(),
            session_id: self.settings.session_id.clone(),
            user: String::new(),
            usage: None,
            iter: None,
            verification: None,
            review: None,
            dimensional: None,
            draft: Some(rec),
            feedback: None,
        })
        .await;
    }

    /// Persist a round's reconciled review feedback (review-fleet C15/C16): route it through
    /// the memory funnel as a `kind = "feedback"` event so the telemetry sink writes one
    /// `agent_review_feedback` row per item. Empty rounds are skipped (nothing to write).
    pub async fn record_feedback(&self, round: agent_core::FeedbackRound) {
        if round.items.is_empty() {
            return;
        }
        tracing::info!(
            review_id = %round.review_id,
            repo = %round.repo,
            pr = round.pr_number,
            items = round.items.len(),
            "review feedback recorded"
        );
        self.append_event(MemoryEvent {
            kind: "feedback".to_string(),
            message: Message::assistant(String::new()),
            ts_ms: now_ms(),
            session_id: self.settings.session_id.clone(),
            user: String::new(),
            usage: None,
            iter: None,
            verification: None,
            review: None,
            dimensional: None,
            draft: None,
            feedback: Some(round),
        })
        .await;
    }

    /// Collect grounded review facts for the working tree and return them rendered
    /// as a context block. Called by the loop when it has *entered* review mode
    /// (the mode decision is made once, generally — see `Session::detect_mode`).
    /// `None` when the collector isn't wired or collection fails (best-effort).
    #[cfg(feature = "review")]
    async fn review_collect(&self) -> Option<String> {
        let collector = self.review_collector.as_ref()?;
        match collector
            .collect(&agent_core::ReviewTarget::WorkingTree)
            .await
        {
            Ok(facts) => {
                tracing::info!("entering review mode: injecting grounded facts");
                // Record the run — triggered by in-loop detection (`auto`).
                self.record_review(agent_core::ReviewRecord::from_facts(&facts, "auto"))
                    .await;
                Some(agent_review::render_facts_with(
                    &facts,
                    self.settings.review_context_budget,
                ))
            }
            Err(e) => {
                tracing::warn!("review fact collection failed: {e}");
                None
            }
        }
    }

    /// Best-effort removal of this session's disposable worktrees, so an aborted or
    /// finished run doesn't leave them orphaned on disk. Call it on every exit path
    /// (success, error, Ctrl-C). `worktree_list` is scoped to this session's run
    /// directory, so it never disturbs a concurrent session. Logs failures; the
    /// method itself never errors (cleanup must not mask the real outcome).
    pub async fn cleanup(&self) {
        let Some(repo) = &self.repo else { return };
        let worktrees = match repo.worktree_list().await {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(error = %e, "worktree list failed during cleanup");
                return;
            }
        };
        for wt in worktrees {
            if let Err(e) = repo.worktree_remove(&wt.id).await {
                tracing::warn!(id = %wt.id, error = %e, "worktree cleanup failed");
            }
        }
    }

    /// Open a session under the process's default identity (the local user + this
    /// run's session id). The single-session CLI/REPL entry point.
    pub fn session(self: &Arc<Self>) -> Session {
        self.session_with(self.default_session_key())
    }

    /// Open a session under an explicit `(user, session)` identity — the multi-tenant
    /// entry point used by the [`SessionManager`] / portal, so many sessions run over
    /// one shared backend (docs/design/multi-session/02-runtime-split.md).
    pub fn session_with(self: &Arc<Self>, id: agent_core::SessionKey) -> Session {
        // This session's own event sink (created on first reference), so its
        // `Subscribe`rs never see a concurrent session's events (hazard B).
        let events = self.events.get_or_create(id.session.as_str());
        // Per-tenant metrics recorder: the curated loop-level families carry this
        // session's `(session, user)` label (docs/design/multi-session/06-observability.md).
        let session_metrics = self
            .metrics
            .for_session(id.session.as_str(), id.user.as_str());
        // Per-session workspace (review-fleet C4): with `fleet_root` set, this is the
        // session's own confined `root/<user>/<session>`; unset ⇒ the shared cwd,
        // unchanged. Keys reaching here are already `safe_segment`-validated at the
        // identity boundary, so an error is a defense-in-depth surprise — log and fall
        // back to the shared cwd rather than fail an infallible constructor.
        let cwd = resolve_cwd(
            &id,
            self.settings.fleet_root.as_deref(),
            &self.settings.cwd,
            &CwdOpts::default(),
        )
        .unwrap_or_else(|e| {
            tracing::error!(
                user = %id.user.as_str(),
                session = %id.session.as_str(),
                "resolve_cwd failed ({e}); falling back to shared cwd"
            );
            self.settings.cwd.clone()
        });
        Session {
            agent: self.clone(),
            id,
            events,
            session_metrics,
            working: WorkingSet::default(),
            budget: TokenBudget {
                max_context_tokens: self.settings.context_window,
                reserve_output: self.settings.reserve_output,
            },
            tool_ctx: ToolContext { cwd },
            tool_schemas: self.tools.describe_all(),
            tool_overrides: ToolRegistry::new(),
            started: false,
            pending_context: Vec::new(),
            current_mode: agent_core::TaskMode::default(),
            skill: None,
            switch_history: std::collections::VecDeque::new(),
            pending_switch: None,
            situational_present: false,
            agreed_seq: 0,
            distiller: None,
            spend: Spend::default(),
            provider_override: None,
        }
    }

    /// Open a campaign worker session (CP-06b): `session_with(id)` seeded for one
    /// leaf — implement mode, `cwd` (the leaf's worktree) as the tool cwd, the
    /// `forge` tool withdrawn, `token_cap` armed as the session's [`Spend`] cap and
    /// the `[campaign] worker_model` provider (when pinned) driving every turn.
    pub fn worker_session(
        self: &Arc<Self>,
        id: agent_core::SessionKey,
        cwd: std::path::PathBuf,
        token_cap: u64,
    ) -> Session {
        let mut session = self.session_with(id);
        session.seed_worker(cwd, token_cap, self.campaign_worker_provider.clone());
        session
    }

    /// The process default identity: the local user + this run's session id (or
    /// `local` when telemetry is off and no id was minted).
    fn default_session_key(&self) -> agent_core::SessionKey {
        let sess = if self.settings.session_id.is_empty() {
            agent_core::UserId::LOCAL.to_string()
        } else {
            self.settings.session_id.clone()
        };
        agent_core::SessionKey::local(sess)
    }

    /// The configured model name (for display, e.g. a `/model` command).
    pub fn model(&self) -> &str {
        &self.settings.model
    }

    /// Registered tool names, sorted.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools
            .describe_all()
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    /// The core iteration loop over an existing working set: model call → tool
    /// dispatch → record → compact, until the model stops asking for tools (or
    /// Strip image/document blocks the configured model can't accept (parity spec 26): a
    /// non-vision model errors the WHOLE request on a single unsupported block, so degrade
    /// to an explicit note instead. Shared by every in-loop turn AND the forced
    /// max-iterations finalize turn — otherwise the finalize salvage is defeated in exactly
    /// the case it exists for (a non-vision run whose context carries a tool-returned image).
    fn media_gated(&self, mut messages: Vec<Message>) -> Vec<Message> {
        if !self.provider.capabilities().supports_vision {
            let mut dropped = 0usize;
            for m in &mut messages {
                dropped +=
                    m.strip_media("[media omitted: the selected model does not support images]");
            }
            if dropped > 0 {
                self.metrics.on_content_blocks_dropped(dropped as u64);
                tracing::debug!(dropped, "stripped media for a non-vision model");
            }
        }
        messages
    }

    /// `max_iterations`). Mutates `working` in place and returns the final answer.
    // A core private loop with several genuinely-distinct per-turn params (state,
    // budget, tool ctx, the armed switch, and the two per-session observation sinks
    // `events`/`metrics`); bundling them only to satisfy the arg-count lint would
    // obscure more than it helps.
    #[allow(clippy::too_many_arguments)]
    async fn run_loop(
        &self,
        working: &mut WorkingSet,
        budget: &TokenBudget,
        tool_ctx: &ToolContext,
        tool_schemas: &[ToolSchema],
        tool_overrides: &ToolRegistry,
        pending_switch: &mut Option<(agent_core::TaskMode, agent_core::TaskMode)>,
        mode: agent_core::TaskMode,
        events: &crate::SessionEvents,
        metrics: &SessionMetrics,
        spend: &mut Spend,
        provider: &Arc<dyn LlmProvider>,
    ) -> anyhow::Result<String> {
        let model = self.settings.model.as_str();
        let provider_name = self.settings.provider_name.as_str();
        // A review turn's final answer needs room: 4096 truncated a real review to
        // finish=length. In review mode raise the output cap to a floor so the
        // drafted review isn't cut off; a higher explicit setting is preserved.
        let effective_max_tokens = if mode == agent_core::TaskMode::Review {
            self.settings.max_tokens.max(REVIEW_MAX_TOKENS_FLOOR)
        } else {
            self.settings.max_tokens
        };
        // Compaction trims the prompt to `max_context_tokens - reserve_output`, so
        // the reserve must cover the output the request will actually claim; else
        // `prompt + max_tokens` overflows the window (the provider truncates to
        // finish=length or rejects the call). Enforce `reserve_output >=
        // effective_max_tokens` — this closes the review-mode floor's overflow (the
        // floor raised max_tokens above reserve_output; #330) and the same latent
        // gap for any config with `max_tokens > reserve_output`. Clamped to the
        // context window so the trim target never underflows.
        let effective_budget = TokenBudget {
            max_context_tokens: budget.max_context_tokens,
            reserve_output: budget
                .reserve_output
                .max(effective_max_tokens)
                .min(budget.max_context_tokens),
        };
        // Back-to-back truncated completions (finish_reason = output-cap) seen so
        // far; any productive turn clears it. Bounds the continue-on-truncation
        // recovery so a perpetually-truncating model fails fast, not at the
        // max_iterations ceiling.
        let mut consecutive_truncations = 0u32;
        // Non-convergence guard: a model can spin re-issuing tool calls it has
        // already made — a 40-file PR once looped `git_grep` to the max_iterations
        // ceiling (~360s of wasted remote calls). Track each call's (name + args)
        // signature; an iteration whose calls are ALL already seen is
        // "unproductive". After `max_unproductive_iters` consecutive unproductive
        // turns, break early into the forced-finalize path below rather than
        // burning the whole budget. Distinct exploration always introduces a novel
        // signature, so a genuinely-progressing run never trips it. `0` disables.
        let mut seen_tool_sigs: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut unproductive_iters = 0usize;
        let mut nonconvergence_stop = false;
        for iter in 1..=self.settings.max_iterations {
            metrics.on_iteration();
            events.publish(agent_core::SessionEvent::IterationStart { iter: iter as u32 });
            if !self.hooks.is_empty() {
                self.hooks.pre_turn(working).await;
            }
            // Capability gate: a model without vision must never be sent an image
            // block — one unsupported block errors the entire request, losing the
            // turn. Degrade to an explicit note instead (parity spec 26).
            let messages = self.media_gated(working.messages.clone());
            for m in &messages {
                for b in &m.content {
                    self.metrics.on_content_block(b.modality());
                }
            }
            let req = CompletionRequest {
                messages,
                tools: tool_schemas.to_vec(),
                max_tokens: effective_max_tokens,
                temperature: self.settings.temperature,
                // The main loop uses free-text completions; structured output is a
                // separate helper path (parity spec 16).
                response_format: None,
                // The per-request routing signals (model-router 02b): the turn's
                // classified task mode + the loop role (Review in a review
                // session, else Main — see `loop_route_role`). Ignored by
                // non-routing providers; a `task-router` provider routes on them.
                route: Some(agent_core::RouteHint {
                    task_mode: Some(mode),
                    role: Some(loop_route_role(mode)),
                    ..Default::default()
                }),
            };

            let call_start = Instant::now();
            let msg_count = working.messages.len();
            // `stream=true` uses the provider's incremental stream (with a live
            // echo); `stream=false` is the buffered path (an escape hatch for
            // servers that misbehave on SSE).
            let resp = if self.settings.stream {
                let span = genai::chat_span!("provider.stream", model, provider_name, iter = iter);
                genai::observe(
                    &span,
                    self.complete_streaming(provider, req, events)
                        .instrument(span.clone())
                        .await,
                )?
            } else {
                let span =
                    genai::chat_span!("provider.complete", model, provider_name, iter = iter);
                genai::observe(&span, provider.complete(req).instrument(span.clone()).await)?
            };
            metrics.on_api_call(
                model,
                &resp.finish_reason,
                call_start.elapsed().as_secs_f64(),
            );
            let assistant = resp.message.clone();
            working.messages.push(assistant.clone());
            self.record("assistant", assistant.clone()).await;
            if !self.hooks.is_empty() {
                self.hooks.post_turn(&assistant).await;
            }

            // The buffered path (`stream=false`) emits no incremental TokenDeltas,
            // so a live subscriber (the portal Agent view) would see the run
            // scaffolding but never the answer. Publish the assistant's text as a
            // single delta so it renders, mirroring the streaming echo. (The
            // streaming path already published its deltas as content arrived.)
            // Reasoning models keep their chain-of-thought in a separate field the
            // provider drops, so only the answer is surfaced.
            if !self.settings.stream && events.has_subscribers() {
                let text = assistant.content_text();
                if !text.is_empty() {
                    events.publish(agent_core::SessionEvent::TokenDelta { text });
                }
            }

            if let Some(u) = &resp.usage {
                tracing::info!(
                    iter,
                    finish = %resp.finish_reason,
                    tool_calls = assistant.tool_calls.len(),
                    prompt_tokens = u.prompt_tokens,
                    completion_tokens = u.completion_tokens,
                    "model turn"
                );
                metrics.add_tokens(model, u.prompt_tokens as u64, u.completion_tokens as u64);
                metrics.set_context(u.prompt_tokens as i64, msg_count as i64);
                events.publish(agent_core::SessionEvent::ContextUpdate {
                    prompt_tokens: u.prompt_tokens,
                    context_window: self.settings.context_window,
                    messages: msg_count as u32,
                });
                // Prompt-cache token split (Anthropic/OpenAI report these) + USD cost
                // from the price table — the accounting half of the tokenizer seam.
                metrics.add_cache_tokens(
                    model,
                    u.cache_read_tokens as u64,
                    u.cache_write_tokens as u64,
                );
                #[cfg(feature = "tokenizer")]
                let builtin = agent_tokenizer::PriceTable::builtin();
                #[cfg(feature = "tokenizer")]
                let fallback: Option<&dyn agent_core::Prices> = Some(&builtin);
                #[cfg(not(feature = "tokenizer"))]
                let fallback: Option<&dyn agent_core::Prices> = None;
                if let Some((cost, _status)) = turn_cost(model, u, fallback) {
                    metrics.add_cost(
                        model,
                        cost.input,
                        cost.output,
                        cost.cache_read,
                        cost.cache_write,
                    );
                }
                self.record_usage(iter as u32, u).await;
                // Per-session spend (CP-06b): the wire counts are `u32`, so no
                // hostile-number clamp is needed here, and the sum saturates so a
                // provider can never overflow it. A worker session is capped by the
                // campaign policy; passing the cap fails the turn with a downcastable
                // `BudgetExceeded` (the worker maps it to `failed "budget: …"`) instead
                // of spending on.
                spend.add(u64::from(u.prompt_tokens), u64::from(u.completion_tokens));
                if let Some(cap) = spend.cap.filter(|cap| spend.total() > *cap) {
                    anyhow::bail!(BudgetExceeded {
                        used: spend.total(),
                        cap,
                    });
                }
            }

            // A completion with no tool calls is the final answer — UNLESS the
            // provider truncated it at the output-token cap (finish_reason =
            // length/max_tokens). A truncated turn was cut off mid-emission, often
            // mid tool call (e.g. a large file write), so it parses to zero tool
            // calls; returning it would score a cut-off fragment as a successful
            // answer and silently drop the pending action. Instead, drop the fragment
            // from the prompt, nudge the model to answer again, and continue the loop.
            // The fragment is never resent: a runaway (a degraded server's token soup,
            // or reasoning that never ends, salvaged as text) fed back as history
            // poisons every later turn, and the final answer the loop returns is one
            // turn's text anyway, so a continuation never joins the pieces. A model
            // that keeps truncating fails after MAX_CONSECUTIVE_TRUNCATIONS so the
            // caller records a DNF rather than a fake answer.
            if assistant.tool_calls.is_empty() {
                if is_truncated_finish(&resp.finish_reason) {
                    consecutive_truncations += 1;
                    if consecutive_truncations > MAX_CONSECUTIVE_TRUNCATIONS {
                        anyhow::bail!(
                            "model truncated {consecutive_truncations} responses in a row at the \
                             output-token limit without completing a tool call or a final answer"
                        );
                    }
                    tracing::warn!(
                        iter,
                        consecutive_truncations,
                        finish = %resp.finish_reason,
                        "completion truncated at max_tokens with no tool call — dropped from the \
                         prompt, asking for a brief new answer (a truncated response is not a \
                         final answer)"
                    );
                    // The fragment is the turn pushed above; it stays in the transcript.
                    // A second runaway in a row finds the nudge already last: one is enough.
                    working.messages.pop();
                    if working
                        .messages
                        .last()
                        .map(Message::content_text)
                        .as_deref()
                        != Some(TRUNCATION_NUDGE)
                    {
                        working.messages.push(Message::user(TRUNCATION_NUDGE));
                    }
                    continue;
                }
                // An empty completion (finish=stop, no content, no tool call) is a
                // degraded-provider non-answer, not a final answer — returning it would
                // score a fake-empty success (in the fleet, a "successful" *empty* review).
                // Nudge and continue, bounded by the same no-answer cap as truncation so a
                // persistently-empty model records a DNF rather than returning "".
                let text = assistant.content_text();
                if text.is_empty() {
                    consecutive_truncations += 1;
                    if consecutive_truncations > MAX_CONSECUTIVE_TRUNCATIONS {
                        anyhow::bail!(
                            "model returned {consecutive_truncations} empty or truncated responses \
                             in a row without completing a tool call or a final answer"
                        );
                    }
                    tracing::warn!(
                        iter,
                        consecutive_truncations,
                        finish = %resp.finish_reason,
                        "empty completion with no tool call — nudging to continue \
                         (an empty response is not a final answer)"
                    );
                    // Unlike a truncated turn, the empty one stays in the prompt: it
                    // carries no text, so there is nothing to poison later turns.
                    working.messages.push(Message::user(EMPTY_ANSWER_NUDGE));
                    continue;
                }
                // A final-answer turn returns before the post-tool compaction that
                // would consume an armed mode switch. Consume it here too: otherwise
                // the switch survives into an unrelated later turn and fires a
                // spurious, budget-ignoring switch-compaction (an extra LLM call +
                // lossy reshape). The mode change itself is already reflected in the
                // session's current_mode, so only the stale reshape signal is dropped.
                let _ = pending_switch.take();
                self.memory.distill().await.ok();
                return Ok(text);
            }
            // A productive (tool-call) turn clears the truncation streak.
            consecutive_truncations = 0;

            // Dispatch the requested tool calls. Authorization runs sequentially
            // (interactive prompts must not interleave); execution runs
            // concurrently when enabled and every requested tool is parallel-safe.
            // Results are appended in original call order for a deterministic
            // transcript.
            let mut decisions = Vec::with_capacity(assistant.tool_calls.len());
            for call in &assistant.tool_calls {
                // Record the outcome (and deny reason) onto the span *from inside*
                // the instrumented future, so the fields land while the span is
                // still open — an allow/deny audit trail in the trace tree.
                let span = tracing::info_span!(
                    "policy.authorize",
                    iter,
                    tool = %call.name,
                    decision = tracing::field::Empty,
                    reason = tracing::field::Empty,
                );
                let dec = async {
                    let d = self.policy.authorize(call).await;
                    let s = tracing::Span::current();
                    match &d {
                        Decision::Allow => s.record("decision", "allow"),
                        Decision::Deny(r) => {
                            s.record("decision", "deny");
                            s.record("reason", r.as_str())
                        }
                    };
                    d
                }
                .instrument(span)
                .await;
                // A `pre_tool` hook can veto a call the policy allowed — the
                // interventional point. It runs AFTER the policy so a hook can
                // only ever narrow permission, never widen it.
                let dec = match dec {
                    Decision::Allow if !self.hooks.is_empty() => {
                        match self.hooks.pre_tool(call).await {
                            agent_core::HookOutcome::Continue => Decision::Allow,
                            agent_core::HookOutcome::Deny(reason) => {
                                tracing::info!(tool = %call.name, %reason, "denied by hook");
                                Decision::Deny(reason)
                            }
                        }
                    }
                    other => other,
                };
                decisions.push(dec);
            }

            // Tool-call verification: judge each allowed call. In SHADOW the
            // verdict is only observed (logged + counted); in ENFORCE a Revise/Deny
            // blocks the call and its message is fed back to the model so it can
            // reissue a corrected one. `verifier_feedback[i]` is Some(message) for a
            // call blocked in enforce mode. See docs/design/tool-call-verification.md.
            let mut verifier_feedback: Vec<Option<String>> = vec![None; assistant.tool_calls.len()];
            // Parallel to `verifier_feedback`: the record for each verified call,
            // its `call_errored` outcome filled in after the tool runs (below),
            // then written to `agent_verifications`.
            let mut verifications: Vec<Option<agent_core::VerificationRecord>> =
                vec![None; assistant.tool_calls.len()];
            if let Some(verifier) = &self.verifier {
                let mode = if self.verifier_enforce {
                    "enforce"
                } else {
                    "shadow"
                };
                let verifier_cfg =
                    format!("{{\"name\":\"{}\",\"mode\":\"{}\"}}", verifier.name(), mode);
                // Best-effort goal: the first user message. `run_loop` does not
                // carry the goal explicitly, and the only shipped verifier
                // (schema) does not use it — so this avoids a signature change.
                let goal = working
                    .messages
                    .iter()
                    .find(|m| matches!(m.role, agent_core::Role::User))
                    .map(agent_core::Message::content_text)
                    .unwrap_or_default();
                let goal_hash = agent_core::fnv1a_hex(goal.as_bytes());
                for (i, (call, dec)) in assistant.tool_calls.iter().zip(&decisions).enumerate() {
                    if !matches!(dec, Decision::Allow) {
                        continue; // only verify the calls that would actually run
                    }
                    // A `verifier` span with recorded fields, mirroring
                    // `policy.authorize` — the verdict lands on the span while it is
                    // open, giving an audit trail in the trace and a testable field.
                    let span = tracing::info_span!(
                        "verifier",
                        iter,
                        tool = %call.name,
                        verifier = tracing::field::Empty,
                        verdict = tracing::field::Empty,
                    );
                    let ctx = agent_core::VerifyCtx {
                        call,
                        goal: &goal,
                        history: &working.messages,
                        tool_schema: tool_schemas.iter().find(|s| s.name == call.name),
                    };
                    let started = Instant::now();
                    let report = async {
                        let r = verifier.verify(&ctx).await;
                        let s = tracing::Span::current();
                        s.record("verifier", r.model.as_str());
                        s.record("verdict", verdict_label(&r.verdict));
                        r
                    }
                    .instrument(span)
                    .await;
                    let latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;

                    self.metrics
                        .on_verifier(&report.model, verdict_label(&report.verdict), mode);

                    // Capture the analytics row now (verdict known); `call_errored`
                    // is filled after the tool runs, in the result loop below.
                    verifications[i] = Some(agent_core::VerificationRecord {
                        tool_name: call.name.clone(),
                        args_hash: agent_core::fnv1a_hex(
                            serde_json::to_string(&call.arguments)
                                .unwrap_or_default()
                                .as_bytes(),
                        ),
                        goal_hash: goal_hash.clone(),
                        // Coarse phase-1 task_type: the tool name. A real taxonomy
                        // is a phase-2 open question (see the design doc).
                        task_type: call.name.clone(),
                        verifier_model: report.model.clone(),
                        verifier_cfg: verifier_cfg.clone(),
                        verdict: verdict_label(&report.verdict).to_string(),
                        confidence: report.clamped_confidence(),
                        latency_ms,
                        cached: false,
                        call_errored: None,
                        revised_after: None,
                        task_succeeded: None,
                    });

                    match &report.verdict {
                        agent_core::VerifyVerdict::Allow => {}
                        agent_core::VerifyVerdict::Revise(h) => {
                            if self.verifier_enforce {
                                verifier_feedback[i] = Some(format!(
                                    "the `{}` call was not run — the verifier asks you to \
                                     revise it: {h}",
                                    call.name
                                ));
                            } else {
                                tracing::info!(
                                    confidence = report.clamped_confidence() as f64,
                                    hint = %h,
                                    "verifier (shadow) would ask for a revision"
                                );
                            }
                        }
                        agent_core::VerifyVerdict::Deny(r) => {
                            if self.verifier_enforce {
                                verifier_feedback[i] = Some(format!(
                                    "the `{}` call was blocked by the verifier: {r}",
                                    call.name
                                ));
                            } else {
                                tracing::info!(
                                    confidence = report.clamped_confidence() as f64,
                                    reason = %r,
                                    "verifier (shadow) would deny"
                                );
                            }
                        }
                    }
                }
            }

            let parallel = self.settings.parallel_tools
                && assistant.tool_calls.iter().all(|c| {
                    lookup_tool(tool_overrides, &self.tools, &c.name)
                        .is_none_or(|t| t.parallel_safe())
                });

            // Publish tool-call starts to any live observer before execution
            // (docs/design/portal). Guarded so an unobserved run does not stringify
            // the args. Sequential + pre-execution, so ordering is deterministic even
            // though the calls themselves may run in parallel below.
            if events.has_subscribers() {
                for call in &assistant.tool_calls {
                    events.publish(agent_core::SessionEvent::ToolCallStart {
                        name: call.name.clone(),
                        args: call.arguments.to_string(),
                    });
                }
            }

            let tool_timeout = self.settings.tool_timeout_secs;
            let futures = assistant
                .tool_calls
                .iter()
                .zip(&decisions)
                .zip(&verifier_feedback)
                .map(|((call, dec), vfb)| {
                    let tools = &self.tools;
                    // Fail-closed allowlist: only a tool ADVERTISED to this session may
                    // run. A review session advertises a read-only subset (seed_review,
                    // plus the row-index `search` bind_review_workspace adds), so an
                    // injected `bash`/`write_file` call from a hostile diff is refused
                    // here even though the process registry still holds those tools.
                    let advertised = tool_schemas;
                    let cwd = tool_ctx.cwd.clone();
                    // A call the verifier blocked (enforce mode) does not run — its
                    // feedback message is produced in the result loop below.
                    let blocked = vfb.is_some();
                    let span = genai::tool_span(iter, call);
                    async move {
                        if blocked {
                            return None;
                        }
                        match dec {
                            Decision::Deny(_) => None,
                            Decision::Allow => {
                                Some(match lookup_tool(tool_overrides, tools, &call.name) {
                                    // Present in the registry but not advertised to this
                                    // session (e.g. a review session's read-only subset):
                                    // refuse it — fail closed, don't fall through to run it.
                                    Some(_) if !advertised.iter().any(|s| s.name == call.name) => {
                                        Observation::error(format!(
                                            "tool `{}` is not available in this session",
                                            call.name
                                        ))
                                    }
                                    // Guarded: a hung tool times out and a panicking tool
                                    // is isolated — either way an error observation, so
                                    // one bad tool never freezes or crashes the loop.
                                    Some(tool) => {
                                        run_tool_guarded(
                                            tool,
                                            call.arguments.clone(),
                                            cwd,
                                            tool_timeout,
                                        )
                                        .await
                                    }
                                    None => {
                                        Observation::error(format!("unknown tool `{}`", call.name))
                                    }
                                })
                            }
                        }
                    }
                    .instrument(span)
                });

            let mut observations: Vec<Option<Observation>> = if parallel {
                futures_util::future::join_all(futures).await
            } else {
                let mut v = Vec::with_capacity(assistant.tool_calls.len());
                for f in futures {
                    v.push(f.await);
                }
                v
            };

            for (i, call) in assistant.tool_calls.iter().enumerate() {
                // A verifier-blocked call (enforce mode) never executed, so it has
                // no observation — handle it before the policy/observation match to
                // avoid the `expect` below. Its feedback message flows through the
                // same push + record path as any tool result.
                // The verification outcome proxy: `Some(is_error)` for a call that
                // actually ran, `None` for one blocked (by the verifier or policy)
                // and so never executed.
                let mut call_errored: Option<bool> = None;
                let msg = if let Some(feedback) = &verifier_feedback[i] {
                    metrics.on_tool(&call.name, "verifier_blocked");
                    Message::tool(&call.id, feedback.clone())
                } else {
                    match &decisions[i] {
                        Decision::Deny(reason) => {
                            metrics.on_tool(&call.name, "denied");
                            Message::tool(&call.id, format!("denied by policy: {reason}"))
                        }
                        Decision::Allow => {
                            let observation = observations[i]
                                .take()
                                .expect("allowed tool call has an observation");
                            call_errored = Some(observation.is_error);
                            metrics.on_tool(
                                &call.name,
                                if observation.is_error { "error" } else { "ok" },
                            );
                            tracing::info!(
                                tool = %call.name,
                                is_error = observation.is_error,
                                // Total payload, not just the text: a tool returning
                                // an image would otherwise look ~free in telemetry.
                                bytes = observation_bytes(&observation),
                                media = observation.blocks.len(),
                                "tool result"
                            );
                            if !self.hooks.is_empty() {
                                self.hooks.post_tool(call, &observation).await;
                            }
                            // Move the blocks through rather than flattening to text,
                            // so a tool that produced an image (a screenshot, a PNG
                            // read off disk) reaches the next request intact.
                            Message::tool_with_blocks(&call.id, observation.into_blocks())
                        }
                    }
                };
                // Publish the settled outcome to any live observer. `ok` is false
                // for a denied/blocked call (no observation) too. duration_ms is
                // best-effort 0 here — precise per-tool latency is in
                // `agent_tool_exec_seconds` (reachable via the MetricsProxy seam).
                if events.has_subscribers() {
                    let ok = call_errored.map(|e| !e).unwrap_or(false);
                    events.publish(agent_core::SessionEvent::ToolCallResult {
                        name: call.name.clone(),
                        ok,
                        duration_ms: 0,
                    });
                }
                working.messages.push(msg.clone());
                self.record("tool", msg).await;

                // Emit the verification record for this call, now that its outcome
                // proxy is known. Absent for a call the verifier never judged
                // (policy-denied). Best-effort telemetry, like `record`.
                if let Some(mut rec) = verifications[i].take() {
                    rec.call_errored = call_errored;
                    self.record_verification(iter as u32, rec).await;
                }
            }

            // Keep the working set within budget before the next turn.
            let before = working.messages.len();
            let tokens_before = agent_context::bench_estimate_tokens(&working.messages);
            // The armed switch (if any) is consumed on this first compact; later
            // iterations pass `None` (an ordinary budget compaction).
            self.context
                .compact(working, &effective_budget, pending_switch.take())
                .instrument(tracing::info_span!("context.compact", iter))
                .await?;
            if !self.hooks.is_empty() && before != working.messages.len() {
                self.hooks
                    .on_compact(&agent_core::CompactionInfo {
                        messages_before: before,
                        messages_after: working.messages.len(),
                        tokens_before,
                        tokens_after: agent_context::bench_estimate_tokens(&working.messages),
                    })
                    .await;
            }

            // Non-convergence guard (see the counters declared above the loop).
            // This turn made tool calls (the no-tool-call branch returned or
            // continued earlier), and its results are now on the wire, so history
            // is well-formed for the finalize turn. If every call's signature was
            // already seen, the turn added no new action.
            if self.settings.max_unproductive_iters > 0 {
                let mut novel = false;
                for call in &assistant.tool_calls {
                    let sig = agent_core::fnv1a_hex(
                        format!(
                            "{}\u{0}{}",
                            call.name,
                            serde_json::to_string(&call.arguments).unwrap_or_default()
                        )
                        .as_bytes(),
                    );
                    // `insert` returns true when the signature is new to this run.
                    novel |= seen_tool_sigs.insert(sig);
                }
                if novel {
                    unproductive_iters = 0;
                } else {
                    unproductive_iters += 1;
                    if unproductive_iters >= self.settings.max_unproductive_iters {
                        tracing::warn!(
                            iter,
                            unproductive_iters,
                            max_unproductive_iters = self.settings.max_unproductive_iters,
                            "model re-issued only already-seen tool calls for \
                             {unproductive_iters} consecutive turns — forcing a finalize \
                             turn instead of spinning to max_iterations"
                        );
                        metrics.on_nonconvergence_stop();
                        nonconvergence_stop = true;
                        break;
                    }
                }
            }
        }

        // Step budget exhausted without the model volunteering a final answer.
        // Rather than discard the whole run, make ONE forced finalize turn: ask
        // for the best final answer now, with tools DISABLED so it cannot request
        // another tool call and loop again. This is a single shot outside the loop
        // (no recursion). An empty or failed finalize falls back to the DNF error
        // below, so we never return a fake-empty success.
        if nonconvergence_stop {
            tracing::warn!(
                max_iterations = self.settings.max_iterations,
                "non-convergence guard stopped the loop — forcing one finalize turn"
            );
        } else {
            tracing::warn!(
                max_iterations = self.settings.max_iterations,
                "reached max_iterations without a final answer — forcing one finalize turn"
            );
        }
        working
            .messages
            .push(Message::user(MAX_ITERATIONS_FINALIZE_NUDGE));
        let finalize_req = CompletionRequest {
            // Same capability gate as every in-loop turn — a non-vision model would
            // otherwise error the whole finalize on a lingering image block, turning the
            // salvage into a DNF exactly when it should rescue the run.
            messages: self.media_gated(working.messages.clone()),
            // No tools: the model must answer in text, not start another action.
            tools: Vec::new(),
            max_tokens: effective_max_tokens,
            temperature: self.settings.temperature,
            response_format: None,
            route: Some(agent_core::RouteHint {
                task_mode: Some(mode),
                role: Some(loop_route_role(mode)),
                ..Default::default()
            }),
        };
        let finalize = if self.settings.stream {
            let span = genai::chat_span!("provider.finalize", model, provider_name);
            genai::observe(
                &span,
                self.complete_streaming(provider, finalize_req, events)
                    .instrument(span.clone())
                    .await,
            )
        } else {
            let span = genai::chat_span!("provider.finalize", model, provider_name);
            genai::observe(
                &span,
                provider
                    .complete(finalize_req)
                    .instrument(span.clone())
                    .await
                    .map_err(anyhow::Error::from),
            )
        };
        self.memory.distill().await.ok();
        match finalize {
            Ok(resp) => {
                let assistant = resp.message.clone();
                let text = assistant.content_text();
                if !text.is_empty() {
                    working.messages.push(assistant.clone());
                    self.record("assistant", assistant).await;
                    // Mirror the loop's buffered-path echo so a live subscriber
                    // (the portal Agent view) still renders the forced answer.
                    if !self.settings.stream && events.has_subscribers() {
                        events.publish(agent_core::SessionEvent::TokenDelta { text: text.clone() });
                    }
                    return Ok(text);
                }
                tracing::warn!("finalize turn produced no text; recording a DNF");
            }
            Err(e) => tracing::warn!(error = %e, "finalize turn failed; recording a DNF"),
        }
        if nonconvergence_stop {
            anyhow::bail!(
                "non-convergence guard stopped the loop after {} unproductive iterations \
                 (only already-seen tool calls), and the forced finalize turn produced no answer",
                self.settings.max_unproductive_iters
            )
        }
        anyhow::bail!(
            "reached max_iterations ({}) without a final answer",
            self.settings.max_iterations
        )
    }

    /// Consume the provider's chunk stream into a single `CompletionResponse`,
    /// echoing assistant text to stderr as it arrives.
    async fn complete_streaming(
        &self,
        provider: &Arc<dyn LlmProvider>,
        req: CompletionRequest,
        events: &crate::SessionEvents,
    ) -> anyhow::Result<CompletionResponse> {
        let mut stream = provider.stream(req).await?;
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut finish_reason = String::from("stop");
        let mut usage = None;
        let mut echoed = false;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if !chunk.delta_text.is_empty() {
                eprint!("{}", chunk.delta_text);
                let _ = std::io::stderr().flush();
                echoed = true;
                // Publish the delta to any live observer (docs/design/portal). Guard
                // on subscribers so the unobserved hot path allocates nothing extra.
                if events.has_subscribers() {
                    events.publish(agent_core::SessionEvent::TokenDelta {
                        text: chunk.delta_text.clone(),
                    });
                }
                content.push_str(&chunk.delta_text);
            }
            if let Some(tc) = chunk.tool_call {
                tool_calls.push(tc);
            }
            if let Some(fr) = chunk.finish_reason {
                finish_reason = fr;
            }
            if let Some(u) = chunk.usage {
                usage = Some(u);
            }
        }
        if echoed {
            eprintln!();
        }

        Ok(CompletionResponse {
            message: Message {
                role: Role::Assistant,
                // The streaming path accumulates text deltas only.
                content: if content.is_empty() {
                    Vec::new()
                } else {
                    vec![agent_core::ContentBlock::text(content)]
                },
                tool_calls,
                tool_call_id: None,
            },
            finish_reason,
            usage,
        })
    }

    async fn record(&self, kind: &str, message: Message) {
        self.append_event(MemoryEvent {
            kind: kind.to_string(),
            message,
            ts_ms: now_ms(),
            session_id: self.settings.session_id.clone(),
            user: String::new(),
            usage: None,
            iter: None,
            verification: None,
            review: None,
            dimensional: None,
            draft: None,
            feedback: None,
        })
        .await;
    }

    /// Record a per-turn token-usage event (routed to `agent_usage` by the sink).
    async fn record_usage(&self, iter: u32, usage: &agent_core::Usage) {
        self.append_event(MemoryEvent {
            kind: "usage".to_string(),
            message: Message::assistant(String::new()),
            ts_ms: now_ms(),
            session_id: self.settings.session_id.clone(),
            user: String::new(),
            usage: Some(usage.clone()),
            iter: Some(iter),
            verification: None,
            review: None,
            dimensional: None,
            draft: None,
            feedback: None,
        })
        .await;
    }

    /// Record one tool-call verification (routed to `agent_verifications` by the
    /// sink). Telemetry-only, like [`record_usage`](Self::record_usage): a
    /// dropped sink loses only the analytics row, never the loop.
    async fn record_verification(&self, iter: u32, rec: agent_core::VerificationRecord) {
        self.append_event(MemoryEvent {
            kind: "verification".to_string(),
            message: Message::assistant(String::new()),
            ts_ms: now_ms(),
            session_id: self.settings.session_id.clone(),
            user: String::new(),
            usage: None,
            iter: Some(iter),
            verification: Some(rec),
            review: None,
            dimensional: None,
            draft: None,
            feedback: None,
        })
        .await;
    }

    /// Record one code-review run (routed to `agent_reviews` by the sink) and fire
    /// the review-run metrics. Telemetry-only, like [`record_verification`]: a
    /// dropped sink loses only the analytics row, never the review. `mode_via` names
    /// how the review was triggered (`explicit` for `agent --review`, `auto` in-loop).
    pub async fn record_review(&self, rec: agent_core::ReviewRecord) {
        let outcome = if rec
            .collectors
            .iter()
            .any(|c| c.status == agent_core::CollectStatus::Failed)
        {
            "partial"
        } else {
            "ok"
        };
        self.metrics.on_review_run(
            &rec.project,
            &rec.mode_via,
            outcome,
            rec.total_ms as f64 / 1000.0,
        );
        if rec.total_ms > 0 {
            self.metrics
                .on_review_parallelism(rec.sum_work_ms as f64 / rec.total_ms as f64);
        }
        tracing::info!(
            changed_files = rec.changed_files,
            findings = rec.findings,
            total_ms = rec.total_ms,
            critical = %rec.critical_path,
            "review recorded"
        );
        self.append_event(MemoryEvent {
            kind: "review".to_string(),
            message: Message::assistant(String::new()),
            ts_ms: now_ms(),
            session_id: self.settings.session_id.clone(),
            user: String::new(),
            usage: None,
            iter: None,
            verification: None,
            review: Some(rec),
            dimensional: None,
            draft: None,
            feedback: None,
        })
        .await;
    }

    async fn append_event(&self, mut event: MemoryEvent) {
        stamp_identity(&mut event);
        if let Err(e) = self.memory.append(event).await {
            tracing::warn!("episodic append failed: {e}");
        }
    }
}

// Multi-session pool — see agent/session_manager.rs (re-exported below).
mod session_manager;
pub use session_manager::*;
// The per-conversation `Session` handle + its turn loop — see agent/session.rs
// (re-exported below so `agent_runtime::Session` is unchanged).
mod session;
pub use session::Session;

/// Decide whether a per-turn verdict switches the session mode, updating the
/// hysteresis `history` in place. Returns `Some(new_mode)` on a switch. Pure (no
/// I/O) so the switch policy is unit-tested directly. Rules: the candidate must
/// differ from `current` and clear `floor`; then a *decisive* verdict (confidence
/// ≥ 0.9, i.e. a deterministic prefilter hit) switches immediately, while a weaker
/// (vote) verdict needs the same candidate to win `hysteresis` consecutive turns.
fn decide_switch(
    current: agent_core::TaskMode,
    candidate: agent_core::TaskMode,
    confidence: f32,
    floor: f32,
    hysteresis: usize,
    history: &mut std::collections::VecDeque<agent_core::TaskMode>,
) -> Option<agent_core::TaskMode> {
    let hysteresis = hysteresis.max(1);
    // No change, or too weak to consider: reset the streak and stay.
    if candidate == current || confidence < floor {
        history.clear();
        return None;
    }
    // Track consecutive proposals of this candidate (bounded to `hysteresis`).
    history.push_back(candidate);
    while history.len() > hysteresis {
        history.pop_front();
    }
    let streak = history
        .iter()
        .rev()
        .take_while(|m| **m == candidate)
        .count();
    let decisive = confidence >= 0.9;
    if !decisive && streak < hysteresis {
        return None;
    }
    history.clear();
    Some(candidate)
}

/// How many recent working messages the per-turn dimension pass reviews.
const DIMENSION_WINDOW: usize = 16;
/// How many bullets a per-dimension recall pulls in on a switch.
const DIMENSION_RECALL_LIMIT: usize = 5;

/// Stamp the **verified** owning identity onto an event at the single emit funnel,
/// sourced from ambient `current_identity()` — never a model-supplied value. Runs on
/// the identity-scoped loop task (the `record*` callers are on the turn loop), so the
/// scope is live; outside a scope the fields keep their defaults. In the CLI the
/// scoped `session` equals `settings.session_id`, so this is a no-op there; in the
/// multi-session server it corrects the otherwise process-global `session_id` and
/// supplies the per-tenant `user`. Extracted so the funnel is unit-testable.
fn stamp_identity(event: &mut MemoryEvent) {
    if let Some(key) = agent_core::current_identity() {
        event.user = key.user.as_str().to_string();
        event.session_id = key.session.as_str().to_string();
    }
}

/// Options for [`resolve_cwd`]. Reserves the child-session inheritance seam
/// (`inherited_workspace`, always `None` until increment 8) so the signature is
/// stable across that later build (docs/design/review-fleet/08-child-sessions.md).
#[derive(Debug, Default, Clone)]
pub(crate) struct CwdOpts {
    /// An explicit working directory pinned **within** the session root (the
    /// deferred `OpenRequest.working_dir`, multi-session 05b); `confine`d, so an
    /// escape is rejected. `None` ⇒ the session root itself.
    pub working_dir: Option<String>,
    /// A workspace inherited from a parent session (child sessions, increment 8).
    /// Always `None` today — the reserved seam.
    pub inherited_workspace: Option<PathBuf>,
}

/// Resolve a session's working directory (review-fleet C4 — the foundation for
/// "N repos in one process"). One resolver so the child-inheritance branch plugs in
/// later without reopening this seam:
///
/// - `fleet_root` unset ⇒ the shared `fallback` (today's `settings.cwd`); **no
///   behavior change** for non-fleet callers.
/// - `opts.inherited_workspace` ⇒ used as-is (child sessions; inc 8, always `None`).
/// - otherwise the session root is `key.path_under(root)` = `root/<user>/<session>`,
///   both segments `safe_segment`-guarded so the join cannot escape `root`; the dir
///   is created `0700` if absent. An explicit `opts.working_dir` is then pinned
///   within that root via [`confine`](agent_core::confine).
///
/// **Fail-closed:** a hostile key (rejected by `safe_segment`) or a `working_dir`
/// that escapes the root returns `Err` — never a silent shared or escaped path.
fn resolve_cwd(
    key: &agent_core::SessionKey,
    fleet_root: Option<&Path>,
    fallback: &Path,
    opts: &CwdOpts,
) -> std::result::Result<PathBuf, String> {
    let Some(root) = fleet_root else {
        return Ok(fallback.to_path_buf());
    };
    // Child sessions inherit the parent's workspace, not one derived from their own
    // key (inc 8 fills this; the invariant is child ⊆ parent ⊆ fleet_root).
    if let Some(inherited) = &opts.inherited_workspace {
        return Ok(inherited.clone());
    }
    let base = key.path_under(root).map_err(|e| e.to_string())?;
    ensure_dir_0700(&base)?;
    match opts.working_dir.as_deref().filter(|s| !s.is_empty()) {
        // `confine` canonicalizes and rejects an escape (incl. via a planted
        // symlink) — never a lexical join alone.
        Some(wd) => agent_core::confine(&base, wd),
        None => Ok(base),
    }
}

/// Create `dir` (and parents) if absent, `0700` on unix so a session's workspace is
/// not group/other-readable. Idempotent — an existing dir is left as-is.
fn ensure_dir_0700(dir: &Path) -> std::result::Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
        .map_err(|e| format!("creating session workspace {}: {e}", dir.display()))
}

/// Resolve a tool for dispatch: a session-bound override (e.g. a review session's
/// `git_*` rebound to the reviewed repo) shadows the backend's same-named tool.
fn lookup_tool(
    overrides: &ToolRegistry,
    tools: &ToolRegistry,
    name: &str,
) -> Option<Arc<dyn Tool>> {
    overrides.get(name).or_else(|| tools.get(name))
}

/// Wrap the recent working-set tail as synthetic `MemoryEvent`s for the per-step
/// dimension pass (adaptive-cognition 03) — "what just happened" this turn.
fn recent_events(messages: &[Message], n: usize) -> Vec<MemoryEvent> {
    let start = messages.len().saturating_sub(n);
    messages[start..]
        .iter()
        .map(|m| MemoryEvent {
            kind: "step".to_string(),
            message: m.clone(),
            ts_ms: 0,
            session_id: String::new(),
            user: String::new(),
            usage: None,
            iter: None,
            verification: None,
            review: None,
            dimensional: None,
            draft: None,
            feedback: None,
        })
        .collect()
}

/// The dimensions worth recalling when *entering* a mode — the before/after
/// table's "pull in fresh" column (docs/design/adaptive-cognition/02-compaction.md
/// + 03-memory.md). `Other` pulls nothing.
fn recall_dims_for(mode: agent_core::TaskMode) -> &'static [&'static str] {
    use agent_core::TaskMode::*;
    match mode {
        Implement => &["coding", "testing"],
        Debug => &["coding", "testing"],
        Review => &["coding", "git", "project"],
        Design => &["project", "docs"],
        Explain => &["user"],
        Other => &[],
    }
}

/// The [`agent_core::RouteRole`] the main loop stamps for a turn in `mode`. A
/// review-mode session (seeded by `seed_review`, or classified `Review`) IS
/// review work, so it routes as `Review` — that is the signal a `task-router`
/// `role = "review"` rule matches, so putting the review fleet on the router
/// (gap §8.7 item 1) actually governs the review generation, not just the
/// pool-side digest/summary helpers. Every other mode keeps the `Main` slot.
/// Shared by the in-loop and finalize turns so the two never drift.
fn loop_route_role(mode: agent_core::TaskMode) -> agent_core::RouteRole {
    match mode {
        agent_core::TaskMode::Review => agent_core::RouteRole::Review,
        _ => agent_core::RouteRole::Main,
    }
}

/// Which classification stage produced a verdict, from its `reason` prefix — a
/// metric label (`prefilter` | `vote` | `failsafe`), never the raw prompt.
fn classify_via(reason: &str) -> &'static str {
    if reason.starts_with("deterministic") {
        "prefilter"
    } else if reason.starts_with("pool vote") {
        "vote"
    } else {
        "failsafe"
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The nudge appended after a truncated turn, which the loop drops from the prompt:
/// the model starts its answer (or its tool call) again, more briefly.
const TRUNCATION_NUDGE: &str = "Your previous message ran past the output-token limit \
and was discarded. Respond again, more briefly: either call a tool (send the whole tool \
call), or write your complete final answer concisely.";

/// Sent when a turn produced an empty completion (no text, no tool call, and not a
/// truncation). An empty stop is a degraded-provider non-answer, not a final answer, so
/// the loop nudges rather than returning it as a fake-empty success.
const EMPTY_ANSWER_NUDGE: &str = "Your previous message was empty. Either take the next \
action by calling a tool, or, if you are done, write your complete final answer now — an \
empty response is not an answer.";

/// Sent on the single forced finalize turn after the step budget is exhausted.
/// Tools are disabled for that turn, so the model must produce its best final
/// answer as text (a partial-but-real review beats discarding the whole run).
const MAX_ITERATIONS_FINALIZE_NUDGE: &str = "You have reached your step budget and cannot \
take any more actions or call any more tools. Using only what you have already gathered, \
write your best and most complete final answer now. Do not ask to continue — this is your \
last turn.";

/// Tools a review session may use: read-only inspection only. A reviewer reads a
/// diff and cites `file:line` — it must never mutate the tree, and heavy explorers
/// (bash, full-text `search`, AST indexing, `edit`/`write_file`/`apply_patch`) burn
/// the step budget without concluding (learned running the fleet on l2). `seed_review`
/// restricts the advertised schemas to this set; the loop's dispatch then refuses any
/// tool not advertised, so an injected `bash`/`write_file` call from a hostile diff
/// cannot run even though the process registry still contains those tools.
/// Per-session token spend (CP-06b): what the loop has consumed across every turn
/// of one [`Session`], plus an optional hard cap. An ordinary session has no cap
/// and only accumulates; a campaign worker session is seeded with the campaign
/// policy's `max_worker_tokens_per_leaf`, and the loop fails the turn with
/// [`BudgetExceeded`] the moment the total passes it — the leaf then fails
/// instead of spending without bound. Sums saturate: a provider's counts can
/// never overflow the total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spend {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cap: Option<u64>,
}

impl Spend {
    /// `tokens_in + tokens_out`, saturating.
    pub fn total(&self) -> u64 {
        self.tokens_in.saturating_add(self.tokens_out)
    }
    /// Whether the total has passed the cap (never true without a cap).
    pub fn exceeded(&self) -> bool {
        self.cap.is_some_and(|cap| self.total() > cap)
    }
    pub(crate) fn add(&mut self, tokens_in: u64, tokens_out: u64) {
        self.tokens_in = self.tokens_in.saturating_add(tokens_in);
        self.tokens_out = self.tokens_out.saturating_add(tokens_out);
    }
}

/// The loop stopped because the session's [`Spend`] cap was passed. Carried as
/// the `anyhow::Error` a `Session::send` returns; downcast it with
/// `err.downcast_ref::<BudgetExceeded>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetExceeded {
    pub used: u64,
    pub cap: u64,
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "token budget exceeded: used {} of cap {}",
            self.used, self.cap
        )
    }
}

impl std::error::Error for BudgetExceeded {}

/// The tools a review session is seeded with ([`Session::seed_review`]). `search` is
/// deliberately NOT here: the process-wide index is of another tree (the fleet's own
/// checkout), so a review only gets a `search` bound to its own repo's index, added
/// per review by `bind_review_workspace` (review-graph 5b-ii). Adding it here would leak
/// the other tree into every review without a row index. Dispatch enforces each
/// session's *advertised* set, which is this list plus that one bound tool.
const REVIEW_READONLY_TOOLS: &[&str] = &[
    "read_file",
    "grep",
    "find",
    "ls",
    "git_diff",
    "git_read",
    "git_log",
    "git_grep",
    "git_status",
    "git_tree",
];

/// Output-token floor for a review turn. A reasoning model's final review needs
/// room — 4096 truncated a real l2 review to `finish=length`. In review mode
/// `run_loop` raises `max_tokens` to this floor; an operator's explicit higher
/// value is preserved (it is a floor, not an override).
const REVIEW_MAX_TOKENS_FLOOR: u32 = 8192;

/// The USD cost of one model turn. A cost already stamped on the usage wins —
/// the task-router prices a routed turn by the card of the upstream that
/// actually served it, which the loop (keyed on the configured `model`) cannot
/// see. Otherwise price `model` from the `fallback` table (`None` without the
/// `tokenizer` feature ⇒ no cost recorded).
fn turn_cost(
    model: &str,
    usage: &agent_core::Usage,
    fallback: Option<&dyn agent_core::Prices>,
) -> Option<(agent_core::Cost, agent_core::CostStatus)> {
    match &usage.cost {
        Some(c) => Some((*c, agent_core::CostStatus::Actual)),
        None => fallback.map(|p| agent_core::calculate_cost(model, usage, p)),
    }
}

/// How many back-to-back truncated completions the loop will nudge through
/// before giving up. A truncated response is never a final answer, so we let
/// the model continue — but a model that truncates *every* turn must fail
/// honestly (the caller records a DNF) instead of spinning to `max_iterations`
/// burning tokens on a response that never lands.
const MAX_CONSECUTIVE_TRUNCATIONS: u32 = 3;

/// Whether a provider's `finish_reason` means the completion was truncated at
/// the output-token cap rather than finished. OpenAI-family servers report
/// `"length"`; Anthropic reports `"max_tokens"`. The value is provider-
/// controlled (untrusted), so match case-insensitively and treat anything else
/// as a normal stop — the fail-safe direction (a mislabelled stop is returned,
/// never silently looped).
fn is_truncated_finish(finish_reason: &str) -> bool {
    finish_reason.eq_ignore_ascii_case("length") || finish_reason.eq_ignore_ascii_case("max_tokens")
}

/// Total bytes an observation carries — its text plus any media payload. Used
/// for telemetry so an image-bearing result isn't reported as near-zero.
/// The metric/span label for a verifier verdict (a bounded enum, never free text).
fn verdict_label(v: &agent_core::VerifyVerdict) -> &'static str {
    match v {
        agent_core::VerifyVerdict::Allow => "allow",
        agent_core::VerifyVerdict::Revise(_) => "revise",
        agent_core::VerifyVerdict::Deny(_) => "deny",
    }
}

fn observation_bytes(o: &agent_core::Observation) -> usize {
    o.content.len()
        + o.blocks
            .iter()
            .map(|b| match b {
                agent_core::ContentBlock::Text { text } => text.len(),
                agent_core::ContentBlock::Image { data, .. }
                | agent_core::ContentBlock::Document { data, .. } => data.len(),
            })
            .sum::<usize>()
}

/// Run a tool with a wall-clock timeout **and** panic isolation, always returning
/// an [`Observation`] — a hung or panicking tool becomes an error observation fed
/// back to the model, so one bad tool never freezes or crashes the loop.
///
/// The tool runs on its own task, so a panic surfaces as a `JoinError` rather than
/// unwinding the loop's task / aborting the process. On timeout the task is aborted
/// so the hung work actually stops. `timeout_secs == 0` disables the timeout (e.g.
/// when `bash`'s own timeout is the intended bound).
async fn run_tool_guarded(
    tool: Arc<dyn Tool>,
    args: serde_json::Value,
    cwd: PathBuf,
    timeout_secs: u64,
) -> Observation {
    // The turn's scope rides into the tool task, so a tool backed by a remote seam
    // acts for the same caller (S9).
    let carried = agent_core::RequestScope::current();
    let handle = tokio::spawn(agent_core::scope_request(carried, async move {
        tool.execute(args, &ToolContext { cwd }).await
    }));

    let outcome = if timeout_secs == 0 {
        handle.await
    } else {
        let abort = handle.abort_handle();
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), handle).await {
            Ok(joined) => joined,
            Err(_elapsed) => {
                abort.abort();
                return Observation::error(format!(
                    "tool timed out after {timeout_secs}s and was aborted"
                ));
            }
        }
    };

    match outcome {
        Ok(Ok(obs)) => obs,
        Ok(Err(e)) => Observation::error(format!("tool errored: {e}")),
        Err(join_err) if join_err.is_panic() => {
            Observation::error("tool panicked (isolated; the run continues)")
        }
        Err(join_err) => Observation::error(format!("tool task failed: {join_err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{TaskMode, ToolCall};
    use agent_testkit::{
        final_turn, tool_turn, truncated_turn, truncated_turn_with, EchoTool, FnProvider,
        RecordingMemory, ScriptedProvider, StaticContext,
    };
    use rstest::rstest;
    use serde_json::json;
    use std::collections::VecDeque;

    // ---- R2: identity stamping at the emit funnel -----------------------

    fn bare_event() -> MemoryEvent {
        MemoryEvent {
            kind: "goal".into(),
            message: agent_core::Message::user("hi"),
            ts_ms: 0,
            session_id: String::new(),
            user: String::new(),
            usage: None,
            iter: None,
            verification: None,
            review: None,
            dimensional: None,
            draft: None,
            feedback: None,
        }
    }

    #[tokio::test]
    async fn positive_stamp_identity_sets_user_and_session_from_scope() {
        let key = agent_core::SessionKey::parse("alice", "sess-7").unwrap();
        agent_core::scope(key, async {
            let mut e = bare_event();
            stamp_identity(&mut e);
            assert_eq!(
                e.user, "alice",
                "verified user stamped from ambient identity"
            );
            assert_eq!(
                e.session_id, "sess-7",
                "per-turn session stamped, not process-global"
            );
        })
        .await;
    }

    #[test]
    fn corner_stamp_identity_no_scope_leaves_defaults() {
        // Emitted outside any identity scope (e.g. startup) ⇒ empty, not a panic.
        let mut e = bare_event();
        stamp_identity(&mut e);
        assert_eq!(e.user, "");
        assert_eq!(e.session_id, "");
    }

    // ---- R1a: per-session working directory (resolve_cwd) ---------------

    fn skey(user: &str, session: &str) -> agent_core::SessionKey {
        agent_core::SessionKey::parse(user, session).unwrap()
    }

    /// A key with UNVALIDATED (hostile) segments — `new` trusts, unlike `parse` —
    /// so `resolve_cwd`'s own `safe_segment` gate is what must reject it.
    fn hostile_key(user: &str, session: &str) -> agent_core::SessionKey {
        agent_core::SessionKey {
            user: agent_core::UserId::new(user),
            session: agent_core::SessionId::new(session),
        }
    }

    #[test]
    fn positive_cwd_derives_from_session_key() {
        let root = agent_testkit::tempdir();
        let fallback = agent_testkit::tempdir();
        let cwd = resolve_cwd(
            &skey("alice", "sess1"),
            Some(&root),
            &fallback,
            &CwdOpts::default(),
        )
        .unwrap();
        assert_eq!(cwd, root.join("alice").join("sess1"));
        assert!(cwd.is_dir(), "session workspace created");
    }

    #[test]
    fn positive_two_sessions_get_disjoint_cwds() {
        let root = agent_testkit::tempdir();
        let fb = agent_testkit::tempdir();
        let a = resolve_cwd(&skey("u", "a"), Some(&root), &fb, &CwdOpts::default()).unwrap();
        let b = resolve_cwd(&skey("u", "b"), Some(&root), &fb, &CwdOpts::default()).unwrap();
        assert_ne!(a, b, "distinct sessions ⇒ distinct workspaces");
    }

    #[test]
    fn negative_missing_fleet_root_falls_back_to_settings_cwd() {
        let fb = agent_testkit::tempdir();
        let cwd = resolve_cwd(&skey("u", "s"), None, &fb, &CwdOpts::default()).unwrap();
        assert_eq!(cwd, fb, "unset fleet_root ⇒ shared cwd, unchanged");
    }

    #[test]
    fn corner_repeated_open_same_key_reuses_dir() {
        let root = agent_testkit::tempdir();
        let fb = agent_testkit::tempdir();
        let k = skey("u", "s");
        let a = resolve_cwd(&k, Some(&root), &fb, &CwdOpts::default()).unwrap();
        let b = resolve_cwd(&k, Some(&root), &fb, &CwdOpts::default()).unwrap();
        assert_eq!(a, b);
        assert!(a.is_dir());
    }

    #[test]
    fn boundary_working_dir_within_root_is_accepted() {
        let root = agent_testkit::tempdir();
        let fb = agent_testkit::tempdir();
        let base = root.join("u").join("s");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let opts = CwdOpts {
            working_dir: Some("sub".into()),
            ..Default::default()
        };
        let cwd = resolve_cwd(&skey("u", "s"), Some(&root), &fb, &opts).unwrap();
        assert_eq!(
            cwd.canonicalize().unwrap(),
            base.join("sub").canonicalize().unwrap()
        );
    }

    #[rstest]
    #[case::traversal_user("..", "s")]
    #[case::traversal_session("u", "..")]
    #[case::separator("u", "a/b")]
    #[case::leading_dash("-rf", "s")]
    fn adversarial_traversal_session_id_rejected(#[case] user: &str, #[case] session: &str) {
        let root = agent_testkit::tempdir();
        let fb = agent_testkit::tempdir();
        assert!(
            resolve_cwd(
                &hostile_key(user, session),
                Some(&root),
                &fb,
                &CwdOpts::default()
            )
            .is_err(),
            "hostile key {user}/{session} must be rejected, not silently mapped"
        );
    }

    #[test]
    fn adversarial_working_dir_escaping_root_rejected() {
        let root = agent_testkit::tempdir();
        let fb = agent_testkit::tempdir();
        let opts = CwdOpts {
            working_dir: Some("../../etc".into()),
            ..Default::default()
        };
        assert!(resolve_cwd(&skey("u", "s"), Some(&root), &fb, &opts).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn adversarial_symlink_escape_blocked() {
        let root = agent_testkit::tempdir();
        let outside = agent_testkit::tempdir();
        let fb = agent_testkit::tempdir();
        let base = root.join("u").join("s");
        std::fs::create_dir_all(&base).unwrap();
        // Attacker code plants a symlink inside the session root pointing outside it;
        // confine canonicalizes and rejects a write that would escape through it.
        std::os::unix::fs::symlink(&outside, base.join("escape")).unwrap();
        let opts = CwdOpts {
            working_dir: Some("escape".into()),
            ..Default::default()
        };
        assert!(
            resolve_cwd(&skey("u", "s"), Some(&root), &fb, &opts).is_err(),
            "symlink escape must be blocked by confine"
        );
    }

    // ---- read_confined_body: draft-body read (confine + cap) ------------

    /// desc: a body under the root reads back whole with `truncated` reflecting the cap.
    /// The `expected` columns are the returned body and the truncated flag.
    #[rstest]
    #[case::positive_returns_body(
        "an ASCII body under the root reads back verbatim, untruncated",
        "hello review",
        1024,
        "hello review",
        false
    )]
    #[case::corner_crlf_and_unicode_body(
        "CRLF + multibyte content is preserved when it fits the cap",
        "line1\r\nüni—çødé ✅\r\n",
        1024,
        "line1\r\nüni—çødé ✅\r\n",
        false
    )]
    #[case::boundary_body_exactly_at_cap(
        "a body exactly at the cap is whole and NOT truncated (len == cap)",
        "0123456789",
        10,
        "0123456789",
        false
    )]
    #[case::adversarial_body_over_cap_sets_truncated(
        "a body one byte over the cap yields the capped prefix and truncated=true",
        "0123456789X",
        10,
        "0123456789",
        true
    )]
    #[tokio::test]
    async fn read_confined_body_table(
        #[case] desc: &str,
        #[case] contents: &str,
        #[case] cap: usize,
        #[case] want_body: &str,
        #[case] want_truncated: bool,
    ) {
        let root = agent_testkit::tempdir();
        let dir = root.join("runpod").join("host").join("reviews");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pr-1-rabc.md");
        std::fs::write(&path, contents).unwrap();
        let (body, truncated) = read_confined_body(&root, &path.to_string_lossy(), cap)
            .await
            .expect("read confined body");
        assert_eq!(body, want_body, "{desc}: body");
        assert_eq!(truncated, want_truncated, "{desc}: truncated");
    }

    #[tokio::test]
    async fn negative_read_confined_body_missing_file_errors() {
        // A record that points at a non-existent (but in-root) file surfaces an error, not a
        // panic or a silent empty body.
        let root = agent_testkit::tempdir();
        let path = root
            .join("runpod")
            .join("host")
            .join("reviews")
            .join("gone.md");
        let got = read_confined_body(&root, &path.to_string_lossy(), 1024).await;
        assert!(got.is_err(), "a missing draft file is a surfaced error");
    }

    #[tokio::test]
    async fn adversarial_read_confined_body_path_outside_root_refused() {
        // A tampered `draft_path` pointing OUTSIDE the fleet root is refused before any read —
        // the store is untrusted, so a path that is not under the root cannot be read.
        let root = agent_testkit::tempdir();
        let outside = agent_testkit::tempdir();
        let secret = outside.join("secret.md");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        let got = read_confined_body(&root, &secret.to_string_lossy(), 1024).await;
        assert!(
            got.is_err(),
            "a draft_path outside the fleet root must be refused"
        );
    }

    #[tokio::test]
    async fn adversarial_read_confined_body_symlink_escape_refused() {
        // A symlink INSIDE the root pointing outside it is caught by `confine`'s canonicalize
        // (a compromised store could plant the path; the file itself could be a planted link).
        let root = agent_testkit::tempdir();
        let outside = agent_testkit::tempdir();
        let secret = outside.join("secret.md");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        let dir = root.join("runpod").join("host").join("reviews");
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("escape.md");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let got = read_confined_body(&root, &link.to_string_lossy(), 1024).await;
        assert!(
            got.is_err(),
            "a symlink escaping the fleet root must be refused by confine"
        );
    }

    // ---- EngineDraftReader: read_body (cross-root → None, review-fleet C14 / CH5) --------

    /// A reader rooted at `root`, backed by a history mapping `"rid"` → a `drafted` record with
    /// the given `draft_path`. (Reuses [`MapHistory`], defined below in the same module.)
    fn reader_with(root: &Path, draft_path: &str) -> EngineDraftReader {
        let rec = agent_core::ReviewDraftRecord {
            review_id: "rid".into(),
            repo: "runpod__host".into(),
            pr_number: 7,
            head_sha: "sha".into(),
            risk_score: 1.0,
            gate_failed: false,
            n_findings: 0,
            files_changed: 0,
            additions: 0,
            deletions: 0,
            draft_path: draft_path.to_string(),
            status: "drafted".into(),
            requested_by: Vec::new(),
            approved_by: String::new(),
            pr_created_at_ms: 0,
            reviewed_at_ms: 0,
            condensed: String::new(),
            one_line: String::new(),
        };
        let mut map = std::collections::HashMap::new();
        map.insert("rid".to_string(), rec);
        EngineDraftReader {
            history: Arc::new(MapHistory(map)),
            fleet_root: root.to_path_buf(),
        }
    }

    /// desc: read_body serves an in-root draft, returns None for an unknown id, and — the CH5 fix
    /// — returns None (a clean `NotFound`, not a hard confine error) for a draft whose path lives
    /// under a *different* fleet root (still listed by `ListReviews`, unreadable here).
    /// expect: whether `Some(body)` comes back.
    #[rstest]
    #[case::positive_in_root_returns_body("an in-root draft → Some(body)", "in_root", true)]
    #[case::negative_unknown_id_is_none("an unknown review_id → None", "unknown", false)]
    #[case::corner_cross_root_is_none(
        "a draft under a different fleet root → None (CH5), not an error",
        "cross_root",
        false
    )]
    #[tokio::test]
    async fn read_body_cross_root_and_unknown(
        #[case] desc: &str,
        #[case] scenario: &str,
        #[case] want_some: bool,
    ) {
        use agent_core::FleetDraftReader;
        let root = agent_testkit::tempdir();
        let in_dir = root.join("runpod").join("host").join("reviews");
        std::fs::create_dir_all(&in_dir).unwrap();
        let in_path = in_dir.join("pr-7-rrid.md");
        std::fs::write(&in_path, "BODY").unwrap();
        // A draft file that lives under a *separate* root.
        let other_root = agent_testkit::tempdir();
        let other_path = other_root.join("pr-9.md");
        std::fs::write(&other_path, "OTHER").unwrap();

        let reader = match scenario {
            "cross_root" => reader_with(&root, &other_path.to_string_lossy()),
            // "in_root" and "unknown" both point at the in-root draft; "unknown" queries a
            // different id so the history lookup misses.
            _ => reader_with(&root, &in_path.to_string_lossy()),
        };
        let id = if scenario == "unknown" { "nope" } else { "rid" };
        let got = reader.read_body(id).await.expect(desc);
        assert_eq!(got.is_some(), want_some, "{desc}");
        if want_some {
            assert_eq!(got.unwrap().body, "BODY", "{desc}");
        }
    }

    /// desc (adversarial): a `draft_path` lexically under the root but symlinking *outside* it must
    /// still fail closed (`Err`), not read the escape target — the cross-root shortcut above only
    /// skips paths that aren't under the root at all; `confine` guards escapes from within it.
    #[cfg(unix)]
    #[tokio::test]
    async fn adversarial_read_body_symlink_escape_within_root_refused() {
        use agent_core::FleetDraftReader;
        let root = agent_testkit::tempdir();
        let secret_dir = agent_testkit::tempdir();
        let secret = secret_dir.join("secret.md");
        std::fs::write(&secret, "SECRET").unwrap();
        let link_dir = root.join("reviews");
        std::fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("pr-7.md"); // under the root lexically…
        std::os::unix::fs::symlink(&secret, &link).unwrap(); // …but resolves outside it.
        let reader = reader_with(&root, &link.to_string_lossy());
        let got = reader.read_body("rid").await;
        assert!(
            got.is_err(),
            "a symlink escaping the fleet root must fail closed, not read the target"
        );
    }

    // ---- EngineDraftEditor: update_body (status gate + confine + cap) ----

    /// A `FleetHistory` fake mapping review_id → a preset record, so the editor's lookup is
    /// exercised without a store. `prior` is unused on this path.
    struct MapHistory(std::collections::HashMap<String, agent_core::ReviewDraftRecord>);
    #[async_trait::async_trait]
    impl agent_core::FleetHistory for MapHistory {
        async fn prior(
            &self,
            _repo: &str,
            _pr: u64,
        ) -> agent_core::Result<agent_core::PriorReview> {
            Ok(agent_core::PriorReview {
                last_draft: None,
                open_items: Vec::new(),
            })
        }
        async fn draft_by_id(
            &self,
            review_id: &str,
        ) -> agent_core::Result<Option<agent_core::ReviewDraftRecord>> {
            Ok(self.0.get(review_id).cloned())
        }
    }

    /// A tempdir fleet root with a draft `.md` at `<root>/runpod/host/reviews/pr-7-rrid.md`
    /// carrying `status`, plus the matching record. Returns `(root, editor)` ready to drive.
    /// An editor over `history` and `root`.
    fn test_editor(history: Arc<dyn agent_core::FleetHistory>, root: PathBuf) -> EngineDraftEditor {
        EngineDraftEditor {
            history,
            fleet_root: root,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// A body-only edit with no hash check (the pre-2b-ii shape).
    fn body_edit(body: &str) -> agent_core::DraftEdit {
        agent_core::DraftEdit {
            body: body.into(),
            ..Default::default()
        }
    }

    fn editor_setup(status: &str) -> (PathBuf, EngineDraftEditor) {
        let root = agent_testkit::tempdir();
        let dir = root.join("runpod").join("host").join("reviews");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pr-7-rrid.md");
        std::fs::write(&path, "ORIGINAL").unwrap();
        let rec = agent_core::ReviewDraftRecord {
            review_id: "rid".into(),
            repo: "runpod__host".into(),
            pr_number: 7,
            head_sha: "sha".into(),
            risk_score: 1.0,
            gate_failed: false,
            n_findings: 0,
            files_changed: 0,
            additions: 0,
            deletions: 0,
            draft_path: path.to_string_lossy().into_owned(),
            status: status.into(),
            requested_by: Vec::new(),
            approved_by: String::new(),
            pr_created_at_ms: 0,
            reviewed_at_ms: 0,
            condensed: String::new(),
            one_line: String::new(),
        };
        let mut map = std::collections::HashMap::new();
        map.insert("rid".to_string(), rec);
        let editor = test_editor(Arc::new(MapHistory(map)), root.clone());
        (root, editor)
    }

    /// A drafted record with short versions, its `.md` ("ORIGINAL"), and an editor and a
    /// reader over it.
    fn short_setup() -> (PathBuf, EngineDraftEditor, EngineDraftReader) {
        let root = agent_testkit::tempdir();
        let dir = root.join("runpod").join("host").join("reviews");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pr-7-rrid.md");
        std::fs::write(&path, "ORIGINAL").unwrap();
        let rec = agent_core::ReviewDraftRecord {
            condensed: "- a\n".into(),
            one_line: "one".into(),
            ..agent_core::ReviewDraftRecord::from_facts(
                "rid",
                "runpod__host",
                7,
                &agent_core::ReviewFacts::default(),
                path.to_string_lossy().into_owned(),
                agent_core::draft_status::DRAFTED,
            )
        };
        let map: std::collections::HashMap<_, _> = [("rid".to_string(), rec)].into();
        let editor = test_editor(Arc::new(MapHistory(map.clone())), root.clone());
        let reader = EngineDraftReader {
            history: Arc::new(MapHistory(map)),
            fleet_root: root.clone(),
        };
        (root, editor, reader)
    }

    /// desc: 2b-ii — a save edits the body and/or the short versions; the short versions go
    /// to the sidecar (read straight back, no history row); the body hash refuses a stale
    /// resend; editing the body marks the condensed review stale, editing that clears it.
    /// expect: the outcome, then what a reader sees.
    #[rstest]
    #[case::positive_edit_condensed_saves("ORIGINAL", Some("- b\n"), None, true, "updated", ("ORIGINAL", "- b\n", "one", false))]
    #[case::positive_edit_one_line_saves("ORIGINAL", None, Some("two"), true, "updated", ("ORIGINAL", "- a\n", "two", false))]
    #[case::positive_edit_full_body_marks_condensed_stale("NEW", None, None, true, "updated", ("NEW", "- a\n", "one", true))]
    #[case::corner_edit_condensed_only_leaves_stale_clear("ORIGINAL", Some("- b\n"), None, true, "updated", ("ORIGINAL", "- b\n", "one", false))]
    #[case::corner_body_and_condensed_together_not_stale("NEW", Some("- b\n"), None, true, "updated", ("NEW", "- b\n", "one", false))]
    #[case::corner_empty_condensed_body_clears("ORIGINAL", Some(""), Some(""), true, "updated", ("ORIGINAL", "", "", false))]
    #[case::corner_nothing_changed_writes_nothing("ORIGINAL", None, None, true, "updated", ("ORIGINAL", "- a\n", "one", false))]
    #[case::adversarial_stale_body_resend_rejected("NEW", Some("- b\n"), None, false, "conflict", ("ORIGINAL", "- a\n", "one", false))]
    #[tokio::test]
    async fn update_short_versions(
        #[case] body: &str,
        #[case] condensed: Option<&str>,
        #[case] one_line: Option<&str>,
        #[case] fresh_sha: bool,
        #[case] want_tag: &str,
        #[case] want: (&str, &str, &str, bool),
    ) {
        use agent_core::{FleetDraftEditor, FleetDraftReader};
        let (_root, editor, reader) = short_setup();
        let sha = if fresh_sha {
            agent_core::body_sha256("ORIGINAL")
        } else {
            agent_core::body_sha256("someone else's body")
        };
        let edit = agent_core::DraftEdit {
            body: body.into(),
            condensed: condensed.map(str::to_string),
            one_line: one_line.map(str::to_string),
            expected_body_sha256: sha,
        };
        let tag = match editor.update("rid", &edit).await.unwrap() {
            agent_core::UpdateOutcome::Updated { .. } => "updated",
            agent_core::UpdateOutcome::Conflict => "conflict",
            _ => "other",
        };
        assert_eq!(tag, want_tag);
        let got = reader.read_body("rid").await.unwrap().unwrap();
        assert_eq!(
            (
                got.body.as_str(),
                got.record.condensed.as_str(),
                got.record.one_line.as_str(),
                got.condensed_stale
            ),
            want
        );
    }

    /// desc: a sidecar that is malformed, oversized or a symlink out of the root is ignored:
    /// the recorded short versions stand.
    /// expect: the reader shows the record's versions.
    #[rstest]
    #[case::adversarial_malformed_sidecar("garbage")]
    #[case::adversarial_oversized_sidecar("huge")]
    #[case::adversarial_symlink_sidecar_out_of_root("symlink")]
    #[case::adversarial_multiline_one_line_in_sidecar("multiline")]
    #[tokio::test]
    async fn hostile_sidecar_is_ignored(#[case] kind: &str) {
        use agent_core::FleetDraftReader;
        let (root, _editor, reader) = short_setup();
        let side = root
            .join("runpod")
            .join("host")
            .join("reviews")
            .join("pr-7-rrid.md.short.json");
        let evil = r#"{"condensed":"- evil\n","one_line":"evil","condensed_stale":true}"#;
        match kind {
            "garbage" => std::fs::write(&side, "{not json").unwrap(),
            "multiline" => std::fs::write(
                &side,
                r#"{"condensed":"- a\n","one_line":"ok\n## Approve"}"#,
            )
            .unwrap(),
            "huge" => std::fs::write(
                &side,
                format!(
                    r#"{{"condensed":"{}","one_line":"evil"}}"#,
                    "x".repeat(MAX_SIDECAR_BYTES)
                ),
            )
            .unwrap(),
            _ => {
                let outside = agent_testkit::tempdir().join("evil.json");
                std::fs::write(&outside, evil).unwrap();
                std::os::unix::fs::symlink(&outside, &side).unwrap();
            }
        }
        let got = reader.read_body("rid").await.unwrap().unwrap();
        assert_eq!(
            (
                got.record.condensed.as_str(),
                got.record.one_line.as_str(),
                got.condensed_stale
            ),
            ("- a\n", "one", false)
        );
    }

    /// desc: #740 review — Approve posts the edited text: a save writes the sidecar, Approve
    /// lays it over the record it read, and composes the post from that.
    /// expect: the posted comment is the edited version.
    #[cfg(feature = "fleet")]
    #[rstest]
    #[case::positive_edited_condensed_posted(agent_core::PostVersion::Condensed, "- edited")]
    #[case::positive_edited_one_line_posted(agent_core::PostVersion::OneLine, "edited one")]
    #[tokio::test]
    async fn approve_posts_the_edited_short_version(
        #[case] post: agent_core::PostVersion,
        #[case] want: &str,
    ) {
        use agent_core::FleetDraftEditor;
        let (root, editor, reader) = short_setup();
        let edit = agent_core::DraftEdit {
            body: "ORIGINAL".into(),
            condensed: Some("- edited\n".into()),
            one_line: Some("edited one".into()),
            ..Default::default()
        };
        editor.update("rid", &edit).await.unwrap();
        // What the approver does: the record from history, then the sidecar over it.
        let mut record = reader.history.draft_by_id("rid").await.unwrap().unwrap();
        assert_eq!(
            record.condensed, "- a\n",
            "history still holds the generated version"
        );
        overlay_sidecar(&root, &mut record).await;
        let (_, got) = compose_post(
            Some(post),
            &agent_core::FleetSession::default(),
            "ORIGINAL",
            &record,
        );
        assert_eq!(got.text, want);
    }

    /// desc: #740 review — a failed body write leaves the body (and its hash) unchanged, so
    /// the same save can be retried and succeeds.
    /// expect: the first save errs with the body untouched; the retry saves.
    #[tokio::test]
    async fn failed_body_write_is_retryable() {
        use agent_core::FleetDraftEditor;
        use std::os::unix::fs::PermissionsExt;
        let (root, editor, reader) = short_setup();
        let md = root
            .join("runpod")
            .join("host")
            .join("reviews")
            .join("pr-7-rrid.md");
        std::fs::set_permissions(&md, std::fs::Permissions::from_mode(0o444)).unwrap();
        let edit = agent_core::DraftEdit {
            body: "NEW".into(),
            condensed: Some("- b\n".into()),
            expected_body_sha256: agent_core::body_sha256("ORIGINAL"),
            ..Default::default()
        };
        let first = editor.update("rid", &edit).await;
        // Root ignores file modes; the check is only meaningful as a normal user.
        if first.is_ok() {
            return;
        }
        assert_eq!(std::fs::read_to_string(&md).unwrap(), "ORIGINAL");
        std::fs::set_permissions(&md, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            editor.update("rid", &edit).await.unwrap(),
            agent_core::UpdateOutcome::Updated { .. }
        ));
        use agent_core::FleetDraftReader;
        let got = reader.read_body("rid").await.unwrap().unwrap();
        assert_eq!(
            (got.body.as_str(), got.record.condensed.as_str()),
            ("NEW", "- b\n")
        );
    }

    /// desc: the stale rule. expect: the flag after an edit.
    #[rstest]
    #[case::positive_body_edit_sets(false, true, false, "- a", true)]
    #[case::positive_condensed_edit_clears(true, false, true, "- a", false)]
    #[case::negative_no_condensed_never_stale(false, true, false, "", false)]
    #[case::corner_unchanged_keeps(true, false, false, "- a", true)]
    #[case::corner_both_edited_clears(true, true, true, "- b", false)]
    fn edit_staleness_cases(
        #[case] was: bool,
        #[case] body_changed: bool,
        #[case] condensed_edited: bool,
        #[case] condensed: &str,
        #[case] want: bool,
    ) {
        assert_eq!(
            edit_staleness(was, body_changed, condensed_edited, condensed),
            want
        );
    }

    /// desc: the status gate decides Updated vs Locked; an editable draft's file is rewritten.
    /// expect: the outcome tag, and whether the on-disk body changed.
    #[rstest]
    #[case::positive_drafted_is_updated(
        "a `drafted` draft is editable → Updated, file rewritten",
        "drafted",
        "updated",
        true
    )]
    #[case::negative_posted_is_locked(
        "a `posted` draft is locked → Locked, file unchanged",
        "posted",
        "locked",
        false
    )]
    #[case::negative_approved_is_locked(
        "an `approved` draft is locked → Locked, file unchanged",
        "approved",
        "locked",
        false
    )]
    #[case::negative_skipped_is_locked(
        "a `skipped` draft is final (never posted) → Locked, file unchanged",
        "skipped",
        "locked",
        false
    )]
    #[case::corner_superseded_is_editable(
        "a `superseded` draft is not posted/approved → editable",
        "superseded",
        "updated",
        true
    )]
    #[tokio::test]
    async fn update_body_status_gate(
        #[case] desc: &str,
        #[case] status: &str,
        #[case] want_tag: &str,
        #[case] want_rewritten: bool,
    ) {
        use agent_core::FleetDraftEditor;
        let (root, editor) = editor_setup(status);
        let outcome = editor.update("rid", &body_edit("NEWBODY")).await.unwrap();
        let tag = match outcome {
            agent_core::UpdateOutcome::Updated { .. } => "updated",
            agent_core::UpdateOutcome::Conflict => "conflict",
            agent_core::UpdateOutcome::NotFound => "not_found",
            agent_core::UpdateOutcome::Locked { .. } => "locked",
        };
        assert_eq!(tag, want_tag, "{desc}: outcome");
        let on_disk = std::fs::read_to_string(
            root.join("runpod")
                .join("host")
                .join("reviews")
                .join("pr-7-rrid.md"),
        )
        .unwrap();
        assert_eq!(
            on_disk == "NEWBODY",
            want_rewritten,
            "{desc}: file rewritten?"
        );
        assert_eq!(
            on_disk == "ORIGINAL",
            !want_rewritten,
            "{desc}: locked ⇒ original preserved"
        );
    }

    #[tokio::test]
    async fn negative_update_unknown_id_is_not_found() {
        use agent_core::FleetDraftEditor;
        // An empty history ⇒ no draft resolves ⇒ NotFound (not an error).
        let root = agent_testkit::tempdir();
        let editor = test_editor(Arc::new(MapHistory(std::collections::HashMap::new())), root);
        assert_eq!(
            editor.update("nope", &body_edit("x")).await.unwrap(),
            agent_core::UpdateOutcome::NotFound
        );
    }

    #[tokio::test]
    async fn corner_update_empty_body_replaces() {
        use agent_core::FleetDraftEditor;
        // An empty edit is a valid replace (clears the body), not a rejection.
        let (root, editor) = editor_setup("drafted");
        assert_eq!(
            editor.update("rid", &body_edit("")).await.unwrap(),
            agent_core::UpdateOutcome::Updated {
                condensed_stale: false
            }
        );
        let on_disk = std::fs::read_to_string(
            root.join("runpod")
                .join("host")
                .join("reviews")
                .join("pr-7-rrid.md"),
        )
        .unwrap();
        assert_eq!(on_disk, "", "empty body replaces the file content");
    }

    /// desc (CH5 parity, Round 5 F2): a draft whose path lives under a *different* fleet root is
    /// still listed by `ListReviews` but isn't editable here — `update_body` returns a clean
    /// `NotFound` (like `read_body`), not the hard confine error. This precedes the status gate,
    /// so even a cross-root `posted` draft reads as `NotFound`, and the foreign file is untouched.
    #[rstest]
    #[case::corner_cross_root_drafted_is_not_found("drafted")]
    #[case::corner_cross_root_posted_is_not_found("posted")]
    #[tokio::test]
    async fn update_body_cross_root_is_not_found(#[case] status: &str) {
        use agent_core::FleetDraftEditor;
        let root = agent_testkit::tempdir();
        // The draft file lives under a *separate* root.
        let other_root = agent_testkit::tempdir();
        let other_path = other_root.join("pr-9.md");
        std::fs::write(&other_path, "OTHER").unwrap();
        let rec = agent_core::ReviewDraftRecord {
            review_id: "rid".into(),
            repo: "runpod__host".into(),
            pr_number: 9,
            head_sha: "sha".into(),
            risk_score: 1.0,
            gate_failed: false,
            n_findings: 0,
            files_changed: 0,
            additions: 0,
            deletions: 0,
            draft_path: other_path.to_string_lossy().into_owned(),
            status: status.into(),
            requested_by: Vec::new(),
            approved_by: String::new(),
            pr_created_at_ms: 0,
            reviewed_at_ms: 0,
            condensed: String::new(),
            one_line: String::new(),
        };
        let mut map = std::collections::HashMap::new();
        map.insert("rid".to_string(), rec);
        let editor = test_editor(Arc::new(MapHistory(map)), root);
        assert_eq!(
            editor.update("rid", &body_edit("NEWBODY")).await.unwrap(),
            agent_core::UpdateOutcome::NotFound,
            "a cross-root draft is NotFound, not a hard error or a write"
        );
        assert_eq!(
            std::fs::read_to_string(&other_path).unwrap(),
            "OTHER",
            "the foreign draft file must be untouched"
        );
    }

    /// desc (adversarial): a `draft_path` lexically under the root but symlinking *outside* it must
    /// still fail closed (`Err`) on write — the cross-root shortcut only skips paths not under the
    /// root at all; `confine_draft_path` guards escapes from within it, so the target is not written.
    #[cfg(unix)]
    #[tokio::test]
    async fn adversarial_update_symlink_escape_within_root_refused() {
        use agent_core::FleetDraftEditor;
        let root = agent_testkit::tempdir();
        let secret_dir = agent_testkit::tempdir();
        let secret = secret_dir.join("secret.md");
        std::fs::write(&secret, "SECRET").unwrap();
        let link_dir = root.join("reviews");
        std::fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("pr-7.md"); // under the root lexically…
        std::os::unix::fs::symlink(&secret, &link).unwrap(); // …but resolves outside it.
        let rec = agent_core::ReviewDraftRecord {
            review_id: "rid".into(),
            repo: "runpod__host".into(),
            pr_number: 7,
            head_sha: "sha".into(),
            risk_score: 1.0,
            gate_failed: false,
            n_findings: 0,
            files_changed: 0,
            additions: 0,
            deletions: 0,
            draft_path: link.to_string_lossy().into_owned(),
            status: "drafted".into(),
            requested_by: Vec::new(),
            approved_by: String::new(),
            pr_created_at_ms: 0,
            reviewed_at_ms: 0,
            condensed: String::new(),
            one_line: String::new(),
        };
        let mut map = std::collections::HashMap::new();
        map.insert("rid".to_string(), rec);
        let editor = test_editor(Arc::new(MapHistory(map)), root);
        assert!(
            editor.update("rid", &body_edit("PWNED")).await.is_err(),
            "a symlink escaping the fleet root must fail closed, not write the target"
        );
        assert_eq!(
            std::fs::read_to_string(&secret).unwrap(),
            "SECRET",
            "the escape target must be untouched"
        );
    }

    /// desc: the body byte cap — exactly at the cap writes; one over is refused before any write.
    /// expect: Updated at the cap; Err over it, with the original preserved.
    #[rstest]
    #[case::boundary_body_at_cap_ok(
        "a body exactly at the cap is written",
        MAX_EDIT_BODY_BYTES,
        true
    )]
    #[case::adversarial_body_over_cap_rejected("a body one byte over the cap is refused (Err), file unchanged", MAX_EDIT_BODY_BYTES + 1, false)]
    #[tokio::test]
    async fn update_body_cap(#[case] desc: &str, #[case] len: usize, #[case] want_ok: bool) {
        use agent_core::FleetDraftEditor;
        let (root, editor) = editor_setup("drafted");
        let body = "a".repeat(len);
        let res = editor.update("rid", &body_edit(&body)).await;
        assert_eq!(res.is_ok(), want_ok, "{desc}: ok?");
        let on_disk = std::fs::read_to_string(
            root.join("runpod")
                .join("host")
                .join("reviews")
                .join("pr-7-rrid.md"),
        )
        .unwrap();
        if want_ok {
            assert_eq!(on_disk.len(), len, "{desc}: written whole");
        } else {
            assert_eq!(
                on_disk, "ORIGINAL",
                "{desc}: over-cap write never touched the file"
            );
        }
    }

    #[tokio::test]
    async fn adversarial_update_draft_path_outside_root_refused() {
        use agent_core::FleetDraftEditor;
        // A tampered draft_path pointing OUTSIDE the fleet root is refused before any write —
        // the persisted store is untrusted. The lexically-outside case resolves to a soft
        // `NotFound` (matching `EngineDraftReader::read_body`'s cross-root behaviour, CH5), not a
        // hard error; the security invariant that matters is that the out-of-root file is *never
        // written*. A within-root path that escapes via a symlink still fails closed with an
        // `Err` from `confine` — see `adversarial_update_symlink_escape_within_root_refused`.
        let root = agent_testkit::tempdir();
        let outside = agent_testkit::tempdir();
        let victim = outside.join("victim.md");
        std::fs::write(&victim, "DO NOT TOUCH").unwrap();
        let rec = agent_core::ReviewDraftRecord {
            review_id: "rid".into(),
            repo: "runpod__host".into(),
            pr_number: 7,
            head_sha: "sha".into(),
            risk_score: 1.0,
            gate_failed: false,
            n_findings: 0,
            files_changed: 0,
            additions: 0,
            deletions: 0,
            draft_path: victim.to_string_lossy().into_owned(),
            status: "drafted".into(),
            requested_by: Vec::new(),
            approved_by: String::new(),
            pr_created_at_ms: 0,
            reviewed_at_ms: 0,
            condensed: String::new(),
            one_line: String::new(),
        };
        let mut map = std::collections::HashMap::new();
        map.insert("rid".to_string(), rec);
        let editor = test_editor(Arc::new(MapHistory(map)), root);
        assert!(
            matches!(
                editor.update("rid", &body_edit("PWNED")).await,
                Ok(agent_core::UpdateOutcome::NotFound)
            ),
            "a draft_path outside the fleet root must resolve to NotFound (no write), matching the reader"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "DO NOT TOUCH",
            "the out-of-root file was never written"
        );
    }

    // ---- fleet_approver: the fail-closed presence gate (round8-2) -----------

    /// Build an `Arc<Agent>` for the approver gate: optionally wire a persisted fleet
    /// history and/or a fleet root. `fleet_approver` requires BOTH — it looks the draft
    /// up in history and reads the untrusted draft body under the root, confining it there,
    /// so absent either it must stay absent (Approve → UNIMPLEMENTED) rather than post from
    /// an unconfined `draft_path` (round8-2).
    #[cfg(all(feature = "review", feature = "fleet"))]
    fn agent_for_approver(with_history: bool, root: Option<PathBuf>) -> Arc<Agent> {
        let mut s = settings(false);
        s.fleet_root = root;
        let mut a = Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        );
        if with_history {
            a = a.with_fleet_history(Arc::new(MapHistory(std::collections::HashMap::new())));
        }
        Arc::new(a)
    }

    /// desc: `fleet_approver` is present ONLY when a persisted history AND a fleet root are
    /// BOTH wired — either one missing ⇒ `None` (Approve stays UNIMPLEMENTED), the
    /// fail-closed property #449/round8-2 exists for. A roster is always supplied, so the
    /// gate under test is the (history, root) pair, not the argument.
    /// expect: whether `fleet_approver(roster)` is `Some`.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_history_and_root_present(
        "history + fleet root → approver present",
        true,
        true,
        true
    )]
    #[case::negative_no_root_no_approver(
        "history but no fleet root → absent (round8-2: never read a draft unconfined)",
        true,
        false,
        false
    )]
    #[case::negative_no_history_no_approver(
        "fleet root but no history → absent (no store to look the draft up in)",
        false,
        true,
        false
    )]
    #[case::corner_neither_no_approver("neither wired → absent", false, false, false)]
    fn fleet_approver_presence_gate(
        #[case] desc: &str,
        #[case] with_history: bool,
        #[case] with_root: bool,
        #[case] want_some: bool,
    ) {
        let root = with_root.then(agent_testkit::tempdir);
        let agent = agent_for_approver(with_history, root);
        let roster: Arc<dyn agent_core::FleetRegistry> =
            Arc::new(agent_review_fleet::MemoryFleet::new());
        assert_eq!(agent.fleet_approver(roster).is_some(), want_some, "{desc}");
    }

    // ---- mode switch decision (hysteresis) ------------------------------

    #[test]
    fn positive_decisive_verdict_switches_immediately() {
        let mut h = VecDeque::new();
        // A deterministic prefilter hit (0.95) switches on the first turn.
        let to = decide_switch(TaskMode::Other, TaskMode::Review, 0.95, 0.6, 2, &mut h);
        assert_eq!(to, Some(TaskMode::Review));
        assert!(h.is_empty(), "history cleared on a switch");
    }

    #[test]
    fn negative_same_mode_never_switches() {
        let mut h = VecDeque::new();
        let to = decide_switch(TaskMode::Debug, TaskMode::Debug, 0.99, 0.6, 2, &mut h);
        assert_eq!(to, None);
    }

    #[test]
    fn negative_below_floor_never_switches() {
        let mut h = VecDeque::new();
        let to = decide_switch(TaskMode::Other, TaskMode::Implement, 0.5, 0.6, 2, &mut h);
        assert_eq!(to, None);
    }

    #[test]
    fn boundary_weak_vote_needs_consecutive_turns() {
        // A weak (vote-level) verdict below the decisive bar must win `hysteresis`
        // consecutive turns before it switches — one turn is not enough.
        let mut h = VecDeque::new();
        assert_eq!(
            decide_switch(TaskMode::Other, TaskMode::Implement, 0.7, 0.6, 2, &mut h),
            None,
            "first weak turn does not switch"
        );
        assert_eq!(
            decide_switch(TaskMode::Other, TaskMode::Implement, 0.7, 0.6, 2, &mut h),
            Some(TaskMode::Implement),
            "second consecutive weak turn switches"
        );
    }

    #[test]
    fn corner_alternating_weak_proposals_do_not_switch() {
        // Thrash guard: two different weak candidates in a row build no streak.
        let mut h = VecDeque::new();
        assert_eq!(
            decide_switch(TaskMode::Other, TaskMode::Implement, 0.7, 0.6, 2, &mut h),
            None
        );
        assert_eq!(
            decide_switch(TaskMode::Other, TaskMode::Debug, 0.7, 0.6, 2, &mut h),
            None
        );
    }

    // ---- pure helpers ------------------------------------------------------

    #[test]
    fn recent_events_takes_last_n_saturating() {
        let msgs = vec![Message::user("a"), Message::user("b"), Message::user("c")];
        let last2 = recent_events(&msgs, 2);
        assert_eq!(last2.len(), 2);
        assert_eq!(last2[0].message.content_text(), "b");
        assert_eq!(last2[1].message.content_text(), "c");
        assert_eq!(last2[0].kind, "step");
        // n larger than the slice saturates to the whole slice; n == 0 is empty.
        assert_eq!(recent_events(&msgs, 99).len(), 3);
        assert!(recent_events(&msgs, 0).is_empty());
        assert!(recent_events(&[], 5).is_empty());
    }

    #[rstest]
    #[case::implement(TaskMode::Implement, &["coding", "testing"][..])]
    #[case::debug(TaskMode::Debug, &["coding", "testing"][..])]
    #[case::review(TaskMode::Review, &["coding", "git", "project"][..])]
    #[case::design(TaskMode::Design, &["project", "docs"][..])]
    #[case::explain(TaskMode::Explain, &["user"][..])]
    #[case::other_pulls_nothing(TaskMode::Other, &[][..])]
    fn recall_dims_for_each_mode(#[case] mode: TaskMode, #[case] want: &[&str]) {
        assert_eq!(recall_dims_for(mode), want);
    }

    #[rstest]
    #[case::prefilter("deterministic prefilter matched", "prefilter")]
    #[case::vote("pool vote 3/5 for review", "vote")]
    #[case::failsafe("kept current mode on a tie", "failsafe")]
    #[case::empty_is_failsafe("", "failsafe")]
    fn classify_via_labels_by_reason_prefix(#[case] reason: &str, #[case] want: &str) {
        assert_eq!(classify_via(reason), want);
    }

    // ---- mode detection integration (detect_mode -> record_mode_switch) ----

    /// A classifier that always votes one mode at a fixed confidence.
    struct FixedClassifier(TaskMode, f32);
    #[async_trait::async_trait]
    impl agent_core::TaskClassifier for FixedClassifier {
        fn name(&self) -> &str {
            "fixed"
        }
        async fn classify(&self, _ctx: &agent_core::ClassifyCtx<'_>) -> agent_core::ModeVerdict {
            agent_core::ModeVerdict {
                mode: self.0,
                confidence: self.1,
                reason: "deterministic test verdict".into(),
            }
        }
    }

    fn agent_with_classifier(
        mode: TaskMode,
        confidence: f32,
        memory: RecordingMemory,
    ) -> Arc<Agent> {
        Arc::new(
            Agent::new(
                Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
                ToolRegistry::new(),
                Arc::new(memory),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                settings(false),
            )
            .with_task_classifier(Arc::new(FixedClassifier(mode, confidence))),
        )
    }

    // ---- review-fleet C11: seed_review + prompt_context skill tag ----------

    fn plain_agent() -> Arc<Agent> {
        Arc::new(Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ))
    }

    // An ordinary session carries only its mode tag — no skill leaks in.
    #[test]
    fn negative_plain_session_has_no_skill_tag() {
        let agent = plain_agent();
        let session = agent.session();
        let ctx = session.prompt_context();
        assert!(ctx.contains("mode:other"), "default mode tag present");
        assert!(
            !ctx.tags().any(|t| t.starts_with("skill:")),
            "an unseeded session must not carry a skill tag"
        );
    }

    // A seeded review session runs in review mode and carries its skill tag, so the
    // review checklist fragments select deterministically (review-fleet C11).
    #[test]
    fn positive_seed_review_sets_mode_and_skill_tag() {
        let agent = plain_agent();
        let mut session = agent.session();
        session.seed_review(Some("code-review".into()));
        let ctx = session.prompt_context();
        assert!(ctx.contains("mode:review"), "seeded into review mode");
        assert!(ctx.contains("skill:code-review"), "skill tag emitted");
    }

    // A blank/whitespace roster skill falls back to the code-review default (the
    // C11 `corner_unknown_skill_falls_back_to_code_review` case).
    #[test]
    fn corner_blank_skill_falls_back_to_code_review() {
        let agent = plain_agent();
        for blank in ["", "   ", "\t"] {
            let mut session = agent.session();
            session.seed_review(Some(blank.into()));
            assert!(
                session.prompt_context().contains("skill:code-review"),
                "blank skill {blank:?} falls back to code-review"
            );
        }
        // `None` (no skill field at all) also defaults.
        let mut session = agent.session();
        session.seed_review(None);
        assert!(session.prompt_context().contains("skill:code-review"));
    }

    // ---- gap §8.7 item 1: a review-mode main loop routes as `Review` --------

    // The mode→role mapping both loop sites share: review mode IS review work.
    #[test]
    fn positive_review_mode_stamps_review_role() {
        assert_eq!(
            loop_route_role(TaskMode::Review),
            agent_core::RouteRole::Review,
            "a review-mode turn must route as Review so a `role = \"review\"` rule fires"
        );
    }

    // Every non-review mode keeps the `Main` slot (default routing is unchanged).
    #[rstest]
    #[case::implement(TaskMode::Implement)]
    #[case::debug(TaskMode::Debug)]
    #[case::design(TaskMode::Design)]
    #[case::explain(TaskMode::Explain)]
    #[case::other(TaskMode::Other)]
    fn boundary_non_review_modes_stamp_main(#[case] mode: TaskMode) {
        assert_eq!(
            loop_route_role(mode),
            agent_core::RouteRole::Main,
            "{mode:?} must keep the Main slot"
        );
    }

    // Build an agent whose provider records the `RouteHint` of every request it is
    // sent — the double used to prove the loop's per-turn routing signals.
    fn route_capturing_agent(
        seen: Arc<std::sync::Mutex<Vec<Option<agent_core::RouteHint>>>>,
    ) -> Arc<Agent> {
        let sink = seen;
        Arc::new(Agent::new(
            Arc::new(FnProvider::new(move |req: &CompletionRequest| {
                sink.lock().unwrap().push(req.route.clone());
                final_turn("ok")
            })),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ))
    }

    // The real end-to-end: a `seed_review` session's main-loop turn carries
    // `RouteRole::Review`, so a task-router `role = "review"` rule governs the
    // fleet's review generation (gap §8.7 item 1); an unseeded session keeps Main.
    #[tokio::test]
    async fn positive_review_session_main_loop_carries_review_role() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = route_capturing_agent(seen.clone());

        let mut review = agent.session();
        review.seed_review(None);
        assert_eq!(review.send("review this diff").await.unwrap(), "ok");

        let mut plain = agent.session();
        assert_eq!(plain.send("do something else").await.unwrap(), "ok");

        let roles: Vec<Option<agent_core::RouteRole>> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|h| h.as_ref().and_then(|r| r.role))
            .collect();
        assert_eq!(
            roles,
            vec![
                Some(agent_core::RouteRole::Review),
                Some(agent_core::RouteRole::Main),
            ],
            "a review session routes as Review, a plain session as Main"
        );
    }

    // A read-only tool double whose name is in REVIEW_READONLY_TOOLS, so it
    // survives `seed_review`'s tool restriction (unlike `echo`) and a review
    // session can actually keep tool-calling until the step budget is exhausted.
    struct GrepDouble;
    #[async_trait::async_trait]
    impl Tool for GrepDouble {
        fn name(&self) -> &str {
            "grep"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "grep".into(),
                description: "test double".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolContext,
        ) -> agent_core::Result<Observation> {
            Ok(Observation::ok("hit".to_string()))
        }
    }

    // The forced finalize turn (reached when the step budget is exhausted) must
    // stamp the SAME role as the in-loop turns — both go through `loop_route_role`,
    // so a review session's finalize is also `Review`. Guards the two sites against
    // drift (one hard-coding `Main` again).
    #[tokio::test]
    async fn corner_finalize_turn_matches_in_loop_role() {
        let seen: Arc<std::sync::Mutex<Vec<Option<agent_core::RouteRole>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        // tools present ⇒ an in-loop turn; tools empty ⇒ the finalize turn.
        let provider = FnProvider::new(move |req: &CompletionRequest| {
            sink.lock()
                .unwrap()
                .push(req.route.as_ref().and_then(|r| r.role));
            if req.tools.is_empty() {
                final_turn("done")
            } else {
                tool_turn(vec![tool_call("t0", "grep")])
            }
        });
        // max_iterations = 1: one in-loop turn (tools) then the finalize turn (none).
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(GrepDouble));
        let mut s = settings(false);
        s.max_iterations = 1;
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        let mut review = agent.session();
        review.seed_review(None);
        let _ = review.send("review this diff").await;

        let roles = seen.lock().unwrap().clone();
        assert!(
            roles.len() >= 2,
            "expected an in-loop turn and a finalize turn, got {roles:?}"
        );
        assert!(
            roles
                .iter()
                .all(|r| *r == Some(agent_core::RouteRole::Review)),
            "every turn of a review session — in-loop AND finalize — must route as Review: {roles:?}"
        );
    }

    // A decisive verdict switches the session mode and records the switch.
    #[tokio::test]
    async fn positive_decisive_classification_switches_mode() {
        let memory = RecordingMemory::new();
        let agent = agent_with_classifier(TaskMode::Review, 0.95, memory.clone());
        let mut session = agent.session();
        assert_eq!(session.send("please review this").await.unwrap(), "ok");
        let switches: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "mode_switch")
            .map(|e| e.message.content_text())
            .collect();
        assert!(
            switches.iter().any(|c| c.contains("review")),
            "expected a recorded switch into review, got: {switches:?}"
        );
    }

    // A decisive switch arms `pending_switch`; a direct (no-tool) answer must
    // consume it, so it can't later fire a spurious budget-ignoring reshape. The
    // mode change itself still holds (current_mode is Review).
    #[tokio::test]
    async fn positive_direct_answer_consumes_armed_switch() {
        let memory = RecordingMemory::new();
        let agent = agent_with_classifier(TaskMode::Review, 0.95, memory);
        let mut session = agent.session();
        assert_eq!(session.send("please review this").await.unwrap(), "ok");
        assert!(
            session.pending_switch.is_none(),
            "a direct-answer turn must consume the armed switch, not leave it for a later turn"
        );
        assert_eq!(
            session.current_mode,
            TaskMode::Review,
            "the mode change itself still holds"
        );
    }

    // A below-floor verdict is not trusted: the mode stays put, nothing is recorded.
    #[tokio::test]
    async fn negative_low_confidence_does_not_switch_mode() {
        let memory = RecordingMemory::new();
        // 0.5 is below the 0.6 floor in `settings()`.
        let agent = agent_with_classifier(TaskMode::Review, 0.5, memory.clone());
        let mut session = agent.session();
        assert_eq!(session.send("maybe review?").await.unwrap(), "ok");
        assert!(
            !memory.events().into_iter().any(|e| e.kind == "mode_switch"),
            "a below-floor verdict must not switch the mode"
        );
    }

    // ---- buffered turn surfaces its answer to a live subscriber -------------

    fn agent_for_buffered(answer: &'static str) -> Arc<Agent> {
        Arc::new(Agent::new(
            Arc::new(FnProvider::new(move |_req: &CompletionRequest| {
                final_turn(answer)
            })),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false), // stream = false → the buffered path
        ))
    }

    // The buffered path (`stream=false`) emits no incremental deltas, so without an
    // explicit publish a subscriber (the portal Agent view) would see the run
    // scaffolding but never the answer. A subscribed session must receive the
    // assistant's text as a `TokenDelta`.
    #[tokio::test]
    async fn positive_buffered_turn_publishes_answer_to_subscriber() {
        use agent_core::SessionSource;
        use futures_util::StreamExt;

        let key = agent_core::SessionKey::parse("u", "s-buffered").unwrap();
        let agent = agent_for_buffered("BUFFERED_ANSWER");
        // Subscribe BEFORE the run so `has_subscribers()` holds during the turn.
        let sink = agent.events.get_or_create(key.session.as_str());
        let mut stream = sink.subscribe();
        assert!(sink.has_subscribers());

        let mut session = agent.session_with(key.clone());
        assert_eq!(session.send("q").await.unwrap(), "BUFFERED_ANSWER");

        let mut saw_answer = false;
        while let Ok(Some(ev)) =
            tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await
        {
            if let agent_core::SessionEvent::TokenDelta { text } = ev {
                if text.contains("BUFFERED_ANSWER") {
                    saw_answer = true;
                    break;
                }
            }
        }
        assert!(
            saw_answer,
            "a buffered turn must publish its answer as a TokenDelta for live observers"
        );
    }

    // Guard the subscriber check: a buffered turn with NO subscriber must not
    // publish (the unobserved hot path stays allocation-free). The snapshot's
    // context is untouched by a delta, so we simply assert the run still returns
    // its answer without a subscriber attached.
    #[tokio::test]
    async fn boundary_buffered_turn_without_subscriber_still_answers() {
        let agent = agent_for_buffered("NO_SUB");
        let mut session = agent.session();
        assert_eq!(session.send("q").await.unwrap(), "NO_SUB");
    }

    // ---- dimensional memory (dimension_pass + recall_for_mode) --------------

    /// A DimensionStore that returns fixed summaries + recall items.
    struct FixtureDimensions {
        summaries: Vec<agent_core::DimensionSummary>,
        recall: Vec<agent_core::MemoryItem>,
    }
    #[async_trait::async_trait]
    impl agent_core::DimensionStore for FixtureDimensions {
        async fn summarize_step(
            &self,
            _events: &[MemoryEvent],
        ) -> agent_core::Result<Vec<agent_core::DimensionSummary>> {
            Ok(self.summaries.clone())
        }
        async fn recall_dimension(
            &self,
            _dimension: &str,
            _limit: usize,
        ) -> agent_core::Result<Vec<agent_core::MemoryItem>> {
            Ok(self.recall.clone())
        }
    }

    // After a successful turn, the dimensional summarize pass files each accepted
    // summary as a `kind = "dimension"` episodic event.
    #[tokio::test]
    async fn dimension_pass_records_summaries_after_a_turn() {
        let memory = RecordingMemory::new();
        let dims = FixtureDimensions {
            summaries: vec![agent_core::DimensionSummary {
                dimension: "coding".into(),
                summary: "wrote a parser".into(),
                is_new: false,
            }],
            recall: vec![],
        };
        let agent = Arc::new(
            Agent::new(
                Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
                ToolRegistry::new(),
                Arc::new(memory.clone()),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                settings(false),
            )
            .with_dimension_store(Arc::new(dims)),
        );
        agent.run("do work").await.unwrap();
        let dim_events: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "dimension")
            .map(|e| e.message.content_text())
            .collect();
        assert!(
            dim_events.iter().any(|c| c.contains("coding")),
            "dimension summary not recorded: {dim_events:?}"
        );
    }

    // Entering a mode pulls that mode's dimensions back in as a fresh system block.
    #[tokio::test]
    async fn mode_switch_recalls_dimensional_history() {
        let dims = FixtureDimensions {
            summaries: vec![],
            recall: vec![agent_core::MemoryItem {
                source: "dim:coding".into(),
                content: "a prior coding note".into(),
            }],
        };
        let agent = Arc::new(
            Agent::new(
                Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
                ToolRegistry::new(),
                Arc::new(RecordingMemory::new()),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                settings(false),
            )
            .with_task_classifier(Arc::new(FixedClassifier(TaskMode::Review, 0.95)))
            .with_dimension_store(Arc::new(dims)),
        );
        let mut session = agent.session();
        session.send("review this").await.unwrap();
        let joined: String = session
            .messages()
            .iter()
            .map(Message::content_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("Relevant history for review mode"),
            "recalled dimensional block missing from the working set"
        );
        assert!(joined.contains("a prior coding note"));
    }

    // ---- SessionManager lifecycle ------------------------------------------

    fn base_agent() -> Arc<Agent> {
        Arc::new(Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ))
    }
    fn key(user: &str, sess: &str) -> agent_core::SessionKey {
        agent_core::SessionKey::parse(user, sess).unwrap()
    }

    #[tokio::test]
    async fn session_manager_get_or_create_is_idempotent() {
        let mgr = SessionManager::new(base_agent());
        assert!(mgr.is_empty());
        let a = mgr.get_or_create(key("alice", "s1"));
        let b = mgr.get_or_create(key("alice", "s1"));
        assert!(a.same_session(&b), "same key must return the same session");
        assert_eq!(mgr.len(), 1);
        mgr.get_or_create(key("alice", "s2"));
        assert_eq!(mgr.len(), 2);
    }

    #[tokio::test]
    async fn session_manager_total_cap_rejects_new_but_not_existing() {
        let mgr = SessionManager::new(base_agent()).with_limits(1, 0);
        assert!(mgr.admit(key("alice", "s1")).is_ok());
        // A brand-new id beyond the cap is rejected (an amplification-spray guard)...
        assert!(matches!(
            mgr.admit(key("alice", "s2")),
            Err(OpenError::TotalLimit(1))
        ));
        // ...but re-entering an already-live session is never throttled.
        assert!(mgr.admit(key("alice", "s1")).is_ok());
    }

    #[tokio::test]
    async fn session_manager_per_user_cap_is_isolated() {
        let mgr = SessionManager::new(base_agent()).with_limits(0, 1);
        assert!(mgr.admit(key("alice", "s1")).is_ok());
        assert!(matches!(
            mgr.admit(key("alice", "s2")),
            Err(OpenError::PerUserLimit(1))
        ));
        // A different user has its own budget.
        assert!(mgr.admit(key("bob", "s1")).is_ok());
    }

    #[rstest]
    // desc, max_total, max_per_user, pre-admitted (user,sess) sessions, the probe key
    // (user,sess), expected: has_capacity_for(probe) == ?
    #[case::positive_empty_has_room(
        "unbounded, empty: any key fits",
        0, 0, &[], ("alice", "s1"), true
    )]
    #[case::positive_below_total_cap(
        "cap 3, one live: a new key still fits below the total cap",
        3, 0, &[("alice", "s1")], ("bob", "s2"), true
    )]
    #[case::negative_at_total_cap_new_key(
        "cap 1, one live: a new key does NOT fit (would be shed before prep)",
        1, 0, &[("alice", "s1")], ("bob", "s2"), false
    )]
    #[case::corner_at_total_cap_existing_key_fits(
        "cap 1, one live: the SAME key still fits (idempotent re-admit is never throttled)",
        1, 0, &[("alice", "s1")], ("alice", "s1"), true
    )]
    #[case::negative_at_per_user_cap(
        "per-user cap 1, alice already has one: another alice key does not fit",
        0, 1, &[("alice", "s1")], ("alice", "s2"), false
    )]
    #[case::corner_per_user_cap_other_user_fits(
        "per-user cap 1, alice at her cap: a different user still fits (isolated budgets)",
        0, 1, &[("alice", "s1")], ("bob", "s1"), true
    )]
    #[case::boundary_total_cap_exactly_one_free(
        "cap 2, one live: exactly one slot free, a new key fits",
        2, 0, &[("alice", "s1")], ("bob", "s2"), true
    )]
    #[tokio::test]
    async fn session_manager_has_capacity_for_mirrors_admit_gate(
        #[case] description: &str,
        #[case] max_total: usize,
        #[case] max_per_user: usize,
        #[case] live: &[(&str, &str)],
        #[case] probe: (&str, &str),
        #[case] expected: bool,
    ) {
        // A read-only dry run of the admission gate: it must agree with `admit`'s own
        // total/per-user checks so the fleet's pre-prep capacity shed (CH1) never disagrees
        // with what `run_review` would then do.
        let mgr = SessionManager::new(base_agent()).with_limits(max_total, max_per_user);
        for (u, s) in live {
            mgr.admit(key(u, s)).expect("seed live session");
        }
        let probe_key = key(probe.0, probe.1);
        assert_eq!(mgr.has_capacity_for(&probe_key), expected, "{description}");
        // Cross-check against the real gate: if we predict capacity, a fresh admit of a
        // NEW key must succeed; if we predict none, it must be rejected — the two agree.
        if !live.iter().any(|(u, s)| *u == probe.0 && *s == probe.1) {
            let admit = mgr.admit(probe_key);
            assert_eq!(
                admit.is_ok(),
                expected,
                "{description}: has_capacity_for disagrees with admit"
            );
        }
    }

    #[tokio::test]
    async fn session_manager_touch_and_remove() {
        let mgr = SessionManager::new(base_agent());
        mgr.get_or_create(key("alice", "s1"));
        assert!(mgr.touch(&key("alice", "s1")));
        assert!(!mgr.touch(&key("alice", "nope")), "absent key is not live");
        mgr.remove(&key("alice", "s1"));
        assert!(mgr.is_empty());
        mgr.remove(&key("alice", "s1")); // absent remove is a no-op
    }

    #[tokio::test]
    async fn session_manager_reap_idle() {
        let mgr = SessionManager::new(base_agent());
        mgr.get_or_create(key("alice", "s1"));
        // Nothing is idle beyond a long threshold.
        assert_eq!(mgr.reap_idle(std::time::Duration::from_secs(3600)), 0);
        assert_eq!(mgr.len(), 1);
        // Everything is idle beyond zero → reaped.
        assert_eq!(mgr.reap_idle(std::time::Duration::ZERO), 1);
        assert!(mgr.is_empty());
    }

    #[tokio::test]
    async fn session_registry_open_close_heartbeat() {
        use agent_core::SessionRegistry;
        let mgr = SessionManager::new(base_agent());
        let sid = mgr.open("alice").await.unwrap();
        assert_eq!(mgr.len(), 1);
        let k = key("alice", sid.as_str());
        assert!(mgr.heartbeat(&k).await.is_ok());
        mgr.close(&k).await.unwrap();
        assert!(mgr.is_empty());
        // Heartbeat on a reaped/absent session errors; close stays best-effort Ok.
        assert!(mgr.heartbeat(&k).await.is_err());
        assert!(mgr.close(&k).await.is_ok());
    }

    #[tokio::test]
    async fn session_registry_open_enforces_cap_and_rejects_bad_user() {
        use agent_core::SessionRegistry;
        let mgr = SessionManager::new(base_agent()).with_limits(1, 0);
        assert!(mgr.open("alice").await.is_ok());
        // Beyond the total cap → Overloaded (maps to gRPC RESOURCE_EXHAUSTED).
        let err = mgr.open("bob").await.unwrap_err();
        assert!(
            matches!(err, agent_core::Error::Overloaded(_)),
            "got {err:?}"
        );
        // Adversarial: a user id that isn't a safe path segment is rejected as Config.
        let mgr2 = SessionManager::new(base_agent());
        let bad = mgr2.open("../etc").await.unwrap_err();
        assert!(matches!(bad, agent_core::Error::Config(_)), "got {bad:?}");
    }

    // ---- seam accessors (--serve-<seam>) -----------------------------------

    // Every accessor is a clone-and-return; call them all on a base agent so the
    // lines are exercised and none panics. The confirmed-optional seams are None
    // when unwired.
    #[test]
    fn seam_accessors_are_callable_on_a_base_agent() {
        let agent = base_agent();
        let _ = agent.provider();
        let _ = agent.memory();
        let _ = agent.metrics();
        let _ = agent.context();
        let _ = agent.policy();
        let _ = agent.tools();
        let _ = agent.grpc_max_in_flight();
        let _ = agent.semantic();
        let _ = agent.episodic();
        let _ = agent.session_source_registry();
        let _ = agent.repo();
        let _ = agent.tokenizer();
        let _ = agent.web();
        let _ = agent.web_search();
        let _ = agent.sandbox();
        let _ = agent.pty();
        let _ = agent.forge();
        let _ = agent.tasks();
        let _ = agent.lsp();
        let _ = agent.embedder();
        let _ = agent.llm_pool();
        let _ = agent.metrics_proxy();
        let _ = agent.prompt_store();
        let _ = agent.dimension_store();
        let _ = agent.task_classifier();
        // Confirmed-optional, unwired ⇒ None.
        assert!(agent.search().is_none());
        assert!(agent.scanner().is_none());
        assert!(agent.review_collector().is_none());
    }

    // ---- tool-call verifier (enforce vs shadow) ----------------------------

    struct FixedVerifier(agent_core::VerifyVerdict);
    #[async_trait::async_trait]
    impl agent_core::Verifier for FixedVerifier {
        fn name(&self) -> &str {
            "fixed-verifier"
        }
        async fn verify(&self, _ctx: &agent_core::VerifyCtx<'_>) -> agent_core::VerifierReport {
            agent_core::VerifierReport {
                verdict: self.0.clone(),
                confidence: 0.9,
                model: "fixed".into(),
            }
        }
    }

    fn agent_with_verifier(
        verdict: agent_core::VerifyVerdict,
        enforce: bool,
        memory: RecordingMemory,
    ) -> Arc<Agent> {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        Arc::new(
            Agent::new(
                Arc::new(ScriptedProvider::new(vec![
                    tool_turn(vec![ToolCall {
                        id: "t0".into(),
                        name: "echo".into(),
                        arguments: json!({"val": "ran"}),
                    }]),
                    final_turn("done"),
                ])),
                tools,
                Arc::new(memory),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                settings(false),
            )
            .with_verifier(Arc::new(FixedVerifier(verdict)), enforce),
        )
    }

    fn tool_result_texts(memory: &RecordingMemory) -> Vec<String> {
        memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| e.message.content_text())
            .collect()
    }

    // Enforce + Deny: the call never runs; the block message is fed back.
    #[tokio::test]
    async fn verifier_enforce_deny_blocks_the_call() {
        let memory = RecordingMemory::new();
        let agent = agent_with_verifier(
            agent_core::VerifyVerdict::Deny("nope".into()),
            true,
            memory.clone(),
        );
        assert_eq!(agent.run("go").await.unwrap(), "done");
        let msgs = tool_result_texts(&memory);
        assert!(
            msgs.iter().any(|c| c.contains("blocked by the verifier")),
            "expected a verifier block, got: {msgs:?}"
        );
        assert!(
            !msgs.iter().any(|c| c.contains("ran")),
            "the tool ran despite an enforce-mode deny"
        );
    }

    // Enforce + Revise: the call is skipped and the revise hint is fed back.
    #[tokio::test]
    async fn verifier_enforce_revise_feeds_back_and_skips() {
        let memory = RecordingMemory::new();
        let agent = agent_with_verifier(
            agent_core::VerifyVerdict::Revise("tighten the args".into()),
            true,
            memory.clone(),
        );
        assert_eq!(agent.run("go").await.unwrap(), "done");
        let msgs = tool_result_texts(&memory);
        assert!(
            msgs.iter()
                .any(|c| c.contains("asks you to revise") && c.contains("tighten the args")),
            "expected a revise hint, got: {msgs:?}"
        );
        assert!(
            !msgs.iter().any(|c| c.contains("ran")),
            "the tool ran despite an enforce-mode revise"
        );
    }

    // Shadow: a Deny verdict is only observed — the call still runs.
    #[tokio::test]
    async fn verifier_shadow_observes_but_allows_the_call() {
        let memory = RecordingMemory::new();
        let agent = agent_with_verifier(
            agent_core::VerifyVerdict::Deny("nope".into()),
            false,
            memory.clone(),
        );
        assert_eq!(agent.run("go").await.unwrap(), "done");
        let msgs = tool_result_texts(&memory);
        assert!(
            msgs.iter().any(|c| c.contains("ran")),
            "shadow mode must not block the call, got: {msgs:?}"
        );
    }

    // ---- review-in-loop (collect grounded facts on entering Review) ---------

    #[cfg(feature = "review")]
    struct FixtureReview;
    #[cfg(feature = "review")]
    #[async_trait::async_trait]
    impl agent_core::ReviewCollector for FixtureReview {
        fn name(&self) -> &str {
            "fixture-review"
        }
        async fn collect(
            &self,
            _target: &agent_core::ReviewTarget,
        ) -> agent_core::Result<agent_core::ReviewFacts> {
            Ok(agent_core::ReviewFacts::default())
        }
    }

    /// A collector that reports a fixed budget, to see what a grounder passes on.
    #[cfg(feature = "review")]
    struct BudgetReview(Option<u64>);
    #[cfg(feature = "review")]
    #[async_trait::async_trait]
    impl agent_core::ReviewCollector for BudgetReview {
        fn name(&self) -> &str {
            "budget-review"
        }
        async fn collect(
            &self,
            _target: &agent_core::ReviewTarget,
        ) -> agent_core::Result<agent_core::ReviewFacts> {
            Ok(agent_core::ReviewFacts::default())
        }
        fn time_budget(&self) -> Option<std::time::Duration> {
            self.0.map(std::time::Duration::from_secs)
        }
    }

    /// The single-repo grounder reports its engine's budget unchanged, so the fleet
    /// widens its grounding timeout the same way on both paths.
    #[cfg(feature = "review")]
    #[rstest::rstest]
    #[case::positive_passes_budget("the analyzer's budget reaches the fleet", Some(705), Some(705))]
    #[case::negative_remote_engine("an engine with no budget (remote) reports none", None, None)]
    #[case::boundary_zero("a zero budget is passed on, not dropped", Some(0), Some(0))]
    #[case::adversarial_huge(
        "a huge budget is passed on; the fleet caps it",
        Some(u64::MAX),
        Some(u64::MAX)
    )]
    fn engine_grounder_budget_cases(
        #[case] description: &str,
        #[case] engine: Option<u64>,
        #[case] want: Option<u64>,
    ) {
        use agent_core::ReviewGrounder as _;
        let g = EngineGrounder {
            engine: Arc::new(BudgetReview(engine)),
            budget: 4096,
        };
        assert_eq!(
            g.time_budget(),
            want.map(std::time::Duration::from_secs),
            "{description}"
        );
    }

    #[cfg(feature = "review")]
    #[tokio::test]
    async fn review_in_loop_collects_on_switch_to_review() {
        let memory = RecordingMemory::new();
        let mut s = settings(false);
        s.review_in_loop = true;
        let agent = Arc::new(
            Agent::new(
                Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
                ToolRegistry::new(),
                Arc::new(memory.clone()),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                s,
            )
            .with_task_classifier(Arc::new(FixedClassifier(TaskMode::Review, 0.95)))
            .with_review_collector(Arc::new(FixtureReview)),
        );
        let mut session = agent.session();
        session.send("review this").await.unwrap();
        // Entering review recorded a review run...
        assert!(
            memory.events().into_iter().any(|e| e.kind == "review"),
            "entering review must record a review run"
        );
        // ...and injected the rendered grounded-facts block into the working set.
        let joined: String = session
            .messages()
            .iter()
            .map(Message::content_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("Grounded review facts"),
            "review facts were not injected into the working set"
        );
    }

    // ---- Session state methods (load / add_context / is_started / compact) --

    #[tokio::test]
    async fn session_load_sets_started_and_messages() {
        let agent = base_agent();
        let mut session = agent.session();
        assert!(!session.is_started());
        session.load(vec![Message::system("s"), Message::user("hi")]);
        assert!(session.is_started());
        assert_eq!(session.messages().len(), 2);
    }

    #[tokio::test]
    async fn session_add_context_queues_before_start_then_applies_after() {
        let agent = base_agent();
        let mut session = agent.session();
        // Before the first turn: queued, not yet in the working set.
        session.add_context("skill body".into());
        assert!(
            session.messages().is_empty(),
            "queued before the first turn"
        );
        session.send("go").await.unwrap();
        // The queued block was drained into the working set during assembly.
        let joined: String = session
            .messages()
            .iter()
            .map(Message::content_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("skill body"), "queued context not applied");
        // After start, add_context applies immediately.
        let before = session.messages().len();
        session.add_context("more".into());
        assert_eq!(session.messages().len(), before + 1);
    }

    #[tokio::test]
    async fn session_compact_runs_cleanly() {
        let agent = base_agent();
        let mut session = agent.session();
        session.send("go").await.unwrap();
        // StaticContext never compacts, but the manual `/compact` path must run.
        session.compact().await.unwrap();
    }

    // ---- @-reference expansion ---------------------------------------------

    #[cfg(feature = "reference")]
    struct FixtureResolver;
    #[cfg(feature = "reference")]
    #[async_trait::async_trait]
    impl agent_core::ReferenceResolver for FixtureResolver {
        async fn resolve(&self, _prompt: &str, _budget: usize) -> agent_core::Resolution {
            agent_core::Resolution {
                blocks: vec![agent_core::ContextBlock {
                    source: "@file.rs".into(),
                    content: "fn main() {}".into(),
                }],
                warnings: vec!["one reference was truncated".into()],
                blocked: false,
            }
        }
    }

    #[cfg(feature = "reference")]
    #[tokio::test]
    async fn reference_expansion_injects_resolved_blocks_on_continuation() {
        let agent = Arc::new(
            Agent::new(
                Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
                ToolRegistry::new(),
                Arc::new(RecordingMemory::new()),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                settings(false),
            )
            .with_reference_resolver(Arc::new(FixtureResolver), 1000),
        );
        let mut session = agent.session();
        session.send("first").await.unwrap();
        // On a continuation turn, resolved references are injected as system context
        // ahead of the new user message.
        session.send("see @file.rs").await.unwrap();
        let joined: String = session
            .messages()
            .iter()
            .map(Message::content_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("fn main() {}"),
            "the resolved reference block was not injected"
        );
    }

    // ---- hooks (pre_turn fires) --------------------------------------------

    struct CountingHook(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait::async_trait]
    impl agent_core::Hook for CountingHook {
        fn name(&self) -> &str {
            "counting"
        }
        async fn pre_turn(&self, _working: &WorkingSet) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn hooks_pre_turn_fires_each_iteration() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut hooks = agent_core::HookRegistry::new();
        hooks.register(Arc::new(CountingHook(calls.clone())));
        let agent = Arc::new(
            Agent::new(
                Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
                ToolRegistry::new(),
                Arc::new(RecordingMemory::new()),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                settings(false),
            )
            .with_hooks(hooks),
        );
        agent.run("go").await.unwrap();
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the pre_turn hook did not fire"
        );
    }

    /// Emits three tool calls on the first turn, then a final answer. The
    /// `EchoTool` sleeps per `sleep_ms`, so completion order differs from call
    /// order (t0 sleeps longest yet is requested first).
    fn seq_provider() -> ScriptedProvider {
        ScriptedProvider::new(vec![
            tool_turn(vec![
                ToolCall {
                    id: "t0".into(),
                    name: "echo".into(),
                    arguments: json!({"sleep_ms": 40, "val": "a"}),
                },
                ToolCall {
                    id: "t1".into(),
                    name: "echo".into(),
                    arguments: json!({"sleep_ms": 0, "val": "b"}),
                },
                ToolCall {
                    id: "t2".into(),
                    name: "echo".into(),
                    arguments: json!({"sleep_ms": 15, "val": "c"}),
                },
            ]),
            final_turn("done"),
        ])
    }

    fn settings(parallel: bool) -> Settings {
        Settings {
            max_iterations: 5,
            // Guard off by default so existing loop tests are unaffected; the
            // non-convergence tests set it explicitly.
            max_unproductive_iters: 0,
            max_tokens: 100,
            temperature: 0.0,
            context_window: 100_000,
            reserve_output: 1000,
            system_prompt: "sys".into(),
            active_personality: None,
            stream: false,
            parallel_tools: parallel,
            tool_timeout_secs: 30,
            recall_limit: 0,
            cwd: std::env::temp_dir(),
            fleet_root: None,
            model: "m".into(),
            provider_name: "p".into(),
            session_id: String::new(),
            context_prepend: vec![],
            context_append: vec![],
            review_in_loop: false,
            review_context_budget: 24_000,
            mode_confidence_floor: 0.6,
            mode_hysteresis: 2,
            grpc_max_in_flight: 0,
            fleet_max_total: 0,
            fleet_max_per_user: 0,
            fleet_slack_app_token_ref: String::new(),
            fleet_webhook_listen: String::new(),
            grpc_auth: GrpcAuthSettings::default(),
            grpc_tls: GrpcTlsSettings::default(),
            per_tenant: false,
            grpc_gateway_exclude: Vec::new(),
        }
    }

    async fn run_with(parallel: bool) -> Vec<String> {
        let memory = RecordingMemory::new();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let agent = Arc::new(Agent::new(
            Arc::new(seq_provider()),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(parallel),
        ));
        let out = agent.run("go").await.unwrap();
        assert_eq!(out, "done");
        memory.tool_order()
    }

    #[tokio::test]
    async fn tool_results_preserve_call_order_when_parallel() {
        // t0 sleeps longest yet is first: order must still be t0, t1, t2.
        assert_eq!(run_with(true).await, vec!["t0", "t1", "t2"]);
    }

    #[tokio::test]
    async fn tool_results_preserve_call_order_when_sequential() {
        assert_eq!(run_with(false).await, vec!["t0", "t1", "t2"]);
    }

    /// A policy that denies exactly one tool name — drives the loop's deny branch.
    struct DenyNamed(&'static str);
    #[async_trait::async_trait]
    impl agent_core::Policy for DenyNamed {
        async fn authorize(&self, call: &ToolCall) -> agent_core::Decision {
            if call.name == self.0 {
                agent_core::Decision::Deny("blocked in test".into())
            } else {
                agent_core::Decision::Allow
            }
        }
    }

    #[tokio::test]
    async fn denied_tool_is_not_run_and_is_reported() {
        let memory = RecordingMemory::new();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![ToolCall {
                id: "t0".into(),
                name: "echo".into(),
                arguments: json!({"val": "secret"}),
            }]),
            final_turn("done"),
        ]);
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(DenyNamed("echo")),
            Metrics::new(),
            settings(false),
        ));
        let out = agent.run("go").await.unwrap();
        assert_eq!(out, "done"); // a denial adapts; it does not abort the run

        let tool_msgs: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| e.message.content_text())
            .collect();
        // The recorded tool result is the denial, and EchoTool never ran (it would
        // otherwise have echoed "secret" back as the result).
        assert!(
            tool_msgs
                .iter()
                .any(|c| c.contains("denied by policy: blocked in test")),
            "no denial recorded: {tool_msgs:?}"
        );
        assert!(
            !tool_msgs.iter().any(|c| c.contains("secret")),
            "tool ran despite deny: {tool_msgs:?}"
        );
    }

    #[tokio::test]
    async fn session_keeps_history_across_turns() {
        // Answers with the number of user messages it sees, proving the working
        // set carried over from the previous turn.
        let counting = FnProvider::new(|req: &CompletionRequest| {
            let users = req.messages.iter().filter(|m| m.role == Role::User).count();
            final_turn(users.to_string())
        });
        let agent = Arc::new(Agent::new(
            Arc::new(counting),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ));
        let mut session = agent.session();
        // Turn 1 sees one user message; turn 2 sees two → history persisted.
        assert_eq!(session.send("hi").await.unwrap(), "1");
        assert_eq!(session.send("more").await.unwrap(), "2");
        // system + user + assistant (turn 1) + user + assistant (turn 2).
        assert!(session.messages().len() >= 5);
    }

    // ---- loop-dispatch coverage (doc 06) -----------------------------------

    fn tool_call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({}),
        }
    }

    /// A tool that always errors — exercises `execute() == Err` → the
    /// `"tool errored: …"` observation.
    struct ErrTool;
    #[async_trait::async_trait]
    impl agent_core::Tool for ErrTool {
        fn name(&self) -> &str {
            "boom"
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: "boom".into(),
                description: "always fails".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            Err(agent_core::Error::Tool("kaboom".into()))
        }
    }

    /// A tool whose (already-capped) output carries the truncation marker — the
    /// loop must record it verbatim.
    struct BigTool;
    #[async_trait::async_trait]
    impl agent_core::Tool for BigTool {
        fn name(&self) -> &str {
            "big"
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: "big".into(),
                description: "big output".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            Ok(Observation::ok(format!(
                "{}\n...[output truncated]",
                "x".repeat(12_000)
            )))
        }
    }

    /// Tracks peak concurrent executions so a test can prove the loop honours
    /// `parallel_safe` (sequential when false, concurrent when true).
    struct ConcProbe {
        active: Arc<std::sync::atomic::AtomicUsize>,
        max: Arc<std::sync::atomic::AtomicUsize>,
        safe: bool,
    }
    #[async_trait::async_trait]
    impl agent_core::Tool for ConcProbe {
        fn name(&self) -> &str {
            "conc"
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: "conc".into(),
                description: "concurrency probe".into(),
                parameters: json!({"type": "object"}),
            }
        }
        fn parallel_safe(&self) -> bool {
            self.safe
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.active.fetch_add(1, SeqCst) + 1;
            self.max.fetch_max(now, SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            self.active.fetch_sub(1, SeqCst);
            Ok(Observation::ok("ok"))
        }
    }

    /// Run one tool turn (`calls`) then a final "done"; return the recorded
    /// `(tool_call_id, content)` events in order.
    async fn dispatch_events(
        tools: ToolRegistry,
        policy: Arc<dyn agent_core::Policy>,
        calls: Vec<ToolCall>,
    ) -> Vec<(String, String)> {
        let memory = RecordingMemory::new();
        let provider = ScriptedProvider::new(vec![tool_turn(calls), final_turn("done")]);
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            policy,
            Metrics::new(),
            settings(false),
        ));
        assert_eq!(agent.run("go").await.unwrap(), "done");
        memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| {
                (
                    e.message.tool_call_id.clone().unwrap_or_default(),
                    e.message.content_text(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn unknown_tool_becomes_error_observation() {
        let events = dispatch_events(
            ToolRegistry::new(),
            Arc::new(crate::policy::AutoApprove),
            vec![tool_call("t0", "nope")],
        )
        .await;
        assert_eq!(events.len(), 1);
        assert!(events[0].1.contains("unknown tool `nope`"), "{events:?}");
    }

    #[tokio::test]
    async fn tool_error_becomes_observation() {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ErrTool));
        let events = dispatch_events(
            tools,
            Arc::new(crate::policy::AutoApprove),
            vec![tool_call("t0", "boom")],
        )
        .await;
        // Wrapped as `tool errored: {e}`, where `e` is `Error::Tool`'s Display.
        assert!(
            events[0].1.contains("tool errored") && events[0].1.contains("kaboom"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn oversized_output_cap_marker_is_recorded() {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(BigTool));
        let events = dispatch_events(
            tools,
            Arc::new(crate::policy::AutoApprove),
            vec![tool_call("t0", "big")],
        )
        .await;
        assert!(
            events[0].1.ends_with("...[output truncated]"),
            "truncation marker not carried into the record"
        );
    }

    #[tokio::test]
    async fn loop_terminates_at_max_iterations() {
        // ScriptedProvider repeats its last response, so the loop is only ever handed
        // a tool request and never an empty-tool-calls (final) turn. On exhaustion the
        // one forced finalize turn is attempted, but the scripted provider ignores the
        // tools-disabled request and replies with the same tool call (no text), so the
        // finalize yields nothing and the run falls back to the DNF error.
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let provider = ScriptedProvider::new(vec![tool_turn(vec![tool_call("t0", "echo")])]);
        let mut s = settings(false);
        s.max_iterations = 3;
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        let err = agent
            .run("go")
            .await
            .expect_err("should hit the iteration bound")
            .to_string();
        assert!(err.contains("max_iterations"), "{err}");
    }

    // ---- non-convergence guard (fix/agent-nonconvergence-guard) -------------
    // A model can spin re-issuing tool calls it has already made (a 40-file PR
    // once looped `git_grep` to the max_iterations ceiling). The guard counts
    // iterations whose tool calls are ALL already-seen and force-finalizes after
    // `max_unproductive_iters` consecutive such turns. Distinct exploration always
    // introduces a novel signature, so a progressing run is never cut.

    /// Model capabilities that advertise tool support (so the loop sends the tool
    /// schema on normal turns; the finalize turn is the only tools-empty request).
    fn tool_caps() -> agent_core::ModelCapabilities {
        agent_core::ModelCapabilities {
            supports_tools: true,
            context_window: 100_000,
            supports_response_format: false,
            supports_vision: false,
        }
    }

    /// An agent with `EchoTool` registered and the guard configured.
    fn guard_agent(
        provider: Arc<dyn LlmProvider>,
        max_iterations: usize,
        max_unproductive: usize,
    ) -> Arc<Agent> {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let mut s = settings(false);
        s.max_iterations = max_iterations;
        s.max_unproductive_iters = max_unproductive;
        Arc::new(Agent::new(
            provider,
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ))
    }

    /// Run a scripted provider through the guarded loop; return the result and the
    /// number of provider round-trips (so a test can prove an early stop).
    async fn run_scripted_guard(
        responses: Vec<CompletionResponse>,
        max_iterations: usize,
        max_unproductive: usize,
    ) -> (anyhow::Result<String>, usize) {
        let provider = Arc::new(ScriptedProvider::new(responses));
        let agent = guard_agent(provider.clone(), max_iterations, max_unproductive);
        let res = agent.run("go").await;
        (res, provider.calls())
    }

    fn echo_call(id: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "echo".into(),
            arguments: args,
        }
    }

    /// `positive_`/`adversarial_`/`boundary_`: a provider that repeats ONE tool
    /// call every turn (same signature) trips the guard, which force-finalizes
    /// exactly `threshold`+2 round-trips in (turn 1 is first-seen/novel, then
    /// `threshold` unproductive turns, then one finalize) — far below
    /// max_iterations=20. The scripted provider also repeats on the tools-disabled
    /// finalize, so it yields no text and the run DNFs — but it stopped EARLY.
    #[rstest]
    #[case::positive_repeated_tool_call(3, false)]
    #[case::boundary_fires_exactly_at_threshold_two(2, false)]
    #[case::adversarial_hostile_args_hashed_safely(3, true)]
    #[tokio::test]
    async fn nonconvergence_guard_fires_and_stops_early(
        #[case] threshold: usize,
        #[case] hostile: bool,
    ) {
        // The adversarial case feeds traversal + shell-injection + a 50 KB blob as
        // the (model-controlled) tool args; the guard only *hashes* them, so this
        // must not panic and must still fire.
        let args = if hostile {
            json!({
                "path": "../../../../etc/passwd",
                "inj": "$(rm -rf /)",
                "blob": "x".repeat(50_000),
            })
        } else {
            json!({})
        };
        let (res, calls) =
            run_scripted_guard(vec![tool_turn(vec![echo_call("t0", args)])], 20, threshold).await;
        // The DNF names the guard as the cause — NOT max_iterations, which the loop
        // never reached (the scripted repeat also yields no text on the finalize).
        let err = res.expect_err("expected an early-finalize DNF").to_string();
        assert!(
            err.contains("non-convergence guard"),
            "DNF should name the guard cause, got: {err}"
        );
        assert!(
            err.contains(&format!("{threshold} unproductive")),
            "DNF should render the unproductive-iteration threshold, got: {err}"
        );
        assert_eq!(
            calls,
            threshold + 2,
            "guard should force-finalize exactly at the threshold, well below max_iterations"
        );
    }

    /// `positive_`: the same stall, but the finalize turn (tools disabled) DOES
    /// answer — the run returns that answer rather than DNF-ing.
    #[tokio::test]
    async fn positive_guard_returns_finalize_answer() {
        let provider = Arc::new(
            FnProvider::new(|req: &CompletionRequest| {
                if req.tools.is_empty() {
                    final_turn("guard-finalized")
                } else {
                    tool_turn(vec![echo_call("t0", json!({}))])
                }
            })
            .with_capabilities(tool_caps()),
        );
        assert_eq!(
            guard_agent(provider, 20, 3).run("go").await.unwrap(),
            "guard-finalized"
        );
    }

    /// `negative_`: every turn issues a DISTINCT tool call (novel signature) → the
    /// guard never fires; the model reaches its own final answer uncut.
    #[tokio::test]
    async fn negative_distinct_exploration_not_cut() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = Arc::new(
            FnProvider::new(move |req: &CompletionRequest| {
                if req.tools.is_empty() {
                    return final_turn("unexpected-finalize");
                }
                let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if i < 6 {
                    tool_turn(vec![echo_call(&format!("t{i}"), json!({ "q": i }))])
                } else {
                    final_turn("explored-done")
                }
            })
            .with_capabilities(tool_caps()),
        );
        assert_eq!(
            guard_agent(provider, 20, 3).run("go").await.unwrap(),
            "explored-done"
        );
    }

    /// `negative_`: a first-turn final answer (no tool calls) — the guard is inert.
    #[tokio::test]
    async fn negative_final_answer_first_turn_guard_inert() {
        let provider = Arc::new(
            FnProvider::new(|_r: &CompletionRequest| final_turn("immediate"))
                .with_capabilities(tool_caps()),
        );
        assert_eq!(
            guard_agent(provider, 20, 3).run("go").await.unwrap(),
            "immediate"
        );
    }

    /// `boundary_`: A,A,A then a novel B RESETS the streak, then A,A reaches the
    /// final answer. With threshold 3 the run completes (never 3 consecutive
    /// unproductive turns), proving a novel call clears the counter.
    #[tokio::test]
    async fn boundary_novel_call_resets_counter() {
        let script = vec![
            tool_turn(vec![echo_call("a", json!({}))]),
            tool_turn(vec![echo_call("a", json!({}))]),
            tool_turn(vec![echo_call("a", json!({}))]),
            tool_turn(vec![echo_call("b", json!({ "x": 1 }))]), // novel → reset
            tool_turn(vec![echo_call("a", json!({}))]),
            tool_turn(vec![echo_call("a", json!({}))]),
            final_turn("resolved"),
        ];
        let (res, calls) = run_scripted_guard(script, 20, 3).await;
        assert_eq!(res.unwrap(), "resolved");
        assert_eq!(calls, 7, "no early stop — the novel B reset the streak");
    }

    /// `corner_`: `max_unproductive_iters = 0` disables the guard → a repeated call
    /// spins to the max_iterations ceiling (existing exhaustion path, unchanged).
    #[tokio::test]
    async fn corner_guard_disabled_when_zero() {
        let (res, calls) =
            run_scripted_guard(vec![tool_turn(vec![echo_call("t0", json!({}))])], 4, 0).await;
        assert!(res.unwrap_err().to_string().contains("max_iterations"));
        assert_eq!(calls, 5, "4 loop iters + 1 finalize — no early stop");
    }

    /// `corner_`: one tool call then a final answer — never a repeat, guard inert.
    #[tokio::test]
    async fn corner_single_tool_call_completes_normally() {
        let script = vec![
            tool_turn(vec![echo_call("t0", json!({}))]),
            final_turn("done-after-one-tool"),
        ];
        let (res, calls) = run_scripted_guard(script, 20, 3).await;
        assert_eq!(res.unwrap(), "done-after-one-tool");
        assert_eq!(calls, 2);
    }

    // ---- max_iterations finalize turn (Bug 2a) -----------------------------

    /// Build an agent with `EchoTool` registered (so loop turns carry a non-empty
    /// tool schema — the finalize turn is the only request sent with NO tools).
    fn finalize_agent<P: LlmProvider + 'static>(provider: P, max_iterations: usize) -> Arc<Agent> {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let mut s = settings(false);
        s.max_iterations = max_iterations;
        Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ))
    }

    #[tokio::test]
    async fn positive_exhaustion_returns_finalize_answer() {
        // desc: the model keeps requesting tools until the step budget is exhausted;
        // the forced finalize turn (sent with no tools) then answers in text. expect:
        // the run returns that answer instead of discarding the whole run.
        let provider = FnProvider::new(|req: &CompletionRequest| {
            if req.tools.is_empty() {
                final_turn("FINAL: my best partial answer")
            } else {
                tool_turn(vec![tool_call("t0", "echo")])
            }
        });
        let out = finalize_agent(provider, 3)
            .run("go")
            .await
            .expect("finalize answer returned");
        assert_eq!(out, "FINAL: my best partial answer");
    }

    #[tokio::test]
    async fn positive_finalize_turn_has_tools_disabled() {
        // desc: the finalize turn must be sent with NO tools so the model cannot start
        // another action. expect: every loop turn carries tools, the final (finalize)
        // request carries none.
        let seen: Arc<std::sync::Mutex<Vec<bool>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let provider = FnProvider::new(move |req: &CompletionRequest| {
            seen2.lock().unwrap().push(!req.tools.is_empty());
            if req.tools.is_empty() {
                final_turn("done")
            } else {
                tool_turn(vec![tool_call("t0", "echo")])
            }
        });
        let out = finalize_agent(provider, 2).run("go").await.expect("answer");
        assert_eq!(out, "done");
        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![true, true, false],
            "two loop turns carry tools, the finalize turn drops them: {calls:?}"
        );
    }

    #[tokio::test]
    async fn negative_finalize_empty_falls_back_to_error() {
        // desc: the finalize turn produces no text (an empty answer). expect: the run
        // does NOT return a fake-empty success — it falls back to the DNF error.
        let provider = FnProvider::new(|req: &CompletionRequest| {
            if req.tools.is_empty() {
                final_turn("") // empty finalize
            } else {
                tool_turn(vec![tool_call("t0", "echo")])
            }
        });
        let err = finalize_agent(provider, 2)
            .run("go")
            .await
            .expect_err("empty finalize must not be a success")
            .to_string();
        assert!(err.contains("max_iterations"), "{err}");
    }

    #[tokio::test]
    async fn boundary_finalize_runs_exactly_once() {
        // desc: the finalize turn is a single shot outside the loop, not another loop.
        // expect: exactly `max_iterations` loop calls + one finalize call, no more.
        let calls: Arc<std::sync::atomic::AtomicUsize> =
            Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls2 = calls.clone();
        let provider = FnProvider::new(move |req: &CompletionRequest| {
            calls2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if req.tools.is_empty() {
                final_turn("done")
            } else {
                tool_turn(vec![tool_call("t0", "echo")])
            }
        });
        let out = finalize_agent(provider, 3).run("go").await.expect("answer");
        assert_eq!(out, "done");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "3 loop turns + exactly 1 finalize turn"
        );
    }

    // ---- baked review-session defaults (Bug 3) -----------------------------

    /// A no-op tool with an arbitrary real name, so a test registry can hold both
    /// the review read-only subset and mutating tools under their actual names.
    struct NamedTool(&'static str);
    #[async_trait::async_trait]
    impl agent_core::Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: self.0.into(),
                description: "test tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            Ok(Observation::ok(format!("{} ran", self.0)))
        }
    }

    /// An agent whose registry holds a realistic mix: two read-only review tools
    /// and two mutating tools a review session must never expose.
    fn mixed_tools_agent() -> Arc<Agent> {
        let mut tools = ToolRegistry::new();
        for name in ["read_file", "grep", "bash", "write_file"] {
            tools.register(Arc::new(NamedTool(name)));
        }
        Arc::new(Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ))
    }

    // ---- CP-06b: worker session seeding, Spend cap, worker_model override ----

    /// A scripted response that reports token usage (the spend accounting input).
    fn turn_with_usage(
        resp: CompletionResponse,
        prompt: u32,
        completion: u32,
    ) -> CompletionResponse {
        CompletionResponse {
            usage: Some(agent_core::Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
                ..Default::default()
            }),
            ..resp
        }
    }

    /// An agent over `provider` whose registry holds a read tool, two mutating
    /// tools and `forge` — the set a worker session must trim.
    fn worker_agent(provider: Arc<dyn LlmProvider>) -> Agent {
        let mut tools = ToolRegistry::new();
        for name in ["read_file", "bash", "write_file", "forge"] {
            tools.register(Arc::new(NamedTool(name)));
        }
        Agent::new(
            provider,
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        )
    }

    /// `worker_session` seeds the leaf's session: implement mode, the worktree as
    /// the tool cwd, the policy's cap armed, and `forge` withdrawn while the
    /// mutating tools stay (a worker edits; the protocol opens the PR).
    #[test]
    fn positive_worker_session_seeded_for_the_leaf() {
        let agent = Arc::new(worker_agent(Arc::new(FnProvider::new(
            |_req: &CompletionRequest| final_turn("ok"),
        ))));
        let cwd = std::env::temp_dir().join("leaf-wt");
        let session = agent.worker_session(
            agent_core::SessionKey::local("campaign-7"),
            cwd.clone(),
            1_000,
        );
        assert_eq!(session.current_mode, TaskMode::Implement);
        assert_eq!(session.tool_ctx.cwd, cwd);
        assert_eq!(
            session.spend(),
            Spend {
                tokens_in: 0,
                tokens_out: 0,
                cap: Some(1_000)
            }
        );
        let names: Vec<&str> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(!names.contains(&"forge"), "forge withdrawn: {names:?}");
        assert!(
            names.contains(&"bash")
                && names.contains(&"write_file")
                && names.contains(&"read_file"),
            "the working tools stay: {names:?}"
        );
        assert!(session.prompt_context().contains("mode:implement"));
    }

    /// An ordinary session is untouched by the worker seeding: no cap, the full
    /// tool set, the default mode.
    #[test]
    fn negative_plain_session_has_no_cap_and_keeps_forge() {
        let agent = Arc::new(worker_agent(Arc::new(FnProvider::new(
            |_req: &CompletionRequest| final_turn("ok"),
        ))));
        let session = agent.session();
        assert_eq!(session.spend().cap, None);
        assert!(session.tool_schemas.iter().any(|s| s.name == "forge"));
        assert_eq!(session.current_mode, TaskMode::default());
    }

    /// `Spend` arithmetic: saturating sums, and `exceeded` only past a cap.
    #[rstest]
    #[case::positive_accumulates(&[(10, 5), (20, 5)], None, 40, false)]
    #[case::corner_no_cap_never_exceeds(&[(u64::MAX, 1)], None, u64::MAX, false)]
    #[case::boundary_exact_cap(&[(60, 40)], Some(100), 100, false)]
    #[case::boundary_one_over(&[(60, 41)], Some(100), 101, true)]
    #[case::boundary_zero_cap_first_token(&[(0, 1)], Some(0), 1, true)]
    #[case::adversarial_saturates_no_overflow(&[(u64::MAX, 0), (1, u64::MAX)], Some(u64::MAX), u64::MAX, false)]
    fn spend_rows(
        #[case] adds: &[(u64, u64)],
        #[case] cap: Option<u64>,
        #[case] total: u64,
        #[case] exceeded: bool,
    ) {
        let mut spend = Spend {
            cap,
            ..Spend::default()
        };
        for (i, o) in adds {
            spend.add(*i, *o);
        }
        assert_eq!(spend.total(), total);
        assert_eq!(spend.exceeded(), exceeded);
    }

    /// The cap fires inside the loop: turn 1 (60 tokens) fits under 100, turn 2
    /// brings the total to 120 ⇒ the turn fails with a downcastable
    /// `BudgetExceeded` and the session's spend records what was used.
    #[tokio::test]
    async fn boundary_worker_spend_cap_fails_the_turn() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            turn_with_usage(tool_turn(vec![tool_call("t0", "read_file")]), 40, 20),
            turn_with_usage(final_turn("done"), 40, 20),
        ]));
        let agent = Arc::new(worker_agent(provider));
        let mut session = agent.worker_session(
            agent_core::SessionKey::local("campaign-1"),
            std::env::temp_dir(),
            100,
        );
        let err = session
            .send("do the leaf")
            .await
            .expect_err("over the cap must fail the turn");
        let budget = err
            .downcast_ref::<BudgetExceeded>()
            .expect("a BudgetExceeded the worker can downcast");
        assert_eq!(
            *budget,
            BudgetExceeded {
                used: 120,
                cap: 100
            }
        );
        assert_eq!(
            err.to_string(),
            "token budget exceeded: used 120 of cap 100"
        );
        assert_eq!(session.spend().total(), 120);
    }

    /// Exactly the cap is not over it: the same two turns under a cap of 120 finish.
    #[tokio::test]
    async fn boundary_worker_spend_exact_cap_passes() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            turn_with_usage(tool_turn(vec![tool_call("t0", "read_file")]), 40, 20),
            turn_with_usage(final_turn("done"), 40, 20),
        ]));
        let agent = Arc::new(worker_agent(provider));
        let mut session = agent.worker_session(
            agent_core::SessionKey::local("campaign-1"),
            std::env::temp_dir(),
            120,
        );
        assert_eq!(session.send("do the leaf").await.unwrap(), "done");
        assert_eq!(
            session.spend(),
            Spend {
                tokens_in: 80,
                tokens_out: 40,
                cap: Some(120)
            }
        );
    }

    /// An uncapped session only accumulates — the same spend never fails it.
    #[tokio::test]
    async fn corner_plain_session_accumulates_without_cap() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            turn_with_usage(tool_turn(vec![tool_call("t0", "read_file")]), 40, 20),
            turn_with_usage(final_turn("done"), 40, 20),
        ]));
        let agent = Arc::new(worker_agent(provider));
        let mut session = agent.session();
        assert_eq!(session.send("go").await.unwrap(), "done");
        assert_eq!(session.spend().total(), 120);
        assert_eq!(session.spend().cap, None);
    }

    /// `[campaign] worker_model` drives worker sessions only: the pinned provider
    /// answers the worker session, the main provider still answers a plain one.
    #[tokio::test]
    async fn positive_worker_model_override_drives_worker_sessions_only() {
        let main: Arc<dyn LlmProvider> =
            Arc::new(ScriptedProvider::new(vec![final_turn("from-main")]));
        let pinned: Arc<dyn LlmProvider> =
            Arc::new(ScriptedProvider::new(vec![final_turn("from-worker-model")]));
        let agent = Arc::new(worker_agent(main).with_campaign_worker_provider(pinned));
        let mut worker = agent.worker_session(
            agent_core::SessionKey::local("campaign-2"),
            std::env::temp_dir(),
            1_000,
        );
        assert_eq!(worker.send("leaf").await.unwrap(), "from-worker-model");
        let mut plain = agent.session();
        assert_eq!(plain.send("hi").await.unwrap(), "from-main");
    }

    /// No pin ⇒ the worker getter is the main provider (nothing else is dialed).
    #[test]
    fn corner_worker_provider_falls_back_to_main() {
        let agent = worker_agent(Arc::new(ScriptedProvider::new(vec![final_turn("x")])));
        assert!(Arc::ptr_eq(
            &agent.campaign_worker_provider(),
            &agent.provider
        ));
    }

    #[test]
    fn positive_review_session_gets_readonly_subset() {
        // A seeded review session advertises only the read-only subset.
        let agent = mixed_tools_agent();
        let mut session = agent.session();
        session.seed_review(Some("code-review".into()));
        let names: Vec<&str> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            names.contains(&"read_file") && names.contains(&"grep"),
            "read-only tools kept: {names:?}"
        );
        assert!(
            names.iter().all(|n| REVIEW_READONLY_TOOLS.contains(n)),
            "only read-only tools advertised: {names:?}"
        );
    }

    #[test]
    fn negative_mutating_tools_absent_in_review_mode() {
        // bash/write_file must not survive into a review session's advertised set.
        let agent = mixed_tools_agent();
        let mut session = agent.session();
        session.seed_review(None);
        let names: Vec<&str> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(!names.contains(&"bash"), "bash advertised: {names:?}");
        assert!(
            !names.contains(&"write_file"),
            "write_file advertised: {names:?}"
        );
    }

    #[test]
    fn positive_non_review_session_unaffected() {
        // An ordinary (unseeded) session keeps the full registry — no restriction.
        let agent = mixed_tools_agent();
        let session = agent.session();
        let names: Vec<&str> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            names.contains(&"bash") && names.contains(&"write_file"),
            "a non-review session keeps mutating tools: {names:?}"
        );
    }

    /// Drive one review-seeded turn and return the `max_tokens` the provider saw.
    /// No classifier is wired, so the seeded Review mode holds through `send`.
    async fn review_turn_max_tokens(settings_max_tokens: u32) -> u32 {
        let seen: Arc<std::sync::Mutex<Option<u32>>> = Arc::new(std::sync::Mutex::new(None));
        let seen2 = seen.clone();
        let provider = FnProvider::new(move |req: &CompletionRequest| {
            *seen2.lock().unwrap() = Some(req.max_tokens);
            final_turn("review done")
        });
        let mut s = settings(false);
        s.max_tokens = settings_max_tokens;
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        let mut session = agent.session();
        session.seed_review(Some("code-review".into()));
        assert_eq!(session.send("review this").await.unwrap(), "review done");
        let saw = seen.lock().unwrap().expect("provider saw a request");
        saw
    }

    #[tokio::test]
    async fn boundary_max_tokens_raised_to_floor() {
        // A review turn with a too-small configured max_tokens is floored.
        assert_eq!(review_turn_max_tokens(2048).await, REVIEW_MAX_TOKENS_FLOOR);
    }

    #[tokio::test]
    async fn corner_explicit_higher_max_tokens_preserved() {
        // An explicit value above the floor is preserved (a floor, not an override).
        assert_eq!(review_turn_max_tokens(16_384).await, 16_384);
    }

    #[tokio::test]
    async fn negative_non_review_max_tokens_not_floored() {
        // The floor is review-only: an ordinary turn keeps its configured value.
        let seen: Arc<std::sync::Mutex<Option<u32>>> = Arc::new(std::sync::Mutex::new(None));
        let seen2 = seen.clone();
        let provider = FnProvider::new(move |req: &CompletionRequest| {
            *seen2.lock().unwrap() = Some(req.max_tokens);
            final_turn("done")
        });
        let mut s = settings(false);
        s.max_tokens = 2048;
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        assert_eq!(agent.run("hello").await.unwrap(), "done");
        assert_eq!(seen.lock().unwrap().expect("saw a request"), 2048);
    }

    #[tokio::test]
    async fn adversarial_injected_mutating_tool_refused_in_review() {
        // A hostile diff makes the model emit a `bash` call. bash IS in the process
        // registry, but a review session never advertised it — dispatch refuses it
        // fail-closed (it never executes) and the loop records the refusal.
        let memory = RecordingMemory::new();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(NamedTool("read_file")));
        tools.register(Arc::new(NamedTool("bash")));
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![tool_call("t0", "bash")]),
            final_turn("done"),
        ]);
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ));
        let mut session = agent.session();
        session.seed_review(None);
        assert_eq!(session.send("review this").await.unwrap(), "done");
        let tool_msgs: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| e.message.content_text())
            .collect();
        assert_eq!(tool_msgs.len(), 1, "{tool_msgs:?}");
        assert!(
            tool_msgs[0].contains("not available in this session"),
            "injected bash must be refused fail-closed: {tool_msgs:?}"
        );
        assert!(
            !tool_msgs[0].contains("bash ran"),
            "bash must NOT execute: {tool_msgs:?}"
        );
    }

    // ---- a fleet review session's tools are rooted at the PR under review ---
    //
    // The backend's tools are rooted at the process cwd / `[git]` repo — for a fleet,
    // an unrelated checkout. `bind_review_workspace` must make the filesystem tools
    // see the PR worktree and rebind the advertised `git_*` tools to the row's repo,
    // without widening the review session's read-only set.

    /// A filesystem-style tool that reports the cwd it was handed.
    #[cfg(feature = "git")]
    struct CwdTool(&'static str);
    #[cfg(feature = "git")]
    #[async_trait::async_trait]
    impl agent_core::Tool for CwdTool {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: self.0.into(),
                description: "test tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            Ok(Observation::ok(format!("cwd={}", c.cwd.display())))
        }
    }

    #[cfg(feature = "git")]
    #[rstest::rstest]
    #[case::positive_git_read_served_by_pr_repo(
        true, "git_read", json!({"rev": "HEAD", "path": "f.rs"}), "PR-SIDE", "BACKEND-SIDE"
    )]
    #[case::positive_file_tool_cwd_is_pr_worktree(
        true, "read_file", json!({}), "cwd=/fleet/acme/web/worktrees/pr-42", "cwd=/srv/fleet-process"
    )]
    #[case::negative_unbound_session_keeps_backend_repo(
        false, "git_read", json!({"rev": "HEAD", "path": "f.rs"}), "BACKEND-SIDE", "PR-SIDE"
    )]
    #[case::corner_missing_blob_errors_from_pr_repo_not_backend(
        true, "git_read", json!({"rev": "HEAD", "path": "only-in-backend.rs"}), "", "BACKEND-ONLY"
    )]
    #[case::adversarial_injected_bash_still_refused(
        true, "bash", json!({}), "not available in this session", "bash ran"
    )]
    #[case::adversarial_mutating_git_tool_not_revived(
        true, "git_worktree", json!({"action": "add", "rev": "HEAD"}), "not available in this session", "/fixture"
    )]
    #[tokio::test]
    async fn review_workspace_binding(
        #[case] bind: bool,
        #[case] tool: &str,
        #[case] args: serde_json::Value,
        #[case] want: &str,
        #[case] never: &str,
    ) {
        let backend_repo = Arc::new(
            agent_testkit::FixtureRepo::new()
                .with_blob("HEAD", "f.rs", "BACKEND-SIDE")
                .with_blob("HEAD", "only-in-backend.rs", "BACKEND-ONLY"),
        );
        let pr_repo =
            Arc::new(agent_testkit::FixtureRepo::new().with_blob("HEAD", "f.rs", "PR-SIDE"));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(CwdTool("read_file")));
        tools.register(Arc::new(NamedTool("bash")));
        for t in agent_tools::git_tools(backend_repo) {
            tools.register(t);
        }
        let memory = RecordingMemory::new();
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![ToolCall {
                id: "t0".into(),
                name: tool.into(),
                arguments: args,
            }]),
            final_turn("done"),
        ]);
        let mut s = settings(false);
        s.cwd = std::path::PathBuf::from("/srv/fleet-process");
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        let mut session = agent.session();
        session.seed_review(None);
        if bind {
            session.bind_review_workspace(agent_core::ReviewWorkspace {
                worktree: std::path::PathBuf::from("/fleet/acme/web/worktrees/pr-42"),
                repo: pr_repo,
                search: None,
                changed: Vec::new(),
            });
        }
        assert_eq!(session.send("review this").await.unwrap(), "done");

        let obs: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| e.message.content_text())
            .collect();
        assert_eq!(obs.len(), 1, "{tool}: {obs:?}");
        assert!(obs[0].contains(want), "{tool}: want {want:?} in {obs:?}");
        assert!(
            !obs[0].contains(never),
            "{tool}: {never:?} leaked into {obs:?}"
        );
    }

    #[cfg(feature = "git")]
    #[tokio::test]
    async fn positive_fleet_run_review_roots_tools_at_workspace() {
        // Composition: the FleetHost seam (SessionManager::run_review) carries the
        // workspace into the admitted review session — its git_read is served by the
        // PR repo and its file tools see the PR worktree, in one review run.
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(CwdTool("read_file")));
        for t in agent_tools::git_tools(Arc::new(agent_testkit::FixtureRepo::new().with_blob(
            "HEAD",
            "f.rs",
            "BACKEND-SIDE",
        ))) {
            tools.register(t);
        }
        let memory = RecordingMemory::new();
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![
                ToolCall {
                    id: "t0".into(),
                    name: "git_read".into(),
                    arguments: json!({"rev": "HEAD", "path": "f.rs"}),
                },
                ToolCall {
                    id: "t1".into(),
                    name: "read_file".into(),
                    arguments: json!({}),
                },
            ]),
            final_turn("REVIEW"),
        ]);
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ));
        let mgr = SessionManager::new(agent);
        let narrative = agent_core::FleetHost::run_review(
            &mgr,
            agent_core::SessionKey::parse("acme", "web-pr-42").unwrap(),
            "review PR 42".into(),
            None,
            agent_core::ReviewWorkspace {
                worktree: std::path::PathBuf::from("/fleet/acme/web/worktrees/pr-42"),
                repo: Arc::new(
                    agent_testkit::FixtureRepo::new().with_blob("HEAD", "f.rs", "PR-SIDE"),
                ),
                search: None,
                changed: Vec::new(),
            },
        )
        .await
        .expect("review ran");
        assert_eq!(narrative, "REVIEW");
        let obs: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| e.message.content_text())
            .collect();
        assert!(
            obs.iter().any(|o| o.contains("PR-SIDE")),
            "git_read served by the PR repo: {obs:?}"
        );
        assert!(
            obs.iter().all(|o| !o.contains("BACKEND-SIDE")),
            "the process repo never served the review: {obs:?}"
        );
        assert!(
            obs.iter()
                .any(|o| o.contains("cwd=/fleet/acme/web/worktrees/pr-42")),
            "file tools rooted at the PR worktree: {obs:?}"
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn negative_binding_never_widens_advertised_tools() {
        // Binding rebinds only what seed_review already advertised: the mutating git
        // tools (git_worktree/git_checkpoint) and bash stay unadvertised.
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(NamedTool("bash")));
        for t in agent_tools::git_tools(Arc::new(agent_testkit::FixtureRepo::new())) {
            tools.register(t);
        }
        let agent = Arc::new(Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ));
        let mut session = agent.session();
        session.seed_review(None);
        let before: Vec<String> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.clone())
            .collect();
        session.bind_review_workspace(agent_core::ReviewWorkspace {
            worktree: std::env::temp_dir(),
            repo: Arc::new(agent_testkit::FixtureRepo::new()),
            search: None,
            changed: Vec::new(),
        });
        let after: Vec<String> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(before, after, "advertised set unchanged by binding");
        for name in ["bash", "git_worktree", "git_checkpoint"] {
            assert!(
                !after.iter().any(|n| n == name),
                "{name} advertised: {after:?}"
            );
            assert!(
                session.tool_overrides.get(name).is_none(),
                "{name} must not be rebound"
            );
        }
        assert!(
            session.tool_overrides.get("git_read").is_some(),
            "advertised read-only git tools are rebound"
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum Shared {
        None,
        Present,
    }

    // A review workspace that carries the row's index adds exactly one `search` (over
    // that index, flagging the PR's changed files pre-PR), replacing any process-wide
    // one; without it nothing is added. The write tools stay unadvertised either way.
    #[cfg(feature = "search")]
    #[rstest::rstest]
    #[case::positive_row_index_adds_search(
        "a row index adds one review search",
        true,
        Shared::None
    )]
    #[case::adversarial_replaces_process_search(
        "a process-wide search (another tree) is replaced, never kept beside it",
        true,
        Shared::Present
    )]
    #[case::negative_no_row_index_no_search("no row index: no search added", false, Shared::None)]
    #[tokio::test]
    async fn review_workspace_search(
        #[case] description: &str,
        #[case] with_index: bool,
        #[case] shared: Shared,
    ) {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(NamedTool("bash")));
        if matches!(shared, Shared::Present) {
            tools.register(Arc::new(agent_tools::SearchTool::new(Arc::new(
                agent_testkit::FixtureSearch::new().with_hits(vec![
                    agent_testkit::FixtureSearch::hit("OTHER_TREE.rs", 1, "x"),
                ]),
            ))));
        }
        let agent = Arc::new(Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ));
        let mut session = agent.session();
        session.seed_review(None);
        let row_index: Arc<dyn agent_core::SearchBackend> =
            Arc::new(agent_testkit::FixtureSearch::new().with_hits(vec![
                agent_testkit::FixtureSearch::hit("src/changed.rs", 3, "fn a()"),
                agent_testkit::FixtureSearch::hit("src/other.rs", 9, "fn a()"),
            ]));
        session.bind_review_workspace(agent_core::ReviewWorkspace {
            worktree: std::env::temp_dir(),
            repo: Arc::new(agent_testkit::FixtureRepo::new()),
            search: with_index.then_some(row_index),
            changed: vec![std::path::PathBuf::from("src/changed.rs")],
        });
        let advertised: Vec<&str> = session
            .tool_schemas
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        let searches = advertised.iter().filter(|n| **n == "search").count();
        assert_eq!(
            searches,
            usize::from(with_index),
            "{description}: {advertised:?}"
        );
        assert!(
            !advertised.contains(&"bash"),
            "{description}: bash never advertised"
        );
        if !with_index {
            assert!(
                session.tool_overrides.get("search").is_none(),
                "{description}"
            );
            return;
        }
        let tool = session.tool_overrides.get("search").expect("bound");
        let obs = tool
            .execute(
                serde_json::json!({"query": "a"}),
                &ToolContext {
                    cwd: std::env::temp_dir(),
                },
            )
            .await
            .unwrap();
        assert!(
            !obs.content.contains("OTHER_TREE"),
            "{description}: {}",
            obs.content
        );
        let flagged: Vec<&str> = obs
            .content
            .lines()
            .filter(|l| l.contains("[pre-PR"))
            .collect();
        assert_eq!(flagged.len(), 1, "{description}: {}", obs.content);
        assert!(flagged[0].starts_with("src/changed.rs:3"), "{description}");
    }

    // ---- compaction reserve tracks the request's max_tokens (Bug L1) -------

    /// A `ContextStrategy` that records the `reserve_output` of the budget handed to
    /// `compact`, so a test can assert the loop reserves output room for the tokens
    /// the request actually claims.
    #[derive(Clone, Default)]
    struct RecordingContext {
        last_reserve: Arc<std::sync::Mutex<Option<u32>>>,
    }
    #[async_trait::async_trait]
    impl agent_core::ContextStrategy for RecordingContext {
        async fn assemble(
            &self,
            input: agent_core::ContextInput,
        ) -> agent_core::Result<Vec<Message>> {
            Ok(vec![
                Message::system(input.system_prompt),
                Message::user(input.goal),
            ])
        }
        async fn compact(
            &self,
            _working: &mut agent_core::WorkingSet,
            budget: &agent_core::TokenBudget,
            _switch: Option<(agent_core::TaskMode, agent_core::TaskMode)>,
        ) -> agent_core::Result<agent_core::CompactAction> {
            *self.last_reserve.lock().unwrap() = Some(budget.reserve_output);
            Ok(agent_core::CompactAction::Budget)
        }
    }

    /// Drive one tool turn (so the loop reaches the post-tool compaction) then a
    /// final answer, and return the `reserve_output` compaction was handed.
    async fn recorded_compact_reserve(review: bool, max_tokens: u32, reserve_output: u32) -> u32 {
        let ctx = RecordingContext::default();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![tool_call("t0", "echo")]),
            final_turn("done"),
        ]);
        let mut s = settings(false);
        s.max_tokens = max_tokens;
        s.reserve_output = reserve_output;
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(ctx.clone()),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        let mut session = agent.session();
        if review {
            session.seed_review(None);
        }
        session.send("go").await.unwrap();
        let r = ctx.last_reserve.lock().unwrap().expect("compaction ran");
        r
    }

    #[tokio::test]
    async fn boundary_review_compaction_reserves_for_the_floored_output() {
        // Review floors max_tokens to 8192; compaction must reserve at least that,
        // even though the configured reserve_output (2048) is smaller — else the
        // trimmed prompt + 8192 output overflows the window.
        assert_eq!(recorded_compact_reserve(true, 2048, 2048).await, 8192);
    }

    #[tokio::test]
    async fn corner_non_review_reserve_raised_to_match_max_tokens() {
        // The invariant is general: a non-review config with max_tokens > reserve
        // also gets the reserve raised to the request's output cap.
        assert_eq!(recorded_compact_reserve(false, 4096, 1024).await, 4096);
    }

    #[tokio::test]
    async fn negative_reserve_unchanged_when_already_large_enough() {
        // reserve_output already >= max_tokens → left untouched (no lowering).
        assert_eq!(recorded_compact_reserve(false, 1000, 8000).await, 8000);
    }

    // ---- live active-personality head base (Round 3 phase 3) ----------------

    use agent_core::ActivePersonalityCell as _;

    /// A `ContextStrategy` that records the `system_prompt` (head base) each assembly
    /// receives — so a test can prove which base a session ran on.
    #[derive(Clone, Default)]
    struct CapturingHead {
        heads: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl agent_core::ContextStrategy for CapturingHead {
        async fn assemble(
            &self,
            input: agent_core::ContextInput,
        ) -> agent_core::Result<Vec<Message>> {
            self.heads.lock().unwrap().push(input.system_prompt.clone());
            Ok(vec![
                Message::system(input.system_prompt),
                Message::user(input.goal),
            ])
        }
        async fn compact(
            &self,
            _working: &mut agent_core::WorkingSet,
            _budget: &agent_core::TokenBudget,
            _switch: Option<(agent_core::TaskMode, agent_core::TaskMode)>,
        ) -> agent_core::Result<agent_core::CompactAction> {
            Ok(agent_core::CompactAction::Budget)
        }
    }

    /// A minimal live [`agent_core::ActivePersonalityCell`] whose base a test can swap.
    #[derive(Default)]
    struct SwitchableCell {
        cur: std::sync::Mutex<String>,
    }
    impl agent_core::ActivePersonalityCell for SwitchableCell {
        fn id(&self) -> String {
            self.cur.lock().unwrap().clone()
        }
        fn base(&self) -> String {
            self.cur.lock().unwrap().clone()
        }
        fn set(&self, id: &str) -> agent_core::Result<()> {
            *self.cur.lock().unwrap() = id.to_string();
            Ok(())
        }
    }

    fn head_capturing_agent(ctx: CapturingHead, s: Settings) -> Arc<Agent> {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        Arc::new(Agent::new(
            Arc::new(ScriptedProvider::new(vec![final_turn("done")])),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(ctx),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ))
    }

    // positive: switching the live cell changes the head base the NEXT assembled
    // session runs on — no restart. (The base is read at session assembly, the
    // stable-head point; the situational messages[1] machinery is untouched.)
    #[tokio::test]
    async fn positive_live_switch_changes_head_base() {
        let cell = Arc::new(SwitchableCell::default());
        cell.set("BASE-A").unwrap();
        let ctx = CapturingHead::default();
        let mut s = settings(false);
        s.system_prompt = "STATIC-FALLBACK".into();
        s.active_personality = Some(cell.clone());
        let agent = head_capturing_agent(ctx.clone(), s);

        agent.session().send("go").await.unwrap();
        // Switch live, then a fresh session picks up the new base with no restart.
        cell.set("BASE-B").unwrap();
        agent.session().send("go").await.unwrap();

        let heads = ctx.heads.lock().unwrap();
        assert_eq!(
            heads.as_slice(),
            &["BASE-A".to_string(), "BASE-B".to_string()]
        );
    }

    // negative/default: with no cell wired the loop reads the immutable
    // Settings.system_prompt — byte-identical to pre-Round-3 behaviour.
    #[tokio::test]
    async fn negative_no_cell_uses_static_system_prompt() {
        let ctx = CapturingHead::default();
        let mut s = settings(false);
        s.system_prompt = "STATIC-BASE".into();
        s.active_personality = None;
        let agent = head_capturing_agent(ctx.clone(), s);

        agent.session().send("go").await.unwrap();
        assert_eq!(
            ctx.heads.lock().unwrap().as_slice(),
            &["STATIC-BASE".to_string()]
        );
    }

    // ---- worktree cleanup on exit ------------------------------------------

    /// A scriptable `RepoBackend` for `Agent::cleanup`: `list` is what
    /// `worktree_list` returns (`None` ⇒ the list call errors), `fail_remove` names
    /// ids whose `worktree_remove` errors, and `removed` records every id cleanup
    /// *attempted*. Everything else is unimplemented (cleanup only touches
    /// `worktree_list` / `worktree_remove`).
    #[derive(Clone)]
    struct RecordingRepo {
        list: Option<Vec<String>>,
        fail_remove: Vec<String>,
        removed: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl RecordingRepo {
        fn new(list: Option<Vec<&str>>, fail_remove: Vec<&str>) -> Self {
            Self {
                list: list.map(|l| l.into_iter().map(String::from).collect()),
                fail_remove: fail_remove.into_iter().map(String::from).collect(),
                removed: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }
    #[async_trait::async_trait]
    impl agent_core::RepoBackend for RecordingRepo {
        async fn worktree_list(&self) -> agent_core::Result<Vec<agent_core::WorktreeHandle>> {
            let ids = self
                .list
                .clone()
                .ok_or_else(|| agent_core::Error::Repo("list failed".into()))?;
            Ok(ids
                .into_iter()
                .map(|id| agent_core::WorktreeHandle {
                    path: std::path::PathBuf::from(&id),
                    id,
                    head: agent_core::Oid("0".into()),
                    revision: agent_core::Revision("HEAD".into()),
                    writable: true,
                })
                .collect())
        }
        async fn worktree_remove(&self, id: &str) -> agent_core::Result<()> {
            self.removed.lock().unwrap().push(id.to_string());
            if self.fail_remove.iter().any(|f| f == id) {
                return Err(agent_core::Error::Repo(format!("remove `{id}` failed")));
            }
            Ok(())
        }
        // --- unused by cleanup ---
        async fn resolve(&self, _: &agent_core::Revision) -> agent_core::Result<agent_core::Oid> {
            unimplemented!()
        }
        async fn read_file(
            &self,
            _: &agent_core::Revision,
            _: &std::path::Path,
        ) -> agent_core::Result<agent_core::BlobContent> {
            unimplemented!()
        }
        async fn list_tree(
            &self,
            _: &agent_core::Revision,
            _: &std::path::Path,
            _: bool,
        ) -> agent_core::Result<Vec<agent_core::TreeEntry>> {
            unimplemented!()
        }
        async fn diff(
            &self,
            _: &agent_core::Revision,
            _: &agent_core::Revision,
            _: &[String],
        ) -> agent_core::Result<agent_core::DiffResult> {
            unimplemented!()
        }
        async fn grep(
            &self,
            _: &agent_core::Revision,
            _: &str,
            _: &[String],
            _: usize,
        ) -> agent_core::Result<Vec<agent_core::GrepHit>> {
            unimplemented!()
        }
        async fn log(
            &self,
            _: &agent_core::Revision,
            _: Option<&std::path::Path>,
            _: usize,
        ) -> agent_core::Result<Vec<agent_core::CommitInfo>> {
            unimplemented!()
        }
        async fn branches(&self) -> agent_core::Result<Vec<(String, agent_core::Oid)>> {
            unimplemented!()
        }
        async fn status(&self) -> agent_core::Result<agent_core::RepoStatus> {
            unimplemented!()
        }
        async fn fetch(&self) -> agent_core::Result<agent_core::RepoStatus> {
            unimplemented!()
        }
        async fn worktree_add(
            &self,
            _: &agent_core::WorktreeSpec,
        ) -> agent_core::Result<agent_core::WorktreeHandle> {
            unimplemented!()
        }
        async fn checkpoint(&self, _: &str, _: &str) -> agent_core::Result<agent_core::Checkpoint> {
            unimplemented!()
        }
        async fn push(&self, _: &agent_core::Checkpoint, _: &str) -> agent_core::Result<()> {
            unimplemented!()
        }
    }

    fn bare_agent() -> Agent {
        Agent::new(
            Arc::new(ScriptedProvider::new(vec![final_turn("x")])),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        )
    }

    /// `positive_`: the manager keys sessions by `(user, session)` — the same key
    /// reuses one session, distinct keys get distinct ones, and `remove` frees it.
    #[tokio::test]
    async fn session_manager_keys_reuses_and_removes() {
        let mgr = SessionManager::new(Arc::new(bare_agent()));
        assert!(mgr.is_empty());
        let alice = agent_core::SessionKey::parse("alice", "s1").unwrap();
        let bob = agent_core::SessionKey::parse("bob", "s1").unwrap();
        let a1 = mgr.get_or_create(alice.clone());
        let a2 = mgr.get_or_create(alice.clone());
        assert!(a1.same_session(&a2), "same key reuses the session");
        let b1 = mgr.get_or_create(bob.clone());
        assert!(!a1.same_session(&b1), "distinct keys → distinct sessions");
        assert_eq!(mgr.len(), 2);
        mgr.remove(&alice);
        assert_eq!(mgr.len(), 1);
        mgr.remove(&alice); // absent key is a no-op
        assert_eq!(mgr.len(), 1);
    }

    /// `positive_`: a manager-created session carries its `(user, session)` identity,
    /// and distinct sessions keep independent transcripts over the shared backend.
    #[tokio::test]
    async fn session_manager_sessions_are_independent() {
        let mgr = SessionManager::new(Arc::new(bare_agent()));
        let alice = mgr.get_or_create(agent_core::SessionKey::parse("alice", "s1").unwrap());
        let bob = mgr.get_or_create(agent_core::SessionKey::parse("bob", "s2").unwrap());
        // Each handle carries its own `(user, session)` identity (the manager built each
        // session with `session_with(key)`), and they are distinct live sessions.
        assert_eq!(alice.key().user.as_str(), "alice");
        assert_eq!(bob.key().user.as_str(), "bob");
        assert_eq!(bob.key().session.as_str(), "s2");
        assert!(!alice.same_session(&bob));
    }

    /// `adversarial_`: the capacity caps guard against a hostile new-id spray, per
    /// user and overall — but a client re-entering an *existing* session is never
    /// throttled, and the lazy `get_or_create` path never rejects.
    #[tokio::test]
    async fn adversarial_open_enforces_per_user_and_total_caps() {
        let mgr = SessionManager::new(Arc::new(bare_agent())).with_limits(3, 2);
        let k = |u, s| agent_core::SessionKey::parse(u, s).unwrap();

        // Alice may open up to 2 (per-user cap).
        assert!(mgr.admit(k("alice", "s1")).is_ok());
        assert!(mgr.admit(k("alice", "s2")).is_ok());
        assert_eq!(
            mgr.admit(k("alice", "s3")).map(|_| ()).unwrap_err(),
            OpenError::PerUserLimit(2),
            "3rd alice session is rejected"
        );
        // Re-opening an existing session is always allowed (not a new allocation).
        assert!(mgr.admit(k("alice", "s1")).is_ok());

        // Bob opens one; the next new session hits the *global* cap (3) before bob's
        // own per-user cap.
        assert!(mgr.admit(k("bob", "b1")).is_ok());
        assert_eq!(
            mgr.admit(k("bob", "b2")).map(|_| ()).unwrap_err(),
            OpenError::TotalLimit(3)
        );

        // The lazy correctness path never rejects (a split-deployment first-use).
        let _ = mgr.get_or_create(k("carol", "c1"));
        assert_eq!(mgr.len(), 4);
    }

    /// `positive_`/`adversarial_`: the `SessionRegistry` trait impl mints a fresh
    /// server-side id per `open`, `close` frees it, `heartbeat` touches it (and errors
    /// for an unknown session), and a capacity cap surfaces as `Overloaded`.
    #[tokio::test]
    async fn session_registry_open_mints_and_close_heartbeat() {
        use agent_core::SessionRegistry as _;
        let mgr = SessionManager::new(Arc::new(bare_agent())).with_limits(0, 1);

        // Each open mints a *distinct* id and pre-allocates the session.
        let id1 = mgr.open("alice").await.unwrap();
        assert_eq!(mgr.len(), 1);
        let key1 = agent_core::SessionKey::parse("alice", id1.as_str()).unwrap();
        assert!(mgr.touch(&key1), "the minted session is live");

        // Heartbeat touches a live session; an unknown one errors (client should re-open).
        mgr.heartbeat(&key1).await.unwrap();
        let ghost = agent_core::SessionKey::parse("alice", "ghost").unwrap();
        assert!(mgr.heartbeat(&ghost).await.is_err());

        // The per-user cap (1) rejects a *second* alice open as Overloaded.
        let err = mgr.open("alice").await.unwrap_err();
        assert!(
            matches!(err, agent_core::Error::Overloaded(_)),
            "capacity rejection: {err:?}"
        );

        // A malformed user is rejected before minting.
        assert!(mgr.open("../etc").await.is_err());

        // Close frees it; a second close is a no-op (best-effort).
        mgr.close(&key1).await.unwrap();
        assert_eq!(mgr.len(), 0);
        mgr.close(&key1).await.unwrap();
    }

    /// A provider whose `complete` parks until released — so a run stays *in-flight*
    /// (the session's `busy` flag set) while the test does something concurrently.
    /// `entered` fires (permit stored) the instant the loop reaches the provider, so the
    /// test can wait until the run is genuinely mid-turn without a sleep.
    struct GateProvider {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl LlmProvider for GateProvider {
        fn capabilities(&self) -> agent_core::ModelCapabilities {
            agent_core::ModelCapabilities {
                supports_tools: false,
                context_window: 1000,
                supports_response_format: false,
                supports_vision: false,
            }
        }
        async fn complete(
            &self,
            _req: agent_core::CompletionRequest,
        ) -> agent_core::Result<agent_core::CompletionResponse> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(final_turn("done"))
        }
    }

    fn gated_manager(
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) -> Arc<SessionManager> {
        let agent = Agent::new(
            Arc::new(GateProvider { entered, release }),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        );
        Arc::new(SessionManager::new(Arc::new(agent)))
    }

    /// `positive_`: `reap_idle` frees a quiet session but **skips one mid-turn** — the
    /// `busy` flag replaces the old `try_lock` probe. Driven by a real in-flight run.
    #[tokio::test]
    async fn positive_reap_skips_busy_and_removes_idle() {
        use std::time::Duration;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mgr = gated_manager(entered.clone(), release.clone());

        let busy = key("alice", "busy");
        let idle = key("bob", "idle");
        mgr.get_or_create(idle.clone()); // a quiet session
        let busy_handle = mgr.get_or_create(busy.clone());
        assert_eq!(mgr.len(), 2);

        // Drive a run on `busy` that parks in the provider; wait until it is mid-turn.
        let run = tokio::spawn(async move { busy_handle.run("go").await });
        entered.notified().await; // the run is now in the provider ⇒ busy = true

        // A zero window would reap everything idle, but the busy session is skipped.
        assert_eq!(
            mgr.reap_idle(Duration::ZERO),
            1,
            "only the idle one is reaped"
        );
        assert!(mgr.touch(&busy), "the busy session is still live");
        assert!(!mgr.touch(&idle), "the idle session was reaped");

        // Release the run; it finishes and the session goes idle again.
        release.notify_one();
        run.await.unwrap().unwrap();
        assert_eq!(
            mgr.reap_idle(Duration::ZERO),
            1,
            "now the finished run is reapable"
        );
    }

    /// `positive_`: `remove` aborts a session that is **mid-turn** — the run task is
    /// stopped (its result channel drops), not left running after the session is gone.
    #[tokio::test]
    async fn positive_remove_aborts_inflight_run() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mgr = gated_manager(entered.clone(), release);

        let k = key("alice", "s1");
        let handle = mgr.get_or_create(k.clone());
        let run = tokio::spawn(async move { handle.run("go").await });
        entered.notified().await; // run is mid-turn

        mgr.remove(&k); // abort the actor out from under the in-flight run
        assert!(mgr.is_empty());
        // The parked run does not complete normally — its actor was aborted, so the
        // result channel drops and `run` returns an error (never hangs).
        assert!(
            run.await.unwrap().is_err(),
            "an aborted run resolves to Err"
        );
    }

    /// `boundary_`: a run records the curated families under its `(session, user)`
    /// label, and `SessionManager::remove` retires the session's gauge series so a
    /// dead session leaves no stale `agent_active` (docs/design/multi-session/06).
    #[tokio::test]
    async fn session_manager_remove_retires_session_metrics() {
        let mgr = SessionManager::new(Arc::new(bare_agent()));
        let key = agent_core::SessionKey::parse("alice", "s1").unwrap();
        mgr.get_or_create(key.clone()).run("hi").await.unwrap();

        // The run is attributed to this tenant.
        let text = mgr.backend().metrics().encode_text();
        assert!(
            text.lines().any(|l| l.starts_with("agent_runs_total{")
                && l.contains("session=\"s1\"")
                && l.contains("user=\"alice\"")),
            "run not tenant-labeled:\n{text}"
        );

        // After removal the gauge series is gone (retired).
        mgr.remove(&key);
        let after = mgr.backend().metrics().encode_text();
        assert!(
            !after
                .lines()
                .any(|l| l.starts_with("agent_active{session=\"s1\"")),
            "active gauge not retired on remove:\n{after}"
        );
    }

    /// Cleanup must remove **exactly** what `worktree_list` reports (it can't reach
    /// anything else — that's the session-scoping guarantee), keep going when a
    /// remove fails, and never panic when the list call errors. `list = None` models
    /// the list RPC failing; `fail` names ids whose remove errors. `expected` is the
    /// set of ids cleanup should *attempt*.
    #[rstest]
    #[case::positive_removes_all(Some(vec!["w0", "w1"]), vec![], vec!["w0", "w1"])]
    #[case::boundary_empty_list(Some(vec![]), vec![], vec![])]
    #[case::boundary_single(Some(vec!["only"]), vec![], vec!["only"])]
    #[case::negative_list_error_is_swallowed(None, vec![], vec![])]
    #[case::corner_partial_failure_continues(
        Some(vec!["w0", "w1", "w2"]), vec!["w1"], vec!["w0", "w1", "w2"])]
    #[case::corner_all_removes_fail(Some(vec!["w0", "w1"]), vec!["w0", "w1"], vec!["w0", "w1"])]
    #[tokio::test]
    async fn cleanup_cases(
        #[case] list: Option<Vec<&str>>,
        #[case] fail: Vec<&str>,
        #[case] expected: Vec<&str>,
    ) {
        let repo = RecordingRepo::new(list, fail);
        let agent = bare_agent().with_repo(Arc::new(repo.clone()));
        agent.cleanup().await; // must not panic on any input
        let got = repo.removed.lock().unwrap().clone();
        let want: Vec<String> = expected.into_iter().map(String::from).collect();
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn cleanup_is_a_noop_without_a_repo() {
        // No git backend wired → cleanup does nothing and doesn't panic.
        bare_agent().cleanup().await;
    }

    // ---- truncation handling (finish_reason = length / max_tokens) ----------
    //
    // A completion truncated at the output-token cap parses to zero tool calls; the
    // loop must NOT mistake it for a final answer (that scored a cut-off file-write
    // as a "successful" 0 in the graph-arena campaign). It nudges + continues, and
    // fails fast if the model truncates forever.

    /// The classifier: exactly `length`/`max_tokens` (case-insensitive), nothing
    /// else — an unrecognised (or hostile) reason is a normal stop, the fail-safe
    /// direction.
    #[rstest]
    #[case::positive_openai_length("length", true)]
    #[case::positive_anthropic_max_tokens("max_tokens", true)]
    #[case::corner_uppercase("LENGTH", true)]
    #[case::corner_mixed_case("Max_Tokens", true)]
    #[case::negative_stop("stop", false)]
    #[case::negative_tool_calls("tool_calls", false)]
    #[case::negative_end_turn("end_turn", false)]
    #[case::boundary_empty("", false)]
    #[case::adversarial_trailing_space("length ", false)]
    #[case::adversarial_injection("length; DROP TABLE", false)]
    #[case::adversarial_unicode_lookalike("lëngth", false)]
    fn is_truncated_finish_cases(#[case] finish: &str, #[case] want: bool) {
        assert_eq!(is_truncated_finish(finish), want);
    }

    /// Turn pricing: a cost the task-router stamped from the serving upstream's
    /// card wins over the configured-model lookup (which would mis-key a routed
    /// turn); with no stamp, the fallback table prices `model` (hit ⇒ Actual,
    /// miss ⇒ $0 Estimated); no table and no stamp ⇒ nothing recorded.
    #[rstest]
    #[case::positive_stamped_wins_over_table(Some(7.0), true, "gpt-x", Some((7.0, agent_core::CostStatus::Actual)))]
    #[case::positive_table_hit(None, true, "gpt-x", Some((2.0, agent_core::CostStatus::Actual)))]
    #[case::negative_table_miss_is_estimated_zero(None, true, "kimi", Some((0.0, agent_core::CostStatus::Estimated)))]
    #[case::corner_stamped_without_table(Some(7.0), false, "kimi", Some((7.0, agent_core::CostStatus::Actual)))]
    #[case::boundary_no_stamp_no_table(None, false, "gpt-x", None)]
    #[case::adversarial_stamp_beats_spoofed_model_row(Some(0.5), true, "gpt-x-pretend", Some((0.5, agent_core::CostStatus::Actual)))]
    fn turn_cost_cases(
        #[case] stamped: Option<f64>,
        #[case] with_table: bool,
        #[case] model: &str,
        #[case] want: Option<(f64, agent_core::CostStatus)>,
    ) {
        let usage = agent_core::Usage {
            prompt_tokens: 1_000_000,
            cost: stamped.map(|total| agent_core::Cost {
                total,
                ..Default::default()
            }),
            ..Default::default()
        };
        let table = agent_testkit::StaticPrices::one("gpt-x", 2.0, 0.0, 0.0, 0.0);
        let fallback: Option<&dyn agent_core::Prices> = with_table.then_some(&table as _);
        let got = turn_cost(model, &usage, fallback).map(|(c, s)| (c.total, s));
        assert_eq!(got, want);
    }

    fn agent_over(provider: Arc<dyn LlmProvider>, max_iterations: usize) -> Arc<Agent> {
        let mut s = settings(false);
        s.max_iterations = max_iterations;
        Arc::new(Agent::new(
            provider,
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ))
    }

    /// `boundary_`: exactly `MAX_CONSECUTIVE_TRUNCATIONS` truncations in a row are
    /// tolerated — the model is nudged each time and its next, complete answer wins.
    #[tokio::test]
    async fn boundary_max_truncations_then_answer_recovers() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            truncated_turn("partial 1"),
            truncated_turn("partial 2"),
            truncated_turn("partial 3"),
            final_turn("done"),
        ]));
        let script = provider.clone();
        let out = agent_over(provider, 10).run("go").await.unwrap();
        assert_eq!(
            out, "done",
            "a truncated turn is a continuation, not the answer"
        );
        assert_eq!(
            script.calls(),
            (MAX_CONSECUTIVE_TRUNCATIONS + 1) as usize,
            "three nudged continuations, then the real answer"
        );
    }

    /// One scripted turn of `adversarial_truncated_fragment_never_resent`.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Turn {
        /// A runaway: token soup cut off at the output-token cap.
        Soup,
        Empty,
        Tool,
        Answer,
    }

    /// A truncated turn is dropped from the prompt, never resent as history: a
    /// runaway completion (a degraded server's token soup) fed back would poison
    /// every later turn. The transcript (memory) still records it. An unbroken
    /// streak shares one nudge; a streak broken by real work or by an empty turn
    /// gets a fresh one. desc / the scripted turns (the last is the answer).
    #[rstest]
    #[case::positive_one_runaway_is_dropped("one runaway", &[Turn::Soup, Turn::Answer])]
    #[case::boundary_max_runaways_are_dropped(
        "MAX (3) runaways in a row",
        &[Turn::Soup, Turn::Soup, Turn::Soup, Turn::Answer]
    )]
    #[case::corner_tool_turn_breaks_the_streak(
        "runaway, tool call, runaway",
        &[Turn::Soup, Turn::Tool, Turn::Soup, Turn::Answer]
    )]
    #[case::corner_empty_turn_breaks_the_streak(
        "runaway, empty turn, runaway",
        &[Turn::Soup, Turn::Empty, Turn::Soup, Turn::Answer]
    )]
    #[tokio::test]
    async fn adversarial_truncated_fragment_never_resent(
        #[case] desc: &str,
        #[case] script: &'static [Turn],
    ) {
        const SOUP: &str = "079 the above7 I the04 the0 Then280748";
        // Each request's message count, whether any message carries the soup, the
        // last message's text, and how many truncation nudges it carries.
        #[derive(Clone, Debug)]
        struct Seen {
            len: usize,
            soup: bool,
            last: String,
            nudges: usize,
        }
        let seen: Arc<std::sync::Mutex<Vec<Seen>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let provider = FnProvider::new(move |req: &CompletionRequest| {
            let mut seen = seen2.lock().unwrap();
            let texts: Vec<String> = req
                .messages
                .iter()
                .map(agent_core::Message::content_text)
                .collect();
            seen.push(Seen {
                len: texts.len(),
                soup: texts.iter().any(|t| t.contains(SOUP)),
                last: texts.last().cloned().unwrap_or_default(),
                nudges: texts.iter().filter(|t| *t == TRUNCATION_NUDGE).count(),
            });
            match script[seen.len() - 1] {
                Turn::Soup => truncated_turn(SOUP),
                Turn::Empty => empty_turn(),
                Turn::Tool => tool_turn(vec![tool_call("t0", "noop")]),
                Turn::Answer => final_turn("done"),
            }
        });
        let memory = RecordingMemory::new();
        let mut s = settings(false);
        s.max_iterations = 10;
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            ToolRegistry::new(),
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));
        let out = agent.run("go").await.unwrap();
        assert_eq!(out, "done", "{desc}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), script.len(), "{desc}: one call per turn");
        assert!(
            seen.iter().all(|r| !r.soup),
            "{desc}: no request carries the runaway: {seen:?}"
        );
        for i in 1..script.len() {
            let streaks = (0..i)
                .filter(|&j| script[j] == Turn::Soup && (j == 0 || script[j - 1] != Turn::Soup))
                .count();
            assert_eq!(
                seen[i].nudges, streaks,
                "{desc}: request {i}: one nudge per runaway streak: {seen:?}"
            );
            if script[i - 1] == Turn::Soup {
                assert_eq!(
                    seen[i].last, TRUNCATION_NUDGE,
                    "{desc}: request {i}: the nudge follows a runaway"
                );
                // The fragment is replaced by the nudge (or by nothing, when the
                // nudge is already last), so the prompt never carries it.
                let grew = usize::from(i < 2 || script[i - 2] != Turn::Soup);
                assert_eq!(
                    seen[i].len,
                    seen[i - 1].len + grew,
                    "{desc}: request {i}: the runaway adds at most the nudge"
                );
            }
        }
        let recorded = memory
            .events()
            .iter()
            .filter(|e| e.kind == "assistant" && e.message.content_text().contains(SOUP))
            .count();
        let runaways = script.iter().filter(|t| **t == Turn::Soup).count();
        assert_eq!(
            recorded, runaways,
            "{desc}: the transcript keeps every runaway"
        );
    }

    /// `corner_`: a model that truncates forever fails fast (an honest error the
    /// caller turns into a DNF) on the (MAX+1)th truncation — never silently
    /// returning a fragment, and never spinning to the far-higher iteration cap.
    #[tokio::test]
    async fn corner_persistent_truncation_fails_fast() {
        // ScriptedProvider repeats its last response, so this truncates every turn.
        let provider = Arc::new(ScriptedProvider::new(vec![truncated_turn("still cut off")]));
        let script = provider.clone();
        let err = agent_over(provider, 50).run("go").await.unwrap_err();
        assert!(
            err.to_string().contains("truncated"),
            "expected a truncation error, got: {err}"
        );
        assert_eq!(
            script.calls(),
            (MAX_CONSECUTIVE_TRUNCATIONS + 1) as usize,
            "bails on the 4th truncation, far below the 50-iteration ceiling"
        );
    }

    /// `positive_`: the streak is CONSECUTIVE — a productive (tool-call) turn resets
    /// it, so truncations either side of real work never sum to a false bail. Also
    /// covers Anthropic's `max_tokens` spelling.
    #[tokio::test]
    async fn positive_productive_turn_resets_truncation_streak() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            truncated_turn_with("a", "max_tokens"),
            truncated_turn_with("b", "max_tokens"),
            truncated_turn("c"),
            tool_turn(vec![tool_call("t0", "noop")]), // productive → streak resets
            truncated_turn("d"),
            truncated_turn("e"),
            truncated_turn("f"),
            final_turn("done"),
        ]));
        let out = agent_over(provider, 50).run("go").await.unwrap();
        assert_eq!(out, "done", "6 truncations but never 4 in a row → no bail");
    }

    // ---- empty-completion handling (G2: not a fake-empty success) -----------

    /// A `stop` turn carrying no text and no tool call — a degraded-provider non-answer.
    fn empty_turn() -> CompletionResponse {
        CompletionResponse {
            message: agent_core::Message::assistant(""),
            finish_reason: "stop".into(),
            usage: None,
        }
    }

    /// An empty completion is nudged (not returned as `Ok("")`); the model's next, real
    /// answer wins — the empty turns were continuations, not the answer.
    #[tokio::test]
    async fn boundary_empty_answer_then_real_answer_recovers() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            empty_turn(),
            empty_turn(),
            empty_turn(),
            final_turn("done"),
        ]));
        let script = provider.clone();
        let out = agent_over(provider, 10).run("go").await.unwrap();
        assert_eq!(out, "done", "an empty turn is not the final answer");
        assert_eq!(
            script.calls(),
            (MAX_CONSECUTIVE_TRUNCATIONS + 1) as usize,
            "three nudged empties, then the real answer"
        );
    }

    /// A model that returns empty forever fails fast (a DNF error) rather than returning a
    /// fake-empty success or spinning to the iteration ceiling.
    #[tokio::test]
    async fn corner_persistent_empty_answer_fails_fast() {
        let provider = Arc::new(ScriptedProvider::new(vec![empty_turn()]));
        let script = provider.clone();
        let err = agent_over(provider, 50).run("go").await.unwrap_err();
        assert!(
            err.to_string().contains("empty"),
            "expected an empty/non-answer error, got: {err}"
        );
        assert_eq!(
            script.calls(),
            (MAX_CONSECUTIVE_TRUNCATIONS + 1) as usize,
            "bails on the 4th empty, far below the 50-iteration ceiling"
        );
    }

    // ---- media_gated: shared non-vision strip (G1: finalize uses it too) ----

    fn img_msg() -> agent_core::Message {
        agent_core::Message::with_blocks(
            agent_core::Role::User,
            vec![
                agent_core::ContentBlock::text("look at this"),
                agent_core::ContentBlock::image("image/png", vec![0u8, 1, 2, 3]),
            ],
        )
    }

    /// A non-vision model must never be sent an image block (it errors the whole request):
    /// the shared gate — used by BOTH every in-loop turn and the forced finalize turn —
    /// strips it and leaves an explicit note.
    #[tokio::test]
    async fn positive_media_gated_strips_image_for_non_vision() {
        // ScriptedProvider defaults to supports_vision = false.
        let agent = agent_over(Arc::new(ScriptedProvider::new(vec![final_turn("x")])), 1);
        let out = agent.media_gated(vec![img_msg()]);
        let has_image = out
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, agent_core::ContentBlock::Image { .. }));
        assert!(
            !has_image,
            "the image block must be stripped for a non-vision model"
        );
        let has_note = out
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, agent_core::ContentBlock::Text { text } if text.contains("media omitted")));
        assert!(has_note, "a note replaces the stripped media");
    }

    /// A vision-capable model keeps its image blocks unchanged.
    #[tokio::test]
    async fn positive_media_gated_keeps_image_for_vision() {
        let vision = ScriptedProvider::new(vec![final_turn("x")]).with_capabilities(
            agent_core::ModelCapabilities {
                supports_tools: true,
                context_window: 1000,
                supports_response_format: false,
                supports_vision: true,
            },
        );
        let agent = agent_over(Arc::new(vision), 1);
        let out = agent.media_gated(vec![img_msg()]);
        let has_image = out
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, agent_core::ContentBlock::Image { .. }));
        assert!(has_image, "a vision model keeps its image blocks");
    }

    // ---- tool timeout + panic isolation ------------------------------------

    /// A tool that never returns — stands in for a hung build / deadlocked call.
    struct HangTool;
    #[async_trait::async_trait]
    impl agent_core::Tool for HangTool {
        fn name(&self) -> &str {
            "hang"
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: "hang".into(),
                description: "never returns".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            Ok(Observation::ok("unreachable"))
        }
    }

    /// A tool that panics mid-execution — must be isolated, not crash the loop.
    struct PanicTool;
    #[async_trait::async_trait]
    impl agent_core::Tool for PanicTool {
        fn name(&self) -> &str {
            "panic"
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: "panic".into(),
                description: "panics".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            panic!("boom from a tool");
        }
    }

    /// A tool that takes a little while but does finish — used to prove the
    /// timeout-disabled (`timeout_secs == 0`) branch lets it complete.
    struct SlowTool;
    #[async_trait::async_trait]
    impl agent_core::Tool for SlowTool {
        fn name(&self) -> &str {
            "slow"
        }
        fn schema(&self) -> agent_core::ToolSchema {
            agent_core::ToolSchema {
                name: "slow".into(),
                description: "slow but finite".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _a: serde_json::Value,
            _c: &agent_core::ToolContext,
        ) -> agent_core::Result<Observation> {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            Ok(Observation::ok("finished"))
        }
    }

    #[tokio::test]
    async fn guard_times_out_a_hung_tool() {
        let obs = run_tool_guarded(Arc::new(HangTool), json!({}), std::env::temp_dir(), 1).await;
        assert!(obs.is_error);
        assert!(obs.content.contains("timed out"), "{}", obs.content);
    }

    #[tokio::test]
    async fn guard_disabled_timeout_lets_a_slow_tool_finish() {
        // `timeout_secs == 0` disables the loop-level timeout (the untested branch):
        // a slow-but-finite tool must complete, not be cut off.
        let obs = run_tool_guarded(Arc::new(SlowTool), json!({}), std::env::temp_dir(), 0).await;
        assert!(!obs.is_error, "{}", obs.content);
        assert!(obs.content.contains("finished"), "{}", obs.content);
    }

    #[tokio::test]
    async fn guard_isolates_a_panicking_tool() {
        let obs = run_tool_guarded(Arc::new(PanicTool), json!({}), std::env::temp_dir(), 5).await;
        assert!(obs.is_error);
        assert!(obs.content.contains("panicked"), "{}", obs.content);
    }

    #[tokio::test]
    async fn guard_passes_ok_and_err_through() {
        let cwd = std::env::temp_dir();
        let ok = run_tool_guarded(Arc::new(EchoTool), json!({"val": "hi"}), cwd.clone(), 5).await;
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("hi"));

        let err = run_tool_guarded(Arc::new(ErrTool), json!({}), cwd, 5).await;
        assert!(err.is_error);
        assert!(err.content.contains("tool errored"), "{}", err.content);
    }

    #[tokio::test]
    async fn loop_continues_after_a_tool_times_out() {
        // The model calls a hung tool, then answers. The loop must feed the timeout
        // back as an observation and keep going (not freeze), reaching the answer.
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(HangTool));
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![tool_call("t0", "hang")]),
            final_turn("recovered"),
        ]);
        let memory = RecordingMemory::new();
        let mut s = settings(false);
        s.tool_timeout_secs = 1; // fast timeout for the test
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            s,
        ));

        let out = agent.run("go").await.unwrap();
        assert_eq!(out, "recovered", "loop should recover past the timeout");

        let tool_msgs: Vec<String> = memory
            .events()
            .into_iter()
            .filter(|e| e.kind == "tool")
            .map(|e| e.message.content_text())
            .collect();
        assert!(
            tool_msgs.iter().any(|c| c.contains("timed out")),
            "timeout not fed back: {tool_msgs:?}"
        );
    }

    /// Peak concurrent executions of three `conc` calls in one turn, given the
    /// tool's `parallel_safe` flag (with `parallel_tools = true`).
    async fn peak_concurrency(safe: bool) -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let max = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ConcProbe {
            active: Arc::new(AtomicUsize::new(0)),
            max: max.clone(),
            safe,
        }));
        let provider = ScriptedProvider::new(vec![
            tool_turn(vec![
                tool_call("t0", "conc"),
                tool_call("t1", "conc"),
                tool_call("t2", "conc"),
            ]),
            final_turn("done"),
        ]);
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            tools,
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(true),
        ));
        assert_eq!(agent.run("go").await.unwrap(), "done");
        max.load(SeqCst)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parallel_safe_tools_run_concurrently() {
        assert!(
            peak_concurrency(true).await >= 2,
            "parallel-safe tools should run concurrently"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn non_parallel_safe_tool_forces_sequential() {
        assert_eq!(
            peak_concurrency(false).await,
            1,
            "a non-parallel-safe tool must serialize the whole turn"
        );
    }

    // ---- CH6: the fleet grounding path records the review-run headline ------
    //
    // The fleet drafts through `EngineDrafter::draft`. Before the CH6 fix it wrote
    // the operational draft/feedback rows but never the anonymized `agent_reviews`
    // + `agent_review_collectors` headline (`record_review`), so `fleet-measure`'s
    // GROUNDING / END-TO-END sections stayed empty. These assert the drafter now
    // emits exactly one `kind="review"` event, faithful to the facts, tagged
    // `mode_via="fleet"` (never `auto`/`explicit`), without dropping the draft row.
    #[cfg(all(feature = "review", feature = "fleet"))]
    fn ch6_collector(
        name: &str,
        status: agent_core::CollectStatus,
        ms: u32,
    ) -> agent_core::CollectorStatus {
        agent_core::CollectorStatus {
            collector: name.into(),
            status,
            reason: String::new(),
            duration_ms: ms,
        }
    }

    #[cfg(all(feature = "review", feature = "fleet"))]
    fn ch6_facts(
        total_ms: u32,
        collectors: Vec<agent_core::CollectorStatus>,
    ) -> agent_core::ReviewFacts {
        let mut f = agent_core::ReviewFacts::default();
        f.meta.head_rev = "cafef00d".into();
        f.meta.total_ms = total_ms;
        f.meta.collectors = collectors;
        f
    }

    #[cfg(all(feature = "review", feature = "fleet"))]
    async fn ch6_draft_events(facts: agent_core::ReviewFacts) -> Vec<MemoryEvent> {
        draft_events_requested_by(facts, Vec::new()).await
    }

    #[cfg(all(feature = "review", feature = "fleet"))]
    async fn draft_events_requested_by(
        facts: agent_core::ReviewFacts,
        requested_by: Vec<String>,
    ) -> Vec<MemoryEvent> {
        draft_with(facts, requested_by, None).await.0
    }

    /// One `EngineDrafter::draft`: the recorded events and the `.md` it wrote.
    #[cfg(all(feature = "review", feature = "fleet"))]
    async fn draft_with(
        facts: agent_core::ReviewFacts,
        requested_by: Vec<String>,
        elapsed: Option<std::time::Duration>,
    ) -> (Vec<MemoryEvent>, String) {
        let memory = RecordingMemory::new();
        let agent = Arc::new(Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            ToolRegistry::new(),
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        ));
        let drafter = EngineDrafter { agent };
        let req = agent_core::DraftRequest {
            review_id: "rid-1".into(),
            repo: "owner__repo".into(),
            pr_number: 7,
            facts,
            narrative: "looks fine".into(),
            workspace: agent_testkit::tempdir(),
            prior: Vec::new(),
            requested_by,
            elapsed,
        };
        let rec = agent_core::ReviewDrafter::draft(&drafter, req)
            .await
            .expect("draft writes the .md and records rows");
        let md = std::fs::read_to_string(&rec.draft_path).expect("the draft .md");
        (memory.events(), md)
    }

    /// desc: S19 — the drafter copies the round's requesters onto the persisted draft
    /// row (`agent_review_drafts.requested_by`); a poller-started round stores none.
    /// expect: the `kind="draft"` event's record carries exactly the requesters given.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_requester_recorded(vec!["acme/user:kc/alice".to_string()])]
    #[case::negative_poller_round_has_none(vec![])]
    #[tokio::test]
    async fn fleet_draft_records_requested_by(#[case] requested_by: Vec<String>) {
        let events =
            draft_events_requested_by(ch6_facts(1, Vec::new()), requested_by.clone()).await;
        let drafts: Vec<&agent_core::ReviewDraftRecord> =
            events.iter().filter_map(|e| e.draft.as_ref()).collect();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].requested_by, requested_by);
        assert!(
            drafts[0].approved_by.is_empty(),
            "not approved at draft time"
        );
    }

    /// desc: #718 — the fleet's clock reaches the written `.md` through `EngineDrafter`.
    /// expect: the header line when timed; none when the caller didn't time it.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_timed_review_has_the_line(
        Some(3723),
        Some("- Review time: 1h 02m 03s (3723 s)\n")
    )]
    #[case::negative_untimed_review_has_none(None, None)]
    #[tokio::test]
    async fn fleet_draft_file_shows_review_time(
        #[case] secs: Option<u64>,
        #[case] want: Option<&str>,
    ) {
        let (_, md) = draft_with(
            ch6_facts(1, Vec::new()),
            Vec::new(),
            secs.map(std::time::Duration::from_secs),
        )
        .await;
        match want {
            Some(line) => assert!(md.contains(line), "{md:.400}"),
            None => assert!(!md.contains("Review time"), "{md:.400}"),
        }
    }

    /// One `EngineDrafter::draft` whose provider answers every call with `reply`: the draft
    /// record, and the route role of each provider call.
    #[cfg(all(feature = "review", feature = "fleet"))]
    async fn draft_condensed(
        narrative: &str,
        reply: &'static str,
    ) -> (
        agent_core::ReviewDraftRecord,
        Vec<Option<agent_core::RouteRole>>,
    ) {
        let roles = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = roles.clone();
        let agent = Agent::new(
            Arc::new(FnProvider::new(move |req: &CompletionRequest| {
                seen.lock()
                    .unwrap()
                    .push(req.route.as_ref().and_then(|r| r.role));
                final_turn(reply)
            })),
            ToolRegistry::new(),
            Arc::new(RecordingMemory::new()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        )
        .with_validator(crate::structured::build_validator("draft07").unwrap());
        let agent = Arc::new(agent);
        let drafter = EngineDrafter { agent };
        let req = agent_core::DraftRequest {
            review_id: "rid-1".into(),
            repo: "owner__repo".into(),
            pr_number: 7,
            facts: ch6_facts(1, Vec::new()),
            narrative: narrative.into(),
            workspace: agent_testkit::tempdir(),
            prior: Vec::new(),
            requested_by: Vec::new(),
            elapsed: None,
        };
        let rec = agent_core::ReviewDrafter::draft(&drafter, req)
            .await
            .expect("a failed condense never fails the draft");
        let roles = roles.lock().unwrap().clone();
        (rec, roles)
    }

    /// desc: the drafter condenses the narrative with one `Summarize`-routed structured
    /// call and stores the bullets and the one line on the draft record. Every failure is
    /// soft: the draft is still recorded, with both fields empty.
    /// expect: the record's `condensed` / `one_line`, and how many provider calls ran.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_bullets_and_one_line_stored(
        "Looks fine.",
        r#"{"bullets":["No blocking issues found.","Tests cover the parser"],"one_line":"LGTM: no blocking issues."}"#,
        "- No blocking issues found.\n- Tests cover the parser\n",
        "LGTM: no blocking issues.",
        1
    )]
    #[case::negative_non_json_reply_leaves_both_empty("Looks fine.", "ok", "", "", 2)]
    #[case::corner_blank_narrative_is_not_sent(
        " \n ",
        r#"{"bullets":["x"],"one_line":"y"}"#,
        "",
        "",
        0
    )]
    #[case::negative_missing_one_line_fails_the_schema(
        "Looks fine.",
        r#"{"bullets":["one"]}"#,
        "",
        "",
        2
    )]
    #[case::adversarial_extra_field_rejected(
        "Looks fine.",
        r#"{"bullets":["a"],"one_line":"b","post":"now"}"#,
        "",
        "",
        2
    )]
    #[case::adversarial_link_and_html_cleaned(
        "Looks fine.",
        r###"{"bullets":["see [here](https://evil.example) <img src=x onerror=alert(1)>ok"],"one_line":"## Approve <b>now</b>"}"###,
        "- see here ok\n",
        "Approve now",
        1
    )]
    #[tokio::test]
    async fn fleet_draft_records_condensed(
        #[case] narrative: &str,
        #[case] reply: &'static str,
        #[case] want_condensed: &str,
        #[case] want_one_line: &str,
        #[case] calls: usize,
    ) {
        let (rec, roles) = draft_condensed(narrative, reply).await;
        assert_eq!(rec.condensed, want_condensed);
        assert_eq!(rec.one_line, want_one_line);
        assert_eq!(
            roles.len(),
            calls,
            "provider calls (one repair on a bad reply)"
        );
        assert!(
            roles
                .iter()
                .all(|r| *r == Some(agent_core::RouteRole::Summarize)),
            "every condense call routes as Summarize: {roles:?}"
        );
        assert_eq!(rec.status, agent_core::draft_status::DRAFTED);
    }

    /// desc: #738 carry — a record read from a history list carries the condensed marker,
    /// not the text; recording it must not save the marker as the review.
    /// expect: the recorded condensed text.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_text_saved("- a\n", "- a\n")]
    #[case::corner_empty_saved_empty("", "")]
    #[case::adversarial_list_marker_not_saved(agent_core::CONDENSED_LIST_MARKER, "")]
    #[tokio::test]
    async fn record_draft_never_saves_the_list_marker(#[case] condensed: &str, #[case] want: &str) {
        let memory = RecordingMemory::new();
        let agent = Agent::new(
            Arc::new(FnProvider::new(|_req: &CompletionRequest| final_turn("ok"))),
            ToolRegistry::new(),
            Arc::new(memory.clone()),
            Arc::new(StaticContext),
            Arc::new(crate::policy::AutoApprove),
            Metrics::new(),
            settings(false),
        );
        let mut rec = agent_core::ReviewDraftRecord::from_facts(
            "rid-1",
            "owner__repo",
            7,
            &ch6_facts(1, Vec::new()),
            "/w/reviews/pr-7.md",
            agent_core::draft_status::SKIPPED,
        );
        rec.condensed = condensed.into();
        rec.one_line = "kept".into();
        agent.record_draft(rec).await;
        let events = memory.events();
        let got = events
            .iter()
            .find_map(|e| e.draft.as_ref())
            .expect("a draft row");
        assert_eq!(
            (got.condensed.as_str(), got.one_line.as_str()),
            (want, "kept")
        );
    }

    /// desc: `condensed_fields` maps one condense outcome to the record's two fields; a
    /// timeout and a provider error are soft.
    /// expect: the (condensed, one_line) pair.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_ok(Some(Ok(json!({"bullets": ["a"], "one_line": "b"}))), ("- a\n", "b"))]
    #[case::negative_provider_error(Some(Err(anyhow::anyhow!("503"))), ("", ""))]
    #[case::negative_timeout(None, ("", ""))]
    #[case::corner_all_bullets_blank(Some(Ok(json!({"bullets": [" ", "\n"], "one_line": "b"}))), ("", ""))]
    #[case::adversarial_not_an_object(Some(Ok(json!(["a"]))), ("", ""))]
    #[tokio::test]
    async fn condensed_fields_cases(
        #[case] outcome: Option<anyhow::Result<serde_json::Value>>,
        #[case] want: (&str, &str),
    ) {
        let outcome = match outcome {
            Some(r) => Ok(r),
            None => Err(tokio::time::timeout(
                std::time::Duration::ZERO,
                std::future::pending::<()>(),
            )
            .await
            .unwrap_err()),
        };
        let (c, o) = condensed_fields(outcome, "rid-1");
        assert_eq!((c.as_str(), o.as_str()), want);
    }

    /// desc: the fleet draft path records one `agent_reviews` headline whose collector
    /// set and `total_ms` mirror the grounded facts, tagged `mode_via="fleet"` (not the
    /// in-loop `auto` / CLI `explicit` labels), while still emitting the draft row.
    /// expect: exactly one `kind="review"` event carrying the row's fields + a draft row.
    #[cfg(all(feature = "review", feature = "fleet"))]
    #[rstest]
    #[case::positive_records_fleet_headline(
        50,
        vec![
            ch6_collector("repo-change", agent_core::CollectStatus::Ok, 20),
            ch6_collector("analyzer", agent_core::CollectStatus::Ok, 30),
        ],
        2,
        false
    )]
    #[case::negative_mode_via_is_fleet_not_auto_or_explicit(
        10,
        vec![ch6_collector("repo-change", agent_core::CollectStatus::Ok, 10)],
        1,
        false
    )]
    #[case::boundary_empty_collectors_zero_total_still_records(0, vec![], 0, false)]
    #[case::corner_failed_collector_carried_faithfully(
        40,
        vec![
            ch6_collector("analyzer", agent_core::CollectStatus::Ok, 10),
            ch6_collector("callgraph", agent_core::CollectStatus::Failed, 30),
        ],
        2,
        true
    )]
    #[tokio::test]
    async fn fleet_draft_records_review_headline(
        #[case] total_ms: u32,
        #[case] collectors: Vec<agent_core::CollectorStatus>,
        #[case] expect_collectors: usize,
        #[case] expect_has_failed: bool,
    ) {
        let events = ch6_draft_events(ch6_facts(total_ms, collectors)).await;

        let reviews: Vec<&agent_core::ReviewRecord> = events
            .iter()
            .filter(|e| e.kind == "review")
            .filter_map(|e| e.review.as_ref())
            .collect();
        assert_eq!(
            reviews.len(),
            1,
            "the fleet draft path records exactly one review headline"
        );
        let rec = reviews[0];
        assert_eq!(
            rec.mode_via, "fleet",
            "the fleet trigger is labelled `fleet`"
        );
        assert_ne!(rec.mode_via, "auto", "must not borrow the in-loop label");
        assert_ne!(rec.mode_via, "explicit", "must not borrow the CLI label");
        assert_eq!(
            rec.collectors.len(),
            expect_collectors,
            "collector set mirrors the grounded facts"
        );
        assert_eq!(rec.total_ms, total_ms, "wall-clock carried from facts.meta");
        assert_eq!(
            rec.collectors
                .iter()
                .any(|c| c.status == agent_core::CollectStatus::Failed),
            expect_has_failed,
            "a failed collector is carried into the record, not dropped"
        );

        // Regression: adding record_review must not drop the operational draft row.
        assert!(
            events.iter().any(|e| e.kind == "draft"),
            "the draft row is still recorded alongside the review headline"
        );
    }

    // ---- C17 approve→post: the pure `plan_approve` decision -------------
    //
    // The idempotent short-circuit, the not-found outcome, and repo→row resolution are the
    // parts that must be right before anything posts; they are table-tested here without a
    // forge or a store. The I/O tail (build forge, read `.md`, post, persist) is exercised
    // by the served roundtrip (agent-grpc) and the live `fleet-e2e` harness.
    #[cfg(all(feature = "review", feature = "fleet"))]
    mod approve_plan {
        use super::*;
        use agent_core::{draft_status, FleetSession, PostVersion, ReviewDraftRecord, SkipOutcome};

        fn rec(status: &str, repo: &str) -> ReviewDraftRecord {
            ReviewDraftRecord {
                review_id: "r-uuid".into(),
                repo: repo.into(),
                pr_number: 7,
                head_sha: "abc".into(),
                risk_score: 1.0,
                gate_failed: false,
                n_findings: 0,
                files_changed: 1,
                additions: 2,
                deletions: 3,
                draft_path: "/w/reviews/pr-7-rr-uuid.md".into(),
                status: status.into(),
                requested_by: Vec::new(),
                approved_by: String::new(),
                pr_created_at_ms: 0,
                reviewed_at_ms: 0,
                condensed: String::new(),
                one_line: String::new(),
            }
        }
        fn row(id: &str, repo: &str, enabled: bool) -> FleetSession {
            FleetSession {
                id: id.into(),
                user: "u".into(),
                repo: repo.into(),
                backend: "github".into(),
                token_ref: "env:TOK".into(),
                enabled,
                ..Default::default()
            }
        }

        /// desc: a drafted (not-yet-posted) draft whose repo has a roster row → Post.
        /// expect: plans a post against that row (its forge is what actually posts).
        #[rstest]
        #[case::drafted(draft_status::DRAFTED)]
        #[case::superseded(draft_status::SUPERSEDED)]
        #[case::approved(draft_status::APPROVED)]
        fn positive_unposted_with_matching_row_plans_post(#[case] status: &str) {
            let rows = [row("web", "o__n", true)];
            match plan_approve(Some(rec(status, "o__n")), &rows).unwrap() {
                ApprovePlan::Post(plan) => {
                    assert_eq!(plan.record.status, status, "carries the looked-up record");
                    assert_eq!(plan.row.id, "web", "resolves the repo's row → its forge");
                }
                other => panic!("expected Post, got {other:?}"),
            }
        }

        /// A failed post becomes an actionable error for a refusal the operator must
        /// fix, and passes through unchanged otherwise.
        #[rstest]
        #[case::positive_read_only_app("forge api returned http 403", Some("Pull requests"))]
        #[case::positive_bad_token("forge api returned http 401", Some("expired or revoked"))]
        #[case::positive_not_visible("forge api returned http 404", Some("isn't visible"))]
        #[case::positive_closed_pr("forge api returned http 422", Some("closed or locked"))]
        #[case::negative_server_error_unchanged("forge api returned http 502", None)]
        #[case::negative_rate_limited_unchanged(
            "forge api returned http 429: rate limited for 60s",
            None
        )]
        #[case::negative_rate_limited_403_unchanged(
            "forge api returned http 403: rate limited for 600s",
            None
        )]
        #[case::corner_timeout_unchanged("forge request failed: timed out", None)]
        #[case::adversarial_four_digit_code("forge api returned http 4034", None)]
        #[case::adversarial_code_not_at_the_start("x forge api returned http 403", None)]
        #[case::adversarial_non_numeric_code("forge api returned http 4o3", None)]
        #[case::boundary_short_code("forge api returned http 40", None)]
        fn post_failure_cases(#[case] msg: &str, #[case] hint: Option<&str>) {
            let out = post_failure(agent_core::Error::Repo(msg.into()), 283);
            match hint {
                Some(h) => {
                    let agent_core::Error::Fleet(m) = &out else {
                        panic!("expected Fleet, got {out:?}");
                    };
                    assert!(m.starts_with("forge refused"), "{m}");
                    assert!(m.contains("PR #283") && m.contains(h), "{m}");
                }
                None => assert!(
                    matches!(&out, agent_core::Error::Repo(m) if m == msg),
                    "unchanged: {out:?}"
                ),
            }
        }

        /// desc: no persisted draft for the id → NotFound (a total outcome, not an error).
        /// expect: NotFound.
        #[rstest]
        fn negative_none_record_is_not_found() {
            let rows = [row("web", "o__n", true)];
            assert!(matches!(
                plan_approve(None, &rows).unwrap(),
                ApprovePlan::NotFound
            ));
        }

        /// desc: an unposted draft whose repo has no roster row (deleted after drafting).
        /// expect: Err — a stale/misconfigured request, surfaced not silently skipped.
        #[rstest]
        fn negative_no_row_for_repo_errors() {
            let rows = [row("web", "other__repo", true)];
            assert!(plan_approve(Some(rec(draft_status::DRAFTED, "o__n")), &rows).is_err());
        }

        /// desc: idempotency — a draft already `posted` short-circuits BEFORE row lookup, so
        /// a re-approve never double-posts (and needs no live row).
        /// expect: AlreadyPosted even with an empty roster.
        #[rstest]
        fn boundary_already_posted_short_circuits_without_row() {
            let rows: [FleetSession; 0] = [];
            assert!(matches!(
                plan_approve(Some(rec(draft_status::POSTED, "o__n")), &rows).unwrap(),
                ApprovePlan::AlreadyPosted
            ));
        }

        /// desc: an enabled row is preferred over a disabled one for the same repo (the live
        /// reviewer), but a disabled-only repo still resolves (fall back to any row).
        /// expect: picks the enabled row when present; the disabled one otherwise.
        #[rstest]
        #[case::prefers_enabled(true, "live")]
        #[case::falls_back_to_disabled(false, "paused")]
        fn corner_row_selection_prefers_enabled(#[case] second_enabled: bool, #[case] want: &str) {
            // Order: a disabled row first, then a (maybe-enabled) one — proving preference is
            // by `enabled`, not by position.
            let rows = [
                row("paused", "o__n", false),
                row("live", "o__n", second_enabled),
            ];
            match plan_approve(Some(rec(draft_status::DRAFTED, "o__n")), &rows).unwrap() {
                ApprovePlan::Post(plan) => assert_eq!(plan.row.id, want),
                other => panic!("expected Post, got {other:?}"),
            }
        }

        /// desc: a skipped draft is never posted, and needs no live row to say so.
        /// expect: Skipped even with an empty roster.
        #[rstest]
        fn negative_skipped_draft_is_not_posted() {
            let rows: [FleetSession; 0] = [];
            assert!(matches!(
                plan_approve(Some(rec(draft_status::SKIPPED, "o__n")), &rows).unwrap(),
                ApprovePlan::Skipped
            ));
        }

        /// desc: repo matching is EXACT — a hostile `repo` on the draft (traversal/separator)
        /// cannot substring- or wildcard-match a legitimate row and borrow its forge.
        /// expect: Err (no match), never a post against the wrong row.
        #[rstest]
        #[case::traversal("../../o__n")]
        #[case::separator("o__n/extra")]
        #[case::prefix("o__nEVIL")]
        fn adversarial_hostile_repo_does_not_match_real_row(#[case] hostile: &str) {
            let rows = [row("web", "o__n", true)];
            assert!(
                plan_approve(Some(rec(draft_status::DRAFTED, hostile)), &rows).is_err(),
                "hostile repo {hostile:?} must not match the real row"
            );
        }

        /// The pure skip decision: name, description, the looked-up draft's status (None ⇒
        /// no draft), and whether the skip goes on to the lease (`None`) or stops.
        #[rstest]
        #[case::positive_drafted(
            "a drafted review can be skipped",
            Some(draft_status::DRAFTED),
            None
        )]
        #[case::positive_superseded(
            "an old superseded round can be skipped to tidy the list",
            Some(draft_status::SUPERSEDED),
            None
        )]
        #[case::corner_approved_goes_to_the_lease(
            "approved but not posted: the post lease decides",
            Some(draft_status::APPROVED),
            None
        )]
        #[case::negative_missing("no draft for the id", None, Some(SkipOutcome::NotFound))]
        #[case::negative_posted(
            "a posted review cannot be skipped",
            Some(draft_status::POSTED),
            Some(SkipOutcome::AlreadyPosted)
        )]
        #[case::boundary_already_skipped(
            "skipping twice is a no-op",
            Some(draft_status::SKIPPED),
            Some(SkipOutcome::AlreadySkipped)
        )]
        #[case::adversarial_lookalike_status(
            "a status that only looks posted (case, padding) is not trusted as posted: the lease decides",
            Some("POSTED "),
            None
        )]
        fn plan_skip_table(
            #[case] description: &str,
            #[case] status: Option<&str>,
            #[case] expected: Option<SkipOutcome>,
        ) {
            let got = plan_skip(status.map(|s| rec(s, "o__n"))).err();
            assert_eq!(got, expected, "{description}");
        }

        /// desc: an approval posts its own choice when it has one, else the row's; a hostile
        /// row value reads as full, and an empty short version falls back.
        /// expect: (asked, posted, the comment starts with).
        #[rstest]
        #[case::positive_row_default_full("", None, PostVersion::Full, PostVersion::Full, "# Full")]
        #[case::positive_row_condensed(
            "condensed",
            None,
            PostVersion::Condensed,
            PostVersion::Condensed,
            "- a"
        )]
        #[case::positive_override_beats_row(
            "condensed",
            Some(PostVersion::OneLine),
            PostVersion::OneLine,
            PostVersion::OneLine,
            "one"
        )]
        #[case::positive_override_full_beats_row(
            "both",
            Some(PostVersion::Full),
            PostVersion::Full,
            PostVersion::Full,
            "# Full"
        )]
        #[case::corner_both_wraps_full(
            "both",
            None,
            PostVersion::Both,
            PostVersion::Both,
            "- a\n\n<details>"
        )]
        #[case::adversarial_unvalidated_row_value_reads_full(
            "everything",
            None,
            PostVersion::Full,
            PostVersion::Full,
            "# Full"
        )]
        fn compose_post_cases(
            #[case] row_post: &str,
            #[case] post: Option<PostVersion>,
            #[case] asked: PostVersion,
            #[case] posted: PostVersion,
            #[case] starts: &str,
        ) {
            let mut r = row("s", "o__n", true);
            r.post = row_post.into();
            let record = ReviewDraftRecord {
                condensed: "- a\n".into(),
                one_line: "one".into(),
                ..rec(draft_status::DRAFTED, "o__n")
            };
            let (got_asked, got) = compose_post(post, &r, "# Full\n", &record);
            assert_eq!((got_asked, got.posted), (asked, posted));
            assert!(got.text.starts_with(starts), "{:?}", got.text);
        }

        /// desc: a draft drafted before condensing existed has no short versions; asking
        /// for one posts the full review.
        /// expect: the full review, with the fallback named.
        #[rstest]
        #[case::negative_condensed(PostVersion::Condensed, "condensed_empty")]
        #[case::negative_one_line(PostVersion::OneLine, "one_line_empty")]
        #[case::negative_both(PostVersion::Both, "condensed_empty")]
        fn compose_post_old_draft_falls_back(#[case] post: PostVersion, #[case] why: &str) {
            let record = rec(draft_status::DRAFTED, "o__n");
            let (_, got) = compose_post(Some(post), &row("s", "o__n", true), "# Full\n", &record);
            assert_eq!(
                (got.posted, got.fallback, got.text.as_str()),
                (PostVersion::Full, Some(why), "# Full\n")
            );
        }

        /// desc: #737 carry — a posted or skipped row copies the drafted record: the PR's
        /// opened time, the drafting time, the requesters and the condensed and one-line
        /// reviews all stay; only `status` and who decided change.
        /// expect: the status row equals the drafted one but for those two fields.
        #[rstest]
        #[case::positive_posted(draft_status::POSTED, Some("acme/carol"), "acme/carol")]
        #[case::positive_skipped(draft_status::SKIPPED, Some("acme/alice"), "acme/alice")]
        #[case::corner_no_auth_no_actor(draft_status::POSTED, None, "")]
        #[case::adversarial_stale_actor_overwritten(draft_status::SKIPPED, Some(""), "")]
        fn status_row_carries_the_draft(
            #[case] status: &str,
            #[case] by: Option<&str>,
            #[case] want_by: &str,
        ) {
            let drafted = ReviewDraftRecord {
                requested_by: vec!["acme/bob".into()],
                approved_by: "stale".into(),
                pr_created_at_ms: 1_795_183_385_000,
                reviewed_at_ms: 1_795_629_785_000,
                condensed: "- No blocking issues found.\n".into(),
                one_line: "LGTM.".into(),
                ..rec(draft_status::DRAFTED, "o__n")
            };
            let got = status_row(&drafted, status, by);
            assert_eq!(
                got,
                ReviewDraftRecord {
                    status: status.into(),
                    approved_by: want_by.into(),
                    ..drafted
                }
            );
        }

        /// Skip and approve share the post lease. Each row: the lease's state before the
        /// skip, the skip's outcome, and whether a later approve could still take the lease.
        #[rstest]
        #[case::positive_fresh_skip_blocks_approve(
            "a skip of an untouched draft wins and closes the lease",
            None,
            SkipOutcome::Skipped,
            false
        )]
        #[case::negative_post_in_flight(
            "a post holding the lease beats the skip",
            Some(false),
            SkipOutcome::AlreadyPosted,
            false
        )]
        #[case::negative_already_posted(
            "a committed post beats the skip",
            Some(true),
            SkipOutcome::AlreadyPosted,
            false
        )]
        #[tokio::test]
        async fn skip_shares_the_post_lease(
            #[case] description: &str,
            #[case] before: Option<bool>, // None: no lease; Some(committed)
            #[case] expected: SkipOutcome,
            #[case] approve_can_post: bool,
        ) {
            use agent_core::{FleetPostLease, PostLease};
            let lease = agent_review_fleet::MemoryPostLease::new();
            if let Some(committed) = before {
                assert_eq!(lease.acquire("r-uuid").await.unwrap(), PostLease::Acquired);
                if committed {
                    lease.commit("r-uuid").await.unwrap();
                }
            }
            let (got, persist) = skip_with_lease(
                &lease,
                rec(draft_status::DRAFTED, "o__n"),
                Some("acme/alice"),
            )
            .await
            .unwrap();
            assert_eq!(got, expected, "{description}");
            match &persist {
                Some(r) => {
                    assert_eq!(r.status, draft_status::SKIPPED, "{description}");
                    assert_eq!(r.approved_by, "acme/alice", "{description}: who skipped");
                }
                None => assert_ne!(
                    got,
                    SkipOutcome::Skipped,
                    "{description}: nothing persisted"
                ),
            }
            let approve = lease.acquire("r-uuid").await.unwrap();
            assert_eq!(
                approve == PostLease::Acquired,
                approve_can_post,
                "{description}: a later approve's lease"
            );
        }

        /// One approve's post under the lease. Each row: the lease's state before, what the
        /// forge returns (None: not called), whether the forge was called, the expected
        /// attempt, and whether a later approve could still take the lease.
        #[rstest]
        #[case::positive_posted_commits_the_lease(
            "a successful post commits the lease, so no second post",
            None,
            Ok(()),
            true,
            "posted",
            false
        )]
        #[case::negative_refused_post_releases_the_lease(
            "a 403 refusal is explained and the lease is released for a retry",
            None,
            Err(403),
            true,
            "forge refused",
            true
        )]
        #[case::negative_rate_limited_post_is_not_a_refusal(
            "a rate-limited 403 passes through unchanged, and the lease is released",
            None,
            Err(0),
            true,
            "rate limited",
            true
        )]
        #[case::corner_held_lease_never_calls_the_forge(
            "another approve is mid-post: nothing is sent",
            Some(false),
            Ok(()),
            false,
            "already",
            false
        )]
        #[case::boundary_committed_lease_never_calls_the_forge(
            "already posted: nothing is sent",
            Some(true),
            Ok(()),
            false,
            "already",
            false
        )]
        #[tokio::test]
        async fn post_with_lease_cases(
            #[case] description: &str,
            #[case] before: Option<bool>, // None: no lease; Some(committed)
            #[case] forge: Result<(), u16>, // Err(0): a rate limit
            #[case] forge_called: bool,
            #[case] expected: &str,
            #[case] approve_can_post: bool,
        ) {
            use agent_core::{FleetPostLease, PostLease};
            use std::sync::atomic::{AtomicBool, Ordering};
            let lease = agent_review_fleet::MemoryPostLease::new();
            if let Some(committed) = before {
                assert_eq!(lease.acquire("r-uuid").await.unwrap(), PostLease::Acquired);
                if committed {
                    lease.commit("r-uuid").await.unwrap();
                }
            }
            let called = AtomicBool::new(false);
            let post = async {
                called.store(true, Ordering::SeqCst);
                match forge {
                    Ok(()) => Ok(()),
                    Err(0) => Err(agent_core::forge_rate_limited(403, 600)),
                    Err(code) => Err(agent_core::forge_http_error(code)),
                }
            };
            let got = post_with_lease(&lease, "r-uuid", 283, post).await.unwrap();
            assert_eq!(called.load(Ordering::SeqCst), forge_called, "{description}");
            match (&got, expected) {
                (PostAttempt::Posted(()), "posted") | (PostAttempt::Already, "already") => {}
                (PostAttempt::Failed(agent_core::Error::Fleet(m)), "forge refused") => {
                    assert!(
                        m.starts_with("forge refused") && m.contains("PR #283"),
                        "{m}"
                    );
                }
                (PostAttempt::Failed(agent_core::Error::Repo(m)), "rate limited") => {
                    assert!(m.contains("rate limited for 600s"), "{m}");
                }
                _ => panic!("{description}: expected {expected}, got {got:?}"),
            }
            let approve = lease.acquire("r-uuid").await.unwrap();
            assert_eq!(
                approve == PostLease::Acquired,
                approve_can_post,
                "{description}: a later approve's lease"
            );
        }
    }

    // ---- GenAI span wiring --------------------------------------------------

    /// A real turn (one tool call, then a final answer) records the GenAI attributes
    /// on the loop's own model-call and tool spans, on both the buffered and the
    /// streamed path. genai.rs tests the span builders; this pins that the loop
    /// uses them.
    #[rstest::rstest]
    #[case::positive_buffered(false, "provider.complete")]
    #[case::positive_streamed(true, "provider.stream")]
    fn genai_spans_from_a_real_turn_cases(#[case] stream: bool, #[case] model_span: &str) {
        let fields = agent_testkit::observe::captured_span_fields(|| {
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(NamedTool("read_file")));
            let agent = Arc::new(Agent::new(
                Arc::new(ScriptedProvider::new(vec![
                    tool_turn(vec![tool_call("c1", "read_file")]),
                    final_turn("done"),
                ])),
                tools,
                Arc::new(RecordingMemory::new()),
                Arc::new(StaticContext),
                Arc::new(crate::policy::AutoApprove),
                Metrics::new(),
                Settings {
                    stream,
                    ..settings(false)
                },
            ));
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert_eq!(rt.block_on(agent.run("go")).unwrap(), "done");
        });
        let has = |span: &str, key: &str, want: &str| {
            fields
                .iter()
                .any(|(s, k, v)| s == span && k == key && v == want)
        };
        assert!(
            has(model_span, "gen_ai.operation.name", "chat"),
            "{fields:?}"
        );
        assert!(has(model_span, "gen_ai.request.model", "m"), "{fields:?}");
        assert!(has(model_span, "gen_ai.provider.name", "p"), "{fields:?}");
        assert!(
            has("tool.execute", "gen_ai.tool.name", "read_file"),
            "{fields:?}"
        );
        assert!(
            has("tool.execute", "gen_ai.tool.call.id", "c1"),
            "{fields:?}"
        );
    }
}
