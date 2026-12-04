//! A scripted `OpenAI` chat-completions endpoint, which opencode and pi call through a provider of
//! their configuration, and which has the delegate read one file.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use googletest::prelude::*;
use serde_json::{Value, json};

use super::conversation::{self, Answer, Gate, Heard, Message, Role};
use super::{Endpoint, Reply, Request};

/// The route an OpenAI-compatible client sends every model request to, below its `base_url`.
const COMPLETIONS_ROUTE: &str = "/v1/chat/completions";

/// The id of the one tool call the script makes.
const CALL_ID: &str = "call_probe";

/// The question a test asks, which the script answers with the read.
pub const QUESTION: &str = "READ THE PROBE and say what colour it is.";

/// What the file the delegate reads holds, which neither the question nor the call names.
pub const PROBE_TEXT: &str = "The colour of the probe is teal.";

/// Tools that run a command or write a file, which agentmux's read-only session must not offer.
const WRITING_TOOLS: [&str; 5] = ["bash", "shell", "edit", "write", "patch"];

/// What the scripted endpoint saw, in order, but for opencode's requests that offer no tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// The question, answered with a call to `read`.
    Question,
    /// What the read returned, answered with the final reply.
    ReadResult(String),
    /// A request the script did not expect, answered with an error.
    Unexpected(String),
    /// A turn request that offered a tool which runs a command or writes a file.
    Offered(String),
}

/// One streamed chat completion whose only choice says `delta`, then ends for `finish_reason`.
fn completion_events(delta: &Value, finish_reason: &str) -> String {
    let chunk = |delta: &Value, finish_reason: Option<&str>| {
        json!({"id": "chatcmpl-scripted", "object": "chat.completion.chunk", "created": 0,
        "model": "scripted-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        "usage": finish_reason.map(|_| json!({
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
        }))})
    };
    let events = [chunk(delta, None), chunk(&json!({}), Some(finish_reason))];
    let mut stream = events.iter().fold(String::new(), |mut stream, event| {
        let _ = write!(stream, "data: {event}\n\n");
        stream
    });
    stream.push_str("data: [DONE]\n\n");
    stream
}

/// A scripted chat-completions endpoint that answers the question with one `read` of `file`, a
/// path relative to the delegate's working directory, so the read also shows where it runs, and
/// what the read returned with `reply`.
pub fn completions(file: &Path, reply: &str) -> Result<Endpoint<Seen>> {
    let (file, reply) = (file.to_string_lossy().into_owned(), reply.to_owned());
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method != "POST" || path != COMPLETIONS_ROUTE {
                return (
                    Some(Seen::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            let offered: Vec<&str> = body
                .pointer("/tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
                .collect();
            if let Some(tool) = offered.iter().find(|tool| WRITING_TOOLS.contains(tool)) {
                return (Some(Seen::Offered((*tool).to_owned())), Reply::Refused);
            }
            if !offered.contains(&"read") {
                // A client asks for side answers, such as a title, without its tools.
                let text = json!({"role": "assistant", "content": "Probe"});
                return (None, Reply::Events(completion_events(&text, "stop")));
            }
            let (step, delta, finish_reason) = script(body, &file, &reply);
            (
                Some(step),
                delta.map_or(Reply::Refused, |delta| {
                    Reply::Events(completion_events(&delta, finish_reason))
                }),
            )
        },
        Seen::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// What a request offering `read` is answered with, and what it saw: the question gets the call,
/// the call's result gets the reply, and anything else gets no answer.
fn script(body: &Value, file: &str, reply: &str) -> (Seen, Option<Value>, &'static str) {
    let messages = body.pointer("/messages").cloned().unwrap_or_default();
    let result = messages.as_array().into_iter().flatten().find(|message| {
        message.get("role").and_then(Value::as_str) == Some("tool")
            && message.get("tool_call_id").and_then(Value::as_str) == Some(CALL_ID)
    });
    if let Some(result) = result {
        // Content is a string, or a list of text parts.
        let output = match result.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => String::new(),
        };
        let text = json!({"role": "assistant", "content": reply});
        return (Seen::ReadResult(output), Some(text), "stop");
    }
    if messages.to_string().contains(QUESTION) {
        let call = json!({"role": "assistant", "tool_calls": [{"index": 0, "id": CALL_ID,
            "type": "function", "function": {"name": "read",
                "arguments": json!({"path": file}).to_string()}}]});
        return (Seen::Question, Some(call), "tool_calls");
    }
    (Seen::Unexpected(messages.to_string()), None, "stop")
}

/// The user, assistant and tool messages a chat-completions request shows the model, in order.
fn messages(body: &Value) -> Vec<Message> {
    body.pointer("/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| {
            let role = match message.get("role").and_then(Value::as_str) {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                Some("tool") => Role::Tool,
                _ => return None,
            };
            // Content is a string, or a list of text parts.
            let text = match message.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect(),
                _ => String::new(),
            };
            Some((role, text))
        })
        .collect()
}

/// A scripted chat-completions endpoint that holds [`conversation`] with the delegate, whose held
/// answers wait on `gate`.
pub fn conversing(gate: Gate) -> Result<Endpoint<Heard>> {
    let calls = AtomicUsize::new(0);
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method != "POST" || path != COMPLETIONS_ROUTE {
                return (
                    Some(Heard::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            let offers_read = body
                .pointer("/tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|tool| tool.pointer("/function/name").and_then(Value::as_str) == Some("read"));
            if !offers_read {
                // A client asks for side answers, such as a title, without its tools.
                let text = json!({"role": "assistant", "content": "Probe"});
                return (None, Reply::Events(completion_events(&text, "stop")));
            }
            let (heard, answer) = conversation::answer(&messages(body), &gate);
            let reply = answer.map_or(Reply::Refused, |answer| match answer {
                Answer::Text(text) => {
                    let delta = json!({"role": "assistant", "content": text});
                    Reply::Events(completion_events(&delta, "stop"))
                }
                Answer::KeepWorking => {
                    let call = calls.fetch_add(1, Ordering::Relaxed);
                    let delta = json!({"role": "assistant", "tool_calls": [{"index": 0,
                        "id": format!("call_work_{call}"), "type": "function",
                        "function": {"name": "read",
                            "arguments": json!({"path": "notes.txt"}).to_string()}}]});
                    Reply::Events(completion_events(&delta, "tool_calls"))
                }
                Answer::Read(path) => {
                    let call = calls.fetch_add(1, Ordering::Relaxed);
                    let delta = json!({"role": "assistant", "tool_calls": [{"index": 0,
                        "id": format!("call_read_{call}"), "type": "function",
                        "function": {"name": "read",
                            "arguments": json!({"path": path}).to_string()}}]});
                    Reply::Events(completion_events(&delta, "tool_calls"))
                }
            });
            (Some(heard), reply)
        },
        Heard::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}
