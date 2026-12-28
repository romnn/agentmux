//! Folds a delegate's raw event stream into a [`Turn`].
//!
//! Every capture is parsed by its vendor's fold, `vendor::<vendor>::fold`, and only there; this
//! module chooses the fold and defines what every fold returns.
//! What a fold returns is vendor-neutral, so nothing downstream can be called with the wrong
//! vendor's shape.
//! The Codex capture model, [`codex::fold::CaptureEvent`], is also what the app-server driver
//! writes, and it keeps whatever the server said that could not be decoded verbatim, as evidence.
//!
//! # Why every fold counts what it does not recognise
//!
//! agentmux wraps CLIs owned by other people, whose JSON event shapes are versioned by nobody's
//! promise.
//! A parser that silently skips what it does not recognise will one day silently skip the report —
//! the process still exits zero and still prints something plausible.
//! So unrecognised event types are **counted** into [`Turn::unrecognised`] and surfaced in `status`
//! and `result`, and a fixture test fails the build when a recorded stream contains a type the
//! parser does not name.
//! Drift becomes loud instead of lossy.

mod children;

use uuid::Uuid;

use crate::delegate::{SessionRef, Vendor};
use crate::transcript::{Outcome, SpendReport, Turn, Usage};
use crate::vendor::{acp, agy, claude, codex, opencode, pi};

pub(crate) use children::ChildAgents;

/// The result of folding one child process's event stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Fold {
    /// The turn as the stream describes it.
    pub turn: Turn,
    /// The delegate's own handle on the conversation, when the stream announced one.
    ///
    /// Without this a follow-up is impossible, so it is recovered on every fold rather than
    /// remembered from the launch.
    pub session: Option<SessionRef>,
    /// Whether the turn takes an instruction now, as its stream says.
    ///
    /// Over the app-server it opens at Codex's `turn.started`, which the driver writes once it
    /// follows the turn and can deliver a steer.
    /// A Claude turn reading stream-json input takes one from its `system`/`init` until its first
    /// `result`, and a pi turn from its first `agent_start` until `agent_settled`.
    pub input: TurnInput,
    /// What the last `result` of a Claude turn reading stream-json input reported, or `None` when
    /// there is none or Claude went on past it.
    ///
    /// No `result` ends such a turn, so its outcome stays running in [`Self::turn`], and the
    /// turn's exit record decides whether this one stands.
    pub last_result: Option<Outcome>,
    /// What the fold placed in the turn of the input Claude was sent.
    pub taken: InputTaken,
    /// The text of a reply the stream ended in the middle of, from the deltas the delegate streamed
    /// of it: any vendor's but a Codex turn run with `codex exec`, which reports a reply only
    /// whole.
    ///
    /// Not in [`Self::turn`], whose render must only grow at its end while more of the same reply
    /// may still arrive; the turn keeps it once it has ended without finishing it.
    pub unfinished: Option<String>,
}

/// What a Claude turn took of the input it was sent, as its stream shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputTaken {
    /// The ids of the steers, where Claude's replay of each said it took it.
    pub steers: Vec<Uuid>,
    /// The questions it stopped waiting on, where it reported how its question tool ended.
    pub questions: Vec<ResolvedQuestion>,
}

/// A question Claude stopped waiting on, answered or declined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedQuestion {
    /// The id of Claude's request, which a reply names.
    pub request_id: String,
    /// Whether the question tool failed, as it does when the question is declined or the answer
    /// is one Claude cannot use.
    pub failed: bool,
}

/// Whether a turn takes an instruction now, as its stream says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnInput {
    /// Not yet: Codex's turn has not started, or Claude has not announced its session.
    ///
    /// Also what the stream of a turn that read its question once says throughout.
    #[default]
    Pending,
    /// The delegate takes an instruction.
    Open,
    /// The delegate has its question and takes nothing after it, as an ACP agent.
    QuestionOnly,
    /// No longer: Claude has reported its result, or pi has settled, and takes nothing more while
    /// it finishes.
    Closed,
}

/// The ids a Claude turn reading stream-json input was sent its question and its steers under.
///
/// Claude echoes each input message it takes with the id it was sent under, and these tell the
/// question's echo and the steers' apart from each other and from anything else.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamInput {
    /// The question's: the turn's launch id, or `None` when none was recorded.
    pub question: Option<Uuid>,
    /// The steers': the ids of the requests in the turn's mailbox.
    pub steers: Vec<Uuid>,
}

/// Counted under [`Turn::unrecognised`] when a line is not JSON at all.
///
/// A CLI that starts printing a human-readable warning onto its JSON channel would otherwise be
/// invisible.
pub const MALFORMED_LINE: &str = "<malformed-json-line>";

/// Fold a delegate's event stream into a turn.
///
/// `events` is the raw JSONL exactly as the child wrote it.
/// A trailing partial line — normal while the child is still running — is ignored rather than
/// counted as malformed.
#[must_use]
pub fn fold(vendor: Vendor, index: u32, question: &str, events: &str) -> Fold {
    match vendor {
        Vendor::Claude => claude::fold::fold(index, question, events),
        Vendor::Codex => codex::fold::fold(index, question, events),
        Vendor::Agy => agy::fold_turn(index, question, events),
        Vendor::Pi => pi::fold::fold(index, question, events),
        Vendor::Opencode => opencode::fold::fold(index, question, events),
        Vendor::Acp => acp::fold::fold(index, question, events),
    }
}

/// Report `usage`, what a turn's vendor reported spending step by step, as the turn's whole spend
/// once the turn has ended, and as its running figure, which may still grow, before that.
pub(crate) fn report_spend(turn: &mut Turn, usage: Option<&Usage>) {
    if turn.outcome.is_terminal() {
        turn.spend_report = usage.map(|usage| SpendReport {
            usage: *usage,
            cost_usd: None,
            cli_version: None,
        });
    } else {
        turn.running_usage = usage.copied();
    }
}

/// Iterate the complete lines of a JSONL buffer, skipping blanks and any trailing partial line.
///
/// While a child is running the last line is usually half-written.
/// Treating it as data would produce a spurious malformed-line count on every poll.
pub(crate) fn complete_lines(events: &str) -> impl Iterator<Item = &str> {
    let complete = match events.rfind('\n') {
        Some(last) => events.get(..=last).unwrap_or(events),
        None => "",
    };
    complete
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

/// Classify a vendor's error text into a [`crate::transcript::FailureKind`].
///
/// The CLIs report failures as prose.
/// The mapping is a best effort over phrases Claude and Codex have been observed to emit; anything
/// unfamiliar becomes `Unclassified` with the text kept verbatim, because guessing wrong is worse
/// than admitting ignorance.
/// Each phrase is a whole word or a specific pairing, because the text this sees is also the tail
/// of a CLI's stderr: `ECONNREFUSED` is not a refusal and a request id containing `429` is not a
/// rate limit, and a caller told either would go and fix the wrong thing.
/// It never reads an overload, which only the vendor's own stream may report: see
/// [`classify_reported`].
pub(crate) fn classify(detail: &str) -> crate::transcript::FailureKind {
    use crate::transcript::FailureKind;

    let text = detail.to_ascii_lowercase();
    let has = |needle: &str| text.contains(needle);
    let word = |needle: &str| has_word(&text, needle);

    if has("flagged") || has("cybersecurity risk") || word("refusal") || has("content policy") {
        FailureKind::ContentFlagged
    } else if has("rate limit")
        || has("rate_limit")
        || has("too many requests")
        || word("429")
        // Codex's own words for an exhausted usage window, `UsageLimitReachedError`.
        || has("hit your usage limit")
    {
        FailureKind::RateLimited
    } else if has("insufficient_quota")
        || has("quota exceeded")
        || has("credit balance")
        || has("billing")
        // Codex's own words, in `codex-rs/protocol/src/error.rs`, and its default for a gateway.
        || has("workspace is out of credits")
        || has("hit your spend cap")
        || has("reached its spend limit")
        || has("reached your spend limit")
    {
        FailureKind::BudgetExceeded
    } else if has("model")
        && (has("not found") || has("not supported") || has("does not exist") || has("unsupported"))
    {
        FailureKind::ModelUnavailable
    } else if has("max turns") || has("max_turns") || has("turn limit") {
        FailureKind::TurnLimit
    } else {
        FailureKind::Unclassified
    }
}

/// Classify the error a delegate reported in its own event stream, which alone may say that the
/// vendor's model is overloaded.
///
/// An overload is the one failure agentmux acts on by itself, resuming the consultation at a
/// cost, so it is read only from the vendor's own report, and only in the vendor's own phrasing:
/// Codex's "Selected model is at capacity", Claude's `overloaded_error`, the
/// `server_is_overloaded` error code, or a model said to be overloaded.
/// Stderr, which [`classify`] also reads, is full of other things that are overloaded.
/// Every other failure is classified as [`classify`] does, and wins over an overload it mentions.
pub(crate) fn classify_reported(detail: &str) -> crate::transcript::FailureKind {
    use crate::transcript::FailureKind;

    const OVERLOAD: &[&str] = &[
        "model is at capacity",
        "overloaded_error",
        "server_is_overloaded",
        "model is overloaded",
        "model is currently overloaded",
    ];
    match classify(detail) {
        FailureKind::Unclassified => {
            let text = detail.to_ascii_lowercase();
            if OVERLOAD.iter().any(|phrase| text.contains(phrase)) {
                FailureKind::Overloaded
            } else {
                FailureKind::Unclassified
            }
        }
        kind => kind,
    }
}

/// Whether `needle` occurs in `text` bounded by non-alphanumerics on both sides.
fn has_word(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(start, _)| {
        let before = text.get(..start).and_then(|s| s.chars().next_back());
        let after = text
            .get(start + needle.len()..)
            .and_then(|s| s.chars().next());
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{classify, classify_reported};
    use crate::transcript::FailureKind;

    /// A vendor that is out of capacity for the moment is told apart from every other failure,
    /// in each vendor's own words, and text that mentions capacity or an overload otherwise is
    /// not.
    #[gtest]
    fn an_overloaded_model_is_classified_narrowly() {
        let cases = [
            // Codex, verbatim, after a long turn
            (
                "Selected model is at capacity. Please try a different model.",
                FailureKind::Overloaded,
            ),
            // Claude's API error, as its CLI quotes it
            (
                r#"API Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                FailureKind::Overloaded,
            ),
            // OpenAI's error code
            (
                "stream error: server_is_overloaded",
                FailureKind::Overloaded,
            ),
            // A full disk is at capacity too, but no model is
            (
                "the codex CLI exited with status 1: write failed, volume at capacity",
                FailureKind::Unclassified,
            ),
            // An overload inside a longer identifier is not one
            (
                "the codex CLI exited with status 1: OverloadedMethodError in plugin",
                FailureKind::Unclassified,
            ),
            // Something else that is overloaded is not the vendor's model
            (
                "MCP server overloaded; fatal: permission denied",
                FailureKind::Unclassified,
            ),
            // A rate limit that mentions load is still a rate limit
            (
                "rate limit reached; the model is overloaded",
                FailureKind::RateLimited,
            ),
        ];
        for (detail, expected) in cases {
            expect_that!(classify_reported(detail), eq(expected), "{detail}");
        }
    }

    /// Codex's report of an exhausted usage window, which reopens by itself, is a rate limit, while
    /// an account that may spend no more is over budget.
    #[gtest]
    fn codexs_usage_limit_is_told_from_a_spent_account() {
        let cases = [
            // codex-rs 0.171.0, `UsageLimitReachedError`, with no plan known
            (
                "You’ve hit your usage limit. Try again at 3:04 PM.",
                FailureKind::RateLimited,
            ),
            // Its Plus wording
            (
                "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), \
                 visit https://chatgpt.com/settings/usage to purchase more credits or try again \
                 at 3:04 PM.",
                FailureKind::RateLimited,
            ),
            // A straight apostrophe reads the same
            ("You've hit your usage limit.", FailureKind::RateLimited),
            // `UsageLimitReachedError` for a workspace
            (
                "Your workspace is out of credits. Add credits to continue.",
                FailureKind::BudgetExceeded,
            ),
            (
                "You hit your spend cap set in your workspace. Increase your spend cap to continue.",
                FailureKind::BudgetExceeded,
            ),
            // codex-rs 0.172.0, `APISpendLimitExceeded`
            (
                "Your API key has reached its spend limit.",
                FailureKind::BudgetExceeded,
            ),
            // codex-rs 0.180.0, for a gateway that sends no message of its own
            (
                "You've reached your spend limit. Contact your administrator for more access.",
                FailureKind::BudgetExceeded,
            ),
        ];
        for (detail, expected) in cases {
            expect_that!(classify_reported(detail), eq(expected), "{detail}");
        }
    }

    /// Text that did not come from the vendor's own stream, such as a CLI's stderr explaining a
    /// missing terminal event, is never read as an overload, whatever it says.
    #[gtest]
    fn stderr_never_reads_as_an_overload() {
        for detail in [
            "the codex CLI exited with status 1: Selected model is at capacity.",
            r#"the claude CLI exited with status 1: {"type":"overloaded_error"}"#,
            "the codex CLI exited with status 1: MCP server overloaded; fatal: permission denied",
        ] {
            expect_that!(classify(detail), eq(FailureKind::Unclassified), "{detail}");
        }
    }
}
