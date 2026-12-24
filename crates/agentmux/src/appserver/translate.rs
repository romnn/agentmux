//! Turns `codex app-server` notifications into the events `codex exec --json` writes.
//!
//! The capture a turn leaves is folded by [`crate::vendor::codex::fold`] whichever way the turn ran, so
//! this is the only place that knows the two shapes differ.
//! Notifications are decoded into the types generated from codex's own schema; the events written
//! are the `exec` stream's, which is agentmux's capture format.
//!
//! The reference is `codex exec` itself, which in codex-cli 0.159.3 is a client of this same
//! protocol: its JSON output (`EventProcessorWithJsonOutput` in `codex-rs/exec`) maps the same
//! notifications, and this module follows that mapping wherever a reader could tell the
//! difference.
//! What is translated, and into what:
//!
//! - `turn/started` becomes `turn.started`, once.
//! - `item/completed` becomes `item.completed` for exactly the item kinds `exec` reports:
//!   `agentMessage`, `reasoning` (its summary), `commandExecution`, `fileChange`, `mcpToolCall`,
//!   `collabAgentToolCall` and `webSearch`, under their `exec` names and with `exec`'s
//!   snake-case values.
//!   Every other kind is left out, as `exec` leaves it out; a `plan` item is remembered, because
//!   `exec` closes a turn whose only answer is a plan with that plan's text.
//! - `item/started` becomes `item.started` for a tool call, so a turn that dies while its first
//!   tool runs shows that it had begun.
//! - An `agentMessage` that carries `questions`, which is how `request_user_input_async` asks
//!   the caller something, becomes agentmux's own `agentmux.question` instead: `exec` writes it
//!   as a plain reply and drops the questions, and a caller cannot tell it was asked anything.
//! - `item/agentMessage/delta` becomes agentmux's own `agentmux.agent_message_delta`, which `exec`
//!   never writes: it is all there is of a reply the turn ended in the middle of.
//! - A `warning`, a `configWarning`, a `deprecationNotice` and a `model/rerouted` become an
//!   advisory `error` item, which the fold renders as a note.
//! - An `error` becomes `exec`'s top-level `error`, where it arrived, whether or not the server
//!   will retry, so a server that dies before the turn ends still leaves it in the transcript.
//!   The last one is also the failure of a failed turn that names none of its own, as in `exec`.
//! - What codex is busy with becomes agentmux's own `agentmux.activity`, written when it changes:
//!   a `contextCompaction` item from its start to its end, and an `error` the server retries
//!   after.
//!   The server never says that the request it made again got through, so the retry stands only
//!   until the next notification read for the turn, whatever that one says.
//! - `account/rateLimits/updated` becomes agentmux's own `agentmux.rate_limits`, the account's
//!   usage windows, which `exec` never reports: a turn refused for usage learns from it when its
//!   window reopens.
//! - `thread/tokenUsage/updated` is remembered, and its running total becomes the usage on
//!   `turn.completed`, as `exec` reports the total since its process started, and zero when there
//!   was none.
//! - `turn/completed` becomes `turn.completed` or `turn.failed`; an interrupted turn the caller
//!   cancelled becomes nothing, so the store's own record of the cancellation decides it.
//! - Any other notification the pinned schema names is left out, as `exec` leaves it out.
//!
//! A notification that does not decode, whose method the pinned schema never had, or that carries
//! a type, status or kind the pinned schema does not name, is written as
//! [`CaptureEvent::Undecoded`] with its payload, which the fold counts as drift: a codex whose
//! protocol moved away from the generated types is loud rather than lossy, the raw capture still
//! holds what it said, a reply is still kept, and a turn that ended is still ended.
//!
//! What is written is [`CaptureEvent`], the one model the fold reads too, and its `exec` events
//! are the [`exec`] mirror of codex's own types.

use chrono::{DateTime, Utc};
use codex_app_server_protocol::exec::{
    self, ThreadEvent as ExecEvent, ThreadItemDetails as ExecItemDetails,
};
use codex_app_server_protocol::methods::{self, AnyServerNotification};
use codex_app_server_protocol::{Method as _, RawParams, rollout, types as wire};
use serde::Deserialize as _;
use serde_json::Value;

use super::protocol::{ThreadId, TurnId};
use crate::transcript::{Activity, Retry};
use crate::vendor::codex::fold::{CaptureEvent, CapturedQuestions, UndecodedServerOutput};

/// How the turn ended, as far as the stream says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnEndStatus {
    /// The turn completed; a terminal event was written.
    Completed,
    /// The turn failed; a terminal event was written.
    Failed,
    /// The turn was interrupted because the caller cancelled it; nothing terminal was written.
    Interrupted,
}

/// What one notification became.
#[derive(Debug, Default, PartialEq)]
pub(super) struct TranslatedNotification {
    /// Events to append to the capture, in order.
    pub(super) events: Vec<CaptureEvent>,
    /// The client id of the user message that joined the turn, when the notification carried one
    /// sent with an id.
    pub(super) joined_message: Option<String>,
    /// Set when the notification closed the turn.
    pub(super) turn_end: Option<TurnEndStatus>,
}

/// The state one turn's translation carries between notifications.
#[derive(Debug, Default)]
pub(super) struct Translator {
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
    turn_start_announced: bool,
    usage: Option<wire::TokenUsageBreakdown>,
    last_reply: Option<String>,
    last_plan: Option<String>,
    last_error: Option<String>,
    /// What codex is busy with, as last written.
    activity: Activity,
    /// How many items agentmux has written of its own, which numbers the next one.
    synthetic_item_count: u32,
}

/// A message codex sent that the generated types could not read, with what it said.
pub(super) fn undecoded_message_event(method: &str, reason: &str, payload: &Value) -> CaptureEvent {
    CaptureEvent::Undecoded(UndecodedServerOutput::Message {
        method: method.to_owned(),
        reason: reason.to_owned(),
        payload: payload.clone(),
    })
}

/// What a line from the server that is no JSON-RPC message becomes, so the capture keeps it.
pub(super) fn malformed_line_event(line: &str, reason: &str) -> CaptureEvent {
    CaptureEvent::Undecoded(UndecodedServerOutput::Line {
        reason: reason.to_owned(),
        line: line.to_owned(),
    })
}

/// Whether `params` are about the item codex reports while it summarizes the conversation to make
/// room for it.
fn is_compaction(params: &Value) -> bool {
    params.pointer("/item/type").and_then(Value::as_str) == Some("contextCompaction")
}

/// The usage windows the server reported, in the shape a rollout records them, which is the one
/// the fold reads them in.
fn rate_limit_snapshot(snapshot: wire::RateLimitSnapshot) -> rollout::RateLimitSnapshot {
    let window = |window: wire::RateLimitWindow| rollout::RateLimitWindow {
        used_percent: f64::from(window.used_percent),
        window_minutes: window.window_duration_mins,
        resets_at: window.resets_at,
    };
    rollout::RateLimitSnapshot {
        limit_id: snapshot.limit_id,
        primary: snapshot.primary.map(window),
        secondary: snapshot.secondary.map(window),
    }
}

/// The terminal event for a turn the server ended badly.
fn turn_failed_event(message: String) -> CaptureEvent {
    CaptureEvent::from(ExecEvent::TurnFailed(exec::TurnFailedEvent {
        error: Some(exec::ThreadErrorEvent {
            message: Some(message),
        }),
    }))
}

/// The questions one `request_user_input_async` call asked, which codex carries as an
/// `agentMessage` item with `questions` and `exec` writes as a plain reply.
///
/// They are asked as of the server's own completion time, which a clock here would only read
/// later; a time the server reports out of range falls back to now.
fn questions_event(
    id: String,
    completed_at_ms: i64,
    questions: Vec<wire::AsyncUserInputQuestion>,
) -> CaptureEvent {
    CaptureEvent::Question(CapturedQuestions {
        id,
        asked_at: DateTime::from_timestamp_millis(completed_at_ms).unwrap_or_else(Utc::now),
        questions: questions
            .into_iter()
            .map(|question| crate::transcript::QuestionPrompt {
                title: question.title,
                options: question.options.unwrap_or_default(),
                multiple: false,
            })
            .collect(),
    })
}

/// One `exec` item, as `item.completed` carries it.
fn completed_item(id: Option<String>, details: ExecItemDetails) -> CaptureEvent {
    CaptureEvent::from(ExecEvent::ItemCompleted(exec::ItemCompletedEvent {
        item: exec::ThreadItem { id, details },
    }))
}

/// A summary and its details, as `exec` joins them.
fn with_details(summary: String, details: Option<String>) -> String {
    match details.filter(|details| !details.is_empty()) {
        Some(details) => format!("{summary} ({details})"),
        None => summary,
    }
}

/// A value the generated types read but the pinned schema does not name, which a newer codex may
/// send.
///
/// `exec`'s vocabulary has no word for it, so the message that carried it is written as drift with
/// its whole payload, as one that does not decode is.
#[derive(Debug)]
struct UnknownProtocolValue {
    /// What the value was meant to be, such as "item" or "command status".
    value_kind: &'static str,
    /// A string value as codex sent it; an object is not repeated, since the payload holds it.
    value: Option<String>,
}

impl UnknownProtocolValue {
    /// A string value, such as a status.
    fn value(value_kind: &'static str, value: String) -> Self {
        Self {
            value_kind,
            value: Some(value),
        }
    }

    /// An object, such as an item, whose tag the pinned schema does not name.
    fn object(value_kind: &'static str) -> Self {
        Self {
            value_kind,
            value: None,
        }
    }
}

impl std::fmt::Display for UnknownProtocolValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.value {
            Some(value) => write!(
                f,
                "the pinned schema names no {} {value:?}",
                self.value_kind
            ),
            None => write!(f, "the pinned schema names no such {}", self.value_kind),
        }
    }
}

/// The capture of a turn that ended in a way agentmux could not read.
fn fail_undecodable_turn(translated: &mut TranslatedNotification, reason: &str, params: &Value) {
    // The turn is over either way; how it ended is the part that could not be read.
    translated.events.push(undecoded_message_event(
        methods::TurnCompleted::METHOD,
        reason,
        params,
    ));
    translated.events.push(turn_failed_event(format!(
        "codex ended the turn, but agentmux could not read how: {reason}"
    )));
    translated.turn_end = Some(TurnEndStatus::Failed);
}

impl Translator {
    /// An id for an item agentmux writes of its own, which codex never names.
    fn next_synthetic_item_id(&mut self) -> String {
        self.synthetic_item_count += 1;
        format!("agentmux_{}", self.synthetic_item_count)
    }

    /// A reply, as `exec` writes the delegate's own message.
    pub(super) fn agent_message_event(&mut self, text: &str) -> CaptureEvent {
        let id = self.next_synthetic_item_id();
        completed_item(
            Some(id),
            ExecItemDetails::AgentMessage(exec::AgentMessageItem {
                text: Some(text.to_owned()),
            }),
        )
    }

    /// An advisory note, in the shape `exec` uses for a warning that does not end the turn.
    pub(super) fn warning_event(&mut self, text: &str) -> CaptureEvent {
        let id = self.next_synthetic_item_id();
        completed_item(
            Some(id),
            ExecItemDetails::Error(exec::ErrorItem {
                message: Some(text.to_owned()),
            }),
        )
    }

    /// The turn this translation is for, once the server has named it.
    pub(super) fn turn_id(&self) -> Option<&TurnId> {
        self.turn_id.as_ref()
    }

    /// Learn the thread the consultation runs in, and return `exec`'s announcement of it.
    pub(super) fn thread_began(&mut self, id: &ThreadId) -> CaptureEvent {
        self.thread_id = Some(id.clone());
        CaptureEvent::from(ExecEvent::ThreadStarted(exec::ThreadStartedEvent {
            thread_id: Some(id.as_str().to_owned()),
        }))
    }

    /// Whether a notification is about this consultation's own thread and turn, as `exec`
    /// decides it (`should_process_notification`).
    ///
    /// A delegate that starts agents of its own has their threads' notifications sent to this
    /// client too, and their replies, errors and usage are not the consultation's.
    /// A notification that names no thread or turn is kept, so one that has lost a field it
    /// should carry is still recorded as drift, and so is everything said before the ids are
    /// known.
    fn concerns_this_turn(&self, params: &Value) -> bool {
        let named = |pointer| params.pointer(pointer).and_then(Value::as_str);
        let matches = |named: Option<&str>, ours: Option<&str>| match (named, ours) {
            (Some(named), Some(ours)) => named == ours,
            _ => true,
        };
        matches(
            named("/threadId"),
            self.thread_id.as_ref().map(ThreadId::as_str),
        ) && matches(
            named("/turnId").or_else(|| named("/turn/id")),
            self.turn_id.as_ref().map(TurnId::as_str),
        )
    }

    /// Learn the turn's id, from `turn/started` or from the answer to `turn/start`, whichever
    /// arrives first.
    ///
    /// Returns `exec`'s `turn.started` the first time, for the capture.
    /// The store reads that event as the driver following the turn, which is when it delivers a
    /// steer, so it is written as soon as either source names the turn and never twice.
    pub(super) fn turn_began(&mut self, id: &TurnId) -> Option<CaptureEvent> {
        if self.turn_id.is_none() {
            self.turn_id = Some(id.clone());
        }
        (!std::mem::replace(&mut self.turn_start_announced, true)).then_some(CaptureEvent::from(
            ExecEvent::TurnStarted(exec::TurnStartedEvent {}),
        ))
    }

    /// The turn's closing message, for the closing-message file: its last reply, or, for a turn
    /// that answered only with a plan, that plan.
    pub(super) fn closing_message(&self) -> Option<&str> {
        self.last_reply.as_deref().or(self.last_plan.as_deref())
    }

    /// The closing message when it is a plan, which `exec` leaves out of the capture.
    pub(super) fn uncaptured_plan(&self) -> Option<&str> {
        self.last_reply
            .is_none()
            .then_some(self.last_plan.as_deref())
            .flatten()
    }

    /// Learn what codex is busy with, and return the event that says so when it changed.
    fn busy_with(&mut self, activity: Activity) -> Option<CaptureEvent> {
        (self.activity != activity).then(|| {
            self.activity = activity.clone();
            CaptureEvent::Activity(activity)
        })
    }

    /// Translate one notification.
    ///
    /// `cancelling` says whether the caller asked for the turn to stop, which is what makes an
    /// interrupted turn a cancellation rather than a failure.
    pub(super) fn translate_notification(
        &mut self,
        method: &str,
        params: &Value,
        cancelling: bool,
    ) -> TranslatedNotification {
        let notification = AnyServerNotification::classify(method, params);
        // Configuration warnings concern the whole server, and `exec` reports them whoever they
        // name.
        let global = matches!(
            notification,
            Some(
                AnyServerNotification::ConfigWarning(_)
                    | AnyServerNotification::DeprecationNotice(_)
            )
        );
        if !global && !self.concerns_this_turn(params) {
            return TranslatedNotification::default();
        }
        // A retry stands only while it is the last thing codex said, because codex never says that
        // the request it made again got through.
        // Whatever it says next ends the retry: a list of the notifications that follow an answer
        // would leave the retry standing after each one the list misses.
        let mut busy = Activity {
            retry: None,
            compacting: self.activity.compacting,
        };
        let mut translated = match notification {
            Some(notification) => self.translate_known(notification, params, cancelling, &mut busy),
            None => TranslatedNotification {
                events: vec![undecoded_message_event(
                    method,
                    "the codex this driver was generated from sends no such notification",
                    params,
                )],
                ..TranslatedNotification::default()
            },
        };
        // Ahead of the rest, because the end of a turn is the last thing read of it.
        translated.events.splice(..0, self.busy_with(busy));
        translated
    }

    /// Translate a notification the pinned schema names, and correct `busy`, what codex is busy
    /// with after it, where it says more than that.
    fn translate_known(
        &mut self,
        notification: AnyServerNotification<'_>,
        params: &Value,
        cancelling: bool,
        busy: &mut Activity,
    ) -> TranslatedNotification {
        let mut translated = TranslatedNotification::default();
        let result = match notification {
            AnyServerNotification::TurnStarted(started) => started.decode().map(|started| {
                translated
                    .events
                    .extend(self.turn_began(&TurnId::new(started.turn.id)));
            }),
            AnyServerNotification::ItemStarted => {
                translated.events.extend(translate_item_started(params));
                busy.compacting |= is_compaction(params);
                Ok(())
            }
            AnyServerNotification::ItemCompleted(completed) => {
                busy.compacting &= !is_compaction(params);
                self.translate_item_completed(completed, &mut translated);
                Ok(())
            }
            AnyServerNotification::ItemAgentMessageDelta(delta) => delta.decode().map(|delta| {
                translated.events.push(CaptureEvent::AgentMessageDelta {
                    item_id: delta.item_id,
                    delta: delta.delta,
                });
            }),
            AnyServerNotification::Error(error) => error
                .decode()
                .map(|error| busy.retry = self.translate_error(error, &mut translated)),
            AnyServerNotification::Warning(warning) => warning
                .decode()
                .map(|warning| translated.events.push(self.warning_event(&warning.message))),
            AnyServerNotification::ConfigWarning(warning) => warning.decode().map(|warning| {
                let note = self.warning_event(&with_details(warning.summary, warning.details));
                translated.events.push(note);
            }),
            AnyServerNotification::DeprecationNotice(notice) => notice.decode().map(|notice| {
                let note = self.warning_event(&with_details(notice.summary, notice.details));
                translated.events.push(note);
            }),
            AnyServerNotification::ModelRerouted(reroute) => reroute.decode().map(|reroute| {
                translated.events.push(self.warning_event(&format!(
                    "model rerouted: {} -> {} ({})",
                    reroute.from_model,
                    reroute.to_model,
                    reroute.reason.as_str()
                )));
            }),
            AnyServerNotification::AccountRateLimitsUpdated(update) => {
                update.decode().map(|update| {
                    translated
                        .events
                        .push(CaptureEvent::RateLimits(rate_limit_snapshot(
                            update.rate_limits,
                        )));
                })
            }
            AnyServerNotification::ThreadTokenUsageUpdated(update) => update
                .decode()
                .map(|update| self.usage = Some(update.token_usage.total)),
            AnyServerNotification::TurnCompleted(completed) => {
                *busy = Activity::default();
                return self.translate_turn_completed(completed, cancelling);
            }
            // Everything else is either a delta of what `item/completed` delivers whole, or
            // something `codex exec --json` does not report; it is not decoded, so a payload
            // codex reshaped there is no drift worth recording.
            _ => Ok(()),
        };
        if let Err(reason) = result {
            translated.events.push(undecoded_message_event(
                notification.method(),
                &reason.to_string(),
                params,
            ));
        }
        translated
    }

    /// Translate an `error`, and return the retry the server makes after it when it says it makes
    /// one.
    fn translate_error(
        &mut self,
        error: wire::ErrorNotification,
        translated: &mut TranslatedNotification,
    ) -> Option<Retry> {
        let message = with_details(error.error.message, error.error.additional_details);
        translated.events.push(CaptureEvent::from(ExecEvent::Error(
            exec::ThreadErrorEvent {
                message: Some(message.clone()),
            },
        )));
        self.last_error = Some(message.clone());
        error.will_retry.then_some(Retry {
            attempt: None,
            max_attempts: None,
            next_at: None,
            reason: message,
        })
    }

    /// Translate `item/completed`, keeping a reply even when the item does not decode.
    fn translate_item_completed(
        &mut self,
        completed: RawParams<'_, methods::ItemCompleted>,
        translated: &mut TranslatedNotification,
    ) {
        let params = completed.raw();
        match completed.decode() {
            Ok(completed) => {
                if let wire::ThreadItemVariant::UserMessage(message) = &completed.item.variant {
                    translated.joined_message.clone_from(&message.client_id);
                }
                match self.translate_item(completed.item, completed.completed_at_ms) {
                    Ok(line) => translated.events.extend(line),
                    Err(unrecognised) => translated.events.push(undecoded_message_event(
                        methods::ItemCompleted::METHOD,
                        &unrecognised.to_string(),
                        params,
                    )),
                }
            }
            Err(reason) => {
                // Said as drift first, with the whole payload; then a reply still readable is
                // written as one, so the transcript keeps the report.
                let reason = reason.to_string();
                translated.events.push(undecoded_message_event(
                    methods::ItemCompleted::METHOD,
                    &reason,
                    params,
                ));
                let raw = params.get("item").unwrap_or(&Value::Null);
                if raw.get("type").and_then(Value::as_str) == Some("agentMessage")
                    && let Some(text) = raw.get("text").and_then(Value::as_str)
                {
                    if !text.trim().is_empty() {
                        self.last_reply = Some(text.to_owned());
                    }
                    let id = raw.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                    translated.events.push(completed_item(
                        id,
                        ExecItemDetails::AgentMessage(exec::AgentMessageItem {
                            text: Some(text.to_owned()),
                        }),
                    ));
                }
            }
        }
    }

    /// Translate `turn/completed`, which ends the turn whether or not it decodes.
    fn translate_turn_completed(
        &mut self,
        completed: RawParams<'_, methods::TurnCompleted>,
        cancelling: bool,
    ) -> TranslatedNotification {
        let mut translated = TranslatedNotification::default();
        let params = completed.raw();
        let completed = match completed.decode() {
            Ok(completed) => completed,
            Err(reason) => {
                fail_undecodable_turn(&mut translated, &reason.to_string(), params);
                return translated;
            }
        };
        let turn = completed.turn;
        let reason = turn
            .error
            .map(|error| with_details(error.message, error.additional_details))
            .or_else(|| self.last_error.take());
        match turn.status {
            wire::TurnStatus::Completed => {
                // The turn's own record of its items wins, as it does for `exec`'s closing message.
                self.close_from_items(&turn.items);
                // Zero when the server reported none, as `exec` writes it.
                let usage = self.usage.clone().unwrap_or_default();
                translated
                    .events
                    .push(CaptureEvent::from(ExecEvent::TurnCompleted(
                        exec::TurnCompletedEvent {
                            usage: Some(exec::Usage {
                                input_tokens: Some(usage.input_tokens),
                                cached_input_tokens: Some(usage.cached_input_tokens),
                                cache_write_input_tokens: Some(
                                    usage.cache_write_input_tokens.unwrap_or(0),
                                ),
                                output_tokens: Some(usage.output_tokens),
                                reasoning_output_tokens: Some(usage.reasoning_output_tokens),
                            }),
                        },
                    )));
                translated.turn_end = Some(TurnEndStatus::Completed);
            }
            wire::TurnStatus::Interrupted if cancelling => {
                translated.turn_end = Some(TurnEndStatus::Interrupted);
            }
            wire::TurnStatus::Interrupted => {
                translated.events.push(turn_failed_event(
                    reason.unwrap_or_else(|| {
                        "the turn was interrupted before it finished".to_owned()
                    }),
                ));
                translated.turn_end = Some(TurnEndStatus::Failed);
            }
            wire::TurnStatus::Failed => {
                translated.events.push(turn_failed_event(
                    // `exec`'s words, for a failure nothing named.
                    reason.unwrap_or_else(|| "turn failed".to_owned()),
                ));
                translated.turn_end = Some(TurnEndStatus::Failed);
            }
            // Still running, as far as the server says: the turn has not visibly ended.
            wire::TurnStatus::InProgress => {}
            wire::TurnStatus::Unknown(status) => {
                let reason = UnknownProtocolValue::value("turn status", status).to_string();
                fail_undecodable_turn(&mut translated, &reason, params);
            }
        }
        translated
    }

    /// Take the closing message from a completed turn's items: its last reply, or its last plan.
    fn close_from_items(&mut self, items: &[wire::ThreadItem]) {
        let text = |wanted: fn(&wire::ThreadItem) -> Option<&str>| {
            items.iter().rev().find_map(wanted).map(ToOwned::to_owned)
        };
        if let Some(reply) = text(|item| match &item.variant {
            wire::ThreadItemVariant::AgentMessage(message) => Some(&message.text),
            _ => None,
        }) {
            self.last_reply = Some(reply);
        } else if let Some(plan) = text(|item| match &item.variant {
            wire::ThreadItemVariant::Plan(plan) => Some(&plan.text),
            _ => None,
        }) {
            self.last_plan = Some(plan);
        }
    }

    /// The `exec` item for one completed item, or `None` for a kind `exec` does not report.
    ///
    /// # Errors
    ///
    /// Returns what [`translate_tool`] fails with.
    fn translate_item(
        &mut self,
        item: wire::ThreadItem,
        completed_at_ms: i64,
    ) -> Result<Option<CaptureEvent>, UnknownProtocolValue> {
        use wire::ThreadItemVariant as Item;
        let (id, details) = match item.variant {
            Item::AgentMessage(message) => {
                if !message.text.trim().is_empty() {
                    self.last_reply = Some(message.text.clone());
                }
                if let Some(questions) = message.questions.filter(|questions| !questions.is_empty())
                {
                    return Ok(Some(questions_event(
                        message.id,
                        completed_at_ms,
                        questions,
                    )));
                }
                (
                    message.id,
                    ExecItemDetails::AgentMessage(exec::AgentMessageItem {
                        text: Some(message.text),
                    }),
                )
            }
            Item::Reasoning(reasoning) => {
                let text = reasoning.summary.unwrap_or_default().join("\n");
                if text.trim().is_empty() {
                    return Ok(None);
                }
                (
                    reasoning.id,
                    ExecItemDetails::Reasoning(exec::ReasoningItem { text }),
                )
            }
            Item::Plan(plan) => {
                self.last_plan = Some(plan.text);
                return Ok(None);
            }
            tool => {
                let Some((id, details)) = translate_tool(tool)? else {
                    return Ok(None);
                };
                (id, details)
            }
        };
        Ok(Some(completed_item(Some(id), details)))
    }
}

/// The `exec` event for a tool call that began.
///
/// One that cannot be read is left to `item/completed`, which says so.
fn translate_item_started(params: &Value) -> Option<CaptureEvent> {
    let item = wire::ThreadItem::deserialize(params.get("item")?).ok()?;
    let (id, details) = translate_tool(item.variant).ok()??;
    let item = exec::ThreadItem {
        id: Some(id),
        details,
    };
    Some(CaptureEvent::from(ExecEvent::ItemStarted(
        exec::ItemStartedEvent { item },
    )))
}

/// The id and the `exec` item of a tool call, or `None` for a kind `exec` does not report as one.
///
/// Every kind is named, so a kind the schema gains is a compile error here once the types are
/// regenerated, rather than a silent default; each mapping follows `exec`'s own.
///
/// # Errors
///
/// A kind, status or action the pinned schema does not name is [`UnknownProtocolValue`].
fn translate_tool(
    item: wire::ThreadItemVariant,
) -> Result<Option<(String, ExecItemDetails)>, UnknownProtocolValue> {
    use wire::ThreadItemVariant as Item;
    Ok(Some(match item {
        Item::CommandExecution(command) => {
            (command.id.clone(), translate_command_execution(*command)?)
        }
        Item::FileChange(change) => (change.id.clone(), translate_file_change(*change)?),
        Item::McpToolCall(call) => (call.id.clone(), translate_mcp_tool_call(*call)?),
        Item::CollabAgentToolCall(call) => {
            let id = call.id.clone();
            let Some(details) = translate_collab_tool_call(*call)? else {
                return Ok(None);
            };
            (id, details)
        }
        Item::WebSearch(search) => (
            search.id,
            ExecItemDetails::WebSearch(exec::WebSearchItem {
                query: search.query,
                action: translate_web_search_action(search.action)?,
                results: search.results,
            }),
        ),
        Item::AgentMessage(_)
        | Item::Reasoning(_)
        | Item::Plan(_)
        | Item::UserMessage(_)
        | Item::ContextCompaction(_)
        | Item::HookPrompt(_)
        | Item::FunctionCallOutput(_)
        | Item::DynamicToolCall(_)
        | Item::SubAgentActivity(_)
        | Item::ImageView(_)
        | Item::Sleep(_)
        | Item::ImageGeneration(_)
        | Item::EnteredReviewMode(_)
        | Item::ExitedReviewMode(_) => return Ok(None),
        Item::Unknown(_) => return Err(UnknownProtocolValue::object("item")),
    }))
}

/// A command, as `exec`'s `command_execution`.
fn translate_command_execution(
    command: wire::CommandExecutionThreadItem,
) -> Result<ExecItemDetails, UnknownProtocolValue> {
    Ok(ExecItemDetails::CommandExecution(
        exec::CommandExecutionItem {
            command: command.command,
            aggregated_output: command.aggregated_output.unwrap_or_default(),
            exit_code: command.exit_code,
            status: match command.status {
                wire::CommandExecutionStatus::InProgress => {
                    exec::CommandExecutionStatus::InProgress
                }
                wire::CommandExecutionStatus::Completed => exec::CommandExecutionStatus::Completed,
                wire::CommandExecutionStatus::Failed => exec::CommandExecutionStatus::Failed,
                wire::CommandExecutionStatus::Declined => exec::CommandExecutionStatus::Declined,
                wire::CommandExecutionStatus::Unknown(status) => {
                    return Err(UnknownProtocolValue::value("command status", status));
                }
            },
        },
    ))
}

/// A patch, as `exec`'s `file_change`.
fn translate_file_change(
    change: wire::FileChangeThreadItem,
) -> Result<ExecItemDetails, UnknownProtocolValue> {
    Ok(ExecItemDetails::FileChange(exec::FileChangeItem {
        changes: change
            .changes
            .into_iter()
            .map(|file| {
                let kind = match file.kind {
                    wire::PatchChangeKind::Add => exec::PatchChangeKind::Add,
                    wire::PatchChangeKind::Delete => exec::PatchChangeKind::Delete,
                    wire::PatchChangeKind::Update(_) => exec::PatchChangeKind::Update,
                    wire::PatchChangeKind::Unknown(_) => {
                        return Err(UnknownProtocolValue::object("file change kind"));
                    }
                };
                Ok(exec::FileUpdateChange {
                    path: file.path,
                    kind,
                })
            })
            .collect::<Result<_, _>>()?,
        // `exec` has no `declined`; a declined patch is one that failed to apply.
        status: match change.status {
            wire::PatchApplyStatus::InProgress => exec::PatchApplyStatus::InProgress,
            wire::PatchApplyStatus::Completed => exec::PatchApplyStatus::Completed,
            wire::PatchApplyStatus::Failed | wire::PatchApplyStatus::Declined => {
                exec::PatchApplyStatus::Failed
            }
            wire::PatchApplyStatus::Unknown(status) => {
                return Err(UnknownProtocolValue::value("file change status", status));
            }
        },
    }))
}

/// An MCP tool call, as `exec`'s `mcp_tool_call`.
fn translate_mcp_tool_call(
    call: wire::McpToolCallThreadItem,
) -> Result<ExecItemDetails, UnknownProtocolValue> {
    Ok(ExecItemDetails::McpToolCall(Box::new(
        exec::McpToolCallItem {
            server: call.server,
            tool: call.tool,
            arguments: call.arguments,
            result: call.result.map(|result| exec::McpToolCallItemResult {
                content: result.content,
                meta: result.meta,
                structured_content: result.structured_content,
            }),
            error: call.error.map(|error| exec::McpToolCallItemError {
                message: error.message,
            }),
            status: match call.status {
                wire::McpToolCallStatus::InProgress => exec::McpToolCallStatus::InProgress,
                wire::McpToolCallStatus::Completed => exec::McpToolCallStatus::Completed,
                wire::McpToolCallStatus::Failed => exec::McpToolCallStatus::Failed,
                wire::McpToolCallStatus::Unknown(status) => {
                    return Err(UnknownProtocolValue::value("MCP tool call status", status));
                }
            },
        },
    )))
}

/// What a web search did, as `exec` names it; one that says nothing is `Other`, as in `exec`.
fn translate_web_search_action(
    action: Option<wire::WebSearchAction>,
) -> Result<exec::WebSearchAction, UnknownProtocolValue> {
    Ok(match action {
        Some(wire::WebSearchAction::Search(action)) => {
            let wire::SearchWebSearchAction { query, queries } = *action;
            exec::WebSearchAction::Search { query, queries }
        }
        Some(wire::WebSearchAction::OpenPage(action)) => {
            exec::WebSearchAction::OpenPage { url: action.url }
        }
        Some(wire::WebSearchAction::FindInPage(action)) => {
            let wire::FindInPageWebSearchAction { url, pattern } = *action;
            exec::WebSearchAction::FindInPage { url, pattern }
        }
        Some(wire::WebSearchAction::Other) | None => exec::WebSearchAction::Other,
        Some(wire::WebSearchAction::Unknown(_)) => {
            return Err(UnknownProtocolValue::object("web search action"));
        }
    })
}

/// A sub-agent tool call, as `exec`'s `collab_tool_call`, or `None` for one `exec` leaves out.
///
/// `exec` names four tools and folds `resumeAgent` into `wait`; it reports neither the other tools
/// nor an interrupted call.
fn translate_collab_tool_call(
    call: wire::CollabAgentToolCallThreadItem,
) -> Result<Option<ExecItemDetails>, UnknownProtocolValue> {
    use wire::CollabAgentTool as Tool;
    let tool = match call.tool {
        Tool::SpawnAgent => exec::CollabTool::SpawnAgent,
        Tool::SendInput => exec::CollabTool::SendInput,
        Tool::ResumeAgent | Tool::Wait => exec::CollabTool::Wait,
        Tool::CloseAgent => exec::CollabTool::CloseAgent,
        Tool::SendMessage | Tool::FollowupTask | Tool::InterruptAgent | Tool::ListAgents => {
            return Ok(None);
        }
        Tool::Unknown(tool) => return Err(UnknownProtocolValue::value("sub-agent tool", tool)),
    };
    let status = match call.status {
        wire::CollabAgentToolCallStatus::InProgress => exec::CollabToolCallStatus::InProgress,
        wire::CollabAgentToolCallStatus::Completed => exec::CollabToolCallStatus::Completed,
        wire::CollabAgentToolCallStatus::Failed => exec::CollabToolCallStatus::Failed,
        wire::CollabAgentToolCallStatus::Interrupted => return Ok(None),
        wire::CollabAgentToolCallStatus::Unknown(status) => {
            return Err(UnknownProtocolValue::value("sub-agent call status", status));
        }
    };
    let agents_states = call
        .agents_states
        .into_iter()
        .map(|(thread, state)| {
            let status = match state.status {
                wire::CollabAgentStatus::PendingInit => exec::CollabAgentStatus::PendingInit,
                wire::CollabAgentStatus::Running => exec::CollabAgentStatus::Running,
                wire::CollabAgentStatus::Interrupted => exec::CollabAgentStatus::Interrupted,
                wire::CollabAgentStatus::Completed => exec::CollabAgentStatus::Completed,
                wire::CollabAgentStatus::Errored => exec::CollabAgentStatus::Errored,
                wire::CollabAgentStatus::Shutdown => exec::CollabAgentStatus::Shutdown,
                wire::CollabAgentStatus::NotFound => exec::CollabAgentStatus::NotFound,
                wire::CollabAgentStatus::Unknown(status) => {
                    return Err(UnknownProtocolValue::value("sub-agent status", status));
                }
            };
            let message = state.message;
            Ok((thread, exec::CollabAgentState { status, message }))
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(ExecItemDetails::CollabToolCall(
        exec::CollabToolCallItem {
            tool,
            sender_thread_id: call.sender_thread_id,
            receiver_thread_ids: call.receiver_thread_ids,
            prompt: call.prompt,
            agents_states,
            status,
        },
    )))
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;
    use serde_json::{Value, json};

    use super::{Translator, TurnEndStatus, TurnId};
    use crate::vendor::codex::fold::CaptureEvent;

    fn serialize_capture_events(events: &[CaptureEvent]) -> Vec<Value> {
        events
            .iter()
            .filter_map(|event| serde_json::to_value(event).ok())
            .collect()
    }

    fn translated_events(translator: &mut Translator, method: &str, params: &Value) -> Vec<Value> {
        serialize_capture_events(
            &translator
                .translate_notification(method, params, false)
                .events,
        )
    }

    fn turn_notification_params(id: &str, status: &str) -> Value {
        json!({"threadId": "th", "turn": {"id": id, "status": status, "items": []}})
    }

    fn item_completed_params(item: &Value) -> Value {
        json!({"threadId": "th", "turnId": "tu", "completedAtMs": 1, "item": item})
    }

    /// A reply arrives as `exec`'s `agent_message` and becomes the closing message.
    #[gtest]
    fn an_agent_message_becomes_an_exec_agent_message() {
        let mut translator = Translator::default();
        let params =
            item_completed_params(&json!({"id": "i1", "type": "agentMessage", "text": "FINDINGS"}));

        assert_that!(
            translated_events(&mut translator, "item/completed", &params),
            elements_are![eq(&json!({"type": "item.completed",
                "item": {"id": "i1", "type": "agent_message", "text": "FINDINGS"}}))]
        );
        assert_that!(translator.closing_message(), some(eq("FINDINGS")));
    }

    /// A reply that carries questions, which is how `request_user_input_async` asks, becomes
    /// agentmux's own question event, asked when the server completed it.
    ///
    /// The item is the one codex's handler emits: its id is the tool call's, its text is the
    /// questions as codex lays them out, and a question may suggest no options.
    #[gtest]
    fn an_agent_message_with_questions_becomes_a_question_event() {
        let mut translator = Translator::default();
        let params = json!({
            "threadId": "th",
            "turnId": "tu",
            "completedAtMs": 1_762_351_573_000_i64,
            "item": {
                "id": "call_89bd",
                "type": "agentMessage",
                "text": indoc::indoc! {"
                    Assume valid names?
                    - Yes (Recommended)
                    - No

                    Which chart?"},
                "phase": "final_answer",
                "delivery": "async",
                "questions": [
                    {"title": "Assume valid names?", "options": ["Yes (Recommended)", "No"]},
                    {"title": "Which chart?"},
                ],
            },
        });

        assert_that!(
            translated_events(&mut translator, "item/completed", &params),
            elements_are![eq(&json!({
                "type": "agentmux.question",
                "id": "call_89bd",
                "asked_at": "2025-11-05T14:06:13Z",
                "questions": [
                    {"title": "Assume valid names?", "options": ["Yes (Recommended)", "No"]},
                    {"title": "Which chart?"},
                ],
            }))]
        );

        // A reply whose `questions` is empty asks nothing, and stays a plain reply.
        let empty = item_completed_params(&json!({
            "id": "i2", "type": "agentMessage", "text": "DONE", "questions": [],
        }));
        assert_that!(
            translated_events(&mut translator, "item/completed", &empty),
            elements_are![eq(&json!({"type": "item.completed",
                "item": {"id": "i2", "type": "agent_message", "text": "DONE"}}))]
        );
    }

    /// The account's usage windows, which `exec` never reports, become agentmux's own event, in
    /// the shape a rollout records them.
    #[gtest]
    fn a_rate_limits_update_becomes_agentmuxs_own_event() {
        let mut translator = Translator::default();
        let params = json!({"rateLimits": {
            "limitId": "codex",
            "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_788_720_000},
            "secondary": null,
            "planType": "plus",
        }});

        assert_that!(
            translated_events(&mut translator, "account/rateLimits/updated", &params),
            elements_are![eq(&json!({
                "type": "agentmux.rate_limits",
                "limit_id": "codex",
                "primary": {"used_percent": 100.0, "window_minutes": 300, "resets_at": 1_788_720_000},
                "secondary": null,
            }))]
        );
    }

    /// A sub-agent tool call is written as the `collab_tool_call` `codex exec --json` writes,
    /// with `exec`'s tool name and status spellings.
    #[gtest]
    fn a_sub_agent_tool_call_becomes_execs_collab_tool_call() {
        let mut translator = Translator::default();
        let params = item_completed_params(&json!({
            "id": "i7", "type": "collabAgentToolCall", "tool": "resumeAgent",
            "senderThreadId": "parent", "receiverThreadIds": ["child"], "prompt": null,
            "agentsStates": {"child": {"status": "pendingInit", "message": null}},
            "status": "inProgress",
        }));

        assert_that!(
            translated_events(&mut translator, "item/completed", &params),
            elements_are![eq(&json!({"type": "item.completed", "item": {
                "id": "i7", "type": "collab_tool_call", "tool": "wait",
                "sender_thread_id": "parent", "receiver_thread_ids": ["child"], "prompt": null,
                "agents_states": {"child": {"status": "pending_init", "message": null}},
                "status": "in_progress",
            }}))]
        );

        // The tools and the state `exec` leaves out produce nothing.
        let listed = item_completed_params(&json!({
            "id": "i8", "type": "collabAgentToolCall", "tool": "listAgents",
            "senderThreadId": "parent", "receiverThreadIds": [], "prompt": null,
            "agentsStates": {}, "status": "completed",
        }));
        assert_that!(
            translated_events(&mut translator, "item/completed", &listed),
            is_empty()
        );
    }

    /// A completed turn reports the running token total under `exec`'s field names.
    #[gtest]
    fn a_completed_turn_carries_the_token_total() {
        let mut translator = Translator::default();
        translator.turn_began(&TurnId::new("tu"));
        let usage = translated_events(
            &mut translator,
            "thread/tokenUsage/updated",
            &json!({"threadId": "th", "turnId": "tu", "tokenUsage": {
                "last": {"inputTokens": 1, "cachedInputTokens": 0, "outputTokens": 1,
                         "reasoningOutputTokens": 0, "totalTokens": 2},
                "total": {"inputTokens": 120, "cachedInputTokens": 40, "outputTokens": 7,
                          "reasoningOutputTokens": 3, "totalTokens": 127}}}),
        );
        assert_that!(usage, is_empty());
        let ended = translator.translate_notification(
            "turn/completed",
            &turn_notification_params("tu", "completed"),
            false,
        );

        assert_that!(ended.turn_end, some(eq(TurnEndStatus::Completed)));
        let event = serialize_capture_events(&ended.events)
            .into_iter()
            .next()
            .unwrap_or_default();
        assert_that!(event["type"], eq(&json!("turn.completed")));
        assert_that!(event["usage"]["input_tokens"], eq(&json!(120)));
        assert_that!(event["usage"]["output_tokens"], eq(&json!(7)));
        assert_that!(event["usage"]["reasoning_output_tokens"], eq(&json!(3)));
    }

    /// A tool call is written as it begins, as `exec` writes it; the delegate's words are not.
    #[gtest]
    fn a_tool_call_is_written_as_it_begins() {
        let mut translator = Translator::default();
        let mut began = |item: Value| {
            let params = json!({"threadId": "th", "turnId": "tu", "startedAtMs": 1, "item": item});
            translated_events(&mut translator, "item/started", &params)
        };
        assert_that!(
            began(
                json!({"id": "c", "type": "commandExecution", "command": "make", "cwd": "/w",
                         "commandActions": [], "status": "inProgress"})
            ),
            elements_are![eq(&json!({"type": "item.started", "item": {
                "id": "c", "type": "command_execution", "command": "make",
                "aggregated_output": "", "exit_code": null, "status": "in_progress"}}))]
        );
        assert_that!(
            began(json!({"id": "m", "type": "agentMessage", "text": ""})),
            is_empty()
        );
    }

    /// A turn that answered only with a plan closes with the plan, as `exec` closes it.
    #[gtest]
    fn a_turn_that_answered_with_a_plan_closes_with_it() {
        let mut translator = Translator::default();
        let plan =
            item_completed_params(&json!({"id": "p1", "type": "plan", "text": "1. read 2. fix"}));
        assert_that!(
            translated_events(&mut translator, "item/completed", &plan),
            is_empty()
        );
        assert_that!(translator.closing_message(), some(eq("1. read 2. fix")));

        // A reply, where there is one, is the closing message instead.
        let reply =
            item_completed_params(&json!({"id": "i1", "type": "agentMessage", "text": "DONE"}));
        translated_events(&mut translator, "item/completed", &reply);
        assert_that!(translator.closing_message(), some(eq("DONE")));
    }

    /// Every error is said where it arrived, as `exec` says it, whether or not the server will
    /// retry; the last one is the failure of a failed turn that names none of its own.
    #[gtest]
    fn an_error_is_said_where_it_arrived_and_names_a_failure_without_one() {
        let mut translator = Translator::default();
        for (will_retry, message) in [(true, "reconnecting"), (false, "model not supported")] {
            let out = translator.translate_notification(
                "error",
                &json!({"threadId": "th", "turnId": "tu", "willRetry": will_retry,
                        "error": {"message": message}}),
                false,
            );
            assert_that!(out.turn_end, none());
            assert_that!(
                serialize_capture_events(&out.events).last(),
                some(eq(&json!({"type": "error", "message": message})))
            );
        }

        let ended = translator.translate_notification(
            "turn/completed",
            &turn_notification_params("tu", "failed"),
            false,
        );
        assert_that!(ended.turn_end, some(eq(TurnEndStatus::Failed)));
        assert_that!(
            serialize_capture_events(&ended.events),
            elements_are![eq(&json!({"type": "turn.failed",
                "error": {"message": "model not supported"}}))]
        );
    }

    /// A retry stands until codex says anything else for the turn, and a compaction until its item
    /// ends.
    #[gtest]
    fn a_retry_is_over_with_the_next_thing_codex_says() {
        let mut translator = Translator::default();
        let mut busy_after = |method: &str, params: Value| {
            let mut events = translated_events(&mut translator, method, &params);
            events.retain(|event| event["type"] == "agentmux.activity");
            events
        };
        let error = |will_retry: bool, message: &str| {
            json!({"threadId": "th", "turnId": "tu", "willRetry": will_retry,
                   "error": {"message": message}})
        };
        let retrying = |reason: &str, compacting: bool| {
            json!({"type": "agentmux.activity", "retry": {"reason": reason},
                   "compacting": compacting})
        };
        let not_retrying =
            |compacting: bool| json!({"type": "agentmux.activity", "compacting": compacting});
        let about_the_turn = json!({"threadId": "th", "turnId": "tu"});
        let compaction = json!({"id": "c", "type": "contextCompaction"});
        let began = json!({"threadId": "th", "turnId": "tu", "startedAtMs": 1, "item": compaction});

        // Each failed attempt is said once, with what codex said of it.
        expect_that!(
            busy_after("error", error(true, "Reconnecting... 1/5")),
            elements_are![eq(&retrying("Reconnecting... 1/5", false))]
        );
        expect_that!(
            busy_after("error", error(true, "Reconnecting... 1/5")),
            is_empty()
        );
        expect_that!(
            busy_after("error", error(true, "Reconnecting... 2/5")),
            elements_are![eq(&retrying("Reconnecting... 2/5", false))]
        );

        // A poll of a running command is all codex says of an answer that only polls.
        expect_that!(
            busy_after(
                "item/commandExecution/terminalInteraction",
                about_the_turn.clone()
            ),
            elements_are![eq(&not_retrying(false))]
        );

        // A notification a newer codex added ends the retry like any other.
        busy_after("error", error(true, "Reconnecting... 1/5"));
        expect_that!(
            busy_after("item/unheardOf", about_the_turn.clone()),
            elements_are![eq(&not_retrying(false))]
        );

        // A compaction outlasts the retry of its own request, and ends with its item.
        expect_that!(
            busy_after("item/started", began.clone()),
            elements_are![eq(&not_retrying(true))]
        );
        expect_that!(
            busy_after("error", error(true, "Reconnecting... 1/5")),
            elements_are![eq(&retrying("Reconnecting... 1/5", true))]
        );
        expect_that!(
            busy_after("turn/plan/updated", about_the_turn),
            elements_are![eq(&not_retrying(true))]
        );
        expect_that!(
            busy_after("item/completed", item_completed_params(&compaction)),
            elements_are![eq(&not_retrying(false))]
        );

        // A compaction is over with the turn that ended in the middle of it.
        busy_after("item/started", began);
        expect_that!(
            busy_after(
                "turn/completed",
                turn_notification_params("tu", "interrupted")
            ),
            elements_are![eq(&not_retrying(false))]
        );

        // An error codex does not retry after is no retry.
        expect_that!(busy_after("error", error(false, "refused")), is_empty());
    }

    /// An interrupt the caller asked for writes nothing terminal; one nobody asked for is a
    /// failure.
    #[gtest]
    fn an_interrupt_is_a_cancellation_only_when_one_was_asked_for() {
        let mut cancelled = Translator::default();
        let out = cancelled.translate_notification(
            "turn/completed",
            &turn_notification_params("tu", "interrupted"),
            true,
        );
        assert_that!(out.turn_end, some(eq(TurnEndStatus::Interrupted)));
        assert_that!(out.events, is_empty());

        let mut unasked = Translator::default();
        let out = unasked.translate_notification(
            "turn/completed",
            &turn_notification_params("tu", "interrupted"),
            false,
        );
        assert_that!(out.turn_end, some(eq(TurnEndStatus::Failed)));
        assert_that!(
            serialize_capture_events(&out.events)
                .iter()
                .map(|event| event["type"].clone())
                .collect::<Vec<_>>(),
            elements_are![eq(&json!("turn.failed"))]
        );
    }

    /// The turn is announced once, by whichever names it first: the answer to `turn/start` or the
    /// `turn/started` notification.
    #[gtest]
    fn the_turn_is_announced_once_whichever_source_names_it_first() {
        let started = json!({"type": "turn.started"});

        let mut translator = Translator::default();
        assert_that!(
            serialize_capture_events(
                &translator
                    .turn_began(&TurnId::new("tu"))
                    .into_iter()
                    .collect::<Vec<_>>()
            ),
            elements_are![eq(&started)]
        );
        assert_that!(
            translated_events(
                &mut translator,
                "turn/started",
                &turn_notification_params("tu", "inProgress")
            ),
            is_empty()
        );

        let mut translator = Translator::default();
        assert_that!(
            translated_events(
                &mut translator,
                "turn/started",
                &turn_notification_params("tu", "inProgress")
            ),
            elements_are![eq(&started)]
        );
        assert_that!(translator.turn_began(&TurnId::new("tu")), none());
        assert_that!(translator.turn_id().map(TurnId::as_str), some(eq("tu")));
    }

    /// Another turn's completion does not end this one.
    #[gtest]
    fn another_turns_completion_is_ignored() {
        let mut translator = Translator::default();
        translator.turn_began(&TurnId::new("tu-1"));
        let out = translator.translate_notification(
            "turn/completed",
            &turn_notification_params("tu-0", "completed"),
            false,
        );
        assert_that!(out, eq(&super::TranslatedNotification::default()));
    }

    /// Kinds and notifications `exec` does not report produce nothing; a method the pinned
    /// schema never had is drift, with its payload.
    #[gtest]
    fn what_exec_leaves_out_is_left_out_and_an_unknown_method_is_drift() {
        let mut translator = Translator::default();
        let hook =
            item_completed_params(&json!({"id": "i9", "type": "hookPrompt", "fragments": []}));
        assert_that!(
            translated_events(&mut translator, "item/completed", &hook),
            is_empty()
        );
        let diff = json!({"threadId": "th", "turnId": "tu", "diff": ""});
        assert_that!(
            translated_events(&mut translator, "turn/diff/updated", &diff),
            is_empty()
        );

        let novel = json!({"threadId": "th", "said": "something new"});
        let drift = translated_events(&mut translator, "thread/somethingNew", &novel);
        assert_that!(drift, len(eq(1)));
        assert_that!(drift[0]["type"], eq(&json!("agentmux.undecoded")));
        assert_that!(drift[0]["payload"], eq(&novel));
    }

    /// A value a newer codex sends that the pinned schema does not name is drift with its whole
    /// payload, as a payload that does not decode is, and a turn that ended on one still ends.
    #[gtest]
    fn a_value_the_pinned_schema_does_not_name_is_drift() {
        let mut translator = Translator::default();
        let command = item_completed_params(&json!({
            "id": "i3", "type": "commandExecution", "command": "ls", "cwd": "/work",
            "commandActions": [], "status": "paused",
        }));
        let novel_item =
            item_completed_params(&json!({"id": "i4", "type": "hologram", "beams": 3}));

        // Neither item is written as an `exec` item; each is drift that keeps what codex said.
        for params in [&command, &novel_item] {
            let drift = translated_events(&mut translator, "item/completed", params);
            assert_that!(drift, len(eq(1)));
            assert_that!(drift[0]["type"], eq(&json!("agentmux.undecoded")));
            assert_that!(drift[0]["payload"], eq(params));
        }

        // A turn that ended with a status nobody named is failed, and says why.
        let out = translator.translate_notification(
            "turn/completed",
            &turn_notification_params("tu", "suspended"),
            false,
        );
        assert_that!(out.turn_end, some(eq(TurnEndStatus::Failed)));
        assert_that!(
            serialize_capture_events(&out.events)
                .iter()
                .map(|event| event["type"].clone())
                .collect::<Vec<_>>(),
            elements_are![eq(&json!("agentmux.undecoded")), eq(&json!("turn.failed"))]
        );
    }

    /// A notification that no longer matches the generated types is drift that keeps its payload,
    /// and a reply inside it still survives.
    #[gtest]
    fn an_undecodable_notification_is_drift_and_keeps_its_reply() {
        let mut translator = Translator::default();
        // `completedAtMs` is required by the schema the types were generated from.
        let params = json!({"threadId": "th", "turnId": "tu",
            "item": {"id": "i1", "type": "agentMessage", "text": "STILL HERE"}});
        let out = translated_events(&mut translator, "item/completed", &params);
        assert_that!(
            out.iter()
                .filter_map(|event| event["type"].as_str().map(str::to_owned))
                .collect::<Vec<_>>(),
            elements_are![eq("agentmux.undecoded"), eq("item.completed")]
        );
        assert_that!(out[0]["payload"], eq(&params));
        assert_that!(out[1]["item"]["text"], eq(&json!("STILL HERE")));
        assert_that!(translator.closing_message(), some(eq("STILL HERE")));

        // A turn whose end cannot be read still ends.
        let ended =
            translator.translate_notification("turn/completed", &json!({"threadId": "th"}), false);
        assert_that!(ended.turn_end, some(eq(TurnEndStatus::Failed)));
    }
}
