//! ACP prompts that belong to one agentmux turn.

use std::collections::HashSet;
use std::io::Write;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    ContentBlock, PromptResponse, SessionUpdate, StopReason, ToolCallId, ToolCallStatus, ToolKind,
};
use tokio::time::Instant;

use super::{capture, record};
use crate::driver::RunningCommand;
use crate::driver::mailbox::{ClaimedSteer, Mailbox, SteerReply};

pub(super) type PromptResult = agent_client_protocol::Result<Box<PromptResponse>>;

enum Overlap {
    BothRunning,
    OriginalFinished(PromptResult),
    ReplacementFinished(Box<PromptResponse>),
}

struct Steer {
    prompt: u64,
    claim: ClaimedSteer,
    overlap: Overlap,
}

pub(super) struct Prompts {
    mailbox: Mailbox,
    active: u64,
    last: u64,
    pending: Option<Steer>,
}

impl Prompts {
    pub(super) fn new(mailbox: Mailbox) -> Self {
        Self {
            mailbox,
            active: 0,
            last: 0,
            pending: None,
        }
    }

    pub(super) fn next(&mut self) -> Option<(u64, String)> {
        if self.pending.is_some() {
            return None;
        }
        let claim = self.mailbox.claim_next()?;
        let Some(text) = claim.request.message().map(str::to_owned) else {
            self.reply(
                &claim,
                &SteerReply::Rejected {
                    reason: "agy expects an ordinary steer".into(),
                },
            );
            return None;
        };
        self.last += 1;
        self.pending = Some(Steer {
            prompt: self.last,
            claim,
            overlap: Overlap::BothRunning,
        });
        Some((self.last, text))
    }

    pub(super) fn observe(
        &mut self,
        update: &SessionUpdate,
        capture: &mut impl Write,
    ) -> agent_client_protocol::Result<()> {
        // Once the first prompt yields, new model activity belongs to the prompt that took over.
        // Old tool status updates can still arrive and do not establish that it started.
        if starts_prompt(update)
            && let Some(steer) = self
                .pending
                .take_if(|steer| matches!(steer.overlap, Overlap::OriginalFinished(_)))
        {
            self.accept(capture, &steer.claim)?;
            self.active = steer.prompt;
        }
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        prompt: u64,
        mut result: PromptResult,
        capture: &mut impl Write,
    ) -> agent_client_protocol::Result<Option<PromptResult>> {
        // Recorded as it arrives, so a response's usage never waits on the other prompt's.
        if let Ok(response) = &mut result
            && let Some(usage) = response.usage.take()
        {
            record(
                capture,
                &capture::Event::Spent {
                    usage: capture::prompt_usage(&usage),
                },
            )?;
        }
        if prompt == self.active {
            let Some(mut steer) = self.pending.take() else {
                return Ok(Some(result));
            };
            if let Overlap::ReplacementFinished(replacement) = steer.overlap {
                return Ok(Some(Ok(replacement)));
            }
            steer.overlap = Overlap::OriginalFinished(result);
            self.pending = Some(steer);
            return Ok(None);
        }
        let Some(mut steer) = self.pending.take_if(|steer| steer.prompt == prompt) else {
            return Ok(None);
        };
        // A replacement cancelled, or cut off by agy's exit, may have been taken before it ended.
        let unanswered = match &result {
            Ok(response) if response.stop_reason == StopReason::Refusal => {
                Some(SteerReply::Rejected {
                    reason: "agy refused the replacement prompt".to_owned(),
                })
            }
            Ok(response) if response.stop_reason == StopReason::Cancelled => {
                Some(SteerReply::Unconfirmed {
                    reason: "agy cancelled the replacement prompt".to_owned(),
                })
            }
            Ok(_) => None,
            Err(error) if agent_client_protocol::is_incoming_transport_closed(error) => {
                Some(SteerReply::Unconfirmed {
                    reason: error.to_string(),
                })
            }
            Err(error) => Some(SteerReply::Rejected {
                reason: error.to_string(),
            }),
        };
        if let Some(reply) = unanswered {
            self.reply(&steer.claim, &reply);
            return Ok(match steer.overlap {
                Overlap::OriginalFinished(original) => Some(original),
                _ => None,
            });
        }
        let response = result?;
        self.accept(capture, &steer.claim)?;
        if let Overlap::OriginalFinished(_) = steer.overlap {
            return Ok(Some(Ok(response)));
        }
        steer.overlap = Overlap::ReplacementFinished(response);
        self.pending = Some(steer);
        Ok(None)
    }

    fn accept(
        &self,
        output: &mut impl Write,
        claim: &ClaimedSteer,
    ) -> agent_client_protocol::Result<()> {
        if let Some(text) = claim.request.message() {
            record(
                output,
                &capture::Event::Steer {
                    text: text.to_owned(),
                },
            )?;
        }
        self.reply(claim, &SteerReply::Accepted);
        Ok(())
    }

    fn reply(&self, claim: &ClaimedSteer, reply: &SteerReply) {
        if let Err(error) = self.mailbox.write_reply(claim, reply) {
            tracing::warn!(%error, "cannot answer an agy steer");
        }
    }
}

fn starts_prompt(update: &SessionUpdate) -> bool {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(chunk) => {
                !chunk.text.trim().is_empty() && capture::terminal_warning(&chunk.text).is_none()
            }
            _ => true,
        },
        SessionUpdate::AgentThoughtChunk(_) | SessionUpdate::ToolCall(_) => true,
        _ => false,
    }
}

/// The commands agy runs during a turn, by tool call, as its updates have described them.
#[derive(Default)]
pub(super) struct Commands {
    calls: Vec<(ToolCallId, Call)>,
}

/// One tool call, as far as its updates have said.
#[derive(Default)]
struct Call {
    execute: bool,
    status: Option<ToolCallStatus>,
    label: Option<String>,
    command_line: Option<String>,
}

impl Commands {
    /// Take in a tool call or an update to one; agy sends each field when it changes.
    pub(super) fn observe(&mut self, update: &SessionUpdate) {
        let (id, kind, status, input) = match update {
            SessionUpdate::ToolCall(call) => (
                &call.tool_call_id,
                Some(call.kind),
                Some(call.status),
                call.raw_input.as_ref(),
            ),
            SessionUpdate::ToolCallUpdate(update) => (
                &update.tool_call_id,
                update.fields.kind,
                update.fields.status,
                update.fields.raw_input.as_ref(),
            ),
            _ => return,
        };
        if !self.calls.iter().any(|(known, _)| known == id) {
            self.calls.push((id.clone(), Call::default()));
        }
        let Some((_, command)) = self.calls.iter_mut().find(|(known, _)| known == id) else {
            return;
        };
        if let Some(kind) = kind {
            command.execute = kind == ToolKind::Execute;
        }
        if status.is_some() {
            command.status = status;
        }
        let text = |key: &str| {
            input
                .and_then(|input| input.get(key))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        command.command_line = text("CommandLine").or(command.command_line.take());
        command.label = text("toolSummary").or(command.label.take());
    }

    /// The commands agy had started, or was still asking leave to start, when it ended the turn.
    pub(super) fn still_running(&self) -> Vec<RunningCommand> {
        self.calls
            .iter()
            .filter(|(_, command)| command.execute)
            .filter_map(|(_, command)| {
                let started = match command.status? {
                    ToolCallStatus::InProgress => true,
                    ToolCallStatus::Pending => false,
                    _ => return None,
                };
                Some(RunningCommand {
                    label: command
                        .label
                        .clone()
                        .unwrap_or_else(|| "a command".to_owned()),
                    command_line: command.command_line.clone()?,
                    started,
                })
            })
            .collect()
    }
}

pub(super) struct Progress {
    last: Instant,
    tools: HashSet<ToolCallId>,
}

impl Progress {
    pub(super) fn new() -> Self {
        Self {
            last: Instant::now(),
            tools: HashSet::new(),
        }
    }

    pub(super) fn update(&mut self) {
        self.last = Instant::now();
    }

    pub(super) fn observe(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::ToolCall(tool) => self.tool(&tool.tool_call_id, tool.status),
            SessionUpdate::ToolCallUpdate(tool) => {
                if let Some(status) = tool.fields.status {
                    self.tool(&tool.tool_call_id, status);
                }
            }
            SessionUpdate::AgentMessageChunk(_) | SessionUpdate::AgentThoughtChunk(_) => {
                self.update();
            }
            _ => {}
        }
    }

    fn tool(&mut self, id: &ToolCallId, status: ToolCallStatus) {
        self.update();
        match status {
            ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                self.tools.insert(id.clone());
            }
            _ => {
                self.tools.remove(id);
            }
        }
    }

    pub(super) fn stalled(&self) -> bool {
        self.tools.is_empty() && self.last.elapsed() >= Duration::from_mins(15)
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{ToolCall, ToolCallUpdate, ToolCallUpdateFields};
    use googletest::prelude::*;

    use super::*;

    /// A command agy started stays running until an update says otherwise, as agy's updates
    /// merge into it; one only asked for is not started, and a finished one or a call that is no
    /// command is left out.
    #[gtest]
    fn the_commands_agy_left_running_are_those_its_updates_never_finished() {
        let mut commands = Commands::default();
        let input = |command: &str, label: &str| serde_json::json!({"CommandLine": command, "toolSummary": label, "IsDaemon": true});
        commands.observe(&SessionUpdate::ToolCall(
            ToolCall::new("tests", "cargo test")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Pending)
                .raw_input(input("cargo test", "Unit test execution")),
        ));
        commands.observe(&SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "tests",
            ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
        )));
        commands.observe(&SessionUpdate::ToolCall(
            ToolCall::new("build", "cargo build")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress)
                .raw_input(input("cargo build", "Package build")),
        ));
        commands.observe(&SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "build",
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        )));
        commands.observe(&SessionUpdate::ToolCall(
            ToolCall::new("server", "npm run dev")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Pending)
                .raw_input(input("npm run dev", "Dev server startup")),
        ));
        commands.observe(&SessionUpdate::ToolCall(
            ToolCall::new("read", "src/lib.rs")
                .kind(ToolKind::Read)
                .status(ToolCallStatus::InProgress),
        ));
        assert_that!(
            commands.still_running(),
            elements_are![
                eq(&RunningCommand {
                    label: "Unit test execution".to_owned(),
                    command_line: "cargo test".to_owned(),
                    started: true,
                }),
                eq(&RunningCommand {
                    label: "Dev server startup".to_owned(),
                    command_line: "npm run dev".to_owned(),
                    started: false,
                }),
            ]
        );
    }

    /// A reported tool pauses the inactivity timer until its terminal update.
    #[gtest]
    #[tokio::test(start_paused = true)]
    async fn a_long_running_tool_does_not_time_out_the_prompt() {
        let mut progress = Progress::new();
        let id = ToolCallId::new("shell");
        progress.observe(&SessionUpdate::ToolCall(
            ToolCall::new(id.clone(), "Build").status(ToolCallStatus::InProgress),
        ));
        tokio::time::advance(Duration::from_mins(30)).await;
        assert_that!(progress.stalled(), eq(false));
        progress.observe(&SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            id,
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        )));
        assert_that!(progress.stalled(), eq(false));
        tokio::time::advance(Duration::from_mins(15)).await;
        assert_that!(progress.stalled(), eq(true));
    }
}
