//! The driver: one opencode turn over `opencode serve --stdio`, so it can be steered while it runs.
//!
//! Launched as `agentmux opencode-serve <plan>` in opencode's place, and a process like the other
//! drivers, as [`crate::driver`] describes.
//! opencode speaks HTTP and server-sent events on a loopback port it announces on stdout; its stdin
//! is only a lease, and closing it shuts the server down.
//!
//! ```text
//! driver                                       opencode serve --stdio
//!                                          <-  {"url": …} on stdout
//!   GET /api/info                          ->  a release this driver knows
//!   GET /api/event                         ->  the event stream, from `server.connected`
//!   GET /api/model, until it is listed     ->  the one model named `provider/id`
//!   POST /api/session, or GET a follow-up's ->  the session agentmux named
//!   DELETE the follow-up's parked steers   ->
//!   POST …/prompt (the question)           ->
//!                                          <-  session.execution.started: steering opens
//!   POST …/prompt, delivery "steer"        ->
//!                                          <-  session.inbox.delivered: that steer was taken
//!   POST …/interrupt (when `cancelling`)   ->
//!                                          <-  session.execution.{succeeded,failed,interrupted}
//!   close stdin, wait for exit, stop what it left running
//! ```
//!
//! Every event of the turn's session goes into the capture as it arrives; [`super::fold`] reads
//! it.
//! Every message id the driver issues carries [`MESSAGE_PREFIX`], so a follow-up deletes only the
//! steers an earlier turn of the driver's left parked, and nothing a plugin queued.
//! A steer is sent with `resume: false`, so one the turn ends without taking stays parked instead
//! of starting a turn of its own.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::delegate::{Billing, Effort, ModelId, SessionRef};
use crate::driver::mailbox::{ClaimedSteer, Mailbox, SteerReply};
use crate::driver::{
    DescendantMonitor, DriverOutcome, DriverTimeouts, LAUNCH_RECORD_WAIT, POLL_INTERVAL, Server,
    adopt_orphans, confirm_launch, contain_descendants, keep_left_running, spawn_server,
    stop_server,
};
use crate::run::layout::TurnDir;

/// The subcommand of the `agentmux` executable that runs [`drive`].
///
/// Hidden from its help: nothing but the run store launches it.
pub const SUBCOMMAND: &str = "opencode-serve";

/// The prefix of every message id the driver issues, the question's and each steer's.
pub const MESSAGE_PREFIX: &str = "msg_agentmux_";

/// The longest one request to opencode may take, so the driver sees a cancellation within it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// Everything the driver needs to run one opencode turn, written into the turn directory before
/// the launch.
///
/// The question is not here: it arrives on the driver's stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodePlan {
    /// The executable to run, `opencode`.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// The model, as `provider/id`.
    pub model: ModelId,
    /// The model's variant, or the provider's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The session the turn runs in.
    pub session: OpencodeSession,
    /// The consultation's own opencode home, which holds its configuration, database and cache.
    pub home: PathBuf,
    /// The directory the delegate reads the project from.
    pub cwd: PathBuf,
    /// The pricing the turn may run on; under [`Billing::Subscription`] the driver scrubs
    /// opencode's environment again.
    pub billing: Billing,
    /// The turn's directory, which holds every file the driver reads or writes besides its
    /// capture.
    pub turn_dir: PathBuf,
}

/// The session one opencode turn runs in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeSession {
    /// Its id, which agentmux chose for the consultation's first turn.
    pub id: SessionRef,
    /// Whether the turn continues it, which then must exist, or creates it.
    pub continues: bool,
}

impl OpencodePlan {
    /// Read a plan the run store wrote.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or is not a plan.
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(std::io::Error::other)
    }

    fn turn(&self) -> TurnDir {
        TurnDir {
            root: self.turn_dir.clone(),
        }
    }

    /// What opencode runs with over the launch's environment: the consultation's own home, the
    /// switches that keep the project's configuration and the user's Claude Code files out, and
    /// `password`.
    fn server_env(&self, password: &str) -> BTreeMap<String, String> {
        let below = |name: &str| self.home.join(name).to_string_lossy().into_owned();
        [
            ("HOME", below("")),
            ("USERPROFILE", below("")),
            ("APPDATA", below("appdata")),
            ("LOCALAPPDATA", below("localappdata")),
            ("XDG_CONFIG_HOME", below("config")),
            ("XDG_DATA_HOME", below("data")),
            ("XDG_STATE_HOME", below("state")),
            ("XDG_CACHE_HOME", below("cache")),
            ("OPENCODE_DISABLE_PROJECT_CONFIG", "1".to_owned()),
            ("OPENCODE_DISABLE_CLAUDE_CODE", "1".to_owned()),
            ("OPENCODE_DISABLE_FREE_MODELS", "1".to_owned()),
            ("OPENCODE_DISABLE_MODELS_FETCH", "1".to_owned()),
            ("OPENCODE_PASSWORD", password.to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }
}

/// Run the turn a plan describes, as the `opencode-serve` subcommand.
///
/// The question is read from stdin and the capture is written to stdout, which the launcher has
/// pointed at the turn's files; a turn that breaks says why on stderr.
/// Nothing is started until the turn's launch record names this process.
/// Returns the process's exit status.
#[must_use]
pub fn drive(plan_path: &Path) -> i32 {
    let plan = match OpencodePlan::read(plan_path) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!(
                "agentmux: cannot read the opencode plan at {}: {err}",
                plan_path.display()
            );
            return 2;
        }
    };
    if let Err(reason) = confirm_launch(&plan.turn(), LAUNCH_RECORD_WAIT) {
        eprintln!("agentmux: {reason}, so opencode was not started");
        return 2;
    }
    let mut question = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut question) {
        eprintln!("agentmux: cannot read the question: {err}");
        return 2;
    }
    if let Err(err) = std::fs::create_dir_all(&plan.home) {
        eprintln!(
            "agentmux: cannot create opencode's home {}: {err}",
            plan.home.display()
        );
        return 1;
    }

    let password = uuid::Uuid::new_v4().simple().to_string();
    let adopting = adopt_orphans();
    contain_descendants();
    let Server {
        mut child,
        to_server,
    } = match spawn_server(
        &plan.program,
        &plan.args,
        &plan.cwd,
        plan.billing,
        &plan.server_env(&password),
    ) {
        Ok(spawned) => spawned,
        Err(err) => {
            eprintln!(
                "agentmux: cannot run `{}`: {err}. Is it installed and on PATH?",
                plan.program
            );
            return 1;
        }
    };
    let descendant_monitor =
        (!cfg!(windows)).then(|| DescendantMonitor::start(child.id(), adopting));
    let Some(from_server) = child.stdout.take() else {
        let left_running = stop_server(
            &mut child,
            to_server,
            descendant_monitor
                .map(DescendantMonitor::stop)
                .unwrap_or_default(),
        );
        keep_left_running(&plan.turn(), left_running);
        eprintln!("agentmux: opencode did not offer stdout");
        return 1;
    };

    let stdout = std::io::stdout();
    let mut capture_writer = stdout.lock();
    let outcome = drive_with(
        &plan,
        &question,
        &mut capture_writer,
        BufReader::new(from_server),
        &password,
        &mut || !matches!(child.try_wait(), Ok(None)),
        DriverTimeouts::default(),
    );
    let recorded_descendants = descendant_monitor
        .map(DescendantMonitor::stop)
        .unwrap_or_default();
    // opencode's input is its lease: it stays open until here, so a turn is never shut down
    // before it has ended or been cancelled.
    let left_running = stop_server(&mut child, to_server, recorded_descendants);
    if outcome != DriverOutcome::Cancelled {
        keep_left_running(&plan.turn(), left_running);
    }
    if let DriverOutcome::Failed(reason) = &outcome {
        eprintln!("agentmux: {reason}");
    }
    outcome.exit_code()
}

/// Run one turn against an opencode server that announces its address on `from_server` and takes
/// `password`.
///
/// This is all of [`drive`] but the process: a test drives it against a scripted server.
/// `server_exited` says whether opencode has gone.
pub fn drive_with(
    plan: &OpencodePlan,
    question: &str,
    capture_writer: &mut dyn Write,
    from_server: impl BufRead + Send + 'static,
    password: &str,
    server_exited: &mut dyn FnMut() -> bool,
    timeouts: DriverTimeouts,
) -> DriverOutcome {
    let (announce, announced) = channel();
    std::thread::spawn(move || read_announcements(from_server, &announce));
    let credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut driver = TurnDriver {
        plan,
        capture_writer,
        server_exited,
        timeouts,
        mailbox: Mailbox::new(plan.turn().steer_dir()),
        agent,
        authorization: format!("Basic {credentials}"),
        base_url: String::new(),
        setup_deadline: Instant::now() + timeouts.setup_response,
        cancellation_observed_at: None,
        started: false,
        ended: false,
        steers: Vec::new(),
    };
    let outcome = match driver.set_up(&announced) {
        Ok(feed) => match driver.prompt(question) {
            Ok(()) => driver.follow(&feed).unwrap_or_else(DriverOutcome::Failed),
            Err(SetupExit::Cancelled) => DriverOutcome::Cancelled,
            Err(SetupExit::Failed(reason)) => DriverOutcome::Failed(reason),
        },
        Err(SetupExit::Cancelled) => DriverOutcome::Cancelled,
        Err(SetupExit::Failed(reason)) => DriverOutcome::Failed(reason),
    };
    driver.answer_unsettled_steers();
    outcome
}

/// Hand opencode's first line, the address it announces, to the driver, and drain the rest so
/// opencode never blocks on a full pipe.
fn read_announcements(from_server: impl BufRead, announce: &Sender<String>) {
    for line in from_server.lines() {
        let Ok(line) = line else { return };
        // Only the first line is read, and the rest wait unread until the turn is over.
        let _ = announce.send(line);
    }
}

/// What the event stream hands over.
enum Feed {
    /// The data of one event.
    Event(String),
    /// The stream ended or broke, with what the read said about why.
    Lost(String),
}

/// Open opencode's event stream and hand over each event's data until it ends.
///
/// opencode writes each event as one `data:` line and a blank line, and a heartbeat as a comment.
fn read_feed(agent: &ureq::Agent, request: ureq::http::Request<()>, feed: &Sender<Feed>) {
    let response = match agent.run(request) {
        Ok(response) if response.status() == 200 => response,
        Ok(response) => {
            let _ = feed.send(Feed::Lost(format!(": opened with {}", response.status())));
            return;
        }
        Err(err) => {
            let _ = feed.send(Feed::Lost(format!(": {err}")));
            return;
        }
    };
    let mut data = String::new();
    for line in BufReader::new(response.into_body().into_reader()).lines() {
        let line = match line {
            Ok(line) => line,
            Err(err) => {
                let _ = feed.send(Feed::Lost(format!(": {err}")));
                return;
            }
        };
        if line.is_empty() {
            if !data.is_empty() && feed.send(Feed::Event(std::mem::take(&mut data))).is_err() {
                return;
            }
        } else if let Some(field) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(field.strip_prefix(' ').unwrap_or(field));
        }
    }
    let _ = feed.send(Feed::Lost(String::new()));
}

/// Why a turn stopped before its question was sent.
enum SetupExit {
    /// The caller cancelled.
    Cancelled,
    /// opencode refused, went away, or the capture could not be written.
    Failed(String),
}

/// One answer of opencode's.
struct Reply {
    status: u16,
    body: Value,
}

/// A steer sent to opencode and not seen taken.
struct IssuedSteer {
    id: String,
    claim: ClaimedSteer,
}

struct TurnDriver<'a> {
    plan: &'a OpencodePlan,
    capture_writer: &'a mut dyn Write,
    server_exited: &'a mut dyn FnMut() -> bool,
    timeouts: DriverTimeouts,
    mailbox: Mailbox,
    agent: ureq::Agent,
    authorization: String,
    /// The origin opencode announced.
    base_url: String,
    /// When everything before the question must be done.
    setup_deadline: Instant,
    /// When the driver first saw the caller's cancellation.
    cancellation_observed_at: Option<Instant>,
    /// Whether opencode started executing the question, which is when it takes a steer.
    started: bool,
    /// Whether the session's terminal event arrived.
    ended: bool,
    steers: Vec<IssuedSteer>,
}

impl TurnDriver<'_> {
    /// Append one line to the capture, flushed at once so a `tail` sees it.
    fn record(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.capture_writer, "{line}")
            .and_then(|()| self.capture_writer.flush())
            .map_err(|err| format!("cannot write the event capture: {err}"))
    }

    /// Whether the caller has cancelled, remembering when the driver first saw it.
    fn notice_cancellation(&mut self) -> bool {
        if self.cancellation_observed_at.is_none() && self.plan.turn().cancelling().exists() {
            self.cancellation_observed_at = Some(Instant::now());
        }
        self.cancellation_observed_at.is_some()
    }

    /// Whether the cancellation's grace is over.
    fn cancellation_grace_over(&self) -> bool {
        self.cancellation_observed_at
            .is_some_and(|at| at.elapsed() >= self.timeouts.interrupt_completion)
    }

    /// Send opencode `method` on `path`, with `body` as JSON when there is one.
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Reply, String> {
        // Bounded by the cancellation's grace once there is one, so no request outlasts it.
        let timeout = match self.cancellation_observed_at {
            Some(at) => (at + self.timeouts.interrupt_completion)
                .saturating_duration_since(Instant::now())
                .min(REQUEST_TIMEOUT),
            None => REQUEST_TIMEOUT,
        };
        let builder = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base_url))
            .header("authorization", &self.authorization);
        let failed =
            |err: &dyn std::fmt::Display| format!("opencode's `{method} {path}` failed: {err}");
        let sent = match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(body.to_string())
                .map(|request| self.run(request, timeout)),
            None => builder.body(()).map(|request| self.run(request, timeout)),
        };
        let mut response = sent
            .map_err(|err| failed(&err))?
            .map_err(|err| failed(&err))?;
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|err| failed(&err))?;
        Ok(Reply {
            status: response.status().as_u16(),
            body: serde_json::from_str(&text).unwrap_or(Value::String(text)),
        })
    }

    fn run<S: ureq::AsSendBody>(
        &self,
        request: ureq::http::Request<S>,
        timeout: Duration,
    ) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(Some(timeout))
            .build();
        self.agent.run(request)
    }

    /// [`Self::request`] for a step opencode must take, which fails the turn unless it answered
    /// `ok`.
    fn expect(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        ok: u16,
    ) -> Result<Value, String> {
        let Reply { status, body } = self.request(method, path, body)?;
        if status != ok {
            return Err(format!(
                "opencode answered `{method} {path}` with {status}: {body}"
            ));
        }
        Ok(body)
    }

    /// Try `attempt` until it yields, the setup deadline passes, which yields `None`, or the
    /// caller cancels.
    fn poll<T>(
        &mut self,
        mut attempt: impl FnMut(&mut Self) -> Result<Option<T>, String>,
    ) -> Result<Option<T>, SetupExit> {
        loop {
            if self.notice_cancellation() {
                return Err(SetupExit::Cancelled);
            }
            if let Some(found) = attempt(self).map_err(SetupExit::Failed)? {
                return Ok(Some(found));
            }
            if Instant::now() >= self.setup_deadline {
                return Ok(None);
            }
            if (self.server_exited)() {
                return Err(SetupExit::Failed(
                    "opencode exited before the turn started".to_owned(),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Reach the server, check its release, open its event stream, find the model and open the
    /// session, all within the setup deadline.
    ///
    /// Returns the event stream.
    fn set_up(&mut self, announced: &Receiver<String>) -> Result<Receiver<Feed>, SetupExit> {
        let setup_response = self.timeouts.setup_response;
        let deadline = |what: &str| {
            SetupExit::Failed(format!("opencode did not {what} within {setup_response:?}"))
        };
        let url = self
            .poll(|_| match announced.try_recv() {
                Ok(line) => Ok(Some(line)),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => {
                    Err("opencode exited before it announced its address".to_owned())
                }
            })?
            .ok_or_else(|| deadline("announce its address"))?;
        self.base_url = loopback_origin(&url).ok_or_else(|| {
            SetupExit::Failed(format!(
                "opencode announced `{url}`, which is no loopback HTTP origin"
            ))
        })?;

        // The routes come up after the address is announced, answering 503 until then.
        let version = self
            .poll(|driver| {
                let Reply { status, body } = driver.request("GET", "/api/info", None)?;
                match status {
                    200 => Ok(Some(text(&body, "version").to_owned())),
                    503 => Ok(None),
                    _ => Err(format!(
                        "opencode answered `GET /api/info` with {status}: {body}"
                    )),
                }
            })?
            .ok_or_else(|| deadline("come up"))?;
        if !supported_release(&version) {
            return Err(SetupExit::Failed(format!(
                "opencode {version} is not a release agentmux drives: it needs 2.4.1 or a later \
                 2.x"
            )));
        }

        let (feed_sender, feed) = channel();
        let events = ureq::http::Request::builder()
            .uri(format!("{}/api/event", self.base_url))
            .header("authorization", &self.authorization)
            .header("accept", "text/event-stream")
            .body(())
            .map_err(|err| SetupExit::Failed(err.to_string()))?;
        let agent = self.agent.clone();
        std::thread::spawn(move || read_feed(&agent, events, &feed_sender));
        self.poll(|_| match feed.try_recv() {
            Ok(Feed::Event(data)) => Ok((event_type(&data) == "server.connected").then_some(())),
            Ok(Feed::Lost(why)) => Err(format!("opencode's event stream ended at once{why}")),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err("opencode's event stream ended at once".to_owned())
            }
        })?
        .ok_or_else(|| deadline("open its event stream"))?;

        // The catalog fills in while opencode's provider plugins settle.
        let wanted = self.plan.model.as_str();
        let mut offered: Vec<String> = Vec::new();
        let model = self.poll(|driver| {
            let models = driver.expect("GET", "/api/model", None, 200)?;
            let models = models
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            offered = models.iter().map(model_name).collect();
            Ok(models.into_iter().find(|model| model_name(model) == wanted))
        })?;
        let Some(model) = model else {
            return Err(SetupExit::Failed(format!(
                "opencode does not offer `{wanted}`; it offers: {}",
                offered.join(", ")
            )));
        };
        let mut model_ref = serde_json::Map::new();
        model_ref.insert("providerID".to_owned(), json!(text(&model, "providerID")));
        model_ref.insert("id".to_owned(), json!(text(&model, "id")));
        if let Some(effort) = &self.plan.effort {
            let mut variants = vec!["default"];
            if let Some(listed) = model.get("variants").and_then(Value::as_array) {
                variants.extend(listed.iter().map(|variant| text(variant, "id")));
            }
            if !variants.contains(&effort.as_str()) {
                return Err(SetupExit::Failed(format!(
                    "`{wanted}` has no variant `{effort}`; it has `{}`",
                    variants.join("`, `")
                )));
            }
            model_ref.insert("variant".to_owned(), json!(effort.as_str()));
        }

        self.open_session(&Value::Object(model_ref))
            .map_err(SetupExit::Failed)?;
        Ok(feed)
    }

    /// Create the session, or find the one a follow-up continues, name it in the capture, and
    /// delete the steers an earlier turn left parked in it.
    fn open_session(&mut self, model_ref: &Value) -> Result<(), String> {
        let id = self.plan.session.id.as_str().to_owned();
        let path = format!("/api/session/{id}");
        let session = if self.plan.session.continues {
            let Reply { status, body } = self.request("GET", &path, None)?;
            if status == 404 {
                return Err(format!(
                    "opencode has no session `{id}`, which this follow-up continues"
                ));
            }
            if status != 200 {
                return Err(format!(
                    "opencode answered `GET {path}` with {status}: {body}"
                ));
            }
            body
        } else {
            // Read-only: the last matching rule wins, and a tool every rule denies is not even
            // offered to the model. A title spares opencode the model call that would name it.
            let rules = json!([
                {"action": "*", "resource": "*", "effect": "deny"},
                {"action": "read", "resource": "*", "effect": "allow"},
                {"action": "grep", "resource": "*", "effect": "allow"},
                {"action": "glob", "resource": "*", "effect": "allow"},
            ]);
            let create = json!({
                "id": id,
                "title": "agentmux consultation",
                "model": model_ref,
                "permissions": rules,
            });
            self.expect("POST", "/api/session", Some(&create), 200)?
        };
        let found = session.pointer("/data/id").and_then(Value::as_str);
        if found != Some(id.as_str()) {
            return Err(format!(
                "opencode opened the session `{}`, not `{id}`",
                found.unwrap_or("")
            ));
        }
        self.record(&json!({"type": "session", "id": id}).to_string())?;

        if self.plan.session.continues {
            let inbox = self.expect("GET", &format!("{path}/inbox"), None, 200)?;
            let parked = inbox
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in parked {
                let item_id = text(&item, "id");
                if item_id.starts_with(MESSAGE_PREFIX) {
                    self.expect("DELETE", &format!("{path}/inbox/{item_id}"), None, 204)?;
                }
            }
        }
        Ok(())
    }

    /// Send the question, unless the caller has cancelled.
    fn prompt(&mut self, question: &str) -> Result<(), SetupExit> {
        if self.notice_cancellation() {
            return Err(SetupExit::Cancelled);
        }
        let path = format!("/api/session/{}/prompt", self.plan.session.id.as_str());
        let prompt = json!({"id": message_id(), "text": question});
        self.expect("POST", &path, Some(&prompt), 200)
            .map(drop)
            .map_err(SetupExit::Failed)
    }

    /// Follow the turn from its question until its session's terminal event, steering it and
    /// honouring a cancellation.
    ///
    /// A cancellation interrupts the execution once it has started; before that the driver
    /// sends nothing and waits within the grace.
    fn follow(&mut self, feed: &Receiver<Feed>) -> Result<DriverOutcome, String> {
        let start_deadline = Instant::now() + self.timeouts.setup_response;
        let mut interrupt_sent = false;
        let mut last_control_poll_at = Instant::now();
        loop {
            match feed.recv_timeout(POLL_INTERVAL) {
                Ok(Feed::Event(data)) => {
                    if let Some(outcome) = self.handle_event(&data)? {
                        return Ok(outcome);
                    }
                }
                Ok(Feed::Lost(why)) => {
                    return Err(format!(
                        "opencode's event stream ended before the turn did{why}, so its capture \
                         is incomplete"
                    ));
                }
                Err(RecvTimeoutError::Timeout) if (self.server_exited)() => {
                    return Err("opencode exited before the turn ended".to_owned());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("opencode's event stream ended before the turn did".to_owned());
                }
            }
            // The files are looked at on a clock rather than per event.
            if last_control_poll_at.elapsed() < POLL_INTERVAL {
                continue;
            }
            last_control_poll_at = Instant::now();
            if self.notice_cancellation() {
                if self.cancellation_grace_over() {
                    return Ok(DriverOutcome::Cancelled);
                }
                if self.started && !interrupt_sent {
                    interrupt_sent = true;
                    let path = format!("/api/session/{}/interrupt", self.plan.session.id.as_str());
                    // One that failed leaves the turn to the grace, which ends it cancelled all
                    // the same.
                    if let Err(reason) = self.expect("POST", &path, None, 200) {
                        eprintln!("agentmux: {reason}");
                    }
                }
                continue;
            }
            if !self.started && Instant::now() >= start_deadline {
                return Err(format!(
                    "opencode did not start the question within {:?}",
                    self.timeouts.setup_response
                ));
            }
            if self.started
                && let Some(claim) = self.mailbox.claim_next()
            {
                self.steer(claim);
            }
        }
    }

    /// Record one event of the turn's session, and act on what it says.
    ///
    /// Returns how the turn ended once its terminal event arrived.
    fn handle_event(&mut self, data: &str) -> Result<Option<DriverOutcome>, String> {
        let event: Value = serde_json::from_str(data).map_err(|err| {
            format!(
                "opencode's event stream lost its framing ({err}), so its capture is incomplete"
            )
        })?;
        let session = self.plan.session.id.as_str();
        if event.pointer("/data/sessionID").and_then(Value::as_str) != Some(session) {
            return Ok(None);
        }
        let kind = text(&event, "type");
        // An execution the cancellation interrupted ends as the store records it.
        if kind == "session.execution.interrupted" && self.cancellation_observed_at.is_some() {
            self.ended = true;
            return Ok(Some(DriverOutcome::Cancelled));
        }
        self.record(data)?;
        match kind {
            "session.execution.started" => self.started = true,
            "session.inbox.delivered" => {
                let inbox_id = event.pointer("/data/inboxID").and_then(Value::as_str);
                if let Some(at) = self
                    .steers
                    .iter()
                    .position(|steer| Some(steer.id.as_str()) == inbox_id)
                {
                    let IssuedSteer { claim, .. } = self.steers.remove(at);
                    self.deliver(&claim)?;
                }
            }
            // With every tool allowed or denied by a rule, only a plugin can ask.
            "permission.asked" => {
                let path = format!(
                    "/api/session/{session}/permission/{}/reply",
                    event
                        .pointer("/data/id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                );
                self.expect("POST", &path, Some(&json!({"decision": "reject"})), 204)?;
            }
            "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted" => {
                self.ended = true;
                return Ok(Some(DriverOutcome::TurnEnded));
            }
            _ => {}
        }
        Ok(None)
    }

    /// Record a steer opencode took, then tell its sender.
    fn deliver(&mut self, claim: &ClaimedSteer) -> Result<(), String> {
        let steer = json!({"type": "agentmux.steer", "text": claim.text}).to_string();
        if let Err(reason) = self.record(&steer) {
            self.write_steer_reply(
                claim,
                &SteerReply::Unconfirmed {
                    reason: format!("opencode took it, but agentmux could not record it: {reason}"),
                },
            );
            return Err(reason);
        }
        self.write_steer_reply(claim, &SteerReply::Accepted);
        Ok(())
    }

    /// Queue a steer for opencode's next step boundary.
    ///
    /// A steer opencode refused is rejected; one whose request broke stays issued, since opencode
    /// may have queued it.
    fn steer(&mut self, claim: ClaimedSteer) {
        let id = message_id();
        let path = format!("/api/session/{}/prompt", self.plan.session.id.as_str());
        let body = json!({"id": id, "text": claim.text, "delivery": "steer", "resume": false});
        match self.request("POST", &path, Some(&body)) {
            Ok(Reply { status: 200, .. }) | Err(_) => self.steers.push(IssuedSteer { id, claim }),
            Ok(Reply { status, body }) => self.write_steer_reply(
                &claim,
                &SteerReply::Rejected {
                    reason: format!("opencode refused it with {status}: {body}"),
                },
            ),
        }
    }

    /// Answer every steer opencode was sent and was not seen to take, and every request still
    /// waiting in the mailbox, which is rejected.
    ///
    /// A steer sent is rejected once the session's terminal event says the turn ended without it,
    /// and stays parked for the next follow-up to delete; without that event it is unconfirmed.
    fn answer_unsettled_steers(&mut self) {
        let sent_reply = if self.ended {
            SteerReply::Rejected {
                reason: "the turn ended before opencode took it".to_owned(),
            }
        } else {
            SteerReply::Unconfirmed {
                reason: "the turn stopped before opencode was seen to take it".to_owned(),
            }
        };
        for IssuedSteer { claim, .. } in std::mem::take(&mut self.steers) {
            self.write_steer_reply(&claim, &sent_reply);
        }
        for claim in self.mailbox.claim_all() {
            self.write_steer_reply(
                &claim,
                &SteerReply::Rejected {
                    reason: "the turn ended before it was sent".to_owned(),
                },
            );
        }
    }

    fn write_steer_reply(&self, claim: &ClaimedSteer, reply: &SteerReply) {
        if let Err(err) = self.mailbox.write_reply(claim, reply) {
            eprintln!("agentmux: cannot answer a steered message: {err}");
        }
    }
}

/// A new message id of the driver's.
fn message_id() -> String {
    format!("{MESSAGE_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

/// The origin in opencode's announcement, `{"url": …}`, when it is plain HTTP on loopback.
fn loopback_origin(announcement: &str) -> Option<String> {
    let line: Value = serde_json::from_str(announcement).ok()?;
    let authority = text(&line, "url")
        .strip_prefix("http://")?
        .trim_end_matches('/');
    let (host, port) = authority.rsplit_once(':')?;
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    (loopback && !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| format!("http://{authority}"))
}

/// Whether `version` is of the release line this driver was checked against: 2.4.1 or a later
/// 2.x.
///
/// Earlier 2.x releases read the catalog's `GITHUB_TOKEN` as a Copilot login.
fn supported_release(version: &str) -> bool {
    let mut numbers = version
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().ok());
    match (numbers.next(), numbers.next(), numbers.next()) {
        (Some(Some(major)), Some(Some(minor)), Some(Some(patch))) => {
            major == 2 && (minor, patch) >= (4, 1)
        }
        _ => false,
    }
}

/// A catalog model's name, `provider/id`.
fn model_name(model: &Value) -> String {
    format!("{}/{}", text(model, "providerID"), text(model, "id"))
}

/// The `type` of an event's data, or nothing.
fn event_type(data: &str) -> String {
    serde_json::from_str::<Value>(data)
        .map(|event| text(&event, "type").to_owned())
        .unwrap_or_default()
}

/// The string at `key` of `value`, or nothing.
fn text<'v>(value: &'v Value, key: &str) -> &'v str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}
