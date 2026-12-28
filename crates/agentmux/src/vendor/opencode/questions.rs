//! The native form produced by `OpenCode`'s question tool.

use chrono::DateTime;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::driver::mailbox::QuestionAnswer;
use crate::transcript::{QuestionPrompt, Turn};

#[derive(Debug, Deserialize)]
pub(super) struct QuestionForm {
    pub(super) id: String,
    fields: Vec<Field>,
}

#[derive(Debug, Deserialize)]
struct Field {
    key: String,
    description: String,
    #[serde(rename = "type")]
    kind: FieldKind,
    options: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FieldKind {
    String,
    Multiselect,
}

#[derive(Debug, Deserialize)]
struct Choice {
    label: String,
    value: String,
}

impl QuestionForm {
    pub(super) fn from_event(event: &Value) -> Option<Self> {
        let form = event.pointer("/data/form")?;
        if form.pointer("/metadata/kind")?.as_str()? != "question" {
            return None;
        }
        let decoded = Self::deserialize(form).ok()?;
        (!decoded.fields.is_empty() && form_id(event).is_some()).then_some(decoded)
    }

    pub(super) fn prompts(&self) -> Vec<QuestionPrompt> {
        self.fields
            .iter()
            .map(|field| QuestionPrompt {
                title: field.description.clone(),
                options: field
                    .options
                    .iter()
                    .map(|choice| choice.label.clone())
                    .collect(),
                multiple: matches!(field.kind, FieldKind::Multiselect),
            })
            .collect()
    }

    pub(super) fn answer(&self, answers: &[QuestionAnswer]) -> Option<Map<String, Value>> {
        if self.fields.len() != answers.len() {
            return None;
        }
        self.fields
            .iter()
            .zip(answers)
            .map(|(field, answer)| {
                let value = match (&field.kind, answer) {
                    (FieldKind::String, QuestionAnswer::Text(text)) => {
                        field.answer_value(text).into()
                    }
                    (FieldKind::Multiselect, QuestionAnswer::Choices(choices)) => Value::Array(
                        choices
                            .iter()
                            .map(|choice| field.answer_value(choice).into())
                            .collect(),
                    ),
                    _ => return None,
                };
                Some((field.key.clone(), value))
            })
            .collect()
    }
}

impl Field {
    fn answer_value<'a>(&'a self, label: &'a str) -> &'a str {
        self.options
            .iter()
            .find(|option| option.label == label)
            .map_or(label, |option| option.value.as_str())
    }
}

/// A form id suitable for the single path segment the reply endpoint takes.
pub(super) fn form_id(event: &Value) -> Option<&str> {
    let id = event.pointer("/data/form/id")?.as_str()?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(id)
}

pub(super) fn fold_open(turn: &mut Turn, event: &Value) {
    if let Some(form) = QuestionForm::from_event(event) {
        let asked_at = event
            .get("created")
            .and_then(Value::as_i64)
            .and_then(DateTime::from_timestamp_millis);
        turn.record_questions(form.prompts(), asked_at, Some(&form.id));
    }
}

/// The caller's decline of the form `id`, which opencode's own event does not tell from another.
pub(super) fn fold_declined(turn: &mut Turn, id: &str) {
    turn.record_reply(id, |_| "Answer to delegate question: declined".to_owned());
}

pub(super) fn fold_close(turn: &mut Turn, event: &Value) {
    let Some(id) = event.pointer("/data/id").and_then(Value::as_str) else {
        return;
    };
    match event.pointer("/data/answer") {
        Some(answer) => {
            turn.record_reply(id, |_| format!("Answer to delegate question: {answer}"));
        }
        None => {
            turn.close_question(id);
        }
    }
}
