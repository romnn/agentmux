//! The dialogs pi's extensions open, and which of them the caller can answer.
//!
//! pi's request says nothing of what a dialog is for, so one that asks about the work looks like a
//! guard's that asks for permission.
//! An extension marks a dialog of the first kind by beginning its title with [`MARKER`].

use std::time::Duration;

use serde::Deserialize;

use crate::driver::QUESTION_REPLY_TIMEOUT;
use crate::driver::mailbox::QuestionAnswer;
use crate::transcript::QuestionPrompt;

/// What an extension begins the title of a dialog with to have the caller asked.
const MARKER: &str = "[agentmux:question] ";

/// One `extension_ui_request` that opens a dialog, or a notice, which has a method of its own.
#[derive(Debug, Deserialize)]
pub(super) struct Dialog {
    #[serde(default)]
    pub(super) id: String,
    pub(super) method: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    placeholder: Option<String>,
    /// The text an `editor` opens with, which the answer replaces.
    #[serde(default)]
    prefill: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    /// How many milliseconds pi waits before it gives the extension no answer; it waits forever at
    /// zero.
    #[serde(default)]
    timeout: Option<f64>,
}

/// Whether an `extension_ui_request` by `method` waits for an answer.
pub(super) fn waits(method: &str) -> bool {
    matches!(method, "select" | "confirm" | "input" | "editor")
}

impl Dialog {
    /// Whether the extension asks for the caller's answer.
    ///
    /// Never a `confirm`, which is what a guard opens; an extension can offer a yes and a no in a
    /// `select`.
    pub(super) fn asks_the_caller(&self) -> bool {
        let marked = self
            .title
            .as_ref()
            .is_some_and(|title| title.starts_with(MARKER));
        marked && matches!(self.method.as_str(), "select" | "input" | "editor")
    }

    /// How long the caller has to answer: as long as for any delegate's question, or until pi stops
    /// waiting, which it does without a word.
    pub(super) fn patience(&self) -> Duration {
        self.timeout
            .filter(|&milliseconds| milliseconds > 0.0)
            .and_then(|milliseconds| Duration::try_from_secs_f64(milliseconds / 1000.0).ok())
            .map_or(QUESTION_REPLY_TIMEOUT, |own| {
                own.min(QUESTION_REPLY_TIMEOUT)
            })
    }

    /// The `value` pi is sent for `answers`, or why they do not answer this dialog.
    ///
    /// pi hands the extension whatever it is sent, also for a `select`, whose own dialog could
    /// never return anything but one of its options.
    pub(super) fn value<'a>(&self, answers: &'a [QuestionAnswer]) -> Result<&'a str, &'static str> {
        let [QuestionAnswer::Text(value)] = answers else {
            return Err("supply one answer, as text");
        };
        if self.method == "select" && !self.options.contains(value) {
            return Err("answer with one of the options, exactly as it is shown");
        }
        Ok(value)
    }

    /// The dialog as the transcript shows one that was declined: what it asks, and its options.
    pub(super) fn prompt(self) -> QuestionPrompt {
        let asked = [self.title, self.message].into_iter().flatten();
        let mut options = self.options;
        if self.method == "confirm" {
            options.extend(["Yes".to_owned(), "No".to_owned()]);
        }
        QuestionPrompt {
            title: asked.collect::<Vec<_>>().join(": "),
            options,
            multiple: false,
        }
    }

    /// The dialog as the caller is asked it: without the mark, and with what it holds beside its
    /// question, such as the text an `editor` is about.
    pub(super) fn question(mut self) -> QuestionPrompt {
        self.title = self.title.map(|title| {
            let unmarked = title.strip_prefix(MARKER).map(str::to_owned);
            unmarked.unwrap_or(title)
        });
        let beside = [self.placeholder.take(), self.prefill.take()];
        let prompt = self.prompt();
        let shown = std::iter::once(prompt.title).chain(beside.into_iter().flatten());
        QuestionPrompt {
            title: shown.collect::<Vec<_>>().join("\n\n"),
            ..prompt
        }
    }
}
