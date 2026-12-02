//! Claude's host control requests for clarifying questions.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::driver::mailbox::QuestionAnswer;
use crate::transcript::{Message, QuestionPrompt, Turn};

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

/// Native tool calls resolved by a user event, whether with answers or a decline.
pub(crate) fn tool_results(line: &Value) -> impl Iterator<Item = (&str, bool)> {
    line.pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            if block.get("type")?.as_str()? != "tool_result" {
                return None;
            }
            let id = block.get("tool_use_id")?.as_str()?;
            let failed = block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or_default();
            Some((id, failed))
        })
}

/// Match a question's host request to the tool result Claude writes into the capture.
#[derive(Default)]
pub(super) struct QuestionFold {
    pending: BTreeMap<String, String>,
}

impl QuestionFold {
    pub(super) fn step(&mut self, turn: &mut Turn, event: &Value) {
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
                        turn.record_questions(prompts, None, Some(id));
                    }
                }
            }
            (Some("control_cancel_request"), Some(id)) => {
                turn.close_question(id);
                self.pending.retain(|_, request| *request != id);
            }
            (Some("user"), _) if event.get("parent_tool_use_id").is_none_or(Value::is_null) => {
                for (id, _) in tool_results(event) {
                    if let Some(request) = self.pending.remove(id)
                        && turn.close_question(&request)
                        && let Some(answers) = event.pointer("/tool_use_result/answers")
                    {
                        turn.questions_before_last_steer = Some(turn.delegate_questions.len());
                        turn.messages.push(Message::steer(format!(
                            "Answer to delegate question: {answers}"
                        )));
                    }
                }
            }
            _ => {}
        }
    }
}
