//! Folds the capture of an ACP turn, which [`super::driver`] writes, into a [`Turn`].

use std::collections::HashMap;

use agent_client_protocol::v1::schema::{
    ContentBlock, PromptResponse, SessionNotification, SessionUpdate, StopReason, ToolCallId,
    ToolCallStatus,
};
use serde::{Deserialize, Serialize};

use super::model_selector;
use crate::delegate::SessionRef;
use crate::stream::{
    Fold, InputTaken, MALFORMED_LINE, TurnInput, classify_reported, complete_lines, report_spend,
};
use crate::transcript::{FailureKind, Message, Outcome, Role, Turn, Usage};

/// One line of the capture.
#[derive(Serialize, Deserialize)]
#[serde(tag = "acp", rename_all = "snake_case")]
pub(super) enum Event {
    /// The session is ready, and its prompt is about to be sent.
    Started {
        session: String,
        /// Whether the agent said that it can go on with the session later.
        continues: bool,
        /// The model the session is set to, as a consultation names it, where the agent says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The agent's own name and version, where it gives them: what wrote the capture, as
        /// `invocation.json` says of a CLI that is asked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    /// What the agent sent as it worked.
    Update { update: Box<SessionNotification> },
    /// The agent ended the turn.
    Finished { response: Box<PromptResponse> },
    /// The turn could not be set up, or the agent answered its prompt with an error.
    Failed {
        detail: String,
        /// The caller's choice the agent refused, and what it had offered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asked: Option<String>,
    },
}

/// Fold an ACP turn's capture into a turn.
#[must_use]
pub fn fold(index: u32, question: &str, events: &str) -> Fold {
    let mut turn = Turn::new(index, question);
    let mut session = None;
    let mut input = TurnInput::Pending;
    let mut text = String::new();
    let mut titles = HashMap::new();
    for line in complete_lines(events) {
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            turn.unrecognised.record(MALFORMED_LINE);
            continue;
        };
        match event {
            Event::Started {
                session: id,
                continues,
                model,
                ..
            } => {
                // One that cannot be gone on with is no session to a follow-up, which is then
                // refused before it is asked.
                session = SessionRef::parse(&id).ok().filter(|_| continues);
                if session.is_none() {
                    turn.messages.push(Message::synthetic(
                        "this agent cannot go on with a session later, so the consultation takes \
                         no follow-up",
                    ));
                }
                turn.resolved_model = model;
                input = TurnInput::QuestionOnly;
            }
            Event::Update { update } => {
                fold_update(&mut turn, &mut text, &mut titles, update.update);
            }
            Event::Finished { response } => {
                let usage = response.usage.as_ref().map(|usage| Usage {
                    input_tokens: Some(usage.input_tokens),
                    cached_input_tokens: usage.cached_read_tokens,
                    cache_write_input_tokens: usage.cached_write_tokens,
                    output_tokens: Some(usage.output_tokens),
                    reasoning_output_tokens: usage.thought_tokens,
                });
                turn.outcome = outcome(response.stop_reason, usage.as_ref());
                report_spend(&mut turn, usage.as_ref());
                break;
            }
            Event::Failed { detail, asked } => {
                turn.outcome = Outcome::Failed {
                    // Not read from the names in `asked`, which can hold the words of any failure.
                    kind: classify_reported(&detail),
                    detail: match asked {
                        Some(asked) => format!("{detail} ({asked})"),
                        None => detail,
                    },
                };
                break;
            }
        }
    }
    if turn.outcome.is_terminal() {
        flush(&mut turn, &mut text);
        input = TurnInput::Closed;
    }
    Fold {
        turn,
        session,
        input,
        last_result: None,
        taken: InputTaken::default(),
        unfinished: (!text.trim().is_empty()).then_some(text),
    }
}

/// Fold one update, given the reply so far in `text` and the title of each tool call, which an
/// agent may name only as the call begins.
fn fold_update(
    turn: &mut Turn,
    text: &mut String,
    titles: &mut HashMap<ToolCallId, String>,
    update: SessionUpdate,
) {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            if let ContentBlock::Text(chunk) = chunk.content {
                text.push_str(&chunk.text);
            }
        }
        SessionUpdate::ToolCall(call) => {
            flush(turn, text);
            titles.insert(call.tool_call_id.clone(), call.title);
            fold_tool_call(turn, text, titles, &call.tool_call_id, Some(call.status));
        }
        SessionUpdate::ToolCallUpdate(update) => {
            if let Some(title) = update.fields.title {
                titles.insert(update.tool_call_id.clone(), title);
            }
            fold_tool_call(
                turn,
                text,
                titles,
                &update.tool_call_id,
                update.fields.status,
            );
        }
        // An agent still finding its models as the session began announces the one it settles on.
        // One announced once it is answering may not be the one that answers.
        SessionUpdate::ConfigOptionUpdate(update) if text.is_empty() && !turn.used_tools => {
            if let Some(model) = &mut turn.resolved_model
                && let Some((agent, _)) = model.split_once('/')
                && let Some(selector) = model_selector(&update.config_options)
            {
                *model = format!("{agent}/{}", selector.current);
            }
        }
        _ => {}
    }
}

/// Note that the call `id` failed, when `status` says so.
fn fold_tool_call(
    turn: &mut Turn,
    text: &mut String,
    titles: &HashMap<ToolCallId, String>,
    id: &ToolCallId,
    status: Option<ToolCallStatus>,
) {
    turn.used_tools = true;
    if status == Some(ToolCallStatus::Failed) {
        flush(turn, text);
        let title = titles.get(id).map_or(id.0.as_ref(), String::as_str);
        turn.messages
            .push(Message::synthetic(format!("a tool call failed: {title}")));
    }
}

fn outcome(reason: StopReason, usage: Option<&Usage>) -> Outcome {
    match reason {
        StopReason::EndTurn => Outcome::Completed {
            usage: usage.copied().unwrap_or_default(),
            cost_usd: None,
        },
        StopReason::Cancelled => Outcome::Cancelled,
        StopReason::Refusal => Outcome::Failed {
            kind: FailureKind::Unclassified,
            detail: "the agent refused to continue".to_owned(),
        },
        reason => Outcome::Failed {
            kind: FailureKind::TurnLimit,
            detail: format!("the agent stopped with {reason:?}"),
        },
    }
}

/// Keep what the agent said so far as one message.
fn flush(turn: &mut Turn, text: &mut String) {
    if !text.trim().is_empty() {
        turn.messages
            .push(Message::delegate(Role::Assistant, std::mem::take(text)));
    }
}
