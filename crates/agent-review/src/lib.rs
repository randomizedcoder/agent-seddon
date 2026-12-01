//! Code-review flow: grounded fact collection.
//!
//! Implements the `agent-core` [`agent_core::ReviewCollector`] seam
//! ([`ReviewOrchestrator`]). Everything here is deterministic over injected trait
//! objects; the model is only ever asked to summarize, never to supply a fact.
//! Task-mode detection (which decides when work *is* a review) is a general
//! capability that now lives in `agent-mode`. See `docs/design/code-review/` and
//! `docs/design/adaptive-cognition/01-mode.md`.

mod analyzer;
mod callgraph;
mod churn;
mod cochange;
mod collector;
pub mod condense;
mod digest;
mod gochecks;
mod gomod;
mod nearby;
mod orchestrator;
pub mod post;
mod repo_facts;
mod risk;
mod salience;
mod shellcheck;
mod signatures;
mod style;
mod summaries;
mod util;

pub use orchestrator::{ReviewEvent, ReviewObserver, ReviewOrchestrator};

use agent_core::ReviewFacts;
use util::is_noisy;

/// The largest number of changed files listed verbatim in a rendered bundle; the
/// rest are summarized as a count (bounded output over an attacker-influenced diff).
const MAX_LISTED_FILES: usize = 200;
/// Default rendered-context byte budget (diff hunks fill what remains after the
/// always-included facts). `0` ⇒ unbounded. Config: `[review] context_budget_bytes`.
pub const DEFAULT_CONTEXT_BUDGET: usize = 24_000;

/// Render a grounded fact bundle as a human/model-readable block — hard facts
/// first, clearly labelled tool-derived, at the default byte budget. Injected as
/// context in-loop, or printed by `agent --review`. Never emits the raw remote URL.
pub fn render_facts(facts: &ReviewFacts) -> String {
    render_facts_with(facts, DEFAULT_CONTEXT_BUDGET)
}

/// A review's wall-clock as `1h 02m 03s (3723 s)`: hours, minutes and seconds, then
/// the total seconds. Sub-second parts are dropped.
pub fn review_time(elapsed: std::time::Duration) -> String {
    let total = elapsed.as_secs();
    format!(
        "{}h {:02}m {:02}s ({total} s)",
        total / 3600,
        total / 60 % 60,
        total % 60
    )
}

/// The draft header's time lines: when the PR was opened (with its age at the review,
/// to the nearest hour) and when it was reviewed, both UTC. A time that is `0`
/// (unknown, or a branch review) gets no line.
pub fn draft_times(pr_created_at_ms: u64, reviewed_at_ms: u64) -> String {
    use agent_core::utc_time::{age_hours, format_utc_minute};
    let mut out = String::new();
    if pr_created_at_ms != 0 {
        out.push_str(&format!(
            "- PR opened: {}",
            format_utc_minute(pr_created_at_ms)
        ));
        if let Some(age) = age_hours(pr_created_at_ms, reviewed_at_ms) {
            out.push_str(&format!(" ({age} before the review)"));
        }
        out.push('\n');
    }
    if reviewed_at_ms != 0 {
        out.push_str(&format!(
            "- Reviewed: {}\n",
            format_utc_minute(reviewed_at_ms)
        ));
    }
    out
}

/// The hard cap on a rendered draft `.md` (review-fleet C13). The narrative is
/// model-authored and the facts are attacker-influenced diff content, so the whole
/// document is clamped — a huge review degrades to a truncation notice, never floods
/// the file or a Slack post.
pub const MAX_DRAFT_BYTES: usize = 64_000;

/// Render a finished review into the human-approvable draft `.md` (review-fleet C13):
/// a header (repo/PR/head + risk gate; when the PR was opened and its age at review,
/// from `facts.meta.pr_created_at_ms`; when it was reviewed, `reviewed_at_ms`; and the
/// review's wall-clock when `elapsed` is given; an unknown (`0`) time is left out),
/// the model's `narrative` (the actual review,
/// ordered by the skill: good → must-fix → minor), the deterministic "steps taken"
/// (which collectors ran), a "prior feedback status" section from `prior` (empty until
/// inc 6b), and the grounded facts appended for the approver's reference.
///
/// Two safety passes, both mandatory: every model/diff-derived surface goes through
/// [`redact`] (a token or secret-shaped string never lands in the file), and the whole
/// document is capped at [`MAX_DRAFT_BYTES`].
pub fn render_draft(
    facts: &ReviewFacts,
    narrative: &str,
    prior: &[agent_core::Feedback],
    elapsed: Option<std::time::Duration>,
    reviewed_at_ms: u64,
) -> String {
    let ch = &facts.change;
    let mut out = String::new();

    out.push_str(&format!(
        "# Review draft — `{}`..`{}`\n\n",
        ch.base_rev, ch.head_rev
    ));
    // A diff that failed must not read as an empty change ("Files changed: 0").
    let files_changed = match change_unknown(facts) {
        Some(why) => format!(
            "unknown — the diff could not be computed ({})",
            redact(&why)
        ),
        None => ch.files.len().to_string(),
    };
    out.push_str(&format!(
        "- Files changed: {}\n- Risk: {:.2} (gate {})\n- Static-analysis findings: {}\n",
        files_changed,
        facts.risk.max_score,
        if facts.risk.gate_failed {
            "FAILED"
        } else {
            "passed"
        },
        facts.analysis.findings.len(),
    ));
    out.push_str(&draft_times(facts.meta.pr_created_at_ms, reviewed_at_ms));
    if let Some(elapsed) = elapsed {
        out.push_str(&format!("- Review time: {}\n", review_time(elapsed)));
    }
    out.push('\n');

    // The model's review — the human-facing narrative, ordered by the skill (C11).
    out.push_str("## Review\n\n");
    out.push_str(redact(narrative).trim_end());
    out.push_str("\n\n");

    // Deterministic provenance: which collectors actually ran (and which were
    // skipped/failed), so the reader knows what the review is grounded in.
    if !facts.meta.collectors.is_empty() {
        out.push_str("## Steps taken\n\n");
        for c in &facts.meta.collectors {
            out.push_str(&format!(
                "- {} — {} ({} ms){}\n",
                c.collector,
                c.status.as_str(),
                c.duration_ms,
                if c.reason.is_empty() {
                    String::new()
                } else {
                    format!(": {}", redact(&c.reason))
                },
            ));
        }
        out.push('\n');
    }

    // Prior feedback carried across rounds (review-fleet C16; empty ⇒ omitted). Grouped so
    // the approver sees at a glance what the new head resolved vs what still stands. The
    // "addressed" verdict is grounded in the re-run engine (the finding is gone), not memory.
    if !prior.is_empty() {
        use agent_core::feedback_status;
        out.push_str("## Prior feedback status\n\n");
        let addressed: Vec<_> = prior
            .iter()
            .filter(|f| f.status == feedback_status::ADDRESSED)
            .collect();
        let still_open: Vec<_> = prior
            .iter()
            .filter(|f| f.status == feedback_status::OPEN)
            .collect();
        if !addressed.is_empty() {
            out.push_str("**Resolved on this head:**\n\n");
            for f in &addressed {
                out.push_str(&format!(
                    "- ~~{}~~ (addressed in `{}`)\n",
                    redact(&f.title),
                    redact(&f.addressed_sha),
                ));
            }
            out.push('\n');
        }
        if !still_open.is_empty() {
            out.push_str("**Still open (first seen in an earlier round):**\n\n");
            for f in &still_open {
                out.push_str(&format!(
                    "- [{}] {} — {}\n",
                    f.severity,
                    redact(&f.title),
                    redact(&f.body),
                ));
            }
            out.push('\n');
        }
    }

    // The grounded facts, for the approver's reference (already URL-free; redact for
    // belt-and-braces against a secret echoed into a diff hunk).
    out.push_str("## Grounded facts\n\n");
    out.push_str(&redact(&render_facts(facts)));

    // Whole-document cap: truncate on a char boundary with an honest notice.
    if out.len() > MAX_DRAFT_BYTES {
        let mut cut = MAX_DRAFT_BYTES;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n\n_[draft truncated: over size cap]_\n");
    }
    out
}

/// Redact tokens and secret-shaped strings from a rendered surface (review-fleet C13
/// security). Targets known forge/Slack token formats, `key: value` secret headers, and
/// PEM private-key blocks — deliberately **not** long hex runs, so a legitimate commit
/// SHA in a review survives. Matches are replaced with `[REDACTED]`.
pub fn redact(s: &str) -> String {
    use std::sync::LazyLock;
    static PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        [
            // GitHub PATs / OAuth / app tokens (ghp_, gho_, ghu_, ghs_, ghr_) + fine-grained.
            r"gh[pousr]_[A-Za-z0-9]{20,}",
            r"github_pat_[A-Za-z0-9_]{20,}",
            // GitLab personal/CI tokens.
            r"glpat-[A-Za-z0-9_\-]{16,}",
            // Slack bot/user/app/refresh tokens.
            r"xox[baprs]-[A-Za-z0-9\-]{10,}",
            // PEM private-key blocks (whole block).
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
            // `Bearer <token>` (space-separated) — run first so the header rule below
            // can't stop at the word "Bearer" and leave the secret exposed.
            r"(?i)bearer\s+\S+",
            // `authorization: <v>` / `token=<v>` / `api_key: <v>` / `password=<v>`.
            r"(?i)(authorization|token|secret|api[_-]?key|password)\s*[:=]\s*\S+",
        ]
        .into_iter()
        .map(|p| regex::Regex::new(p).expect("static redaction regex"))
        .collect()
    });
    let mut out = s.to_string();
    for re in PATTERNS.iter() {
        out = re.replace_all(&out, "[REDACTED]").into_owned();
    }
    out
}

/// Name of the collector that computes the change set.
const CHANGE_COLLECTOR: &str = repo_facts::RepoChangeCollector::NAME;

/// Why the changed-file list is unknown, when it is: the change-set collector ran but
/// did not finish cleanly (its diff failed, it failed outright, or it ran out of time).
/// `None` when it succeeded or didn't run. A base the mirror never fetched used to
/// surface only as "Files changed: 0".
pub fn change_unknown(facts: &ReviewFacts) -> Option<String> {
    use agent_core::CollectStatus;
    let run = facts
        .meta
        .collectors
        .iter()
        .find(|c| c.collector == CHANGE_COLLECTOR)?;
    match run.status {
        // `repo-change` has no `skipped` return today, so `Skipped` is unreachable. If a
        // future change adds one, decide there whether the count must read as unknown.
        CollectStatus::Ok | CollectStatus::Skipped => None,
        CollectStatus::Partial | CollectStatus::Failed if run.reason.is_empty() => {
            Some(run.status.as_str().to_string())
        }
        CollectStatus::Partial | CollectStatus::Failed => Some(run.reason.clone()),
    }
}

/// Render, capping total size at `budget_bytes` (`0` ⇒ unbounded). The repo line,
/// the commits, and the changed-file list are always included; the **diff hunks**
/// fill the remaining budget, and any that don't fit are omitted with an honest
/// count — so a huge change degrades gracefully instead of flooding the window.
pub fn render_facts_with(facts: &ReviewFacts, budget_bytes: usize) -> String {
    let gs = &facts.git_state;
    let ch = &facts.change;
    let mut out = String::new();
    out.push_str("## Grounded review facts (tool-derived — not model-generated)\n\n");

    // Condensed repo line (identity hash / host / tracked-count live in the struct,
    // not the rendered text — low signal for a human reviewer).
    out.push_str(&format!(
        "Repo: {} · {} · default branch `{}`\n",
        gs.project.as_str(),
        gs.relationship.as_str(),
        if gs.default_branch.is_empty() {
            "unknown"
        } else {
            &gs.default_branch
        },
    ));
    match change_unknown(facts) {
        // Said plainly, so the model reads the PR's files itself instead of reviewing an
        // "empty" change.
        Some(why) => out.push_str(&format!(
            "Change: `{}`..`{}` — changed files UNKNOWN: the diff could not be computed \
             ({}). This is not an empty change; find the changed files with the tools.\n",
            ch.base_rev,
            ch.head_rev,
            redact(&why),
        )),
        None => out.push_str(&format!(
            "Change: `{}`..`{}` — {} changed file(s)\n",
            ch.base_rev,
            ch.head_rev,
            ch.files.len(),
        )),
    }

    // Commits (intent). Summary lines + the head commit's body.
    if !ch.commits.is_empty() {
        out.push_str(&format!("\nCommits ({}):\n", ch.commits.len()));
        for c in &ch.commits {
            out.push_str(&format!(
                "  {} {} ({}d, {})\n",
                c.short, c.summary, c.age_days, c.author
            ));
        }
        if let Some(head) = ch.commits.first() {
            if !head.body.is_empty() {
                out.push_str("  ---\n");
                for line in head.body.lines() {
                    out.push_str("  ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }

    // The changed-file list (always included; bounded count).
    out.push_str("\nFiles:\n");
    for f in ch.files.iter().take(MAX_LISTED_FILES) {
        out.push_str(&format!(
            "  {:<9} {} (+{}/-{}){}\n",
            f.change.serialize_label(),
            f.path.display(),
            f.additions,
            f.deletions,
            file_note(f),
        ));
    }
    if ch.files.len() > MAX_LISTED_FILES {
        out.push_str(&format!(
            "  … and {} more (omitted from the listing)\n",
            ch.files.len() - MAX_LISTED_FILES
        ));
    }

    // Risk — the executive summary: one canonical per-file score + why, folded from
    // every signal below. Rendered first so a reviewer sees the headline verdict.
    render_risk(&mut out, &facts.risk);

    // Changed function signatures — the structural "what APIs moved" fact, read
    // before the findings and the raw hunks.
    render_signatures(&mut out, &facts.signatures);

    // Call graph — the blast radius of the changed functions (who calls them).
    render_callgraph(&mut out, &facts.callgraph);

    // Salience — the composite blast-radius/criticality verdict per changed file
    // (centrality × churn × ownership). Foregrounds load-bearing changes.
    render_salience(&mut out, &facts.salience);

    // Historical co-change — which files usually move together, and which expected
    // partner this change left behind (the absent-partner signal).
    render_cochange(&mut out, &facts.cochange);

    // Churn & ownership — bus factor + churn trend per changed file (risk priors).
    render_churn(&mut out, &facts.churn);

    // Static-analysis findings — higher-signal than raw hunks, so rendered *before*
    // the diffs. Per-tool run summary, then findings with changed-file hits first.
    render_analysis(&mut out, &facts.analysis);

    // review-fleet C12 collectors — each an AnalysisReport under its own heading, so a
    // reviewer sees shell lints / go race+bench / nearby-similar as distinct sections
    // (nothing is emitted when the collector is disabled — its `runs` are empty).
    render_analysis_labeled(&mut out, "Shell scripts (shellcheck)", &facts.shellcheck);
    render_analysis_labeled(&mut out, "Go race & benchmarks", &facts.go_checks);
    render_analysis_labeled(&mut out, "Nearby similar code", &facts.nearby);

    // Unified analysis digest (Stage 2) — every tool's findings deduped, risk-ranked,
    // and bucketed by rule into ONE section. Renders after the per-tool run summaries
    // above, which now carry only status/timing (the digest owns the findings).
    render_digest(&mut out, &facts.digest);

    // Stage 3 (Inc 4) — the cheap local-LLM prose summary of the digest, SOFT and
    // clearly labelled, only present on findings-heavy PRs where the gate fired.
    if !facts.digest_summary.is_empty() {
        out.push_str(
            "\nAnalysis summary (cheap-LLM, SOFT — over the tool findings, not the code):\n",
        );
        for line in facts.digest_summary.lines() {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    }

    // House-style fingerprint — so the review respects the repo's conventions.
    render_style(&mut out, &facts.style);

    // Cheap-LLM summaries — the one SOFT section, clearly labelled as such.
    render_summaries(&mut out, &facts.summaries);

    // Gaps — collectors that failed/skipped, so absence is never read as clean.
    render_gaps(&mut out, &facts.meta.collectors);

    // Diff hunks — fill the remaining budget; omit (with a count) what doesn't fit.
    let with_patch: Vec<&agent_core::ChangedFile> =
        ch.files.iter().filter(|f| !f.patch.is_empty()).collect();
    if !with_patch.is_empty() {
        out.push_str("\nDiffs:\n");
        let mut omitted = 0usize;
        for f in with_patch {
            let block = format!("### {}\n{}\n", f.path.display(), f.patch);
            if budget_bytes != 0 && out.len() + block.len() > budget_bytes {
                omitted += 1;
                continue;
            }
            out.push_str(&block);
        }
        if omitted > 0 {
            out.push_str(&format!(
                "  … {omitted} file diff(s) omitted (context budget {budget_bytes} bytes)\n"
            ));
        }
    }
    out
}

/// Render the historical co-change section: for each changed file, the files that
/// usually move with it, **absent partners foregrounded** (the signal). Nothing is
/// emitted if no file had partners clear the thresholds.
fn render_cochange(out: &mut String, r: &agent_core::CoChangeReport) {
    if r.entries.is_empty() {
        return;
    }
    let window = if r.truncated {
        format!("last {} commits", r.commits_scanned)
    } else {
        format!("{} commits", r.commits_scanned)
    };
    out.push_str(&format!("\nHistorical co-change (from {window}"));
    if r.missing_partners > 0 {
        out.push_str(&format!(
            "; {} usual partner(s) absent from this diff",
            r.missing_partners
        ));
    }
    out.push_str("):\n");
    for e in &r.entries {
        out.push_str(&format!("  {} usually changes with:\n", e.path));
        for p in &e.partners {
            let pct = (p.confidence * 100.0).round() as u32;
            let tag = if p.in_diff {
                "in diff"
            } else {
                "NOT in this diff"
            };
            out.push_str(&format!(
                "    {} ({}%, {}×) — {}\n",
                p.path, pct, p.co_occurrences, tag
            ));
        }
    }
}

/// Render the risk summary: per at-risk file, its level + score + the reasons that
/// drove it. The headline verdict; empty when nothing scored risk.
fn render_risk(out: &mut String, r: &agent_core::RiskReport) {
    if r.files.is_empty() {
        return;
    }
    out.push_str(&format!(
        "\nRisk (highest {:.2}{}):\n",
        r.max_score,
        if r.gate_failed {
            format!(" — ⚠ GATE FAIL ≥ {:.2}", r.gate_threshold)
        } else {
            String::new()
        }
    ));
    for f in &r.files {
        out.push_str(&format!(
            "  {} — {} ({:.2}): {}\n",
            f.file,
            f.level,
            f.score,
            f.reasons
                .iter()
                .map(|x| x.detail.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
}

/// Render the salience verdict: the load-bearing changed files first, with Homer's
/// class. Only the notable classes are shown (Background is the quiet default).
fn render_salience(out: &mut String, r: &agent_core::SalienceReport) {
    let notable: Vec<&agent_core::FileSalience> =
        r.files.iter().filter(|f| f.class != "Background").collect();
    if notable.is_empty() {
        return;
    }
    out.push_str("\nSalience (blast radius — centrality × churn × ownership):\n");
    for f in notable {
        let note = match f.class.as_str() {
            "CriticalSilo" => " — ⚠ load-bearing AND single-owner",
            "FoundationalStable" => " — ⚠ load-bearing, rarely changed (high blast radius)",
            "HotCritical" => " — ⚠ load-bearing and churning",
            _ => "",
        };
        out.push_str(&format!(
            "  {} — {} (centrality {:.2}){}\n",
            f.file, f.class, f.centrality, note
        ));
    }
}

/// Render the churn/ownership section: per changed file, bus factor + churn trend,
/// with single-owner / accelerating files foregrounded. No author identities.
fn render_churn(out: &mut String, r: &agent_core::ChurnReport) {
    if r.files.is_empty() {
        return;
    }
    out.push_str(&format!(
        "\nChurn & ownership (from {} commits):\n",
        r.commits_scanned
    ));
    for f in &r.files {
        let owner = if f.bus_factor <= 1 {
            format!(
                " — ⚠ single-owner ({}% by one author)",
                (f.top_author_share * 100.0).round() as u32
            )
        } else {
            String::new()
        };
        let churn = if f.churn_trend == "increasing" {
            " — ⚠ churn increasing".to_string()
        } else if f.churn_trend == "decreasing" {
            " — churn decreasing".to_string()
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  {} — {} commit(s), bus factor {}, {} author(s){}{}\n",
            f.path, f.commits, f.bus_factor, f.unique_authors, owner, churn
        ));
    }
}

/// Render the changed-signature section, grouped by file: `~` modified (before →
/// after), `+` added, `-` removed. Nothing is emitted if extraction found nothing.
fn render_signatures(out: &mut String, report: &agent_core::SignatureReport) {
    if report.changes.is_empty() {
        return;
    }
    out.push_str(&format!(
        "\nAPI signature changes ({}):\n",
        report.changes.len()
    ));
    let mut last_file = "";
    for c in &report.changes {
        if c.file != last_file {
            out.push_str(&format!("  {}\n", c.file));
            last_file = &c.file;
        }
        match c.kind.as_str() {
            "modified" => {
                out.push_str(&format!("    ~ {}  {}  →  {}\n", c.name, c.before, c.after));
            }
            "added" => out.push_str(&format!("    + {}  {}\n", c.name, c.after)),
            _ => out.push_str(&format!("    - {}  {}\n", c.name, c.before)),
        }
    }
    if report.truncated {
        out.push_str("    … more signature changes omitted (cap reached)\n");
    }
}

/// Render a **gaps** section listing any collector that skipped or failed, with its
/// reason — so the reviewer never mistakes an absent fact for a clean one. Nothing
/// is emitted when every collector reported `ok`/`partial`.
fn render_gaps(out: &mut String, collectors: &[agent_core::CollectorStatus]) {
    use agent_core::CollectStatus::*;
    let gaps: Vec<&agent_core::CollectorStatus> = collectors
        .iter()
        .filter(|c| matches!(c.status, Skipped | Failed))
        .collect();
    if gaps.is_empty() {
        return;
    }
    out.push_str("\nNot established (collector did not produce facts):\n");
    for c in gaps {
        let why = if c.reason.is_empty() {
            c.status.as_str().to_string()
        } else {
            format!("{} — {}", c.status.as_str(), c.reason)
        };
        out.push_str(&format!("  {}: {}\n", c.collector, why));
    }
}

/// Render the cheap-LLM function summaries — the **soft** section, explicitly
/// labelled model-generated so it's never mistaken for a hard fact. Nothing is
/// emitted when none were produced.
fn render_summaries(out: &mut String, r: &agent_core::SummaryReport) {
    if r.summaries.is_empty() {
        return;
    }
    out.push_str(&format!(
        "\nSummaries (soft — model-generated, {}/{} changed fns):\n",
        r.produced, r.requested
    ));
    for s in &r.summaries {
        let mark = if s.kind == "added" { "+" } else { "~" };
        out.push_str(&format!(
            "  {} {} ({}): {}\n",
            mark, s.name, s.file, s.summary
        ));
    }
    if r.omitted > 0 {
        out.push_str(&format!(
            "  … {} more changed fn(s) not summarized (job cap)\n",
            r.omitted
        ));
    }
}

/// Render the house-style fingerprint as compact facts (ratios + verdicts). Nothing
/// is emitted if the collector didn't run (`files_scanned == 0`).
fn render_style(out: &mut String, s: &agent_core::StyleFacts) {
    if s.files_scanned == 0 {
        return;
    }
    let indent = if s.indent_tabs { "tabs" } else { "spaces" };
    out.push_str(&format!(
        "\nCode style ({} files sampled):\n",
        s.files_scanned
    ));
    out.push_str(&format!(
        "  indent {} · comment density {:.2} (doc {:.0}%) · line p95 {} · fn median {} lines\n",
        indent,
        s.comment_density,
        s.doccomment_ratio * 100.0,
        s.line_len_p95,
        s.fn_len_median,
    ));
    out.push_str(&format!(
        "  naming: fn {} · var {} · const {} · {:.0}% exported\n",
        s.naming.functions,
        s.naming.variables,
        s.naming.constants,
        s.naming.exported_ratio * 100.0,
    ));
    if s.commits.sampled_commits > 0 {
        out.push_str(&format!(
            "  commits ({} sampled): {:.0}% conventional · subject p50/p95 {}/{} · {:.0}% with body\n",
            s.commits.sampled_commits,
            s.commits.conventional_ratio * 100.0,
            s.commits.subject_len_p50,
            s.commits.subject_len_p95,
            s.commits.body_present_ratio * 100.0,
        ));
    }
    out.push_str(&format!(
        "  change conforms to repo style: {}\n",
        if s.diff_matches_style { "yes" } else { "no" }
    ));
}

/// The most changed functions rendered with their blast radius.
const MAX_BLAST_FNS: usize = 40;
/// The most callers listed per changed function.
const MAX_CALLERS: usize = 8;

/// Render the call graph as a **blast radius**: for each changed function, its
/// direct in-repo callers and its callee count. Nothing is emitted if the graph is
/// empty (helper off/absent, or no Go source changed).
///
/// The changed functions are ranked so the cap keeps the load-bearing ones: code
/// before tests, then most callers, then centrality. Callers list non-test code
/// first and summarize tests as a count. The header says when the graph was cut by
/// a size cap, and that callers are matched by name.
fn render_callgraph(out: &mut String, g: &agent_core::CallGraph) {
    if g.nodes.is_empty() {
        return;
    }
    let by_id: std::collections::HashMap<u32, &agent_core::CallGraphNode> =
        g.nodes.iter().map(|n| (n.id, n)).collect();
    let qual = |n: &agent_core::CallGraphNode| -> String {
        if n.package.is_empty() {
            n.name.clone()
        } else {
            format!("{}.{}", n.package, n.name)
        }
    };
    // Direct callers of each node (self-calls dropped), in edge order.
    let mut callers_of: std::collections::HashMap<u32, Vec<&agent_core::CallGraphNode>> =
        std::collections::HashMap::new();
    let mut calls_of: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for e in &g.edges {
        *calls_of.entry(e.caller_id).or_default() += 1;
        if e.caller_id != e.callee_id {
            if let Some(c) = by_id.get(&e.caller_id) {
                callers_of.entry(e.callee_id).or_default().push(c);
            }
        }
    }
    let mut changed: Vec<&agent_core::CallGraphNode> = g
        .changed_fns
        .iter()
        .filter_map(|id| by_id.get(id).copied())
        .collect();
    changed.sort_by(|a, b| {
        let callers = |n: &agent_core::CallGraphNode| callers_of.get(&n.id).map_or(0, Vec::len);
        a.test
            .cmp(&b.test)
            .then(callers(b).cmp(&callers(a)))
            .then(b.centrality.total_cmp(&a.centrality))
            .then(a.id.cmp(&b.id))
    });

    out.push_str(&format!(
        "\nCall graph — {} fn(s), {} edge(s) across {} package(s); blast radius of {} changed fn(s):\n",
        g.nodes.len(),
        g.edges.len(),
        g.packages.len(),
        g.changed_fns.len(),
    ));
    out.push_str(
        "  (callers are matched by name: a caller may be calling a same-named method of another type)\n",
    );
    if g.truncated {
        out.push_str(
            "  (graph truncated at a size cap: the changed functions' neighbourhood was kept first, \
             but \"no in-repo callers\" may still be incomplete)\n",
        );
    }
    for node in changed.iter().take(MAX_BLAST_FNS) {
        let callers = callers_of.get(&node.id).map(Vec::as_slice).unwrap_or(&[]);
        let (tests, code): (
            Vec<&agent_core::CallGraphNode>,
            Vec<&agent_core::CallGraphNode>,
        ) = callers.iter().copied().partition(|c| c.test);
        let calls = calls_of.get(&node.id).copied().unwrap_or(0);
        let tag = if node.test { " [test]" } else { "" };
        let tests_note = match tests.len() {
            0 => String::new(),
            1 => " · 1 test".to_string(),
            n => format!(" · {n} tests"),
        };
        if code.is_empty() {
            let who = if tests.is_empty() {
                "no in-repo callers"
            } else {
                "no non-test callers"
            };
            out.push_str(&format!(
                "  {}{tag}  ← {who}{tests_note}  · calls {calls}\n",
                qual(node)
            ));
        } else {
            let shown: Vec<String> = code.iter().take(MAX_CALLERS).map(|c| qual(c)).collect();
            let more = code.len().saturating_sub(shown.len());
            let extra = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {}{tag}  ← called by {}{extra}{tests_note}  · calls {calls}\n",
                qual(node),
                shown.join(", "),
            ));
        }
    }
    if changed.len() > MAX_BLAST_FNS {
        out.push_str(&format!(
            "  … and {} more changed fn(s) (omitted)\n",
            changed.len() - MAX_BLAST_FNS
        ));
    }
    if g.changed_generated > 0 {
        out.push_str(&format!(
            "  {} generated fn(s) in the changed lines not shown (`Code generated … DO NOT EDIT.` files)\n",
            g.changed_generated
        ));
    }
}

/// The most findings rendered verbatim; the rest are summarized as a count.
const MAX_RENDERED_FINDINGS: usize = 80;
/// How many `(tool, rule)` buckets the digest's by-rule tally lists before folding
/// the rest into a "+N more rule(s)" count.
const MAX_DIGEST_RULES: usize = 12;

/// Render the static-analysis section: a one-line-per-tool run summary, then the
/// findings (changed-file hits first, capped). Nothing is emitted if the analyzer
/// never ran (`analyze = false` ⇒ empty report).
fn render_analysis(out: &mut String, report: &agent_core::AnalysisReport) {
    render_analysis_labeled(out, "Analysis (static)", report);
}

/// Render an [`AnalysisReport`]'s **per-tool run summary** under `label` — the shared
/// skeleton for the static analyzer and the review-fleet C12 collectors (shellcheck /
/// go race+bench / nearby). Emits nothing when the collector never ran (empty `runs`).
///
/// The findings themselves are **not** rendered here — every report's findings are
/// unified, deduped, risk-ranked, and rule-bucketed once by [`render_digest`] (Stage
/// 2), so a reviewer sees one ranked section instead of four independently-capped
/// lists. This function keeps only the run diagnostics (status / timing / count),
/// which are per-collector and belong beside their collector's heading.
fn render_analysis_labeled(out: &mut String, label: &str, report: &agent_core::AnalysisReport) {
    if report.runs.is_empty() {
        return; // collector disabled or not wired — say nothing rather than "0"
    }
    out.push_str(&format!("\n{label}:\n"));
    for r in &report.runs {
        let reason = if r.reason.is_empty() {
            String::new()
        } else {
            format!(" — {}", r.reason)
        };
        out.push_str(&format!(
            "  {}: {} ({} finding(s), {} ms){}\n",
            r.tool, r.status, r.finding_count, r.duration_ms, reason,
        ));
    }
}

/// Render the unified analysis digest (Stage 2): every analysis report's findings
/// deduped across tools, ranked (changed-file + high-risk-file first), and bucketed
/// by `(tool, rule)` into one section — purely tool-derived. The by-rule tally keeps
/// a high-volume lint visible even when its individual lines fall past the cap, so
/// the tail is summarized rather than silently dropped.
fn render_digest(out: &mut String, d: &agent_core::AnalysisDigest) {
    if d.total == 0 {
        return;
    }
    let generated = if d.generated > 0 {
        format!(
            "; {} on generated code, ranked last — fix those in the generator, not the PR",
            d.generated
        )
    } else {
        String::new()
    };
    out.push_str(&format!(
        "\nAnalysis digest — {} finding(s) ({} on changed files{generated}), deduped across tools, risk-ranked:\n",
        d.total, d.in_change,
    ));
    // The bucketed rule tally, most-frequent first, before the verbatim list.
    if !d.rule_counts.is_empty() {
        let tally: Vec<String> = d
            .rule_counts
            .iter()
            .take(MAX_DIGEST_RULES)
            .map(|c| match c.generated {
                0 => format!("{}/{} ×{}", c.tool, c.rule, c.count),
                g => format!("{}/{} ×{} ({g} generated)", c.tool, c.rule, c.count),
            })
            .collect();
        out.push_str(&format!("  By rule: {}", tally.join(", ")));
        if d.rule_counts.len() > MAX_DIGEST_RULES {
            out.push_str(&format!(
                ", +{} more rule(s)",
                d.rule_counts.len() - MAX_DIGEST_RULES
            ));
        }
        out.push('\n');
    }
    for f in d.findings.iter().take(MAX_RENDERED_FINDINGS) {
        let scope = if f.in_change { "" } else { " [pre-existing]" };
        let gen = if f.generated { " [generated]" } else { "" };
        out.push_str(&format!(
            "  {} {}/{} {}:{} — {}{}{}\n",
            f.severity, f.tool, f.rule, f.file, f.line, f.message, scope, gen,
        ));
    }
    // The list is capped twice (compute's cap, then the render cap); either way the
    // by-rule tally above accounts for every finding, so nothing is invisible.
    let rendered = d.findings.len().min(MAX_RENDERED_FINDINGS) as u32;
    if d.total > rendered {
        out.push_str(&format!(
            "  … and {} more finding(s) (counted in the by-rule tally above)\n",
            d.total - rendered
        ));
    }
}

/// A short note after a file's header explaining an absent diff.
fn file_note(f: &agent_core::ChangedFile) -> &'static str {
    if f.is_binary {
        " [binary]"
    } else if is_noisy(&f.path) {
        " [generated/lockfile — diff omitted]"
    } else {
        ""
    }
}

/// A small display label for a change kind (avoids leaking serde internals).
trait ChangeLabel {
    fn serialize_label(&self) -> &'static str;
}
impl ChangeLabel for agent_core::ChangeKind {
    fn serialize_label(&self) -> &'static str {
        use agent_core::ChangeKind::*;
        match self {
            Added => "added",
            Modified => "modified",
            Deleted => "deleted",
            Renamed => "renamed",
            Copied => "copied",
            TypeChange => "typechange",
        }
    }
}

#[cfg(test)]
mod draft_tests {
    use super::*;
    use agent_core::{
        ChangeKind, ChangedFile, CollectStatus, CollectorStatus, Feedback, ReviewFacts,
    };

    /// Facts with two collectors (one ok, one skipped) and a small change, for the
    /// draft renderer tests.
    fn facts() -> ReviewFacts {
        let mut f = ReviewFacts::default();
        f.change.base_rev = "aaaa".into();
        f.change.head_rev = "bbbb".into();
        f.change.files.push(ChangedFile {
            old_path: None,
            path: "src/x.rs".into(),
            change: ChangeKind::Modified,
            additions: 5,
            deletions: 2,
            is_binary: false,
            lang: "rust".into(),
            patch: String::new(),
        });
        f.risk.max_score = 0.9;
        f.risk.gate_failed = true;
        f.meta.collectors = vec![
            CollectorStatus {
                collector: "shellcheck".into(),
                status: CollectStatus::Ok,
                reason: String::new(),
                duration_ms: 12,
            },
            CollectorStatus {
                collector: "go-race".into(),
                status: CollectStatus::Skipped,
                reason: "no go.mod".into(),
                duration_ms: 0,
            },
        ];
        f
    }

    #[test]
    fn positive_renders_ordered_sections() {
        // desc: a draft has the review header, the model narrative, and the facts, in
        // order. expect: all present with the narrative before the grounded facts.
        let md = render_draft(
            &facts(),
            "Looks good overall. One must-fix in x.rs.",
            &[],
            None,
            0,
        );
        assert!(md.starts_with("# Review draft"), "header first: {md:.40}");
        let review_at = md.find("## Review").expect("review section");
        let facts_at = md.find("## Grounded facts").expect("facts section");
        assert!(review_at < facts_at, "narrative precedes grounded facts");
        assert!(md.contains("One must-fix in x.rs."), "narrative rendered");
        assert!(md.contains("gate FAILED"), "risk gate surfaced");
        // The count is the linters', not the reviewer's issues (a draft with three
        // must-fixes read "Findings: 0").
        assert!(
            md.contains(&format!(
                "- Static-analysis findings: {}\n",
                facts().analysis.findings.len()
            )),
            "the count says whose findings it is"
        );
        assert!(!md.contains("\n- Findings:"), "no bare `Findings` count");
    }

    #[rstest::rstest]
    // desc: a typical review. expect: h/m/s, two-digit minutes and seconds, then seconds.
    #[case::positive_mixed(3_723_000, "1h 02m 03s (3723 s)")]
    // desc: under a minute. expect: the zero units still shown.
    #[case::positive_seconds_only(7_000, "0h 00m 07s (7 s)")]
    // desc: no time at all. expect: all zero.
    #[case::boundary_zero(0, "0h 00m 00s (0 s)")]
    // desc: a second short of an hour. expect: 59m 59s, no carry.
    #[case::boundary_just_under_an_hour(3_599_000, "0h 59m 59s (3599 s)")]
    // desc: exactly an hour. expect: the carry into hours.
    #[case::boundary_an_hour(3_600_000, "1h 00m 00s (3600 s)")]
    // desc: milliseconds past a whole second. expect: truncated, never rounded up.
    #[case::corner_sub_second_dropped(61_999, "0h 01m 01s (61 s)")]
    // desc: past a day. expect: hours keep counting (no day unit to misread).
    #[case::corner_over_a_day(90_061_000, "25h 01m 01s (90061 s)")]
    fn review_time_cases(#[case] ms: u64, #[case] want: &str) {
        assert_eq!(review_time(std::time::Duration::from_millis(ms)), want);
    }

    #[test]
    fn adversarial_review_time_max_duration_does_not_overflow() {
        // desc: a clock that went wild (Duration::MAX). expect: rendered, no panic.
        let got = review_time(std::time::Duration::MAX);
        assert!(got.ends_with(&format!("({} s)", u64::MAX)), "{got}");
    }

    /// 2026-11-20T14:03:05Z and five days three hours later, in Unix ms.
    const OPENED: u64 = 1_795_183_385_000;
    const REVIEWED: u64 = OPENED + (5 * 24 + 3) * 3_600_000;

    /// desc / PR opened ms / reviewed ms / expected time lines.
    #[rstest::rstest]
    #[case::positive_both(
        "both known: the date, the age at review, then the review time",
        OPENED,
        REVIEWED,
        "- PR opened: 2026-11-20 14:03 UTC (5d 3h before the review)\n- Reviewed: 2026-11-25 17:03 UTC\n"
    )]
    #[case::negative_neither("a branch review: no lines", 0, 0, "")]
    #[case::corner_unknown_open(
        "the forge gave no date: only the review line",
        0,
        REVIEWED,
        "- Reviewed: 2026-11-25 17:03 UTC\n"
    )]
    #[case::corner_unknown_review(
        "no review time: the date without an age",
        OPENED,
        0,
        "- PR opened: 2026-11-20 14:03 UTC\n"
    )]
    #[case::boundary_reviewed_at_once(
        "reviewed minutes after opening",
        OPENED,
        OPENED + 10 * 60_000,
        "- PR opened: 2026-11-20 14:03 UTC (<1h before the review)\n- Reviewed: 2026-11-20 14:13 UTC\n"
    )]
    #[case::adversarial_future_open(
        "a forge date after the review: no age, never a negative one",
        REVIEWED + 1,
        REVIEWED,
        "- PR opened: 2026-11-25 17:03 UTC\n- Reviewed: 2026-11-25 17:03 UTC\n"
    )]
    fn draft_times_cases(
        #[case] desc: &str,
        #[case] opened: u64,
        #[case] reviewed: u64,
        #[case] want: &str,
    ) {
        assert_eq!(draft_times(opened, reviewed), want, "{desc}");
        // In the header, the lines sit between the counts and the review time.
        let mut f = facts();
        f.meta.pr_created_at_ms = opened;
        let md = render_draft(
            &f,
            "narrative",
            &[],
            Some(std::time::Duration::from_secs(1)),
            reviewed,
        );
        let n = f.analysis.findings.len();
        let block = format!("- Static-analysis findings: {n}\n{want}- Review time:");
        assert!(md.contains(&block), "{desc}: {md:.600}");
    }

    #[rstest::rstest]
    // desc: the fleet timed the review. expect: the line, inside the header list.
    #[case::positive_timed(Some(3723), Some("- Review time: 1h 02m 03s (3723 s)\n\n## Review"))]
    // desc: an untimed caller. expect: no line, and the header list still ends cleanly.
    #[case::negative_untimed(None, None)]
    fn draft_header_review_time(#[case] secs: Option<u64>, #[case] want: Option<&str>) {
        let md = render_draft(
            &facts(),
            "narrative",
            &[],
            secs.map(std::time::Duration::from_secs),
            0,
        );
        match want {
            Some(want) => assert!(md.contains(want), "{md:.400}"),
            None => {
                assert!(!md.contains("Review time"), "{md:.400}");
                let n = facts().analysis.findings.len();
                let end = format!("- Static-analysis findings: {n}\n\n## Review");
                assert!(md.contains(&end), "{md:.400}");
            }
        }
    }

    /// The change-set collector's outcome decides how the file count reads. A failed
    /// diff says "unknown" (in the draft and in the brief the model reads), never 0.
    #[rstest::rstest]
    // desc: the change set was computed. expect: the real count, no "unknown".
    #[case::positive_ok_shows_count(Some((CollectStatus::Ok, "")), None)]
    // desc: the diff failed (a base the mirror never fetched). expect: unknown + reason.
    #[case::negative_diff_failed_is_unknown(
        Some((CollectStatus::Partial, "diff failed: bad revision 'master...abc'")),
        Some("diff failed: bad revision")
    )]
    // desc: the collector failed with no reason (e.g. a crash). expect: unknown (failed).
    #[case::negative_failed_without_reason(Some((CollectStatus::Failed, "")), Some("(failed)"))]
    // desc: the collector timed out. expect: unknown, with the timeout as the reason.
    #[case::boundary_timed_out(
        Some((CollectStatus::Failed, "timed out after 60s")),
        Some("timed out after 60s")
    )]
    // desc: the collector was skipped. expect: the count as-is (nothing failed).
    #[case::corner_skipped_shows_count(Some((CollectStatus::Skipped, "off")), None)]
    // desc: no change-set collector ran at all. expect: the count as-is.
    #[case::corner_absent_shows_count(None, None)]
    // desc: the git error echoes a credential. expect: redacted in both surfaces.
    #[case::adversarial_reason_token_redacted(
        Some((CollectStatus::Partial, "diff failed: Authorization: ghp_abcdefghijklmnopqrstuvwx")),
        Some("[REDACTED]")
    )]
    fn change_unknown_never_reads_as_zero_files(
        #[case] change: Option<(CollectStatus, &str)>,
        #[case] unknown: Option<&str>,
    ) {
        let mut f = facts();
        if let Some((status, reason)) = change {
            f.meta.collectors.push(CollectorStatus {
                collector: CHANGE_COLLECTOR.into(),
                status,
                reason: reason.into(),
                duration_ms: 1,
            });
        }
        let md = render_draft(&f, "narrative", &[], None, 0);
        let brief = render_facts_with(&f, 0);
        match unknown {
            None => {
                assert!(change_unknown(&f).is_none());
                assert!(md.contains("- Files changed: 1\n"), "{md}");
                assert!(brief.contains("— 1 changed file(s)"), "{brief}");
            }
            Some(why) => {
                assert!(
                    md.contains("- Files changed: unknown — the diff could not be computed"),
                    "{md}"
                );
                assert!(md.contains(why), "draft carries the reason: {md}");
                assert!(brief.contains("changed files UNKNOWN"), "{brief}");
                assert!(brief.contains(why), "brief carries the reason: {brief}");
                assert!(!md.contains("ghp_abc") && !brief.contains("ghp_abc"));
            }
        }
    }

    #[test]
    fn positive_lists_steps_taken() {
        // desc: the "steps taken" section lists which collectors ran. expect: both the
        // ok and the skipped collector appear, the skipped one with its reason.
        let md = render_draft(&facts(), "narrative", &[], None, 0);
        assert!(md.contains("## Steps taken"));
        assert!(md.contains("shellcheck — ok"));
        assert!(
            md.contains("go-race — skipped") && md.contains("no go.mod"),
            "skipped collector + reason: {md}"
        );
    }

    fn fb(title: &str, body: &str, status: &str, addressed_sha: &str) -> Feedback {
        Feedback {
            item_id: format!("id-{title}"),
            category: "correctness".into(),
            severity: "must-fix".into(),
            title: title.into(),
            body: body.into(),
            status: status.into(),
            first_seen_review: "r0".into(),
            first_seen_sha: "aaaa".into(),
            addressed_review: if addressed_sha.is_empty() { "" } else { "r1" }.into(),
            addressed_sha: addressed_sha.into(),
        }
    }

    #[test]
    fn positive_renders_prior_feedback_grouped_by_status() {
        // desc: a reconciled prior set with one still-open and one addressed item. expect:
        // the section groups "Resolved on this head" (with the resolving sha) and "Still open".
        let prior = vec![
            fb("unchecked unwrap", "line 12", "open", ""),
            fb("missing error check", "was line 8", "addressed", "cccc"),
        ];
        let md = render_draft(&facts(), "narrative", &prior, None, 0);
        assert!(md.contains("## Prior feedback status"));
        assert!(
            md.contains("Resolved on this head"),
            "addressed group: {md}"
        );
        assert!(
            md.contains("missing error check") && md.contains("cccc"),
            "resolving sha shown"
        );
        assert!(md.contains("Still open"), "open group present");
        assert!(md.contains("unchecked unwrap"), "open item title shown");
    }

    #[test]
    fn adversarial_secret_redacted_from_prior_feedback() {
        // desc: a prior item whose body echoes a forge token (untrusted, model-derived).
        // expect: the token never survives into the rendered prior-feedback section.
        let prior = vec![fb(
            "leak",
            "token ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 here",
            "open",
            "",
        )];
        let md = render_draft(&facts(), "narrative", &prior, None, 0);
        assert!(
            !md.contains("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"),
            "token in prior feedback must be redacted: {md}"
        );
    }

    #[test]
    fn adversarial_secret_redacted_from_draft() {
        // desc: a model narrative that echoes a forge token + a bearer header. expect:
        // neither the token nor the header value survives into the rendered draft.
        let narrative = "I found a token ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 and \
                         Authorization: Bearer sk-supersecretvalue in the diff.";
        let md = render_draft(&facts(), narrative, &[], None, 0);
        assert!(
            !md.contains("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"),
            "GitHub token must be redacted: {md}"
        );
        assert!(
            !md.contains("sk-supersecretvalue"),
            "bearer secret must be redacted: {md}"
        );
        assert!(md.contains("[REDACTED]"), "redaction marker present");
    }

    #[test]
    fn boundary_huge_body_capped() {
        // desc: an enormous narrative. expect: the whole document is clamped to the cap
        // (+ a small truncation notice), never unbounded.
        let narrative = "x".repeat(MAX_DRAFT_BYTES * 2);
        let md = render_draft(&facts(), &narrative, &[], None, 0);
        assert!(
            md.len() <= MAX_DRAFT_BYTES + 64,
            "capped near MAX_DRAFT_BYTES, got {}",
            md.len()
        );
        assert!(md.contains("draft truncated"), "truncation is honest");
    }

    #[test]
    fn corner_redact_keeps_commit_sha() {
        // desc: a legitimate 40-hex commit SHA must NOT be redacted (only token-shaped
        // strings are). expect: the SHA survives verbatim.
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let out = redact(&format!("reviewed at {sha}"));
        assert!(out.contains(sha), "commit SHA preserved: {out}");
    }

    #[test]
    fn positive_renders_generated_findings_apart() {
        // desc: a digest with generated-code findings says so in the header and the
        // tally, and tags the finding. expect: all three.
        let mut f = facts();
        f.digest = agent_core::AnalysisDigest {
            findings: vec![agent_core::AnalysisFinding {
                tool: "gosec".into(),
                rule: "G115".into(),
                severity: "warning".into(),
                file: "api/x.pb.go".into(),
                line: 9,
                message: "integer overflow conversion".into(),
                in_change: true,
                generated: true,
            }],
            total: 177,
            in_change: 177,
            generated: 170,
            rule_counts: vec![agent_core::RuleCount {
                tool: "gosec".into(),
                rule: "G115".into(),
                count: 177,
                in_change: 177,
                generated: 170,
            }],
        };
        let md = render_facts(&f);
        assert!(md.contains("170 on generated code, ranked last"), "{md}");
        assert!(md.contains("gosec/G115 ×177 (170 generated)"), "{md}");
        assert!(
            md.contains("api/x.pb.go:9 — integer overflow conversion [generated]"),
            "{md}"
        );
    }

    #[test]
    fn positive_renders_digest_section_and_rule_tally() {
        // desc: a populated digest renders one unified section with the header, the
        // by-rule tally, and the ranked findings. expect: all three present.
        let mut f = facts();
        f.digest = agent_core::AnalysisDigest {
            findings: vec![agent_core::AnalysisFinding {
                tool: "golangci-lint".into(),
                rule: "errcheck".into(),
                severity: "warning".into(),
                file: "src/x.rs".into(),
                line: 3,
                message: "unchecked error".into(),
                in_change: true,
                generated: false,
            }],
            total: 5,
            in_change: 4,
            generated: 0,
            rule_counts: vec![agent_core::RuleCount {
                tool: "golangci-lint".into(),
                rule: "errcheck".into(),
                count: 5,
                in_change: 4,
                generated: 0,
            }],
        };
        let md = render_facts(&f);
        assert!(md.contains("Analysis digest"), "digest header present");
        assert!(
            md.contains("By rule: golangci-lint/errcheck ×5"),
            "rule tally rendered: {md}"
        );
        assert!(md.contains("unchecked error"), "finding rendered");
        assert!(
            md.contains("and 4 more finding(s)"),
            "capped tail counted (total 5 − 1 rendered): {md}"
        );
    }

    #[test]
    fn corner_empty_digest_renders_no_section() {
        // desc: a default (empty) digest emits nothing — absence is not "0 findings".
        let f = facts();
        let md = render_facts(&f);
        assert!(
            !md.contains("Analysis digest"),
            "no digest section when empty"
        );
    }

    #[test]
    fn positive_renders_soft_digest_summary_labeled() {
        // desc: a non-empty digest_summary renders as a clearly-labelled SOFT section.
        let mut f = facts();
        f.digest_summary = "Findings cluster on subprocess exec in pkg/docker.".into();
        let md = render_facts(&f);
        assert!(
            md.contains("Analysis summary (cheap-LLM, SOFT"),
            "soft label present: {md}"
        );
        assert!(
            md.contains("cluster on subprocess exec"),
            "summary rendered"
        );
    }

    #[test]
    fn corner_empty_digest_summary_renders_no_section() {
        // desc: the default empty summary emits nothing (no phantom SOFT header).
        let md = render_facts(&facts());
        assert!(
            !md.contains("Analysis summary (cheap-LLM"),
            "no soft summary section when empty"
        );
    }

    // ---- call-graph render (blast radius) -----------------------------------------

    fn cg_node(id: u32, name: &str, test: bool, centrality: f64) -> agent_core::CallGraphNode {
        agent_core::CallGraphNode {
            id,
            package: "p".into(),
            name: name.into(),
            file: if test {
                "p/x_test.go".into()
            } else {
                "p/x.go".into()
            },
            line: 1,
            end_line: 2,
            test,
            centrality,
            ..Default::default()
        }
    }

    fn cg_edge(caller_id: u32, callee_id: u32) -> agent_core::CallEdge {
        agent_core::CallEdge {
            caller_id,
            callee_id,
        }
    }

    fn rendered(g: &agent_core::CallGraph) -> String {
        let mut out = String::new();
        super::render_callgraph(&mut out, g);
        out
    }

    /// Changed: Lonely (no callers), Hub (two code callers + a test) and TestHub (a
    /// test). Each row: a tweak to the graph and the fragments expected (in order)
    /// or forbidden.
    #[rstest::rstest]
    #[case::positive_ranked_by_callers(
        "the most-called changed fn is listed first, tests last",
        false, 0,
        &["p.Hub  ← called by p.A, p.B · 1 test", "p.Lonely  ← no in-repo callers", "p.TestHub [test]"],
        &[]
    )]
    #[case::positive_test_callers_summarized(
        "a test caller is a count, not a name",
        false, 0,
        &["· 1 test"],
        &["called by p.A, p.B, p.TestHub"]
    )]
    #[case::corner_truncated_note(
        "a truncated graph says so in the header",
        true, 0,
        &["graph truncated at a size cap", "p.Hub"],
        &[]
    )]
    #[case::negative_generated_count(
        "generated fns are counted, not listed",
        false, 177,
        &["177 generated fn(s) in the changed lines not shown"],
        &[]
    )]
    #[case::boundary_name_matched_note(
        "the header says callers are name-matched",
        false, 0,
        &["matched by name"],
        &["graph truncated"]
    )]
    fn render_callgraph_cases(
        #[case] description: &str,
        #[case] truncated: bool,
        #[case] changed_generated: u32,
        #[case] want_in_order: &[&str],
        #[case] forbidden: &[&str],
    ) {
        let g = agent_core::CallGraph {
            nodes: vec![
                cg_node(0, "Lonely", false, 0.9),
                cg_node(1, "Hub", false, 0.1),
                cg_node(2, "A", false, 0.0),
                cg_node(3, "B", false, 0.0),
                cg_node(4, "TestHub", true, 0.0),
            ],
            edges: vec![cg_edge(2, 1), cg_edge(3, 1), cg_edge(4, 1)],
            changed_fns: vec![4, 0, 1],
            truncated,
            changed_generated,
            ..Default::default()
        };
        let out = rendered(&g);
        let mut at = 0;
        for want in want_in_order {
            let found = out[at..].find(want);
            assert!(
                found.is_some(),
                "{description}: `{want}` (in order) in:\n{out}"
            );
            at += found.unwrap() + want.len();
        }
        for bad in forbidden {
            assert!(
                !out.contains(bad),
                "{description}: `{bad}` must not appear in:\n{out}"
            );
        }
    }

    /// Only test callers: say so rather than "no in-repo callers".
    #[test]
    fn corner_only_test_callers() {
        let g = agent_core::CallGraph {
            nodes: vec![cg_node(0, "F", false, 0.0), cg_node(1, "TestF", true, 0.0)],
            edges: vec![cg_edge(1, 0)],
            changed_fns: vec![0],
            ..Default::default()
        };
        let out = rendered(&g);
        assert!(out.contains("p.F  ← no non-test callers · 1 test"), "{out}");
    }

    /// A hostile graph: changed ids that name no node, and more changed fns than the
    /// cap, render bounded and without panicking.
    #[test]
    fn adversarial_unknown_ids_and_many_changed() {
        let nodes: Vec<_> = (0..200)
            .map(|i| cg_node(i, &format!("F{i}"), false, 0.0))
            .collect();
        let mut changed: Vec<u32> = (0..200).collect();
        changed.extend([9999, u32::MAX]);
        let g = agent_core::CallGraph {
            nodes,
            changed_fns: changed,
            ..Default::default()
        };
        let out = rendered(&g);
        assert!(
            out.contains("… and 160 more changed fn(s) (omitted)"),
            "{out}"
        );
        assert_eq!(
            out.matches("← no in-repo callers").count(),
            super::MAX_BLAST_FNS
        );
    }
}
