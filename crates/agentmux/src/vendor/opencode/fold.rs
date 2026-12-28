//! Folds an opencode turn's capture, as the [driver](super::driver) writes it, into a turn.
//!
//! Changes when opencode changes the events `GET /api/event` sends.
//!
//! The capture is every event of the turn's session, as opencode sent it, and records of the
//! driver's own:
//!
//! - `session`, once opencode has opened the session a follow-up continues;
//! - `agentmux.question.taken`, once opencode took the question, which opens the turn to steers;
//! - `agentmux.steer`, for each steer opencode took;
//! - `agentmux.question.declined`, for each question the caller declined;
//! - `agentmux.turn.ended`, once the terminal event before it ended the turn.
//!
//! The driver alone knows which events are the question's, so the fold goes by its records: a
//! terminal event without `agentmux.turn.ended` after it ends nothing, which leaves an execution
//! the caller's cancellation interrupted to the store's record of the cancellation.
//!
//! # What this parser knows that opencode does not document
//!
//! - **One terminal event ends each busy period:** `session.execution.succeeded`, `failed` or
//!   `interrupted`, however many steps and steers it covered.
//! - **A failed provider call does not fail the turn** while opencode retries it, saying so in
//!   `session.retry.scheduled`.
//! - **What opencode spent is reported per step**, in `session.step.ended` or `failed`, and by a
//!   compaction; `session.usage.updated` is a running total and is not counted.

use std::collections::HashMap;

use chrono::DateTime;
use serde::Deserialize;
use serde_json::Value;

use crate::delegate::SessionRef;
use crate::stream::{
    Fold, InputTaken, MALFORMED_LINE, TurnInput, classify_reported, complete_lines, report_spend,
};
use crate::transcript::{
    Activity, FailureKind, Message, Outcome, Retry, Role, Turn, UnrecognisedEvents, Usage,
};

use super::questions::{fold_close, fold_declined, fold_open};

/// One line of the capture, by its `type`.
///
/// Every session event opencode 2.4.1 sends is named, the ones with nothing to fold included;
/// anything else reads as `Unknown` and is counted.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum Event {
    /// The driver's: the session opencode opened.
    #[serde(rename = "session")]
    Session { id: String },
    /// The driver's: opencode took the question.
    #[serde(rename = "agentmux.question.taken")]
    QuestionTaken {},
    /// The driver's: a steer opencode took into the turn.
    #[serde(rename = "agentmux.steer")]
    Steer { text: String },
    /// The driver's: the caller declined the question form `id`.
    #[serde(rename = "agentmux.question.declined")]
    QuestionDeclined { id: String },
    /// The driver's: the terminal event before it ended the turn.
    #[serde(rename = "agentmux.turn.ended")]
    TurnEnded {},
    /// The driver's: opencode does not offer the model or its variant, which ended the turn before
    /// it began.
    #[serde(rename = "agentmux.model.unavailable")]
    ModelUnavailable { detail: String },
    #[serde(rename = "session.execution.succeeded")]
    Succeeded {},
    #[serde(rename = "session.execution.failed")]
    Failed { data: Failure },
    #[serde(rename = "session.execution.interrupted")]
    Interrupted { data: Interruption },
    #[serde(rename = "session.step.started")]
    StepStarted { data: Step },
    #[serde(rename = "session.step.ended", alias = "session.step.failed")]
    StepEnded { data: Spending },
    #[serde(rename = "session.compaction.started")]
    CompactionStarted {},
    #[serde(
        rename = "session.compaction.ended",
        alias = "session.compaction.failed"
    )]
    CompactionEnded { data: Spending },
    #[serde(rename = "session.text.started")]
    TextStarted {},
    #[serde(rename = "session.text.delta")]
    TextDelta { data: Delta },
    #[serde(rename = "session.text.ended")]
    TextEnded { data: Text },
    #[serde(rename = "session.tool.input.started")]
    ToolStarted { data: ToolCall },
    #[serde(rename = "session.tool.failed")]
    ToolFailed { data: ToolFailure },
    #[serde(rename = "session.retry.scheduled")]
    Retry { data: ScheduledRetry },
    #[serde(rename = "form.created")]
    FormCreated {},
    #[serde(rename = "form.replied", alias = "form.cancelled")]
    FormClosed {},
    /// The events with nothing to fold.
    #[serde(
        rename = "session.created",
        alias = "session.execution.started",
        alias = "session.agent.selected",
        alias = "session.model.selected",
        alias = "session.moved",
        alias = "session.renamed",
        alias = "session.metadata.updated",
        alias = "session.permissions",
        alias = "session.viewed",
        alias = "session.archived",
        alias = "session.unarchived",
        alias = "session.message.content.updated",
        alias = "session.usage.recorded",
        alias = "session.usage.updated",
        alias = "session.deleted",
        alias = "session.forked",
        alias = "session.inbox.delivered",
        alias = "session.inbox.enqueued",
        alias = "session.inbox.cancelled",
        alias = "session.inbox.delivery.changed",
        alias = "session.instructions.updated",
        alias = "session.synthetic",
        alias = "session.skill.activated",
        alias = "session.shell.started",
        alias = "session.shell.ended",
        alias = "session.step.first-token",
        alias = "session.step.streamed",
        alias = "session.reasoning.started",
        alias = "session.reasoning.delta",
        alias = "session.reasoning.ended",
        alias = "session.tool.input.delta",
        alias = "session.tool.input.ended",
        alias = "session.tool.called",
        alias = "session.tool.progress",
        alias = "session.tool.success",
        alias = "session.compaction.delta",
        alias = "session.revert.staged",
        alias = "session.revert.cleared",
        alias = "session.revert.committed",
        alias = "permission.asked",
        alias = "permission.replied"
    )]
    Narration {},
    #[serde(other)]
    Unknown,
}

/// What opencode says about a failure.
#[derive(Debug, Deserialize)]
struct Problem {
    message: String,
}

#[derive(Debug, Deserialize)]
struct Failure {
    error: Problem,
}

#[derive(Debug, Deserialize)]
struct Interruption {
    reason: String,
}

#[derive(Debug, Deserialize)]
struct Step {
    model: StepModel,
}

#[derive(Debug, Deserialize)]
struct StepModel {
    #[serde(rename = "providerID")]
    provider_id: String,
    id: String,
}

#[derive(Debug, Deserialize)]
struct Spending {
    #[serde(default)]
    tokens: Option<Tokens>,
}

impl Spending {
    fn add_to(&self, usage: &mut Option<Usage>) {
        if let Some(tokens) = &self.tokens {
            tokens.add_to(usage);
        }
    }
}

/// opencode's token figures, which count cache reads and writes beside `input`.
#[derive(Debug, Deserialize)]
struct Tokens {
    input: u64,
    output: u64,
    reasoning: u64,
    cache: CacheTokens,
}

#[derive(Debug, Deserialize)]
struct CacheTokens {
    read: u64,
    write: u64,
}

impl Tokens {
    /// Add these figures to `total`, which is then known.
    fn add_to(&self, total: &mut Option<Usage>) {
        let total = total.get_or_insert_default();
        let add = |sum: &mut Option<u64>, figure: u64| {
            *sum = Some(sum.unwrap_or(0).saturating_add(figure));
        };
        add(&mut total.input_tokens, self.input);
        add(&mut total.cached_input_tokens, self.cache.read);
        add(&mut total.cache_write_input_tokens, self.cache.write);
        add(&mut total.output_tokens, self.output);
        add(&mut total.reasoning_output_tokens, self.reasoning);
    }
}

#[derive(Debug, Deserialize)]
struct Delta {
    delta: String,
}

#[derive(Debug, Deserialize)]
struct Text {
    text: String,
}

#[derive(Debug, Deserialize)]
struct ToolCall {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct ToolFailure {
    id: String,
    error: Problem,
}

#[derive(Debug, Deserialize)]
struct ScheduledRetry {
    attempt: u64,
    /// When opencode makes the request again, in milliseconds since the epoch.
    at: Option<i64>,
    error: Problem,
}

/// Fold an opencode turn's capture into a turn.
#[must_use]
pub fn fold(index: u32, question: &str, events: &str) -> Fold {
    let mut turn = Turn::new(index, question);
    let mut session = None;
    let mut input = TurnInput::Pending;
    // What opencode reported spending, once it reported anything.
    let mut usage: Option<Usage> = None;
    // The text under way, until opencode completes it.
    let mut streaming: Option<String> = None;
    // Each tool call's tool, by the call's id, for a failure that names only the call.
    let mut tools: HashMap<String, String> = HashMap::new();
    // How the latest busy period ended, which ends the turn once the driver says it was the turn's.
    let mut ending: Option<Outcome> = None;

    for line in complete_lines(events) {
        let Some((value, event)) = parsed(line, &mut turn.unrecognised) else {
            continue;
        };
        if let Some(outcome) = outcome_of(&event, &value, &usage.unwrap_or_default()) {
            ending = Some(outcome);
            continue;
        }
        match event {
            Event::Session { id } => session = SessionRef::parse(&id).ok().or(session),
            Event::QuestionTaken {} => {
                if input == TurnInput::Pending {
                    input = TurnInput::Open;
                }
            }
            Event::Steer { text } => turn.record_steer(text),
            Event::QuestionDeclined { id } => fold_declined(&mut turn, &id),
            Event::TurnEnded {} => {
                input = TurnInput::Closed;
                if let Some(outcome) = ending.take() {
                    turn.outcome = outcome;
                }
                // Nothing may follow the end, so the rendered transcript only grows at its end.
                break;
            }
            Event::ModelUnavailable { detail } => {
                input = TurnInput::Closed;
                turn.outcome = Outcome::Failed {
                    kind: FailureKind::ModelUnavailable,
                    detail,
                };
                break;
            }
            Event::StepStarted { data } => {
                // The request got through, as opencode's own client reads it.
                turn.activity.retry = None;
                turn.resolved_model
                    .get_or_insert_with(|| format!("{}/{}", data.model.provider_id, data.model.id));
            }
            Event::StepEnded { data } => data.add_to(&mut usage),
            Event::TextStarted {} => streaming = Some(String::new()),
            Event::TextDelta { data } => {
                if let Some(text) = streaming.as_mut() {
                    text.push_str(&data.delta);
                }
            }
            Event::TextEnded { data } => {
                streaming = None;
                if !data.text.trim().is_empty() {
                    turn.messages
                        .push(Message::delegate(Role::Assistant, data.text));
                }
            }
            Event::ToolStarted { data } => {
                turn.used_tools = true;
                tools.insert(data.id, data.name);
            }
            Event::ToolFailed { data } => {
                let tool = tools.get(&data.id).map_or("tool", String::as_str);
                turn.messages.push(Message::synthetic(format!(
                    "the delegate's `{tool}` call failed: {}",
                    data.error.message
                )));
            }
            Event::Retry { data } => fold_retry(&mut turn, data),
            Event::CompactionStarted {} => turn.activity.compacting = true,
            Event::CompactionEnded { data } => {
                turn.activity = Activity::default();
                data.add_to(&mut usage);
            }
            Event::FormCreated {} => fold_open(&mut turn, &value),
            Event::FormClosed {} => fold_close(&mut turn, &value),
            Event::Succeeded {}
            | Event::Failed { .. }
            | Event::Interrupted { .. }
            | Event::Narration {} => {}
            Event::Unknown => turn.unrecognised.record(drift_label(&value, "")),
        }
    }

    report_spend(&mut turn, usage.as_ref());
    Fold {
        turn,
        session,
        input,
        last_result: None,
        taken: InputTaken::default(),
        unfinished: streaming.filter(|text| !text.trim().is_empty()),
    }
}

/// Note a scheduled retry in the transcript, and that the turn is busy with it.
fn fold_retry(turn: &mut Turn, scheduled: ScheduledRetry) {
    let ScheduledRetry { attempt, at, error } = scheduled;
    turn.messages.push(Message::synthetic(format!(
        "delegate warning: opencode retries, attempt {attempt}, after: {}",
        error.message
    )));
    turn.activity.retry = Some(Retry {
        attempt: Some(attempt),
        max_attempts: None,
        next_at: at.and_then(DateTime::from_timestamp_millis),
        reason: error.message,
    });
}

/// How a turn ended, when `event` is its terminal event: `usage` is what it spent.
fn outcome_of(event: &Event, line: &Value, usage: &Usage) -> Option<Outcome> {
    Some(match event {
        Event::Succeeded {} => Outcome::Completed {
            usage: *usage,
            cost_usd: None,
        },
        Event::Failed { data } => Outcome::Failed {
            kind: failure_kind(&data.error.message, line),
            detail: data.error.message.clone(),
        },
        Event::Interrupted { data } => Outcome::Failed {
            kind: FailureKind::Unclassified,
            detail: format!("opencode interrupted the turn: {}", data.reason),
        },
        _ => return None,
    })
}

/// Classify a terminal error, where opencode may keep the provider's code in the response body.
fn failure_kind(message: &str, line: &Value) -> FailureKind {
    let kind = classify_reported(message);
    if kind != FailureKind::Unclassified {
        return kind;
    }
    let body = line
        .pointer("/data/error/response/body")
        .and_then(Value::as_str)
        .and_then(|body| serde_json::from_str::<Value>(body).ok());
    if body.is_some_and(|body| {
        body.pointer("/error/type").and_then(Value::as_str) == Some("overloaded_error")
    }) {
        FailureKind::Overloaded
    } else {
        kind
    }
}

/// The event `line` carries, with the JSON it was read from; a line that is no event is recorded
/// in `unrecognised` instead.
fn parsed(line: &str, unrecognised: &mut UnrecognisedEvents) -> Option<(Value, Event)> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        unrecognised.record(MALFORMED_LINE);
        return None;
    };
    let Ok(event) = Event::deserialize(&value) else {
        unrecognised.record(drift_label(&value, "<unparsable>"));
        return None;
    };
    Some((value, event))
}

/// What the drift count calls a line: its `type`, with `suffix`.
fn drift_label(value: &Value, suffix: &str) -> String {
    match value.get("type").and_then(Value::as_str) {
        Some(kind) if suffix.is_empty() => kind.to_owned(),
        Some(kind) => format!("{kind}.{suffix}"),
        None => MALFORMED_LINE.to_owned(),
    }
}
