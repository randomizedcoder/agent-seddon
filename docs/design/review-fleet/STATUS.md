# Review-fleet — status

Living tracker for the code-review fleet. Increments are one gated PR each, **based off
main** (never stacked). `nix flake check` is the gate for every one.

For the cross-cutting **touch map** (every crate/file affected, blast radius, order of
operations, risk register), see [`IMPLEMENTATION.md`](IMPLEMENTATION.md) — the reference a
per-phase planning session slices concrete plans from.

Legend: ⬜ not started · 🟡 in progress · ✅ merged.

## Increments

| # | Title | Components | State | PR |
|---|---|---|---|---|
| 0 | Design directory | catalogue | ✅ | #269 |
| 1 | Per-session workspace + creds isolation | C4, C5 | ✅ | #270, #271, #272, #280 |
| 2 | PR fetch + checkout op | C9 | ✅ | #277 |
| 3 | Fleet core + persisted registry | C1, C2, C3, C8(skel) | ✅ | #278, #279, #280 |
| 4 | Triggers (forge poll + Slack watch) | C6, C7 | ✅ | #281, #282, +transport |
| 5 | Review skill + collectors | C10, C11, C12 | ✅ | #284, #285, #286 |
| 6 | Draft / persist / approve / post | C8, C13, C14, C15, C16, C17 | ⬜ | — |
| 7 | Observability + Slack progress | C18, C19 | ⬜ | — |
| 8 | Child sessions + workspace inheritance | C20, C21, C22 | ⬜ designed, build deferred | — |

The system-wide tenancy work (formerly increments 9/10/11, components C23–C31) **graduated to
its own [multi-tenancy track](../multi-tenancy/)** on 2026-09-05 — it makes the whole agent
multi-tenant, not just the fleet. The fleet is its first consumer.

**Build order:** 1 → 2 → 3 → 4 → 5 → 6 → 7. Increments 1–2 are hard prerequisites; the
rest layer on top. Increment **8 is deferred** — the fleet ships on in-process parallelism;
build it when a sub-task needs its own context window (`resolve_cwd`, inc 1, is shaped so it
plugs in). The fleet runs at **Tier 0** (single trust domain); it lays the multi-tenancy track's
foundation at Tier 0 (per-session workspace, `NetworkPolicy::Off`/`EnvPolicy::Scrub` intent on
exec collectors, tenant-tagged review tables) so that track's enforcement is drop-in.

## As-built log

- **2026-09-05** — Increment 0 opened. Wrote `README.md`, `00-components.md` (C1–C19
  catalogue), this tracker. Grounded every "reuse" claim against the tree via anchor
  verification; folded in corrections (see below). Design dir merged **#269**.
- **2026-09-05** — **Increment 1 (workspace + creds isolation) ✅.** Foundation reworks R2
  identity-at-source (**#270**), R1a per-session cwd `resolve_cwd` (**#271**), R1b `Secret`
  newtype + `resolve_token` creds mechanism (**#272**). The per-session scoped `Forge` (C5) it
  deferred landed with the fleet host in increment 3c (**#280**).
- **2026-09-05** — **Increment 2 (PR fetch + checkout, C9) ✅** (**#277**): `RepoBackend::fetch_pr`
  + `pr_local_ref` + operator-config `[git] pr_ref_template`, fetch funnelled through the R3c
  Sandbox seam; also fixes `--review <PR#>` on a fresh clone (fork-correct head via the PR ref).
- **2026-09-06** — **Increment 3 (fleet core + persisted registry) ✅** — three gated PRs off
  main, never stacked: **3a** persisted roster (C2, `FleetRegistry` + `agent-review-fleet` crate,
  **#278**); **3b** control plane (C3, `ReviewFleetService` gRPC seam on `FLEET` 50086/9636,
  **#279**); **3c** fleet server + orchestrator skeleton + scoped forge (C1 `agent --serve-fleet`
  with `SessionManager::with_limits` + reconcile, C8 `FleetOrchestrator` FSM
  `triggered → cloning → reviewing` + coalescing `TriggerQueue` + additive `ReviewNow` RPC, C5
  `resolve_token_ref` + `build_session_forge`, **#280**).

- **2026-09-06** — **Increment 4a (forge poll, C6) — in review.** `agent-review-fleet::poll_session`
  lists open PRs, filters drafts, and emits one `FleetTrigger` per candidate onto the orchestrator
  queue, bounding pages (`MAX_POLL_PAGES`) + triggers (`MAX_TRIGGERS_PER_TICK`) against a hostile
  forge response. `serve_fleet` registers one overlap-guarded `every {poll_secs}` `agent-scheduler`
  job per enabled row, driven on a 30s tick, building each row's forge (C5) per fire. **Merged
  #281** (also carried the deferred inc-3 STATUS flip).
- **2026-09-07** — **Increment 4b (Slack watch, C7) — split into core + transport** to isolate
  the new-dependency risk. **4b-core (in review):** the new `agent-slack` crate — strict
  `parse_pr_link` (host/path via `url::Url`; Slack text is data-not-instructions; lookalike hosts
  rejected structurally) + `SlackWatch` channel→session fan-out + a `SlackTransport` seam with a
  fake, **no network dependency, fully hermetic**. A polled PR and a Slack link produce the
  identical `FleetTrigger`. **4b-core merged #282.** **4b-transport:** the real
  `tokio-tungstenite` (rustls) Socket-Mode adapter (`parse_envelope` pure + hermetic;
  `SlackSocketMode` WebSocket; `serve_socket_mode` reconnect via `agent-retry`) +
  `[review_fleet.slack]` app-token resolution (C5) + `serve_fleet` wiring; one new dep
  (`tokio-tungstenite`, rustls only) and one documented `deny.toml` skip (`webpki-roots`, a
  non-dedupable 0.26-vs-1.0 split with reqwest). **Increment 4 (both triggers) ✅.**
- **2026-09-07** — **Increment 5 (review skill + collectors) ✅** — three gated PRs off main,
  never stacked: **5a** collectors (C12: shellcheck no-ignores / go `-race`+bench / nearby-similar,
  each an `AnalysisReport` slot in `ReviewFacts`, additive proto 13–15, all off by default, **#284**);
  **5b** review skill (C11: `prompts/modes/review/0001..0006` `mode:review` fragments + `code-review`
  SKILL.md + the roster-`skill`→`prompt_context` bridge via `seed_review`, **#285**); **5c** engine
  invocation (C10: `agent_core::ReviewGrounder` seam + `EngineGrounder` impl in `agent-runtime` +
  `FleetOrchestrator::with_grounder` running the engine on `ReviewTarget::Pr(n)` and folding the
  rendered brief — framed as evidence, not instructions — into the review goal, fail-soft to a bare
  instruction; wired in `serve_fleet`, **#286**).

> Note on the exec-chokepoint / org-tier reworks (R3 #273/#274/#275, R4 #276): these are
> foundation for the [multi-tenancy track](../multi-tenancy/) (components C24/C25), tracked
> there — not fleet increments 1–8.

- **2026-11-01** — **Fleet tab Inbox | History.** The Fleet tab's list is split by a toggle.
  The Inbox (default) holds drafted and approved drafts and has **Skip all N shown**, which
  sends the ids on screen to `SkipReviews`. History holds posted, skipped and superseded
  drafts, read-only. The old "not skipped / all" status filter is replaced by a status menu
  for each view; a 500-row listing says it shows the newest 500. Review round 2: only the
  newest re-list may write the page (a slow reply from a view switched away from is
  dropped); the bulk path's batching and the repo-named confirm are tested. Review round 3:
  the cap note says older drafts *may* be hidden (exactly 500 isn't proof); History keeps
  only the finished statuses, so an unknown one shows in Inbox alone; Skip all under a
  status filter, a stale error reply and an empty skip reply are tested. Follow-up: a
  `truncated` flag on `ListReviewsReply` would replace the portal's copy of the 500 cap.
- **2026-11-01** — **Bulk skip.** `SkipReviews` skips up to 500 drafts by id in one call,
  each through `SkipReview`'s path (post lease included); the ids are explicit so nothing
  unseen is skipped. `agent fleet skip [--repo] [--status] [--dry-run] [--yes]` lists the
  open drafts, asks, and skips them. Groundwork for the Fleet tab's Inbox/History split and
  its "Skip all shown" button (next increment). Review round 3: repo names printed by the
  CLI also have hidden and bidi controls replaced, so a reversed name can't mislead the
  confirm; echoed ids are escaped before they are cut; the whole list → ask → skip flow is
  tested against a fake fleet; a bad verb fails before the config is read; and a leading
  `--tenant` is refused rather than ignored.
- **2026-10-31** — **Fix: the NixOS fleet never made a per-repo checkout.** The per-row
  review factory is wired only when `[review] backend = "local"` and `[review_fleet] root`
  are both set. `nixosModules.agent-stack` set only the root, so every trigger on l2 since
  the systemd cutover fetched into an empty workspace (`fatal: not a git repository`) and
  no draft was made. The module now sets the backend, and `--serve-fleet` refuses to start
  with a root but no factory instead of reviewing the wrong repo.
- **2026-10-31** — **Skip a draft, and filter the Fleet tab by repo.** `SkipReview` marks a
  draft `skipped` (never posted; shares the approve post lease so the two cannot both win;
  `(approve, review)`). `ListReviews.exclude_status` lets the portal hide skipped drafts by
  default. The Fleet tab's repo filter is now a menu of known repos (shown as `owner/name`),
  and the status menu gains "not skipped" (default), "skipped" and "all".
- **2026-10-31** — **Review follow-ups (#665, #667 fleet drafts).** A `go test` run whose
  packages never built (no C compiler for `-race`, an offline module) is now recorded `failed`
  with the cause, not `ok` with no findings; the race-bench check asserts the race was found and
  the bench ran, not just that each command was attempted; the runtime-PATH check's builder-only
  row uses a real binary and proves the builder sees it; `update_draft` locks skipped drafts.
- **2026-11-01** — **Be a good citizen of the forge.** The forge client honours long
  `Retry-After` and rate-limit reset hints (clamped to 15 min, not 20 s), holds a spent quota
  per `(api base, credential hash)` instead of retrying into it, and sends `If-None-Match` on
  GETs (a `304` is served from a bounded cache). A failing poll row backs off 60 s → 30 min.
  The PR list's head SHA rides on the trigger, so an unchanged PR ends `UpToDate` before any
  git fetch. This makes a 60 s `poll_secs` cheap.
  Review round 1: the cache copies a body only on a `304` and evicts the least recently
  used; a `304` reporting a spent quota holds it; docs name the poll as the re-driver of a
  rate-limited webhook/Slack/`ReviewNow` review; tests for a cached page's shape and an
  HTTP-date `Retry-After` end to end.
  Review round 2: a trigger folded into a pending one with a different (or no) head drops
  the listed-head hint, so a webhook for a new push is never answered `UpToDate` on a stale
  poll head; the capacity shed runs before the history read; a second client sharing the
  pacer is tested to honour a held quota; the hint-less 429 → 60 s give-up is documented
  as deliberate (GitHub's secondary-limit advice).
  Review round 3: a GitHub App credential keys its quota on the tenant + installation ref
  (`TokenSource::quota_identity`), so the hourly token rotation keeps the held gate and
  the ETag cache; a `304` whose cache entry went while the request was out is re-sent
  once unconditionally instead of failing the call; the cache's 64 MiB bound is stated as
  wire bytes. Review round 4: the ETag cache is bounded per quota (64 entries) and in all
  (1024 entries, 16 MiB wire; the parsed worst case, ~10x, is stated), the heaviest quota evicting its own oldest, so a fleet
  with more than 32 polled paths still hits and one tenant can't empty another's; cached
  bodies are shared (`Arc`); an identity-keyed quota's gate is checked before the token
  mint; the identity length-prefixes the tenant (no separator collisions); a 403 is a
  limit only when its `Retry-After` parses or the quota is spent. After merge (#679's
  last fleet draft): a 5xx is a limit only when its `Retry-After` parses, the same rule as
  a 403; a body is cloned into the cache only once it is known to be kept; an entry larger
  than the whole byte budget is refused (and the clone runs outside the shared cache lock); the mint and OAuth paths state why they hold no
  gate. Follow-up: the webhook could carry the PR's head SHA (GitHub's payload
  names it) so a webhook-first trigger gets the early `UpToDate` too; today it always
  fetches, which is only conservative.
- **2026-11-02 — a failed post says why; the button says "Post review".**
  - **The failure:** the first Approve on l2 (xtcp2 #283) failed because the GitHub App
    install is read-only (`pull_requests: read`). The 403 reached the portal as a bare
    INTERNAL `repo: forge api returned http 403`, and nothing was logged.
  - **The server now** logs every failed post and counts it (`outcome="post_failed"`). It
    turns 401/403/404/422 into a `forge refused …` FAILED_PRECONDITION that names the fix.
  - **The portal** shows the server's message, and calls the action **Post review**. "Approve"
    read as approving the PR, but the post is a comment-only review. A failure stays up until
    **Dismiss**.
  - **Fleet review round 1 fixes:** a rate-limited 403 (`rate limited for <n>s`, also after the
    in-place retries run out) is no longer read as a credential problem; 401 says "refresh the
    credential" rather than naming the App permission; the hint is worded for any forge; the
    message wording lives in `agent-core` (`forge_http_error` / `forge_rate_limited` /
    `forge_refusal_status`, pinned by a test) instead of being re-parsed from `agent-forge`'s
    text; `post_with_lease` is table-tested for the commit, the release on failure, and the
    held and committed leases that never reach the forge.
- **2026-11-08 — a force-pushed PR is reviewed again.**
  - **The failure:** after a rebase and force-push of agent-seddon #708, every trigger failed with
    `git fetch … refs/pull/708/head:refs/fleet/pr/708 … ! [rejected] (non-fast-forward)`, so the
    PR kept its old draft and was never reviewed at its new head.
  - **The fix:** `fetch_pr`'s refspec is forced (`+refs/pull/<n>/head:refs/fleet/pr/<n>`). The
    local ref is the fleet's own namespace, so replacing it loses nothing.
  - `fetch_pr_follows_the_head` (real git): a push, a force-push (amend) and a reset backwards
    each land on the new head; the last two fail without the `+`.
  - **From the #709 draft:** `agent --review <PR#>` resolved the local ref first, so after a
    force-push it reviewed the old head silently. It now always fetches; the local ref stands in,
    with a warning, only when the fetch fails (`review_pr_resolves_the_fetched_head`). A template
    that already starts with `+` is not doubled to `++`.
  - **From the b10320b5 draft (follow-up PR):** the offline fallback resolved the local ref in the
    checkout, while `fetch_pr` writes it into the mirror, so it never found it when a mirror
    exists; it is dropped, and a failed fetch now fails the review. Fleet grounding fetched the
    head a second time; the fleet now grounds with `ReviewTarget::PrAt { number, head }`
    (wire `pr:<n>@<oid>`), using the head it already fetched, refused unless it is a full hex
    object id (`review_pr_at_uses_the_given_head`).
  - **From the #710 draft (follow-up PR):** the head is checked before any repo work (it ran
    after `branches()`), and also where the gRPC server decodes `pr:<n>@<oid>`; both use one
    `agent_core::is_object_id`. The wire form lives in one `review_target` module shared by the
    client and server. `resolve` destructures `Pr` and `PrAt` once each (a shared `pr_base`).
    The fleet test double records the head and asserts grounding gets the fetched one. A remote
    collector must hold the oid (`docs/components/git.md`).
- **Roster author filter (follow-up PR, 2026-11-24).** A row can now poll one person's PRs on a busy
  repo (NixOS/nixpkgs has about 12k open). `FleetSession` gains `pr_authors` (forge logins;
  empty ⇒ every author) and `max_prs` (the newest N matching PRs per poll; `0` ⇒ the 64 cap;
  clamped to `MAX_FLEET_PRS`). Both are `serde(default)` and proto fields 17/18, so existing
  rows and stores are unchanged.
  - **Validation (fail closed):** each author must be a GitHub-shaped login (`is_forge_login`:
    1–39 ASCII alphanumerics and inner single hyphens), and a row may name at most 16. A login
    is pasted into a search query, so a space, `:` or `+` is refused rather than escaped.
  - **The forge:** `Forge::list_prs_by_author` defaults to `list_prs` plus a case-insensitive
    author filter (used by Gitea, GitLab, Bitbucket and the gRPC forge). GitHub overrides it
    with one search call:
    `search/issues?q=repo:o/r+is:pr+is:open+draft:false+author:<login>&sort=created&order=desc&per_page=100`.
    Search items carry no head, so the trigger's head hint is empty and the orchestrator fetches
    the PR before its dedup.
  - **The poll:** `poll_session` re-checks the author and draft flag (the answer is untrusted).
    It merges every author's PRs by number, emits the newest `max_prs`, and all authors share
    one `MAX_POLL_PAGES` budget.
  - **Tests:** `poll_author_cases` (11 rows: filtering, merge order, case, duplicates, caps 1,
    10 and clamped, a forge that ignores the filter, endless pages), `search_prs_cases`, and
    `adversarial_bad_author_is_refused`. Plus 13 roster-validation rows in `crud_contract` and
    `boundary_max_prs_clamped`.
  - **The portal:** the Dart stubs were not regenerated, because the generator now rewrites
    every file. The roster dialog edits a `deepCopy()` of the stored row, so these fields
    survive a portal edit as unknown fields. Showing and editing them in the portal is a
    follow-up.
  - **The fleet's draft of this PR was unusable:** GLM 5.3 returned token soup under
    concurrent load (see the GLM note under follow-ups). A single clean GLM pass found no
    must-fix; its one cheap point is fixed here: an author listed twice in two cases
    (`me`, `ME`) is searched once (`corner_duplicate_author_searched_once`). Its worry that
    GitHub's search might refuse `draft:false` was checked live: the qualifier works.

- **A runaway turn is not resent (follow-up PR, 2026-11-25).** On 2026-11-24 the drafts of
  #734 and #735 were token soup. GLM 5.3 degraded under concurrent load: several
  long-context streams in flight ran to the 16384-token cap with multilingual garbage, while
  single requests were clean. The loop then fed the truncated turn back as history ("continue
  where you left off"), and the next turn, poisoned by it, became the review.
  - **The fix (`agent.rs`):** a turn cut off at the cap is dropped from the prompt (the
    transcript keeps it), and the nudge asks for a brief new answer, once per streak. The
    three-strikes DNF is unchanged, so a server that keeps running away fails the review
    instead of drafting it.
  - **Test:** `adversarial_truncated_fragment_never_resent` (1 and MAX runaways, and a
    streak broken by a tool turn or an empty turn): no later request carries the fragment,
    the prompt grows by at most the nudge, each streak gets one nudge, and the transcript
    keeps every runaway.
  - **On l2 (host config in `~/nixos/desktop/l2`, not this repo):** the fleet's concurrency
    is cut to 2 (`review_fleet.max_total`/`max_per_user`) until the GLM server holds up
    under load.
  - **Carried:** a test that renders a post-truncation prompt (`user(goal)`,
    `user(nudge)`, no assistant between) through the Anthropic conversion, which coalesces
    consecutive same-role turns today.

- **Each draft says when its PR was opened and when it was reviewed (follow-up PR,
  2026-11-28).** Asked for while reading nixpkgs drafts: a review of a weeks-old PR reads
  differently from a fresh one. The first of three PRs; the condensed postable review (per
  [`03-condensed-review.md`](../review-graph/03-condensed-review.md)) and its portal tab follow.
  - **Wire:** the forges parse `created_at` (Bitbucket `created_on`) with a new strict
    RFC 3339 parser, `agent_core::utc_time` (no date crate). `PullRequest.created_at_ms` →
    `ReviewMeta.pr_created_at_ms` (grounding's `pr_base` already fetches the PR) → the draft
    row and `ReviewSummary` 14/15 with `reviewed_at_ms`. All additive (`buf breaking` passes;
    ClickHouse `ADD COLUMN IF NOT EXISTS`); 0 means unknown.
  - **Draft `.md`:** `- PR opened: <UTC> (<age> before the review)` and `- Reviewed: <UTC>`
    above the review time. The age is rounded to the nearest hour.
  - **Portal:** the detail header computes the ages from now; each list row shows
    `opened 5d 3h ago`. The `review_fleet.pb.dart` fields are added by hand in the existing
    codegen style (as in #700); the newer generator's output needs a newer protobuf runtime.
  - **Tests:** `utc_time` tables (offsets, fractions, leap seconds, invalid dates, pre-1970,
    oversized input), `draft_times_cases`, the forges' `created_at_cases`, the wire round
    trips, and `review_times_test.dart` (adversarial: max uint64, negative, past
    `DateTime`'s range).

## Decisions of record

- **Multi-tenancy is its own track** (2026-09-05): the system-wide tenancy work (process
  isolation, data RLS, config/state) graduated to [`../multi-tenancy/`](../multi-tenancy/) —
  it makes the whole agent multi-tenant, not just the fleet. The three planes, their decisions
  (structural enforcement, tier ladder, `PerTenant<Store>`, ROW POLICY, split config by
  ownership) and the grounding audits live there. The fleet runs at **Tier 0** and lays that
  track's foundation (see the build-order note above).
- **Sub-agents are phased** (2026-09-05): no child-session/spawn mechanism exists today (all
  parallelism is in-process — review fan-out, per-tool spawn, provider fork; cwd is
  process-global; `SessionKey` is flat; `AGENT_IDENTITY` isn't inherited across spawns). The
  fleet ships on in-process parallelism; the **child-session + workspace-inheritance**
  subsystem is fully designed (increment 8, C20–C22) and built later. Increment 1's
  `resolve_cwd` reserves the inheritance seam so this is drop-in.
- **Both triggers in v1** (Slack watch + forge poll).
- **Per-session token** (`token_ref` in the roster; resolved to a session-scoped `Forge` +
  git env; never persisted raw, never logged).
- **Persisted, live-CRUD roster** (sqlite; `ReviewFleetService` control plane).
- **Drafts → `.md` + ClickHouse** (`agent_review_drafts` + `agent_review_feedback`, both
  new; `agent_reviews` left untouched).
- **Draft → human approve → post** (`dry_run` lifted per `review_id`, never globally).

## Corrections folded in (from anchor verification, 2026-09-05)

1. `ReviewTarget` / `ReviewRecord` live in `agent-core/src/lib.rs` (4762 / 5316), not
   `agent-review`.
2. `agent_reviews` + `agent_review_collectors` ClickHouse tables **already exist**
   (`rows.rs:162/206`) and `agent_reviews` is deliberately anonymized (`repo_hash`, no PR#)
   — the fleet adds separate `agent_review_drafts` + `agent_review_feedback` tables, joining
   on `head_rev`/`head_sha`.
3. `Forge` is **not** policy-gated in the trait; gating + `dry_run` (default true) live in
   `ForgeTool` (`agent-tools/src/forge.rs`).
4. `PullRequest` has `draft: bool` but **no head SHA** — head is `source_branch`; the
   resolved oid appears on `WorktreeHandle` after checkout, so head-SHA dedup keys on the
   post-checkout oid.
5. Scheduler poll is a per-job `every 300s` spec (native); the CLI *tick* default is 30s
   (separate knob).
6. `--serve-sessions` / `SessionManager` already exist end-to-end; the fleet drives them.
   `SessionManager` is unbounded today (`with_limits` present but unwired) — the fleet wires
   it.
7. Per-session cwd is confirmed shared (`settings.cwd`, `agent.rs:905`), not per-session —
   increment 1's central change.
8. Shipped review prompts are under `prompts/modes.example/review/` (`.example`).

## Deferrals / open questions

- Approval gesture: Slack reply/reaction is the recommended primary; portal button + CLI/
  gRPC approver are alternatives the persisted draft already enables. Confirm the primary at
  increment 6.
- `agent-slack` transport: Socket Mode (no inbound port) in v1; an Events-API webhook
  (needs a port + public ingress) is a later option.
- Auth on the control plane and containerized per-session isolation remain non-goals
  (transport-trust; one host, one process).
- A learned / auto-approve path is explicitly out of scope (human-in-the-loop is the point).
