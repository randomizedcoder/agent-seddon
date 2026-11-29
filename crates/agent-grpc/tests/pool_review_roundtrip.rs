//! Round-trip tests for the two code-review-flow services: bind a real server on
//! a real transport (TCP + UDS), dial the matching client, and assert the seam's
//! behaviour survives the hop. Fakes stand in for the inner seams so the test
//! asserts the wire adapters, not the collectors themselves.

mod common;

use agent_core::{
    ChangeSet, ChangedFile, CollectStatus, CollectorStatus, CompletionRequest, CompletionResponse,
    ContentBlock, ForgeHost, GitState, HealthReport, LlmPool, Message, PoolMemberHealth,
    PoolMemberResult, PoolTier, RepoLanguage, RepoRelation, Result, ReviewCollector, ReviewFacts,
    ReviewMeta, ReviewTarget, Role,
};
use agent_grpc::client::{GrpcLlmPool, GrpcReview};
use agent_grpc::server::{llm_pool_router, review_router};
use common::{spawn, Transport};
use rstest::rstest;
use std::sync::Arc;

fn resp(text: &str) -> CompletionResponse {
    CompletionResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::text(text)],
            tool_calls: vec![],
            tool_call_id: None,
        },
        finish_reason: "stop".into(),
        usage: None,
    }
}

fn req() -> CompletionRequest {
    CompletionRequest {
        messages: vec![Message::user("hi")],
        tools: vec![],
        max_tokens: 16,
        temperature: 0.0,
        response_format: None,
        route: None,
    }
}

struct FakePool;
#[tonic::async_trait]
impl LlmPool for FakePool {
    fn name(&self) -> &str {
        "fake"
    }
    async fn health(&self) -> HealthReport {
        HealthReport {
            members: vec![PoolMemberHealth {
                name: "m".into(),
                tier: PoolTier::Medium,
                alive: true,
                consecutive_failures: 0,
                last_probe_ms: 7,
                in_flight: 0,
                weight: 1.0,
                max_concurrency: 0,
                saturated: false,
                state: agent_core::PoolMemberState::Healthy,
                latency_ms_ewma: 0,
            }],
        }
    }
    async fn complete_all(
        &self,
        _req: CompletionRequest,
        _tier: PoolTier,
        _fanout: usize,
    ) -> Vec<PoolMemberResult> {
        vec![
            PoolMemberResult {
                member: "m".into(),
                duration_ms: 3,
                response: Some(resp("ok")),
                error: None,
            },
            PoolMemberResult {
                member: "dead".into(),
                duration_ms: 1,
                response: None,
                error: Some("http 503: down".into()),
            },
        ]
    }
    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse> {
        Ok(resp("ok"))
    }
}

struct FakeReview;
#[tonic::async_trait]
impl ReviewCollector for FakeReview {
    fn name(&self) -> &str {
        "fake"
    }
    async fn collect(&self, _target: &ReviewTarget) -> Result<ReviewFacts> {
        Ok(ReviewFacts {
            meta: ReviewMeta {
                repo_hash: "abc123".into(),
                base_rev: "main".into(),
                head_rev: "feature".into(),
                total_ms: 8,
                collectors: vec![CollectorStatus {
                    collector: "repo-change".into(),
                    status: CollectStatus::Ok,
                    reason: String::new(),
                    duration_ms: 5,
                }],
                pr_created_at_ms: 0,
            },
            change: ChangeSet {
                base_rev: "main".into(),
                head_rev: "feature".into(),
                files: vec![
                    ChangedFile {
                        old_path: None,
                        path: "main.go".into(),
                        change: agent_core::ChangeKind::Modified,
                        additions: 2,
                        deletions: 1,
                        is_binary: false,
                        lang: "go".into(),
                        patch: "@@ -1 +1 @@\n-old\n+new\n".into(),
                    },
                    // A rename: its base side must survive the hop, or a
                    // reviewer's search can't flag hits on the pre-PR path.
                    ChangedFile {
                        old_path: Some("old/util.go".into()),
                        path: "util.go".into(),
                        change: agent_core::ChangeKind::Renamed,
                        additions: 0,
                        deletions: 0,
                        is_binary: false,
                        lang: "go".into(),
                        patch: String::new(),
                    },
                ],
                repo_file_count: 26,
                commits: vec![agent_core::ReviewCommit {
                    short: "abc123".into(),
                    summary: "add fmt.Println".into(),
                    body: "why".into(),
                    author: "t".into(),
                    age_days: 1,
                }],
            },
            git_state: GitState {
                remote_url_hash: "deadbeef".into(),
                host: ForgeHost::GitHub,
                relationship: RepoRelation::Fork,
                default_branch: "main".into(),
                project: RepoLanguage::Go,
            },
            analysis: agent_core::AnalysisReport {
                language: "go".into(),
                runs: vec![agent_core::AnalyzerRun {
                    tool: "golangci-lint".into(),
                    status: "ok".into(),
                    reason: String::new(),
                    duration_ms: 12,
                    finding_count: 1,
                }],
                findings: vec![agent_core::AnalysisFinding {
                    tool: "golangci-lint".into(),
                    rule: "errcheck".into(),
                    severity: "warning".into(),
                    file: "main.go".into(),
                    line: 1,
                    message: "Error return value is not checked".into(),
                    in_change: true,
                    generated: false,
                }],
            },
            signatures: agent_core::SignatureReport {
                changes: vec![agent_core::SignatureChange {
                    file: "main.go".into(),
                    lang: "go".into(),
                    kind: "modified".into(),
                    name: "Run".into(),
                    before: "func Run()".into(),
                    after: "func Run(x int)".into(),
                }],
                files_scanned: 1,
                truncated: false,
            },
            callgraph: agent_core::CallGraph {
                nodes: vec![
                    agent_core::CallGraphNode {
                        id: 0,
                        package: String::new(),
                        name: "main".into(),
                        exported: false,
                        file: "main.go".into(),
                        line: 5,
                        centrality: 0.5,
                        end_line: 7,
                        test: false,
                        generated: false,
                    },
                    agent_core::CallGraphNode {
                        id: 1,
                        package: String::new(),
                        name: "Run".into(),
                        exported: true,
                        file: "main.go".into(),
                        line: 9,
                        centrality: 1.0,
                        end_line: 12,
                        test: true,
                        generated: true,
                    },
                ],
                edges: vec![agent_core::CallEdge {
                    caller_id: 0,
                    callee_id: 1,
                }],
                changed_fns: vec![1],
                packages: vec![agent_core::PackageShape {
                    package: String::new(),
                    files: 1,
                    exported_fns: 1,
                    types: 0,
                }],
                truncated: false,
                changed_generated: 3,
            },
            style: agent_core::StyleFacts {
                comment_density: 0.25,
                doccomment_ratio: 0.8,
                indent_tabs: true,
                line_len_p95: 92,
                fn_len_median: 7,
                naming: agent_core::NamingFacts {
                    functions: "pascal".into(),
                    variables: "camel".into(),
                    constants: "screaming_snake".into(),
                    exported_ratio: 0.5,
                },
                commits: agent_core::CommitStyleFacts {
                    conventional_ratio: 0.9,
                    subject_len_p50: 48,
                    subject_len_p95: 70,
                    body_present_ratio: 0.6,
                    sampled_commits: 20,
                },
                diff_matches_style: true,
                files_scanned: 12,
            },
            summaries: agent_core::SummaryReport {
                summaries: vec![agent_core::FunctionSummary {
                    name: "Run".into(),
                    file: "main.go".into(),
                    kind: "modified".into(),
                    summary: "Adds a parameter x to Run.".into(),
                    model: "pool".into(),
                    duration_ms: 42,
                }],
                requested: 3,
                produced: 1,
                omitted: 2,
            },
            cochange: agent_core::CoChangeReport {
                commits_scanned: 500,
                truncated: false,
                entries: vec![agent_core::CoChangeEntry {
                    path: "main.go".into(),
                    partners: vec![agent_core::CoChangePartner {
                        path: "schema.go".into(),
                        confidence: 0.8,
                        co_occurrences: 12,
                        in_diff: false,
                    }],
                }],
                missing_partners: 1,
            },
            churn: agent_core::ChurnReport {
                commits_scanned: 500,
                files: vec![agent_core::FileChurn {
                    path: "main.go".into(),
                    commits: 12,
                    unique_authors: 1,
                    bus_factor: 1,
                    top_author_share: 0.92,
                    churn_trend: "increasing".into(),
                    churn_slope: 1.5,
                    total_churn: 340,
                }],
            },
            shellcheck: agent_core::AnalysisReport {
                language: "shell".into(),
                runs: vec![agent_core::AnalyzerRun {
                    tool: "shellcheck".into(),
                    status: "ok".into(),
                    reason: String::new(),
                    duration_ms: 3,
                    finding_count: 1,
                }],
                findings: vec![agent_core::AnalysisFinding {
                    tool: "shellcheck".into(),
                    rule: "SC2086".into(),
                    severity: "warning".into(),
                    file: "deploy.sh".into(),
                    line: 3,
                    message: "Double quote to prevent word splitting.".into(),
                    in_change: true,
                    generated: false,
                }],
            },
            go_checks: agent_core::AnalysisReport::default(),
            nearby: agent_core::AnalysisReport::default(),
            salience: agent_core::SalienceReport {
                files: vec![agent_core::FileSalience {
                    file: "main.go".into(),
                    centrality: 1.0,
                    bus_factor: 1,
                    churn_increasing: true,
                    class: "CriticalSilo".into(),
                }],
            },
            risk: agent_core::RiskReport {
                files: vec![agent_core::FileRisk {
                    file: "main.go".into(),
                    score: 0.8,
                    level: "high".into(),
                    reasons: vec![agent_core::RiskReason {
                        kind: "load_bearing".into(),
                        weight: 0.35,
                        detail: "load-bearing and single-owner".into(),
                    }],
                }],
                max_score: 0.8,
                gate_threshold: 0.7,
                gate_failed: true,
            },
            digest: agent_core::AnalysisDigest {
                findings: vec![agent_core::AnalysisFinding {
                    tool: "golangci-lint".into(),
                    rule: "errcheck".into(),
                    severity: "warning".into(),
                    file: "main.go".into(),
                    line: 1,
                    message: "Error return value is not checked".into(),
                    in_change: true,
                    generated: true,
                }],
                total: 1,
                in_change: 1,
                rule_counts: vec![agent_core::RuleCount {
                    tool: "golangci-lint".into(),
                    rule: "errcheck".into(),
                    count: 1,
                    in_change: 1,
                    generated: 1,
                }],
                generated: 1,
            },
            digest_summary: "Mostly unchecked errors in the changed file.".into(),
        })
    }
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn pool_health_roundtrips(#[case] transport: Transport) {
    let (dial, _srv) = spawn(transport, llm_pool_router(Arc::new(FakePool))).await;
    let client = GrpcLlmPool::connect(&dial).unwrap();
    let report = client.health().await;
    assert_eq!(report.members.len(), 1);
    assert_eq!(report.members[0].name, "m");
    assert_eq!(report.members[0].tier, PoolTier::Medium);
    assert!(report.members[0].alive);
    assert_eq!(report.members[0].last_probe_ms, 7);
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn pool_complete_all_roundtrips_with_failsoft_slot(#[case] transport: Transport) {
    let (dial, _srv) = spawn(transport, llm_pool_router(Arc::new(FakePool))).await;
    let client = GrpcLlmPool::connect(&dial).unwrap();
    let results = client.complete_all(req(), PoolTier::Light, 3).await;
    assert_eq!(results.len(), 2, "both member slots survive the hop");
    let ok = results.iter().find(|r| r.member == "m").unwrap();
    assert_eq!(ok.response.as_ref().unwrap().message.content_text(), "ok");
    let dead = results.iter().find(|r| r.member == "dead").unwrap();
    assert!(dead.response.is_none() && dead.error.is_some());
}

#[rstest]
#[case::tcp(Transport::Tcp)]
#[case::uds(Transport::Uds)]
#[tokio::test]
async fn review_collect_roundtrips(#[case] transport: Transport) {
    let (dial, _srv) = spawn(transport, review_router(Arc::new(FakeReview))).await;
    let client = GrpcReview::connect(&dial).unwrap();
    let facts = client
        .collect(&ReviewTarget::Branch("feature".into()))
        .await
        .expect("collect");
    assert_eq!(facts.meta.repo_hash, "abc123");
    assert_eq!(facts.change.files.len(), 2);
    assert_eq!(facts.change.files[0].lang, "go");
    assert_eq!(
        facts.change.files[0].old_path, None,
        "a modify has no base side"
    );
    assert_eq!(
        facts.change.files[1].old_path.as_deref(),
        Some(std::path::Path::new("old/util.go")),
        "a rename keeps its base side across gRPC"
    );
    assert_eq!(
        facts.change.touched_paths().len(),
        3,
        "both sides of the rename plus the modify"
    );
    assert_eq!(facts.change.files[0].patch, "@@ -1 +1 @@\n-old\n+new\n");
    assert_eq!(facts.change.commits.len(), 1);
    assert_eq!(facts.change.commits[0].summary, "add fmt.Println");
    assert_eq!(
        facts.change.files[0].change,
        agent_core::ChangeKind::Modified
    );
    assert_eq!(facts.git_state.host, ForgeHost::GitHub);
    assert_eq!(facts.git_state.relationship, RepoRelation::Fork);
    assert_eq!(facts.git_state.project, RepoLanguage::Go);
    assert_eq!(facts.meta.collectors[0].status, CollectStatus::Ok);
    // Static-analysis report survives the wire round-trip.
    assert_eq!(facts.analysis.language, "go");
    assert_eq!(facts.analysis.runs.len(), 1);
    assert_eq!(facts.analysis.findings.len(), 1);
    assert_eq!(facts.analysis.findings[0].rule, "errcheck");
    assert!(facts.analysis.findings[0].in_change);

    // review-fleet C12 collectors survive the wire round-trip (proto fields 13-15).
    assert_eq!(facts.shellcheck.language, "shell");
    assert_eq!(facts.shellcheck.findings.len(), 1);
    assert_eq!(facts.shellcheck.findings[0].rule, "SC2086");
    assert!(facts.shellcheck.findings[0].in_change);
    assert!(facts.go_checks.runs.is_empty());
    assert!(facts.nearby.runs.is_empty());
    // Signature-diff report survives the wire round-trip.
    assert_eq!(facts.signatures.changes.len(), 1);
    assert_eq!(facts.signatures.changes[0].kind, "modified");
    assert_eq!(facts.signatures.changes[0].after, "func Run(x int)");
    assert_eq!(facts.signatures.files_scanned, 1);
    // Call graph survives the wire round-trip.
    assert_eq!(facts.callgraph.nodes.len(), 2);
    assert_eq!(facts.callgraph.edges.len(), 1);
    assert_eq!(facts.callgraph.edges[0].callee_id, 1);
    assert_eq!(facts.callgraph.changed_fns, vec![1]);
    assert_eq!(facts.callgraph.packages[0].exported_fns, 1);
    // The hunk span and the test/generated flags survive the wire.
    let run = &facts.callgraph.nodes[1];
    assert_eq!(
        (run.line, run.end_line, run.test, run.generated),
        (9, 12, true, true)
    );
    assert_eq!(facts.callgraph.changed_generated, 3);
    // Style fingerprint survives the wire round-trip.
    assert!(facts.style.indent_tabs);
    assert_eq!(facts.style.naming.functions, "pascal");
    assert_eq!(facts.style.commits.sampled_commits, 20);
    assert_eq!(facts.style.files_scanned, 12);
    assert!(facts.style.diff_matches_style);
    // Summaries survive the wire round-trip (produced/requested/omitted accounting).
    assert_eq!(facts.summaries.summaries.len(), 1);
    assert_eq!(facts.summaries.summaries[0].name, "Run");
    assert_eq!(facts.summaries.produced, 1);
    assert_eq!(facts.summaries.omitted, 2);
    // Co-change report survives the wire round-trip (incl. the absent-partner flag).
    assert_eq!(facts.cochange.commits_scanned, 500);
    assert_eq!(facts.cochange.entries.len(), 1);
    assert_eq!(facts.cochange.entries[0].path, "main.go");
    assert_eq!(facts.cochange.entries[0].partners[0].path, "schema.go");
    assert!(!facts.cochange.entries[0].partners[0].in_diff);
    assert_eq!(facts.cochange.missing_partners, 1);
    // Churn/ownership survives the wire round-trip (bus factor + trend).
    assert_eq!(facts.churn.files.len(), 1);
    assert_eq!(facts.churn.files[0].bus_factor, 1);
    assert_eq!(facts.churn.files[0].churn_trend, "increasing");
    assert_eq!(facts.churn.files[0].total_churn, 340);
    // Salience verdict + node centrality survive the wire round-trip.
    assert_eq!(facts.callgraph.nodes[1].centrality, 1.0);
    assert_eq!(facts.salience.files.len(), 1);
    assert_eq!(facts.salience.files[0].class, "CriticalSilo");
    // Risk report (score, level, reasons, gate verdict) survives the round-trip.
    assert_eq!(facts.risk.files.len(), 1);
    assert_eq!(facts.risk.files[0].level, "high");
    assert_eq!(facts.risk.files[0].reasons[0].kind, "load_bearing");
    assert!(facts.risk.gate_failed);
    // Analysis digest (findings + counts + rule tally) survives the round-trip.
    assert_eq!(facts.digest.total, 1);
    assert_eq!(facts.digest.in_change, 1);
    assert_eq!(facts.digest.findings.len(), 1);
    assert_eq!(facts.digest.findings[0].rule, "errcheck");
    assert_eq!(facts.digest.rule_counts.len(), 1);
    assert_eq!(facts.digest.rule_counts[0].count, 1);
    assert!(
        facts.digest.findings[0].generated,
        "finding.generated crosses the wire"
    );
    assert_eq!(facts.digest.rule_counts[0].generated, 1);
    assert_eq!(facts.digest.generated, 1);
    assert_eq!(
        facts.digest_summary,
        "Mostly unchecked errors in the changed file."
    );
}

/// A PR target survives the encode/decode round-trip through the wire string.
#[tokio::test]
async fn review_pr_target_roundtrips() {
    let (dial, _srv) = spawn(Transport::Tcp, review_router(Arc::new(FakeReview))).await;
    let client = GrpcReview::connect(&dial).unwrap();
    // FakeReview ignores the target, but the client must encode a PR without error
    // and the server must decode it (a bad encoding would 400 before FakeReview).
    let facts = client
        .collect(&ReviewTarget::Pr(42))
        .await
        .expect("pr collect");
    assert_eq!(facts.change.head_rev, "feature");
}
