//! The questions agy asks the client over ACP while a prompt runs, and the caller's answers.
//!
//! A form waits here with the responder that answers it, until the caller answers or declines it
//! through the mailbox, nobody has for [`QUESTION_REPLY_TIMEOUT`], or the turn is cancelled.
//! ACP confirms no response, and agy's tool ends the same way for an answer and a skipped question,
//! so an answer is accepted once it is written and recorded.
//!
//! agy 1.6.3 asks its Nth question as the property `qN`, a choice of numbered options, and takes
//! an answer in the caller's own words as `qN_other`.
//! It reads a `qN` that names no option as a skipped question, without an error, so an answer
//! has to go to the property that fits it.

use std::collections::BTreeMap;
use std::io::Write;

use agent_client_protocol::v1::Responder;
use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue, ElicitationMode, ElicitationPropertySchema,
    ElicitationScope, EnumOption, MultiSelectItems, SessionId, ToolCallId,
};
use tokio::time::Instant;

use super::{capture, record};
use crate::driver::QUESTION_REPLY_TIMEOUT;
use crate::driver::mailbox::{ClaimedSteer, Mailbox, QuestionAnswer, SteerReply, SteerRequest};
use crate::transcript::QuestionPrompt;

/// The questions waiting for the caller.
pub(super) struct Questions {
    mailbox: Mailbox,
    waiting: Vec<Waiting>,
    /// Whether the turn is being stopped, so that nobody is left to answer.
    stopping: bool,
}

struct Waiting {
    /// The id of agy's request, which a reply names.
    id: String,
    form: QuestionForm,
    responder: Responder<CreateElicitationResponse>,
    expires: Instant,
}

impl Questions {
    pub(super) fn new(mailbox: Mailbox) -> Self {
        Self {
            mailbox,
            waiting: Vec::new(),
            stopping: false,
        }
    }

    /// Record what agy asks, and keep it waiting if a caller can answer it: a form of its
    /// question tool, in the turn's own `session`.
    pub(super) fn ask(
        &mut self,
        request: Box<CreateElicitationRequest>,
        responder: Responder<CreateElicitationResponse>,
        session: &SessionId,
        capture: &mut impl Write,
    ) -> agent_client_protocol::Result<()> {
        let form = QuestionForm::from_request(&request)
            .filter(|form| !self.stopping && form.session == *session);
        let id = form.as_ref().map(|_| responder.id().to_string());
        record(
            capture,
            &capture::Event::Question {
                question: request,
                reply_id: id.clone(),
            },
        )?;
        match form.zip(id) {
            Some((form, id)) => self.waiting.push(Waiting {
                id,
                form,
                responder,
                expires: Instant::now() + QUESTION_REPLY_TIMEOUT,
            }),
            None => responder.respond(CreateElicitationResponse::new(if self.stopping {
                ElicitationAction::Cancel
            } else {
                ElicitationAction::Decline
            }))?,
        }
        Ok(())
    }

    /// Send agy the caller's answer to a waiting question, or its decline, and record an answer
    /// before saying that agy has it.
    pub(super) fn answer(
        &mut self,
        claim: &ClaimedSteer,
        capture: &mut impl Write,
    ) -> agent_client_protocol::Result<()> {
        let SteerRequest::Answer { reply } = &claim.request else {
            return Ok(());
        };
        let Some(index) = self
            .waiting
            .iter()
            .position(|question| Some(question.id.as_str()) == reply.request_id())
        else {
            self.reject(claim, "that question is no longer waiting");
            return Ok(());
        };
        let action = match &reply.answers {
            None => ElicitationAction::Decline,
            Some(answers) => {
                let content = self
                    .waiting
                    .get(index)
                    .and_then(|question| question.form.content(answers));
                let Some(content) = content else {
                    self.reject(
                        claim,
                        "supply one answer of the requested type per question",
                    );
                    return Ok(());
                };
                ElicitationAction::Accept(ElicitationAcceptAction::new().content(content))
            }
        };
        let question = self.waiting.remove(index);
        if let Err(error) = question
            .responder
            .respond(CreateElicitationResponse::new(action))
        {
            self.reject(claim, "agy closed its connection");
            return Err(error);
        }
        if let Some(answers) = &reply.answers {
            let words = in_words(&question.form, answers);
            record(
                capture,
                &capture::Event::Steer {
                    text: format!("Answer to delegate question: {words}"),
                    answers: Some(question.id),
                },
            )?;
        }
        self.reply(claim, &SteerReply::Accepted);
        Ok(())
    }

    fn reject(&self, claim: &ClaimedSteer, reason: &str) {
        self.reply(
            claim,
            &SteerReply::Rejected {
                reason: reason.to_owned(),
            },
        );
    }

    fn reply(&self, claim: &ClaimedSteer, reply: &SteerReply) {
        if let Err(error) = self.mailbox.write_reply(claim, reply) {
            tracing::warn!(%error, "cannot answer a reply to agy's question");
        }
    }

    /// Decline the questions nobody answered in time.
    pub(super) fn expire(&mut self) -> agent_client_protocol::Result<()> {
        let now = Instant::now();
        for question in self
            .waiting
            .extract_if(.., |question| now >= question.expires)
        {
            question
                .responder
                .respond(CreateElicitationResponse::new(ElicitationAction::Decline))?;
        }
        Ok(())
    }

    /// Cancel every question, and each that still comes: the turn is being stopped.
    pub(super) fn stop(&mut self) -> agent_client_protocol::Result<()> {
        self.stopping = true;
        for question in self.waiting.drain(..) {
            question
                .responder
                .respond(CreateElicitationResponse::new(ElicitationAction::Cancel))?;
        }
        Ok(())
    }
}

/// The questions of one `ask_question` call.
pub(super) struct QuestionForm {
    session: SessionId,
    /// The call, whose end closes the questions.
    pub(super) tool_call: ToolCallId,
    questions: Vec<Question>,
}

struct Question {
    number: u32,
    title: String,
    options: Vec<EnumOption>,
    multiple: bool,
}

impl QuestionForm {
    /// The questions `request` asks, or `None` for any other form.
    pub(super) fn from_request(request: &CreateElicitationRequest) -> Option<Self> {
        let ElicitationMode::Form(form) = &request.mode else {
            return None;
        };
        let ElicitationScope::Session(scope) = &form.scope else {
            return None;
        };
        let properties = &form.requested_schema.properties;
        let mut questions = Vec::new();
        for (key, property) in properties {
            if key.ends_with(OTHER) {
                continue;
            }
            let number = key.strip_prefix('q')?.parse().ok()?;
            properties.get(&other_key(number))?;
            let (title, options, multiple) = match property {
                ElicitationPropertySchema::String(choice) => {
                    (&choice.title, choice.one_of.clone()?, false)
                }
                ElicitationPropertySchema::Array(choices) => match &choices.items {
                    MultiSelectItems::Titled(items) => {
                        (&choices.title, items.options.clone(), true)
                    }
                    _ => return None,
                },
                _ => return None,
            };
            questions.push(Question {
                number,
                title: title.clone()?,
                options,
                multiple,
            });
        }
        // The properties come sorted by name, which puts the tenth question before the second.
        questions.sort_by_key(|question| question.number);
        (!questions.is_empty()).then_some(Self {
            session: scope.session_id.clone(),
            tool_call: scope.tool_call_id.clone()?,
            questions,
        })
    }

    pub(super) fn prompts(&self) -> Vec<QuestionPrompt> {
        self.questions
            .iter()
            .map(|question| QuestionPrompt {
                title: question.title.clone(),
                options: question
                    .options
                    .iter()
                    .map(|option| option.title.clone())
                    .collect(),
                multiple: question.multiple,
            })
            .collect()
    }

    /// The form's content for one answer per question, each of its question's kind, or `None`
    /// when `answers` are not that.
    pub(super) fn content(
        &self,
        answers: &[QuestionAnswer],
    ) -> Option<BTreeMap<String, ElicitationContentValue>> {
        if self.questions.len() != answers.len() {
            return None;
        }
        let mut content = BTreeMap::new();
        for (question, answer) in self.questions.iter().zip(answers) {
            let given = match (question.multiple, answer) {
                (false, QuestionAnswer::Text(text)) => std::slice::from_ref(text),
                (true, QuestionAnswer::Choices(choices)) => choices,
                _ => return None,
            };
            let mut chosen = Vec::new();
            let mut other = Vec::new();
            for text in given {
                match question.options.iter().find(|option| option.title == *text) {
                    Some(option) => chosen.push(option.value.clone()),
                    None => other.push(text.as_str()),
                }
            }
            let key = format!("q{}", question.number);
            if question.multiple {
                content.insert(key, ElicitationContentValue::StringArray(chosen));
            } else if let Some(option) = chosen.pop() {
                content.insert(key, option.into());
            }
            if !other.is_empty() {
                content.insert(other_key(question.number), other.join(", ").into());
            }
        }
        Some(content)
    }
}

/// `answers` as the transcript records them: each under its question's title.
fn in_words(form: &QuestionForm, answers: &[QuestionAnswer]) -> serde_json::Value {
    form.questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| {
            let answer = match answer {
                QuestionAnswer::Text(text) => text.as_str().into(),
                QuestionAnswer::Choices(choices) => choices.as_slice().into(),
            };
            (question.title.clone(), answer)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// What ends the name of the property that takes an answer in the caller's own words.
const OTHER: &str = "_other";

fn other_key(number: u32) -> String {
    format!("q{number}{OTHER}")
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::*;

    /// agy 1.6.3's request for two questions, with a tenth added.
    fn form() -> Result<QuestionForm> {
        let request = serde_json::from_str(indoc::indoc! {r#"
            {"sessionId":"s-1","toolCallId":"call-1","mode":"form","message":"The agent has 3 questions.",
             "requestedSchema":{"type":"object","properties":{
              "q1":{"type":"string","title":"Which direction?","oneOf":[{"const":"1","title":"(Recommended) Left"},{"const":"2","title":"Right"}]},
              "q1_other":{"type":"string","title":"Other","description":"Optional free-form answer to: Which direction?"},
              "q10":{"type":"string","title":"The tenth?","oneOf":[{"const":"1","title":"Yes"},{"const":"2","title":"No"}]},
              "q10_other":{"type":"string","title":"Other"},
              "q2":{"type":"array","title":"Which colors?","items":{"anyOf":[{"const":"1","title":"Red"},{"const":"2","title":"Green"},{"const":"3","title":"Blue"}]}},
              "q2_other":{"type":"string","title":"Other"}}}}
        "#})
        .or_fail()?;
        QuestionForm::from_request(&request).or_fail()
    }

    fn text(text: &str) -> QuestionAnswer {
        QuestionAnswer::Text(text.to_owned())
    }

    fn choices(choices: &[&str]) -> QuestionAnswer {
        QuestionAnswer::Choices(choices.iter().map(|&choice| choice.to_owned()).collect())
    }

    /// The questions keep agy's order, whatever order their properties arrive in.
    #[gtest]
    fn each_question_shows_its_own_title_and_options() -> Result<()> {
        let form = form()?;
        assert_that!(form.tool_call, eq(&ToolCallId::new("call-1")));
        let titles: Vec<String> = form
            .prompts()
            .into_iter()
            .map(|prompt| format!("{} {:?} {}", prompt.title, prompt.options, prompt.multiple))
            .collect();
        assert_that!(
            titles,
            elements_are![
                eq(r#"Which direction? ["(Recommended) Left", "Right"] false"#),
                eq(r#"Which colors? ["Red", "Green", "Blue"] true"#),
                eq(r#"The tenth? ["Yes", "No"] false"#),
            ]
        );
        Ok(())
    }

    /// An option goes by its id, and the caller's own words to the property that takes them,
    /// since agy reads anything else as a skipped question.
    #[gtest]
    fn an_answer_goes_to_the_property_that_fits_it() -> Result<()> {
        let content = form()?
            .content(&[
                text("Straight on"),
                choices(&["Blue", "Mauve", "Red"]),
                text("No"),
            ])
            .or_fail()?;
        assert_that!(
            serde_json::to_value(content).or_fail()?,
            eq(&serde_json::json!({
                "q1_other": "Straight on",
                "q2": ["3", "1"],
                "q2_other": "Mauve",
                "q10": "2",
            }))
        );
        Ok(())
    }

    /// Answers of the wrong number or kind are not sent.
    #[gtest]
    fn answers_that_do_not_fit_the_questions_are_refused() -> Result<()> {
        let form = form()?;
        assert_that!(form.content(&[text("Right")]), none());
        assert_that!(
            form.content(&[text("Right"), text("Red"), text("No")]),
            none()
        );
        Ok(())
    }
}
