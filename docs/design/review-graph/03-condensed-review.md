# 03 — The condensed review

A second, short version of every review draft, kept next to the full one. For example, a
nixpkgs reviewer wants a few lines, not a 30 KB report.

## Contract

| Rule | Value |
|---|---|
| Bullets | 1–9 (fewer than 10; the default `max_bullets` is 9) |
| Each bullet | One line: no `\n` or `\r`, at most `max_line_chars` characters (default 200), trimmed, non-empty |
| Order | Must-fix first; then the key positives; then minor items in one bullet at most |
| No must-fix | The first bullet says so ("No blocking issues found.") |
| Content | Concrete and cited (`file:line` where it helps); no headings, no code blocks, no NixOS mention |
| Source | Only the assembled full review. The condense step sees no diff and no tools, so it can't introduce new claims |

**Mechanism.** One `structured::complete_structured` call
(`crates/agent-runtime/src/structured.rs:36`) with the schema:

```json
{ "type": "object", "additionalProperties": false, "required": ["bullets"],
  "properties": { "bullets": { "type": "array", "minItems": 1, "maxItems": 9,
    "items": { "type": "string", "minLength": 1, "maxLength": 200 } } } }
```

The values shown are the defaults. `maxItems` and `maxLength` are generated from
`CondenseParams` (below), never hard-coded.

The model is untrusted, so the output is **validated and then clamped**, never trusted.
Validation and clamping split the work:

- **Validation** (`complete_structured`) enforces only the *structure*: an object with a
  `bullets` array of strings and no extra fields. A structural failure means condense
  failed.
- The `maxItems` / `maxLength` sent in the schema tell the model the limits, but they are
  **not** enforced as validation errors. Too many or too-long bullets are cut by the clamp,
  which is why `boundary_ten_truncated_to_nine` truncates rather than fails.

The clamp:

- Keeps the first `max_bullets` bullets (default 9).
- Replaces control characters and newlines with spaces and collapses whitespace.
- Truncates each bullet at `max_line_chars` characters (default 200) on a UTF-8 boundary,
  with `…`.
- Drops empty bullets.
- Strips leading `-`/`*`/`#` so markdown can't nest.
- Rewrites links to plain text, since the condensed text is posted to a forge. The order
  matters: inline links are rewritten first, then bare URLs are wrapped, because rewriting
  `[http://evil](https://x)` produces a new bare URL.
  - inline links and images (`[text](https://…)`, `![alt](https://…)`) become their
    text;
  - GFM autolinks (`<https://…>`) and bare `http(s)://` URLs are wrapped in a code span,
    so they render inert. A URL already inside a code span is skipped, so it is never
    wrapped twice;
  - reference-style link definitions (`[x]: https://…`) are dropped;
  - raw HTML tags (`<img …>`, `<details>`, any `<tag …>`) are removed, keeping their
    text content. Some forges allow `<img>`, and others sanitise less than GitHub does.

  Code spans are kept.

If nothing survives the clamp, condense counts as failed
([02](02-pipeline-executor.md#deadlines-failures-fallbacks)). The prompt is the new fragment
`prompts/modes/review/0009_condense.md`.

**Model.** The model is chosen by role: the call carries `RouteHint{role: Summarize}`.
`config/fleet-review-router.toml` gains a `[[route.rules]] match={role="summarize"}` rule that
prefers the heavy tier, so condense uses the strong model and not the local one used for
digest summaries. In the graph, the `condense` node's `provider` param overrides this.

**One function, two callers.** `agent_review::condense(provider, full_markdown, params:
CondenseParams) -> Result<Vec<String>>`. `CondenseParams { max_bullets, max_line_chars }`
defaults to 9 and 200, and is clamped to 1–9 and 40–200. The JSON schema's `maxItems` and
`maxLength`, and the clamp below, are generated from those params, so a graph's
`max_bullets: 5` is honoured rather than ignored. The function is called by:

- `EngineDrafter::draft` on the single-session path (increment 2), with
  `CondenseParams::default()`, after `render_draft`
  (`crates/agent-runtime/src/agent.rs:569`) and before `record_draft` (`:600`);
- the graph's `condense` node (increment 4).

It runs on the **narrative** (the model's review), not on the grounded-facts appendix that
`render_draft` adds.

## Storage

- **Record.** `ReviewDraftRecord` (`crates/agent-core/src/lib.rs:6284`) gains
  `#[serde(default)] pub condensed: String`. It holds the bullets joined as `- …\n` lines,
  capped at 4 KiB. The cap is in bytes and the bullet limit is in characters, so 9 CJK
  bullets can exceed it. When that happens, the join keeps whole bullets only (never
  cutting mid-bullet), dropping from the end, which is the least important (must-fix
  comes first), and appends a `- …` marker line. Row:
  `boundary_multibyte_bullets_over_4kib_keep_whole_bullets`. One bullet always survives:
  with `max_line_chars` at most 200, a bullet is at most 200 × 4 bytes plus its marker,
  about 800 bytes, well under 4 KiB. So the cap can never empty `condensed` and flip
  posting to the `full` fallback. Status rows (supersede,
  skip, post) clone the record, so the field carries over unchanged.
- **ClickHouse.** In `nix/clickhouse/schema.sql`, next to the `requested_by`/`approved_by`
  precedent at `:224-225`:

  ```sql
  ALTER TABLE agent.agent_review_drafts ADD COLUMN IF NOT EXISTS condensed String AFTER approved_by;
  ```

  Following the comment there, `clickhouse-migrate` must run before an agent that writes the
  column is deployed. `nix/fleet-redeploy.nix` and the NixOS module's migrate unit already do
  this.
- **Rows and history.** Add the field to `ReviewDraftRow` (`crates/agent-telemetry/src/rows.rs:314`)
  and its `from_event`. Add the column to the three SELECT lists in
  `crates/agent-telemetry/src/history.rs` (the `drafts_query!` macro at `:67`, the `prior`
  query and `draft_by_id`), and map it in `record_from_row` (`:258`).
- **Proto.** In `crates/agent-proto/proto/agent/v1/review_fleet.proto`, all changes are
  additive, so `buf breaking` passes:
  - `ReviewSummary.has_condensed = 17` (`bool`, so the list can show a marker without the text)
    and `ReviewSummary.one_line = 16` (as built in 2a).
  - `GetReviewReply.condensed_body = 4`.
  - `UpdateReviewRequest.condensed_body = 3` gets explicit presence (proto3 `optional`).
    Absent means "leave it alone", and `""` means "clear it"; a plain proto3 `string` can't
    tell those apart. The existing `body = 2` stays a plain `string`, because changing
    its cardinality would trip `buf breaking`. So an edit that sends only
    `condensed_body` must also resend the current `body`. A stale resend could silently
    revert another editor's save, so `UpdateReviewRequest` also gains
    `expected_body_sha256 = 4`. That is the SHA-256 of the body the editor started from,
    returned as `GetReviewReply.body_sha256 = 6`. The server compares it under the
    draft's post lease and answers `status = "conflict"` on a mismatch, never
    overwriting. Leaving it empty keeps today's last-writer-wins behaviour for older
    clients. The portal always sends it. Two editors saving *different condensed texts* over
    the same unchanged body still last-writer-win on `condensed_body`. That is deliberate:
    the condensed text is derived and cheap to redo, and guarding it too would need a
    second sha for little value. Rows: `adversarial_stale_body_resend_rejected`,
    `positive_matching_sha_saves`, `corner_empty_sha_last_writer_wins`.
  - `GetReviewReply.condensed_stale = 5` and `UpdateReviewReply.condensed_stale = 2`
    (`bool`).
  - `ReviewDraftRecord.condensed_stale` (`#[serde(default)]`) plus a ClickHouse
    `condensed_stale UInt8 DEFAULT 0` column, so the flag survives a reload.
  - Then `nix run .#gen-dart` (keeping only the intended files) and `nix run .#gen-openapi`.

## Editing

The portal's editor (`UpdateReview` → `EngineDraftEditor`) can edit either text. Editing the
**full** body does not regenerate the condensed one. Instead, the reply sets
`condensed_stale = true`, and the portal shows "the condensed version predates your edit".
"Re-condense" is a later follow-up, not part of this increment.

## Posting

The roster row `FleetSession` (`crates/agent-core/src/lib.rs:3269`; proto `FleetSession`, next
free field 16) gains:

```rust
#[serde(default)]            // existing roster JSON and stored rows still load
pub post: PostVersion,       // Full (default) | Condensed | Both
```

It is a closed enum checked in `validate()`. An unknown wire string is rejected, never mapped
to a default.

`EngineApprover::approve` reads the body at `crates/agent-runtime/src/agent.rs:883`
(`read_confined_body`) and posts at `:908` (`review_pr`). It picks the text by `row.post`:

| `post` | Posted text |
|---|---|
| `full` | The full body (today's behaviour) |
| `condensed` | The condensed bullets. If they are empty, it falls back to `full` and logs `post_fallback=condensed_empty` |
| `both` | The condensed bullets, then `<details><summary>Full review</summary>` + the full body + `</details>` (details below). With no condensed bullets, the full body alone, logging `post_fallback=condensed_empty` |

For `post = both`:

- **Escaping.** The full body is model output, and a `</details` in it would close the
  collapse early. One rule covers both tags. A case-insensitive `<details` or
  `</details` is escaped when it is followed by whitespace, `/`, `>` or the end of input.
  That is the HTML5 tag-name boundary, so the rule also catches:
  - end tags with whitespace, a `/` or attributes (`</details >`, `</details/>`,
    `</details foo="x">`), which HTML5 still parses as closing the element;
  - self-closing openings (`<details/>`). HTML5 ignores the flag on a non-void element,
    so these still open a collapse.

  A different tag name such as `</detailsx>` doesn't match. Only the leading `<` is
  replaced (with `&lt;`), so the rest of the tag is kept as text. Openings matter too: a
  nested collapse would make the wrapper's own `</details>` close the inner one. The
  escape also applies inside code spans and blocks, where a review quoting the tag shows
  `&lt;details`. That asymmetry with bare-URL wrapping (which skips code) is deliberate.
  CommonMark suppresses HTML in code, but forges that sanitize less than GitHub may not
  honour that, and an escape that also fires inside code is the safe direction. Row:
  `adversarial_body_closes_details_early`, with the `</details >`, `</DETAILS>`,
  `</details/>`, `</details />`, `</details foo="x">`, `</details foo>`, nested `<details>`,
  `<DETAILS>`, `<details/>` and (not escaped) `</detailsx>` variants. The same escape is
  applied to the joined condensed bullets, as defense in depth on top of the clamp's tag
  removal, so neither half of the comment can open or close the wrapper.
- **Comments.** An unclosed `<!--` in the body would swallow the wrapper's closing
  `</details>`. Every `<!--` is escaped to `&lt;!--` on this path as well. Row:
  `adversarial_body_unclosed_html_comment`.
- **Order.** Escape first, then truncate. The escape lengthens the text (`</details` →
  `&lt;/details`), so the budget is computed on the escaped body. The bullets, the
  `<details><summary>` line, the truncation marker line and the closing `</details>` all
  count against the budget.
- **Size.** GitHub's comment limit is 65,536 characters, and the body is already capped
  at `MAX_DRAFT_BYTES` (64,000), so the combined comment can overflow. The full body inside
  `<details>` is truncated on a UTF-8 boundary, at a line break where possible, with a
  "… truncated, see the draft" line, so the bullets and the closing tag always fit. The
  limit is a per-forge constant (`FORGE_COMMENT_MAX_CHARS`). Row:
  `boundary_both_at_comment_limit`.

Nothing is posted without a human Approve. That rule is unchanged.

## Portal

- `fleet_page.dart` `_DetailMode` gains `condensed`, a fourth segment (key
  `fleet.detail.condensed`). It is editable in Inbox and read-only in History.
- The list row shows a small "≡" marker when `has_condensed`.
- The roster dialog (`fleet_session_dialog.dart`) gains a "Post" dropdown
  (`fleet.session.post`).
- Spec rows: `positive_condensed_tab_shows_bullets`, `corner_no_condensed_says_so`,
  `positive_edit_condensed_saves`, `negative_history_condensed_read_only`,
  `positive_roster_post_choice_round_trips`, `positive_edit_full_body_marks_condensed_stale`
  (the server sets `condensed_stale`, it survives a reload, and the portal shows the
  notice), `corner_edit_condensed_only_leaves_stale_clear`,
  `corner_absent_condensed_body_unchanged` and `corner_empty_condensed_body_clears` (both
  presence rows).
- A Playwright contact sheet against the offline fake.

## Tests (increment 2)

The `condense()` clamp table, rstest with a description and an expected outcome per row:

- `positive_five_bullets`
- `positive_graph_max_bullets_five_honoured` (`CondenseParams { max_bullets: 5, .. }`
  keeps 5)
- `boundary_max_bullets_zero_clamped_to_one`, `boundary_max_bullets_ten_clamped_to_nine`,
  `boundary_max_line_chars_30_clamped_to_40`, `boundary_max_line_chars_250_clamped_to_200`
- `adversarial_link_text_is_url_wrapped_after_rewrite` (`[http://evil](https://x)` ends
  as a code span, never a live URL)
- `corner_url_in_code_span_not_double_wrapped` (single- and double-backtick spans, since
  CommonMark spans open with a backtick run of any length), and
  `corner_url_in_code_block_not_wrapped` (bare-URL wrapping skips fenced code blocks too)
- `corner_unbalanced_backtick_url_still_wrapped` (an unmatched backtick opens no code span
  in CommonMark, so the URL after it is still wrapped)
- `boundary_nine_kept` / `boundary_ten_truncated_to_nine`
- `boundary_200_chars` / `boundary_201_truncated`
- `corner_multibyte_truncation`
- `negative_empty_array_fails`
- `negative_non_json_fails`
- `adversarial_newline_injection` (`"a\n## Approve"` → one line)
- `adversarial_markdown_heading_stripped`
- `adversarial_huge_string` (1 MB → capped)
- `adversarial_extra_fields_rejected`
- `adversarial_markdown_link_stripped` (`"see [here](https://evil)"` → `"see here"`,
  and the same for an image)
- `adversarial_html_tag_in_bullet` (`<img src=x onerror=…>` removed), `adversarial_autolink_stripped`, `adversarial_bare_url`,
  `adversarial_reference_definition_dropped`

There are also roster `post` cases (`adversarial_unknown_variant_rejected`), posting choice
cases (including `corner_both_with_empty_condensed_posts_full`), and a ClickHouse row
round-trip.

## As-built 2a

Increment 2a generates and stores the short versions; posting (2b) and the portal (2c) follow.
Where it departs from the design above:

- **A one-line version.** The user asked for one line with the verdict and the main push-back.
  The same call returns `{"bullets": [...], "one_line": "..."}`. `one_line` is cleaned like a
  bullet and cut to 280 characters (`ONE_LINE_MAX_CHARS`); with no must-fix it reads "No
  blocking issues found.". It is stored as `ReviewDraftRecord.one_line` and ClickHouse
  `one_line String DEFAULT ''`, and crosses as `ReviewSummary.one_line = 16`.
- **A shape-only schema.** The draft-07 validator enforces the whole schema, so `maxItems` and
  `maxLength` would turn a too-long reply into a failure. The schema states the shape (an object
  with exactly `bullets` and `one_line`, `minItems: 1`, `minLength: 1`) and gives the limits in
  `description` strings; the clamp enforces them. Too many or too-long bullets are cut, as
  designed.
- **The prompt is a const** in `condense.rs`, not a `0009_condense.md` fragment: it is part of
  the contract the clamp tests pin. The graph's `condense` node (increment 4) can still override
  it. The review is passed between `<<<REVIEW` / `REVIEW>>>` markers and the prompt says it is data.
- **The clamp, per line:** whitespace and control characters become single spaces; leading
  `>`, `-`/`*`/`+`/`#` runs followed by a space, and fence openers are stripped; reference
  definitions are dropped; outside code spans (CommonMark backtick runs, with escaped backticks
  honoured), autolinks become their URL, HTML comments and tags are removed, inline links and
  images become their text (to a fixpoint, so nesting can't rebuild one), a remaining `](` is
  broken, a stray `<` before a tag name is escaped, and bare `http(s)://`, `ftp://` and `www.`
  URLs are wrapped in a code span whose fence is one backtick longer than any run on the line.
  The line is cut to its budget with `…` and re-cleaned, shrinking the budget if wrapping grew it.
- **Proto numbers.** `ReviewSummary.one_line = 16`, `has_condensed = 17`;
  `GetReviewReply.condensed_body = 4`. 2b's `condensed_stale` / `body_sha256` take 5 and 6.
- **A list reads a marker.** `list_drafts` projects `if(condensed = '', '', '…') AS condensed`, so
  a 10,000-row fetch doesn't carry 4 KiB per row. Status rows (supersede, skip, post) are built
  from `draft_by_id` / `prior`, which read the text, so the marker is never written back.
- **The call.** `EngineDrafter::draft` runs it after writing the `.md` and before `record_draft`:
  `Agent::complete_structured` with one repair, a 180 s timeout, `RouteRole::Summarize`
  (`config/fleet-review-router.toml` sends `summarize` to the heavy tier). A blank narrative
  isn't sent. Every failure is logged and leaves both fields empty.

- **Carried to 2b** (from #738's review): make the list's `…` marker impossible to persist (a
  `has_condensed` flag or a check in `record_draft`, one shared marker constant, supersede through
  the same status-row helper); and decide reference-style links (`[text][1]`) before posting the
  condensed text next to the full body, whose `[1]: https://…` definition could activate them.

## As-built 2b-i

What Approve posts. Departures from [Posting](#posting):

- **A fourth choice, `one_line`.** `FleetSession.post` is a string (`""`/`full`, `condensed`,
  `one_line`, `both`) checked by `validate()`, like `backend`, so the infallible proto conversion
  needs no error path; `post_version()` reads it as `PostVersion`. Proto: `FleetSession.post = 19`,
  `ApproveRequest.post = 2` (empty keeps the row's; unknown is `INVALID_ARGUMENT` before the
  approver runs). `FleetApprover::approve` gains `post: Option<PostVersion>`.
- **Fallbacks.** `one_line` empty → the bullets (`one_line_empty`) → the full review;
  `condensed`/`both` empty → the full review (`condensed_empty`). The list marker counts as empty.
- **`both`.** Besides the escape and the size budget designed above, a code fence the full review
  leaves open is closed (same character, same length), since an open fence would read the
  wrapper's `</details>` as code. The budget is computed after escaping, and a long closing fence
  re-cuts.
- **Reference links (#738 carry).** The clamp escapes every unescaped `[` outside code spans, so
  `[text][1]` or a bare `[1]` in a short version can't resolve against a definition in the full
  review. Stored short versions therefore contain `\[`.
- **The list marker (#738 carry)** is one constant, `agent_core::CONDENSED_LIST_MARKER`, used by
  the SQL test, the client and posting; `record_draft` refuses to save it (logs, clears the field).
- **Redaction.** The full draft is redacted at render (C13), but the short versions came from
  the raw narrative. Now the narrative is redacted before the condense call, and every bullet and
  the one line are redacted again before the clamp, so a token the model repeats or invents in
  its reply is never stored or posted (`adversarial_token_never_posted`, every `PostVersion`).
- **Not yet:** the editing half (2b-ii: `UpdateReview` of the short versions,
  `expected_body_sha256`, `condensed_stale`) and the portal (2c). Supersede still builds its row
  inline (it clones a by-id record, so it never sees the marker).

## As-built 2b-ii

Editing the short versions. Departures from [Editing](#editing) and the storage plan:

- **A sidecar, not a ClickHouse column.** The history is eventually consistent, so a save read
  straight back could show the old text. Edited short versions and `condensed_stale` go to
  `<draft>.md.short.json` next to the `.md` (confined, capped at 32 KiB, malformed or symlinked
  out of the root is ignored; written to a temp file and renamed). `GetReview` and Approve lay
  it over the record, so the posted text is the edited one, and the posted row records it.
  The editor writes **no** history row: it would carry `status` from a read that may predate a
  post or skip still in the flush window and land newer, reverting the status. So until a
  draft is posted, the list's `one_line` / `has_condensed` show the generated versions.
  `condensed_stale` lives only in the sidecar.
- **Wire.** `UpdateReviewRequest`: `optional string condensed_body = 3`,
  `string expected_body_sha256 = 4`, `optional string one_line = 5` (absent leaves a field
  alone, `""` clears it). `UpdateReviewReply.condensed_stale = 2`, status `"conflict"`.
  `GetReviewReply.condensed_stale = 5`, `body_sha256 = 6` (SHA-256 of the body as returned,
  so a truncated read can only conflict, never overwrite).
- **Domain.** `FleetDraftEditor::update(review_id, &DraftEdit)` replaces `update_body`;
  `UpdateOutcome::Updated { condensed_stale }` and `Conflict`. `DraftEdit::validate` caps an
  edited condensed review at 8 KiB and the one line at 280 characters on one line; the server
  answers `INVALID_ARGUMENT` before any lookup. User edits are not re-cleaned (the author
  chose the text); posting still escapes the `<details>` wrapper.
- **One save at a time.** The editor holds a per-process lock across the hash check and the
  writes (one fleet process serves edits), instead of the post lease. The sidecar is written
  before the body, so a failed body write leaves the body and its hash unchanged and the same
  save can be retried. A sidecar is held to the edit contract on read too (a value over the
  caps, or a multi-line one line, and it is ignored). Editing the condensed review to exactly the
  list marker `…` is refused.
- **The stale rule.** Editing the condensed review clears the flag; changing the body sets it
  when there is a condensed review; anything else keeps it. Editing only the one line leaves it.
- **Carried to 2c** (from #740's review): regenerate the `review_fleet` Dart stubs, and switch the
  portal's editor from `update_review` (empty hash, last-writer-wins) to sending
  `expected_body_sha256` and handling `conflict`.

## As-built 2c

The portal's Fleet tab ([`fleet_page.dart`](../../../portal/lib/src/pages/fleet_page.dart)):

- **A version selector** (`fleet.detail.version`): Full / Concise / One line, next to View / Edit /
  Preview, which apply to the selected version. A draft without a short version says so
  (`fleet.detail.no_condensed`, `fleet.detail.no_one_line`). The one line is plain text; its
  editor is one line (line breaks filtered) of at most 280 characters.
- **Saving** sends the body every time, a short version only when it changed (absent leaves it
  alone, an emptied one is sent as `""` and clears it), and `expected_body_sha256` from the read.
  A `conflict` reply says so and reloads, discarding the edit. An unsaved edit of any version
  disables Post review.
- **The stale notice** (`fleet.detail.stale`) shows on the short-version tabs when the full
  review was edited after them.
- **The Approve dialog** has a "What to post" radio group (`fleet.approve.post.<wire>`), starting
  on the roster row's `post` when the draft has that version, else Full; versions the draft
  hasn't got are disabled. It always sends `ApproveRequest.post`.
- **The roster dialog** has a Post dropdown (`fleet.session.dialog.post`); `buildSession` refuses
  an unknown value.
- **The list** shows each draft's one line under its row (`fleet.review.one_line.<id>`).
- **Stubs.** `review_fleet.pb.dart` is hand-edited in its existing style (the pinned
  `protoc-gen-dart` now emits a different API, so a regeneration would drift the whole tree);
  `review_fleet.pbjson.dart` is regenerated (only new fields differ). They also gain the
  missing `FleetSession.pr_authors`/`max_prs`.
- The choice helpers are in [`post_choice.dart`](../../../portal/lib/src/post_choice.dart).
- **Fresh short versions (#741 review).** The list comes from the history, which an edit doesn't
  update until the draft is posted, so the page keeps the short versions each detail read found
  and the Approve dialog and the list row use those: a one line just written can be posted.
  The one-line editor caps at 280 Unicode scalar values (the agent's unit), not graphemes.
- **Approve re-reads the draft** before its dialog opens, so the offered versions are current
  even when another operator edited them, and the dialog shows the chosen version's text
  (`fleet.approve.preview`). Save is disabled on a truncated read from every tab, since the body
  is sent with every save.

