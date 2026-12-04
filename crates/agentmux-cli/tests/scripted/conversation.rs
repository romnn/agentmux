//! A text-only conversation over several turns, which shows whether each turn reached the model
//! with what the model said before.
//!
//! Each wire script reads a request's messages into [`Message`]s and renders [`answer`]'s reply in
//! its own format.

/// Who said a message the model is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One message of the conversation a request shows the model.
pub type Message = (Role, String);

/// The first question a test asks.
pub const FIRST: &str = "FIRST QUESTION: say the first answer.";

/// The first answer, whose nonce only the model says, so a later request that holds it shows the
/// model its own earlier reply.
pub const FIRST_ANSWER: &str = "FIRST ANSWER nonce-7f3a";

/// The nonce of [`FIRST_ANSWER`].
const NONCE: &str = "nonce-7f3a";

/// The follow-up a test asks.
pub const SECOND: &str = "SECOND QUESTION: say the second answer.";

/// The answer to [`SECOND`].
pub const SECOND_ANSWER: &str = "SECOND ANSWER";

/// What the scripted model was asked, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// [`FIRST`].
    First,
    /// [`SECOND`], and whether the model was shown its first answer with it.
    Second { remembered: bool },
    /// A request the script did not expect, answered with an error.
    Unexpected(String),
}

/// What the model answers a turn request that shows it `messages`, and what it heard; `None`
/// answers with an error.
///
/// The question is the latest user message that asks one, since a CLI may add notices of its own
/// as user messages after it.
pub fn answer(messages: &[Message]) -> (Heard, Option<&'static str>) {
    let asked = messages
        .iter()
        .rev()
        .filter(|(role, _)| *role == Role::User)
        .map(|(_, text)| text.as_str())
        .find(|text| text.contains(FIRST) || text.contains(SECOND));
    match asked {
        Some(text) if text.contains(SECOND) => {
            let remembered = messages
                .iter()
                .any(|(role, text)| *role == Role::Assistant && text.contains(NONCE));
            (Heard::Second { remembered }, Some(SECOND_ANSWER))
        }
        Some(_) => (Heard::First, Some(FIRST_ANSWER)),
        None => (Heard::Unexpected(format!("{messages:?}")), None),
    }
}
