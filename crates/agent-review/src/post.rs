//! What Approve posts (review-graph 2b): the full review, the condensed bullets, the one
//! line, or the bullets with the full review collapsed under them. Pure, so every choice
//! and fallback is table-tested; the approver reads the draft and calls [`post_body`].
//!
//! The full review is model output. When it is wrapped in `<details>`, a `</details` or an
//! unclosed `<!--` in it could close or swallow the wrapper, so both are escaped first, an
//! unclosed code fence is closed, and the escaped text is cut to the forge's comment limit
//! so the wrapper always closes.

use agent_core::{PostVersion, CONDENSED_LIST_MARKER};

/// GitHub's limit on a review comment, in characters.
pub const FORGE_COMMENT_MAX_CHARS: usize = 65_536;

const DETAILS_OPEN: &str = "<details><summary>Full review</summary>\n\n";
const DETAILS_CLOSE: &str = "\n\n</details>\n";
const TRUNCATED: &str = "\n\n… truncated; the full review is in the draft.";

/// The text to post, the version it is, and why it differs from the one asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostBody {
    pub text: String,
    /// The version actually posted.
    pub posted: PostVersion,
    /// Set when the asked-for version was empty and another was posted instead:
    /// `condensed_empty` or `one_line_empty`.
    pub fallback: Option<&'static str>,
}

/// Compose the comment for `version` from a draft's three texts. A missing short version
/// falls back: one line → condensed → full; condensed or both → full.
pub fn post_body(version: PostVersion, full: &str, condensed: &str, one_line: &str) -> PostBody {
    let condensed = condensed.trim();
    // A list's presence marker is not a condensed review.
    let condensed = if condensed == CONDENSED_LIST_MARKER {
        ""
    } else {
        condensed
    };
    let one_line = one_line.trim();
    let body = |text: String, posted, fallback| PostBody {
        text,
        posted,
        fallback,
    };
    match version {
        PostVersion::Full => body(full.to_string(), PostVersion::Full, None),
        PostVersion::OneLine if !one_line.is_empty() => {
            body(escape_wrappers(one_line), PostVersion::OneLine, None)
        }
        PostVersion::OneLine if !condensed.is_empty() => body(
            escape_wrappers(condensed),
            PostVersion::Condensed,
            Some("one_line_empty"),
        ),
        PostVersion::OneLine => body(full.to_string(), PostVersion::Full, Some("one_line_empty")),
        // Must stay before the Condensed and Both arms: it is their fallback.
        _ if condensed.is_empty() => {
            body(full.to_string(), PostVersion::Full, Some("condensed_empty"))
        }
        PostVersion::Condensed => body(escape_wrappers(condensed), PostVersion::Condensed, None),
        PostVersion::Both => body(both(condensed, full), PostVersion::Both, None),
    }
}

/// The bullets, then the full review collapsed, within [`FORGE_COMMENT_MAX_CHARS`].
fn both(condensed: &str, full: &str) -> String {
    // The bullets get at most half the comment (clamped bullets are ~2 KB); the rest is the
    // full review's.
    let condensed = fit(&escape_wrappers(condensed), FORGE_COMMENT_MAX_CHARS / 2);
    let head = format!("{condensed}\n\n{DETAILS_OPEN}");
    let budget = FORGE_COMMENT_MAX_CHARS
        .saturating_sub(head.chars().count())
        .saturating_sub(DETAILS_CLOSE.chars().count());
    let inner = fit(&escape_wrappers(full.trim_end()), budget);
    format!("{head}{inner}{DETAILS_CLOSE}")
}

/// `text` cut to `budget` characters, preferring a line break, with a truncation line, and
/// any code fence it leaves open closed, so nothing after it is swallowed.
fn fit(text: &str, budget: usize) -> String {
    // Room for the truncation line and a closing fence (at most a few backticks/tildes).
    const FENCE_ROOM: usize = 16;
    let whole = close_fence(text);
    if whole.chars().count() <= budget {
        return whole;
    }
    let mut keep = budget.saturating_sub(TRUNCATED.chars().count() + FENCE_ROOM);
    loop {
        let cut = text.char_indices().nth(keep).map_or(text.len(), |(i, _)| i);
        let mut kept = &text[..cut];
        // Prefer a line break in the second half of what is kept.
        if let Some(nl) = kept.rfind('\n') {
            if nl >= cut / 2 {
                kept = &kept[..nl];
            }
        }
        let mut out = close_fence(kept);
        out.push_str(TRUNCATED);
        // A fence longer than the room left for it: cut that much more and retry.
        let over = out.chars().count().saturating_sub(budget);
        if over == 0 {
            return out;
        }
        // Not even the truncation line fits.
        if keep == 0 {
            return String::new();
        }
        keep = keep.saturating_sub(over);
    }
}

/// Append a closing fence when `text` ends inside a fenced code block (``` or ~~~, three or
/// more), so a wrapper's closing tag after it isn't read as code.
fn close_fence(text: &str) -> String {
    let mut open: Option<(u8, usize)> = None;
    for line in text.lines() {
        let t = line.trim_start_matches(' ');
        // CommonMark: a fence is indented at most 3 spaces.
        if line.len() - t.len() > 3 {
            continue;
        }
        let Some(&c) = t.as_bytes().first() else {
            continue;
        };
        if c != b'`' && c != b'~' {
            continue;
        }
        let run = t.bytes().take_while(|&b| b == c).count();
        if run < 3 {
            continue;
        }
        match open {
            None => open = Some((c, run)),
            // A closing fence: the same character, at least as long, nothing after it.
            Some((oc, orun)) if oc == c && run >= orun && t[run..].trim().is_empty() => open = None,
            Some(_) => {}
        }
    }
    let mut out = text.to_string();
    if let Some((c, run)) = open {
        out.push('\n');
        out.push_str(&(c as char).to_string().repeat(run));
    }
    out
}

/// Escape what could open or close the `<details>` wrapper: `<details` / `</details`
/// (any case) followed by whitespace, `/`, `>` or the end, and every `<!--`. Only the `<`
/// becomes `&lt;`. Applied inside code too: the safe direction for forges that sanitize
/// less than GitHub.
pub fn escape_wrappers(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (i, _) in s.match_indices('<') {
        let rest = &b[i + 1..];
        let rest = rest.strip_prefix(b"/").unwrap_or(rest);
        let details = rest.len() >= 7
            && rest[..7].eq_ignore_ascii_case(b"details")
            && rest
                .get(7)
                .is_none_or(|&c| c.is_ascii_whitespace() || c == b'/' || c == b'>');
        let comment = b[i + 1..].starts_with(b"!--");
        if details || comment {
            out.push_str(&s[last..i]);
            out.push_str("&lt;");
            last = i + 1;
        }
    }
    out.push_str(&s[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const FULL: &str = "# Review\n\nThe full review.";
    const BULLETS: &str = "- No blocking issues found.\n- Tests cover it\n";

    /// desc: which text each version posts, and each fallback.
    /// expect: (posted version, fallback, the text starts with).
    #[rstest]
    #[case::positive_full(
        PostVersion::Full,
        BULLETS,
        "LGTM.",
        PostVersion::Full,
        None,
        "# Review"
    )]
    #[case::positive_condensed(
        PostVersion::Condensed,
        BULLETS,
        "LGTM.",
        PostVersion::Condensed,
        None,
        "- No blocking"
    )]
    #[case::positive_one_line(
        PostVersion::OneLine,
        BULLETS,
        "LGTM.",
        PostVersion::OneLine,
        None,
        "LGTM."
    )]
    #[case::positive_both(
        PostVersion::Both,
        BULLETS,
        "LGTM.",
        PostVersion::Both,
        None,
        "- No blocking"
    )]
    #[case::negative_condensed_empty_posts_full(
        PostVersion::Condensed,
        "",
        "LGTM.",
        PostVersion::Full,
        Some("condensed_empty"),
        "# Review"
    )]
    #[case::corner_both_with_empty_condensed_posts_full(
        PostVersion::Both,
        " \n",
        "LGTM.",
        PostVersion::Full,
        Some("condensed_empty"),
        "# Review"
    )]
    #[case::negative_one_line_empty_posts_condensed(
        PostVersion::OneLine,
        BULLETS,
        "",
        PostVersion::Condensed,
        Some("one_line_empty"),
        "- No blocking"
    )]
    #[case::negative_one_line_and_condensed_empty_post_full(
        PostVersion::OneLine,
        "",
        " ",
        PostVersion::Full,
        Some("one_line_empty"),
        "# Review"
    )]
    #[case::adversarial_list_marker_is_not_condensed(
        PostVersion::Condensed,
        CONDENSED_LIST_MARKER,
        "",
        PostVersion::Full,
        Some("condensed_empty"),
        "# Review"
    )]
    #[case::corner_both_empty_full_keeps_an_empty_details(
        PostVersion::Both,
        BULLETS,
        "",
        PostVersion::Both,
        None,
        "- No blocking"
    )]
    #[case::adversarial_one_line_opens_details(
        PostVersion::OneLine,
        "",
        "ok <details>",
        PostVersion::OneLine,
        None,
        "ok &lt;details>"
    )]
    fn post_body_cases(
        #[case] version: PostVersion,
        #[case] condensed: &str,
        #[case] one_line: &str,
        #[case] posted: PostVersion,
        #[case] fallback: Option<&str>,
        #[case] starts: &str,
    ) {
        let got = post_body(version, FULL, condensed, one_line);
        assert_eq!((got.posted, got.fallback), (posted, fallback));
        assert!(got.text.starts_with(starts), "{:?}", got.text);
    }

    /// desc: a token the model put in its condense reply is redacted when the reply is
    /// clamped, so no version posts it; and the narrative is redacted before the model
    /// sees it.
    /// expect: no version's text contains the token.
    #[rstest]
    #[case::adversarial_github_pat("ghp_abcdefghijklmnopqrstuvwxyz0123")]
    #[case::adversarial_slack_token("xoxb-1234567890-abcdefghij")]
    #[case::adversarial_gitlab_token("glpat-abcdefghijklmnop1234")]
    fn adversarial_token_never_posted(#[case] token: &str) {
        use crate::condense::{clamp_condensed, condense_request, CondenseParams};
        let p = CondenseParams::default();
        let reply = serde_json::json!({
            "bullets": [format!("leaked {token} here"), format!("`{token}`")],
            "one_line": format!("token {token}"),
        });
        let c = clamp_condensed(&reply, p).expect("clamps");
        let full = crate::redact(&format!("# Review\n\nfull {token}"));
        for v in PostVersion::ALL {
            let got = post_body(v, &full, &c.markdown(), &c.one_line).text;
            assert!(!got.contains(token), "{v:?}: {got}");
        }
        let req = condense_request(&format!("the review quotes {token}"), p);
        let sent = format!("{:?}", req.messages);
        assert!(!sent.contains(token), "the model never sees it: {sent}");
        assert!(sent.contains("[REDACTED]"));
    }

    /// desc: `both` is the bullets, then the full review in one collapsed block.
    /// expect: the exact comment.
    #[test]
    fn positive_both_layout() {
        let got = post_body(PostVersion::Both, FULL, BULLETS, "").text;
        assert_eq!(
            got,
            "- No blocking issues found.\n- Tests cover it\n\n<details><summary>Full review</summary>\n\n\
             # Review\n\nThe full review.\n\n</details>\n"
        );
    }

    /// desc: the escape covers every spelling HTML5 reads as a details tag or a comment,
    /// and nothing else.
    /// expect: the escaped text.
    #[rstest]
    #[case::adversarial_close("a </details> b", "a &lt;/details> b")]
    #[case::adversarial_close_space("</details >", "&lt;/details >")]
    #[case::adversarial_close_upper("</DETAILS>", "&lt;/DETAILS>")]
    #[case::adversarial_close_slash("</details/>", "&lt;/details/>")]
    #[case::adversarial_close_space_slash("</details />", "&lt;/details />")]
    #[case::adversarial_close_attr(r#"</details foo="x">"#, r#"&lt;/details foo="x">"#)]
    #[case::adversarial_open("<details>", "&lt;details>")]
    #[case::adversarial_open_upper("<DETAILS open>", "&lt;DETAILS open>")]
    #[case::adversarial_open_self_closing("<details/>", "&lt;details/>")]
    #[case::adversarial_close_at_end("x </details", "x &lt;/details")]
    #[case::adversarial_comment("a <!-- b", "a &lt;!-- b")]
    #[case::adversarial_in_code_span("`</details>`", "`&lt;/details>`")]
    #[case::negative_other_tag("</detailsx> <summary> <b>", "</detailsx> <summary> <b>")]
    #[case::corner_bare_lt("a < b <", "a < b <")]
    #[case::corner_multibyte("é</details>ü", "é&lt;/details>ü")]
    fn escape_wrappers_cases(#[case] input: &str, #[case] want: &str) {
        assert_eq!(escape_wrappers(input), want);
    }

    /// desc: a body that would close the wrapper early, or swallow it, can't.
    /// expect: exactly one live `</details>` (the wrapper's), at the end.
    #[rstest]
    #[case::adversarial_body_closes_details_early(
        "x\n</details>\n<details><summary>gotcha</summary>"
    )]
    #[case::adversarial_body_unclosed_html_comment("x <!-- never closed")]
    #[case::adversarial_body_unclosed_fence("```rust\nfn main() {}")]
    #[case::adversarial_body_unclosed_tilde_fence("~~~~\ncode")]
    fn adversarial_body_cannot_break_the_wrapper(#[case] full: &str) {
        let got = post_body(PostVersion::Both, full, BULLETS, "").text;
        assert_eq!(got.matches("</details>").count(), 1, "{got}");
        assert!(got.ends_with("\n\n</details>\n"), "{got}");
        assert!(!got.contains("<!--"), "{got}");
        assert!(!got.contains("<details><summary>gotcha"), "{got}");
    }

    /// desc: `post_body` is public, so it holds the limit for any input, not just clamped
    /// bullets: huge bullets are cut too, and a tiny budget yields no truncation line.
    /// expect: the comment is within the limit and the wrapper closes once.
    #[rstest]
    #[case::adversarial_huge_condensed(70_000, 70_000)]
    #[case::boundary_condensed_at_the_limit(FORGE_COMMENT_MAX_CHARS, 10)]
    #[case::corner_both_huge(200_000, 200_000)]
    fn both_limit_holds_for_any_input(#[case] condensed_len: usize, #[case] full_len: usize) {
        let condensed = format!("- {}", "c".repeat(condensed_len));
        let full = "f".repeat(full_len);
        let got = post_body(PostVersion::Both, &full, &condensed, "").text;
        assert!(
            got.chars().count() <= FORGE_COMMENT_MAX_CHARS,
            "{}",
            got.chars().count()
        );
        assert!(got.ends_with("</details>\n"));
        assert_eq!(got.matches("</details>").count(), 1);
    }

    /// desc: `fit` with a budget below the truncation line. expect: empty, never over.
    #[rstest]
    #[case::boundary_zero(0)]
    #[case::boundary_below_marker(10)]
    fn fit_tiny_budget_is_empty(#[case] budget: usize) {
        assert_eq!(fit(&"x".repeat(1000), budget), "");
    }

    /// desc: an unclosed fence is closed with its own character and length.
    /// expect: the text after `close_fence`.
    #[rstest]
    #[case::positive_closed_untouched("```\na\n```", "```\na\n```")]
    #[case::negative_open_backticks("```\na", "```\na\n```")]
    #[case::negative_open_long("`````\na\n```", "`````\na\n```\n`````")]
    #[case::corner_tilde_not_closed_by_backticks("~~~\na\n```", "~~~\na\n```\n~~~")]
    #[case::corner_indented_four_is_not_a_fence("    ```\na", "    ```\na")]
    #[case::corner_inline_backticks_not_a_fence("a ``` b", "a ``` b")]
    fn close_fence_cases(#[case] input: &str, #[case] want: &str) {
        assert_eq!(close_fence(input), want);
    }

    /// desc: `both` fits the forge's comment limit; a long body is cut, says so, and the
    /// wrapper still closes. Escaping lengthens the body, so it is cut after escaping.
    /// expect: the comment's length is within the limit, and whether it was cut.
    #[rstest]
    #[case::boundary_both_under_limit(1_000, "a", false)]
    #[case::boundary_both_at_comment_limit(70_000, "a", true)]
    #[case::adversarial_escape_growth_over_limit(64_000 / 10, "</details>", true)]
    #[case::corner_multibyte_body(70_000, "é", true)]
    fn both_size_cases(#[case] reps: usize, #[case] unit: &str, #[case] cut: bool) {
        let full = format!("{}\n", unit.repeat(reps));
        let got = post_body(PostVersion::Both, &full, BULLETS, "").text;
        let n = got.chars().count();
        assert!(n <= FORGE_COMMENT_MAX_CHARS, "{n} chars");
        assert_eq!(got.contains("… truncated"), cut, "{n} chars");
        assert!(got.ends_with("</details>\n"));
        assert_eq!(got.matches("</details>").count(), 1);
    }
}
