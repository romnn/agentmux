//! Questions headless agy writes to its session transcript but omits from stdout.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::delegate::SessionRef;
use crate::stream::complete_lines;
use crate::transcript::{QuestionPrompt, Turn};

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct QuestionBatch {
    asked_at: Option<DateTime<Utc>>,
    prompts: Vec<QuestionPrompt>,
}

#[derive(Deserialize)]
struct TranscriptStep {
    step_index: u64,
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Deserialize)]
struct ToolCall {
    name: String,
    args: Value,
}

#[derive(Deserialize)]
struct Prompt {
    question: String,
    options: Vec<String>,
}

/// Read only planner steps seen in this turn's capture, even when the log holds a resumed session.
pub(crate) fn read(config_dir: &Path, session: &SessionRef, events: &str) -> Vec<QuestionBatch> {
    let Ok(id) = Uuid::try_parse(session.as_str()) else {
        return Vec::new();
    };
    let steps: BTreeSet<u64> = complete_lines(events)
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|event| {
            let step = event.get("step_update")?;
            if step.get("step_type")?.as_str()? != "agent_response"
                || step.get("state")?.as_str()? != "DONE"
            {
                return None;
            }
            step.get("step_index")?.as_u64()
        })
        .collect();
    if steps.is_empty() {
        return Vec::new();
    }
    let path = config_dir
        .join("brain")
        .join(id.to_string())
        .join(".system_generated/logs/transcript.jsonl");
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<TranscriptStep>(&line).ok())
        .filter(|step| steps.contains(&step.step_index))
        .flat_map(|step| {
            step.tool_calls.into_iter().filter_map(move |call| {
                if call.name != "ask_question" {
                    return None;
                }
                let questions = call.args.get("questions")?;
                let prompts: Vec<Prompt> = match questions.as_str() {
                    Some(encoded) => serde_json::from_str(encoded).ok()?,
                    None => Vec::deserialize(questions).ok()?,
                };
                Some(QuestionBatch {
                    asked_at: step.created_at,
                    prompts: prompts
                        .into_iter()
                        .map(|prompt| QuestionPrompt {
                            title: prompt.question,
                            options: prompt.options,
                            multiple: false,
                        })
                        .collect(),
                })
            })
        })
        .collect()
}

pub(crate) fn record(turn: &mut Turn, questions: Vec<QuestionBatch>) {
    for batch in questions {
        turn.record_settlement_questions(batch.prompts, batch.asked_at);
    }
}
