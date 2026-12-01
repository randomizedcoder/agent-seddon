//! Every seam, round-tripped over gRPC on **both** TCP and a unix domain socket.
//!
//! Each test binds a real server (an ephemeral `127.0.0.1:0` port or a temp-dir
//! socket), connects the matching client, invokes the seam, and asserts. The
//! transport is a table-driven `#[case]` so the exact same assertions run over TCP
//! and UDS.

use std::sync::Arc;

use agent_core::{
    ChangeKind, CompletionRequest, ContextInput, ContextStrategy, Decision, FileDiff, IndexState,
    LlmProvider, MemoryEvent, MemoryStore, Message, ModelCapabilities, Policy, RecallQuery,
    RepoBackend, Revision, SearchBackend, SearchMode, SearchQuery, TokenBudget, ToolCall,
    ToolContext, WorkingSet, WorktreeSpec,
};
use agent_grpc::client::{
    grpc_tools, GrpcContext, GrpcMemory, GrpcPolicy, GrpcProvider, GrpcRepo, GrpcSearch,
};
use agent_grpc::server::{
    context_router, memory_router, policy_router, provider_router, repo_router, search_router,
    tools_router,
};
mod common;
use common::{spawn, Transport};

use agent_testkit::{
    final_turn, tempdir, EchoTool, FixtureRepo, FixtureSearch, RecordingMemory, ScriptedProvider,
    StaticContext,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use rstest::rstest;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};

fn caps() -> ModelCapabilities {
    ModelCapabilities {
        supports_tools: true,
        context_window: 1000,
        supports_response_format: false,
        supports_vision: false,
    }
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn provider_complete(#[case] transport: Transport) {
    let provider = Arc::new(ScriptedProvider::new(vec![final_turn(
        "hello from gateway",
    )]));
    let (dial, _srv) = spawn(transport, provider_router(provider)).await;
    let client = GrpcProvider::connect(&dial, caps()).unwrap();

    let req = CompletionRequest {
        messages: vec![Message::user("hi")],
        tools: vec![],
        max_tokens: 16,
        temperature: 0.0,
        response_format: None,
        route: None,
    };
    let resp = client.complete(req).await.unwrap();
    assert_eq!(resp.message.content_text(), "hello from gateway");
    assert!(client.capabilities().supports_tools);
}

/// Records the request the SERVER-side provider actually received, so a test
/// can assert on what survived the wire decode.
struct HintCapture {
    seen: std::sync::Mutex<Vec<Option<agent_core::RouteHint>>>,
}
#[async_trait]
impl LlmProvider for HintCapture {
    fn capabilities(&self) -> ModelCapabilities {
        caps()
    }
    async fn complete(
        &self,
        req: CompletionRequest,
    ) -> agent_core::Result<agent_core::CompletionResponse> {
        self.seen.lock().unwrap().push(req.route);
        Ok(agent_core::CompletionResponse {
            message: Message::assistant("seen"),
            finish_reason: "stop".into(),
            usage: None,
        })
    }
}

/// A benign 02b `RouteHint` survives the provider seam intact — the routing
/// signals a remote task-router needs all arrive.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn positive_route_hint_survives_the_provider_seam(#[case] transport: Transport) {
    let provider = Arc::new(HintCapture {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let (dial, _srv) = spawn(transport, provider_router(provider.clone())).await;
    let client = GrpcProvider::connect(&dial, caps()).unwrap();

    let hint = agent_core::RouteHint {
        task_mode: Some(agent_core::TaskMode::Debug),
        role: Some(agent_core::RouteRole::Judge),
        min_context: 32_000,
        max_cost: Some(2.5),
        tier: Some(agent_core::PoolTier::Heavy),
        override_upstream: Some("kimi".into()),
    };
    let req = CompletionRequest {
        messages: vec![Message::user("hi")],
        route: Some(hint.clone()),
        ..Default::default()
    };
    client.complete(req).await.unwrap();
    assert_eq!(provider.seen.lock().unwrap()[0], Some(hint));
}

/// A hostile hint is sanitized AT the wire boundary (the peer is untrusted):
/// hostile numbers and an over-long override are gone before the server-side
/// provider ever sees the request; the valid enum signals survive.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn adversarial_hostile_route_hint_sanitized_at_the_wire(#[case] transport: Transport) {
    let provider = Arc::new(HintCapture {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let (dial, _srv) = spawn(transport, provider_router(provider.clone())).await;
    let client = GrpcProvider::connect(&dial, caps()).unwrap();

    let req = CompletionRequest {
        messages: vec![Message::user("hi")],
        route: Some(agent_core::RouteHint {
            task_mode: Some(agent_core::TaskMode::Review),
            role: Some(agent_core::RouteRole::Verify),
            min_context: u32::MAX,
            max_cost: Some(f32::NAN),
            tier: None,
            override_upstream: Some("x".repeat(64 * 1024)),
        }),
        ..Default::default()
    };
    client.complete(req).await.unwrap();

    let seen = provider.seen.lock().unwrap();
    let got = seen[0].as_ref().expect("hint arrived");
    assert_eq!(got.role, Some(agent_core::RouteRole::Verify));
    assert_eq!(got.task_mode, Some(agent_core::TaskMode::Review));
    assert_eq!(got.min_context, agent_core::MAX_ROUTE_MIN_CONTEXT, "capped");
    assert_eq!(got.max_cost, None, "NaN dropped at decode");
    assert_eq!(got.override_upstream, None, "over-long override dropped");
}

/// The 67-byte minimal 1x1 PNG (deterministic fixture, no assets).
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// A message's content blocks must survive the wire byte-for-byte — a media
/// block through the `blocks` field, and plain text through the legacy `content`
/// field, over both transports (parity spec 26).
#[rstest]
#[case::positive_image_block_survives_grpc(Transport::Tcp, true)]
#[case::positive_image_block_survives_uds(Transport::Uds, true)]
#[case::positive_text_only_uses_legacy_field(Transport::Tcp, false)]
#[tokio::test]
async fn message_blocks_roundtrip(#[case] transport: Transport, #[case] with_image: bool) {
    let content = if with_image {
        vec![
            agent_core::ContentBlock::text("look at this:"),
            agent_core::ContentBlock::image("image/png", TINY_PNG),
        ]
    } else {
        vec![agent_core::ContentBlock::text("just text")]
    };
    let sent = Message::with_blocks(agent_core::Role::User, content.clone());

    // Round-trip through the generated proto types exactly as the transport does.
    let pb: agent_proto::pb::Message = sent.clone().into();
    if with_image {
        assert!(!pb.blocks.is_empty(), "media must ride in `blocks`");
    } else {
        assert!(
            pb.blocks.is_empty(),
            "plain text must stay in the legacy `content` field (wire compatibility)"
        );
    }
    // `content` always carries the text, so a pre-spec-26 peer still reads prose.
    assert_eq!(pb.content, sent.content_text());

    let back = Message::try_from(pb).expect("decodes");
    assert_eq!(back.content, content, "blocks must survive byte-for-byte");

    // And over a real server on this transport.
    let provider = Arc::new(ScriptedProvider::new(vec![final_turn("ack")]));
    let (dial, _srv) = spawn(transport, provider_router(provider)).await;
    let client = GrpcProvider::connect(&dial, caps()).unwrap();
    let resp = client
        .complete(CompletionRequest {
            messages: vec![sent],
            tools: vec![],
            max_tokens: 16,
            temperature: 0.0,
            response_format: None,
            route: None,
        })
        .await
        .unwrap();
    assert_eq!(resp.message.content_text(), "ack");
}

/// A peer built before spec 26 sends only `content`; it must decode into one
/// text block rather than empty content.
#[test]
fn positive_legacy_string_content_decodes_to_one_text_block() {
    let legacy = agent_proto::pb::Message {
        role: agent_proto::pb::Role::User as i32,
        content: "from an old peer".into(),
        tool_calls: vec![],
        tool_call_id: None,
        blocks: vec![], // pre-spec-26 peers never set this
    };
    let m = Message::try_from(legacy).expect("decodes");
    assert_eq!(m.content.len(), 1);
    assert_eq!(m.content_text(), "from an old peer");
}

// --- fault injection: the client retries a transient gRPC UNAVAILABLE ---------
//
// A provider service that returns `UNAVAILABLE` (an "overloaded" code) on its first
// `fail_first` calls, then delegates to `inner`. Proves the gRPC client's canonical
// retry (agent-retry) reacts correctly to the overload codes, end to end.
use agent_proto::pb;

struct FaultyProvider {
    inner: Arc<dyn LlmProvider>,
    calls: Arc<AtomicU32>,
    fail_first: u32,
    /// Status code returned on the failing calls.
    fail_code: tonic::Code,
    /// Optional `grpc-retry-pushback-ms` header attached to the failing status.
    pushback: Option<&'static str>,
}

impl FaultyProvider {
    fn new(inner: Arc<dyn LlmProvider>, calls: Arc<AtomicU32>, fail_first: u32) -> Self {
        Self {
            inner,
            calls,
            fail_first,
            fail_code: tonic::Code::Unavailable,
            pushback: None,
        }
    }
    fn with_failure(mut self, code: tonic::Code, pushback: Option<&'static str>) -> Self {
        self.fail_code = code;
        self.pushback = pushback;
        self
    }
}

#[tonic::async_trait]
impl pb::provider_server::Provider for FaultyProvider {
    async fn capabilities(
        &self,
        _request: tonic::Request<pb::CapabilitiesRequest>,
    ) -> Result<tonic::Response<pb::ModelCapabilities>, tonic::Status> {
        Ok(tonic::Response::new(self.inner.capabilities().into()))
    }

    async fn complete(
        &self,
        request: tonic::Request<pb::CompletionRequest>,
    ) -> Result<tonic::Response<pb::CompletionResponse>, tonic::Status> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.fail_first {
            let mut s = tonic::Status::new(self.fail_code, "injected fault");
            if let Some(p) = self.pushback {
                s.metadata_mut()
                    .insert("grpc-retry-pushback-ms", p.parse().unwrap());
            }
            return Err(s);
        }
        let req = request
            .into_inner()
            .try_into()
            .map_err(|e: agent_proto::ConvertError| tonic::Status::internal(e.to_string()))?;
        let resp = self
            .inner
            .complete(req)
            .await
            .map_err(|e| tonic::Status::internal(e.to_string()))?;
        Ok(tonic::Response::new(resp.into()))
    }

    type StreamStream = Pin<
        Box<dyn futures_util::Stream<Item = Result<pb::CompletionChunk, tonic::Status>> + Send>,
    >;

    #[allow(clippy::result_large_err)]
    async fn stream(
        &self,
        _request: tonic::Request<pb::CompletionRequest>,
    ) -> Result<tonic::Response<Self::StreamStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stream unused in this test"))
    }
}

async fn complete_via(faulty: FaultyProvider) -> (std::result::Result<String, String>, u32) {
    let calls = faulty.calls.clone();
    let router = tonic::transport::Server::builder()
        .add_service(pb::provider_server::ProviderServer::new(faulty));
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = GrpcProvider::connect(&dial, caps()).unwrap();
    let out = client
        .complete(CompletionRequest {
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: 16,
            temperature: 0.0,
            response_format: None,
            route: None,
        })
        .await
        .map(|r| r.message.content_text())
        .map_err(|e| e.to_string());
    (out, calls.load(Ordering::SeqCst))
}

fn faulty(fail_first: u32) -> FaultyProvider {
    FaultyProvider::new(
        Arc::new(ScriptedProvider::new(vec![final_turn("recovered")])),
        Arc::new(AtomicU32::new(0)),
        fail_first,
    )
}

/// Positive: a transient `UNAVAILABLE` is retried and the next call succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn provider_retries_unavailable_then_succeeds() {
    let (out, calls) = complete_via(faulty(1)).await;
    assert_eq!(out.as_deref(), Ok("recovered"));
    assert_eq!(calls, 2, "one retry after the UNAVAILABLE");
}

/// Negative: a permanent `INVALID_ARGUMENT` is not retried — one call, then fail.
#[tokio::test(flavor = "multi_thread")]
async fn provider_does_not_retry_invalid_argument() {
    let f = faulty(u32::MAX).with_failure(tonic::Code::InvalidArgument, None);
    let (out, calls) = complete_via(f).await;
    assert!(out.is_err());
    assert_eq!(calls, 1, "a permanent code must not be retried");
}

/// Adversarial: a `-1` pushback header vetoes the retry even on a retryable code.
#[tokio::test(flavor = "multi_thread")]
async fn provider_honors_minus_one_pushback() {
    let f = faulty(u32::MAX).with_failure(tonic::Code::Unavailable, Some("-1"));
    let (out, calls) = complete_via(f).await;
    assert!(out.is_err());
    assert_eq!(calls, 1, "`-1` pushback must forbid the retry");
}

/// Adversarial: a positive pushback attached to a permanent code must NOT force a
/// retry (the abuse vector fixed in grpc_retry_decision).
#[tokio::test(flavor = "multi_thread")]
async fn provider_pushback_cannot_force_retry_of_permanent_error() {
    let f = faulty(u32::MAX).with_failure(tonic::Code::InvalidArgument, Some("50"));
    let (out, calls) = complete_via(f).await;
    assert!(out.is_err());
    assert_eq!(
        calls, 1,
        "pushback must not force a retry of a permanent code"
    );
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn provider_stream(#[case] transport: Transport) {
    let provider = Arc::new(ScriptedProvider::new(vec![final_turn("streamed text")]));
    let (dial, _srv) = spawn(transport, provider_router(provider)).await;
    let client = GrpcProvider::connect(&dial, caps()).unwrap();

    let req = CompletionRequest {
        messages: vec![Message::user("hi")],
        tools: vec![],
        max_tokens: 16,
        temperature: 0.0,
        response_format: None,
        route: None,
    };
    let mut stream = client.stream(req).await.unwrap();
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        text.push_str(&chunk.unwrap().delta_text);
    }
    assert_eq!(text, "streamed text");
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn tools_describe_and_execute(#[case] transport: Transport) {
    let mut registry = agent_core::ToolRegistry::new();
    registry.register(Arc::new(EchoTool));
    let (dial, _srv) = spawn(transport, tools_router(registry, std::env::temp_dir())).await;

    let tools = grpc_tools(&dial).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "echo");
    // A parallel-safe tool (EchoTool inherits the default `true`) propagates as such.
    assert!(tools[0].parallel_safe());

    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
    };
    let obs = tools[0]
        .execute(serde_json::json!({ "val": "pong" }), &ctx)
        .await
        .unwrap();
    assert!(!obs.is_error);
    assert_eq!(obs.content, "pong");
}

// A real built-in tool (`apply_patch`) dispatched over the generic ToolService
// `Execute` RPC — proves a *feature* tool works end-to-end over protobuf+gRPC on
// both transports, not just the in-testkit `EchoTool`.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn apply_patch_roundtrips(#[case] transport: Transport) {
    let dir = tempdir();
    std::fs::write(dir.join("f.txt"), "before\n").unwrap();

    let mut registry = agent_core::ToolRegistry::new();
    registry.register(Arc::new(agent_tools::ApplyPatchTool));
    let (dial, _srv) = spawn(transport, tools_router(registry, dir.clone())).await;

    let tools = grpc_tools(&dial).await.unwrap();
    let patch = tools.iter().find(|t| t.name() == "apply_patch").unwrap();

    let ctx = ToolContext { cwd: dir.clone() };
    let obs = patch
        .execute(
            serde_json::json!({
                "patch": "*** Begin Patch\n*** Update File: f.txt\n@@\n-before\n+after\n*** End Patch"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!obs.is_error, "{}", obs.content);
    assert!(obs.content.contains("M f.txt"), "summary: {}", obs.content);
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).unwrap(),
        "after\n"
    );
}

// The file tools over gRPC: write a file then read it back through the seam on
// both transports (a real cwd flows in the ToolContext, distinct from the
// server's default).
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn read_write_roundtrips(#[case] transport: Transport) {
    let dir = tempdir();
    let mut registry = agent_core::ToolRegistry::new();
    registry.register(Arc::new(agent_tools::WriteFileTool));
    registry.register(Arc::new(agent_tools::ReadFileTool));
    let (dial, _srv) = spawn(transport, tools_router(registry, dir.clone())).await;

    let tools = grpc_tools(&dial).await.unwrap();
    let write = tools.iter().find(|t| t.name() == "write_file").unwrap();
    let read = tools.iter().find(|t| t.name() == "read_file").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };

    let w = write
        .execute(
            serde_json::json!({ "path": "f.txt", "content": "over the wire" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!w.is_error, "{}", w.content);

    let r = read
        .execute(serde_json::json!({ "path": "f.txt" }), &ctx)
        .await
        .unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(r.content, "over the wire");
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).unwrap(),
        "over the wire"
    );
}

// `bash` over gRPC: run a command through the ToolService seam and get its output
// back on both transports.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn bash_roundtrips(#[case] transport: Transport) {
    let mut registry = agent_core::ToolRegistry::new();
    registry.register(Arc::new(agent_tools::BashTool::default()));
    let (dial, _srv) = spawn(transport, tools_router(registry, std::env::temp_dir())).await;

    let tools = grpc_tools(&dial).await.unwrap();
    let bash = tools.iter().find(|t| t.name() == "bash").unwrap();
    // The concurrency contract now survives the seam (`parallel_safe` is carried in
    // `DescribeAll`): a *remote* `bash` reports NOT parallel-safe, so the loop
    // serializes it exactly as it would a local `bash`.
    assert!(!bash.parallel_safe());

    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
    };
    let obs = bash
        .execute(serde_json::json!({ "command": "echo over-the-wire" }), &ctx)
        .await
        .unwrap();
    assert!(!obs.is_error, "{}", obs.content);
    assert!(
        obs.content.contains("over-the-wire"),
        "output: {}",
        obs.content
    );
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn memory_append_and_recall(#[case] transport: Transport) {
    let mem = Arc::new(RecordingMemory::new());
    let (dial, _srv) = spawn(transport, memory_router(mem.clone())).await;
    let client = GrpcMemory::connect(&dial).unwrap();

    let event = MemoryEvent {
        kind: "assistant".into(),
        message: Message::assistant("remembered over the wire"),
        ts_ms: 42,
        session_id: "s1".into(),
        user: String::new(),
        usage: None,
        iter: None,
        verification: None,
        review: None,
        dimensional: None,
        draft: None,
        feedback: None,
    };
    client.append(event).await.unwrap();

    // RecordingMemory recalls nothing but records appends — assert both RPCs work.
    let recalled = client
        .recall(&RecallQuery {
            text: "anything".into(),
            limit: 5,
        })
        .await
        .unwrap();
    assert!(recalled.is_empty());

    let events = mem.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].message.content_text(), "remembered over the wire");
    assert_eq!(events[0].ts_ms, 42);
}

// A store that records the ambient tenant (`current_identity().user`) seen at each
// call — proves the served handler scopes the caller's wire identity into the store,
// so a per-user backend (docs/design/multi-session/04-tenancy.md) routes to the right
// tenant instead of the default (increment 04b).
#[derive(Default)]
struct TenantProbeMemory {
    seen: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

#[async_trait]
impl MemoryStore for TenantProbeMemory {
    async fn recall(&self, _q: &RecallQuery) -> agent_core::Result<Vec<agent_core::MemoryItem>> {
        self.seen
            .lock()
            .unwrap()
            .push(agent_core::current_identity().map(|k| k.user.as_str().to_string()));
        Ok(vec![])
    }
    async fn append(&self, _e: MemoryEvent) -> agent_core::Result<()> {
        Ok(())
    }
    async fn distill(&self) -> agent_core::Result<usize> {
        Ok(0)
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn memory_recall_scopes_caller_tenant(#[case] transport: Transport) {
    let probe = Arc::new(TenantProbeMemory::default());
    let (dial, _srv) = spawn(transport, memory_router(probe.clone())).await;
    let client = GrpcMemory::connect(&dial).unwrap();
    let q = RecallQuery {
        text: "x".into(),
        limit: 1,
    };

    // A scoped caller's identity rides the wire (the client injects it) and the handler
    // re-scopes it, so the per-user store sees *this* tenant.
    agent_core::scope(
        agent_core::SessionKey::parse("alice", "s1").unwrap(),
        async {
            client.recall(&q).await.unwrap();
        },
    )
    .await;

    // No ambient identity → nothing injected → the store runs under the default tenant.
    client.recall(&q).await.unwrap();

    let seen = probe.seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![Some("alice".to_string()), None],
        "handler scopes a present identity, leaves an absent one as the default tenant"
    );
}

// ---------------------------------------------------------------------------
// SessionStore ownership (04c): a bare checkpoint id is not a cross-tenant read
// oracle over the wire — the served handler scopes the caller's identity and the
// store authorizes the read by session-reachability.
// ---------------------------------------------------------------------------

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn session_restore_denies_foreign_checkpoint_over_the_wire(#[case] transport: Transport) {
    use agent_core::{scope, SessionKey, SessionStore};
    use agent_grpc::client::GrpcSession;
    use agent_grpc::server::session_router;

    let store = Arc::new(agent_session::FileSessionStore::new(tempdir()));
    let (dial, _srv) = spawn(transport, session_router(store)).await;
    let client = GrpcSession::connect(&dial).unwrap();

    // Alice checkpoints under her session (the id is content-addressed / guessable).
    let ws = WorkingSet {
        messages: vec![Message::user("alice's secret working set")],
    };
    let id = client.checkpoint("alice-s1", &ws, "t1").await.unwrap();

    // Bob, scoped to his own identity (which the client injects into metadata), is
    // denied — and the error is indistinguishable from an absent id.
    let bob = SessionKey::parse("bob", "bob-s1").unwrap();
    let denied = scope(bob, client.restore(&id)).await;
    assert!(denied.is_err(), "bob must not restore alice's checkpoint");

    // Alice, whose session owns it, restores it.
    let alice = SessionKey::parse("alice", "alice-s1").unwrap();
    let restored = scope(alice, client.restore(&id)).await.unwrap();
    assert_eq!(restored.messages.len(), 1);
}

// ---------------------------------------------------------------------------
// SessionRegistry lifecycle (05b): Open server-mints an id; Close/Heartbeat name it;
// a capacity rejection maps to RESOURCE_EXHAUSTED across the wire.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeRegistry {
    opened: Arc<std::sync::Mutex<Vec<String>>>,
    closed: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    beats: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

#[async_trait]
impl agent_core::SessionRegistry for FakeRegistry {
    async fn open(&self, user: &str) -> agent_core::Result<agent_core::SessionId> {
        if user == "over" {
            return Err(agent_core::Error::Overloaded("per-user limit".into()));
        }
        self.opened.lock().unwrap().push(user.to_string());
        Ok(agent_core::SessionId::new(format!("minted-{user}")))
    }
    async fn close(&self, key: &agent_core::SessionKey) -> agent_core::Result<()> {
        self.closed
            .lock()
            .unwrap()
            .push((key.user.as_str().into(), key.session.as_str().into()));
        Ok(())
    }
    async fn heartbeat(&self, key: &agent_core::SessionKey) -> agent_core::Result<()> {
        self.beats
            .lock()
            .unwrap()
            .push((key.user.as_str().into(), key.session.as_str().into()));
        Ok(())
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn session_registry_lifecycle_roundtrip(#[case] transport: Transport) {
    use agent_core::{SessionKey, SessionRegistry};
    use agent_grpc::client::GrpcSessionRegistry;
    use agent_grpc::server::session_registry_router;

    let reg = Arc::new(FakeRegistry::default());
    let (dial, _srv) = spawn(transport, session_registry_router(reg.clone())).await;
    let client = GrpcSessionRegistry::connect(&dial).unwrap();

    // Open returns the server-minted id (the client never chooses it).
    let id = client.open("alice").await.unwrap();
    assert_eq!(id.as_str(), "minted-alice");
    assert_eq!(
        reg.opened.lock().unwrap().as_slice(),
        &["alice".to_string()]
    );

    // Close + Heartbeat name the session by `(user, session_id)`.
    let key = SessionKey::parse("alice", "s1").unwrap();
    client.close(&key).await.unwrap();
    client.heartbeat(&key).await.unwrap();
    assert_eq!(
        reg.closed.lock().unwrap().as_slice(),
        &[("alice".to_string(), "s1".to_string())]
    );
    assert_eq!(reg.beats.lock().unwrap().len(), 1);

    // A capacity rejection surfaces as an error across the wire (RESOURCE_EXHAUSTED).
    let err = client.open("over").await.unwrap_err().to_string();
    assert!(
        err.contains("overloaded"),
        "capacity error not surfaced: {err}"
    );
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn context_assemble_and_compact(#[case] transport: Transport) {
    let (dial, _srv) = spawn(transport, context_router(Arc::new(StaticContext))).await;
    let client = GrpcContext::connect(&dial).unwrap();

    let messages = client
        .assemble(ContextInput {
            system_prompt: "you are a test".into(),
            prepend: vec![],
            recalled: vec![],
            goal: "do the thing".into(),
            append: vec![],
        })
        .await
        .unwrap();
    // StaticContext yields [system, user].
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content_text(), "do the thing");

    // StaticContext.compact is a no-op — the working set survives the round-trip.
    let mut working = WorkingSet {
        messages: vec![Message::user("keep me")],
    };
    client
        .compact(
            &mut working,
            &TokenBudget {
                max_context_tokens: 1000,
                reserve_output: 100,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(working.messages.len(), 1);
    assert_eq!(working.messages[0].content_text(), "keep me");
}

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

struct AllowAll;

#[async_trait]
impl Policy for AllowAll {
    async fn authorize(&self, _call: &ToolCall) -> Decision {
        Decision::Allow
    }
}

struct DenyWith(&'static str);

#[async_trait]
impl Policy for DenyWith {
    async fn authorize(&self, _call: &ToolCall) -> Decision {
        Decision::Deny(self.0.into())
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn policy_authorize_allow(#[case] transport: Transport) {
    let (dial, _srv) = spawn(transport, policy_router(Arc::new(AllowAll))).await;
    let client = GrpcPolicy::connect(&dial).unwrap();

    let call = ToolCall {
        id: "1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "cmd": "ls" }),
    };
    assert_eq!(client.authorize(&call).await, Decision::Allow);
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn policy_authorize_deny(#[case] transport: Transport) {
    let (dial, _srv) = spawn(transport, policy_router(Arc::new(DenyWith("nope")))).await;
    let client = GrpcPolicy::connect(&dial).unwrap();

    let call = ToolCall {
        id: "1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({}),
    };
    assert_eq!(client.authorize(&call).await, Decision::Deny("nope".into()));
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

fn literal(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        mode: SearchMode::Literal,
        path_globs: vec![],
        lang: None,
        limit: 10,
        fuzzy_distance: None,
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn search_status_and_query(#[case] transport: Transport) {
    let backend = Arc::new(FixtureSearch::new().with_hits(vec![FixtureSearch::hit(
        "src/main.rs",
        12,
        "fn main()",
    )]));
    let (dial, _srv) = spawn(transport, search_router(backend)).await;
    let client = GrpcSearch::connect(&dial).unwrap();

    // status → the fixture's fresh index
    let status = client.status().await.unwrap();
    assert_eq!(status.state, IndexState::Fresh);
    assert_eq!(status.indexed_files, 3);

    // query → the fixture's hit list, converted back across the wire
    let hits = client.query(&literal("main")).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path.to_string_lossy(), "src/main.rs");
    assert_eq!(hits[0].line, 12);
    assert_eq!(hits[0].snippet, "fn main()");
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn search_reindex_streams_progress(#[case] transport: Transport) {
    let backend = Arc::new(FixtureSearch::new());
    let (dial, _srv) = spawn(transport, search_router(backend)).await;
    let client = GrpcSearch::connect(&dial).unwrap();

    // Drive the server-streamed reindex; count progress increments to the terminal.
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen2 = seen.clone();
    let progress = move |p: agent_core::ReindexProgress| {
        seen2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if p.done {
            assert_eq!(p.files_done, p.files_total);
        }
    };
    let status = client.reindex(&progress).await.unwrap();
    assert_eq!(status.state, IndexState::Fresh);
    assert!(
        seen.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "expected at least two progress increments (incl. the terminal one)"
    );
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn search_list_files(#[case] transport: Transport) {
    // `list_files` previously fell through to the trait default (unsupported) on the
    // gRPC client; assert the paths now round-trip over the seam.
    let files = vec![
        std::path::PathBuf::from("src/lib.rs"),
        std::path::PathBuf::from("src/main.rs"),
    ];
    let backend = Arc::new(FixtureSearch::new().with_files(files.clone()));
    let (dial, _srv) = spawn(transport, search_router(backend)).await;
    let client = GrpcSearch::connect(&dial).unwrap();

    let got = client.list_files(&["**/*.rs".into()]).await.unwrap();
    assert_eq!(got, files);
}

// ---------------------------------------------------------------------------
// Repo (multi-branch git)
// ---------------------------------------------------------------------------

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn repo_reads_over_the_wire(#[case] transport: Transport) {
    let backend = Arc::new(
        FixtureRepo::new()
            .with_branch("main", "a".repeat(40))
            .with_blob("main", "a.txt", "hello over the wire")
            .with_diff(vec![FileDiff {
                change: ChangeKind::Added,
                old_path: None,
                new_path: Some("b.txt".into()),
                old_oid: None,
                new_oid: None,
                additions: 2,
                deletions: 0,
                patch: "+hi".into(),
            }]),
    );
    let (dial, _srv) = spawn(transport, repo_router(backend)).await;
    let client = GrpcRepo::connect(&dial).unwrap();

    // resolve → a full oid derived from the revision
    let oid = client.resolve(&Revision::from("main")).await.unwrap();
    assert_eq!(oid.as_str().len(), 40);

    // read_file → the canned blob, converted back across the wire
    let blob = client
        .read_file(&Revision::from("main"), std::path::Path::new("a.txt"))
        .await
        .unwrap();
    assert_eq!(blob.text, "hello over the wire");

    // diff → the canned FileDiff, change kind + patch preserved
    let diff = client
        .diff(&Revision::from("main"), &Revision::from("main"), &[])
        .await
        .unwrap();
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].change, ChangeKind::Added);
    assert_eq!(
        diff.files[0].new_path.as_deref(),
        Some(std::path::Path::new("b.txt"))
    );

    // branches → the fixture branch
    let branches = client.branches().await.unwrap();
    assert!(branches.iter().any(|(n, _)| n == "main"));
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn repo_worktree_lifecycle_over_the_wire(#[case] transport: Transport) {
    let backend = Arc::new(FixtureRepo::new().with_branch("main", "a".repeat(40)));
    let (dial, _srv) = spawn(transport, repo_router(backend)).await;
    let client = GrpcRepo::connect(&dial).unwrap();

    assert!(client.worktree_list().await.unwrap().is_empty());
    let handle = client
        .worktree_add(&WorktreeSpec {
            revision: Revision::from("main"),
            writable: false,
            id: Some("cmp".into()),
        })
        .await
        .unwrap();
    assert_eq!(handle.id, "cmp");
    assert_eq!(client.worktree_list().await.unwrap().len(), 1);
    // status reflects the live worktree over the wire.
    assert_eq!(client.status().await.unwrap().live_worktrees, 1);
    client.worktree_remove("cmp").await.unwrap();
    assert!(client.worktree_list().await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Prompt (docs/design/portal) — the real FilePromptStore over the wire
// ---------------------------------------------------------------------------

// A put→get→list→delete cycle survives the hop, and a mode-lens default reads
// back as `builtin`. The same assertions run over TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn prompt_crud_roundtrips(#[case] transport: Transport) {
    use agent_core::{PromptContext, PromptEntry, PromptKind, PromptRef, PromptStore};
    let root = tempdir();
    let store = Arc::new(agent_prompt::FilePromptStore::new(
        root.join("context.d"),
        root.join("prompts"),
        "CONFIG SYS",
    ));
    let (dial, _srv) = spawn(transport, agent_grpc::server::prompt_router(store)).await;
    let client = agent_grpc::client::GrpcPrompts::connect(&dial).unwrap();

    // A mode lens reads back as its compiled default (builtin) before any override.
    let debug = client
        .get(&PromptRef {
            kind: PromptKind::ModeLens,
            id: "debug".into(),
        })
        .await
        .unwrap();
    assert!(debug.builtin);
    assert!(debug.content.contains("DEBUGGING"));

    // Put a prepend file, then it appears in a filtered list, ordered, non-builtin.
    client
        .put(PromptEntry {
            kind: PromptKind::Prepend,
            id: "0001_persona.md".into(),
            content: "You are helpful.".into(),
            builtin: false,
            read_only: false,
            order: 0,
            tags: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();
    let pre = client.list(Some(PromptKind::Prepend)).await.unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0].id, "0001_persona.md");
    assert_eq!(pre[0].order, 1);
    assert!(!pre[0].builtin);

    // Preview assembles [system, user, system?] with the prepend folded into system.
    let msgs = client
        .preview_assembled(&PromptContext::new().with_tag("mode:implement"), "GOAL")
        .await
        .unwrap();
    assert!(msgs[0].content_text().contains("You are helpful."));
    assert_eq!(msgs[1].content_text(), "GOAL");

    // Delete removes it; a second delete is a benign `false`.
    assert!(client
        .delete(&PromptRef {
            kind: PromptKind::Prepend,
            id: "0001_persona.md".into()
        })
        .await
        .unwrap());
    assert!(!client
        .delete(&PromptRef {
            kind: PromptKind::Prepend,
            id: "0001_persona.md".into()
        })
        .await
        .unwrap());
}

// A traversing id is rejected server-side and surfaces as an Err across the wire —
// the untrusted-input guard survives the hop.
#[tokio::test]
async fn adversarial_prompt_traversal_rejected_over_wire() {
    use agent_core::{PromptEntry, PromptKind, PromptStore};
    let root = tempdir();
    let store = Arc::new(agent_prompt::FilePromptStore::new(
        root.join("context.d"),
        root.join("prompts"),
        "CONFIG SYS",
    ));
    let (dial, _srv) = spawn(Transport::Tcp, agent_grpc::server::prompt_router(store)).await;
    let client = agent_grpc::client::GrpcPrompts::connect(&dial).unwrap();

    let err = client
        .put(PromptEntry {
            kind: PromptKind::Prepend,
            id: "../../evil.md".into(),
            content: "x".into(),
            builtin: false,
            read_only: false,
            order: 0,
            tags: Vec::new(),
            ..Default::default()
        })
        .await;
    assert!(err.is_err(), "traversal must be rejected across the wire");
    assert!(!root.join("evil.md").exists());
}

// A tagged system fragment survives the hop: the `SystemFragment` kind and the
// derived `tags` (dir tag ∪ frontmatter) read back over the wire — the additive
// wire (PROMPT_KIND_SYSTEM_FRAGMENT + PromptEntry.tags) is faithful on TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn system_fragment_tags_roundtrip(#[case] transport: Transport) {
    use agent_core::{PromptEntry, PromptKind, PromptRef, PromptStore};
    let root = tempdir();
    let store = Arc::new(agent_prompt::FilePromptStore::new(
        root.join("context.d"),
        root.join("prompts"),
        "CONFIG SYS",
    ));
    let (dial, _srv) = spawn(transport, agent_grpc::server::prompt_router(store)).await;
    let client = agent_grpc::client::GrpcPrompts::connect(&dial).unwrap();

    client
        .put(PromptEntry {
            kind: PromptKind::SystemFragment,
            id: "review/0001_focus.md".into(),
            content: "---\ntags: [language:rust]\n---\nGROUND IT".into(),
            builtin: false,
            read_only: false,
            order: 0,
            tags: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();

    let e = client
        .get(&PromptRef {
            kind: PromptKind::SystemFragment,
            id: "review/0001_focus.md".into(),
        })
        .await
        .unwrap();
    assert_eq!(e.kind, PromptKind::SystemFragment);
    assert_eq!(
        e.tags,
        vec!["language:rust".to_string(), "mode:review".into()] // sorted
    );

    let frags = client.list(Some(PromptKind::SystemFragment)).await.unwrap();
    assert_eq!(frags.len(), 1);
    assert_eq!(frags[0].id, "review/0001_focus.md");
    assert!(frags[0].tags.contains(&"language:rust".to_string()));
}

// An in-test PromptStore that echoes a single entry verbatim — including the Round-3
// `version` / `source_ref` — so the wire test can prove those additive `PromptEntry`
// fields survive the hop. The file backend always reports 0/"" and cannot exercise them.
struct EchoStore(agent_core::PromptEntry);

#[async_trait::async_trait]
impl agent_core::PromptStore for EchoStore {
    async fn list(
        &self,
        _kind: Option<agent_core::PromptKind>,
    ) -> agent_core::Result<Vec<agent_core::PromptEntry>> {
        Ok(vec![self.0.clone()])
    }
    async fn get(&self, _r: &agent_core::PromptRef) -> agent_core::Result<agent_core::PromptEntry> {
        Ok(self.0.clone())
    }
    async fn put(
        &self,
        entry: agent_core::PromptEntry,
    ) -> agent_core::Result<agent_core::PromptEntry> {
        Ok(entry)
    }
    async fn delete(&self, _r: &agent_core::PromptRef) -> agent_core::Result<bool> {
        Ok(false)
    }
    async fn select(
        &self,
        _ctx: &agent_core::PromptContext,
    ) -> agent_core::Result<Vec<agent_core::PromptEntry>> {
        Ok(Vec::new())
    }
    async fn preview_assembled(
        &self,
        _ctx: &agent_core::PromptContext,
        _goal: &str,
    ) -> agent_core::Result<Vec<agent_core::Message>> {
        Ok(Vec::new())
    }
}

// The Round-3 additive fields (`PromptEntry.version` = 8, `source_ref` = 9) are faithful
// on the wire in both directions and on both transports.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn prompt_version_and_source_ref_roundtrip(#[case] transport: Transport) {
    use agent_core::{PromptEntry, PromptKind, PromptRef, PromptStore};
    let store = Arc::new(EchoStore(PromptEntry {
        kind: PromptKind::System,
        content: "VERSIONED".into(),
        version: 7,
        source_ref: "nixpkgs:opencode@abc123:anthropic.txt".into(),
        ..Default::default()
    }));
    let (dial, _srv) = spawn(transport, agent_grpc::server::prompt_router(store)).await;
    let client = agent_grpc::client::GrpcPrompts::connect(&dial).unwrap();

    // server → client: get returns the stored version + provenance.
    let got = client
        .get(&PromptRef {
            kind: PromptKind::System,
            id: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(got.version, 7, "version survives server→client");
    assert_eq!(
        got.source_ref, "nixpkgs:opencode@abc123:anthropic.txt",
        "provenance survives server→client"
    );

    // client → server → client: the fields the client sends reach the server and back.
    let put = client
        .put(PromptEntry {
            kind: PromptKind::System,
            content: "X".into(),
            version: 3,
            source_ref: "wire:prov".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((put.version, put.source_ref.as_str()), (3, "wire:prov"));
}

// A `ConfigStore` that records the edits it is asked to write, so a persisting
// `SetActivePersonality` can be asserted end-to-end.
#[derive(Clone, Default)]
struct RecordingConfig {
    edits: Arc<std::sync::Mutex<Vec<agent_core::ConfigEdit>>>,
}

#[async_trait::async_trait]
impl agent_core::ConfigStore for RecordingConfig {
    async fn schema(&self) -> agent_core::Result<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn values(&self) -> agent_core::Result<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn validate(
        &self,
        _edits: &[agent_core::ConfigEdit],
    ) -> agent_core::Result<Vec<agent_core::ConfigIssue>> {
        Ok(Vec::new())
    }
    async fn put(
        &self,
        edits: Vec<agent_core::ConfigEdit>,
    ) -> agent_core::Result<Vec<agent_core::ConfigIssue>> {
        self.edits.lock().unwrap().extend(edits);
        Ok(Vec::new())
    }
    async fn status(&self) -> agent_core::Result<agent_core::ConfigStatus> {
        Ok(agent_core::ConfigStatus {
            restart_required: false,
            pending: Vec::new(),
            loaded_hash: String::new(),
            ondisk_hash: String::new(),
        })
    }
}

// The active-personality control roundtrips (docs/design/prompts/10-portal-selector.md):
// get/set the live head base over the wire, closed-set validation surfaces as an Err,
// empty selects the default, and a persisting set writes `[agent] personality` through
// the config store. Runs on TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn active_personality_roundtrips(#[case] transport: Transport) {
    let root = tempdir();
    let store = Arc::new(agent_prompt::FilePromptStore::new(
        root.join("context.d"),
        root.join("prompts"),
        "CONFIG SYS",
    ));
    let cell = Arc::new(agent_prompt::ActivePersonality::new(
        root.join("prompts").to_str().unwrap(),
        "",
        "CONFIG SYS",
    ));
    let cfg = RecordingConfig::default();
    let recorded = cfg.edits.clone();
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::PromptSvc::new(store)
            .with_active(Some(cell))
            .with_config(Some(Arc::new(cfg)))
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcPrompts::connect(&dial).unwrap();

    // Seeded empty ⇒ default.
    assert_eq!(client.get_active_personality().await.unwrap(), "");

    // positive_set_then_get_active: a live switch (no persist) roundtrips the id.
    assert_eq!(
        client.set_active_personality("codex", false).await.unwrap(),
        "codex"
    );
    assert_eq!(client.get_active_personality().await.unwrap(), "codex");
    assert!(
        recorded.lock().unwrap().is_empty(),
        "no persist ⇒ no config write"
    );

    // negative_unknown_id_rejected: rejected across the wire; active unchanged.
    assert!(client.set_active_personality("nope", false).await.is_err());
    assert_eq!(client.get_active_personality().await.unwrap(), "codex");

    // adversarial_hostile_active_id: a traversal id is rejected, not used as a path.
    assert!(client
        .set_active_personality("../../etc", false)
        .await
        .is_err());
    assert_eq!(client.get_active_personality().await.unwrap(), "codex");

    // boundary_empty_id_selects_default.
    assert_eq!(client.set_active_personality("", false).await.unwrap(), "");

    // persist=true writes [agent] personality through the config store.
    assert_eq!(
        client.set_active_personality("pi", true).await.unwrap(),
        "pi"
    );
    let edits = recorded.lock().unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].path, "agent.personality");
    assert_eq!(edits[0].value, Some(serde_json::json!("pi")));
}

// The `Select(PromptContext)` RPC and preview-by-context survive the hop: a Review
// context selects the review fragment and folds it into the previewed system message,
// while an unrelated context selects nothing. Runs on TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn prompt_select_and_preview_by_context_roundtrip(#[case] transport: Transport) {
    use agent_core::{PromptContext, PromptEntry, PromptKind, PromptStore};
    let root = tempdir();
    let store = Arc::new(agent_prompt::FilePromptStore::new(
        root.join("context.d"),
        root.join("prompts"),
        "CONFIG SYS",
    ));
    let (dial, _srv) = spawn(transport, agent_grpc::server::prompt_router(store)).await;
    let client = agent_grpc::client::GrpcPrompts::connect(&dial).unwrap();

    client
        .put(PromptEntry {
            kind: PromptKind::SystemFragment,
            id: "review/0001_focus.md".into(),
            content: "GROUND EVERY COMMENT".into(),
            builtin: false,
            read_only: false,
            order: 0,
            tags: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Select for the Review context returns the fragment as a full entry.
    let review = PromptContext::new().with_tag("mode:review");
    let sel = client.select(&review).await.unwrap();
    assert_eq!(sel.len(), 1);
    assert_eq!(sel[0].id, "review/0001_focus.md");
    assert_eq!(sel[0].kind, PromptKind::SystemFragment);

    // An unrelated context selects nothing.
    let sel = client
        .select(&PromptContext::new().with_tag("mode:debug"))
        .await
        .unwrap();
    assert!(sel.is_empty());

    // Preview-by-context folds the selected fragment in at index 1.
    let msgs = client.preview_assembled(&review, "GOAL").await.unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[1].content_text(), "GROUND EVERY COMMENT");
    assert_eq!(msgs[2].content_text(), "GOAL");
}

// ---------------------------------------------------------------------------
// MetricsProxy (docs/design/portal) — PromQL over gRPC, via a double
// ---------------------------------------------------------------------------

// A canned proxy (no real Prometheus in the sandbox): echoes a fixed vector for a
// normal query and an error shape for the query carrying "boom", so the round-trip
// asserts labels + samples + the class-only error survive the hop on TCP and UDS.
struct StaticMetricsProxy;

#[async_trait]
impl agent_core::MetricsProxy for StaticMetricsProxy {
    async fn query(&self, q: &agent_core::PromQuery) -> agent_core::Result<agent_core::PromResult> {
        if q.query.contains("boom") {
            return Ok(agent_core::PromResult {
                error: "upstream error (bad_data)".into(),
                ..Default::default()
            });
        }
        let mut labels = std::collections::HashMap::new();
        labels.insert("job".to_string(), "agent".to_string());
        Ok(agent_core::PromResult {
            result_type: "vector".into(),
            series: vec![agent_core::PromSeries {
                labels,
                samples: vec![agent_core::PromSample {
                    t_unix_ms: 1_700_000_000_000,
                    value: 42.0,
                }],
            }],
            error: String::new(),
        })
    }

    async fn query_range(
        &self,
        _q: &agent_core::PromRangeQuery,
    ) -> agent_core::Result<agent_core::PromResult> {
        Ok(agent_core::PromResult {
            result_type: "matrix".into(),
            series: vec![agent_core::PromSeries {
                labels: Default::default(),
                samples: vec![
                    agent_core::PromSample {
                        t_unix_ms: 1000,
                        value: 1.0,
                    },
                    agent_core::PromSample {
                        t_unix_ms: 2000,
                        value: 2.0,
                    },
                ],
            }],
            error: String::new(),
        })
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn metrics_proxy_roundtrips(#[case] transport: Transport) {
    use agent_core::{MetricsProxy, PromQuery, PromRangeQuery};
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::metrics_proxy_router(Arc::new(StaticMetricsProxy)),
    )
    .await;
    let client = agent_grpc::client::GrpcMetricsProxy::connect(&dial).unwrap();

    // A vector result: labels + sample survive the hop.
    let r = client
        .query(&PromQuery {
            query: "up".into(),
            time_unix_ms: Some(1_700_000_000_000),
        })
        .await
        .unwrap();
    assert_eq!(r.result_type, "vector");
    assert_eq!(r.series[0].labels.get("job").unwrap(), "agent");
    assert_eq!(r.series[0].samples[0].value, 42.0);
    assert!(r.error.is_empty());

    // A range result: multiple samples survive.
    let rr = client
        .query_range(&PromRangeQuery {
            query: "rate(x[5m])".into(),
            start_unix_ms: 1000,
            end_unix_ms: 2000,
            step_secs: 15,
        })
        .await
        .unwrap();
    assert_eq!(rr.result_type, "matrix");
    assert_eq!(rr.series[0].samples.len(), 2);

    // A class-only error survives without a raw body.
    let err = client
        .query(&PromQuery {
            query: "boom".into(),
            time_unix_ms: None,
        })
        .await
        .unwrap();
    assert_eq!(err.error, "upstream error (bad_data)");
    assert!(err.series.is_empty());
}

// ---------------------------------------------------------------------------
// AgentSession observation (docs/design/portal) — stream + snapshot, via a double
// ---------------------------------------------------------------------------

// A canned session source: a fixed snapshot + a short scripted event stream, so the
// round-trip asserts the leading snapshot event, the oneof mapping, and the Snapshot
// RPC survive the hop on TCP and UDS.
struct FakeSession;

impl agent_core::SessionSource for FakeSession {
    fn snapshot(&self) -> agent_core::StatusSnapshot {
        agent_core::StatusSnapshot {
            current_mode: "debug".into(),
            context_tokens: 42,
            context_window: 8192,
            context_messages: 5,
            active: true,
        }
    }
    fn subscribe(&self) -> agent_core::SessionEventStream {
        let events = vec![
            agent_core::SessionEvent::IterationStart { iter: 1 },
            agent_core::SessionEvent::TokenDelta { text: "hi".into() },
            agent_core::SessionEvent::RunFinished { ok: true },
        ];
        Box::pin(futures_util::stream::iter(events))
    }
}

// A registry holding one named session, so the round-trip exercises the `session_id`
// selector added in multi-session increment 03b (hazard B): an empty selector
// resolves the sole session, an unknown id is NOT_FOUND, a malformed one is rejected.
struct OneSessionRegistry {
    id: String,
    source: Arc<dyn agent_core::SessionSource>,
}

impl agent_core::SessionSourceRegistry for OneSessionRegistry {
    fn source(&self, session_id: &str) -> Option<Arc<dyn agent_core::SessionSource>> {
        (session_id == self.id).then(|| self.source.clone())
    }
    fn sole_source(&self) -> Option<Arc<dyn agent_core::SessionSource>> {
        Some(self.source.clone())
    }
    fn live_session_ids(&self) -> Vec<String> {
        vec![self.id.clone()]
    }
}

fn one_session_registry() -> Arc<dyn agent_core::SessionSourceRegistry> {
    Arc::new(OneSessionRegistry {
        id: "sess-1".into(),
        source: Arc::new(FakeSession),
    })
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn agent_session_stream_and_snapshot_roundtrip(#[case] transport: Transport) {
    use agent_proto::pb;
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::agent_session_router(one_session_registry()),
    )
    .await;
    let channel = dial.connect_lazy().unwrap();
    let mut client = pb::agent_session_service_client::AgentSessionServiceClient::new(channel);

    // Snapshot RPC: current state survives the hop (empty selector → sole session).
    let snap = client
        .snapshot(pb::SnapshotRequest {
            session_id: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(snap.current_mode, "debug");
    assert_eq!(snap.context_tokens, 42);
    assert!(snap.active);

    // The `session_id` selector survives the hop: naming the live session resolves it.
    let by_id = client
        .snapshot(pb::SnapshotRequest {
            session_id: "sess-1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(by_id.current_mode, "debug");

    // Adversarial / miss cases: an unknown id is NOT_FOUND, a malformed one (path
    // traversal) is rejected as INVALID_ARGUMENT before any lookup.
    let unknown = client
        .snapshot(pb::SnapshotRequest {
            session_id: "ghost".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    let malformed = client
        .snapshot(pb::SnapshotRequest {
            session_id: "../../etc/passwd".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(malformed.code(), tonic::Code::InvalidArgument);

    // Subscribe: the first event is the status snapshot, then the scripted tail.
    let mut stream = client
        .subscribe(pb::SubscribeRequest {
            session_id: String::new(),
        })
        .await
        .unwrap()
        .into_inner();

    let mut kinds: Vec<&'static str> = Vec::new();
    while let Some(ev) = stream.message().await.unwrap() {
        match ev.kind.unwrap() {
            pb::session_event::Kind::StatusSnapshot(s) => {
                assert_eq!(s.current_mode, "debug");
                kinds.push("snapshot");
            }
            pb::session_event::Kind::Iteration(i) => {
                assert_eq!(i.iter, 1);
                kinds.push("iteration");
            }
            pb::session_event::Kind::Token(t) => {
                assert_eq!(t.text, "hi");
                kinds.push("token");
            }
            pb::session_event::Kind::RunFinished(f) => {
                assert!(f.ok);
                kinds.push("run_finished");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert_eq!(
        kinds,
        vec!["snapshot", "iteration", "token", "run_finished"]
    );
}

// ---------------------------------------------------------------------------
// Provider registry (model-router 03)
// ---------------------------------------------------------------------------

fn registry_card(id: &str) -> agent_core::Upstream {
    agent_core::Upstream {
        id: id.into(),
        kind: "openai-compat".into(),
        enabled: true,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "m".into(),
        api_key_ref: "env:TEST_KEY".into(),
        context_window: 128_000,
        supports_tools: true,
        tags: vec!["reasoning".into()],
        tier: Some(agent_core::PoolTier::Heavy),
        ..Default::default()
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test(flavor = "multi_thread")]
async fn provider_registry_crud_policy_and_route_roundtrip(#[case] transport: Transport) {
    use agent_core::ProviderRegistry;
    let store = Arc::new(agent_registry::MemoryRegistry::empty());
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::provider_registry_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcRegistry::connect(&dial).unwrap();

    // Put → Get round-trips the full card (including the key REFERENCE, which
    // must survive verbatim — it is a pointer, never a secret).
    let stored = client.put(registry_card("kimi")).await.expect("put");
    assert_eq!(stored, registry_card("kimi"));
    assert_eq!(
        client.get("kimi").await.expect("get"),
        registry_card("kimi")
    );
    client.put(registry_card("glm")).await.expect("put glm");
    assert_eq!(client.list().await.expect("list").len(), 2);

    // Policy round-trips; the Route introspection answers over the wire.
    let policy = agent_core::RoutePolicySpec {
        rules: vec![agent_core::RouteRuleSpec {
            match_: agent_core::RouteMatchSpec {
                role: Some(agent_core::RouteRole::Judge),
                ..Default::default()
            },
            prefer: agent_core::RoutePreferSpec {
                upstreams: vec!["glm".into()],
                ..Default::default()
            },
        }],
        ..Default::default()
    };
    let stored = client.put_policy(policy.clone()).await.expect("put_policy");
    assert_eq!(stored, policy);
    assert_eq!(client.get_policy().await.expect("get_policy"), policy);
    let d = client
        .route(&agent_core::RouteHint {
            role: Some(agent_core::RouteRole::Judge),
            ..Default::default()
        })
        .await
        .expect("route");
    assert_eq!(d.chosen, "glm");
    assert_eq!(d.rule, "rule0");

    // Enable(false) drops it from health but keeps the definition.
    assert!(!client.enable("glm", false).await.expect("disable").enabled);
    let health = client.health().await.expect("health");
    assert!(health.iter().all(|h| h.id != "glm"));
    assert_eq!(client.list().await.expect("list").len(), 2);

    // Delete: true, then false (absent ≠ error).
    assert!(client.delete("glm").await.expect("delete"));
    assert!(!client.delete("glm").await.expect("re-delete"));
}

#[tokio::test(flavor = "multi_thread")]
async fn adversarial_registry_hostile_input_rejected_over_wire() {
    use agent_core::ProviderRegistry;
    let store = Arc::new(agent_registry::MemoryRegistry::empty());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::provider_registry_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcRegistry::connect(&dial).unwrap();
    client.put(registry_card("ok")).await.expect("seed");

    // A traversal id is InvalidArgument at the server — for every entry point.
    for id in ["../../etc/passwd", "a/b", "-rf"] {
        assert!(client.get(id).await.is_err(), "get {id:?}");
        assert!(client.delete(id).await.is_err(), "delete {id:?}");
        let mut bad = registry_card("ok");
        bad.id = id.into();
        assert!(client.put(bad).await.is_err(), "put {id:?}");
    }
    // A raw secret in api_key_ref is rejected AND never echoed in the status.
    let mut secret = registry_card("s");
    secret.api_key_ref = "sk-live-supersecret".into();
    let err = client.put(secret).await.expect_err("raw key rejected");
    assert!(
        !err.to_string().contains("supersecret"),
        "status must not echo the value: {err}"
    );
    // Unknown id → the not-found contract survives the wire.
    let err = client.get("ghost").await.expect_err("unknown id");
    assert!(err.to_string().contains("not found"), "{err}");
    // A hostile card is clamped at the seam (numbers), not stored hostile.
    let mut evil = registry_card("evil");
    evil.input_cost = f32::NAN;
    evil.context_window = u32::MAX;
    let stored = client.put(evil).await.expect("clamped, stored");
    assert_eq!(stored.input_cost, 0.0);
    assert_eq!(stored.context_window, agent_core::MAX_ROUTE_MIN_CONTEXT);
    // The fleet is intact after all the rejected attempts.
    assert_eq!(client.list().await.expect("list").len(), 2);
}

// ---------------------------------------------------------------------------
// Config (docs/design/portal) — the `ConfigStore` seam over the wire.
//
// These assert WIRE FIDELITY (the ConfigEdit / ConfigIssue / ConfigStatus
// conversions + both transports) against a mock store. The real
// `FileConfigStore` — schema generation, comment-preserving write-back, secret
// masking, drift — is covered by agent-runtime's own tests (BE-1).
// ---------------------------------------------------------------------------

struct MockConfigStore;

#[async_trait]
impl agent_core::ConfigStore for MockConfigStore {
    async fn schema(&self) -> agent_core::Result<serde_json::Value> {
        Ok(serde_json::json!({
            "type": "object",
            "properties": { "agent": { "type": "object" } }
        }))
    }
    async fn values(&self) -> agent_core::Result<serde_json::Value> {
        // A secret field the store has already masked to empty.
        Ok(serde_json::json!({
            "agent": { "provider": "openai-compat" },
            "provider": { "api_key": "" }
        }))
    }
    async fn validate(
        &self,
        edits: &[agent_core::ConfigEdit],
    ) -> agent_core::Result<Vec<agent_core::ConfigIssue>> {
        Ok(edits
            .iter()
            .filter(|e| e.path == "agent.context")
            .map(|e| agent_core::ConfigIssue {
                path: e.path.clone(),
                code: agent_core::ConfigIssueCode::BadEnum,
                detail: "not a known context strategy".into(),
            })
            .collect())
    }
    async fn put(
        &self,
        edits: Vec<agent_core::ConfigEdit>,
    ) -> agent_core::Result<Vec<agent_core::ConfigIssue>> {
        // Anything outside `agent.*` is an unknown path (rejected, nothing written).
        Ok(edits
            .iter()
            .filter(|e| !e.path.starts_with("agent."))
            .map(|e| agent_core::ConfigIssue {
                path: e.path.clone(),
                code: agent_core::ConfigIssueCode::UnknownPath,
                detail: "no such field".into(),
            })
            .collect())
    }
    async fn status(&self) -> agent_core::Result<agent_core::ConfigStatus> {
        Ok(agent_core::ConfigStatus {
            restart_required: true,
            pending: vec![agent_core::ConfigEdit {
                path: "agent.max_iterations".into(),
                value: Some(serde_json::json!(30)),
            }],
            loaded_hash: "aaaa".into(),
            ondisk_hash: "bbbb".into(),
        })
    }
}

fn config_edit(path: &str, value: Option<serde_json::Value>) -> pb::ConfigEdit {
    pb::ConfigEdit::from(agent_core::ConfigEdit {
        path: path.to_string(),
        value,
    })
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn config_get_schema_and_values_roundtrip(#[case] transport: Transport) {
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::config_router(Arc::new(MockConfigStore)),
    )
    .await;
    let mut client =
        pb::config_service_client::ConfigServiceClient::new(dial.connect_lazy().unwrap());

    let schema: serde_json::Value = client
        .get_schema(pb::GetSchemaRequest {})
        .await
        .unwrap()
        .into_inner()
        .schema
        .unwrap()
        .try_into()
        .unwrap();
    assert!(schema.get("properties").is_some(), "schema is an object");

    let values: serde_json::Value = client
        .get_values(pb::GetValuesRequest {})
        .await
        .unwrap()
        .into_inner()
        .values
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(values["agent"]["provider"], "openai-compat");
    // The secret is present but masked (never echoed with a value).
    assert_eq!(values["provider"]["api_key"], "");
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn config_validate_flags_bad_enum(#[case] transport: Transport) {
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::config_router(Arc::new(MockConfigStore)),
    )
    .await;
    let mut client =
        pb::config_service_client::ConfigServiceClient::new(dial.connect_lazy().unwrap());

    let resp = client
        .validate(pb::ValidateConfigRequest {
            edits: vec![config_edit(
                "agent.context",
                Some(serde_json::json!("bogus")),
            )],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.issues.len(), 1);
    assert_eq!(resp.issues[0].path, "agent.context");
    assert_eq!(resp.issues[0].code, "bad_enum");
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn config_put_good_edit_requires_restart(#[case] transport: Transport) {
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::config_router(Arc::new(MockConfigStore)),
    )
    .await;
    let mut client =
        pb::config_service_client::ConfigServiceClient::new(dial.connect_lazy().unwrap());

    let resp = client
        .put(pb::PutConfigRequest {
            edits: vec![config_edit(
                "agent.max_iterations",
                Some(serde_json::json!(30)),
            )],
        })
        .await
        .unwrap()
        .into_inner();
    assert!(resp.issues.is_empty(), "a good edit has no issues");
    assert!(
        resp.restart_required,
        "a written edit needs a restart to apply"
    );
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn adversarial_config_put_unknown_path_rejected(#[case] transport: Transport) {
    let (dial, _srv) = spawn(
        transport,
        agent_grpc::server::config_router(Arc::new(MockConfigStore)),
    )
    .await;
    let mut client =
        pb::config_service_client::ConfigServiceClient::new(dial.connect_lazy().unwrap());

    let resp = client
        .put(pb::PutConfigRequest {
            edits: vec![config_edit(
                "../../etc/passwd",
                Some(serde_json::json!("x")),
            )],
        })
        .await
        .unwrap()
        .into_inner();
    // A hostile path comes back as a typed issue, not an RPC error or a panic —
    // and nothing is applied, so no restart is required.
    assert_eq!(resp.issues.len(), 1);
    assert_eq!(resp.issues[0].code, "unknown_path");
    assert!(!resp.restart_required);
}

#[tokio::test]
async fn config_status_roundtrips_pending_edit() {
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::config_router(Arc::new(MockConfigStore)),
    )
    .await;
    let mut client =
        pb::config_service_client::ConfigServiceClient::new(dial.connect_lazy().unwrap());

    let status = client
        .status(pb::ConfigStatusRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(status.restart_required);
    assert_eq!(status.pending.len(), 1);
    assert_eq!(status.pending[0].path, "agent.max_iterations");
    // The pending edit's JSON value survives the core→pb ConfigEdit conversion.
    let v: serde_json::Value = status.pending[0].value.clone().unwrap().try_into().unwrap();
    assert_eq!(v, serde_json::json!(30));
}

// ---------------------------------------------------------------------------
// C29 (multi-tenancy): the ConfigService operator-config write guard closes the
// `[auth] mode = "none"` gap over the wire. With `tenant_scoped(true)` and no auth
// layer in front (so no verified principal — the default single-tenant transport),
// a `Put` carrying a non-operator tenant identity is denied AND nothing is written;
// the operator (no identity / `local`) still writes. `record_put` proves the store
// was reached only when allowed.
// ---------------------------------------------------------------------------

/// A `ConfigStore` double that records whether `put` was invoked — so a barred
/// write can be proven to touch nothing.
struct RecordingConfigStore {
    put_called: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl agent_core::ConfigStore for RecordingConfigStore {
    async fn schema(&self) -> agent_core::Result<serde_json::Value> {
        Ok(serde_json::json!({ "type": "object" }))
    }
    async fn values(&self) -> agent_core::Result<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn validate(
        &self,
        _edits: &[agent_core::ConfigEdit],
    ) -> agent_core::Result<Vec<agent_core::ConfigIssue>> {
        Ok(vec![])
    }
    async fn put(
        &self,
        _edits: Vec<agent_core::ConfigEdit>,
    ) -> agent_core::Result<Vec<agent_core::ConfigIssue>> {
        self.put_called
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![]) // a clean write
    }
    async fn status(&self) -> agent_core::Result<agent_core::ConfigStatus> {
        Ok(agent_core::ConfigStatus {
            restart_required: false,
            pending: vec![],
            loaded_hash: String::new(),
            ondisk_hash: String::new(),
        })
    }
}

#[rstest]
// adversarial: a tenant caller's Put is refused AND nothing is written.
#[case::adversarial_mode_none_tenant_put_denied_writes_nothing(Some("acme"), true)]
// positive: the operator CLI (no identity) still writes.
#[case::positive_operator_no_identity_put_succeeds(None, false)]
// negative: the explicit `local` operator still writes.
#[case::negative_local_identity_put_succeeds(Some("local"), false)]
#[tokio::test]
async fn c29_config_put_operator_guard(#[case] user: Option<&str>, #[case] expect_denied: bool) {
    let put_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let store = Arc::new(RecordingConfigStore {
        put_called: put_called.clone(),
    });
    // `tenant_scoped(true)` + a bare server (no auth layer ⇒ no verified principal).
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ConfigSvc::new(store)
            .tenant_scoped(true)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let mut client =
        pb::config_service_client::ConfigServiceClient::new(dial.connect_lazy().unwrap());

    let mut req = tonic::Request::new(pb::PutConfigRequest {
        edits: vec![config_edit(
            "agent.max_iterations",
            Some(serde_json::json!(30)),
        )],
    });
    if let Some(u) = user {
        req.metadata_mut()
            .insert("x-agent-user-id", u.parse().expect("ascii metadata"));
    }
    let result = client.put(req).await;

    if expect_denied {
        let err = result.expect_err("a tenant caller must be denied the operator-config write");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        // Opaque: the denial names neither the tenant, action, nor resource.
        for leaked in ["acme", "write", "config", "tenant"] {
            assert!(
                !err.message().contains(leaked),
                "leaked `{leaked}`: {}",
                err.message()
            );
        }
        assert!(
            !put_called.load(std::sync::atomic::Ordering::SeqCst),
            "a barred Put must write nothing"
        );
    } else {
        result
            .expect("the operator write must succeed")
            .into_inner();
        assert!(
            put_called.load(std::sync::atomic::Ordering::SeqCst),
            "an allowed Put must reach the store"
        );
    }
}

// ---- review-fleet C3: ReviewFleetService over the wire (docs/design/review-fleet) ----

/// A helper roster row carrying a `token_ref` **reference** (never a secret).
fn fleet_row(id: &str, token_ref: &str, enabled: bool) -> agent_core::FleetSession {
    agent_core::FleetSession {
        id: id.into(),
        user: "acme".into(),
        repo: "acme__web".into(),
        backend: "github".into(),
        base_url: "https://api.github.com".into(),
        token_ref: token_ref.into(),
        skill: "code-review".into(),
        poll_secs: 600,
        enabled,
        // A persisted forge-card reference (config C36 / D1b) rides the wire verbatim.
        forge_id: "gh-cloud".into(),
        transport_id: "slack-primary".into(),
        ..Default::default()
    }
}

// A put→get→list→set_enabled→delete cycle survives the hop; an over-max
// `poll_secs` is clamped on `put`, and a second delete is a benign `false`. The
// same assertions run over TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn fleet_crud_roundtrips(#[case] transport: Transport) {
    use agent_core::FleetRegistry;
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(transport, agent_grpc::server::review_fleet_router(store)).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    // Put clamps an over-max poll interval; the returned row shows the clamp.
    let mut row = fleet_row("web", "env:ACME_GH_TOKEN", true);
    row.poll_secs = u64::MAX;
    let stored = client.put(row).await.unwrap();
    assert_eq!(stored.poll_secs, agent_core::MAX_FLEET_POLL_SECS);
    assert_eq!(stored.id, "web");

    // Get and List read the row back; the token_ref rides as the reference.
    let got = client.get("web").await.unwrap();
    assert_eq!(got.token_ref, "env:ACME_GH_TOKEN");
    let list = client.list().await.unwrap();
    assert_eq!(list.len(), 1);

    // set_enabled toggles and returns the updated row.
    let off = client.set_enabled("web", false).await.unwrap();
    assert!(!off.enabled);

    // Delete removes it; a second delete is a benign `false`, not an error.
    assert!(client.delete("web").await.unwrap());
    assert!(!client.delete("web").await.unwrap());
}

// The control plane never resolves a token: a row put with an `env:`/`file:`
// reference reads back as the *reference*, and the reply bytes never contain the
// secret the reference names. (There is no auth layer — the reference is all the
// wire ever carries; docs/design/review-fleet + CLAUDE.md "the model is untrusted".)
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn adversarial_fleet_control_plane_never_returns_token(#[case] transport: Transport) {
    use agent_core::FleetRegistry;
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(transport, agent_grpc::server::review_fleet_router(store)).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    client
        .put(fleet_row("web", "env:ACME_GH_TOKEN", true))
        .await
        .unwrap();

    // Neither Get nor List ever echoes a resolved secret — only the reference.
    let got = client.get("web").await.unwrap();
    assert_eq!(got.token_ref, "env:ACME_GH_TOKEN");
    let list = client.list().await.unwrap();
    assert_eq!(list[0].token_ref, "env:ACME_GH_TOKEN");
    // Belt-and-braces: nothing in the row looks like a resolved token value.
    let blob = format!("{got:?}{:?}", list[0]);
    assert!(
        !blob.contains("ghp_") && !blob.contains("glpat-"),
        "a resolved token must never cross the control plane: {blob}"
    );
}

// A traversing / raw-secret row is rejected server-side and surfaces as an Err
// across the wire — the untrusted-input guards survive the hop.
#[rstest]
#[case::traversal_id("../../etc", "env:TOK")]
#[case::separator_id("a/b", "env:TOK")]
#[case::raw_token("web", "ghp_deadbeefdeadbeefdeadbeef")]
#[tokio::test]
async fn adversarial_fleet_bad_row_rejected_over_wire(#[case] id: &str, #[case] token_ref: &str) {
    use agent_core::FleetRegistry;
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let err = client.put(fleet_row(id, token_ref, true)).await;
    assert!(
        err.is_err(),
        "a bad row (id={id:?}, token_ref={token_ref:?}) must be rejected across the wire"
    );
}

// An unknown-id `get` maps to `NotFound` across the wire — the seam's `not found`
// contract survives the hop (a chained grpc→grpc roster still sees NotFound).
#[tokio::test]
async fn negative_fleet_get_unknown_is_not_found_over_wire() {
    use agent_core::FleetRegistry;
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let err = client.get("nope").await.unwrap_err();
    assert!(
        matches!(err, agent_core::Error::Fleet(m) if m.starts_with("not found")),
        "unknown id must map back to a `not found` Fleet error"
    );
}

// A recording repo indexer (the fleet indexer's role, for the wire test): records each
// rebuild asked for and answers a preset outcome.
struct RecordingIndexer {
    reply: agent_core::ReindexOutcome,
    seen: std::sync::Mutex<Vec<(String, String)>>,
}
#[async_trait::async_trait]
impl agent_core::FleetIndexer for RecordingIndexer {
    fn enqueue(&self, _tenant: &str, _row: &agent_core::FleetSession) {}
    async fn status(
        &self,
        _row: &agent_core::FleetSession,
    ) -> Option<agent_core::FleetIndexStatus> {
        None
    }
    fn reindex(&self, tenant: &str, row: &agent_core::FleetSession) -> agent_core::ReindexOutcome {
        self.seen
            .lock()
            .unwrap()
            .push((tenant.to_string(), row.id.clone()));
        self.reply
    }
    fn base_moved(&self, _tenant: &str, _row: &agent_core::FleetSession) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy)]
enum ReindexWire {
    Indexer(agent_core::ReindexOutcome),
    NoIndexer,
}

// Reindex over the wire: the indexer's answer (retry hint included) survives the hop,
// and each refusal maps back to an error with nothing queued.
#[rstest]
#[case::positive_queued_tcp(
    "queued, over TCP",
    Transport::Tcp,
    ReindexWire::Indexer(agent_core::ReindexOutcome::Queued),
    "web",
    true,
    Some(agent_core::ReindexOutcome::Queued)
)]
#[case::positive_queued_uds(
    "queued, over UDS",
    Transport::Uds,
    ReindexWire::Indexer(agent_core::ReindexOutcome::Queued),
    "web",
    true,
    Some(agent_core::ReindexOutcome::Queued)
)]
#[case::boundary_too_soon_hint("too_soon keeps its retry hint", Transport::Tcp, ReindexWire::Indexer(agent_core::ReindexOutcome::TooSoon { retry_after_secs: 42 }), "web", true, Some(agent_core::ReindexOutcome::TooSoon { retry_after_secs: 42 }))]
#[case::corner_busy(
    "busy reads back as busy",
    Transport::Tcp,
    ReindexWire::Indexer(agent_core::ReindexOutcome::Busy),
    "web",
    true,
    Some(agent_core::ReindexOutcome::Busy)
)]
#[case::negative_no_indexer(
    "no indexer: an error, not a silent no-op",
    Transport::Tcp,
    ReindexWire::NoIndexer,
    "web",
    true,
    None
)]
#[case::negative_disabled_row(
    "a disabled row is refused",
    Transport::Tcp,
    ReindexWire::Indexer(agent_core::ReindexOutcome::Queued),
    "web",
    false,
    None
)]
#[case::adversarial_unknown_id(
    "an id not in the roster is refused",
    Transport::Tcp,
    ReindexWire::Indexer(agent_core::ReindexOutcome::Queued),
    "../web",
    true,
    None
)]
#[tokio::test]
async fn fleet_reindex_roundtrips(
    #[case] description: &str,
    #[case] transport: Transport,
    #[case] wired: ReindexWire,
    #[case] id: &str,
    #[case] enabled: bool,
    #[case] expected: Option<agent_core::ReindexOutcome>,
) {
    use agent_core::FleetRegistry;
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    store
        .put(fleet_row("web", "env:ACME_GH_TOKEN", enabled))
        .await
        .unwrap();
    let mut svc = agent_grpc::server::ReviewFleetSvc::new(store);
    let indexer = Arc::new(RecordingIndexer {
        reply: match wired {
            ReindexWire::Indexer(r) => r,
            ReindexWire::NoIndexer => agent_core::ReindexOutcome::Queued,
        },
        seen: std::sync::Mutex::new(Vec::new()),
    });
    if matches!(wired, ReindexWire::Indexer(_)) {
        svc = svc.with_indexer(indexer.clone() as Arc<dyn agent_core::FleetIndexer>);
    }
    let router = tonic::transport::Server::builder().add_service(svc.into_server());
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let got = client.reindex(id).await;
    assert_eq!(
        got.as_ref().ok().copied(),
        expected,
        "{description}: {got:?}"
    );
    let seen = indexer.seen.lock().unwrap().clone();
    if expected.is_some() {
        assert_eq!(seen.len(), 1, "{description}: queued once");
        assert_eq!(seen[0].1, "web", "{description}");
    } else {
        assert!(seen.is_empty(), "{description}: nothing queued");
    }
}

// A recording trigger sink (the orchestrator's role, for the wire test): records every
// enqueued trigger and returns a preset outcome, so a test can prove `ReviewNow` reaches
// the sink across the hop and reports accepted/coalesced faithfully.
struct RecordingSink {
    outcome: agent_core::TriggerOutcome,
    seen: std::sync::Mutex<Vec<agent_core::FleetTrigger>>,
}
impl agent_core::TriggerSink for RecordingSink {
    fn enqueue(&self, trigger: agent_core::FleetTrigger) -> agent_core::TriggerOutcome {
        self.seen.lock().unwrap().push(trigger);
        self.outcome
    }
}

// ReviewNow reaches the orchestrator's sink over the wire and reports its outcome; the
// (session_id, pr_number) survive the hop. Runs over TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn fleet_review_now_reaches_the_sink(#[case] transport: Transport) {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let sink = Arc::new(RecordingSink {
        outcome: agent_core::TriggerOutcome::Accepted,
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_triggers(sink.clone() as Arc<dyn agent_core::TriggerSink>)
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    assert!(client.review_now("web", 42).await.unwrap(), "accepted");
    assert!(
        client.review_now_with("web", 43, true).await.unwrap(),
        "forced accepted"
    );
    let seen = sink.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].session_id, "web");
    assert_eq!(seen[0].pr_number, 42);
    // `force` survives the hop, and a plain ReviewNow never forces.
    assert!(!seen[0].force, "plain ReviewNow is not forced");
    assert_eq!((seen[1].pr_number, seen[1].force), (43, true));
    // No auth on this server ⇒ no verified caller to attribute (S19).
    assert!(
        seen[0].requested_by.is_empty(),
        "{:?}",
        seen[0].requested_by
    );
}

// A coalesced trigger reports `accepted = false` (folded into a pending/in-flight one) —
// not an error, so a caller can distinguish "queued" from "already pending".
#[tokio::test]
async fn fleet_review_now_reports_coalesced() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let sink = Arc::new(RecordingSink {
        outcome: agent_core::TriggerOutcome::Coalesced,
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_triggers(sink as Arc<dyn agent_core::TriggerSink>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert!(
        !client.review_now("web", 1).await.unwrap(),
        "coalesced ⇒ accepted:false, not an error"
    );
}

// A fake PreflightProvider returning a fixed report, so the Preflight round trip is
// exercised with no real probes or network.
struct FakePreflight(agent_core::DoctorReport);
#[async_trait::async_trait]
impl agent_core::PreflightProvider for FakePreflight {
    async fn preflight(&self) -> agent_core::DoctorReport {
        self.0.clone()
    }
}

// Preflight runs the process's probe set and the report survives the hop: the gate
// (`ok`), the probe order, and each outcome's status/detail/latency round-trip. Over
// TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn fleet_preflight_round_trips_the_report(#[case] transport: Transport) {
    use agent_core::{ProbeOutcome, ProbeStatus};
    let report = agent_core::DoctorReport {
        probes: vec![
            ProbeOutcome::new("config", ProbeStatus::Ok, "provider=openai-compat", 0),
            ProbeOutcome::new("clickhouse", ProbeStatus::Skipped, "telemetry disabled", 0),
            ProbeOutcome::new(
                "provider-reach",
                ProbeStatus::Warn,
                "unexpected http 404",
                7,
            ),
        ],
    };
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_preflight(
                Arc::new(FakePreflight(report)) as Arc<dyn agent_core::PreflightProvider>
            )
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let got = client.preflight().await.unwrap();
    // Warn does not fail the gate.
    assert!(got.ok(), "warn/skip do not fail the gate");
    let names: Vec<&str> = got.probes.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["config", "clickhouse", "provider-reach"]);
    assert_eq!(got.probes[1].status, ProbeStatus::Skipped);
    assert_eq!(got.probes[2].status, ProbeStatus::Warn);
    assert_eq!(got.probes[2].latency_ms, 7);
    assert_eq!(got.probes[2].detail, "unexpected http 404");
}

// A failing probe crosses the wire as a failed gate (`ok == false`).
#[tokio::test]
async fn fleet_preflight_failed_probe_fails_the_gate() {
    use agent_core::{ProbeOutcome, ProbeStatus};
    let report = agent_core::DoctorReport {
        probes: vec![ProbeOutcome::new(
            "clickhouse",
            ProbeStatus::Fail,
            "connection refused",
            3,
        )],
    };
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_preflight(
                Arc::new(FakePreflight(report)) as Arc<dyn agent_core::PreflightProvider>
            )
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let got = client.preflight().await.unwrap();
    assert!(!got.ok(), "a failed probe fails the gate over the wire");
}

// The bare control plane (no preflight source wired) answers UNIMPLEMENTED, mirroring
// ReviewNow/Approve — not a silent empty report.
#[tokio::test]
async fn fleet_preflight_unimplemented_without_source() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder()
        .add_service(agent_grpc::server::ReviewFleetSvc::new(store).into_server());
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let err = client
        .preflight()
        .await
        .expect_err("bare control plane ⇒ UNIMPLEMENTED");
    assert!(
        format!("{err}").contains("Preflight requires the fleet process"),
        "got: {err}"
    );
}

// Two rows for two repos, each `ReviewNow`n over the wire (review-fleet multi-repo): both
// triggers reach the intake sink carrying their own (session_id, pr_number) — the served
// control-plane path a two-repo fleet drives, upstream of the orchestrator's per-row grounding.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn positive_two_rows_two_review_now_reach_sink(#[case] transport: Transport) {
    use agent_core::FleetRegistry;
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let sink = Arc::new(RecordingSink {
        outcome: agent_core::TriggerOutcome::Accepted,
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_triggers(sink.clone() as Arc<dyn agent_core::TriggerSink>)
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    // Two roster rows for two different repos, put over the wire.
    let mut web = fleet_row("web", "env:ACME_GH_TOKEN", true);
    web.repo = "acme__web".into();
    let mut api = fleet_row("api", "env:ACME_GH_TOKEN", true);
    api.repo = "acme__api".into();
    client.put(web).await.unwrap();
    client.put(api).await.unwrap();

    // ReviewNow each; both are accepted and reach the sink with their own id + PR.
    assert!(client.review_now("web", 42).await.unwrap(), "web accepted");
    assert!(client.review_now("api", 97).await.unwrap(), "api accepted");
    let seen = sink.seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "both triggers reached the intake");
    assert!(seen
        .iter()
        .any(|t| t.session_id == "web" && t.pr_number == 42));
    assert!(seen
        .iter()
        .any(|t| t.session_id == "api" && t.pr_number == 97));
}

// The bare control-plane endpoint has no orchestrator, so ReviewNow is UNIMPLEMENTED —
// roster CRUD stays available; only the trigger intake is opt-in.
#[tokio::test]
async fn fleet_review_now_unimplemented_without_orchestrator() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let err = client.review_now("web", 1).await;
    assert!(
        err.is_err(),
        "ReviewNow without a wired orchestrator must fail (UNIMPLEMENTED)"
    );
}

// ---- C17 approve→post over the wire --------------------------------------
//
// A `FleetApprover` double: returns a preset outcome and records the review_ids it saw, so a
// test can prove `Approve` reaches the approver across the hop and each `ApproveOutcome` maps
// back to its wire status faithfully (and back to an `ApproveOutcome` on the client).
struct RecordingApprover {
    outcome: agent_core::ApproveOutcome,
    seen: std::sync::Mutex<Vec<String>>,
    posts: std::sync::Mutex<Vec<Option<agent_core::PostVersion>>>,
}
#[async_trait]
impl agent_core::FleetApprover for RecordingApprover {
    async fn approve(
        &self,
        review_id: &str,
        _approved_by: Option<&str>,
        post: Option<agent_core::PostVersion>,
    ) -> agent_core::Result<agent_core::ApproveOutcome> {
        self.seen.lock().unwrap().push(review_id.to_string());
        self.posts.lock().unwrap().push(post);
        Ok(self.outcome.clone())
    }
}

// An approver that always faults, to prove a genuine failure crosses as a transport `Err`
// (distinct from the `not_found`/`already_posted` total outcomes, which are ordinary replies).
struct ErrApprover;
#[async_trait]
impl agent_core::FleetApprover for ErrApprover {
    async fn approve(
        &self,
        _review_id: &str,
        _approved_by: Option<&str>,
        _post: Option<agent_core::PostVersion>,
    ) -> agent_core::Result<agent_core::ApproveOutcome> {
        Err(agent_core::Error::Fleet("post failed".into()))
    }
}

fn approver_router(
    outcome: agent_core::ApproveOutcome,
) -> (Arc<RecordingApprover>, tonic::transport::server::Router) {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let approver = Arc::new(RecordingApprover {
        outcome,
        seen: std::sync::Mutex::new(Vec::new()),
        posts: std::sync::Mutex::new(Vec::new()),
    });
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_approver(approver.clone() as Arc<dyn agent_core::FleetApprover>)
            .into_server(),
    );
    (approver, router)
}

// The Approve "what to post" choice crosses the wire: none keeps the row's choice, and
// each version arrives as itself. Over TCP and UDS.
#[rstest]
#[case::positive_row_default(Transport::Tcp, None)]
#[case::positive_full(Transport::Tcp, Some(agent_core::PostVersion::Full))]
#[case::positive_condensed(Transport::Uds, Some(agent_core::PostVersion::Condensed))]
#[case::positive_one_line(Transport::Tcp, Some(agent_core::PostVersion::OneLine))]
#[case::positive_both(Transport::Uds, Some(agent_core::PostVersion::Both))]
#[tokio::test]
async fn positive_fleet_approve_post_choice_crosses(
    #[case] transport: Transport,
    #[case] post: Option<agent_core::PostVersion>,
) {
    let (approver, router) = approver_router(agent_core::ApproveOutcome::AlreadyPosted);
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    client.approve_as("r-1", post).await.unwrap();
    assert_eq!(*approver.posts.lock().unwrap(), vec![post]);
}

// An unknown wire `post` is refused before the approver runs, never mapped to a default.
#[rstest]
#[case::adversarial_unknown_variant("everything")]
#[case::adversarial_wrong_case("Both")]
#[case::adversarial_huge("x".repeat(1 << 16))]
#[tokio::test]
async fn adversarial_fleet_approve_unknown_post_rejected(#[case] post: String) {
    let (approver, router) = approver_router(agent_core::ApproveOutcome::AlreadyPosted);
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let mut raw = pb::review_fleet_service_client::ReviewFleetServiceClient::new(
        dial.connect_lazy().unwrap(),
    );
    let err = raw
        .approve(pb::ApproveRequest {
            review_id: "r-1".into(),
            post,
        })
        .await
        .expect_err("an unknown post is refused");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        approver.seen.lock().unwrap().is_empty(),
        "the approver never ran"
    );
}

// Approve reaches the approver over the wire; a fresh post maps `Posted{url}` → wire
// `status="posted"`/`detail=url` → back to `ApproveOutcome::Posted{url}`. The review_id
// survives the hop. Runs over TCP and UDS (the serve-smoke Approve roundtrip).
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn positive_fleet_approve_posts_and_maps_status(#[case] transport: Transport) {
    let url = "https://forge.example/pr/7#c1".to_string();
    let (approver, router) =
        approver_router(agent_core::ApproveOutcome::Posted { url: url.clone() });
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let outcome = client.approve("r-uuid-1").await.unwrap();
    assert_eq!(
        outcome,
        agent_core::ApproveOutcome::Posted { url },
        "Posted{{url}} round-trips through the wire status/detail"
    );
    assert_eq!(
        *approver.seen.lock().unwrap(),
        vec!["r-uuid-1".to_string()],
        "the review_id reached the approver"
    );
}

// Idempotency + not-found are TOTAL outcomes (ordinary replies, not transport errors): a
// re-approve of a posted draft returns AlreadyPosted; an unknown id returns NotFound.
#[rstest]
#[case::already_posted(agent_core::ApproveOutcome::AlreadyPosted)]
#[case::not_found(agent_core::ApproveOutcome::NotFound)]
#[tokio::test]
async fn positive_fleet_approve_total_outcomes_are_replies(
    #[case] outcome: agent_core::ApproveOutcome,
) {
    let (_approver, router) = approver_router(outcome.clone());
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert_eq!(
        client.approve("r-x").await.unwrap(),
        outcome,
        "a total outcome crosses as a reply, not an Err"
    );
}

// A genuine fault (forge post failed) crosses as a transport `Err`, so the operator sees the
// failure instead of a silent no-op.
#[tokio::test]
async fn negative_fleet_approve_fault_maps_to_error() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_approver(Arc::new(ErrApprover) as Arc<dyn agent_core::FleetApprover>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert!(
        client.approve("r-x").await.is_err(),
        "an approver fault must surface as an Err"
    );
}

// The bare control-plane endpoint has no approver wired, so Approve is UNIMPLEMENTED — the
// control plane never posts; posting is opt-in to the full `--serve-fleet` process.
#[tokio::test]
async fn negative_fleet_approve_unimplemented_without_approver() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert!(
        client.approve("r-x").await.is_err(),
        "Approve without a wired approver must fail (UNIMPLEMENTED)"
    );
}

// `review_id` is an opaque lookup key, never a path: a hostile value crosses verbatim to the
// approver (which looks it up as a bound query arg) — it is data, not a filesystem/SQL path.
#[rstest]
#[case::traversal("../../etc/passwd")]
#[case::sql("r'; DROP TABLE agent_review_drafts;--")]
#[tokio::test]
async fn adversarial_fleet_approve_hostile_review_id_is_opaque_data(#[case] hostile: &str) {
    let (approver, router) = approver_router(agent_core::ApproveOutcome::NotFound);
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    assert_eq!(
        client.approve(hostile).await.unwrap(),
        agent_core::ApproveOutcome::NotFound,
        "hostile id is looked up (and not found), never actioned as a path"
    );
    assert_eq!(
        *approver.seen.lock().unwrap(),
        vec![hostile.to_string()],
        "the exact bytes reached the approver as opaque data"
    );
}

// ---- C14 read surface over the wire: ListReviews + GetReview -------------
//
// A `FleetHistory` double for ListReviews: returns a preset record set and records the filter
// it saw (so a test proves the wire→core filter mapping). `prior` is unused on this path.
struct RecordingHistory {
    drafts: Vec<agent_core::ReviewDraftRecord>,
    seen: std::sync::Mutex<Vec<agent_core::ReviewDraftFilter>>,
}
#[async_trait]
impl agent_core::FleetHistory for RecordingHistory {
    async fn prior(&self, _repo: &str, _pr: u64) -> agent_core::Result<agent_core::PriorReview> {
        Ok(agent_core::PriorReview {
            last_draft: None,
            open_items: Vec::new(),
        })
    }
    async fn list_drafts(
        &self,
        filter: &agent_core::ReviewDraftFilter,
    ) -> agent_core::Result<Vec<agent_core::ReviewDraftRecord>> {
        self.seen.lock().unwrap().push(filter.clone());
        Ok(self.drafts.clone())
    }
}

// A `FleetDraftReader` double for GetReview: returns a preset body (or `None` for "no such
// draft"), so the read round trip is exercised with no filesystem or store.
struct FakeReader(Option<agent_core::DraftBody>);
#[async_trait]
impl agent_core::FleetDraftReader for FakeReader {
    async fn read_body(
        &self,
        _review_id: &str,
    ) -> agent_core::Result<Option<agent_core::DraftBody>> {
        Ok(self.0.clone())
    }
}

fn c14_rec(review_id: &str, repo: &str, pr: u64, status: &str) -> agent_core::ReviewDraftRecord {
    agent_core::ReviewDraftRecord {
        review_id: review_id.into(),
        repo: repo.into(),
        pr_number: pr,
        head_sha: "sha".into(),
        risk_score: 1.5,
        gate_failed: false,
        n_findings: 1,
        files_changed: 2,
        additions: 3,
        deletions: 4,
        // A server-side path that must NEVER cross the wire (the summary omits it).
        draft_path: "/w/runpod/host/reviews/pr-7.md".into(),
        status: status.into(),
        requested_by: Vec::new(),
        approved_by: String::new(),
        pr_created_at_ms: 0,
        reviewed_at_ms: 0,
        condensed: String::new(),
        one_line: String::new(),
    }
}

// ListReviews reaches the history over the wire; each record maps to a wire `ReviewSummary`
// (metadata only — the server-minted `draft_path` never crosses) and back. The filter the
// client built reaches the history verbatim. Over TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn positive_fleet_list_reviews_round_trip(#[case] transport: Transport) {
    let history = Arc::new(RecordingHistory {
        drafts: vec![
            c14_rec("r1", "runpod__host", 7, "drafted"),
            agent_core::ReviewDraftRecord {
                requested_by: vec!["acme/user:kc/alice".into(), "acme/user:kc/bob".into()],
                approved_by: "acme/user:kc/carol".into(),
                pr_created_at_ms: 1_795_183_385_000,
                reviewed_at_ms: 1_795_629_785_000,
                condensed: "- No blocking issues found.\n".into(),
                one_line: "LGTM: no blocking issues.".into(),
                ..c14_rec("r2", "runpod__host", 8, "posted")
            },
        ],
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_history(history.clone() as Arc<dyn agent_core::FleetHistory>)
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let filter = agent_core::ReviewDraftFilter {
        repo: Some("runpod__host".into()),
        session_id: None,
        status: None,
        limit: 0,
        ..Default::default()
    };
    let got = client.list_reviews(&filter).await.unwrap();
    assert_eq!(got.len(), 2, "both drafts crossed the wire");
    assert_eq!(got[0].review_id, "r1");
    assert_eq!(got[0].repo, "runpod__host");
    assert_eq!(got[0].pr_number, 7);
    assert_eq!(got[1].status, "posted");
    // S19 attribution crosses the wire both ways; an unattributed draft stays empty.
    assert!(got[0].requested_by.is_empty() && got[0].approved_by.is_empty());
    assert_eq!(
        got[1].requested_by,
        ["acme/user:kc/alice", "acme/user:kc/bob"]
    );
    assert_eq!(got[1].approved_by, "acme/user:kc/carol");
    // The draft header's two times cross too; unknown stays 0.
    assert_eq!(
        (got[1].pr_created_at_ms, got[1].reviewed_at_ms),
        (1_795_183_385_000, 1_795_629_785_000)
    );
    assert_eq!((got[0].pr_created_at_ms, got[0].reviewed_at_ms), (0, 0));
    // The one line crosses; the list says only that a condensed review exists (the `…`
    // marker), never its text. None stays empty.
    assert_eq!(
        (got[1].condensed.as_str(), got[1].one_line.as_str()),
        ("…", "LGTM: no blocking issues.")
    );
    assert!(got[0].condensed.is_empty() && got[0].one_line.is_empty());
    assert!(
        got.iter().all(|r| r.draft_path.is_empty()),
        "the server-minted draft_path is never exposed on the wire"
    );
    // The filter the client sent reached the history unchanged (repo bound, others None).
    let seen = history.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].repo.as_deref(), Some("runpod__host"));
    assert_eq!(seen[0].session_id, None);
    assert_eq!(seen[0].status, None);
}

// The client's `limit` is carried to the history as the requested cap (the impl clamps it; the
// double just records what it received). An explicit non-zero limit crosses as that value.
#[rstest]
#[case::boundary_explicit_limit(5usize, 5usize)]
#[case::boundary_zero_means_cap(0usize, 0usize)]
#[tokio::test]
async fn boundary_fleet_list_limit_passed_through(#[case] sent: usize, #[case] expect: usize) {
    let history = Arc::new(RecordingHistory {
        drafts: Vec::new(),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_history(history.clone() as Arc<dyn agent_core::FleetHistory>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let filter = agent_core::ReviewDraftFilter {
        limit: sent,
        ..Default::default()
    };
    client.list_reviews(&filter).await.unwrap();
    assert_eq!(history.seen.lock().unwrap()[0].limit, expect);
}

// The bare control plane (no history wired) answers UNIMPLEMENTED, like ReviewNow/Approve.
#[tokio::test]
async fn negative_fleet_list_reviews_unimplemented_without_history() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let err = client
        .list_reviews(&agent_core::ReviewDraftFilter::default())
        .await
        .expect_err("no history ⇒ UNIMPLEMENTED");
    assert!(
        format!("{err}").contains("ListReviews requires persisted fleet history"),
        "got: {err}"
    );
}

// GetReview reaches the reader over the wire; the body + metadata survive the hop, and the
// record's `draft_path` is empty client-side (never exposed). Over TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn positive_fleet_get_review_round_trip(#[case] transport: Transport) {
    let body = agent_core::DraftBody {
        record: agent_core::ReviewDraftRecord {
            condensed: "- One nit at `foo.rs:12`.\n- …\n".into(),
            one_line: "LGTM, one nit at foo.rs:12.".into(),
            ..c14_rec("r1", "runpod__host", 7, "drafted")
        },
        body: "# Review\n\nLooks good, one nit at foo.rs:12.".into(),
        truncated: false,
        condensed_stale: false,
    };
    let reader = Arc::new(FakeReader(Some(body.clone())));
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_reader(reader as Arc<dyn agent_core::FleetDraftReader>)
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    let got = client
        .get_review("r1")
        .await
        .unwrap()
        .expect("a body is present");
    assert_eq!(got.body, body.body, "the markdown body survives the hop");
    assert_eq!(got.record.review_id, "r1");
    assert_eq!(got.record.pr_number, 7);
    assert!(!got.truncated);
    // GetReview carries the condensed text itself, not the list's marker.
    assert_eq!(got.record.condensed, body.record.condensed);
    assert_eq!(got.record.one_line, body.record.one_line);
    assert!(
        got.record.draft_path.is_empty(),
        "draft_path is never exposed on the wire"
    );
}

// GetReview for an absent draft is a total outcome (`None`), not a transport fault: the
// server's NotFound maps back to `Ok(None)` at the client.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn negative_fleet_get_review_unknown_is_none(#[case] transport: Transport) {
    let reader = Arc::new(FakeReader(None));
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_reader(reader as Arc<dyn agent_core::FleetDraftReader>)
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert!(
        client.get_review("nope").await.unwrap().is_none(),
        "an absent draft is Ok(None), not an Err"
    );
}

// The bare control plane (no reader wired) answers UNIMPLEMENTED.
#[tokio::test]
async fn negative_fleet_get_review_unimplemented_without_reader() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let err = client
        .get_review("r1")
        .await
        .expect_err("no reader ⇒ UNIMPLEMENTED");
    assert!(
        format!("{err}").contains("GetReview requires the fleet draft reader"),
        "got: {err}"
    );
}

// ---- C14 edit over the wire: UpdateReview -------------------------------
//
// An in-memory draft that is BOTH a reader and an editor over one shared body, so an
// UpdateReview followed by a GetReview reflects the edit across the hop. A `posted`/`approved`
// record is locked (an edit is refused, the body untouched).
struct MemDraft {
    record: agent_core::ReviewDraftRecord,
    body: std::sync::Mutex<String>,
    /// The short versions: (condensed, one_line, condensed_stale).
    short: std::sync::Mutex<(String, String, bool)>,
}
#[async_trait]
impl agent_core::FleetDraftReader for MemDraft {
    async fn read_body(
        &self,
        review_id: &str,
    ) -> agent_core::Result<Option<agent_core::DraftBody>> {
        if review_id != self.record.review_id {
            return Ok(None);
        }
        let (condensed, one_line, condensed_stale) = self.short.lock().unwrap().clone();
        Ok(Some(agent_core::DraftBody {
            record: agent_core::ReviewDraftRecord {
                condensed,
                one_line,
                ..self.record.clone()
            },
            body: self.body.lock().unwrap().clone(),
            truncated: false,
            condensed_stale,
        }))
    }
}
#[async_trait]
impl agent_core::FleetDraftEditor for MemDraft {
    async fn update(
        &self,
        review_id: &str,
        edit: &agent_core::DraftEdit,
    ) -> agent_core::Result<agent_core::UpdateOutcome> {
        if review_id != self.record.review_id {
            return Ok(agent_core::UpdateOutcome::NotFound);
        }
        if self.record.status == agent_core::draft_status::POSTED
            || self.record.status == agent_core::draft_status::APPROVED
        {
            return Ok(agent_core::UpdateOutcome::Locked {
                status: self.record.status.clone(),
            });
        }
        let mut body = self.body.lock().unwrap();
        if !edit.expected_body_sha256.is_empty()
            && edit.expected_body_sha256 != agent_core::body_sha256(&body)
        {
            return Ok(agent_core::UpdateOutcome::Conflict);
        }
        let mut short = self.short.lock().unwrap();
        if let Some(c) = &edit.condensed {
            short.0.clone_from(c);
            short.2 = false;
        } else if edit.body != *body && !short.0.is_empty() {
            short.2 = true;
        }
        if let Some(o) = &edit.one_line {
            short.1.clone_from(o);
        }
        body.clone_from(&edit.body);
        Ok(agent_core::UpdateOutcome::Updated {
            condensed_stale: short.2,
        })
    }
}

fn mem_draft(status: &str, body: &str) -> Arc<MemDraft> {
    Arc::new(MemDraft {
        record: c14_rec("rid", "runpod__host", 7, status),
        body: std::sync::Mutex::new(body.to_string()),
        short: std::sync::Mutex::new(("- a\n".into(), "one".into(), false)),
    })
}

/// A reader+editor server over `draft`, and its client.
async fn edit_client(
    draft: Arc<MemDraft>,
    transport: Transport,
) -> (agent_grpc::client::GrpcFleet, common::TestServer) {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_reader(draft.clone() as Arc<dyn agent_core::FleetDraftReader>)
            .with_editor(draft as Arc<dyn agent_core::FleetDraftEditor>)
            .into_server(),
    );
    let (dial, srv) = spawn(transport, router).await;
    (agent_grpc::client::GrpcFleet::connect(&dial).unwrap(), srv)
}

// 2b-ii: the short versions are editable over the wire, with explicit presence (absent
// leaves a field alone, "" clears it), the body hash guards against a stale resend, and the
// condensed-stale flag crosses both ways. Over TCP and UDS.
#[rstest]
#[case::positive_edit_condensed_saves(Transport::Tcp, Some("- b\n"), None, true, ("- b\n", "one", false), "updated")]
#[case::positive_edit_one_line_saves(Transport::Uds, None, Some("two"), true, ("- a\n", "two", false), "updated")]
#[case::corner_absent_condensed_body_unchanged(Transport::Tcp, None, None, true, ("- a\n", "one", false), "updated")]
#[case::corner_empty_condensed_body_clears(Transport::Uds, Some(""), Some(""), true, ("", "", false), "updated")]
#[case::adversarial_stale_body_resend_rejected(Transport::Tcp, Some("- b\n"), None, false, ("- a\n", "one", false), "conflict")]
#[tokio::test]
async fn fleet_update_short_versions(
    #[case] transport: Transport,
    #[case] condensed: Option<&str>,
    #[case] one_line: Option<&str>,
    #[case] fresh_sha: bool,
    #[case] want: (&str, &str, bool),
    #[case] status: &str,
) {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "body");
    let (client, _srv) = edit_client(draft, transport).await;
    let read = client.get_review("rid").await.unwrap().unwrap();
    let expected_body_sha256 = if fresh_sha {
        agent_core::body_sha256(&read.body)
    } else {
        agent_core::body_sha256("a body someone else replaced")
    };
    let got = client
        .update_review_with(
            "rid",
            &agent_core::DraftEdit {
                body: read.body.clone(),
                condensed: condensed.map(str::to_string),
                one_line: one_line.map(str::to_string),
                expected_body_sha256,
            },
        )
        .await
        .unwrap();
    let tag = match got {
        agent_core::UpdateOutcome::Updated { .. } => "updated",
        agent_core::UpdateOutcome::Conflict => "conflict",
        _ => "other",
    };
    assert_eq!(tag, status);
    let after = client.get_review("rid").await.unwrap().unwrap();
    assert_eq!(
        (
            after.record.condensed.as_str(),
            after.record.one_line.as_str(),
            after.condensed_stale
        ),
        want
    );
}

// 2b-ii: editing the full body marks the condensed review stale; the flag survives a reload
// and an edit of the condensed review clears it.
#[tokio::test]
async fn positive_edit_full_body_marks_condensed_stale() {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "body");
    let (client, _srv) = edit_client(draft, Transport::Tcp).await;
    let edit = |body: &str, condensed: Option<&str>| agent_core::DraftEdit {
        body: body.into(),
        condensed: condensed.map(str::to_string),
        ..Default::default()
    };
    assert_eq!(
        client
            .update_review_with("rid", &edit("new body", None))
            .await
            .unwrap(),
        agent_core::UpdateOutcome::Updated {
            condensed_stale: true
        }
    );
    assert!(
        client
            .get_review("rid")
            .await
            .unwrap()
            .unwrap()
            .condensed_stale,
        "survives a reload"
    );
    assert_eq!(
        client
            .update_review_with("rid", &edit("new body", Some("- redone\n")))
            .await
            .unwrap(),
        agent_core::UpdateOutcome::Updated {
            condensed_stale: false
        }
    );
}

// 2b-ii: a malformed short version is INVALID_ARGUMENT before the editor runs.
#[rstest]
#[case::adversarial_one_line_newline(None, Some("a\n## Approve".to_string()))]
#[case::adversarial_one_line_over_280(None, Some("x".repeat(281)))]
#[case::adversarial_condensed_over_cap(Some("x".repeat(agent_core::MAX_EDIT_CONDENSED_BYTES + 1)), None)]
#[case::adversarial_condensed_is_the_list_marker(Some(agent_core::CONDENSED_LIST_MARKER.to_string()), None)]
#[tokio::test]
async fn adversarial_fleet_update_bad_short_version_rejected(
    #[case] condensed: Option<String>,
    #[case] one_line: Option<String>,
) {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "body");
    let (client, _srv) = edit_client(draft.clone(), Transport::Tcp).await;
    let err = client
        .update_review_with(
            "rid",
            &agent_core::DraftEdit {
                body: "changed".into(),
                condensed,
                one_line,
                ..Default::default()
            },
        )
        .await
        .expect_err("refused");
    assert!(format!("{err}").contains("edited"), "{err}");
    assert_eq!(*draft.body.lock().unwrap(), "body", "nothing written");
}

// GetReview's body hash is the hash of the body it returns.
#[tokio::test]
async fn positive_get_review_body_sha_matches_body() {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "é body");
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_reader(draft as Arc<dyn agent_core::FleetDraftReader>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let mut raw = pb::review_fleet_service_client::ReviewFleetServiceClient::new(
        dial.connect_lazy().unwrap(),
    );
    let reply = raw
        .get_review(pb::GetReviewRequest {
            review_id: "rid".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.body_sha256, agent_core::body_sha256("é body"));
    assert_eq!(reply.body_sha256.len(), 64);
}

// UpdateReview reaches the editor over the wire and the edit is durable: a following GetReview
// returns the new body. `Updated` round-trips. Over TCP and UDS.
#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn positive_fleet_update_then_get_reflects(#[case] transport: Transport) {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "old body");
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_reader(draft.clone() as Arc<dyn agent_core::FleetDraftReader>)
            .with_editor(draft.clone() as Arc<dyn agent_core::FleetDraftEditor>)
            .into_server(),
    );
    let (dial, _srv) = spawn(transport, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();

    assert_eq!(
        client
            .update_review("rid", "# edited\n\nnew body")
            .await
            .unwrap(),
        agent_core::UpdateOutcome::Updated {
            condensed_stale: true
        },
        "a drafted body is editable; its condensed review is now stale"
    );
    let got = client
        .get_review("rid")
        .await
        .unwrap()
        .expect("body present");
    assert_eq!(
        got.body, "# edited\n\nnew body",
        "the edit is durable across the hop"
    );
}

// A posted draft is locked: UpdateReview returns Locked (a total reply), the body untouched.
#[tokio::test]
async fn negative_fleet_update_posted_is_locked() {
    let draft = mem_draft(agent_core::draft_status::POSTED, "posted body");
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_editor(draft.clone() as Arc<dyn agent_core::FleetDraftEditor>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    match client.update_review("rid", "sneaky edit").await.unwrap() {
        agent_core::UpdateOutcome::Locked { .. } => {}
        other => panic!("expected Locked, got {other:?}"),
    }
    assert_eq!(
        *draft.body.lock().unwrap(),
        "posted body",
        "locked ⇒ body untouched"
    );
}

// UpdateReview for an absent draft is a total outcome (NotFound), not a transport fault.
#[tokio::test]
async fn negative_fleet_update_unknown_is_not_found() {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "x");
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_editor(draft as Arc<dyn agent_core::FleetDraftEditor>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert_eq!(
        client.update_review("no-such-id", "x").await.unwrap(),
        agent_core::UpdateOutcome::NotFound
    );
}

// The bare control plane (no editor wired) answers UNIMPLEMENTED, like the other opt-ins.
#[tokio::test]
async fn negative_fleet_update_unimplemented_without_editor() {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let (dial, _srv) = spawn(
        Transport::Tcp,
        agent_grpc::server::review_fleet_router(store),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let err = client
        .update_review("rid", "x")
        .await
        .expect_err("no editor ⇒ UNIMPLEMENTED");
    assert!(
        format!("{err}").contains("UpdateReview requires the fleet draft editor"),
        "got: {err}"
    );
}

// review_id is an opaque lookup key, never a path: a hostile value crosses verbatim and is
// simply not found (the editor looks it up as data), never actioned as a filesystem/SQL path.
#[rstest]
#[case::traversal("../../etc/passwd")]
#[case::sql("r'; DROP TABLE agent_review_drafts;--")]
#[tokio::test]
async fn adversarial_fleet_update_hostile_review_id_is_opaque_data(#[case] hostile: &str) {
    let draft = mem_draft(agent_core::draft_status::DRAFTED, "safe");
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_editor(draft.clone() as Arc<dyn agent_core::FleetDraftEditor>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert_eq!(
        client.update_review(hostile, "x").await.unwrap(),
        agent_core::UpdateOutcome::NotFound,
        "hostile id is looked up (not found), never actioned as a path"
    );
    assert_eq!(*draft.body.lock().unwrap(), "safe", "no write occurred");
}

// ---- SkipReview over the wire ---------------------------------------------
//
// A `FleetApprover` double whose `skip` returns a preset outcome and records the ids it saw.
struct SkipApprover {
    outcome: agent_core::SkipOutcome,
    seen: std::sync::Mutex<Vec<String>>,
}
#[async_trait]
impl agent_core::FleetApprover for SkipApprover {
    async fn approve(
        &self,
        _review_id: &str,
        _approved_by: Option<&str>,
        _post: Option<agent_core::PostVersion>,
    ) -> agent_core::Result<agent_core::ApproveOutcome> {
        Ok(agent_core::ApproveOutcome::Skipped)
    }
    async fn skip(
        &self,
        review_id: &str,
        _skipped_by: Option<&str>,
    ) -> agent_core::Result<agent_core::SkipOutcome> {
        self.seen.lock().unwrap().push(review_id.to_string());
        Ok(self.outcome.clone())
    }
}

fn fleet_client_router(
    approver: Arc<dyn agent_core::FleetApprover>,
) -> tonic::transport::server::Router {
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_approver(approver)
            .into_server(),
    )
}

// Every skip outcome is an ordinary reply that maps back to itself, and the review_id
// reaches the approver. An approve of a skipped draft maps back to `Skipped` too.
#[rstest]
#[case::positive_skipped("the skip happened", agent_core::SkipOutcome::Skipped)]
#[case::boundary_already_skipped("a repeat skip", agent_core::SkipOutcome::AlreadySkipped)]
#[case::negative_already_posted("posted first", agent_core::SkipOutcome::AlreadyPosted)]
#[case::negative_not_found("no such draft", agent_core::SkipOutcome::NotFound)]
#[tokio::test]
async fn fleet_skip_review_outcomes(
    #[case] description: &str,
    #[case] outcome: agent_core::SkipOutcome,
) {
    let approver = Arc::new(SkipApprover {
        outcome: outcome.clone(),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let (dial, _srv) = spawn(
        Transport::Tcp,
        fleet_client_router(approver.clone() as Arc<dyn agent_core::FleetApprover>),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert_eq!(
        client.skip_review("r-uuid-9").await.unwrap(),
        outcome,
        "{description}"
    );
    assert_eq!(
        *approver.seen.lock().unwrap(),
        vec!["r-uuid-9".to_string()],
        "{description}"
    );
    assert_eq!(
        client.approve("r-uuid-9").await.unwrap(),
        agent_core::ApproveOutcome::Skipped,
        "{description}: approve's `skipped` status maps back"
    );
}

// Skip is opt-in like Approve: no approver ⇒ UNIMPLEMENTED; an approver that can't skip
// (the trait default) surfaces its error rather than pretending it skipped.
#[rstest]
#[case::negative_no_approver("the bare control plane", false)]
#[case::corner_approver_without_skip("an approver using the default skip", true)]
#[tokio::test]
async fn negative_fleet_skip_unsupported(#[case] description: &str, #[case] wire_approver: bool) {
    let router = if wire_approver {
        fleet_client_router(Arc::new(RecordingApprover {
            outcome: agent_core::ApproveOutcome::NotFound,
            seen: std::sync::Mutex::new(Vec::new()),
            posts: std::sync::Mutex::new(Vec::new()),
        }) as Arc<dyn agent_core::FleetApprover>)
    } else {
        agent_grpc::server::review_fleet_router(Arc::new(agent_review_fleet::MemoryFleet::new()))
    };
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    assert!(client.skip_review("r-x").await.is_err(), "{description}");
    assert!(
        client.skip_reviews(&["r-x".into()]).await.is_err(),
        "{description}: the bulk skip is opt-in the same way"
    );
}

// ---- SkipReviews over the wire --------------------------------------------
//
// An approver whose skip outcome follows the id: `posted-*` was posted, `gone-*` doesn't
// exist, `fail` is a store fault, anything else skips. It records every id it saw.
struct BulkSkipApprover {
    seen: std::sync::Mutex<Vec<String>>,
}
#[async_trait]
impl agent_core::FleetApprover for BulkSkipApprover {
    async fn approve(
        &self,
        _review_id: &str,
        _approved_by: Option<&str>,
        _post: Option<agent_core::PostVersion>,
    ) -> agent_core::Result<agent_core::ApproveOutcome> {
        Ok(agent_core::ApproveOutcome::NotFound)
    }
    async fn skip(
        &self,
        review_id: &str,
        _skipped_by: Option<&str>,
    ) -> agent_core::Result<agent_core::SkipOutcome> {
        self.seen.lock().unwrap().push(review_id.to_string());
        if review_id == "fail" {
            return Err(agent_core::Error::Fleet("history store unavailable".into()));
        }
        Ok(if review_id.starts_with("posted-") {
            agent_core::SkipOutcome::AlreadyPosted
        } else if review_id.starts_with("gone-") {
            agent_core::SkipOutcome::NotFound
        } else {
            agent_core::SkipOutcome::Skipped
        })
    }
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(ToString::to_string).collect()
}

fn many_ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("r-{i}")).collect()
}

/// What a `SkipReviews` call should return.
#[derive(Debug)]
enum BulkExpect {
    /// Exactly these results, in this order.
    Results(Vec<(&'static str, agent_core::SkipOutcome)>),
    /// This many results, every one `skipped`.
    AllSkipped(usize),
    /// The call fails.
    Fails,
}

// Each id gets its own outcome in request order; a bad list is refused before any skip;
// a fault stops the batch where it happened.
#[rstest]
#[case::positive_mixed_outcomes(
    "each id reports its own outcome, in order",
    ids(&["a", "posted-1", "gone-2"]),
    BulkExpect::Results(vec![
        ("a", agent_core::SkipOutcome::Skipped),
        ("posted-1", agent_core::SkipOutcome::AlreadyPosted),
        ("gone-2", agent_core::SkipOutcome::NotFound),
    ]),
    ids(&["a", "posted-1", "gone-2"])
)]
#[case::corner_duplicates_skipped_once(
    "a repeated id is skipped once and reported once",
    ids(&["a", "a"]),
    BulkExpect::Results(vec![("a", agent_core::SkipOutcome::Skipped)]),
    ids(&["a"])
)]
#[case::boundary_batch_cap(
    "500 distinct ids are all skipped",
    many_ids(agent_core::MAX_SKIP_BATCH),
    BulkExpect::AllSkipped(agent_core::MAX_SKIP_BATCH),
    many_ids(agent_core::MAX_SKIP_BATCH)
)]
#[case::boundary_over_cap(
    "501 ids are refused before any skip",
    many_ids(agent_core::MAX_SKIP_BATCH + 1),
    BulkExpect::Fails,
    vec![]
)]
#[case::negative_empty("no ids is refused", vec![], BulkExpect::Fails, vec![])]
#[case::negative_fault_stops_the_batch(
    "a store fault fails the call; ids before it were skipped, ids after it untouched",
    ids(&["a", "fail", "b"]),
    BulkExpect::Fails,
    ids(&["a", "fail"])
)]
#[case::adversarial_one_bad_id(
    "one malformed id rejects the whole list, so nothing is skipped",
    ids(&["a", "../../heads/main"]),
    BulkExpect::Fails,
    vec![]
)]
#[case::adversarial_huge_id(
    "an oversized id is refused",
    vec!["a".repeat(10_000)],
    BulkExpect::Fails,
    vec![]
)]
#[tokio::test]
async fn fleet_skip_reviews_cases(
    #[case] description: &str,
    #[case] request: Vec<String>,
    #[case] expected: BulkExpect,
    #[case] seen: Vec<String>,
) {
    let approver = Arc::new(BulkSkipApprover {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let (dial, _srv) = spawn(
        Transport::Tcp,
        fleet_client_router(approver.clone() as Arc<dyn agent_core::FleetApprover>),
    )
    .await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let got = client.skip_reviews(&request).await;
    match expected {
        BulkExpect::Results(want) => {
            let want: Vec<(String, agent_core::SkipOutcome)> =
                want.into_iter().map(|(i, o)| (i.to_string(), o)).collect();
            assert_eq!(got.unwrap(), want, "{description}");
        }
        BulkExpect::AllSkipped(n) => {
            let got = got.unwrap();
            assert_eq!(got.len(), n, "{description}");
            assert!(
                got.iter()
                    .all(|(_, o)| *o == agent_core::SkipOutcome::Skipped),
                "{description}"
            );
        }
        BulkExpect::Fails => assert!(got.is_err(), "{description}: got {got:?}"),
    }
    assert_eq!(*approver.seen.lock().unwrap(), seen, "{description}");
}

// `exclude_status` crosses to the history as sent; more than 8 entries is refused before
// the history is asked.
#[rstest]
#[case::positive_hide_skipped("hide skipped", vec!["skipped"], true)]
#[case::boundary_none("no exclusions", vec![], true)]
#[case::boundary_eight("eight entries is the cap", vec!["x"; 8], true)]
#[case::adversarial_nine("nine entries is refused", vec!["x"; 9], false)]
#[tokio::test]
async fn fleet_list_exclude_status(
    #[case] description: &str,
    #[case] exclude: Vec<&str>,
    #[case] accepted: bool,
) {
    let history = Arc::new(RecordingHistory {
        drafts: Vec::new(),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let store = Arc::new(agent_review_fleet::MemoryFleet::new());
    let router = tonic::transport::Server::builder().add_service(
        agent_grpc::server::ReviewFleetSvc::new(store)
            .with_history(history.clone() as Arc<dyn agent_core::FleetHistory>)
            .into_server(),
    );
    let (dial, _srv) = spawn(Transport::Tcp, router).await;
    let client = agent_grpc::client::GrpcFleet::connect(&dial).unwrap();
    let exclude: Vec<String> = exclude.into_iter().map(String::from).collect();
    let filter = agent_core::ReviewDraftFilter {
        exclude_status: exclude.clone(),
        ..Default::default()
    };
    let got = client.list_reviews(&filter).await;
    assert_eq!(got.is_ok(), accepted, "{description}");
    let seen = history.seen.lock().unwrap();
    if accepted {
        assert_eq!(seen[0].exclude_status, exclude, "{description}");
    } else {
        assert!(seen.is_empty(), "{description}: the history is not asked");
    }
}
