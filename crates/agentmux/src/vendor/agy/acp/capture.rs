use agent_client_protocol::v1::schema::{self as wire, ContentBlock, SessionUpdate, StopReason};
use serde::{Deserialize, Serialize};

use super::questions::QuestionForm;
use crate::accounting::Scope;
use crate::delegate::SessionRef;
use crate::stream::{Fold, InputTaken, MALFORMED_LINE, TurnInput, complete_lines, report_spend};
use crate::transcript::{FailureKind, Message, Outcome, QuestionPrompt, Role, Turn, Usage};
use crate::vendor::agy::fold::{classify, with_remedy};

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
        /// The id a reply names it by, where the driver keeps it waiting for one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_id: Option<String>,
    },
    Steer {
        text: String,
        /// The `reply_id` of the question it answers, unless it is an ordinary steer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<String>,
    },
    Spent {
        usage: Usage,
    },
    Finished {
        response: Box<wire::PromptResponse>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_error: Option<String>,
        /// The error agy ended the prompt with as an ordinary message, where it did.
        ///
        /// The driver says so, since only it knows which of a steered turn's prompts agy spoke
        /// for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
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
    let mut questions = AskedForms::default();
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
            Event::Update { update } => {
                questions.close_ended(&mut turn, &update.update);
                match update.update {
                    SessionUpdate::AgentMessageChunk(chunk) => {
                        if let ContentBlock::Text(chunk) = chunk.content {
                            text.push_str(&chunk.text);
                        }
                    }
                    SessionUpdate::ToolCall(_) => {
                        turn.used_tools = true;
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
                }
            }
            Event::Question { question, reply_id } => {
                flush(&mut turn, &mut text);
                questions.open(&mut turn, *question, reply_id);
            }
            Event::Steer {
                text: steer,
                answers,
            } => {
                flush(&mut turn, &mut text);
                let replied = answers.is_some_and(|id| turn.record_reply(&id, |_| steer.clone()));
                if !replied {
                    turn.record_steer(steer);
                }
            }
            Event::Spent { usage: spent } => add_usage(&mut usage, &spent),
            Event::Finished {
                response,
                native_error,
                warning,
            } => {
                if let Some(spent) = response.usage.as_ref() {
                    add_usage(&mut usage, &prompt_usage(spent));
                }
                turn.outcome = outcome(
                    response.stop_reason,
                    usage.as_ref(),
                    &text,
                    native_error,
                    warning,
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

/// The questions the driver keeps waiting, by the tool call whose end closes them.
#[derive(Default)]
struct AskedForms(Vec<(wire::ToolCallId, String)>);

impl AskedForms {
    /// Show what agy asked: each question of a form a caller can answer, and otherwise only that
    /// agy asked, as the driver declined it.
    fn open(
        &mut self,
        turn: &mut Turn,
        question: wire::CreateElicitationRequest,
        reply_id: Option<String>,
    ) {
        if let Some((id, form)) = reply_id.zip(QuestionForm::from_request(&question)) {
            turn.record_questions(form.prompts(), None, Some(&id));
            self.0.push((form.tool_call, id));
            return;
        }
        let asked = QuestionPrompt {
            title: question.message,
            options: Vec::new(),
            multiple: false,
        };
        turn.record_declined_question(asked);
    }

    /// Close the questions of a tool call `update` says has ended, answered or not.
    fn close_ended(&mut self, turn: &mut Turn, update: &SessionUpdate) {
        let SessionUpdate::ToolCallUpdate(update) = update else {
            return;
        };
        if let Some(wire::ToolCallStatus::Completed | wire::ToolCallStatus::Failed) =
            update.fields.status
        {
            for (_, id) in self
                .0
                .extract_if(.., |(call, _)| *call == update.tool_call_id)
            {
                turn.close_question(&id);
            }
        }
    }
}

fn outcome(
    reason: StopReason,
    usage: Option<&Usage>,
    text: &str,
    native_error: Option<String>,
    warning: Option<String>,
    tool_failure: Option<String>,
) -> Outcome {
    if reason != StopReason::Cancelled
        && let Some(detail) = native_error
    {
        return failure(detail, None);
    }
    match reason {
        // Text alone does not carry the authority to schedule an automatic resume.
        StopReason::EndTurn | StopReason::Refusal if let Some(detail) = warning => {
            unclassified(with_remedy(detail))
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

fn flush(turn: &mut Turn, text: &mut String) {
    if !text.trim().is_empty() {
        turn.messages
            .push(Message::delegate(Role::Assistant, std::mem::take(text)));
    }
}
