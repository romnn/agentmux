//! A Claude turn's input, held by the turn's supervisor: the question, and then each steer,
//! written to Claude's stdin as stream-json lines.
//!
//! The supervisor makes the pipe before it starts Claude, keeps the write end, and steps this from
//! its watch loop, which looks for a cancellation and for Claude's exit between steps:
//!
//! 1. A line the writer finished with is collected, and a steer it could not write is rejected.
//! 2. Read completed capture lines, including any questions Claude asks.
//! 3. Service control requests before ordinary steers. Close input when the session is idle after
//!    its result, or at the result when Claude reports no session state.
//!
//! The writer is a thread of its own, which writes one line at a time, so a Claude that stops
//! reading its input never keeps the supervisor from seeing a cancellation or Claude's exit.
//! Closing the input drops the channel to the writer, which drops the pipe once the line in
//! progress is through, and Claude reads the end of its input.
//!
//! Nothing here decides whether Claude took a steer or an answer.
//! What Claude writes about it in the capture does, which `steer` reads from the turn's fold, so
//! either is reported taken exactly when the transcript shows it.
//! Claude echoes a steer under the steer's own id, but ends a question's tool under the question's,
//! whoever answered.
//! So each question is sent one reply, a caller's answer or the decline of a question nobody
//! answered in time, and a caller's answer is marked in the mailbox as that reply before it is
//! written: the tool result the fold shows is then the result of the marked answer, and of no
//! other caller's.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachment::KeptImage;
use crate::driver::QUESTION_REPLY_TIMEOUT;
use crate::driver::mailbox::{ClaimedSteer, Mailbox, SteerReply, SteerRequest};
use crate::vendor::claude::questions::{
    ControlLifetime, Question, control_reply, decline, decline_for_caller,
};

use super::RunStore;
use super::id::RunId;
use super::layout::TurnDir;

/// Why a request still waiting when Claude reports its result is rejected.
pub(super) const FINISHING: &str = "Claude has reported its result and takes nothing more";

/// Why a request still waiting when the turn is cancelled is rejected.
pub(super) const CANCELLING: &str = "the turn is being cancelled";

/// Why a request still waiting when Claude has exited is rejected.
pub(super) const EXITED: &str = "Claude has exited";

const CONTROL_WRITE_GRACE: Duration = Duration::from_secs(5);

/// The input of one Claude turn, while its supervisor watches the turn.
pub(super) struct ClaudeInput {
    mailbox: Mailbox,
    capture: PathBuf,
    /// How far the capture has been read, which is always the end of a line.
    read_to: u64,
    /// Hands lines to the writer, until the input is closed.
    lines: Option<mpsc::Sender<Vec<u8>>>,
    /// What the writer made of each line, in order.
    written: mpsc::Receiver<std::io::Result<()>>,
    /// What the line the writer has now is, if it has one.
    writing: Option<Writing>,
    controls: VecDeque<Value>,
    questions: BTreeMap<String, (Question, Instant)>,
    lifetime: ControlLifetime,
    control_failed: bool,
}

/// What a line handed to the writer is.
enum Writing {
    Question,
    Steer(ClaimedSteer),
    Control {
        /// The caller's answer it carries, to reject if it cannot be written, unless agentmux
        /// replied on its own.
        answer: Option<ClaimedSteer>,
        deadline: Instant,
    },
}

impl ClaudeInput {
    /// Start writing `question`, the content of a user message, to Claude's input under
    /// `question_id`, through a writer thread that holds `pipe`, Claude's stdin.
    pub(super) fn start(
        pipe: std::io::PipeWriter,
        question: &[Value],
        question_id: Uuid,
        turn: &TurnDir,
    ) -> Self {
        let (lines, to_write) = mpsc::channel::<Vec<u8>>();
        let (report, written) = mpsc::channel();
        std::thread::spawn(move || {
            let mut pipe = pipe;
            for line in to_write {
                if report.send(pipe.write_all(&line)).is_err() {
                    break;
                }
            }
        });
        let mut input = Self {
            mailbox: turn.mailbox(),
            capture: turn.events(),
            read_to: 0,
            lines: Some(lines),
            written,
            writing: None,
            controls: VecDeque::new(),
            questions: BTreeMap::new(),
            lifetime: ControlLifetime::default(),
            control_failed: false,
        };
        input.hand_over(input_line(question_id, question, None), Writing::Question);
        input
    }

    /// One step of serving the input. A native request whose response cannot reach Claude
    /// leaves it waiting on the pipe, so the supervisor must stop the turn.
    pub(super) fn step(&mut self, store: &RunStore, run_id: &RunId) -> Result<(), &'static str> {
        self.collect_written();
        if self.control_failed {
            return Err("Claude's question response could not be written");
        }
        if self.lines.is_none() {
            return Ok(());
        }
        if let Err(err) = self.read_capture() {
            tracing::warn!(?err, "cannot read the turn's capture");
        }
        let now = Instant::now();
        let expired = self
            .questions
            .iter()
            .find_map(|(id, (_, deadline))| (now >= *deadline).then(|| id.clone()));
        if self.writing.is_some() {
            if expired.is_some()
                || matches!(self.writing, Some(Writing::Control { deadline, .. }) if now >= deadline)
            {
                return Err("Claude stopped reading replies to its questions");
            }
            return Ok(());
        }
        if let Some(response) = self.controls.pop_front() {
            self.send_control(&response, None);
        } else if let Some(id) = expired {
            self.questions.remove(&id);
            let line = decline(&id, "Timed out waiting for an answer from the caller.");
            self.send_control(&line, None);
        } else {
            self.serve_mailbox(store, run_id);
        }
        Ok(())
    }

    fn serve_mailbox(&mut self, store: &RunStore, run_id: &RunId) {
        if self.lifetime.closed() {
            self.close(store, run_id, FINISHING);
            return;
        }
        if self.lifetime.saw_result() {
            if let Some(claim) = self.mailbox.claim_answer() {
                self.answer_question(claim);
            }
            return;
        }
        let Some(claim) = self.mailbox.claim_next() else {
            return;
        };
        match (claim.uuid(), &claim.request) {
            (Some(id), SteerRequest::Message { text }) => {
                self.hand_over(
                    input_line(id, &[text_content(text)], Some("next")),
                    Writing::Steer(claim),
                );
            }
            (_, SteerRequest::Answer { .. }) => self.answer_question(claim),
            (None, SteerRequest::Message { .. }) => self.reject(&claim, "its id is not a UUID"),
        }
    }

    fn send_control(&mut self, response: &Value, answer: Option<ClaimedSteer>) {
        self.hand_over(
            encode(response),
            Writing::Control {
                answer,
                deadline: Instant::now() + CONTROL_WRITE_GRACE,
            },
        );
    }

    fn answer_question(&mut self, claim: ClaimedSteer) {
        let SteerRequest::Answer { reply } = &claim.request else {
            return;
        };
        let Some(id) = reply.request_id() else {
            return self.reject(&claim, "the reply target is missing");
        };
        let Some((question, _)) = self.questions.get(id) else {
            return self.reject(&claim, "that question is no longer waiting");
        };
        let response = if let Some(values) = &reply.answers {
            let Some(answer) = question.answer(values) else {
                return self.reject(
                    &claim,
                    "supply one answer of the requested type per question",
                );
            };
            control_reply(id, &answer)
        } else {
            decline_for_caller(id)
        };
        // Marked before it is written, so no reader can see Claude take it and not know whose
        // it was, even if Claude or this supervisor goes right after the write.
        if let Err(err) = self.mailbox.mark_sent(&claim) {
            return self.reject(&claim, &format!("it could not be marked as sent: {err}"));
        }
        self.questions.remove(id);
        self.send_control(&response, Some(claim));
    }

    /// Close the input, and reject every request still waiting because of `why`.
    ///
    /// A steer whose write has failed already, as one does once Claude has gone, is rejected for
    /// that first.
    /// Rejected under the run's lock, which `steer` submits under after checking that the turn
    /// takes input, so a request is either swept here or never submitted.
    pub(super) fn close(&mut self, store: &RunStore, run_id: &RunId, why: &str) {
        self.collect_written();
        self.lines = None;
        let run = store.lock(run_id);
        if let Err(err) = &run {
            tracing::warn!(?err, "rejecting waiting steers without the run's lock");
        }
        for claim in self.mailbox.claim_all() {
            self.reject(&claim, why);
        }
    }

    /// Give the writer `line`, which is `writing`.
    fn hand_over(&mut self, line: Vec<u8>, writing: Writing) {
        let handed = self
            .lines
            .as_ref()
            .is_some_and(|lines| lines.send(line).is_ok());
        match writing {
            _ if handed => self.writing = Some(writing),
            Writing::Steer(claim) => self.reject(&claim, "Claude's input has closed"),
            Writing::Question => tracing::warn!("the question could not be handed to the writer"),
            Writing::Control { answer, .. } => {
                self.reject_control(answer, "Claude's input has closed");
            }
        }
    }

    /// Take in what the writer made of the line it had, rejecting a steer it could not write.
    fn collect_written(&mut self) {
        while let Ok(written) = self.written.try_recv() {
            match (self.writing.take(), written) {
                (_, Ok(())) | (None, Err(_)) => {}
                (Some(Writing::Steer(claim)), Err(err)) => {
                    self.reject(
                        &claim,
                        &format!("writing it to Claude's input failed: {err}"),
                    );
                }
                (Some(Writing::Question), Err(err)) => {
                    tracing::warn!(?err, "the question could not be written to Claude's input");
                }
                (Some(Writing::Control { answer, .. }), Err(err)) => {
                    self.reject_control(
                        answer,
                        &format!("writing to Claude's input failed: {err}"),
                    );
                }
            }
        }
    }

    fn reject_control(&mut self, answer: Option<ClaimedSteer>, reason: &str) {
        self.control_failed = true;
        if let Some(claim) = answer {
            self.reject(&claim, reason);
        } else {
            tracing::warn!("{reason}");
        }
    }

    /// Read only the complete lines present when this step began.
    fn read_capture(&mut self) -> std::io::Result<()> {
        let len = match std::fs::metadata(&self.capture) {
            Ok(metadata) => metadata.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let Some(unread) = len.checked_sub(self.read_to).filter(|unread| *unread > 0) else {
            return Ok(());
        };
        let mut file = std::fs::File::open(&self.capture)?;
        file.seek(std::io::SeekFrom::Start(self.read_to))?;
        let mut bytes = Vec::new();
        file.take(unread).read_to_end(&mut bytes)?;
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(());
        };
        let complete = bytes.get(..end).unwrap_or_default();
        self.read_to = self
            .read_to
            .saturating_add(u64::try_from(end).unwrap_or(u64::MAX))
            .saturating_add(1);
        for line in complete.split(|byte| *byte == b'\n') {
            if let Ok(value) = serde_json::from_slice::<Value>(line) {
                self.handle_capture(&value);
            }
        }
        Ok(())
    }

    fn handle_capture(&mut self, line: &Value) {
        self.lifetime.observe(line);
        let kind = line.get("type").and_then(Value::as_str);
        let id = line.get("request_id").and_then(Value::as_str);
        match (kind, id) {
            (Some("control_request"), Some(id)) if !self.lifetime.closed() => {
                let request = line.get("request").unwrap_or(&Value::Null);
                if let Some(question) = Question::from_request(request) {
                    self.questions
                        .entry(id.to_owned())
                        .or_insert_with(|| (question, Instant::now() + QUESTION_REPLY_TIMEOUT));
                } else if request.get("subtype").and_then(Value::as_str) == Some("can_use_tool") {
                    self.controls
                        .push_back(decline(id, "The consultation cannot approve tool use."));
                } else {
                    self.controls.push_back(json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "error",
                            "request_id": id,
                            "error": "Unsupported host request.",
                        },
                    }));
                }
            }
            (Some("control_cancel_request"), Some(id)) => {
                self.questions.remove(id);
            }
            _ => {}
        }
    }

    /// Answer a claimed request as never delivered, because of `why`.
    fn reject(&self, claim: &ClaimedSteer, why: &str) {
        let rejected = SteerReply::Rejected {
            reason: why.to_owned(),
        };
        self.mailbox
            .write_reply(claim, &rejected)
            .inspect_err(|err| tracing::warn!(?err, "cannot write a steer reply"))
            .ok();
    }
}

fn encode(line: &Value) -> Vec<u8> {
    let mut bytes = line.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}

/// The content of the message that asks `question`, with the images that go with it ahead of the
/// text, as Anthropic advises.
pub(super) fn question_content(
    question: &str,
    images: &[KeptImage],
) -> std::io::Result<Vec<Value>> {
    let mut content = images
        .iter()
        .map(|image| {
            Ok(serde_json::json!({"type": "image", "source": {
                "type": "base64",
                "media_type": image.media_type.media_type(),
                "data": image.base64()?,
            }}))
        })
        .collect::<std::io::Result<Vec<Value>>>()?;
    content.push(text_content(question));
    Ok(content)
}

fn text_content(text: &str) -> Value {
    serde_json::json!({"type": "text", "text": text})
}

/// One input line: a user message with `content`, sent under `id`, at `priority` when one is given.
///
/// A steer goes `next`, which Claude takes once the tool it is running has finished, before its
/// next model call; never `now`, which would end the CLI turn under way.
fn input_line(id: Uuid, content: &[Value], priority: Option<&str>) -> Vec<u8> {
    let mut line = serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
        "uuid": id.hyphenated().to_string(),
    });
    if let (Some(priority), Some(fields)) = (priority, line.as_object_mut()) {
        fields.insert("priority".to_owned(), priority.into());
    }
    encode(&line)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use googletest::prelude::*;

    use super::{ClaudeInput, EXITED, Writing, input_line, text_content};
    use crate::driver::mailbox::{
        QuestionAnswer, QuestionReply, SteerId, SteerReply, SteerRequest,
    };
    use crate::run::layout::TurnDir;
    use crate::run::{RunId, RunStore};
    use crate::testing::ScriptedLauncher;
    use crate::vendor::claude::questions::ControlLifetime;

    /// A line larger than a pipe's buffer, which Claude does not read, blocks only the writer:
    /// handing it over returns at once, as the supervisor's watch loop needs to go on looking for
    /// a cancellation.
    #[gtest]
    fn a_line_claude_does_not_read_never_blocks_the_supervisor() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let turn = TurnDir {
            root: dir.path().to_path_buf(),
        };
        let (_claude_stdin, pipe) = std::io::pipe().or_fail()?;

        let began = Instant::now();
        let mut input = ClaudeInput::start(
            pipe,
            &[text_content(&"q".repeat(4 << 20))],
            uuid::Uuid::new_v4(),
            &turn,
        );
        input.collect_written();
        assert_that!(began.elapsed() < Duration::from_secs(1), eq(true));
        assert_that!(matches!(input.writing, Some(Writing::Question)), eq(true));
        Ok(())
    }

    /// A steer whose write failed, as one does once Claude has gone, is rejected for that when the
    /// input closes, though nothing collected the failure before.
    #[gtest]
    fn a_steer_whose_write_failed_is_rejected_for_it_when_the_input_closes() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let store = RunStore::open(
            dir.path(),
            Arc::new(ScriptedLauncher::default()),
            BTreeMap::new(),
        )
        .or_fail()?;
        let run_id = RunId::generate();
        let turn = store.turn_dir(&run_id, 0);
        std::fs::create_dir_all(&turn.root).or_fail()?;
        let steer = turn.mailbox().submit("Narrow it to auth.").or_fail()?;
        let claim = turn.mailbox().claim_next().or_fail()?;

        // The writer has reported the failure, and nothing has collected it.
        let (report, written) = mpsc::channel();
        report
            .send(Err(std::io::ErrorKind::BrokenPipe.into()))
            .or_fail()?;
        let mut input = ClaudeInput {
            mailbox: turn.mailbox(),
            capture: turn.events(),
            read_to: 0,
            lines: None,
            written,
            writing: Some(Writing::Steer(claim)),
            controls: VecDeque::new(),
            questions: BTreeMap::new(),
            lifetime: ControlLifetime::default(),
            control_failed: false,
        };

        input.close(&store, &run_id, EXITED);
        assert_that!(
            turn.mailbox().reply(&steer).or_fail()?,
            some(matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("writing it to Claude's input failed"),
            }))
        );
        Ok(())
    }

    /// The question Claude asks in [`Asking`], under the request id `waiting`.
    const QUESTION: &str = indoc::indoc! {r#"
        {"type":"control_request","request_id":"waiting","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"tool","input":{"questions":[{"question":"Which direction?","options":[]}]}}}
    "#};

    /// An input whose Claude has asked [`QUESTION`], and whose writer the test plays.
    struct Asking {
        _dir: tempfile::TempDir,
        store: RunStore,
        run_id: RunId,
        input: ClaudeInput,
        /// Each line the input hands its writer.
        lines: mpsc::Receiver<Vec<u8>>,
        /// Tells the input what became of the line the writer has.
        written: mpsc::Sender<std::io::Result<()>>,
    }

    impl Asking {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir().or_fail()?;
            let store = RunStore::open(
                dir.path(),
                Arc::new(ScriptedLauncher::default()),
                BTreeMap::new(),
            )
            .or_fail()?;
            let run_id = RunId::generate();
            let turn = store.turn_dir(&run_id, 0);
            let (to_writer, lines) = mpsc::channel();
            let (written, from_writer) = mpsc::channel();
            let mut input = ClaudeInput {
                mailbox: turn.mailbox(),
                capture: turn.events(),
                read_to: 0,
                lines: Some(to_writer),
                written: from_writer,
                writing: None,
                controls: VecDeque::new(),
                questions: BTreeMap::new(),
                lifetime: ControlLifetime::default(),
                control_failed: false,
            };
            input.handle_capture(&serde_json::from_str(QUESTION).or_fail()?);
            Ok(Self {
                _dir: dir,
                store,
                run_id,
                input,
                lines,
                written,
            })
        }

        /// Submit an answer to the question, or a decline of it.
        fn answer(&self, answer: Option<&str>) -> Result<SteerId> {
            let reply = QuestionReply {
                reply_to: "1:waiting".to_owned(),
                answers: answer.map(|text| vec![QuestionAnswer::Text(text.to_owned())]),
            };
            self.input
                .mailbox
                .submit_request(&SteerRequest::Answer { reply })
                .or_fail()
        }

        /// One step of the input, and the reply to the question it handed its writer, if any.
        fn step(&mut self) -> Result<Option<serde_json::Value>> {
            self.input.step(&self.store, &self.run_id).or_fail()?;
            match self.lines.try_recv() {
                Ok(line) => serde_json::from_slice(&line).map(Some).or_fail(),
                Err(_) => Ok(None),
            }
        }
    }

    #[gtest]
    fn an_unanswered_question_is_declined_when_its_deadline_passes() -> Result<()> {
        let mut asking = Asking::new()?;
        asking.input.questions.get_mut("waiting").or_fail()?.1 = Instant::now();

        let reply = asking.step()?.or_fail()?;
        assert_that!(reply.pointer("/response/request_id"), some(eq(&"waiting")));
        assert_that!(
            reply.pointer("/response/response/behavior"),
            some(eq(&"deny"))
        );
        assert_that!(asking.input.questions, is_empty());
        let Some(Writing::Control { deadline, .. }) = &mut asking.input.writing else {
            return fail!("the decline should be in flight");
        };
        *deadline = Instant::now();
        assert_that!(
            asking.input.step(&asking.store, &asking.run_id),
            err(eq("Claude stopped reading replies to its questions"))
        );
        Ok(())
    }

    /// An answer that arrives as the decline of its question goes out is refused, and never
    /// marked as the reply Claude was sent, so its caller is not told of what the decline did.
    #[gtest]
    fn an_answer_that_arrives_as_its_question_is_declined_is_refused() -> Result<()> {
        let mut asking = Asking::new()?;
        asking.input.questions.get_mut("waiting").or_fail()?.1 = Instant::now();
        asking.step()?.or_fail()?;

        let late = asking.answer(None)?;
        asking.written.send(Ok(())).or_fail()?;
        assert_that!(asking.step()?, none());
        assert_that!(asking.input.mailbox.is_sent(&late), eq(false));
        assert_that!(
            asking.input.mailbox.reply(&late).or_fail()?,
            some(matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("no longer waiting"),
            }))
        );
        Ok(())
    }

    /// Claude can ask from background work after its first result.
    /// An answer to a question that no longer waits is refused then too, rather than left unread
    /// until its caller gives up.
    #[gtest]
    fn a_late_answer_is_refused_after_the_first_result() -> Result<()> {
        let mut asking = Asking::new()?;
        for line in [
            r#"{"type":"system","subtype":"session_state_changed","state":"running"}"#,
            r#"{"type":"result","subtype":"success"}"#,
        ] {
            asking
                .input
                .handle_capture(&serde_json::from_str(line).or_fail()?);
        }
        asking.input.questions.clear();
        let late = asking.answer(Some("Left"))?;

        // Claude is still at work, so its input stays open.
        assert_that!(asking.step()?, none());
        assert_that!(asking.input.lifetime.closed(), eq(false));
        assert_that!(
            asking.input.mailbox.reply(&late).or_fail()?,
            some(matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("no longer waiting"),
            }))
        );
        Ok(())
    }

    /// Of two answers to one question, the first is marked as the reply Claude is sent before
    /// the writer has it through, and nothing more is said of it: its caller reads what Claude
    /// made of it from the capture.
    /// The second is refused without a mark, so its caller is told nothing of the first.
    #[gtest]
    fn one_answer_per_question_is_marked_as_sent_before_it_is_written() -> Result<()> {
        let mut asking = Asking::new()?;
        let first = asking.answer(Some("Left"))?;
        let second = asking.answer(Some("Right"))?;

        // The first answer is with the writer, which has not said that it wrote it.
        let reply = asking.step()?.or_fail()?;
        assert_that!(
            reply.pointer("/response/response/updatedInput/answers/Which direction?"),
            some(eq(&"Left"))
        );
        let mailbox = asking.input.mailbox.clone();
        assert_that!(mailbox.is_sent(&first), eq(true));
        assert_that!(mailbox.is_claimed(&second), eq(false));

        // Written, and the second answer finds its question answered.
        asking.written.send(Ok(())).or_fail()?;
        assert_that!(asking.step()?, none());
        assert_that!(mailbox.reply(&first).or_fail()?, none());
        assert_that!(mailbox.is_sent(&second), eq(false));
        assert_that!(
            mailbox.reply(&second).or_fail()?,
            some(matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("no longer waiting"),
            }))
        );
        Ok(())
    }

    /// An answer that could not be written is rejected for that, though it was marked as sent.
    #[gtest]
    fn an_answer_that_cannot_be_written_is_rejected_with_the_reason() -> Result<()> {
        let mut asking = Asking::new()?;
        let answer = asking.answer(None)?;
        asking.step()?.or_fail()?;

        asking
            .written
            .send(Err(std::io::ErrorKind::BrokenPipe.into()))
            .or_fail()?;
        assert_that!(
            asking.input.step(&asking.store, &asking.run_id),
            err(eq("Claude's question response could not be written"))
        );
        assert_that!(
            asking.input.mailbox.reply(&answer).or_fail()?,
            some(matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("writing to Claude's input failed: broken pipe"),
            }))
        );
        Ok(())
    }

    /// A steer's line says `next`, and carries the id it was submitted under, hyphenated as
    /// Claude echoes it.
    #[gtest]
    fn a_steer_goes_next_under_its_own_id() -> Result<()> {
        let id = uuid::Uuid::new_v4();
        let line: serde_json::Value =
            serde_json::from_slice(&input_line(id, &[text_content("narrow it")], Some("next")))
                .or_fail()?;
        assert_that!(line.get("priority"), some(eq(&serde_json::json!("next"))));
        assert_that!(
            line.get("uuid"),
            some(eq(&serde_json::json!(id.hyphenated().to_string())))
        );
        Ok(())
    }
}
