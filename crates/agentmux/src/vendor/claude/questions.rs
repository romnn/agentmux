//! Claude's host control requests for clarifying questions.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::driver::mailbox::QuestionAnswer;
use crate::stream::ResolvedQuestion;
use crate::transcript::{QuestionPrompt, Turn};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prompt {
    question: String,
    #[serde(default)]
    multi_select: bool,
    options: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    label: String,
}

#[derive(Debug)]
pub(crate) struct Question {
    pub(crate) tool_use_id: String,
    input: Map<String, Value>,
    prompts: Vec<Prompt>,
}

impl Question {
    pub(crate) fn from_request(request: &Value) -> Option<Self> {
        if request.get("subtype")?.as_str()? != "can_use_tool"
            || request.get("tool_name")?.as_str()? != "AskUserQuestion"
        {
            return None;
        }
        let input = request.get("input")?.as_object()?;
        let prompts: Vec<Prompt> = Vec::deserialize(input.get("questions")?).ok()?;
        if prompts.is_empty() {
            return None;
        }
        Some(Self {
            tool_use_id: request.get("tool_use_id")?.as_str()?.to_owned(),
            input: input.clone(),
            prompts,
        })
    }

    pub(crate) fn prompts(&self) -> Vec<QuestionPrompt> {
        self.prompts
            .iter()
            .map(|prompt| QuestionPrompt {
                title: prompt.question.clone(),
                options: prompt
                    .options
                    .iter()
                    .map(|choice| choice.label.clone())
                    .collect(),
                multiple: prompt.multi_select,
            })
            .collect()
    }

    pub(crate) fn answer(&self, values: &[QuestionAnswer]) -> Option<Value> {
        if values.len() != self.prompts.len() {
            return None;
        }
        let mut answers = Map::new();
        for (prompt, value) in self.prompts.iter().zip(values) {
            let value = match (prompt.multi_select, value) {
                (false, QuestionAnswer::Text(text)) => text.clone(),
                (true, QuestionAnswer::Choices(choices)) => choices.join(", "),
                _ => return None,
            };
            answers.insert(prompt.question.clone(), value.into());
        }
        if answers.len() != values.len() {
            return None;
        }
        let mut input = self.input.clone();
        input.insert("answers".to_owned(), answers.into());
        Some(json!({"behavior": "allow", "updatedInput": input}))
    }
}

pub(crate) fn control_reply(id: &str, response: &Value) -> Value {
    json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": id, "response": response},
    })
}

pub(crate) fn decline(id: &str, message: &str) -> Value {
    control_reply(id, &json!({"behavior": "deny", "message": message}))
}

/// What Claude is told when the caller declines a question.
///
/// Claude ends its question tool with these words, which tells the caller's decline from the one
/// agentmux sends for a question nobody answered in time.
const DECLINED_BY_CALLER: &str = "The caller declined to answer.";

/// The reply that declines the question `id` for the caller.
pub(crate) fn decline_for_caller(id: &str) -> Value {
    decline(id, DECLINED_BY_CALLER)
}

/// A native tool call a user event resolved, whether with answers or a decline.
struct ToolResult<'a> {
    tool_use_id: &'a str,
    failed: bool,
    declined_by_caller: bool,
}

fn tool_results(line: &Value) -> impl Iterator<Item = ToolResult<'_>> {
    line.pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            if block.get("type")?.as_str()? != "tool_result" {
                return None;
            }
            Some(ToolResult {
                tool_use_id: block.get("tool_use_id")?.as_str()?,
                failed: block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
                declined_by_caller: block.get("content").and_then(Value::as_str)
                    == Some(DECLINED_BY_CALLER),
            })
        })
}

/// A result closes ordinary steering. The control channel can still serve background work
/// until the opted-in session state is idle. Older CLIs report only the result.
#[derive(Debug, Default)]
pub(crate) struct ControlLifetime {
    saw_result: bool,
    state: Option<SessionState>,
    closed: bool,
}

#[derive(Debug, Clone, Copy)]
enum SessionState {
    Busy,
    Idle,
}

impl ControlLifetime {
    pub(crate) fn observe(&mut self, event: &Value) {
        if self.closed {
            return;
        }
        let kind = event.get("type").and_then(Value::as_str);
        if kind == Some("result") {
            self.saw_result = true;
        }
        if kind == Some("system")
            && event.get("subtype").and_then(Value::as_str) == Some("session_state_changed")
        {
            match event.get("state").and_then(Value::as_str) {
                Some("running" | "requires_action") => self.state = Some(SessionState::Busy),
                Some("idle") => self.state = Some(SessionState::Idle),
                _ => {}
            }
        }
        self.closed = self.saw_result && !matches!(self.state, Some(SessionState::Busy));
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn saw_result(&self) -> bool {
        self.saw_result
    }
}

/// Match a question's host request to the tool result Claude writes into the capture.
#[derive(Default)]
pub(super) struct QuestionFold {
    pending: BTreeMap<String, String>,
    control: ControlLifetime,
}

impl QuestionFold {
    /// Take in one event, adding a question whose tool ended to `resolved`.
    pub(super) fn step(
        &mut self,
        turn: &mut Turn,
        event: &Value,
        resolved: &mut Vec<ResolvedQuestion>,
    ) {
        self.control.observe(event);
        if self.control.closed() {
            for id in std::mem::take(&mut self.pending).into_values() {
                turn.close_question(&id);
            }
        }
        let kind = event.get("type").and_then(Value::as_str);
        let id = event.get("request_id").and_then(Value::as_str);
        match (kind, id) {
            (Some("control_request"), Some(id)) => {
                if let Some(question) = event.get("request").and_then(Question::from_request) {
                    let prompts = question.prompts();
                    if self
                        .pending
                        .insert(question.tool_use_id, id.to_owned())
                        .is_none()
                    {
                        turn.record_questions(
                            prompts,
                            None,
                            (!self.control.closed()).then_some(id),
                        );
                    }
                }
            }
            (Some("control_cancel_request"), Some(id)) => {
                turn.close_question(id);
                self.pending.retain(|_, request| *request != id);
            }
            (Some("user"), _) => {
                for result in tool_results(event) {
                    let Some(request_id) = self.pending.remove(result.tool_use_id) else {
                        continue;
                    };
                    let answers = event.pointer("/tool_use_result/answers");
                    let declined = result.declined_by_caller.then(|| "declined".to_owned());
                    let was_open = match answers.map(Value::to_string).or(declined) {
                        Some(reply) => turn.record_reply(&request_id, |_| {
                            format!("Answer to delegate question: {reply}")
                        }),
                        None => turn.close_question(&request_id).is_some(),
                    };
                    if !was_open {
                        continue;
                    }
                    resolved.push(ResolvedQuestion {
                        request_id,
                        failed: result.failed,
                    });
                }
            }
            _ => {}
        }
    }
}
