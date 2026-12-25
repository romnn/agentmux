//! Folds the Codex CLI's `--json` event stream into a turn.
//!
//! Changes when the Codex CLI changes its JSON.
//!
//! # What this parser knows that the CLI does not document
//!
//! - **An `item.completed` whose `item.type` is `error` is not necessarily fatal.**
//!   A resume against a model that differs from the recorded one emits exactly that shape as a
//!   *warning*, and the turn then completes normally.
//!   Treating it as terminal would fail a consultation that in fact succeeded, so it becomes a
//!   note in the transcript and nothing more.
//! - **Neither is a top-level `error`.**
//!   codex-cli 0.159.3 writes one for every error its server reports, including one it is about
//!   to retry, after which the turn goes on and may complete.
//!   It becomes a note where it arrived; only `turn.failed` ends a turn badly.
//! - One failure arrives as up to three events — an `item.completed` error, a top-level `error`,
//!   and `turn.failed` — all carrying the same message.
//!   The first two are notes, and the terminal one ends the fold with the outcome.
//! - Unknown event and `item.type` values are counted, not skipped.
//!   If a future release renamed `agent_message`, a parser that filtered on the name alone would
//!   silently drop every report.
//!
//! The events are read as [`codex_app_server_protocol::exec`] types, codex's own mirrored and
//! checked against codex at the pinned release, so the names this parser knows are exactly the
//! ones codex writes.
//!
//! # The same stream from `codex app-server`
//!
//! A turn driven over `codex app-server` is written in this same shape by
//! [`crate::appserver`], which translates the server's notifications as they arrive, so one parser
//! serves both launch modes.
//! It writes the same [`CaptureEvent`] this parser reads, and adds what `codex exec` never writes:
//! an instruction the caller steered into the running turn, the questions the delegate asked the
//! caller, the account's usage windows as the server reported them, the deltas of a reply the
//! delegate is still writing, and drift it could not read.
//! A reply's deltas are what [`Fold::unfinished`] keeps of it until its item completes.

use chrono::{DateTime, Utc};
use codex_app_server_protocol::exec::{
    self, CollabAgentStatus, CollabTool, CollabToolCallItem, ThreadEvent, ThreadItemDetails,
};
use codex_app_server_protocol::rollout::RateLimitSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delegate::SessionRef;
use crate::stream::{
    ChildAgents, Fold, InputTaken, MALFORMED_LINE, TurnInput, classify_reported, complete_lines,
};
use crate::transcript::{
    Activity, Message, Outcome, QuestionPrompt, Role, SpendReport, Turn, Usage,
};

/// One line of a Codex capture: an event `codex exec --json` writes, or one agentmux adds.
///
/// agentmux's own are namespaced, so that no event codex writes can be read as one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CaptureEvent {
    /// An instruction the caller steered into the running turn, recorded where it joined the
    /// conversation.
    #[serde(rename = "agentmux.steer")]
    Steer {
        /// The instruction.
        text: String,
    },
    /// Questions the delegate asked the caller through `request_user_input_async`, which carries
    /// on without waiting for an answer.
    #[serde(rename = "agentmux.question")]
    Question(CapturedQuestions),
    /// The account's usage windows, as `codex app-server` reported them.
    ///
    /// The server reports them as the turn runs, and again as it refuses a turn that ran out of
    /// usage, which is how a Codex turn over the app-server knows when its window reopens.
    #[serde(rename = "agentmux.rate_limits")]
    RateLimits(RateLimitSnapshot),
    /// A piece of a reply the delegate is still writing, as `codex app-server` streamed it.
    ///
    /// The reply arrives whole in its item's `item.completed`; until then its deltas are all there
    /// is of it, should the turn end first.
    #[serde(rename = "agentmux.agent_message_delta")]
    AgentMessageDelta {
        /// The id of the reply's item.
        item_id: String,
        /// The text it adds.
        delta: String,
    },
    /// What codex is busy with from here on while it adds nothing to its answer, which `exec` says
    /// only in prose, if at all.
    #[serde(rename = "agentmux.activity")]
    Activity(Activity),
    /// Something `codex app-server` said that the generated types could not read, kept with
    /// what it said.
    #[serde(rename = "agentmux.undecoded")]
    Undecoded(UndecodedServerOutput),
    /// An event as `codex exec --json` writes it.
    #[serde(untagged)]
    Exec(Box<ThreadEvent>),
}

impl From<ThreadEvent> for CaptureEvent {
    fn from(event: ThreadEvent) -> Self {
        Self::Exec(Box::new(event))
    }
}

/// The questions one `request_user_input_async` call asked, as codex's `agentMessage` item carried
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedQuestions {
    /// The item's id, which codex sets to the id of the tool call that asked.
    pub id: String,
    /// When codex completed the item.
    pub asked_at: DateTime<Utc>,
    /// The questions, in the order the delegate asked them.
    pub questions: Vec<QuestionPrompt>,
}

/// What the server said that could not be read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UndecodedServerOutput {
    /// A message whose payload did not match the generated types, or whose method the pinned
    /// schema never had.
    Message {
        /// The method.
        method: String,
        /// Why it could not be read.
        reason: String,
        /// The payload, verbatim.
        payload: Value,
    },
    /// A line that was no JSON-RPC message at all.
    Line {
        /// Why it could not be read.
        reason: String,
        /// The line, verbatim.
        line: String,
    },
}

/// Enough of a line to name it in the drift count: its `type`, and its item's.
#[derive(Debug, Deserialize)]
struct EventTypeProbe {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    item: Option<ItemTypeProbe>,
}

#[derive(Debug, Deserialize)]
struct ItemTypeProbe {
    #[serde(rename = "type")]
    kind: String,
}

/// What the drift count calls a line it cannot read: its `type`.
fn unparsable_drift_label(line: &Value) -> String {
    match EventTypeProbe::deserialize(line) {
        Ok(EventTypeProbe { kind, .. }) => format!("{kind}.<unparsable>"),
        Err(_) => MALFORMED_LINE.to_owned(),
    }
}

/// What the drift count calls a line: its `type`, and its item's when it carries one.
fn drift_label(line: &Value) -> String {
    match EventTypeProbe::deserialize(line) {
        Ok(EventTypeProbe {
            kind,
            item: Some(item),
        }) => format!("{kind}.{}", item.kind),
        Ok(EventTypeProbe { kind, item: None }) => kind,
        Err(_) => MALFORMED_LINE.to_owned(),
    }
}

impl From<&exec::Usage> for Usage {
    fn from(usage: &exec::Usage) -> Self {
        let to_unsigned_token_count =
            |tokens: Option<i64>| tokens.and_then(|tokens| u64::try_from(tokens).ok());
        Self {
            input_tokens: to_unsigned_token_count(usage.input_tokens),
            cached_input_tokens: to_unsigned_token_count(usage.cached_input_tokens),
            cache_write_input_tokens: to_unsigned_token_count(usage.cache_write_input_tokens),
            output_tokens: to_unsigned_token_count(usage.output_tokens),
            reasoning_output_tokens: to_unsigned_token_count(usage.reasoning_output_tokens),
        }
    }
}

/// End `turn` as completed, with the usage `turn.completed` reported.
///
/// `turn.failed` carries no usage, so only a completed turn reports what it spent.
fn complete(turn: &mut Turn, completed: &exec::TurnCompletedEvent) {
    let usage = completed
        .usage
        .as_ref()
        .map(Usage::from)
        .unwrap_or_default();
    turn.outcome = Outcome::Completed {
        usage,
        cost_usd: None,
    };
    turn.spend_report = Some(SpendReport {
        usage,
        cost_usd: None,
        cli_version: None,
    });
}

/// The reply the delegate is still writing: the deltas of an item the capture has not completed.
#[derive(Debug)]
struct StreamingReply {
    item_id: String,
    text: String,
}

/// End the reply under way in `streaming` when `item_id`, the id of an item the capture
/// completed, is its item's.
fn complete_streaming(streaming: &mut Option<StreamingReply>, item_id: Option<&str>) {
    if streaming
        .as_ref()
        .is_some_and(|reply| Some(reply.item_id.as_str()) == item_id)
    {
        *streaming = None;
    }
}

/// Fold one of the events agentmux adds to a Codex capture into `turn`, and into `streaming` the
/// reply it streams or completes; `value` is its line.
fn record_own_event(
    turn: &mut Turn,
    streaming: &mut Option<StreamingReply>,
    event: CaptureEvent,
    value: &Value,
) {
    match event {
        CaptureEvent::Steer { text } => {
            turn.record_steer(text);
        }
        // A reply that asks questions completes as them.
        CaptureEvent::Question(asked) => {
            complete_streaming(streaming, Some(&asked.id));
            turn.record_questions(asked.questions, Some(asked.asked_at), None);
        }
        CaptureEvent::AgentMessageDelta { item_id, delta } => match streaming {
            Some(reply) if reply.item_id == item_id => reply.text.push_str(&delta),
            _ => {
                *streaming = Some(StreamingReply {
                    item_id,
                    text: delta,
                });
            }
        },
        CaptureEvent::Activity(activity) => turn.activity = activity,
        // The latest report decides on its own, so the turn never shows a window an earlier
        // report named in place of the one that refused it.
        CaptureEvent::RateLimits(snapshot) => {
            turn.usage_window = super::quota::usage_window(&snapshot);
        }
        // Drift the driver recorded, counted as such.
        CaptureEvent::Undecoded(_) => {
            turn.unrecognised.record(drift_label(value));
            turn.has_undecoded_app_server_messages = true;
        }
        // Not agentmux's own: `fold` reads it.
        CaptureEvent::Exec(_) => {}
    }
}

/// Whether an item is the delegate calling a tool.
fn is_tool_call(item: &ThreadItemDetails) -> bool {
    match item {
        ThreadItemDetails::CommandExecution(_)
        | ThreadItemDetails::FileChange(_)
        | ThreadItemDetails::McpToolCall(_)
        | ThreadItemDetails::CollabToolCall(_)
        | ThreadItemDetails::WebSearch(_) => true,
        ThreadItemDetails::AgentMessage(_)
        | ThreadItemDetails::Reasoning(_)
        | ThreadItemDetails::TodoList(_)
        | ThreadItemDetails::Error(_)
        | ThreadItemDetails::Unknown => false,
    }
}

/// Note the child agents a completed `call` started, and those it found at their end.
fn fold_child_agents(turn: &mut Turn, children: &mut ChildAgents, call: &CollabToolCallItem) {
    if call.tool == CollabTool::SpawnAgent {
        for child in &call.receiver_thread_ids {
            children.started(turn, child, call.prompt.as_deref().unwrap_or_default());
        }
    }
    for (child, state) in &call.agents_states {
        let how = match state.status {
            CollabAgentStatus::Completed => "completed",
            CollabAgentStatus::Errored => "failed",
            CollabAgentStatus::Interrupted => "was interrupted",
            // Codex shuts down a child its parent closes, which says nothing of its work.
            CollabAgentStatus::PendingInit
            | CollabAgentStatus::Running
            | CollabAgentStatus::Shutdown
            | CollabAgentStatus::NotFound
            | CollabAgentStatus::Unknown => continue,
        };
        children.ended(
            turn,
            child,
            how,
            state.message.as_deref().unwrap_or_default(),
        );
    }
}

/// Fold a Codex `--json` stream into a turn.
#[must_use]
pub fn fold(index: u32, question: &str, events: &str) -> Fold {
    let mut turn = Turn::new(index, question);
    let mut session = None;
    let mut input = TurnInput::Pending;
    let mut streaming: Option<StreamingReply> = None;
    let mut children = ChildAgents::default();

    for line in complete_lines(events) {
        // Read as a JSON value first, which settles a key codex writes twice; see
        // `exec::ThreadItem`.
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            turn.unrecognised.record(MALFORMED_LINE);
            continue;
        };
        let event = match CaptureEvent::deserialize(&value) {
            Ok(CaptureEvent::Exec(event)) => *event,
            Ok(own) => {
                record_own_event(&mut turn, &mut streaming, own, &value);
                continue;
            }
            // An event this parser names, in a shape it does not.
            Err(_) => {
                turn.unrecognised.record(unparsable_drift_label(&value));
                continue;
            }
        };

        // Whatever an item completes as, it is no longer under way.
        if let ThreadEvent::ItemCompleted(completed) = &event {
            complete_streaming(&mut streaming, completed.item.id.as_deref());
        }
        match event {
            ThreadEvent::ThreadStarted(started) => {
                if let Some(parsed) = started
                    .thread_id
                    .as_deref()
                    .and_then(|id| SessionRef::parse(id).ok())
                {
                    session = Some(parsed);
                }
            }
            ThreadEvent::TurnStarted(_) => input = TurnInput::Open,
            // A tool that was started may have taken effect, whether or not it is seen to end.
            ThreadEvent::ItemStarted(started) => {
                turn.used_tools |= is_tool_call(&started.item.details);
            }
            ThreadEvent::ItemUpdated(_) => {}
            ThreadEvent::ItemCompleted(completed) => match completed.item.details {
                ThreadItemDetails::AgentMessage(message) => match message.text {
                    Some(text) if !text.trim().is_empty() => {
                        turn.messages.push(Message::delegate(Role::Assistant, text));
                    }
                    // A reply with no `text` is not an empty reply; it means the payload field
                    // was renamed, and defaulting it away would drop the report.
                    None => turn.unrecognised.record(drift_label(&value) + ".text"),
                    Some(_) => {}
                },
                // Advisory, not terminal.
                // See the module docs.
                ThreadItemDetails::Error(warning) => {
                    if let Some(text) = warning.message.filter(|text| !text.trim().is_empty()) {
                        turn.messages
                            .push(Message::synthetic(format!("delegate warning: {text}")));
                    }
                }
                // Counted rather than skipped: if a release renamed `agent_message`, this count
                // would be all that stands between a silently empty report and a caller who
                // notices.
                ThreadItemDetails::Unknown => turn.unrecognised.record(drift_label(&value)),
                ThreadItemDetails::CollabToolCall(call) => {
                    turn.used_tools = true;
                    fold_child_agents(&mut turn, &mut children, &call);
                }
                // The delegate narrating its own work: kept in the capture and, like all
                // narration, not rendered.
                details => turn.used_tools |= is_tool_call(&details),
            },
            ThreadEvent::TurnCompleted(completed) => {
                if !turn.outcome.is_terminal() {
                    complete(&mut turn, &completed);
                }
                // A successful retry can leave deltas from an abandoned draft.
                streaming = None;
                // See the note in the Claude parser: a terminal event ends the fold so the
                // rendered transcript can only ever grow at its end.
                break;
            }
            // Advisory, not terminal.
            // See the module docs.
            ThreadEvent::Error(error) => {
                let message = error
                    .message
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| "delegate reported an error".to_owned());
                turn.messages
                    .push(Message::synthetic(format!("delegate error: {message}")));
            }
            ThreadEvent::TurnFailed(failed) => {
                let message = failed
                    .error
                    .and_then(|error| error.message)
                    .unwrap_or_else(|| "delegate reported an error".to_owned());
                turn.outcome = Outcome::Failed {
                    kind: classify_reported(&message),
                    detail: message,
                };
                break;
            }
            ThreadEvent::Unknown => turn.unrecognised.record(drift_label(&value)),
        }
    }

    Fold {
        turn,
        session,
        input,
        last_result: None,
        taken: InputTaken::default(),
        unfinished: streaming
            .map(|reply| reply.text)
            .filter(|text| !text.trim().is_empty()),
    }
}
