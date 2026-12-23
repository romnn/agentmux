//! ACP prompts that belong to one agentmux turn.

use std::io::Write;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    ContentBlock, PromptResponse, SessionUpdate, StopReason, ToolCallId, ToolCallStatus, ToolKind,
};
use tokio::time::Instant;

use super::{capture, record};
use crate::driver::RunningCommand;
use crate::driver::mailbox::{ClaimedSteer, Mailbox, SteerReply};
use crate::left_running::bounded_name;
use crate::vendor::agy::fold::VERIFICATION_REQUIRED;

pub(super) type PromptResult = agent_client_protocol::Result<Box<PromptResponse>>;

/// How a prompt ended.
pub(super) struct Ended {
    pub(super) result: PromptResult,
    /// The terminal error that was the last agy said or did for it.
    pub(super) warning: Option<String>,
}

enum Overlap {
    BothRunning,
    OriginalFinished(Ended),
    /// Without a warning: while both prompts ran, nothing says which of them agy gave one for.
    ReplacementFinished(PromptResult),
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
    /// What agy has said for the prompt under way since it last began a tool call.
    said: String,
}

impl Prompts {
    pub(super) fn new(mailbox: Mailbox) -> Self {
        Self {
            mailbox,
            active: 0,
            last: 0,
            pending: None,
            said: String::new(),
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
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let ContentBlock::Text(chunk) = &chunk.content {
                    self.said.push_str(&chunk.text);
                }
            }
            SessionUpdate::ToolCall(_) => self.said.clear(),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        prompt: u64,
        mut result: PromptResult,
        capture: &mut impl Write,
    ) -> agent_client_protocol::Result<Option<Ended>> {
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
        let warning = terminal_warning(&self.said).map(str::to_owned);
        if prompt == self.active {
            let Some(mut steer) = self.pending.take() else {
                return Ok(Some(Ended { result, warning }));
            };
            if let Overlap::ReplacementFinished(replacement) = steer.overlap {
                return Ok(Some(Ended {
                    result: replacement,
                    warning: None,
                }));
            }
            steer.overlap = Overlap::OriginalFinished(Ended { result, warning });
            self.pending = Some(steer);
            self.said.clear();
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
        self.accept(capture, &steer.claim)?;
        if let Overlap::OriginalFinished(_) = steer.overlap {
            return Ok(Some(Ended { result, warning }));
        }
        steer.overlap = Overlap::ReplacementFinished(result);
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
                !chunk.text.trim().is_empty() && terminal_warning(&chunk.text).is_none()
            }
            _ => true,
        },
        SessionUpdate::AgentThoughtChunk(_) | SessionUpdate::ToolCall(_) => true,
        _ => false,
    }
}

/// The terminal error `text` ends in, which agy sends as a message before an ordinary `end_turn`.
fn terminal_warning(text: &str) -> Option<&str> {
    let line = text.trim().lines().next_back()?.trim();
    let warning = line.strip_prefix('⚠')?.trim_start();
    let known = [
        "Individual quota reached.",
        "RESOURCE_EXHAUSTED (code 429):",
        "agent executor error:",
        "UNAUTHENTICATED (code 401):",
        "NOT_FOUND (code 404):",
        "DEADLINE_EXCEEDED (code 504):",
        "There was a network issue connecting to the server, please try again.",
    ];
    let ended =
        warning == VERIFICATION_REQUIRED || known.iter().any(|prefix| warning.starts_with(prefix));
    ended.then_some(line)
}

/// How long agy may make no progress with no tool call open.
const SILENCE_LIMIT: Duration = Duration::from_mins(15);

/// How long agy may make no progress with a tool call open.
///
/// A long build says nothing until it ends, and agy can lose the update that says it did, after
/// which nothing tells the two apart but time.
const TOOL_SILENCE_LIMIT: Duration = Duration::from_hours(2);

pub(super) struct Progress {
    last: Instant,
    /// The tool calls agy has not finished, in the order it began them.
    tools: Vec<(ToolCallId, ActiveCall)>,
}

/// A tool call agy has not finished, as its updates have described it so far; agy sends each
/// field when it changes.
#[derive(Default)]
struct ActiveCall {
    started: bool,
    execute: bool,
    label: Option<String>,
    command_line: Option<String>,
}

impl Progress {
    pub(super) fn new() -> Self {
        Self {
            last: Instant::now(),
            tools: Vec::new(),
        }
    }

    pub(super) fn update(&mut self) {
        self.last = Instant::now();
    }

    pub(super) fn observe(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::ToolCall(tool) => self.tool(
                &tool.tool_call_id,
                Some(tool.status),
                Some(tool.kind),
                tool.raw_input.as_ref(),
            ),
            SessionUpdate::ToolCallUpdate(tool) => self.tool(
                &tool.tool_call_id,
                tool.fields.status,
                tool.fields.kind,
                tool.fields.raw_input.as_ref(),
            ),
            SessionUpdate::AgentMessageChunk(_) | SessionUpdate::AgentThoughtChunk(_) => {
                self.update();
            }
            _ => {}
        }
    }

    fn tool(
        &mut self,
        id: &ToolCallId,
        status: Option<ToolCallStatus>,
        kind: Option<ToolKind>,
        input: Option<&serde_json::Value>,
    ) {
        self.update();
        let known = self.tools.iter().position(|(active, _)| active == id);
        let index = match (status, known) {
            (Some(ToolCallStatus::Pending | ToolCallStatus::InProgress), None) => {
                self.tools.push((id.clone(), ActiveCall::default()));
                self.tools.len().saturating_sub(1)
            }
            (Some(ToolCallStatus::Pending | ToolCallStatus::InProgress) | None, Some(index)) => {
                index
            }
            (Some(_), Some(index)) => {
                self.tools.remove(index);
                return;
            }
            (_, None) => return,
        };
        let Some((_, call)) = self.tools.get_mut(index) else {
            return;
        };
        if let Some(status) = status {
            call.started = status == ToolCallStatus::InProgress;
        }
        if let Some(kind) = kind {
            call.execute = kind == ToolKind::Execute;
        }
        let text = |key: &str| {
            input
                .and_then(|input| input.get(key))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        call.command_line = text("CommandLine").or(call.command_line.take());
        call.label = text("toolSummary").or(call.label.take());
    }

    /// The failure of a turn on which agy has made no progress for as long as it may.
    pub(super) fn stalled(&self) -> Option<capture::Event> {
        let open = self.tools.first();
        let limit = if open.is_some() {
            TOOL_SILENCE_LIMIT
        } else {
            SILENCE_LIMIT
        };
        (self.last.elapsed() >= limit).then(|| capture::Event::Failed {
            detail: format!(
                "agy made no progress for {} minutes and never ended the turn",
                limit.as_secs() / 60
            ),
            open_call: open.map(|(id, call)| bounded_name(call.label.as_deref().unwrap_or(&id.0))),
        })
    }

    /// The commands agy had started, or was still asking leave to start, when it ended the turn.
    pub(super) fn still_running(&self) -> Vec<RunningCommand> {
        self.tools
            .iter()
            .filter(|(_, call)| call.execute)
            .filter_map(|(_, call)| {
                Some(RunningCommand {
                    label: bounded_name(call.label.as_deref().unwrap_or("a command")),
                    command_line: call.command_line.clone()?,
                    started: call.started,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{
        ContentChunk, ToolCall, ToolCallUpdate, ToolCallUpdateFields,
    };
    use googletest::prelude::*;

    use super::*;

    const WARNING: &str = "\n⚠ Verification Required\n";

    fn says(text: &str) -> SessionUpdate {
        SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into()))
    }

    fn calls_a_tool() -> SessionUpdate {
        SessionUpdate::ToolCall(ToolCall::new("call", "Read"))
    }

    fn a_tool_failed() -> SessionUpdate {
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "call",
            ToolCallUpdateFields::new().status(ToolCallStatus::Failed),
        ))
    }

    fn stops(reason: StopReason) -> Box<PromptResponse> {
        Box::new(PromptResponse::new(reason))
    }

    /// The warning a steered turn ends with, where agy did `original` before its first prompt
    /// ended and `replacement` before the steer's, which stopped for `reason`.
    fn warning_of_a_steered_turn(
        original: &[SessionUpdate],
        replacement: &[SessionUpdate],
        reason: StopReason,
    ) -> Result<Option<String>> {
        let dir = tempfile::tempdir().or_fail()?;
        let mailbox = Mailbox::new(dir.path());
        mailbox.submit("Change direction.").or_fail()?;
        let mut prompts = Prompts::new(mailbox);
        let (steer, _) = prompts.next().or_fail()?;
        let mut capture = Vec::new();
        for update in original {
            prompts.observe(update, &mut capture).or_fail()?;
        }
        let first = prompts.finish(0, Ok(stops(StopReason::EndTurn)), &mut capture);
        verify_that!(first.or_fail()?.is_none(), eq(true))?;
        for update in replacement {
            prompts.observe(update, &mut capture).or_fail()?;
        }
        // Work the replacement took up makes it the active prompt, which ends the turn.
        let ended = prompts.finish(steer, Ok(stops(reason)), &mut capture);
        Ok(ended.or_fail()?.or_fail()?.warning)
    }

    /// A warning fails the prompt agy gave it for, and no other: what a steered turn ends with is
    /// the last word of the prompt whose result it takes.
    #[gtest]
    fn a_warning_belongs_to_the_prompt_agy_gave_it_for() -> Result<()> {
        let end = StopReason::EndTurn;

        // The replacement's own, also with a tool of the first prompt failing late
        expect_that!(
            warning_of_a_steered_turn(&[], &[says(WARNING)], end)?,
            some(eq("⚠ Verification Required"))
        );
        expect_that!(
            warning_of_a_steered_turn(&[], &[says(WARNING), a_tool_failed()], end)?,
            some(eq("⚠ Verification Required"))
        );
        // The first prompt's, which a replacement that worked, or said nothing, does not inherit
        for replacement in [vec![], vec![says("Done.")], vec![calls_a_tool()]] {
            expect_that!(
                warning_of_a_steered_turn(&[says(WARNING)], &replacement, end)?,
                none()
            );
        }
        // One agy went on from
        expect_that!(
            warning_of_a_steered_turn(&[], &[says(WARNING), calls_a_tool()], end)?,
            none()
        );
        // The first prompt's again, once agy refused the replacement
        expect_that!(
            warning_of_a_steered_turn(&[says(WARNING)], &[], StopReason::Refusal)?,
            some(eq("⚠ Verification Required"))
        );
        Ok(())
    }

    /// Only agy's own errors are terminal warnings, and the verification one only whole: an
    /// answer that ends on words like it is still an answer.
    #[gtest]
    fn an_answer_that_ends_like_a_warning_is_none() {
        expect_that!(
            terminal_warning(indoc::indoc! {"
                Working

                ⚠ agent executor error: broken
            "}),
            some(eq("⚠ agent executor error: broken"))
        );
        expect_that!(
            terminal_warning(indoc::indoc! {"
                The banner reads:

                ⚠ Verification Required for new accounts
            "}),
            none()
        );
        expect_that!(terminal_warning("⚠ Mind the gap"), none());
    }

    /// A command agy started stays running until an update says otherwise, as agy's updates
    /// merge into it; one only asked for is not started, and a finished one or a call that is no
    /// command is left out.
    #[gtest]
    fn the_commands_agy_left_running_are_those_its_updates_never_finished() {
        let mut commands = Progress::new();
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

    /// A prompt agy goes silent on is given up after a quarter of an hour, and one with a tool call
    /// open after two hours, counted from the last progress of any kind, and the reason names the
    /// call.
    #[gtest]
    #[tokio::test(start_paused = true)]
    async fn a_silent_prompt_is_given_up_later_with_a_tool_call_open() {
        let stalled = |progress: &Progress| match progress.stalled()? {
            capture::Event::Failed { detail, open_call } => Some((detail, open_call)),
            _ => None,
        };
        let mut progress = Progress::new();
        let id = ToolCallId::new("shell");
        let update = |fields| {
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(ToolCallId::new("shell"), fields))
        };
        progress.observe(&SessionUpdate::ToolCall(
            ToolCall::new(id, "cargo build")
                .status(ToolCallStatus::InProgress)
                .raw_input(serde_json::json!({"toolSummary": "Build package"})),
        ));
        tokio::time::advance(Duration::from_mins(119)).await;
        assert_that!(progress.stalled().is_none(), eq(true));

        // Output that comes without a status is progress too.
        progress.observe(&update(
            ToolCallUpdateFields::new().content(vec!["Compiling".into()]),
        ));
        tokio::time::advance(Duration::from_mins(119)).await;
        assert_that!(progress.stalled().is_none(), eq(true));
        tokio::time::advance(Duration::from_mins(1)).await;
        assert_that!(
            stalled(&progress),
            some(eq(&(
                "agy made no progress for 120 minutes and never ended the turn".to_owned(),
                Some("Build package".to_owned())
            )))
        );

        // Once it has finished, the shorter limit holds.
        progress.observe(&update(
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        ));
        tokio::time::advance(Duration::from_mins(14)).await;
        assert_that!(progress.stalled().is_none(), eq(true));
        tokio::time::advance(Duration::from_mins(1)).await;
        assert_that!(
            stalled(&progress),
            some(eq(&(
                "agy made no progress for 15 minutes and never ended the turn".to_owned(),
                None
            )))
        );
    }
}
