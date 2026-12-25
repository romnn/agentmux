//! What the transcript says of the child agents a delegate starts.
//!
//! A parent's own stream names each child, what it was asked, and what it handed back, which is
//! all of a child's work the parent's answer can rest on.
//! What a child says on the way stays in the capture (ADR 0074).

use std::collections::BTreeMap;

use crate::transcript::{Message, Turn};

/// How much of a child's task a note shows, in characters.
const TASK_SHOWN: usize = 300;

/// How much of a child's report a note shows, in characters.
const REPORT_SHOWN: usize = 2_000;

/// The child agents one turn has heard of, by the id the CLI gives each.
#[derive(Debug, Default)]
pub(crate) struct ChildAgents(BTreeMap<String, Child>);

#[derive(Debug)]
struct Child {
    /// Its position among the turn's child agents, counted from 1.
    number: usize,
    /// What the transcript last said of how it ended, which a CLI can report more than once.
    ended: Option<String>,
}

impl ChildAgents {
    /// Note in `turn` that the child `id` was started, to do `task`.
    pub(crate) fn started(&mut self, turn: &mut Turn, id: &str, task: &str) {
        let number = self.child(id).number;
        note(turn, number, "started", &clipped(task, TASK_SHOWN));
    }

    /// Note in `turn` that the child `id` ended as `how`, such as `completed`, with its `report`.
    pub(crate) fn ended(&mut self, turn: &mut Turn, id: &str, how: &str, report: &str) {
        let child = self.child(id);
        let ended = format!("{how}: {report}");
        if child.ended.as_ref() != Some(&ended) {
            child.ended = Some(ended);
            note(turn, child.number, how, &clipped(report, REPORT_SHOWN));
        }
    }

    /// Whether the turn has heard of the child `id`.
    pub(crate) fn knows(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// The child `id`, which an earlier turn may have started.
    fn child(&mut self, id: &str) -> &mut Child {
        let number = self.0.len().saturating_add(1);
        self.0.entry(id.to_owned()).or_insert(Child {
            number,
            ended: None,
        })
    }
}

fn note(turn: &mut Turn, number: usize, what: &str, text: &str) {
    let text = if text.is_empty() {
        format!("child agent {number} {what}")
    } else {
        format!("child agent {number} {what}: {text}")
    };
    turn.messages.push(Message::synthetic(text));
}

/// `text`, or its first `max` characters and where the rest is.
fn clipped(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((end, _)) => {
            let shown = text.get(..end).unwrap_or(text);
            format!("{shown}… (the rest is in the turn's events.jsonl)")
        }
    }
}
