//! The driver: one turn over `codex app-server`, written out as `codex exec --json` would write it.
//!
//! See [`super`] for where it sits and why it is a process of its own.
//!
//! Two threads move bytes and the driver's own thread decides everything: one reads the server's
//! stdout into a channel, one writes the queued lines to its stdin.
//! A server that stops reading therefore never blocks the driver, which keeps watching the cancel
//! marker and its own deadlines whatever the pipes do.

use std::io::{BufRead, BufReader, Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use codex_app_server_protocol::envelope::{
    INTERNAL_ERROR, METHOD_NOT_FOUND, Message, RequestId, RpcError,
};
use codex_app_server_protocol::methods::{self, AnyServerRequest};
use codex_app_server_protocol::{
    ClientRequest, Method as _, TypedParams, TypedResponse, types as wire,
};
use serde_json::Value;

use super::DriverPlan;
use super::protocol;
use super::protocol::{ThreadId, TurnId, TurnTarget};
use super::translate::{self, Translator, TurnEndStatus};
use crate::delegate::{FromSession, SessionRef};
use crate::driver::mailbox::{ClaimedSteer, Mailbox, SteerReply};
use crate::driver::{
    DescendantMonitor, DriverOutcome, DriverTimeouts, LAUNCH_RECORD_WAIT, POLL_INTERVAL, Server,
    adopt_orphans, confirm_launch, contain_descendants, keep_left_running, spawn_server,
    stop_server, write_server,
};
use crate::vendor::codex::fold::CaptureEvent;

/// How long output is still waited for once the server is seen to have exited.
///
/// What it wrote last may still be on its way through the pipe, and a terminal event among it is
/// how the turn ended.
const EXIT_DRAIN: Duration = POLL_INTERVAL.saturating_mul(3);

/// Run the turn a plan describes, as the `codex-app-server` subcommand.
///
/// The question is read from stdin and the capture is written to stdout, which the launcher has
/// pointed at the turn's files; a turn that breaks says why on stderr.
/// Nothing is started until the turn's launch record names this process, which whoever launched
/// it — the run store, or the turn's supervisor — writes once the spawn returns.
/// Returns the process's exit status.
#[must_use]
pub fn drive(plan_path: &Path) -> i32 {
    let plan = match DriverPlan::read(plan_path) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!(
                "agentmux: cannot read the app-server plan at {}: {error}",
                plan_path.display()
            );
            return 2;
        }
    };
    // Confirmed once, before anything starts: once a turn's launch record exists, a
    // follow-up never takes its directory over as an abandoned claim, so every file this
    // driver later opens by path stays its own turn's.
    if let Err(reason) = confirm_launch(&plan.turn(), LAUNCH_RECORD_WAIT) {
        eprintln!("agentmux: {reason}, so codex app-server was not started");
        return 2;
    }
    let mut question = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut question) {
        eprintln!("agentmux: cannot read the question: {error}");
        return 2;
    }

    let adopting = adopt_orphans();
    contain_descendants();
    let Server {
        mut child,
        to_server,
    } = match spawn_server(
        &plan.settings.program,
        &plan.settings.args,
        &plan.cwd,
        plan.billing,
        &std::collections::BTreeMap::new(),
        false,
    ) {
        Ok(spawned) => spawned,
        Err(error) => {
            eprintln!(
                "agentmux: cannot run `{} app-server`: {error}. Is it installed and on PATH? \
                 Otherwise, {}.",
                plan.settings.program,
                super::EXEC_FALLBACK_HINT
            );
            return 1;
        }
    };
    // Nothing to watch on Windows, where the job object stops what the driver leaves behind.
    let descendant_monitor =
        (!cfg!(windows)).then(|| DescendantMonitor::start(child.id(), adopting));
    // The server's input stays open through a second handle until `stop_server` has read what
    // the server left running: closed earlier, the server could exit first and orphan it.
    let (Some(from_server), Ok(input)) = (child.stdout.take(), to_server.try_clone()) else {
        let left_running = stop_server(
            &mut child,
            to_server,
            descendant_monitor
                .map(DescendantMonitor::stop)
                .unwrap_or_default(),
            &[],
        );
        keep_left_running(&plan.turn(), left_running);
        eprintln!("agentmux: codex app-server did not offer stdio");
        return 1;
    };

    let stdout = std::io::stdout();
    let mut capture_writer = stdout.lock();
    let outcome = drive_with(
        &plan,
        &question,
        &mut capture_writer,
        to_server,
        BufReader::new(from_server),
        &mut || !matches!(child.try_wait(), Ok(None)),
        DriverTimeouts::default(),
    );
    let recorded_descendants = descendant_monitor
        .map(DescendantMonitor::stop)
        .unwrap_or_default();
    let left_running = stop_server(&mut child, input, recorded_descendants, &[]);
    if outcome != DriverOutcome::Cancelled {
        keep_left_running(&plan.turn(), left_running);
    }
    if let DriverOutcome::Failed(reason) = &outcome {
        eprintln!("agentmux: {reason}");
        // `codex exec` cannot begin with a session agentmux did not start.
        if !matches!(plan.from_session, Some(FromSession::ForkNative(_))) {
            eprintln!("agentmux: {}.", super::EXEC_FALLBACK_HINT);
        }
    }
    outcome.exit_code()
}

/// Run one turn against a server already connected through `to_server` and `from_server`.
///
/// This is all of [`drive`] but the process: a test drives it against an in-process server.
/// `to_server` is closed once everything queued for it is written after the turn, which is what
/// tells a real server to exit.
/// `server_exited` says whether the server process has gone, which its output alone cannot say
/// while something it started still holds that output open.
pub fn drive_with(
    plan: &DriverPlan,
    question: &str,
    capture_writer: &mut dyn Write,
    to_server: impl Write + Send + 'static,
    from_server: impl BufRead + Send + 'static,
    server_exited: &mut dyn FnMut() -> bool,
    timeouts: DriverTimeouts,
) -> DriverOutcome {
    let (inbox, events) = channel();
    let exit_drain_sender = inbox.clone();
    std::thread::spawn(move || read_server(from_server, &inbox));
    let (outbox, queue) = channel::<String>();
    std::thread::spawn(move || write_server(to_server, &queue));

    let mut driver = TurnDriver {
        plan,
        capture_writer,
        outbox,
        events,
        exit_drain_sender: Some(exit_drain_sender),
        next_id: 0,
        translator: Translator::default(),
        mailbox: Mailbox::new(plan.mailbox_dir()),
        sent_steers: Vec::new(),
        interrupt_request: None,
        pending_turn_end: None,
        cancellation_observed_at: None,
        server_exited,
        server_probed_at: Instant::now(),
        server_gone_since: None,
        closing_message_saved: false,
        timeouts,
    };
    let outcome = match driver.set_up(question) {
        Ok(thread_id) => driver.run_turn(&thread_id),
        // `set_up` hands a started turn to the running loop itself.
        Err(SetupExit::Cancelled | SetupExit::TurnObserved) => {
            // A turn that ends this way records no end, so there is nothing left to refuse.
            let _ = driver.save_closing_message();
            DriverOutcome::Cancelled
        }
        // An end the server already reported is how the turn ended, whatever broke after it.
        Err(SetupExit::Failed(reason)) => match driver.pending_turn_end.take() {
            Some(turn_end) => driver
                .close(&turn_end)
                .unwrap_or_else(DriverOutcome::Failed),
            None => DriverOutcome::Failed(reason),
        },
    };
    // A turn that broke after its answer arrived still leaves it where a failed turn's reply is
    // recovered from.
    if matches!(outcome, DriverOutcome::Failed(_)) {
        let _ = driver.save_closing_message();
    }
    outcome
}

/// Hand every JSON-RPC message the server writes to the driver, then say why it stopped.
fn read_server(mut from_server: impl BufRead, inbox: &Sender<Event>) {
    let mut line = String::new();
    loop {
        line.clear();
        match from_server.read_line(&mut line) {
            Ok(0) => {
                let _ = inbox.send(Event::OutputClosed(String::new()));
                return;
            }
            Ok(_) => {
                let line = line.trim_end();
                let event = match Message::parse(line) {
                    Ok(message) => Event::Message(message),
                    Err(reason) => Event::Malformed {
                        line: line.to_owned(),
                        reason: reason.to_string(),
                    },
                };
                if inbox.send(event).is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = inbox.send(Event::OutputClosed(format!(": {error}")));
                return;
            }
        }
    }
}

/// What the server-reading thread hands over.
enum Event {
    Message(Message),
    /// A line that is no JSON-RPC message, kept so the capture says what arrived rather than
    /// losing it: a turn's end that cannot be read would otherwise look like a server that never
    /// sent one.
    Malformed {
        line: String,
        reason: String,
    },
    /// The server's stdout ended, with what the read said about why.
    OutputClosed(String),
    /// Everything read before the server was seen gone has been handed over; the driver queues
    /// it itself, behind that output.
    ExitDrainComplete,
}

/// Why setting a turn up stopped.
enum SetupExit {
    /// The caller cancelled before the turn started, or before its id could be learned.
    Cancelled,
    /// The turn is running, or already over, before `turn/start` was answered: `turn/started`
    /// named it, or the server reported its end.
    /// The running loop takes it from there, so a steer or a cancellation is served and a
    /// finished turn is written without waiting for the answer.
    TurnObserved,
    /// The server could not be asked, or refused, or the capture could not be written.
    Failed(String),
}

/// A steer sent into the running turn that has not joined it yet, as far as the server has said.
///
/// The user message it becomes is what says it joined.
/// The answer to its request says only that codex queued it, or refused it.
struct SentSteer {
    claim: ClaimedSteer,
    request: RequestId,
    /// Whether codex has answered its request, after which it can no longer refuse it.
    answered: bool,
}

/// A request's answer, decoded as its method's response, or what arrived when it did not decode,
/// which has already been recorded as drift.
enum ResponsePayload<T> {
    Decoded(T),
    Undecoded(Value),
}

impl<T> ResponsePayload<T> {
    fn map<U>(self, decoded: impl FnOnce(T) -> U) -> ResponsePayload<U> {
        match self {
            Self::Decoded(answer) => ResponsePayload::Decoded(decoded(answer)),
            Self::Undecoded(raw) => ResponsePayload::Undecoded(raw),
        }
    }
}

impl ResponsePayload<String> {
    /// The decoded identifier, or the string at `pointer` of an answer that did not decode.
    fn salvage(self, pointer: &str) -> Option<String> {
        match self {
            Self::Decoded(id) => Some(id),
            Self::Undecoded(raw) => raw
                .pointer(pointer)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        }
    }
}

/// The end of the turn, as the server reported it, held until codex has answered the steers still
/// in flight, so that what is recorded meanwhile comes before the event the fold stops at.
struct PendingTurnEnd {
    status: TurnEndStatus,
    events: Vec<CaptureEvent>,
}

struct TurnDriver<'a> {
    plan: &'a DriverPlan,
    capture_writer: &'a mut dyn Write,
    outbox: Sender<String>,
    events: Receiver<Event>,
    next_id: i64,
    translator: Translator,
    mailbox: Mailbox,
    sent_steers: Vec<SentSteer>,
    /// The request to interrupt the turn, until codex answers it.
    interrupt_request: Option<RequestId>,
    pending_turn_end: Option<PendingTurnEnd>,
    /// When the driver first saw the caller's cancellation.
    cancellation_observed_at: Option<Instant>,
    server_exited: &'a mut dyn FnMut() -> bool,
    /// When `server_exited` was last asked.
    server_probed_at: Instant,
    /// When the driver first found the server gone.
    server_gone_since: Option<Instant>,
    /// Queues [`Event::ExitDrainComplete`] behind the server's output, once.
    exit_drain_sender: Option<Sender<Event>>,
    /// Whether the closing message is already where a reader finds it.
    closing_message_saved: bool,
    timeouts: DriverTimeouts,
}

impl TurnDriver<'_> {
    /// Append lines to the capture.
    ///
    /// Flushed at once: the capture is what every reader folds, and a line held in a buffer is a
    /// line a `tail` cannot see.
    /// A capture that cannot be written ends the turn, because the transcript is the deliverable.
    fn record(&mut self, events: &[CaptureEvent]) -> Result<(), String> {
        events
            .iter()
            .try_for_each(|event| {
                serde_json::to_writer(&mut self.capture_writer, event)?;
                writeln!(self.capture_writer).map_err(serde_json::Error::io)
            })
            .and_then(|()| self.capture_writer.flush().map_err(serde_json::Error::io))
            .map_err(|error| format!("cannot write the event capture: {error}"))
    }

    fn enqueue_message(&self, message: &Message) -> Result<(), String> {
        self.outbox
            .send(message.to_line())
            .map_err(|_| "codex app-server closed its input".to_owned())
    }

    fn enqueue_request<M: ClientRequest + TypedParams>(
        &mut self,
        params: &M::Params,
    ) -> Result<RequestId, String> {
        self.next_id += 1;
        let id = RequestId::Integer(self.next_id);
        let request = Message::request::<M>(id.clone(), params)
            .map_err(|err| format!("{err}: {}", err.source))?;
        self.enqueue_message(&request)?;
        Ok(id)
    }

    fn cancel_requested(&self) -> bool {
        self.plan.cancel_marker_path().exists()
    }

    /// The next message from the server, waiting up to `wait` for one.
    ///
    /// Once the server has been gone for [`EXIT_DRAIN`], [`Event::ExitDrainComplete`] is queued
    /// behind what has been read so far, and the caller reads it as the server's departure.
    /// So a completion the server wrote before it left still ends the turn, however long the
    /// messages ahead of it take to record, while something it started that keeps writing to its
    /// output cannot push the boundary back.
    fn receive(&mut self, wait: Duration) -> Result<Event, RecvTimeoutError> {
        if self.exit_drain_elapsed()
            && let Some(exit_drain_sender) = self.exit_drain_sender.take()
        {
            let _ = exit_drain_sender.send(Event::ExitDrainComplete);
        }
        self.events.recv_timeout(wait)
    }

    /// Whether the server has gone and what it wrote before leaving has had time to arrive.
    ///
    /// Asked before every message as well as when none arrives, and answered from the process on
    /// a clock: something the server started can hold its output open and keep writing to it
    /// after the server has gone, and a turn whose server is gone has ended all the same.
    fn exit_drain_elapsed(&mut self) -> bool {
        if let Some(since) = self.server_gone_since {
            return since.elapsed() >= EXIT_DRAIN;
        }
        if self.server_probed_at.elapsed() >= POLL_INTERVAL {
            self.server_probed_at = Instant::now();
            if (self.server_exited)() {
                self.server_gone_since = Some(Instant::now());
            }
        }
        false
    }

    /// Whether the caller has cancelled, remembering when the driver first saw it, which is when
    /// the interrupt's grace starts however far the turn had got.
    fn notice_cancellation(&mut self) -> bool {
        if self.cancellation_observed_at.is_none() && self.cancel_requested() {
            self.cancellation_observed_at = Some(Instant::now());
        }
        self.cancellation_observed_at.is_some()
    }

    /// Answer a request from the server: an approval is declined, anything else refused.
    ///
    /// Said in the capture as well, because a refused action changes what the delegate did next.
    fn decline(&mut self, id: &RequestId, method: &str, params: &Value) -> Result<(), String> {
        let request = AnyServerRequest::classify(method, params);
        let response = match request.and_then(|request| protocol::decline_response(id, request)) {
            Some(Ok(response)) => response,
            Some(Err(err)) => Message::error_response(
                id.clone(),
                INTERNAL_ERROR,
                &format!("{err}: {}", err.source),
            ),
            None => Message::error_response(
                id.clone(),
                METHOD_NOT_FOUND,
                "agentmux runs consultations unattended and answers no requests of this kind",
            ),
        };
        // A server that has gone cannot be answered, and its departure is reported on its own.
        let _ = self.enqueue_message(&response);
        let note = self.translator.warning_event(&format!(
            "agentmux declined codex's `{method}` request: a consultation runs with nobody to \
             approve or answer it"
        ));
        self.record(&[note])
    }

    /// Translate one notification into the capture, holding back the end of the turn.
    ///
    /// Whatever the server says after the turn ended is not part of it, and is not even
    /// translated, so it cannot change the closing message either.
    fn handle_notification(
        &mut self,
        method: &str,
        params: &Value,
        cancelling: bool,
    ) -> Result<(), String> {
        if self.pending_turn_end.is_some() {
            return Ok(());
        }
        let translated = self
            .translator
            .translate_notification(method, params, cancelling);
        if let Some(status) = translated.turn_end {
            self.pending_turn_end = Some(PendingTurnEnd {
                status,
                events: translated.events,
            });
            return Ok(());
        }
        self.record(&translated.events)?;
        if let Some(client_id) = translated.joined_message {
            self.confirm_steer(&client_id)?;
        }
        Ok(())
    }

    /// Send a setup request and wait for its answer, recording whatever the server says
    /// meanwhile.
    ///
    /// Nothing new is sent once the caller has cancelled.
    /// A cancellation while the answer is awaited ends the setup at once, except for `turn/start`:
    /// that turn may already be running, so the setup goes on until the turn's id is known, and
    /// the running loop interrupts it, but for no longer than an interrupt itself is given.
    /// `turn/start` is over as soon as the turn is known — from `turn/started`, or from an end the
    /// server reported — whether or not it was answered, because a running turn takes steers and
    /// a finished one is written at once.
    ///
    /// An answer that does not decode as `M`'s response is recorded as drift and handed back as
    /// it arrived, for the caller to salvage what it needs.
    fn call<M: ClientRequest + TypedResponse>(
        &mut self,
        params: &M::Params,
    ) -> Result<ResponsePayload<M::Response>, SetupExit> {
        let method = M::METHOD;
        let starts_the_turn = method == methods::TurnStart::METHOD;
        if self.cancel_requested() {
            return Err(SetupExit::Cancelled);
        }
        let id = self
            .enqueue_request::<M>(params)
            .map_err(SetupExit::Failed)?;
        let mut deadline = Instant::now() + self.timeouts.setup_response;
        loop {
            if starts_the_turn
                && (self.translator.turn_id().is_some() || self.pending_turn_end.is_some())
            {
                return Err(SetupExit::TurnObserved);
            }
            if self.notice_cancellation() {
                if !starts_the_turn {
                    return Err(SetupExit::Cancelled);
                }
                if let Some(at) = self.cancellation_observed_at {
                    deadline = deadline.min(at + self.timeouts.interrupt_completion);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && self.cancellation_observed_at.is_some() {
                return Err(SetupExit::Cancelled);
            }
            if remaining.is_zero() {
                return Err(SetupExit::Failed(format!(
                    "codex app-server did not answer `{method}` within {:?}",
                    self.timeouts.setup_response
                )));
            }
            match self.receive(remaining.min(POLL_INTERVAL)) {
                Ok(Event::Message(Message::Response {
                    id: response_id,
                    outcome,
                })) if response_id == id => {
                    let result = outcome.map_err(|error| {
                        SetupExit::Failed(format!(
                            "codex app-server refused `{method}`: {}",
                            refusal(&error)
                        ))
                    })?;
                    return match M::decode_response(&result) {
                        Ok(response) => Ok(ResponsePayload::Decoded(response)),
                        Err(reason) => {
                            self.record(&[translate::undecoded_message_event(
                                method,
                                &reason.to_string(),
                                &result,
                            )])
                            .map_err(SetupExit::Failed)?;
                            Ok(ResponsePayload::Undecoded(result))
                        }
                    };
                }
                Ok(Event::Message(Message::Response { .. })) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Event::Message(Message::Notification { method, params })) => {
                    let cancelling = self.cancel_requested();
                    self.handle_notification(&method, &params, cancelling)
                        .map_err(SetupExit::Failed)?;
                }
                Ok(Event::Message(Message::Request { id, method, params })) => {
                    self.decline(&id, &method, &params)
                        .map_err(SetupExit::Failed)?;
                }
                Ok(Event::Malformed { line, reason }) => {
                    self.record(&[translate::malformed_line_event(&line, &reason)])
                        .map_err(SetupExit::Failed)?;
                }
                Ok(Event::OutputClosed(why)) => {
                    return Err(SetupExit::Failed(format!(
                        "codex app-server exited before it answered `{method}`{why}"
                    )));
                }
                Ok(Event::ExitDrainComplete) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(SetupExit::Failed(format!(
                        "codex app-server exited before it answered `{method}`"
                    )));
                }
            }
        }
    }

    /// Fail the setup of a turn asked with images when Codex lists its model as one that takes none.
    ///
    /// Codex puts a line of text in an image's place for such a model, which then answers without
    /// having seen it.
    /// A model Codex does not list is left to Codex, which hands it the images.
    fn refuse_model_without_images(&mut self) -> Result<(), SetupExit> {
        let params = wire::ModelListParams {
            include_hidden: Some(true),
            ..wire::ModelListParams::default()
        };
        let listed = self.call::<methods::ModelList>(&params)?;
        let model = self.plan.settings.model.as_str();
        let text_only = matches!(listed, ResponsePayload::Decoded(listed) if listed
            .data
            .iter()
            .filter(|listed| listed.model == model)
            .filter_map(|listed| listed.input_modalities.as_ref())
            .any(|takes| !takes.contains(&wire::InputModality::Image)));
        if text_only {
            return Err(SetupExit::Failed(format!(
                "the model `{model}` takes no images, so it would not see the attached ones; ask \
                 without them, or another model"
            )));
        }
        Ok(())
    }

    /// The id of the last turn completed in `session`, a thread agentmux did not start, which is
    /// where a fork of it ends.
    ///
    /// The user may still be working in it, so its newest turn can be running or half recorded.
    /// A thread of another directory is refused, since codex would fork it all the same and the
    /// delegate would take this directory's files for the ones it knows.
    fn last_completed_turn(&mut self, session: &SessionRef) -> Result<String, SetupExit> {
        let unread = || SetupExit::Failed(format!("cannot read what codex says of `{session}`"));
        let read = self.call::<methods::ThreadRead>(&wire::ThreadReadParams {
            thread_id: session.as_str().to_owned(),
            include_turns: None,
        })?;
        let ResponsePayload::Decoded(read) = read else {
            return Err(unread());
        };
        let directory = |path: &Path| std::fs::canonicalize(path).ok();
        let worked_in = PathBuf::from(read.thread.cwd);
        if directory(&worked_in).is_none_or(|dir| Some(dir) != directory(&self.plan.cwd)) {
            return Err(SetupExit::Failed(format!(
                "the session `{session}` worked in {}, not in {}: start the consultation there",
                worked_in.display(),
                self.plan.cwd.display()
            )));
        }
        let turns = self.call::<methods::ThreadTurnsList>(&wire::ThreadTurnsListParams {
            thread_id: session.as_str().to_owned(),
            cursor: None,
            items_view: Some(wire::TurnItemsView::NotLoaded),
            limit: None,
            sort_direction: Some(wire::SortDirection::Desc),
        })?;
        let ResponsePayload::Decoded(turns) = turns else {
            return Err(unread());
        };
        turns
            .data
            .into_iter()
            .find(|turn| turn.status == wire::TurnStatus::Completed)
            .map(|turn| turn.id)
            .ok_or_else(|| {
                SetupExit::Failed(format!(
                    "the session `{session}` has completed no turn a consultation could begin after"
                ))
            })
    }

    /// Handshake, open or resume the thread, and start the turn.
    ///
    /// Returns the thread id.
    fn set_up(&mut self, question: &str) -> Result<ThreadId, SetupExit> {
        // The answer says nothing the driver needs; the handshake is what counts.
        self.call::<methods::Initialize>(&protocol::initialize_params())?;
        let initialized = Message::notification::<methods::Initialized>(&())
            .map_err(|err| SetupExit::Failed(format!("{err}: {}", err.source)))?;
        self.enqueue_message(&initialized)
            .map_err(SetupExit::Failed)?;

        let settings = &self.plan.settings;
        let cwd = self.plan.cwd.to_string_lossy().into_owned();
        let model = settings.model.as_str().to_owned();
        let sandbox = settings.sandbox;
        let turn_policy = protocol::turn_sandbox_policy(sandbox, settings.network_access);
        let (method, thread_id_response) = match &self.plan.from_session {
            Some(FromSession::Resume(session)) => {
                let params = protocol::thread_resume_params(session, &model, &cwd, sandbox);
                let response = self.call::<methods::ThreadResume>(&params)?;
                (
                    methods::ThreadResume::METHOD,
                    response.map(|response| response.thread.id),
                )
            }
            Some(from @ (FromSession::Fork(session) | FromSession::ForkNative(session))) => {
                let last_turn = match from {
                    FromSession::ForkNative(_) => Some(self.last_completed_turn(session)?),
                    FromSession::Fork(_) | FromSession::Resume(_) => None,
                };
                let params =
                    protocol::thread_fork_params(session, last_turn, &model, &cwd, sandbox);
                let response = self.call::<methods::ThreadFork>(&params)?;
                (
                    methods::ThreadFork::METHOD,
                    response.map(|response| response.thread.id),
                )
            }
            None => {
                let params = protocol::thread_start_params(&model, &cwd, sandbox);
                let response = self.call::<methods::ThreadStart>(&params)?;
                (
                    methods::ThreadStart::METHOD,
                    response.map(|response| response.thread.id),
                )
            }
        };
        // Each answer carries the thread in the same place.
        let thread_id = thread_id_response
            .salvage("/thread/id")
            .map(ThreadId::new)
            .ok_or_else(|| {
                SetupExit::Failed(format!(
                    "codex app-server answered `{method}` with no thread id"
                ))
            })?;
        let announced = self.translator.thread_began(&thread_id);
        self.record(&[announced]).map_err(SetupExit::Failed)?;

        let images = crate::attachment::kept(&self.plan.turn())
            .map_err(|error| SetupExit::Failed(format!("cannot read the attachments: {error}")))?;
        if !images.is_empty() {
            self.refuse_model_without_images()?;
        }
        let start = protocol::turn_start_params(&thread_id, question, &images, turn_policy);
        let turn_start_response = match self.call::<methods::TurnStart>(&start) {
            Ok(response) => response,
            Err(SetupExit::TurnObserved) => return Ok(thread_id),
            Err(other) => return Err(other),
        };
        let turn_id = turn_start_response
            .map(|response| response.turn.id)
            .salvage("/turn/id")
            .map(TurnId::new)
            .ok_or_else(|| {
                SetupExit::Failed(
                    "codex app-server answered `turn/start` with no turn id".to_owned(),
                )
            })?;
        if let Some(line) = self.translator.turn_began(&turn_id) {
            self.record(&[line]).map_err(SetupExit::Failed)?;
        }
        Ok(thread_id)
    }

    /// Follow the running turn to its end, delivering steers and honouring a cancellation.
    fn run_turn(&mut self, thread_id: &ThreadId) -> DriverOutcome {
        match self.follow(thread_id) {
            Ok(ending) => ending,
            Err(reason) => {
                self.mark_sent_steers_unconfirmed(
                    "the turn ended before its delivery was confirmed",
                );
                DriverOutcome::Failed(reason)
            }
        }
    }

    fn follow(&mut self, thread_id: &ThreadId) -> Result<DriverOutcome, String> {
        let mut interrupt_attempted = false;
        let mut last_control_poll_at = Instant::now();
        loop {
            if let Some(turn_end) = self.pending_turn_end.take() {
                return self.close(&turn_end);
            }
            match self.receive(POLL_INTERVAL) {
                Ok(Event::Message(Message::Notification { method, params })) => {
                    let cancelling = self.cancellation_observed_at.is_some()
                        || (method == methods::TurnCompleted::METHOD && self.cancel_requested());
                    self.handle_notification(&method, &params, cancelling)?;
                }
                Ok(Event::Message(Message::Response { id, outcome })) => {
                    self.resolve(&id, outcome)?;
                }
                Ok(Event::Message(Message::Request { id, method, params })) => {
                    self.decline(&id, &method, &params)?;
                }
                Ok(Event::Malformed { line, reason }) => {
                    self.record(&[translate::malformed_line_event(&line, &reason)])?;
                }
                Ok(Event::OutputClosed(why)) => {
                    return Err(format!(
                        "codex app-server exited while the turn was still running{why}"
                    ));
                }
                Ok(Event::ExitDrainComplete) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(
                        "codex app-server exited while the turn was still running".to_owned()
                    );
                }
                Err(RecvTimeoutError::Timeout) => {}
            }

            // The files are looked at on a clock rather than per message, so a chatty turn does
            // not stat the cancel marker hundreds of times a second.
            if last_control_poll_at.elapsed() < POLL_INTERVAL || self.pending_turn_end.is_some() {
                continue;
            }
            last_control_poll_at = Instant::now();
            let Some(turn_id) = self.translator.turn_id().cloned() else {
                continue;
            };
            let target = TurnTarget {
                thread: thread_id,
                turn: &turn_id,
            };
            if self.notice_cancellation() {
                if self
                    .cancellation_observed_at
                    .is_some_and(|at| at.elapsed() >= self.timeouts.interrupt_completion)
                {
                    self.mark_sent_steers_unconfirmed(
                        "the turn was cancelled before its delivery was confirmed",
                    );
                    let _ = self.save_closing_message();
                    return Ok(DriverOutcome::Cancelled);
                }
                if !interrupt_attempted {
                    interrupt_attempted = true;
                    // Steers still waiting were never sent, and are not sent into a turn that is
                    // being stopped.
                    for claim in self.mailbox.claim_all() {
                        self.write_steer_reply(
                            &claim,
                            &SteerReply::Rejected {
                                reason: "the consultation is being cancelled".to_owned(),
                            },
                        );
                    }
                    let interrupt = protocol::turn_interrupt_params(target);
                    self.interrupt_request = self
                        .enqueue_request::<methods::TurnInterrupt>(&interrupt)
                        .ok();
                }
                continue;
            }
            for claim in self.mailbox.claim_all() {
                let Some(message) = claim.request.message() else {
                    self.write_steer_reply(
                        &claim,
                        &SteerReply::Rejected {
                            reason: "Codex takes replies as ordinary steers".to_owned(),
                        },
                    );
                    continue;
                };
                let params = protocol::turn_steer_params(target, claim.key(), message);
                match self.enqueue_request::<methods::TurnSteer>(&params) {
                    Ok(request) => self.sent_steers.push(SentSteer {
                        claim,
                        request,
                        answered: false,
                    }),
                    Err(reason) => self.write_steer_reply(&claim, &SteerReply::Rejected { reason }),
                }
            }
        }
    }

    /// Wait for codex to answer the steers still in flight, then write the end of the turn.
    ///
    /// Codex can end the turn before it refuses a steer that came too late for it, and the sender
    /// is told of the refusal rather than left unsure.
    fn close(&mut self, turn_end: &PendingTurnEnd) -> Result<DriverOutcome, String> {
        let deadline = Instant::now() + self.timeouts.steer_settlement;
        while self.sent_steers.iter().any(|steer| !steer.answered) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.events.recv_timeout(remaining) {
                Ok(Event::Message(Message::Response { id, outcome })) => {
                    self.resolve(&id, outcome)?;
                }
                Ok(Event::Message(Message::Request { id, method, params })) => {
                    self.decline(&id, &method, &params)?;
                }
                // The turn is over, and what arrives now is not part of it.
                Ok(Event::Message(Message::Notification { .. }) | Event::Malformed { .. }) => {}
                Ok(Event::OutputClosed(_) | Event::ExitDrainComplete) | Err(_) => break,
            }
        }
        self.mark_sent_steers_unconfirmed("the turn ended before its delivery was confirmed");
        self.save_closing_message()?;
        self.record(&turn_end.events)?;
        Ok(match turn_end.status {
            TurnEndStatus::Interrupted => DriverOutcome::Cancelled,
            TurnEndStatus::Completed | TurnEndStatus::Failed => DriverOutcome::TurnEnded,
        })
    }

    /// Act on the server's answer to one of the driver's own requests.
    fn resolve(&mut self, id: &RequestId, outcome: Result<Value, RpcError>) -> Result<(), String> {
        if self.interrupt_request.as_ref() == Some(id) {
            self.interrupt_request = None;
            return match outcome {
                Ok(_) => Ok(()),
                Err(error) => {
                    let note = self.translator.warning_event(&format!(
                        "codex refused to interrupt the turn: {}",
                        refusal(&error)
                    ));
                    self.record(&[note])
                }
            };
        }
        // A steer that joined the turn before its request was answered is no longer here.
        let Some(index) = self
            .sent_steers
            .iter()
            .position(|steer| steer.request == *id)
        else {
            return Ok(());
        };
        match outcome {
            Ok(_) => {
                if let Some(steer) = self.sent_steers.get_mut(index) {
                    steer.answered = true;
                }
            }
            Err(error) => {
                let steer = self.sent_steers.remove(index);
                let reason = refusal(&error);
                self.write_steer_reply(&steer.claim, &SteerReply::Rejected { reason });
            }
        }
        Ok(())
    }

    /// Record the steer sent as `client_id` where it joined the turn, and tell its sender.
    fn confirm_steer(&mut self, client_id: &str) -> Result<(), String> {
        let Some(index) = self
            .sent_steers
            .iter()
            .position(|steer| steer.claim.key() == client_id)
        else {
            return Ok(());
        };
        let SentSteer { claim, .. } = self.sent_steers.remove(index);
        // Recorded before the sender hears of it, so a transcript read after a successful `steer`
        // always holds the instruction.
        if let Some(message) = claim.request.message()
            && let Err(reason) = self.record(&[CaptureEvent::Steer {
                text: message.to_owned(),
            }])
        {
            self.write_steer_reply(
                &claim,
                &SteerReply::Unconfirmed {
                    reason: format!("codex took it, but agentmux could not record it: {reason}"),
                },
            );
            return Err(reason);
        }
        self.write_steer_reply(&claim, &SteerReply::Accepted);
        Ok(())
    }

    /// Write the turn's closing message to the file a reply is recovered from.
    ///
    /// Written before the terminal event: a turn whose only answer is a plan has no reply in the
    /// capture, and a reader that sees the turn end must find the plan already there, or a
    /// follow-up started in between leaves it unrecoverable.
    /// When the file cannot be written, a plan is written into the capture as the reply instead,
    /// because nothing else would keep it; a reply is already there.
    /// Fails when neither could keep the plan, so the turn is not recorded as answered without
    /// it.
    /// Once kept, it is not kept again, so a plan written into the capture appears there once.
    fn save_closing_message(&mut self) -> Result<(), String> {
        if self.closing_message_saved {
            return Ok(());
        }
        let Some(text) = self.translator.closing_message() else {
            return Ok(());
        };
        if let Err(error) = std::fs::write(self.plan.last_message_path(), text) {
            eprintln!(
                "agentmux: cannot write the closing message to {}: {error}",
                self.plan.last_message_path().display()
            );
            if let Some(plan) = self.translator.uncaptured_plan().map(str::to_owned) {
                let kept = self.translator.agent_message_event(&plan);
                self.record(&[kept])?;
            }
        }
        self.closing_message_saved = true;
        Ok(())
    }

    /// Answer every steer sent that was not seen to join the turn: codex may have taken it, so
    /// neither delivery nor refusal can be claimed.
    fn mark_sent_steers_unconfirmed(&mut self, why: &str) {
        for SentSteer { claim, .. } in std::mem::take(&mut self.sent_steers) {
            self.write_steer_reply(
                &claim,
                &SteerReply::Unconfirmed {
                    reason: why.to_owned(),
                },
            );
        }
    }

    fn write_steer_reply(&self, claim: &ClaimedSteer, reply: &SteerReply) {
        if let Err(error) = self.mailbox.write_reply(claim, reply) {
            eprintln!("agentmux: cannot answer a steered message: {error}");
        }
    }
}

/// What the server said when it refused a request, as the transcript and the caller are told.
fn refusal(error: &RpcError) -> String {
    if error.message.is_empty() {
        "the server gave no reason".to_owned()
    } else {
        error.message.clone()
    }
}
