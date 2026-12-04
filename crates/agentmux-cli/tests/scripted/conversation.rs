//! A conversation over several turns, which shows whether each turn reached the model with what
//! the model said before, and what a turn in progress was told.
//!
//! Each wire script reads a request's messages into [`Message`]s and renders [`answer`]'s
//! [`Answer`] in its own format: a text, or a harmless tool call that keeps the turn going.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Who said a message the model is shown: the user, the model, or a tool whose result it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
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

/// A question the model works on, a tool call at a time, until a steer tells it to stop.
pub const WORK: &str = "WORK QUESTION: keep working until told to stop.";

/// The steer that tells the model to stop working.
pub const STEER: &str = "STEER: stop working and say the steered answer.";

/// The answer once the model has been steered.
pub const STEERED_ANSWER: &str = "STEERED ANSWER";

/// A question whose answer the model holds until the test lets it go.
pub const HOLD: &str = "HOLD QUESTION: wait to be released.";

/// The answer to [`HOLD`] once released.
pub const HELD_ANSWER: &str = "HELD ANSWER";

/// A question the model starts on with a tool call, and then fails at its next call, once the test
/// lets that call go: a failure after the delegate did something, which leaves its session to
/// continue.
pub const FAIL: &str = "FAILING QUESTION: do something, wait to be released, then fail.";

/// What a consultation continued in a fresh session is asked to do.
pub const CONTINUE: &str =
    "CONTINUE QUESTION: read the old transcript and say the continued answer.";

/// The answer once the model has read the old transcript.
pub const CONTINUED_ANSWER: &str = "CONTINUED ANSWER";

/// What comes before the old transcript's path in a continuation's brief.
const TRANSCRIPT_LEAD: &str = "and decided, is at ";

/// How long the model takes over each tool call while it works, so a CLI does not spin through
/// many requests while a steer travels.
const WORK_PACE: Duration = Duration::from_millis(200);

/// How long a held answer waits for its release before it is given anyway, so a forgotten release
/// cannot hang a test.
const HOLD_LIMIT: Duration = Duration::from_secs(30);

/// What the model answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// A final text.
    Text(&'static str),
    /// A harmless tool call, which brings the CLI back with its result.
    KeepWorking,
    /// A call to read the file at this path.
    Read(String),
}

/// What the scripted model was asked, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// [`FIRST`].
    First,
    /// [`SECOND`], and whether the model was shown its first answer with it.
    Second { remembered: bool },
    /// [`WORK`], not yet steered.
    Working,
    /// [`WORK`] with [`STEER`] after it.
    Steered,
    /// [`HOLD`], answered once released.
    Held,
    /// [`FAIL`], answered with a tool call.
    Started,
    /// [`FAIL`] after its tool call, refused once released.
    Failed,
    /// [`CONTINUE`], answered with a read of the old transcript.
    Reading,
    /// [`CONTINUE`] with the read's result, and whether it held the first answer.
    Continued { read: bool },
    /// A request the script did not expect, answered with an error.
    Unexpected(String),
}

/// Lets the test hold the model's answers to [`HOLD`], see that one arrived, and let them go.
#[derive(Clone, Default)]
pub struct Gate(Arc<(Mutex<GateState>, Condvar)>);

#[derive(Default)]
struct GateState {
    /// How many held requests have arrived.
    arrived: usize,
    /// How many of them have been let go.
    released: usize,
    /// Whether a [`FAIL`] request has been held, which only the first is.
    failing: bool,
}

impl Gate {
    /// Count a held request in, then wait until it is let go or [`HOLD_LIMIT`] passes.
    fn hold(&self) {
        let (state, changed) = &*self.0;
        let Ok(mut state) = state.lock() else {
            return;
        };
        let this = state.arrived;
        state.arrived += 1;
        changed.notify_all();
        let _ = changed.wait_timeout_while(state, HOLD_LIMIT, |state| state.released <= this);
    }

    /// Hold the first [`FAIL`] request like any other; a CLI that retries the failure is answered
    /// at once.
    fn hold_first_failure(&self) {
        let first = self
            .0
            .0
            .lock()
            .is_ok_and(|mut state| !std::mem::replace(&mut state.failing, true));
        if first {
            self.hold();
        }
    }

    /// Wait up to `limit` for a held request that has not been let go, and say whether there is
    /// one.
    pub fn arrived(&self, limit: Duration) -> bool {
        let (state, changed) = &*self.0;
        let Ok(state) = state.lock() else {
            return false;
        };
        changed
            .wait_timeout_while(state, limit, |state| state.arrived <= state.released)
            .is_ok_and(|(state, _)| state.arrived > state.released)
    }

    /// Let every request held so far go.
    pub fn release(&self) {
        let (state, changed) = &*self.0;
        if let Ok(mut state) = state.lock() {
            state.released = state.arrived;
            changed.notify_all();
        }
    }
}

/// What the model answers a turn request that shows it `messages`, and what it heard; `None`
/// answers with an error.
///
/// The question is the latest user message that asks one, since a CLI may add notices of its own
/// as user messages after it; a request for [`WORK`] whose messages hold [`STEER`] anywhere is
/// steered, and one for [`HOLD`] waits on `gate`.
pub fn answer(messages: &[Message], gate: &Gate) -> (Heard, Option<Answer>) {
    let users = || {
        messages
            .iter()
            .filter(|(role, _)| *role == Role::User)
            .map(|(_, text)| text.as_str())
    };
    let asked = users().rev().find(|text| {
        [FIRST, SECOND, WORK, HOLD, FAIL, CONTINUE]
            .iter()
            .any(|q| text.contains(q))
    });
    match asked {
        Some(text) if text.contains(SECOND) => {
            let remembered = messages
                .iter()
                .any(|(role, text)| *role == Role::Assistant && text.contains(NONCE));
            (
                Heard::Second { remembered },
                Some(Answer::Text(SECOND_ANSWER)),
            )
        }
        Some(text) if text.contains(CONTINUE) => {
            let mut results = messages
                .iter()
                .filter(|(role, _)| *role == Role::Tool)
                .map(|(_, text)| text.as_str())
                .peekable();
            if results.peek().is_some() {
                let read = results.any(|text| text.contains(NONCE));
                return (
                    Heard::Continued { read },
                    Some(Answer::Text(CONTINUED_ANSWER)),
                );
            }
            // The brief names the old transcript's copy by its path.
            let path = text.split_once(TRANSCRIPT_LEAD).and_then(|(_, rest)| {
                rest.split_whitespace()
                    .next()
                    .map(|path| path.trim_end_matches('.').to_owned())
            });
            match path {
                Some(path) => (Heard::Reading, Some(Answer::Read(path))),
                None => (Heard::Unexpected(text.to_owned()), None),
            }
        }
        Some(text) if text.contains(FIRST) => (Heard::First, Some(Answer::Text(FIRST_ANSWER))),
        Some(text) if text.contains(WORK) => {
            if users().any(|text| text.contains(STEER)) {
                return (Heard::Steered, Some(Answer::Text(STEERED_ANSWER)));
            }
            std::thread::sleep(WORK_PACE);
            (Heard::Working, Some(Answer::KeepWorking))
        }
        Some(text) if text.contains(HOLD) => {
            gate.hold();
            (Heard::Held, Some(Answer::Text(HELD_ANSWER)))
        }
        Some(_) => {
            if messages.iter().all(|(role, _)| *role != Role::Tool) {
                return (Heard::Started, Some(Answer::KeepWorking));
            }
            gate.hold_first_failure();
            (Heard::Failed, None)
        }
        None => (Heard::Unexpected(format!("{messages:?}")), None),
    }
}
