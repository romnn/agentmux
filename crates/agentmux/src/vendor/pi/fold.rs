//! Folds a pi turn's capture, as the [driver](super::driver) writes it, into a turn.
//!
//! Changes when pi changes the events `pi --mode rpc` writes.
//!
//! The capture is every event pi wrote during the turn, except its answers to the driver's
//! commands, and records of the driver's own: `session`, once pi has saved the session a
//! follow-up resumes, and those whose type begins with `agentmux.`.
//!
//! # What this parser knows that pi does not document
//!
//! - **`agent_settled` alone ends a turn.**
//!   `agent_end` comes once per attempt, and pi goes on after it to retry, compact, or take a
//!   steer.
//!   The outcome is the last assistant message's `stopReason`: `agent_settled` says only whether
//!   the turn was aborted.
//! - **A failed provider call does not fail the stream.**
//!   It is an assistant message with `stopReason: "error"` and an `errorMessage`, which pi retries
//!   on its own, saying so in `auto_retry_start`.
//! - **Not every user message after the question is a steer.**
//!   An extension can queue one of its own, which the driver does not follow with an
//!   `agentmux.steer`; it reads as an extension's injection, as does a `custom` message.
//! - **What pi spent is reported per model call**, in each assistant `message_end`, and also by a
//!   compaction and by a cache refresh, which the turn's spend counts too.

use serde::Deserialize;
use serde_json::Value;

use crate::delegate::SessionRef;
use crate::stream::{
    Fold, InputTaken, MALFORMED_LINE, TurnInput, classify_reported, complete_lines, report_spend,
};
use crate::transcript::{
    Activity, FailureKind, Message, Outcome, Retry, Role, Turn, UnrecognisedEvents, Usage,
};

use super::dialogs::{self, Dialog};

/// One line of the capture, by its `type`.
///
/// Every event pi 1.6.0 writes in RPC mode is named, the ones with nothing to fold included;
/// anything else reads as `Unknown` and is counted.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    /// The driver's: the session pi saved, by the id in its header.
    Session {
        id: String,
    },
    /// The driver's: a steer pi took into the turn.
    #[serde(rename = "agentmux.steer")]
    Steer {
        text: String,
    },
    /// The driver's: a dialog it holds for the caller's answer, as pi sent it.
    #[serde(rename = "agentmux.question")]
    Question {
        dialog: Dialog,
    },
    /// The driver's: the caller's answer to a held dialog, or its decline.
    #[serde(rename = "agentmux.answer")]
    Answer {
        id: String,
        #[serde(default)]
        value: Option<String>,
    },
    /// The driver's: a held dialog it declined, since nobody answered in time or the turn was
    /// cancelled.
    #[serde(rename = "agentmux.question.closed")]
    QuestionClosed {
        id: String,
    },
    /// The driver's: something the turn ran with that differs from what was asked.
    #[serde(rename = "agentmux.warning")]
    Warning {
        message: String,
    },
    /// The driver's: pi does not offer the model, which ended the turn before it began.
    #[serde(rename = "agentmux.model.unavailable")]
    ModelUnavailable {
        detail: String,
    },
    AgentStart {},
    AgentSettled {
        #[serde(default)]
        aborted: bool,
    },
    MessageStart {
        message: MessageRole,
    },
    MessageUpdate {
        #[serde(rename = "assistantMessageEvent")]
        update: MessageUpdate,
    },
    MessageEnd {
        message: Box<PiMessage>,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd {
        tool_name: String,
        #[serde(default)]
        result: Value,
        #[serde(default)]
        is_error: bool,
    },
    /// An extension asking the user something, which the driver answered declined, or telling them
    /// something, which needs no answer.
    ExtensionUiRequest(Dialog),
    #[serde(rename_all = "camelCase")]
    AutoRetryStart {
        attempt: u64,
        max_attempts: u64,
        #[serde(default)]
        error_message: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryEnd {
        success: bool,
        #[serde(default)]
        final_error: Option<String>,
    },
    /// The request that summarizes the conversation is retried apart from the turn's own.
    #[serde(rename_all = "camelCase")]
    SummarizationRetryScheduled {
        attempt: u64,
        max_attempts: u64,
        #[serde(default)]
        error_message: Option<String>,
    },
    SummarizationRetryFinished {},
    CompactionStart {},
    CompactionEnd {
        #[serde(default)]
        result: Option<Reported>,
    },
    EntryAppended {
        entry: Entry,
    },
    ToolExecutionStart {},
    /// The events with nothing to fold.
    #[serde(
        rename = "agent_end",
        alias = "turn_start",
        alias = "turn_end",
        alias = "tool_execution_update",
        alias = "queue_update",
        alias = "session_info_changed",
        alias = "thinking_level_changed",
        alias = "summarization_retry_attempt_start",
        alias = "extension_error"
    )]
    Narration {},
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct MessageRole {
    role: String,
}

/// One `message_update`, of which only the answer's text matters here.
#[derive(Debug, Deserialize)]
struct MessageUpdate {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<String>,
}

/// A message as pi completed it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiMessage {
    role: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    error_message: Option<String>,
    #[serde(default)]
    usage: Option<PiUsage>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

/// A session entry pi appended, which carries usage when it is a cache refresh.
#[derive(Debug, Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    usage: Option<PiUsage>,
}

/// Something pi reported with the usage it cost.
#[derive(Debug, Deserialize)]
struct Reported {
    #[serde(default)]
    usage: Option<PiUsage>,
}

/// pi's token figures, which count cache reads and writes beside `input`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiUsage {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
}

impl PiUsage {
    /// Add these figures to `total`, which is then known, keeping a figure unknown only while no
    /// report named it.
    fn add_to(&self, total: &mut Option<Usage>) {
        let total = total.get_or_insert_default();
        let add = |sum: &mut Option<u64>, figure: Option<u64>| {
            if let Some(figure) = figure {
                *sum = Some(sum.unwrap_or(0).saturating_add(figure));
            }
        };
        add(&mut total.input_tokens, self.input);
        add(&mut total.cached_input_tokens, self.cache_read);
        add(&mut total.cache_write_input_tokens, self.cache_write);
        add(&mut total.output_tokens, self.output);
        add(&mut total.reasoning_output_tokens, self.reasoning);
    }
}

/// The last assistant message, which decides how a settled turn ended.
struct LastAnswer {
    stop_reason: Option<String>,
    error_message: Option<String>,
}

/// Fold a pi turn's capture into a turn.
#[must_use]
pub fn fold(index: u32, question: &str, events: &str) -> Fold {
    let mut turn = Turn::new(index, question);
    let mut session = None;
    let mut input = TurnInput::Pending;
    // What pi reported spending, once it reported anything.
    let mut usage: Option<Usage> = None;
    let mut last_answer: Option<LastAnswer> = None;
    // The text of the assistant message under way, until pi completes it.
    let mut streaming: Option<String> = None;
    // How many user messages pi started, the question first, and whether the one under way is one
    // no steer claimed.
    let (mut user_messages, mut unclaimed) = (0_usize, false);

    for line in complete_lines(events) {
        let Some((value, event)) = parsed(line, &mut turn.unrecognised) else {
            continue;
        };
        track_activity(&event, &mut turn.activity);
        match event {
            Event::Session { id } => session = SessionRef::parse(&id).ok().or(session),
            Event::Steer { text } => {
                unclaimed = false;
                turn.record_steer(text);
            }
            Event::Warning { message } => turn.messages.push(Message::synthetic(message)),
            Event::AgentStart {} if input == TurnInput::Pending => input = TurnInput::Open,
            Event::MessageStart { message } => match message.role.as_str() {
                "assistant" => streaming = Some(String::new()),
                "user" => {
                    user_messages += 1;
                    unclaimed = user_messages > 1;
                }
                _ => {}
            },
            Event::MessageUpdate { update } => {
                if update.kind == "text_delta"
                    && let (Some(text), Some(delta)) = (streaming.as_mut(), update.delta)
                {
                    text.push_str(&delta);
                }
            }
            Event::MessageEnd { message }
                if message.role == "custom" || (message.role == "user" && unclaimed) =>
            {
                unclaimed = false;
                turn.messages.extend(injected(&message));
            }
            Event::MessageEnd { message } if message.role == "assistant" => {
                streaming = None;
                last_answer = Some(fold_answer(&mut turn, &mut usage, *message));
            }
            // A tool that was started may have taken effect, whether or not it is seen to end.
            Event::ToolExecutionStart {} => turn.used_tools = true,
            event @ (Event::ToolExecutionEnd { .. }
            | Event::AutoRetryStart { .. }
            | Event::AutoRetryEnd { .. }) => {
                turn.messages
                    .extend(note_of(&event).map(Message::synthetic));
            }
            Event::ExtensionUiRequest(dialog) => fold_declined(&mut turn, dialog),
            Event::Question { dialog } => fold_held(&mut turn, dialog),
            Event::Answer { id, value } => fold_reply(&mut turn, &id, value),
            Event::QuestionClosed { id } => fold_unanswered(&mut turn, &id),
            Event::CompactionEnd {
                result: Some(Reported { usage: Some(spent) }),
            } => spent.add_to(&mut usage),
            Event::EntryAppended {
                entry:
                    Entry {
                        kind,
                        usage: Some(spent),
                    },
            } if kind == "usage" => spent.add_to(&mut usage),
            Event::ModelUnavailable { detail } => {
                input = TurnInput::Closed;
                turn.outcome = Outcome::Failed {
                    kind: FailureKind::ModelUnavailable,
                    detail,
                };
                break;
            }
            Event::AgentSettled { aborted } => {
                input = TurnInput::Closed;
                turn.outcome =
                    outcome_of(aborted, last_answer.as_ref(), &usage.unwrap_or_default());
                // Nothing may follow a terminal event, so the rendered transcript only grows at
                // its end.
                break;
            }
            Event::AgentStart {}
            | Event::MessageEnd { .. }
            | Event::SummarizationRetryScheduled { .. }
            | Event::SummarizationRetryFinished {}
            | Event::CompactionStart {}
            | Event::CompactionEnd { .. }
            | Event::EntryAppended { .. }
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

/// Show a dialog the driver declined at once.
fn fold_declined(turn: &mut Turn, dialog: Dialog) {
    if !dialogs::waits(&dialog.method) {
        return;
    }
    let method = dialog.method.clone();
    turn.record_questions(vec![dialog.prompt()], None, None);
    turn.messages.push(Message::synthetic(format!(
        "a pi extension opened a `{method}` dialog. Pi dialogs are declined."
    )));
}

/// Show a dialog the driver held for the caller, which takes a reply until one of the two below.
fn fold_held(turn: &mut Turn, dialog: Dialog) {
    let id = dialog.id.clone();
    turn.record_questions(vec![dialog.question()], None, Some(&id));
}

/// Show the caller's answer to the held dialog `id`, or its decline, by the question's number,
/// since several can be open at once.
fn fold_reply(turn: &mut Turn, id: &str, value: Option<String>) {
    if let Some(number) = turn.close_question(id) {
        let answer = value.map_or_else(
            || "declined".to_owned(),
            |value| Value::from(vec![value]).to_string(),
        );
        turn.record_steer(format!("Answer to delegate question {number}: {answer}"));
    }
}

/// Show that nobody answered the held dialog `id`.
fn fold_unanswered(turn: &mut Turn, id: &str) {
    if let Some(number) = turn.close_question(id) {
        turn.messages.push(Message::synthetic(format!(
            "delegate question {number} was closed without an answer"
        )));
    }
}

/// What an extension added to the conversation, a user message no steer claimed or a custom one,
/// as an injection, unless it is empty.
fn injected(message: &PiMessage) -> Option<Message> {
    let text = text_of(&message.content);
    (!text.trim().is_empty()).then(|| Message::hook_context(text))
}

/// Follow what pi says it is busy with, each part of which it says is over too.
fn track_activity(event: &Event, activity: &mut Activity) {
    match event {
        Event::AutoRetryStart {
            attempt,
            max_attempts,
            error_message,
        }
        | Event::SummarizationRetryScheduled {
            attempt,
            max_attempts,
            error_message,
        } => {
            activity.retry = Some(Retry {
                attempt: Some(*attempt),
                max_attempts: Some(*max_attempts),
                // pi says how long it waits, and not since when.
                next_at: None,
                reason: reason(error_message.as_deref()),
            });
        }
        Event::AutoRetryEnd { .. } | Event::SummarizationRetryFinished {} => activity.retry = None,
        Event::CompactionStart {} => activity.compacting = true,
        Event::CompactionEnd { .. } => activity.compacting = false,
        _ => {}
    }
}

/// Why pi retries, or gave up, in its own words.
fn reason(said: Option<&str>) -> String {
    said.unwrap_or("no reason given").to_owned()
}

/// The note a failed tool call or one of pi's retries leaves in the turn, if
/// any.
fn note_of(event: &Event) -> Option<String> {
    match event {
        Event::ToolExecutionEnd {
            tool_name,
            result,
            is_error: true,
        } => Some(format!(
            "the delegate's `{tool_name}` call failed: {}",
            text_of(result.get("content").unwrap_or(&Value::Null))
        )),
        Event::AutoRetryStart {
            attempt,
            max_attempts,
            error_message,
        } => Some(format!(
            "delegate warning: pi retries, attempt {attempt} of {max_attempts}, after: {}",
            reason(error_message.as_deref())
        )),
        Event::AutoRetryEnd {
            success: false,
            final_error,
        } => Some(format!(
            "delegate warning: pi gave up retrying: {}",
            reason(final_error.as_deref())
        )),
        _ => None,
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

/// Keep what a completed assistant message said, the model that said it and what it spent, and
/// return how it ended.
fn fold_answer(turn: &mut Turn, usage: &mut Option<Usage>, message: PiMessage) -> LastAnswer {
    if let Some(reported) = &message.usage {
        reported.add_to(usage);
    }
    if turn.resolved_model.is_none()
        && let (Some(provider), Some(model)) = (&message.provider, &message.model)
    {
        turn.resolved_model = Some(format!("{provider}/{model}"));
    }
    let text = text_of(&message.content);
    if !text.trim().is_empty() {
        turn.messages.push(Message::delegate(Role::Assistant, text));
    }
    LastAnswer {
        stop_reason: message.stop_reason,
        error_message: message.error_message,
    }
}

/// The text blocks of a message's content, joined; a content that is a string is its own text.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// How a settled turn ended: its last answer's `stopReason` decides, unless pi aborted it.
fn outcome_of(aborted: bool, last_answer: Option<&LastAnswer>, usage: &Usage) -> Outcome {
    let failed = |detail: String| Outcome::Failed {
        kind: classify_reported(&detail),
        detail,
    };
    if aborted {
        return Outcome::Failed {
            kind: FailureKind::Unclassified,
            detail: "pi aborted the turn".to_owned(),
        };
    }
    let Some(LastAnswer {
        stop_reason,
        error_message,
    }) = last_answer
    else {
        return failed("pi settled the turn without an answer".to_owned());
    };
    match stop_reason.as_deref() {
        Some("stop") => Outcome::Completed {
            usage: *usage,
            cost_usd: None,
        },
        reason => failed(error_message.clone().unwrap_or_else(|| {
            format!(
                "pi stopped the answer with `{}`",
                reason.unwrap_or("no stop reason")
            )
        })),
    }
}
