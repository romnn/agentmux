use agent_client_protocol::v1::schema::{self as wire, ContentBlock, SessionUpdate, StopReason};
use serde::{Deserialize, Serialize};

use crate::accounting::Scope;
use crate::delegate::SessionRef;
use crate::stream::{Fold, InputTaken, MALFORMED_LINE, TurnInput, complete_lines, report_spend};
use crate::transcript::{FailureKind, Message, Outcome, QuestionPrompt, Role, Turn, Usage};
use crate::vendor::agy::fold::{VERIFICATION_REQUIRED, classify, with_remedy};

#[derive(Serialize, Deserialize)]
#[serde(tag = "agy_acp", rename_all = "snake_case")]
pub(super) enum Event {
    Started {
        session: String,
        model: String,
    },
    Update {
        update: Box<wire::SessionNotification>,
    },
    Question {
        question: Box<wire::CreateElicitationRequest>,
    },
    Steer {
        text: String,
    },
    Spent {
        usage: Usage,
    },
    Finished {
        response: Box<wire::PromptResponse>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_error: Option<String>,
    },
    Failed {
        detail: String,
        /// The name of the tool call still open when agentmux gave up on a silent turn.
        ///
        /// Apart from `detail`, whose text decides the kind of failure: a call can be named after
        /// a provider's error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open_call: Option<String>,
    },
}

pub(in crate::vendor::agy) fn fold(index: u32, question: &str, events: &str) -> Fold {
    let mut turn = Turn::new(index, question);
    let mut session = None;
    let mut input = TurnInput::Pending;
    let mut text = String::new();
    let mut usage = None;
    let mut tool_failure = None;
    // A warning agy gave before a steer was recorded, while nothing from agy has followed it.
    // The steer can be the prompt it answers: a warning alone does not show that prompt began.
    let mut warned = None;
    for line in complete_lines(events) {
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            turn.unrecognised.record(MALFORMED_LINE);
            continue;
        };
        match event {
            Event::Started { session: id, model } => {
                session = SessionRef::parse(&id).ok();
                turn.resolved_model = Some(model);
                input = TurnInput::Open;
                turn.token_scope = Some(Scope::Turn);
            }
            Event::Update { update } => match update.update {
                SessionUpdate::AgentMessageChunk(chunk) => {
                    if let ContentBlock::Text(chunk) = chunk.content {
                        text.push_str(&chunk.text);
                    }
                }
                SessionUpdate::ToolCall(_) => {
                    turn.used_tools = true;
                    warned = None;
                    flush(&mut turn, &mut text);
                }
                SessionUpdate::ToolCallUpdate(update)
                    if update.fields.status == Some(wire::ToolCallStatus::Failed) =>
                {
                    flush(&mut turn, &mut text);
                    turn.used_tools = true;
                    let title = update.fields.title.as_deref();
                    let title = title.unwrap_or(&update.tool_call_id.0);
                    let failure = format!("agy reported a failed tool call: {title}");
                    turn.messages.push(Message::synthetic(failure.clone()));
                    tool_failure = Some(failure);
                }
                _ => {}
            },
            Event::Question { question } => {
                flush(&mut turn, &mut text);
                turn.record_questions(
                    vec![QuestionPrompt {
                        title: question.message,
                        options: Vec::new(),
                        multiple: false,
                    }],
                    None,
                    None,
                );
            }
            Event::Steer { text: steer } => {
                warned = terminal_warning(&text).map(str::to_owned);
                flush(&mut turn, &mut text);
                turn.record_steer(steer);
            }
            Event::Spent { usage: spent } => add_usage(&mut usage, &spent),
            Event::Finished {
                response,
                native_error,
            } => {
                if let Some(spent) = response.usage.as_ref() {
                    add_usage(&mut usage, &prompt_usage(spent));
                }
                let warned = warned.filter(|_| text.trim().is_empty());
                turn.outcome = outcome(
                    response.stop_reason,
                    usage.as_ref(),
                    warned.as_deref().unwrap_or(&text),
                    native_error,
                    tool_failure.filter(|_| !turn.messages.iter().any(Message::is_report_content)),
                );
                break;
            }
            Event::Failed { detail, open_call } => {
                turn.outcome = failure(detail, open_call.as_deref());
                break;
            }
        }
    }
    if turn.outcome.is_terminal() {
        flush(&mut turn, &mut text);
        input = TurnInput::Closed;
    }
    report_spend(&mut turn, usage.as_ref());
    Fold {
        turn,
        session,
        input,
        last_result: None,
        taken: InputTaken::default(),
        unfinished: (!text.trim().is_empty()).then_some(text),
    }
}

fn outcome(
    reason: StopReason,
    usage: Option<&Usage>,
    text: &str,
    native_error: Option<String>,
    tool_failure: Option<String>,
) -> Outcome {
    if reason != StopReason::Cancelled
        && let Some(detail) = native_error
    {
        return failure(detail, None);
    }
    match reason {
        StopReason::EndTurn | StopReason::Refusal if let Some(detail) = terminal_warning(text) => {
            unclassified(with_remedy(detail.to_owned()))
        }
        StopReason::EndTurn
            if text.trim().is_empty()
                && let Some(detail) = tool_failure =>
        {
            unclassified(detail)
        }
        StopReason::EndTurn => Outcome::Completed {
            usage: usage.copied().unwrap_or_default(),
            cost_usd: None,
        },
        StopReason::Cancelled => Outcome::Cancelled,
        StopReason::Refusal => unclassified("agy refused to continue".into()),
        reason => Outcome::Failed {
            kind: FailureKind::TurnLimit,
            detail: format!("agy stopped with {reason:?}"),
        },
    }
}

pub(super) fn prompt_usage(usage: &wire::Usage) -> Usage {
    Usage {
        input_tokens: Some(usage.input_tokens),
        cached_input_tokens: usage.cached_read_tokens,
        cache_write_input_tokens: usage.cached_write_tokens,
        output_tokens: Some(usage.output_tokens),
        reasoning_output_tokens: usage.thought_tokens,
    }
}

fn add_usage(total: &mut Option<Usage>, spent: &Usage) {
    let sum = total.get_or_insert_with(Usage::default);
    let add = |amount: &mut Option<u64>, next: Option<u64>| {
        if let Some(next) = next {
            *amount = Some(amount.unwrap_or_default().saturating_add(next));
        }
    };
    add(&mut sum.input_tokens, spent.input_tokens);
    add(&mut sum.cached_input_tokens, spent.cached_input_tokens);
    add(
        &mut sum.cache_write_input_tokens,
        spent.cache_write_input_tokens,
    );
    add(&mut sum.output_tokens, spent.output_tokens);
    add(
        &mut sum.reasoning_output_tokens,
        spent.reasoning_output_tokens,
    );
}

fn unclassified(detail: String) -> Outcome {
    Outcome::Failed {
        kind: FailureKind::Unclassified,
        detail,
    }
}

fn failure(detail: String, open_call: Option<&str>) -> Outcome {
    let kind = if detail.contains("RESOURCE_EXHAUSTED (code 429)")
        || detail.contains("reason:QUOTA_EXHAUSTED")
        || (detail.contains("Error 429, Message:") && detail.contains("Status: RESOURCE_EXHAUSTED"))
    {
        FailureKind::RateLimited
    } else {
        classify(&detail)
    };
    let detail = match open_call {
        Some(call) => format!("{detail}, with its tool call `{call}` still open"),
        None => with_remedy(detail),
    };
    Outcome::Failed { kind, detail }
}

pub(super) fn terminal_warning(text: &str) -> Option<&str> {
    // Older AGY servers send terminal errors as warning text and answer with end_turn.
    // Text alone does not carry the authority to schedule an automatic resume.
    let line = text.trim().lines().next_back()?.trim();
    let warning = line.strip_prefix('⚠')?.trim_start();
    let known = [
        "Individual quota reached.",
        "RESOURCE_EXHAUSTED (code 429):",
        "agent executor error:",
        "UNAUTHENTICATED (code 401):",
        "NOT_FOUND (code 404):",
        "DEADLINE_EXCEEDED (code 504):",
        "There was a network issue connecting to the server, please try again.",
    ];
    let ended =
        warning == VERIFICATION_REQUIRED || known.iter().any(|prefix| warning.starts_with(prefix));
    ended.then_some(line)
}

fn flush(turn: &mut Turn, text: &mut String) {
    if !text.trim().is_empty() {
        turn.messages
            .push(Message::delegate(Role::Assistant, std::mem::take(text)));
    }
}
