//! Folds the agy CLI's `stream-json` event stream into a turn.
//!
//! Changes when the agy CLI changes its JSON.
//!
//! # What this parser knows that the CLI does not document
//!
//! - **A step's text arrives in chunks.**
//!   An `agent_response` step streams `text_delta` chunks while it is `ACTIVE`, and the `DONE`
//!   update carries the last one, so a step's text is the chunks joined, kept once the step is
//!   done.
//!   `result.response` repeats the same text, so it is read as the answer only when no step said
//!   anything, and nothing appears twice.
//!   A step the stream ended in the middle of is reported as [`Fold::unfinished`], which the turn
//!   keeps once it has ended.
//! - **A denial does not fail the run.**
//!   A call that needed approval nobody could give is listed in `result.denied_actions` of a
//!   `SUCCESS` result, and a call a deny rule refused is a `tool` step ending `ERROR`.
//!   Either way the run exits 0, so a turn that then gave no answer is failed here.
//! - **A step reports its own usage.**
//!   A step's `usage` is what that step spent, so the steps' latest figures, added up, are what
//!   the turn has spent so far, while `result.usage` is the conversation's running total.
//!   The steps are read only for a turn still running, which has no result yet.
//! - **An `error_message` step with no payload is routine.**
//!   agy writes them in healthy runs, so they mean nothing on their own.
//! - **Only an unknown model and an exhausted window are classified.**
//!   agy reports every failure as `result.error` prose, and only those two have been observed;
//!   anything else stays unclassified rather than guessed at, an overload included, which
//!   agentmux would act on by itself.
//! - **An exhausted window says when it reopens only in prose.**
//!   Its error ends `Resets in 1h40m53s.`, a duration from when agy wrote it, which
//!   [`resets_in`] reads.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::delegate::SessionRef;
use crate::stream::{Fold, InputTaken, MALFORMED_LINE, TurnInput, complete_lines};
use crate::transcript::{FailureKind, Message, Outcome, Role, SpendReport, Turn, Usage};

/// One line of the stream, by its `event`.
///
/// Every variant is one that has been observed with the exact flags [`crate::delegate`] builds;
/// anything else reads as `Unknown` and is counted.
#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Init {
        #[serde(default)]
        conversation_id: Option<String>,
        init: Init,
    },
    StepUpdate {
        step_update: StepUpdate,
    },
    Result {
        result: ResultEvent,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct Init {
    /// The model agy runs, which need not be the identifier that was asked for.
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StepUpdate {
    step_index: u64,
    state: StepState,
    step_type: StepType,
    #[serde(default)]
    text_delta: Option<String>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    tool_info: Option<ToolInfo>,
}

/// Where a step stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum StepState {
    Active,
    Done,
    /// The step failed: a tool call a deny rule refused, or one that broke.
    Error,
}

/// What a step is, by its `step_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StepType {
    UserInput,
    AgentResponse,
    Tool,
    SystemMessage,
    ErrorMessage,
    /// agy summarising the conversation's earlier steps on a long turn, so they leave the model's
    /// context, as the other vendors compact theirs.
    Checkpoint,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct ToolInfo {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    error: Option<ToolError>,
}

#[derive(Debug, Deserialize)]
struct ToolError {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResultEvent {
    /// The session this turn belonged to, empty when agy refused the run before opening one.
    #[serde(default)]
    conversation_id: Option<String>,
    /// `SUCCESS` for a run that finished; required, because a `result` without it is one whose
    /// shape changed, and reading that as a success would turn drift into a clean completion.
    status: String,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    usage: Option<AgyUsage>,
    #[serde(default)]
    denied_actions: Vec<DeniedAction>,
}

/// One call agy denied because it needed an approval nobody could give.
#[derive(Debug, Deserialize)]
struct DeniedAction {
    action: String,
    #[serde(default)]
    display_name: Option<String>,
}

/// agy's token figures, which count cache reads beside `input_tokens`, not inside it.
#[derive(Debug, Default, Deserialize)]
struct AgyUsage {
    #[serde(rename = "input_tokens")]
    input: Option<u64>,
    #[serde(rename = "output_tokens")]
    output: Option<u64>,
    #[serde(rename = "thinking_tokens")]
    thinking: Option<u64>,
    #[serde(rename = "cache_read_tokens")]
    cache_read: Option<u64>,
}

impl From<&AgyUsage> for Usage {
    fn from(usage: &AgyUsage) -> Self {
        Self {
            input_tokens: usage.input,
            cached_input_tokens: usage.cache_read,
            cache_write_input_tokens: None,
            output_tokens: usage.output,
            reasoning_output_tokens: usage.thinking,
        }
    }
}

/// The steps' usage added up, where a count no step reported stays unknown.
fn added_up<'a>(steps: impl Iterator<Item = &'a AgyUsage>) -> AgyUsage {
    let add = |sum: Option<u64>, step: Option<u64>| match (sum, step) {
        (None, None) => None,
        (sum, step) => Some(sum.unwrap_or(0).saturating_add(step.unwrap_or(0))),
    };
    steps.fold(AgyUsage::default(), |sum, step| AgyUsage {
        input: add(sum.input, step.input),
        output: add(sum.output, step.output),
        thinking: add(sum.thinking, step.thinking),
        cache_read: add(sum.cache_read, step.cache_read),
    })
}

/// What the drift count calls a line: its `event`, and a step's `step_type`.
fn drift_label(value: &Value) -> String {
    let Some(event) = value.get("event").and_then(Value::as_str) else {
        return MALFORMED_LINE.to_owned();
    };
    match value
        .pointer("/step_update/step_type")
        .and_then(Value::as_str)
    {
        Some(step_type) => format!("{event}.{step_type}"),
        None => event.to_owned(),
    }
}

/// What the drift count calls a line it cannot read: its `event`.
fn unparsable_drift_label(value: &Value) -> String {
    match value.get("event").and_then(Value::as_str) {
        Some(event) => format!("{event}.<unparsable>"),
        None => MALFORMED_LINE.to_owned(),
    }
}

/// Classify the error agy reported for a run that did not finish.
///
/// Only the failures that have been observed are classified: its rejection of an unknown model,
/// and an exhausted usage window, which agy reports as `Individual quota reached`.
pub(crate) fn classify(error: &str) -> FailureKind {
    if error.contains("invalid model selection") {
        FailureKind::ModelUnavailable
    } else if error.contains("Individual quota reached") {
        FailureKind::RateLimited
    } else {
        FailureKind::Unclassified
    }
}

/// How long after agy reported an exhausted window it reopens, from the `Resets in 1h40m53s.`
/// that ends its `Individual quota reached` error, or `None` when the error ends otherwise.
///
/// The hours and minutes are left out when they are zero, as observed; anything else is not read
/// as a duration, so a reworded error is never mistaken for one.
pub(crate) fn resets_in(error: &str) -> Option<Duration> {
    let (_, after) = error.rsplit_once("Resets in ")?;
    let after = after.trim_end();
    let mut rest = after.strip_suffix('.').unwrap_or(after);
    let mut seconds = 0_u64;
    for (unit, unit_seconds, required) in [('h', 3600, false), ('m', 60, false), ('s', 1, true)] {
        let digits_len = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        let (digits, after_digits) = rest.split_at_checked(digits_len)?;
        match after_digits.strip_prefix(unit) {
            Some(after_unit) if !digits.is_empty() => {
                let count = digits.parse::<u64>().ok()?;
                seconds = seconds.checked_add(count.checked_mul(unit_seconds)?)?;
                rest = after_unit;
            }
            _ if required => return None,
            _ => {}
        }
    }
    rest.is_empty().then_some(Duration::from_secs(seconds))
}

/// All that agy says of a turn it could not run because Google wants the account verified.
///
/// It keeps Google's reason and the link out of the error, and prints them on stderr.
pub(crate) const VERIFICATION_REQUIRED: &str = "Verification Required";

/// agy's error `detail` after what the user has to do about it, where that is known and trying
/// again does not help, or `detail` as it is for any other.
///
/// The remedy comes first, since a front end can cut a long error short.
pub(crate) fn with_remedy(detail: String) -> String {
    let error = detail.trim_start_matches(['⚠', ' ']);
    // Without a login it can read, agy says the first headless, and the second, the protocol's own
    // error, over ACP.
    let remedy = if error.contains("authentication failed or timed out")
        || error == "Authentication required"
    {
        // Without a terminal, agy cannot ask for a sign-in.
        // An isolated consultation runs on the login of the user's own home, copied into the home
        // agentmux keeps for it, so one sign-in there fixes both.
        "agy is not signed in: run `agy` once in a terminal to sign in; isolated consultations use \
         that login too"
    } else if error == VERIFICATION_REQUIRED {
        "Google wants this account verified: run `agy -p hi` with the same account and settings, \
         and open the `validation_url` if its `AGY_ERROR` line has one"
    } else if rejects_saved_thinking(error) {
        "every follow-up in this session fails the same way: use `continue_fresh` (`agentmux \
         continue-fresh`), which reads this transcript in a new one"
    } else {
        return detail;
    };
    format!("{remedy} — {detail}")
}

/// Whether the provider refused a thinking block of the saved conversation for its signature,
/// which agy sends again with every later prompt.
fn rejects_saved_thinking(error: &str) -> bool {
    error.contains("messages.")
        && (error.contains(".thinking.signature: Field required")
            || error.contains("Invalid `signature` in `thinking` block"))
}

/// The text of the `agent_response` step under way, collected until the step is done.
struct PendingText {
    step_index: u64,
    text: String,
}

/// Fold an agy `stream-json` stream into a turn.
#[must_use]
pub fn fold(index: u32, question: &str, events: &str) -> Fold {
    let mut turn = Turn::new(index, question);
    let mut session = None;
    let mut pending: Option<PendingText> = None;
    // What each failed tool call said, for a turn that then gave no answer.
    let mut failed_calls = Vec::new();
    // The latest usage each step reported, by its index.
    let mut step_usage = BTreeMap::new();

    for line in complete_lines(events) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            turn.unrecognised.record(MALFORMED_LINE);
            continue;
        };
        let Ok(event) = Event::deserialize(&value) else {
            turn.unrecognised.record(unparsable_drift_label(&value));
            continue;
        };
        match event {
            Event::Init {
                conversation_id,
                init,
            } => {
                if let Some(parsed) = conversation_id
                    .as_deref()
                    .and_then(|id| SessionRef::parse(id).ok())
                {
                    session = Some(parsed);
                }
                if turn.resolved_model.is_none() {
                    turn.resolved_model = init.model;
                }
            }
            Event::StepUpdate { step_update } => {
                // Read on its own, so a usage agy reshaped cannot cost the step its text.
                if let Some(usage) = value
                    .pointer("/step_update/usage")
                    .and_then(|usage| AgyUsage::deserialize(usage).ok())
                {
                    step_usage.insert(step_update.step_index, usage);
                }
                match step_update.step_type {
                    StepType::AgentResponse => {
                        collect_text(&mut pending, &mut turn, step_update);
                    }
                    StepType::Tool if step_update.state == StepState::Error => {
                        turn.used_tools = true;
                        let failure = describe_failed_call(&step_update);
                        turn.messages.push(Message::synthetic(failure.clone()));
                        failed_calls.push(failure);
                    }
                    // Tool activity and checkpoints are the delegate narrating its work: kept in the
                    // capture and, as for the other vendors, not rendered.
                    StepType::Tool => turn.used_tools = true,
                    StepType::UserInput
                    | StepType::SystemMessage
                    | StepType::ErrorMessage
                    | StepType::Checkpoint => {}
                    StepType::Unknown => turn.unrecognised.record(drift_label(&value)),
                }
            }
            Event::Result { result } => {
                flush(&mut pending, &mut turn);
                // A stream whose steps said nothing still has the answer here.
                if !turn.messages.iter().any(Message::is_report_content)
                    && let Some(response) = result
                        .response
                        .as_deref()
                        .filter(|response| !response.trim().is_empty())
                {
                    turn.messages
                        .push(Message::delegate(Role::Assistant, response));
                }
                if session.is_none()
                    && let Some(parsed) = result
                        .conversation_id
                        .as_deref()
                        .and_then(|id| SessionRef::parse(id).ok())
                {
                    session = Some(parsed);
                }
                turn.outcome = outcome_of(&result, &mut turn, &failed_calls);
                // Nothing may follow a terminal event, so the rendered transcript only grows at
                // its end.
                break;
            }
            Event::Unknown => turn.unrecognised.record(drift_label(&value)),
        }
    }

    if turn.spend_report.is_none() && !step_usage.is_empty() {
        turn.running_usage = Some(Usage::from(&added_up(step_usage.values())));
    }

    Fold {
        turn,
        session,
        input: TurnInput::Pending,
        last_result: None,
        taken: InputTaken::default(),
        unfinished: pending
            .map(|under_way| under_way.text)
            .filter(|text| !text.trim().is_empty()),
    }
}

/// Add one `agent_response` update's text to the step under way, and keep the step's text as a
/// message once it is done.
fn collect_text(pending: &mut Option<PendingText>, turn: &mut Turn, step: StepUpdate) {
    if pending
        .as_ref()
        .is_some_and(|under_way| under_way.step_index != step.step_index)
    {
        // A step that never said it was done still said what it said.
        flush(pending, turn);
    }
    let under_way = pending.get_or_insert_with(|| PendingText {
        step_index: step.step_index,
        text: String::new(),
    });
    if let Some(delta) = step.text_delta {
        under_way.text.push_str(&delta);
    }
    if step.state != StepState::Active {
        flush(pending, turn);
    }
}

/// Keep the text of the step under way, if it said anything.
fn flush(pending: &mut Option<PendingText>, turn: &mut Turn) {
    if let Some(PendingText { text, .. }) = pending.take()
        && !text.trim().is_empty()
    {
        turn.messages.push(Message::delegate(Role::Assistant, text));
    }
}

/// How a failed tool call reads in the transcript: the tool, and what agy said about it.
fn describe_failed_call(step: &StepUpdate) -> String {
    let info = step.tool_info.as_ref();
    let tool = info
        .and_then(|info| info.name.as_deref())
        .or(step.tool_name.as_deref())
        .unwrap_or("tool");
    let message = info
        .and_then(|info| info.error.as_ref())
        .and_then(|error| error.message.as_deref())
        .unwrap_or("no reason given");
    format!("the delegate's `{tool}` call failed: {message}")
}

/// Decide a turn's outcome from its `result`, noting the calls agy denied and keeping what the
/// turn spent.
///
/// A run that finished with no answer after a denial or a failed tool call is failed: it exits 0
/// and reports success, and a caller told so would take the silence for an answer.
fn outcome_of(result: &ResultEvent, turn: &mut Turn, failed_calls: &[String]) -> Outcome {
    let usage = result.usage.as_ref().map(Usage::from).unwrap_or_default();
    turn.spend_report = Some(SpendReport {
        usage,
        cost_usd: None,
        cli_version: None,
    });

    let denied: Vec<String> = result
        .denied_actions
        .iter()
        .map(
            |DeniedAction {
                 action,
                 display_name,
             }| match display_name {
                Some(name) => format!("{name} (`{action}`)"),
                None => format!("`{action}`"),
            },
        )
        .collect();
    if !denied.is_empty() {
        turn.messages.push(Message::synthetic(format!(
            "agy denied calls that needed an approval nobody can give a consultation: {}",
            denied.join(", ")
        )));
    }

    if result.status != "SUCCESS" {
        let detail = result
            .error
            .as_deref()
            .filter(|error| !error.trim().is_empty())
            .map_or_else(|| format!("agy reported {}", result.status), str::to_owned);
        let kind = classify(&detail);
        return Outcome::Failed {
            kind,
            detail: with_remedy(detail),
        };
    }
    let answered = result
        .response
        .as_deref()
        .is_some_and(|response| !response.trim().is_empty());
    if !answered && !denied.is_empty() {
        return Outcome::Failed {
            kind: FailureKind::Unclassified,
            detail: format!(
                "the delegate gave no answer after agy denied {}",
                denied.join(", ")
            ),
        };
    }
    if !answered && !failed_calls.is_empty() {
        return Outcome::Failed {
            kind: FailureKind::Unclassified,
            detail: format!(
                "the delegate gave no answer after {}",
                failed_calls.join("; ")
            ),
        };
    }
    Outcome::Completed {
        usage,
        cost_usd: None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use googletest::prelude::*;

    use super::resets_in;

    /// The reopening agy names is read with or without its hours and minutes, and an error that
    /// ends any other way names none.
    #[gtest]
    fn the_reopening_is_read_from_the_end_of_the_error() {
        let quota = "Individual quota reached. Please upgrade your subscription to increase your \
                     limits.";
        let cases = [
            // As recorded in `fixtures/agy/quota-reached.jsonl`
            (format!("{quota} Resets in 1h40m53s."), Some(6_053)),
            (format!("{quota} Resets in 12m5s."), Some(725)),
            (format!("{quota} Resets in 7s"), Some(7)),
            // A duration that is not the observed shape is not guessed at
            (format!("{quota} Resets in 5m."), None),
            (format!("{quota} Resets in 1h40m53s and counting."), None),
            (format!("{quota} Resets in m5s."), None),
            (format!("{quota} Resets in 5s1h."), None),
            (format!("{quota} Resets in soon."), None),
            (quota.to_owned(), None),
        ];
        for (error, expected) in cases {
            expect_that!(
                resets_in(&error),
                eq(expected.map(Duration::from_secs)),
                "{error}"
            );
        }
    }
}
