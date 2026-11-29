//! `ReviewOrchestrator` — resolves the target, fans the collectors out
//! concurrently, and assembles their fragments into a grounded [`ReviewFacts`].

use crate::analyzer::AnalyzerCollector;
use crate::callgraph::CallGraphCollector;
use crate::churn::ChurnCollector;
use crate::cochange::CoChangeCollector;
use crate::collector::{CollectCtx, CollectorOutput, FactCollector, FactFragment};
use crate::gochecks::GoChecksCollector;
use crate::nearby::NearbyCollector;
use crate::repo_facts::RepoChangeCollector;
use crate::shellcheck::ShellcheckCollector;
use crate::signatures::SignatureCollector;
use crate::style::StyleCollector;
use crate::summaries::SummaryCollector;
use crate::util::{safe_rev, safe_segment};
use agent_core::{
    fnv1a_hex, is_object_id, CollectStatus, CollectorStatus, Error, Forge, GitState, LlmPool,
    RepoBackend, Result, ReviewCollector, ReviewFacts, ReviewTarget, Revision, Sandbox,
    SearchBackend,
};
use async_trait::async_trait;
use futures_util::FutureExt;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::Instrument;

/// A typed observation from a review run, for metrics/spans. Owned so the
/// runtime turns it into metrics, keeping `agent-review` off `agent-metrics`.
#[derive(Debug, Clone)]
pub enum ReviewEvent {
    Collect {
        total_ms: u32,
    },
    Collector {
        collector: String,
        status: CollectStatus,
        duration_ms: u32,
    },
    ChangeFiles {
        n: u32,
    },
    GitState {
        relationship: &'static str,
        host: &'static str,
        project: &'static str,
    },
    /// One `(tool, severity, in_change)` bucket of analyzer findings.
    Findings {
        tool: String,
        severity: String,
        in_change: bool,
        count: u32,
    },
    /// One `(lang, kind)` bucket of changed function signatures.
    Signatures {
        lang: String,
        kind: String,
        count: u32,
    },
    /// Call-graph size (for the graph-size histograms).
    CallGraph {
        nodes: u32,
        edges: u32,
    },
    /// Whether the change conforms to the repo's own style (for the counter).
    Style {
        diff_matches: bool,
    },
    /// Summarization accounting (produced/requested/omitted, for metrics).
    Summaries {
        requested: u32,
        produced: u32,
        omitted: u32,
    },
    /// Co-change accounting: entries surfaced + partners missing from the diff.
    CoChange {
        entries: u32,
        missing: u32,
    },
    /// Churn accounting: files with a churn entry + single-owner (bus factor ≤1) count.
    Churn {
        files: u32,
        single_owner: u32,
    },
    /// Salience accounting: files with a verdict + load-bearing (critical/foundational) count.
    Salience {
        files: u32,
        critical: u32,
    },
    /// Risk accounting: at-risk files, the max score, and whether the gate failed.
    Risk {
        files: u32,
        max_score: f64,
        gate_failed: bool,
    },
}

/// Observability hook (see [`ReviewEvent`]).
pub type ReviewObserver = Arc<dyn Fn(ReviewEvent) + Send + Sync>;

/// Upper bound on `[review] analyze_build_timeout_secs`: an operator typo can't park
/// a review for days.
const MAX_BUILD_TIMEOUT_SECS: u64 = 3600;

/// Runs the deterministic fact collectors for a review target.
pub struct ReviewOrchestrator {
    repo_root: PathBuf,
    repo: Arc<dyn RepoBackend>,
    search: Option<Arc<dyn SearchBackend>>,
    forge: Option<Arc<dyn Forge>>,
    collectors: Vec<Box<dyn FactCollector>>,
    observer: Option<ReviewObserver>,
    deadline: Duration,
    sandbox: Option<Arc<dyn Sandbox>>,
    analyze_timeout_secs: u64,
    /// Risk level a `--gate` run fails at (`0` disables the gate verdict).
    gate_threshold: f64,
    /// Cheap local pool for the Stage 3 digest summary (Inc 4). `None` ⇒ the digest
    /// renders verbatim only (no soft prose). Fail-soft when the pool is unhealthy.
    digest_pool: Option<Arc<dyn LlmPool>>,
}

struct Resolved {
    base: Revision,
    head: Revision,
    base_label: String,
    head_label: String,
    default_branch: String,
    branch_names: Vec<String>,
    /// When the PR was opened (Unix ms, from the forge); `0` for a non-PR target.
    pr_created_at_ms: u64,
}

impl ReviewOrchestrator {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        repo: Arc<dyn RepoBackend>,
        search: Option<Arc<dyn SearchBackend>>,
        forge: Option<Arc<dyn Forge>>,
    ) -> Self {
        Self {
            repo_root: repo_root.into(),
            repo,
            search,
            forge,
            collectors: vec![Box::new(RepoChangeCollector)],
            observer: None,
            deadline: Duration::from_secs(60),
            sandbox: None,
            analyze_timeout_secs: 45,
            gate_threshold: 0.7,
            digest_pool: None,
        }
    }

    /// Enable the Stage 3 digest summary (Inc 4): a cheap local-LLM prose synthesis
    /// of the analysis digest, generated only when the overflow gate fires (a
    /// findings-heavy PR). Fail-soft — no pool / no healthy member ⇒ no summary, the
    /// verbatim digest still stands. Reuse the same pool as the summaries collector.
    #[must_use]
    pub fn with_digest_summary(mut self, pool: Option<Arc<dyn LlmPool>>) -> Self {
        self.digest_pool = pool;
        self
    }

    /// Set the risk level a `--gate` run fails at (default `0.7`; `0` disables it).
    #[must_use]
    pub fn with_gate_threshold(mut self, threshold: f64) -> Self {
        self.gate_threshold = threshold.clamp(0.0, 1.0);
        self
    }

    pub fn with_observer(mut self, o: ReviewObserver) -> Self {
        self.observer = Some(o);
        self
    }

    pub fn with_deadline(mut self, d: Duration) -> Self {
        self.deadline = d;
        self
    }

    /// The longest the collector fan-out may legitimately run: the collectors run
    /// concurrently, each under its own deadline, so this is the largest of those (never
    /// below the fan-out default). A caller that bounds a whole `collect` (the fleet's
    /// grounding step) must allow at least this, or it cuts a collector this
    /// orchestrator would have let finish.
    pub fn collect_deadline(&self) -> Duration {
        self.collectors
            .iter()
            .map(|c| c.deadline(self.deadline))
            .fold(self.deadline, Duration::max)
    }

    /// Enable the static-analysis collector (`[review] analyze = true`). It needs a
    /// [`Sandbox`] to shell out to the linters; without one it is a no-op. The
    /// `tool_provider` resolves each linter's program (review-analysis-depth Inc 1);
    /// `None` ⇒ resolve to the bare name on `PATH` (the prior behaviour).
    /// `build_timeout_secs` bounds the tools that compile the code (clippy), which a
    /// cold worktree can't finish inside `timeout_secs`.
    #[allow(clippy::too_many_arguments)]
    pub fn with_analyzer(
        mut self,
        sandbox: Option<Arc<dyn Sandbox>>,
        timeout_secs: u64,
        build_timeout_secs: u64,
        parallelism: usize,
        golangci_config: String,
        tool_provider: Option<Arc<dyn agent_core::ToolProvider>>,
    ) -> Self {
        self.sandbox = sandbox;
        self.analyze_timeout_secs = timeout_secs.max(1);
        self.collectors.push(Box::new(AnalyzerCollector {
            timeout_secs: self.analyze_timeout_secs,
            build_timeout_secs: build_timeout_secs.clamp(1, MAX_BUILD_TIMEOUT_SECS),
            parallelism: parallelism.max(1),
            golangci_config,
            tool_provider,
        }));
        self
    }

    /// Enable the signature-diff collector (`[review] signatures = true`). Pure
    /// in-process (reads blobs + a regex scan); bounded by the fan-out deadline.
    pub fn with_signatures(mut self) -> Self {
        self.collectors.push(Box::new(SignatureCollector));
        self
    }

    /// Enable the call-graph collector (`[review] callgraph = true`). Shells out to
    /// the pinned `agent-go-ast` helper via the sandbox (fail-soft without one).
    pub fn with_callgraph(mut self, sandbox: Option<Arc<dyn Sandbox>>, timeout_secs: u64) -> Self {
        if self.sandbox.is_none() {
            self.sandbox = sandbox;
        }
        self.collectors.push(Box::new(CallGraphCollector {
            timeout_secs: timeout_secs.max(1),
        }));
        self
    }

    /// Enable the code-style collector (`[review] style = true`). Pure in-process
    /// (blob reads + counting + commit log); bounded by the fan-out deadline.
    pub fn with_style(mut self, commit_sample: usize) -> Self {
        self.collectors
            .push(Box::new(StyleCollector { commit_sample }));
        self
    }

    /// Enable the cheap-LLM summaries collector (`[review] summaries = true`). Fans
    /// jobs over the pool; skips fail-soft when no pool / no healthy member.
    pub fn with_summaries(mut self, pool: Option<Arc<dyn LlmPool>>) -> Self {
        self.collectors.push(Box::new(SummaryCollector { pool }));
        self
    }

    /// Add the co-change collector (historical coupling / missing-partner signal).
    /// `window` is the history depth in commits (clamped ≥ 1).
    #[must_use]
    pub fn with_cochange(mut self, window: usize) -> Self {
        self.collectors.push(Box::new(CoChangeCollector { window }));
        self
    }

    /// Add the churn/ownership collector (bus factor + churn trend per changed file).
    /// `window` is the history depth in commits (clamped ≥ 1).
    #[must_use]
    pub fn with_churn(mut self, window: usize) -> Self {
        self.collectors.push(Box::new(ChurnCollector { window }));
        self
    }

    /// Enable the shellcheck collector (review-fleet C12, `[review] shellcheck = true`).
    /// Runs `shellcheck` on the diff's shell scripts via the sandbox (fail-soft without
    /// one), enforcing the **no-ignores** rule.
    pub fn with_shellcheck(mut self, sandbox: Option<Arc<dyn Sandbox>>, timeout_secs: u64) -> Self {
        if self.sandbox.is_none() {
            self.sandbox = sandbox;
        }
        self.collectors.push(Box::new(ShellcheckCollector {
            timeout_secs: timeout_secs.max(1),
        }));
        self
    }

    /// Enable the go-checks collector (review-fleet C12 + review-analysis-depth Inc 5b).
    /// `race_bench` runs `go test -race` (data races) + `go test -bench` (perf);
    /// `coverage` runs `go test -cover` and flags changed packages below `coverage_min`
    /// percent. Both **execute the reviewed code** under the sandbox with the network off
    /// (fail-soft without a sandbox / Go toolchain / tests). The caller adds the collector
    /// only when at least one sub-run is enabled.
    pub fn with_go_checks(
        mut self,
        sandbox: Option<Arc<dyn Sandbox>>,
        timeout_secs: u64,
        race_bench: bool,
        coverage: bool,
        coverage_min: u8,
    ) -> Self {
        if self.sandbox.is_none() {
            self.sandbox = sandbox;
        }
        self.collectors.push(Box::new(GoChecksCollector {
            timeout_secs: timeout_secs.max(1),
            race_bench,
            coverage,
            coverage_min: coverage_min.min(100),
        }));
        self
    }

    /// Enable the nearby-similar collector (review-fleet C12, `[review] nearby = true`).
    /// Read-only: uses the injected `SearchBackend` to find existing code resembling the
    /// change (fail-soft without a search backend).
    pub fn with_nearby(mut self) -> Self {
        self.collectors.push(Box::new(NearbyCollector));
        self
    }

    fn emit(&self, ev: ReviewEvent) {
        if let Some(o) = &self.observer {
            o(ev);
        }
    }

    /// Emit one `ReviewEvent::Findings` per `(tool, severity, in_change)` bucket of an
    /// `AnalysisReport` — shared by the analyzer and the C12 findings-shaped collectors.
    fn emit_findings(&self, report: &agent_core::AnalysisReport) {
        let mut buckets: BTreeMap<(String, String, bool), u32> = BTreeMap::new();
        for f in &report.findings {
            *buckets
                .entry((f.tool.clone(), f.severity.clone(), f.in_change))
                .or_insert(0) += 1;
        }
        for ((tool, severity, in_change), count) in buckets {
            self.emit(ReviewEvent::Findings {
                tool,
                severity,
                in_change,
                count,
            });
        }
    }

    /// A PR's base: its target branch, from the forge, fetched up to date first, and
    /// when the PR was opened (Unix ms, `0` when the forge didn't say).
    async fn pr_base(&self, n: u64) -> Result<(String, u64)> {
        let forge = self.forge.as_ref().ok_or_else(|| {
            Error::Config("no forge configured; cannot resolve a PR number".into())
        })?;
        let pr = forge.get_pr(n).await?;
        // Bring the base (the PR's target branch) up to date first, writing
        // its branch ref, so the diff runs against today's base and not
        // whatever the reused mirror last saw: a stale base turns a one-file
        // PR into every commit merged since, and a base the mirror never had
        // fails the diff outright. Best-effort: a failure only risks a stale
        // base, and the name is validated by the backend (it is forge data).
        if let Err(e) = self.repo.fetch_branch(&pr.target_branch).await {
            tracing::warn!(pr = n, error = %e,
                "review: refreshing the PR's base branch failed; diffing against the last-known base");
        }
        Ok((pr.target_branch, pr.created_at_ms))
    }

    /// Resolve a target to concrete base/head revisions (+ context). A PR needs
    /// the forge; a branch name is validated fail-closed before it touches git.
    async fn resolve(&self, target: &ReviewTarget) -> Result<Resolved> {
        // A caller-fetched head is checked before any repo or forge work.
        if let ReviewTarget::PrAt { head, .. } = target {
            if !is_object_id(head) {
                return Err(Error::Config(format!(
                    "PR head `{head}` is not a full object id (rejected before touching git)"
                )));
            }
        }
        let branches = self.repo.branches().await.unwrap_or_default();
        let branch_names: Vec<String> = branches.into_iter().map(|(n, _)| n).collect();
        let default_branch = pick_default(&branch_names);

        let mut pr_created_at_ms = 0;
        let (base_label, head_label) = match target {
            ReviewTarget::Pr(n) => {
                let (base, created) = self.pr_base(*n).await?;
                pr_created_at_ms = created;
                // A PullRequest carries only a branch name, never a head SHA, and
                // the forge PR head ref (`refs/pull/<N>/head`, …) isn't in a
                // default fetch — so on a fresh mirror `source_branch` never
                // resolves (always, for fork PRs). Resolve the head fork-correctly
                // via the namespaced PR ref (never `source_branch`, which can
                // collide with an unrelated local branch). Always fetched, and a
                // failure fails the review: the local ref survives a force-push, so
                // standing it in would review the old head.
                (base, self.repo.fetch_pr(*n).await?.0)
            }
            // The caller (the fleet) fetched this head itself, checked above.
            ReviewTarget::PrAt { number, head } => {
                let (base, created) = self.pr_base(*number).await?;
                pr_created_at_ms = created;
                (base, head.clone())
            }
            ReviewTarget::Branch(b) => {
                if !safe_segment(b) {
                    return Err(Error::Config(format!(
                        "unsafe branch name `{b}` (rejected before touching git)"
                    )));
                }
                (default_branch.clone(), b.clone())
            }
            ReviewTarget::WorkingTree => (default_branch.clone(), "HEAD".to_string()),
            ReviewTarget::Revs { base, head } => {
                // Explicit revisions (commit ids / refs). Validated fail-closed
                // before git resolves them — a sweep feeds these, and they are
                // otherwise attacker-adjacent.
                if !safe_rev(base) || !safe_rev(head) {
                    return Err(Error::Config(format!(
                        "unsafe revision in `{base}..{head}` (rejected before touching git)"
                    )));
                }
                (base.clone(), head.clone())
            }
        };

        Ok(Resolved {
            base: Revision::from(base_label.clone()),
            head: Revision::from(head_label.clone()),
            base_label,
            head_label,
            default_branch,
            branch_names,
            pr_created_at_ms,
        })
    }
}

#[async_trait]
impl ReviewCollector for ReviewOrchestrator {
    fn name(&self) -> &str {
        "orchestrator"
    }

    fn time_budget(&self) -> Option<Duration> {
        Some(self.collect_deadline())
    }

    async fn collect(&self, target: &ReviewTarget) -> Result<ReviewFacts> {
        let started = Instant::now();
        let r = self.resolve(target).await?;
        let ctx = CollectCtx {
            repo_root: self.repo_root.clone(),
            base: r.base,
            head: r.head,
            base_label: r.base_label.clone(),
            head_label: r.head_label.clone(),
            default_branch: r.default_branch,
            repo: self.repo.clone(),
            search: self.search.clone(),
            branch_names: r.branch_names,
            sandbox: self.sandbox.clone(),
            unproven: Default::default(),
        };

        let span = tracing::info_span!(
            "review.collect",
            base = %ctx.base_label,
            head = %ctx.head_label,
        );
        // The base-side generated probe runs beside the collectors, under the
        // fan-out default deadline (the call graph shares it); the digest below
        // only reads what it found, so it never adds time after the fan-out.
        let probe = tokio::time::timeout(self.deadline, ctx.unproven_generated());
        let (outputs, _) = async {
            futures_util::future::join(
                futures_util::future::join_all(
                    self.collectors
                        .iter()
                        .map(|c| run_one(c.as_ref(), &ctx, c.deadline(self.deadline))),
                ),
                probe,
            )
            .await
        }
        .instrument(span)
        .await;

        let mut facts = ReviewFacts::default();
        facts.meta.base_rev = r.base_label;
        facts.meta.head_rev = r.head_label;
        facts.meta.pr_created_at_ms = r.pr_created_at_ms;
        for out in outputs {
            facts.meta.collectors.push(CollectorStatus {
                collector: out.name.to_string(),
                status: out.status,
                reason: out.reason,
                duration_ms: out.duration_ms,
            });
            self.emit(ReviewEvent::Collector {
                collector: out.name.to_string(),
                status: out.status,
                duration_ms: out.duration_ms,
            });
            match out.fragment {
                Some(FactFragment::RepoChange { change, git_state }) => {
                    self.emit(ReviewEvent::ChangeFiles {
                        n: change.files.len().min(u32::MAX as usize) as u32,
                    });
                    self.emit(ReviewEvent::GitState {
                        relationship: git_state.relationship.as_str(),
                        host: git_state.host.as_str(),
                        project: git_state.project.as_str(),
                    });
                    facts.change = change;
                    facts.git_state = git_state;
                }
                Some(FactFragment::Analysis { report }) => {
                    // Aggregate findings into (tool, severity, in_change) buckets
                    // for the counter, then keep the report.
                    let mut buckets: BTreeMap<(String, String, bool), u32> = BTreeMap::new();
                    for f in &report.findings {
                        *buckets
                            .entry((f.tool.clone(), f.severity.clone(), f.in_change))
                            .or_insert(0) += 1;
                    }
                    for ((tool, severity, in_change), count) in buckets {
                        self.emit(ReviewEvent::Findings {
                            tool,
                            severity,
                            in_change,
                            count,
                        });
                    }
                    facts.analysis = report;
                }
                Some(FactFragment::Signatures { report }) => {
                    // Count changed signatures by (lang, kind) for the metric.
                    let mut buckets: BTreeMap<(String, String), u32> = BTreeMap::new();
                    for c in &report.changes {
                        *buckets.entry((c.lang.clone(), c.kind.clone())).or_insert(0) += 1;
                    }
                    for ((lang, kind), count) in buckets {
                        self.emit(ReviewEvent::Signatures { lang, kind, count });
                    }
                    facts.signatures = report;
                }
                Some(FactFragment::CallGraph { graph }) => {
                    self.emit(ReviewEvent::CallGraph {
                        nodes: graph.nodes.len().min(u32::MAX as usize) as u32,
                        edges: graph.edges.len().min(u32::MAX as usize) as u32,
                    });
                    facts.callgraph = graph;
                }
                Some(FactFragment::Style { facts: style }) => {
                    self.emit(ReviewEvent::Style {
                        diff_matches: style.diff_matches_style,
                    });
                    facts.style = style;
                }
                Some(FactFragment::Summaries { report }) => {
                    self.emit(ReviewEvent::Summaries {
                        requested: report.requested,
                        produced: report.produced,
                        omitted: report.omitted,
                    });
                    facts.summaries = report;
                }
                Some(FactFragment::CoChange { report }) => {
                    self.emit(ReviewEvent::CoChange {
                        entries: report.entries.len() as u32,
                        missing: report.missing_partners,
                    });
                    facts.cochange = report;
                }
                Some(FactFragment::Churn { report }) => {
                    self.emit(ReviewEvent::Churn {
                        files: report.files.len() as u32,
                        single_owner: report.files.iter().filter(|f| f.bus_factor <= 1).count()
                            as u32,
                    });
                    facts.churn = report;
                }
                // review-fleet C12 collectors: each an AnalysisReport into its own slot.
                // Findings events are emitted uniformly so the metrics see them like the
                // analyzer's.
                Some(FactFragment::Shellcheck { report }) => {
                    self.emit_findings(&report);
                    facts.shellcheck = report;
                }
                Some(FactFragment::GoChecks { report }) => {
                    self.emit_findings(&report);
                    facts.go_checks = report;
                }
                Some(FactFragment::Nearby { report }) => {
                    self.emit_findings(&report);
                    facts.nearby = report;
                }
                None => {}
            }
        }

        // Post-fan-out synthesis: blend the call graph (centrality) + churn (bus
        // factor / trend) into per-file salience verdicts. Runs here, not as a
        // collector, because it needs two collectors' facts at once.
        facts.salience = crate::salience::compute(&facts);
        if !facts.salience.files.is_empty() {
            let critical = facts
                .salience
                .files
                .iter()
                .filter(|f| f.class == "CriticalSilo" || f.class == "FoundationalStable")
                .count() as u32;
            self.emit(ReviewEvent::Salience {
                files: facts.salience.files.len() as u32,
                critical,
            });
        }

        // Risk synthesis: fold every signal into one canonical per-file score + the
        // gate verdict. Also post-fan-out (it reads the other collectors' facts).
        facts.risk = crate::risk::compute(&facts, self.gate_threshold);
        if !facts.risk.files.is_empty() {
            self.emit(ReviewEvent::Risk {
                files: facts.risk.files.len() as u32,
                max_score: facts.risk.max_score,
                gate_failed: facts.risk.gate_failed,
            });
        }

        // Analysis digest: fold every analysis report's findings into one deduped,
        // risk-ranked, rule-bucketed section. Runs last — it reads the assembled
        // findings AND the risk scores computed just above. Purely tool-derived.
        // Generated code first: its findings rank last and are tallied apart. A
        // changed file is trusted as generated only if its base side already was
        // (probed during the fan-out, shared with the call graph); with no diff, or
        // a probe that didn't finish in time, nothing is.
        if let Some(Some(unproven)) = ctx.unproven.get() {
            crate::digest::tag_generated(&mut facts, &self.repo_root, unproven);
        }
        facts.digest = crate::digest::compute(&facts);

        // Stage 3 (Inc 4): on a findings-heavy PR, add a cheap local-LLM prose
        // summary of the digest — the one soft analysis field, gated + fail-soft.
        if let Some(pool) = &self.digest_pool {
            if crate::digest::should_summarize(&facts.digest) {
                facts.digest_summary = crate::digest::summarize(pool.clone(), &facts.digest).await;
            }
        }

        let total_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
        facts.meta.total_ms = total_ms;
        facts.meta.repo_hash = repo_hash(&facts.git_state, &self.repo_root);
        self.emit(ReviewEvent::Collect { total_ms });
        Ok(facts)
    }
}

struct Ran {
    name: &'static str,
    status: CollectStatus,
    reason: String,
    duration_ms: u32,
    fragment: Option<FactFragment>,
}

/// Run one collector under a deadline **and** panic isolation — a slow or
/// panicking collector fails its own slot, never the fan-out.
async fn run_one(c: &dyn FactCollector, ctx: &CollectCtx, deadline: Duration) -> Ran {
    let name = c.name();
    let span = tracing::info_span!("review.collector", collector = name);
    let started = Instant::now();
    let guarded = AssertUnwindSafe(c.collect(ctx)).catch_unwind();
    let out = match tokio::time::timeout(deadline, guarded)
        .instrument(span)
        .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(_panic)) => CollectorOutput::failed("collector panicked"),
        Err(_elapsed) => CollectorOutput::failed("deadline exceeded"),
    };
    let duration_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
    Ran {
        name,
        status: out.status,
        reason: out.reason,
        duration_ms,
        fragment: out.fragment,
    }
}

/// Pick the repo's default branch from its branch names. Prefers the usual names
/// among local heads (those without a `remote/` prefix), else the first head.
fn pick_default(names: &[String]) -> String {
    let locals: Vec<&String> = names.iter().filter(|n| !n.contains('/')).collect();
    for pref in ["main", "master", "develop", "trunk"] {
        if locals.iter().any(|n| n.as_str() == pref) {
            return pref.to_string();
        }
    }
    locals
        .first()
        .map(|s| (*s).clone())
        .or_else(|| names.first().cloned())
        .unwrap_or_else(|| "main".to_string())
}

fn repo_hash(gs: &GitState, root: &Path) -> String {
    if gs.remote_url_hash.is_empty() {
        fnv1a_hex(root.to_string_lossy().as_bytes())
    } else {
        gs.remote_url_hash.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{Oid, PullRequest};
    use rstest::rstest;
    use std::sync::Mutex;

    /// A `RepoBackend` double for the PR-fetch path: the boring reads delegate to
    /// `FixtureRepo`, but `resolve` of a `refs/fleet/pr/*` ref is toggleable (PR
    /// already present vs. not) and `fetch_pr` records its calls and returns a
    /// canned head oid — so we can assert exactly when the orchestrator fetches.
    struct PrFakeRepo {
        inner: agent_testkit::FixtureRepo,
        /// Whether a `refs/fleet/pr/*` ref already resolves (PR head present).
        pr_present: bool,
        /// PR numbers passed to `fetch_pr`, in order.
        fetched: Arc<Mutex<Vec<u64>>>,
        /// The head oid `fetch_pr` yields (the PR's current head).
        head_oid: String,
        /// The oid a present local PR ref resolves to (the last-fetched head).
        local_oid: String,
        /// `fetch_pr` fails (offline, no remote).
        fetch_fails: bool,
        /// Every file read hangs (a stuck base probe).
        hang_reads: bool,
    }

    impl PrFakeRepo {
        fn new(pr_present: bool) -> Self {
            Self {
                inner: agent_testkit::FixtureRepo::new().with_branch("main", "0".repeat(40)),
                pr_present,
                fetched: Arc::new(Mutex::new(Vec::new())),
                head_oid: "a".repeat(40),
                local_oid: "b".repeat(40),
                fetch_fails: false,
                hang_reads: false,
            }
        }
    }

    #[async_trait]
    impl RepoBackend for PrFakeRepo {
        async fn resolve(&self, rev: &Revision) -> Result<Oid> {
            if rev.as_str().starts_with("refs/fleet/pr/") {
                return if self.pr_present {
                    Ok(Oid(self.local_oid.clone()))
                } else {
                    Err(Error::Repo("no such local PR ref (not fetched)".into()))
                };
            }
            self.inner.resolve(rev).await
        }
        async fn fetch_pr(&self, number: u64) -> Result<Revision> {
            self.fetched.lock().unwrap().push(number);
            if self.fetch_fails {
                return Err(Error::Repo("fetch failed (offline)".into()));
            }
            Ok(Revision::from(self.head_oid.clone()))
        }
        async fn fetch_branch(&self, branch: &str) -> Result<()> {
            self.inner.fetch_branch(branch).await
        }
        async fn read_file(&self, rev: &Revision, path: &Path) -> Result<agent_core::BlobContent> {
            if self.hang_reads {
                std::future::pending::<()>().await;
            }
            self.inner.read_file(rev, path).await
        }
        async fn list_tree(
            &self,
            rev: &Revision,
            path: &Path,
            recursive: bool,
        ) -> Result<Vec<agent_core::TreeEntry>> {
            self.inner.list_tree(rev, path, recursive).await
        }
        async fn diff(
            &self,
            base: &Revision,
            target: &Revision,
            globs: &[String],
        ) -> Result<agent_core::DiffResult> {
            self.inner.diff(base, target, globs).await
        }
        async fn grep(
            &self,
            rev: &Revision,
            pattern: &str,
            globs: &[String],
            limit: usize,
        ) -> Result<Vec<agent_core::GrepHit>> {
            self.inner.grep(rev, pattern, globs, limit).await
        }
        async fn log(
            &self,
            rev: &Revision,
            path: Option<&Path>,
            limit: usize,
        ) -> Result<Vec<agent_core::CommitInfo>> {
            self.inner.log(rev, path, limit).await
        }
        async fn branches(&self) -> Result<Vec<(String, Oid)>> {
            self.inner.branches().await
        }
        async fn status(&self) -> Result<agent_core::RepoStatus> {
            self.inner.status().await
        }
        async fn fetch(&self) -> Result<agent_core::RepoStatus> {
            self.inner.fetch().await
        }
        async fn worktree_add(
            &self,
            spec: &agent_core::WorktreeSpec,
        ) -> Result<agent_core::WorktreeHandle> {
            self.inner.worktree_add(spec).await
        }
        async fn worktree_list(&self) -> Result<Vec<agent_core::WorktreeHandle>> {
            self.inner.worktree_list().await
        }
        async fn worktree_remove(&self, id: &str) -> Result<()> {
            self.inner.worktree_remove(id).await
        }
        async fn checkpoint(
            &self,
            worktree_id: &str,
            name: &str,
        ) -> Result<agent_core::Checkpoint> {
            self.inner.checkpoint(worktree_id, name).await
        }
        async fn push(&self, checkpoint: &agent_core::Checkpoint, remote_ref: &str) -> Result<()> {
            self.inner.push(checkpoint, remote_ref).await
        }
    }

    /// A `Forge` double returning one canned PR (`main` ← `feature`). Only
    /// `get_pr` is exercised; the rest are never called on the resolve path.
    struct FakeForge {
        pr: PullRequest,
    }

    #[async_trait]
    impl Forge for FakeForge {
        fn name(&self) -> &str {
            "github"
        }
        async fn get_pr(&self, _number: u64) -> Result<PullRequest> {
            Ok(self.pr.clone())
        }
        async fn list_prs(&self, _page: u32) -> Result<agent_core::Page<PullRequest>> {
            unimplemented!("not on the resolve path")
        }
        async fn list_issues(&self, _page: u32) -> Result<agent_core::Page<agent_core::Issue>> {
            unimplemented!("not on the resolve path")
        }
        async fn import_issue(&self, _number: u64) -> Result<agent_core::Issue> {
            unimplemented!("not on the resolve path")
        }
        async fn create_pr(&self, _req: &agent_core::CreatePrRequest) -> Result<PullRequest> {
            unimplemented!("not on the resolve path")
        }
        async fn comment(&self, _number: u64, _body: &str) -> Result<agent_core::Comment> {
            unimplemented!("not on the resolve path")
        }
        async fn review_pr(
            &self,
            _number: u64,
            _verdict: agent_core::ReviewVerdict,
            _body: &str,
        ) -> Result<agent_core::Comment> {
            unimplemented!("not on the resolve path")
        }
    }

    fn canned_pr() -> PullRequest {
        PullRequest {
            number: 7,
            title: "t".into(),
            body: "b".into(),
            state: "open".into(),
            author: "a".into(),
            url: "u".into(),
            source_branch: "feature".into(),
            target_branch: "main".into(),
            draft: false,
            head_sha: String::new(),
            created_at_ms: 0,
        }
    }

    fn orchestrator(repo: Arc<dyn RepoBackend>) -> ReviewOrchestrator {
        orchestrator_for(repo, canned_pr())
    }

    fn orchestrator_for(repo: Arc<dyn RepoBackend>, pr: PullRequest) -> ReviewOrchestrator {
        ReviewOrchestrator::new("/fixture", repo, None, Some(Arc::new(FakeForge { pr })))
    }

    /// Resolving a PR refreshes its target branch (the diff base) before the diff,
    /// best-effort: a failed refresh still resolves, against the last-known base.
    #[rstest]
    // desc: a main-targeted PR. expect: `main` refreshed once, base = main.
    #[case::positive_main_target_refreshed("main", false)]
    // desc: a staging-targeted PR (nixpkgs). expect: `staging` refreshed, not main.
    #[case::positive_staging_target_refreshed("staging", false)]
    // desc: the refresh fails. expect: resolve still succeeds with the same base.
    #[case::negative_refresh_failure_is_soft("main", true)]
    // desc: a target branch with a `/`. expect: passed through as-is; the backend
    // validates it (agent-git `safe_branch`).
    #[case::corner_slashed_target_passed_to_backend("release/25.11", false)]
    // desc: a hostile target name. expect: handed to the backend unchanged (which
    // rejects it); resolve itself doesn't build a refspec from it.
    #[case::adversarial_hostile_target_left_to_backend("x:refs/heads/main", true)]
    #[tokio::test]
    async fn pr_base_branch_refreshed_before_diff(#[case] target: &str, #[case] fail: bool) {
        let mut inner = agent_testkit::FixtureRepo::new().with_branch("main", "0".repeat(40));
        if fail {
            inner = inner.with_failing_fetch();
        }
        let calls = inner.clone();
        let repo = Arc::new(PrFakeRepo {
            inner,
            ..PrFakeRepo::new(true)
        });
        let mut pr = canned_pr();
        pr.target_branch = target.into();
        let r = orchestrator_for(repo, pr)
            .resolve(&ReviewTarget::Pr(7))
            .await
            .expect("a refresh failure never fails resolve");
        assert_eq!(calls.fetch_branch_calls(), vec![target.to_string()]);
        assert_eq!(r.base.as_str(), target, "base is the PR target branch");
    }

    /// Which head a `--review <PR#>` lands on: always the fetched one, whatever
    /// the local ref says; a failed fetch fails the review.
    #[rstest]
    // desc: a fresh mirror. expect: fetched once, reviews the PR head.
    #[case::positive_fresh_mirror_fetches(false, false, Some('a'))]
    // desc: the local ref is from before a force-push. expect: fetched, the new
    // head wins over the stale ref.
    #[case::adversarial_force_pushed_stale_ref_not_reviewed(true, false, Some('a'))]
    // desc: offline, an earlier fetch left a local ref. expect: the fetch error,
    // not the possibly stale local head.
    #[case::negative_fetch_fails_with_local_errs(true, true, None)]
    // desc: offline and never fetched. expect: the fetch error.
    #[case::negative_fetch_fails_without_local_errs(false, true, None)]
    #[tokio::test]
    async fn review_pr_resolves_the_fetched_head(
        #[case] pr_present: bool,
        #[case] fetch_fails: bool,
        #[case] want: Option<char>,
    ) {
        let repo = Arc::new(PrFakeRepo {
            fetch_fails,
            ..PrFakeRepo::new(pr_present)
        });
        let fetched = repo.fetched.clone();
        let got = orchestrator(repo).resolve(&ReviewTarget::Pr(7)).await;

        assert_eq!(&*fetched.lock().unwrap(), &[7], "always fetched once");
        match want {
            Some(c) => {
                let r = got.expect("resolves");
                assert_eq!(r.head.as_str(), c.to_string().repeat(40));
                assert_eq!(r.base.as_str(), "main", "base is the PR target branch");
            }
            None => assert!(got.is_err(), "no head to review"),
        }
    }

    /// When the PR was opened rides from the forge's `PullRequest` onto the resolved
    /// target (and from there `facts.meta.pr_created_at_ms`); a non-PR review has none.
    #[rstest]
    // desc: `--review <PR#>`. expect: the forge's opened time.
    #[case::positive_pr(ReviewTarget::Pr(7), 1_795_183_385_000, 1_795_183_385_000)]
    // desc: the fleet's pre-fetched head. expect: the forge's opened time too.
    #[case::positive_pr_at(ReviewTarget::PrAt { number: 7, head: "c".repeat(40) }, 1_795_183_385_000, 1_795_183_385_000)]
    // desc: the forge gave no time. expect: 0, unknown.
    #[case::corner_forge_unknown(ReviewTarget::Pr(7), 0, 0)]
    // desc: a branch review, even with a PR on the forge. expect: 0, no PR time.
    #[case::negative_branch_review(ReviewTarget::Branch("feature".into()), 1_795_183_385_000, 0)]
    // desc: u64::MAX from a hostile forge double. expect: carried as-is; the render
    // side bounds it (`utc_time`, `review_times.dart`).
    #[case::boundary_u64_max(ReviewTarget::Pr(7), u64::MAX, u64::MAX)]
    #[tokio::test]
    async fn resolve_carries_pr_created_at(
        #[case] target: ReviewTarget,
        #[case] forge_ms: u64,
        #[case] want: u64,
    ) {
        let repo = Arc::new(PrFakeRepo::new(true));
        let mut pr = canned_pr();
        pr.created_at_ms = forge_ms;
        let r = orchestrator_for(repo, pr)
            .resolve(&target)
            .await
            .expect("resolves");
        assert_eq!(r.pr_created_at_ms, want);
    }

    /// A head the caller already fetched (the fleet) is used as given, never
    /// fetched again; anything but a full hex object id is refused before git.
    #[rstest]
    #[case::positive_sha1(&"c".repeat(40), true)]
    #[case::boundary_sha256(&"d".repeat(64), true)]
    #[case::boundary_one_short(&"c".repeat(39), false)]
    #[case::boundary_one_long(&"c".repeat(41), false)]
    #[case::boundary_sha256_one_long(&"d".repeat(65), false)]
    #[case::negative_uppercase(&"C".repeat(40), false)]
    #[case::negative_symbolic_ref("HEAD", false)]
    #[case::negative_empty("", false)]
    #[case::adversarial_option_injection("--upload-pack=x", false)]
    #[case::adversarial_range(&format!("{}..{}", "c".repeat(19), "c".repeat(19)), false)]
    #[case::adversarial_ref_path("refs/heads/main", false)]
    #[tokio::test]
    async fn review_pr_at_uses_the_given_head(#[case] head: &str, #[case] ok: bool) {
        let repo = Arc::new(PrFakeRepo::new(true));
        let fetched = repo.fetched.clone();
        let got = orchestrator(repo)
            .resolve(&ReviewTarget::PrAt {
                number: 7,
                head: head.to_string(),
            })
            .await;

        assert!(
            fetched.lock().unwrap().is_empty(),
            "the head is never fetched again"
        );
        if ok {
            let r = got.expect("resolves");
            assert_eq!(r.head.as_str(), head, "the given head, not the local ref");
            assert_eq!(r.base.as_str(), "main", "base is the PR target branch");
        } else {
            assert!(got.is_err(), "`{head}` must be refused");
        }
    }

    /// A base read that never returns can't hold `collect` past the fan-out: the
    /// generated probe runs beside the collectors under the same deadline, and the
    /// digest only reads what it found.
    #[tokio::test]
    async fn adversarial_hanging_base_probe_is_bounded() {
        let mut repo = PrFakeRepo::new(true);
        repo.inner = repo.inner.with_diff(vec![agent_core::FileDiff {
            change: agent_core::ChangeKind::Modified,
            old_path: Some("x/a.go".into()),
            new_path: Some("x/a.go".into()),
            old_oid: None,
            new_oid: None,
            additions: 1,
            deletions: 0,
            patch: "@@ -1 +1 @@\n+a\n".into(),
        }]);
        repo.hang_reads = true;
        let o = orchestrator(Arc::new(repo)).with_deadline(Duration::from_millis(200));
        let started = std::time::Instant::now();
        let facts = tokio::time::timeout(Duration::from_secs(10), o.collect(&ReviewTarget::Pr(7)))
            .await
            .expect("collect is bounded by the fan-out deadline")
            .expect("collect");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        assert!(facts.analysis.findings.iter().all(|f| !f.generated));
    }

    /// A collector that takes `takes` and asks for `wants` (or the default).
    struct Sleepy {
        takes: Duration,
        wants: Option<Duration>,
    }

    #[async_trait]
    impl FactCollector for Sleepy {
        fn name(&self) -> &'static str {
            "sleepy"
        }
        async fn collect(&self, _ctx: &CollectCtx) -> CollectorOutput {
            tokio::time::sleep(self.takes).await;
            CollectorOutput::skipped("done")
        }
        fn deadline(&self, default: Duration) -> Duration {
            self.wants.unwrap_or(default)
        }
    }

    fn sleepy_ctx() -> CollectCtx {
        CollectCtx {
            repo_root: PathBuf::from("."),
            base: Revision::from("0".repeat(40)),
            head: Revision::from("0".repeat(40)),
            base_label: "main".into(),
            head_label: "head".into(),
            default_branch: "main".into(),
            repo: Arc::new(agent_testkit::FixtureRepo::new()),
            search: None,
            branch_names: Vec::new(),
            unproven: Default::default(),
            sandbox: None,
        }
    }

    /// The fan-out honours each collector's own deadline. Each row: how long the
    /// collector takes, the deadline it asks for, and whether it finishes.
    #[rstest::rstest]
    #[case::positive_longer_deadline_lets_it_finish(
        "a collector that asks for longer runs past the default",
        120,
        Some(5_000),
        true
    )]
    #[case::negative_default_cuts_it_off(
        "without the hook the default deadline applies",
        120,
        None,
        false
    )]
    #[case::corner_shorter_ask_is_honoured(
        "a collector may also ask for less",
        120,
        Some(10),
        false
    )]
    #[case::boundary_fast_collector_unaffected(
        "a fast collector finishes under the default",
        0,
        None,
        true
    )]
    #[tokio::test]
    async fn collector_deadline_cases(
        #[case] description: &str,
        #[case] takes_ms: u64,
        #[case] wants_ms: Option<u64>,
        #[case] finishes: bool,
    ) {
        let c = Sleepy {
            takes: Duration::from_millis(takes_ms),
            wants: wants_ms.map(Duration::from_millis),
        };
        let default = Duration::from_millis(40);
        let ran = run_one(&c, &sleepy_ctx(), c.deadline(default)).await;
        assert_eq!(
            ran.reason != "deadline exceeded",
            finishes,
            "{description}: {}",
            ran.reason
        );
    }

    /// `with_analyzer` clamps its knobs before the analyzer sees them; the resulting
    /// deadline (from a zero fan-out default) shows what survived the clamp.
    #[rstest::rstest]
    #[case::positive_defaults(
        "the shipped defaults: 45s lint, 600s build, 4 slots",
        45,
        600,
        4,
        735
    )]
    #[case::boundary_zeros_raise_to_one("zero timeouts and parallelism become 1", 0, 0, 0, 52)]
    #[case::boundary_build_at_cap(
        "a build timeout of exactly the cap is kept",
        45,
        3_600,
        4,
        3_735
    )]
    #[case::boundary_build_over_cap("one second over the cap is clamped", 45, 3_601, 4, 3_735)]
    #[case::adversarial_huge_build_timeout(
        "u64::MAX build timeout is capped at an hour",
        45,
        u64::MAX,
        4,
        3_735
    )]
    fn with_analyzer_clamp_cases(
        #[case] description: &str,
        #[case] timeout_secs: u64,
        #[case] build_timeout_secs: u64,
        #[case] parallelism: usize,
        #[case] want_deadline_secs: u64,
    ) {
        let o = orchestrator(Arc::new(PrFakeRepo::new(true))).with_analyzer(
            None,
            timeout_secs,
            build_timeout_secs,
            parallelism,
            String::new(),
            None,
        );
        let analyzer = o.collectors.last().expect("analyzer pushed");
        assert_eq!(analyzer.name(), "analyzer", "{description}");
        assert_eq!(
            analyzer.deadline(Duration::ZERO),
            Duration::from_secs(want_deadline_secs),
            "{description}"
        );
    }

    /// `collect_deadline` is the slowest collector's deadline, never under the default.
    #[rstest::rstest]
    #[case::positive_analyzer_stretches(
        "the analyzer's 735s outlasts a 60s default",
        60,
        true,
        735
    )]
    #[case::positive_no_stretch("without the analyzer the default is the bound", 60, false, 60)]
    #[case::corner_default_wins("a default above the analyzer's deadline is kept", 900, true, 900)]
    #[case::boundary_zero_default(
        "a zero default still allows the analyzer its time",
        0,
        true,
        735
    )]
    #[case::adversarial_huge_default(
        "a huge default is returned, not overflowed",
        u64::MAX,
        true,
        u64::MAX
    )]
    fn collect_deadline_cases(
        #[case] description: &str,
        #[case] default_secs: u64,
        #[case] analyzer: bool,
        #[case] want_secs: u64,
    ) {
        let mut o = orchestrator(Arc::new(PrFakeRepo::new(true)))
            .with_deadline(Duration::from_secs(default_secs));
        if analyzer {
            o = o.with_analyzer(None, 45, 600, 4, String::new(), None);
        }
        assert_eq!(
            o.collect_deadline(),
            Duration::from_secs(want_secs),
            "{description}"
        );
    }
}
