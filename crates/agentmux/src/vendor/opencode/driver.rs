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
//!                                          <-  session.inbox.delivered: the question was taken,
//!                                              and steering opens
//!   POST …/prompt, delivery "steer"        ->
//!                                          <-  session.inbox.delivered: that steer was taken
//!   POST …/interrupt (when `cancelling`)   ->
//!                                          <-  session.execution.{succeeded,failed,interrupted}
//!   close stdin, wait for exit, stop what it left running
//! ```
//!
//! Every event of the turn's session goes into the capture as it arrives, and the driver adds what
//! it decided from them, `agentmux.question.taken` and `agentmux.turn.ended`, which
//! [`super::fold`] goes by.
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

use crate::attachment::{self, KeptImage};
use crate::config::NamedProvider;
use crate::delegate::{Billing, Effort, ModelId, SessionRef};
use crate::driver::mailbox::{ClaimedSteer, Mailbox, SteerReply, SteerRequest};
use crate::driver::{
    DescendantMonitor, DriverOutcome, DriverTimeouts, LAUNCH_RECORD_WAIT, POLL_INTERVAL,
    QUESTION_REPLY_TIMEOUT, Server, adopt_orphans, confirm_launch, contain_descendants,
    copy_stderr_redacted, drain_stderr, keep_left_running, spawn_server, stop_server,
};
use crate::run::layout::TurnDir;

use super::questions::{QuestionForm, form_id};

/// The subcommand of the `agentmux` executable that runs [`drive`].
///
/// Hidden from its help: nothing but the run store launches it.
pub const SUBCOMMAND: &str = "opencode-serve";

/// The prefix of every message id the driver issues, the question's and each steer's.
pub const MESSAGE_PREFIX: &str = "msg_agentmux_";

/// The longest one request may take once the question is sent, so the driver soon sees the next
/// event, steer or cancellation.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// The most of an answer that is read, in bytes.
///
/// opencode repeats a question's images in its answer to the prompt and in the inbox, where a
/// question that was never taken waits.
const RESPONSE_LIMIT: u64 = 64 << 20;

/// The provider package opencode 2.4.1 drives an OpenAI-compatible endpoint with.
const OPENAI_COMPATIBLE: &str = "@opencode/ai/providers/openai-compatible";

/// The variable that carries a keyed provider's key to the driver and on to opencode, where only
/// the provider the driver generates reads it.
///
/// It is a billing name, so every scrub removes it; the driver hands it to opencode after its own.
pub const KEY_ENV: &str = "AGENTMUX_OPENCODE_API_KEY";

/// What stands in for a value of opencode's that holds the provider's key.
const REDACTED: &str = "[redacted]";

/// The fields of an event the driver routes it by, which it cannot redact without changing where
/// the event goes.
const ROUTING: [&str; 6] = [
    "/type",
    "/data/sessionID",
    "/data/inboxID",
    "/data/id",
    "/data/form/sessionID",
    "/data/form/id",
];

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
    /// The user's opencode configuration directory, which opencode reads in place of the home's
    /// when the consultation loads the user's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_config: Option<PathBuf>,
    /// The directory the delegate reads the project from.
    pub cwd: PathBuf,
    /// The directories outside `cwd` the delegate may read too, such as the transcript a
    /// `continue_fresh` points at.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_dirs: Vec<PathBuf>,
    /// The turn's directory, which holds every file the driver reads or writes besides its
    /// capture.
    pub turn_dir: PathBuf,
    /// The configured provider the model selects, which opencode is handed; absent for a model of
    /// opencode's own catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<NamedProvider>,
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

    /// Whether the plan's provider reads a key, which then reaches opencode and must reach nothing
    /// the driver writes.
    fn keyed(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|named| named.provider.api_key_env.is_some())
    }

    /// What opencode runs with over the launch's environment: [`home_env`] for the consultation's
    /// own home, `password`, and the plan's provider with `key`, a keyed provider's key.
    fn server_env(&self, password: &str, key: Option<&str>) -> BTreeMap<String, String> {
        let provider = self.provider.as_ref().map(config_content);
        let key = key
            .filter(|_| self.keyed())
            .map(|key| (KEY_ENV, key.to_owned()));
        let mut env = home_env(&self.home, self.user_config.as_deref());
        env.extend(
            [("OPENCODE_PASSWORD", password.to_owned())]
                .into_iter()
                .chain(provider.map(|content| ("OPENCODE_CONFIG_CONTENT", content)))
                .chain(key)
                .map(|(name, value)| (name.to_owned(), value)),
        );
        env
    }
}

/// What gives opencode `home` for its own: every directory it keeps something in, the switches
/// that keep the project's configuration and the user's Claude Code files out, and `user_config`,
/// the configuration directory it may read.
pub(super) fn home_env(home: &Path, user_config: Option<&Path>) -> BTreeMap<String, String> {
    let below = |name: &str| home.join(name).to_string_lossy().into_owned();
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
    ]
    .into_iter()
    .chain(user_config.map(|dir| ("OPENCODE_CONFIG_DIR", dir.to_string_lossy().into_owned())))
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

/// opencode's configuration for `provider` alone, in opencode 2.4.1's shape: an OpenAI-compatible
/// endpoint, the variable its key is read from, and each model's limits and efforts.
///
/// Built from the machine file's fields, which hold no `{`, so opencode substitutes nothing into
/// it.
/// Listed efforts become the model's variants, each sent as `reasoning_effort`.
fn config_content(NamedProvider { id, provider }: &NamedProvider) -> String {
    let models: serde_json::Map<String, Value> = provider
        .models
        .iter()
        .map(|(model, limits)| {
            let mut limit = serde_json::Map::new();
            limit.insert("context".to_owned(), json!(limits.context));
            if let Some(output) = limits.output {
                limit.insert("output".to_owned(), json!(output));
            }
            let mut definition = serde_json::Map::new();
            definition.insert("limit".to_owned(), Value::Object(limit));
            if !limits.efforts.is_empty() {
                let reasoning = json!({ "supported": true, "effort": limits.efforts });
                definition.insert("capabilities".to_owned(), json!({ "reasoning": reasoning }));
            }
            (model.clone(), Value::Object(definition))
        })
        .collect();
    let mut definition = serde_json::Map::new();
    definition.insert("package".to_owned(), json!(OPENAI_COMPATIBLE));
    definition.insert(
        "settings".to_owned(),
        json!({ "baseURL": provider.base_url }),
    );
    if provider.api_key_env.is_some() {
        definition.insert("env".to_owned(), json!([KEY_ENV]));
    }
    definition.insert("models".to_owned(), Value::Object(models));
    let mut providers = serde_json::Map::new();
    providers.insert(id.clone(), Value::Object(definition));
    let mut config = json!({ "providers": providers });
    config.sort_all_objects();
    config.to_string()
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
    // An empty key is no key: there is nothing to keep out of what opencode says.
    let key = crate::host_env()
        .remove(KEY_ENV)
        .filter(|key| !key.is_empty());
    let adopting = adopt_orphans();
    contain_descendants();
    let Server {
        mut child,
        to_server,
        // Scrubbed whatever the turn's pricing: opencode bills only the key the driver hands it.
    } = match spawn_server(
        &plan.program,
        &plan.args,
        &plan.cwd,
        Billing::Subscription,
        &plan.server_env(&password, key.as_deref()),
        // Piped where it can hold the key, which the copier below replaces.
        key.is_some(),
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
    let stderr_copier = key
        .as_deref()
        .and_then(|key| copy_stderr_redacted(&mut child, key));
    let descendant_monitor =
        (!cfg!(windows)).then(|| DescendantMonitor::start(child.id(), adopting));
    let Some(from_server) = child.stdout.take() else {
        let left_running = stop_server(
            &mut child,
            to_server,
            descendant_monitor
                .map(DescendantMonitor::stop)
                .unwrap_or_default(),
            &[],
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
        key.as_deref(),
        &mut || !matches!(child.try_wait(), Ok(None)),
        DriverTimeouts::default(),
    );
    let recorded_descendants = descendant_monitor
        .map(DescendantMonitor::stop)
        .unwrap_or_default();
    // opencode's input is its lease: it stays open until here, so a turn is never shut down
    // before it has ended or been cancelled.
    let left_running = stop_server(&mut child, to_server, recorded_descendants, &[]);
    // What opencode said last reaches the turn's stderr before the driver's own reason does.
    drain_stderr(stderr_copier);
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
/// `key` is a keyed provider's key, which the driver keeps out of the capture and every reason it
/// gives.
/// `server_exited` says whether opencode has gone.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a separate input of one turn that a test of a scripted server supplies \
              apart; grouping the password and the key would only hide which secret is which"
)]
pub fn drive_with(
    plan: &OpencodePlan,
    question: &str,
    capture_writer: &mut dyn Write,
    from_server: impl BufRead + Send + 'static,
    password: &str,
    key: Option<&str>,
    server_exited: &mut dyn FnMut() -> bool,
    timeouts: DriverTimeouts,
) -> DriverOutcome {
    let (announce, announced) = channel();
    std::thread::spawn(move || read_announcement(from_server, &announce));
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
        key: key.filter(|key| !key.is_empty()),
        agent,
        authorization: format!("Basic {credentials}"),
        base_url: String::new(),
        deadline: Some(Instant::now() + timeouts.setup_response),
        cancelled: false,
        question_id: message_id(),
        prompted: false,
        delivered: false,
        ended: false,
        steers: Vec::new(),
        forms: BTreeMap::new(),
    };
    let outcome = match driver
        .set_up(&announced)
        .and_then(|feed| driver.follow(&feed, question))
    {
        Ok(outcome) => outcome,
        Err(Stop::Cancelled) => DriverOutcome::Cancelled,
        Err(Stop::Failed(reason)) => DriverOutcome::Failed(reason),
    };
    driver.answer_unsettled_steers();
    outcome
}

/// Hand opencode's first line, the address it announces, to the driver, and discard the rest so
/// opencode never blocks on a full pipe.
fn read_announcement(mut from_server: impl BufRead, announce: &Sender<String>) {
    let mut line = String::new();
    if from_server.read_line(&mut line).is_ok_and(|read| read > 0) {
        let _ = announce.send(line.trim_end().to_owned());
    }
    let _ = std::io::copy(&mut from_server, &mut std::io::sink());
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

/// Why a turn stopped before its terminal event.
enum Stop {
    /// The caller cancelled before the question was sent.
    Cancelled,
    /// opencode refused, went away, or the capture could not be written.
    Failed(String),
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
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

enum OpenForm {
    Waiting {
        form: QuestionForm,
        expires: Instant,
    },
    Sent(ClaimedSteer),
}

struct TurnDriver<'a> {
    plan: &'a OpencodePlan,
    capture_writer: &'a mut dyn Write,
    server_exited: &'a mut dyn FnMut() -> bool,
    timeouts: DriverTimeouts,
    mailbox: Mailbox,
    /// A keyed provider's key, which [`scrub`] keeps out of whatever the driver takes from
    /// opencode.
    key: Option<&'a str>,
    agent: ureq::Agent,
    authorization: String,
    /// The origin opencode announced.
    base_url: String,
    /// When the step under way must be done: the setup, opencode taking the question, or the
    /// cancellation's grace; nothing bounds a question opencode took.
    deadline: Option<Instant>,
    /// Whether the driver has seen the caller's cancellation.
    cancelled: bool,
    /// The question's message id, which `session.inbox.delivered` names once opencode takes it.
    question_id: String,
    /// Whether the question was sent, after which a cancellation interrupts it rather than stopping
    /// the setup.
    prompted: bool,
    /// Whether opencode took the question, which opens steering and gives an interrupt something
    /// to stop.
    delivered: bool,
    /// Whether the session's terminal event arrived.
    ended: bool,
    steers: Vec<IssuedSteer>,
    forms: BTreeMap<String, OpenForm>,
}

impl TurnDriver<'_> {
    /// Append one line to the capture, flushed at once so a `tail` sees it.
    /// Fail the setup on a model or variant opencode does not offer, saying so in the capture,
    /// which the turn reads as a model that is unavailable whatever else the driver's stderr says.
    fn unavailable(&mut self, detail: String) -> Stop {
        let line = json!({"type": "agentmux.model.unavailable", "detail": detail}).to_string();
        match self.record(&line) {
            Ok(()) => Stop::Failed(detail),
            Err(error) => Stop::Failed(error),
        }
    }

    fn record(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.capture_writer, "{line}")
            .and_then(|()| self.capture_writer.flush())
            .map_err(|err| format!("cannot write the event capture: {err}"))
    }

    /// Whether the caller has cancelled.
    ///
    /// Once the driver sees it, the cancellation's grace is the deadline of whatever is under way.
    fn notice_cancellation(&mut self) -> bool {
        if !self.cancelled && self.plan.turn().cancelling().exists() {
            self.cancelled = true;
            self.deadline = Some(Instant::now() + self.timeouts.interrupt_completion);
        }
        self.cancelled
    }

    fn deadline_passed(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Send opencode `method` on `path`, with `body` as JSON when there is one.
    ///
    /// Until the question is sent, a request may take all the time the setup has left, because
    /// opencode loads its plugins and opens its database while it answers the first ones, and a
    /// cancellation ends the wait for it at once.
    /// Nothing is sent once the caller has cancelled before the question went.
    fn request(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Reply, Stop> {
        if !self.prompted && self.notice_cancellation() {
            return Err(Stop::Cancelled);
        }
        let time_left = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let timeout = if self.prompted {
            Some(time_left.map_or(REQUEST_TIMEOUT, |left| left.min(REQUEST_TIMEOUT)))
        } else {
            time_left
        };
        let failed =
            |err: &dyn std::fmt::Display| format!("opencode's `{method} {path}` failed: {err}");
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base_url))
            .header("authorization", &self.authorization);
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder
            .body(body.map(Value::to_string).unwrap_or_default())
            .map_err(|err| failed(&err))?;
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(timeout)
            .build();
        let agent = self.agent.clone();
        let (answer, answered) = channel();
        std::thread::spawn(move || {
            let read = agent.run(request).and_then(|mut response| {
                let text = response
                    .body_mut()
                    .with_config()
                    .limit(RESPONSE_LIMIT)
                    .read_to_string()?;
                Ok((response.status().as_u16(), text))
            });
            // Nobody waits for it any more once the caller has cancelled.
            let _ = answer.send(read);
        });
        let (status, text) = loop {
            match answered.recv_timeout(POLL_INTERVAL) {
                Ok(read) => break read.map_err(|err| failed(&err))?,
                Err(RecvTimeoutError::Timeout) if !self.prompted && self.notice_cancellation() => {
                    return Err(Stop::Cancelled);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Stop::Failed(failed(&"no answer was read")));
                }
            }
        };
        let parsed = serde_json::from_str::<Value>(&text);
        let Some(key) = self.key else {
            return Ok(Reply {
                status,
                body: parsed.unwrap_or(Value::String(text)),
            });
        };
        // A body that cannot be checked or redacted is left out.
        let body = match parsed {
            Ok(mut body) => match scrub(&mut body, key) {
                Scrubbed::Clean | Scrubbed::Redacted => body,
                Scrubbed::Unredactable => Value::Null,
            },
            Err(_) => Value::Null,
        };
        Ok(Reply { status, body })
    }

    /// [`Self::request`] for a step opencode must take, which fails the turn unless it answered
    /// `ok`.
    fn expect(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        ok: u16,
    ) -> Result<Value, Stop> {
        let Reply { status, body } = self.request(method, path, body)?;
        if status != ok {
            return Err(Stop::Failed(format!(
                "opencode answered `{method} {path}` with {status}: {body}"
            )));
        }
        Ok(body)
    }

    /// Try `attempt` until it yields, the setup deadline passes, which yields `None`, or the
    /// caller cancels.
    ///
    /// An attempt the deadline cut short is one more that found nothing.
    fn poll<T>(
        &mut self,
        mut attempt: impl FnMut(&mut Self) -> Result<Option<T>, Stop>,
    ) -> Result<Option<T>, Stop> {
        loop {
            if self.notice_cancellation() {
                return Err(Stop::Cancelled);
            }
            match attempt(self) {
                Ok(Some(found)) => return Ok(Some(found)),
                Err(Stop::Failed(_)) | Ok(None) if self.deadline_passed() => return Ok(None),
                Err(stop) => return Err(stop),
                Ok(None) => {}
            }
            if (self.server_exited)() {
                return Err(Stop::Failed(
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
    fn set_up(&mut self, announced: &Receiver<String>) -> Result<Receiver<Feed>, Stop> {
        let setup_response = self.timeouts.setup_response;
        let deadline =
            |what: &str| Stop::Failed(format!("opencode did not {what} within {setup_response:?}"));
        let url = self
            .poll(|_| match announced.try_recv() {
                Ok(line) => Ok(Some(line)),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => Err(Stop::Failed(
                    "opencode exited before it announced its address".to_owned(),
                )),
            })?
            .ok_or_else(|| deadline("announce its address"))?;
        self.base_url = loopback_origin(&url).ok_or_else(|| {
            Stop::Failed(format!(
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
                    _ => Err(Stop::Failed(format!(
                        "opencode answered `GET /api/info` with {status}: {body}"
                    ))),
                }
            })?
            .ok_or_else(|| deadline("come up"))?;
        if !supported_release(&version) {
            return Err(Stop::Failed(format!(
                "opencode {version} is not a release agentmux drives: it needs 2.4.1 or a later \
                 2.x release"
            )));
        }

        let (feed_sender, feed) = channel();
        let events = ureq::http::Request::builder()
            .uri(format!("{}/api/event", self.base_url))
            .header("authorization", &self.authorization)
            .header("accept", "text/event-stream")
            .body(())
            .map_err(|err| Stop::Failed(err.to_string()))?;
        let agent = self.agent.clone();
        std::thread::spawn(move || read_feed(&agent, events, &feed_sender));
        self.poll(|_| match feed.try_recv() {
            Ok(Feed::Event(data)) => Ok((event_type(&data) == "server.connected").then_some(())),
            Ok(Feed::Lost(why)) => Err(Stop::Failed(format!(
                "opencode's event stream ended at once{why}"
            ))),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(Stop::Failed(
                "opencode's event stream ended at once".to_owned(),
            )),
        })?
        .ok_or_else(|| deadline("open its event stream"))?;

        // The catalog fills in while opencode's provider plugins settle.
        let wanted = self.plan.model.as_str();
        let mut catalog = Value::Null;
        let model = self.poll(|driver| {
            catalog = driver.expect("GET", "/api/model", None, 200)?;
            Ok(models(&catalog)
                .find(|model| model_name(model) == wanted)
                .cloned())
        })?;
        let Some(model) = model else {
            // Only a catalog opencode listed can say a model is missing from it.
            if catalog.is_null() {
                return Err(Stop::Failed(format!(
                    "opencode listed no models within {:?}",
                    self.timeouts.setup_response
                )));
            }
            let offered: Vec<String> = models(&catalog).map(model_name).collect();
            return Err(self.unavailable(format!(
                "the model `{wanted}` is not found among those opencode offers: {}",
                offered.join(", ")
            )));
        };
        self.refuse_model_without_images(&model)?;
        let mut model_ref = serde_json::Map::new();
        model_ref.insert("providerID".to_owned(), json!(text(&model, "providerID")));
        model_ref.insert("id".to_owned(), json!(text(&model, "id")));
        if let Some(effort) = &self.plan.effort {
            let mut variants = vec!["default"];
            if let Some(listed) = model.get("variants").and_then(Value::as_array) {
                variants.extend(listed.iter().map(|variant| text(variant, "id")));
            }
            if !variants.contains(&effort.as_str()) {
                return Err(self.unavailable(format!(
                    "the variant `{effort}` is not supported by the model `{wanted}`, which has \
                     `{}`",
                    variants.join("`, `")
                )));
            }
            model_ref.insert("variant".to_owned(), json!(effort.as_str()));
        }

        self.open_session(&Value::Object(model_ref))?;
        Ok(feed)
    }

    /// Create the session, or find the one a follow-up continues, name it in the capture, and
    /// delete the steers an earlier turn left parked in it.
    fn open_session(&mut self, model_ref: &Value) -> Result<(), Stop> {
        let id = self.plan.session.id.as_str().to_owned();
        let path = format!("/api/session/{id}");
        let session = if self.plan.session.continues {
            let Reply { status, body } = self.request("GET", &path, None)?;
            if status == 404 {
                return Err(Stop::Failed(format!(
                    "opencode has no session `{id}`, which this follow-up continues"
                )));
            }
            if status != 200 {
                return Err(Stop::Failed(format!(
                    "opencode answered `GET {path}` with {status}: {body}"
                )));
            }
            body
        } else {
            // Read-only: the last matching rule wins, and a tool every rule denies is not even
            // offered to the model. A read outside `cwd` needs `external_directory` too, which
            // opencode grants a directory with this same rule. A title spares opencode the model
            // call that would name it.
            let mut rules = vec![
                json!({"action": "*", "resource": "*", "effect": "deny"}),
                json!({"action": "read", "resource": "*", "effect": "allow"}),
                json!({"action": "grep", "resource": "*", "effect": "allow"}),
                json!({"action": "glob", "resource": "*", "effect": "allow"}),
                json!({"action": "question", "resource": "*", "effect": "allow"}),
            ];
            rules.extend(self.plan.read_dirs.iter().map(|dir| {
                json!({
                    "action": "external_directory",
                    "resource": dir.join("*"),
                    "effect": "allow",
                })
            }));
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
            return Err(Stop::Failed(format!(
                "opencode opened the session `{}`, not `{id}`",
                found.unwrap_or("")
            )));
        }
        self.record(&json!({"id": id, "type": "session"}).to_string())?;

        if self.plan.session.continues {
            // An inbox that cannot be read could hide a parked steer, which the question would
            // then deliver.
            let inbox = self.expect("GET", &format!("{path}/inbox"), None, 200)?;
            let parked = inbox
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("opencode's inbox of `{id}` is no list: {inbox}"))?;
            for item in parked {
                let item_id = item.get("id").and_then(Value::as_str).ok_or_else(|| {
                    format!("opencode's inbox of `{id}` holds an item without an id: {item}")
                })?;
                if item_id.starts_with(MESSAGE_PREFIX) {
                    self.expect("DELETE", &format!("{path}/inbox/{item_id}"), None, 204)?;
                }
            }
        }
        Ok(())
    }

    /// The images kept with the turn's question.
    fn images(&self) -> Result<Vec<KeptImage>, Stop> {
        attachment::kept(&self.plan.turn()).map_err(|error| unreadable_images(&error))
    }

    /// Fail the setup of a turn asked with images when opencode lists `model` as one that takes
    /// none.
    ///
    /// opencode would put a line of text in an image's place, and the model answer without having
    /// seen it.
    /// A listed kind can name a format too, such as `image/png`; opencode asks only how it begins.
    fn refuse_model_without_images(&self, model: &Value) -> Result<(), Stop> {
        let takes_images = model
            .pointer("/capabilities/input")
            .and_then(Value::as_array)
            .is_some_and(|input| {
                let mut kinds = input.iter().filter_map(Value::as_str);
                kinds.any(|kind| kind.starts_with("image"))
            });
        if takes_images || self.images()?.is_empty() {
            return Ok(());
        }
        Err(Stop::Failed(format!(
            "the model `{}` takes no images, so it would not see the attached ones; ask without \
             them, or another model",
            self.plan.model
        )))
    }

    /// Send the question within the setup deadline, then give opencode as long again to take it.
    ///
    /// Only a refusal fails the turn: a request that broke may still have reached opencode, and
    /// the event stream says whether it took the question.
    fn prompt(&mut self, question: &str) -> Result<(), Stop> {
        let path = format!("/api/session/{}/prompt", self.plan.session.id.as_str());
        let mut prompt = serde_json::Map::new();
        prompt.insert("id".to_owned(), json!(self.question_id));
        prompt.insert("text".to_owned(), json!(question));
        let images = self.images()?;
        if !images.is_empty() {
            let files = images.iter().map(|image| {
                let media_type = image.media_type.media_type();
                Ok(json!({"uri": format!("data:{media_type};base64,{}", image.base64()?)}))
            });
            let files = files
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|error| unreadable_images(&error))?;
            prompt.insert("files".to_owned(), json!(files));
        }
        let prompt = Value::Object(prompt);
        if self.notice_cancellation() {
            return Err(Stop::Cancelled);
        }
        // A question the setup left no time for is not sent, so there is nothing to wait for.
        if self.deadline_passed() {
            return Err(Stop::Failed(format!(
                "opencode did not finish the setup within {:?}",
                self.timeouts.setup_response
            )));
        }
        self.prompted = true;
        let sent = self.request("POST", &path, Some(&prompt));
        self.deadline = Some(Instant::now() + self.timeouts.setup_response);
        match sent {
            Ok(Reply { status: 200, .. }) => Ok(()),
            Ok(Reply { status, body }) => Err(Stop::Failed(format!(
                "opencode answered `POST {path}` with {status}: {body}"
            ))),
            Err(Stop::Failed(reason)) => {
                eprintln!("agentmux: {reason}");
                Ok(())
            }
            Err(Stop::Cancelled) => Err(Stop::Cancelled),
        }
    }

    /// Send the question, then follow the turn until its session's terminal event, steering it
    /// and honouring a cancellation.
    ///
    /// A cancellation interrupts the question once opencode has taken it; before that the driver
    /// sends nothing and waits within the grace.
    fn follow(&mut self, feed: &Receiver<Feed>, question: &str) -> Result<DriverOutcome, Stop> {
        let mut interrupt_sent = false;
        let mut last_control_poll_at = Instant::now();
        loop {
            // Until the question is sent the stream is only drained, so a loss already queued
            // stops the turn before the question goes.
            let received = if self.prompted {
                feed.recv_timeout(POLL_INTERVAL)
            } else {
                feed.try_recv().map_err(|err| match err {
                    TryRecvError::Empty => RecvTimeoutError::Timeout,
                    TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                })
            };
            match received {
                Ok(Feed::Event(data)) => {
                    if let Some(outcome) = self.handle_event(&data)? {
                        return Ok(outcome);
                    }
                }
                Ok(Feed::Lost(why)) => {
                    return Err(Stop::Failed(format!(
                        "opencode's event stream ended before the turn did{why}, so its capture \
                         is incomplete"
                    )));
                }
                Err(RecvTimeoutError::Timeout) if (self.server_exited)() => {
                    return Err(Stop::Failed(
                        "opencode exited before the turn ended".to_owned(),
                    ));
                }
                Err(RecvTimeoutError::Timeout) if !self.prompted => self.prompt(question)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Stop::Failed(
                        "opencode's event stream ended before the turn did".to_owned(),
                    ));
                }
            }
            // The files are looked at on a clock rather than per event.
            if last_control_poll_at.elapsed() < POLL_INTERVAL {
                continue;
            }
            last_control_poll_at = Instant::now();
            if self.notice_cancellation() {
                if self.deadline_passed() {
                    return Ok(DriverOutcome::Cancelled);
                }
                if self.delivered && !interrupt_sent {
                    interrupt_sent = true;
                    let path = format!("/api/session/{}/interrupt", self.plan.session.id.as_str());
                    // One that failed leaves the turn to the grace, which ends it cancelled all
                    // the same.
                    if let Err(Stop::Failed(reason)) = self.expect("POST", &path, None, 200) {
                        eprintln!("agentmux: {reason}");
                    }
                }
                continue;
            }
            if self.deadline_passed() {
                return Err(Stop::Failed(format!(
                    "opencode did not take the question within {:?}",
                    self.timeouts.setup_response
                )));
            }
            self.expire_forms()?;
            if self.delivered
                && let Some(claim) = self.mailbox.claim_next()
            {
                match &claim.request {
                    SteerRequest::Message { .. } => self.steer(claim),
                    SteerRequest::Answer { .. } => self.answer_form(claim),
                }
            }
        }
    }

    /// Record one event of the turn's session, and act on what it says.
    ///
    /// Returns how the turn ended once its terminal event arrived.
    fn handle_event(&mut self, data: &str) -> Result<Option<DriverOutcome>, Stop> {
        let lost = |why: &str| {
            Stop::Failed(format!(
                "opencode's event stream lost its framing ({why}), so its capture is incomplete"
            ))
        };
        let event: Value = serde_json::from_str(data).map_err(|err| lost(&err.to_string()))?;
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            return Err(lost("an event without a type"));
        };
        let owner_path = if kind == "form.created" {
            "/data/form/sessionID"
        } else {
            "/data/sessionID"
        };
        let owner = event.pointer(owner_path).and_then(Value::as_str);
        // Every `session.*` event of `/api/event` names its session, so one that does not could be
        // the turn's; a plugin's `rpc.*` event carries whatever its plugin put there.
        if kind.starts_with("session.") && owner.is_none() {
            return Err(lost("a session event that names no session"));
        }
        if owner != Some(self.plan.session.id.as_str()) {
            return Ok(None);
        }
        let line = self.capturable(data, &event).ok_or_else(|| {
            lost("an event that holds the provider's key where it cannot be redacted")
        })?;
        self.record(&line)?;
        match kind {
            "session.inbox.delivered" => {
                let inbox_id = event.pointer("/data/inboxID").and_then(Value::as_str);
                if inbox_id == Some(self.question_id.as_str()) {
                    self.delivered = true;
                    if !self.cancelled {
                        self.deadline = None;
                    }
                    self.record(&json!({"type": "agentmux.question.taken"}).to_string())?;
                } else if let Some(at) = self
                    .steers
                    .iter()
                    .position(|steer| Some(steer.id.as_str()) == inbox_id)
                {
                    let IssuedSteer { claim, .. } = self.steers.remove(at);
                    self.deliver(&claim)?;
                }
            }
            "form.created" => self.open_form(&event)?,
            "form.replied" | "form.cancelled" => {
                if let Some(id) = event.pointer("/data/id").and_then(Value::as_str) {
                    self.confirm_form(id, kind == "form.replied");
                }
            }
            // With every tool allowed or denied by a rule, only a plugin can ask.
            "permission.asked" => {
                let path = format!(
                    "/api/session/{}/permission/{}/reply",
                    self.plan.session.id.as_str(),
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
                // A run of the session that ends before opencode took the question was not the
                // question's, which stays parked for the next follow-up to delete.
                if !self.delivered {
                    return Err(Stop::Failed(
                        "opencode ended a run of the session before it took the question"
                            .to_owned(),
                    ));
                }
                self.ended = true;
                // An execution the cancellation interrupted gets no end of the driver's, so the
                // store's record of the cancellation decides it.
                if kind == "session.execution.interrupted" && self.cancelled {
                    return Ok(Some(DriverOutcome::Cancelled));
                }
                self.record(&json!({"type": "agentmux.turn.ended"}).to_string())?;
                return Ok(Some(DriverOutcome::TurnEnded));
            }
            _ => {}
        }
        Ok(None)
    }

    fn form_path(&self, id: &str) -> String {
        format!("/api/session/{}/form/{id}", self.plan.session.id.as_str())
    }

    fn open_form(&mut self, event: &Value) -> Result<(), Stop> {
        if let Some(form) = QuestionForm::from_event(event) {
            self.forms
                .entry(form.id.clone())
                .or_insert_with(|| OpenForm::Waiting {
                    form,
                    expires: Instant::now() + QUESTION_REPLY_TIMEOUT,
                });
        } else if let Some(id) = form_id(event) {
            self.decline_form(id)?;
        } else {
            return Err(Stop::Failed(
                "opencode created a form without a usable id".to_owned(),
            ));
        }
        Ok(())
    }

    fn decline_form(&mut self, id: &str) -> Result<u16, Stop> {
        let path = self.form_path(id);
        let Reply { status, .. } = self.request("DELETE", &path, None)?;
        if !matches!(status, 204 | 404 | 409) {
            return Err(Stop::Failed(format!(
                "opencode could not decline form `{id}` ({status})"
            )));
        }
        Ok(status)
    }

    fn expire_forms(&mut self) -> Result<(), Stop> {
        while let Some(id) = self.forms.iter().find_map(|(id, form)| match form {
            OpenForm::Waiting { expires, .. } if Instant::now() >= *expires => Some(id.clone()),
            OpenForm::Waiting { .. } | OpenForm::Sent(_) => None,
        }) {
            self.decline_form(&id)?;
            self.forms.remove(&id);
        }
        Ok(())
    }

    fn answer_form(&mut self, claim: ClaimedSteer) {
        match self.send_form_answer(&claim) {
            Ok(id) => {
                self.forms.insert(id, OpenForm::Sent(claim));
            }
            Err(reply) => self.write_steer_reply(&claim, &reply),
        }
    }

    fn send_form_answer(&mut self, claim: &ClaimedSteer) -> Result<String, SteerReply> {
        let reject = |reason: &str| SteerReply::Rejected {
            reason: reason.to_owned(),
        };
        let SteerRequest::Answer { reply } = &claim.request else {
            return Err(reject("no question reply was supplied"));
        };
        let id = reply
            .request_id()
            .ok_or_else(|| reject("the reply target is missing"))?;
        let Some(OpenForm::Waiting { form, .. }) = self.forms.get(id) else {
            return Err(reject("that question is no longer waiting"));
        };
        let sent = if let Some(values) = &reply.answers {
            let answer = form
                .answer(values)
                .ok_or_else(|| reject("supply one answer of the requested type per question"))?;
            let path = format!("{}/reply", self.form_path(id));
            self.request("POST", &path, Some(&json!({"answer": answer})))
                .map(|response| response.status)
        } else {
            self.decline_form(id)
        };
        match sent {
            Ok(204) => {
                // opencode's own event will say that the form was cancelled, but not by whom.
                if reply.answers.is_none() {
                    let declined = json!({"type": "agentmux.question.declined", "id": id});
                    self.record(&declined.to_string()).map_err(|reason| {
                        SteerReply::Unconfirmed {
                            reason: format!(
                                "opencode took it, but agentmux could not record it: {reason}"
                            ),
                        }
                    })?;
                }
                Ok(id.to_owned())
            }
            Ok(404 | 409) => {
                self.forms.remove(id);
                Err(reject("that question is no longer waiting"))
            }
            Ok(status) => Err(reject(&format!(
                "opencode refused the form reply ({status})"
            ))),
            Err(_) => Err(SteerReply::Unconfirmed {
                reason: "opencode did not confirm the form reply".to_owned(),
            }),
        }
    }

    /// The capture already holds the outcome, so a successful reply cannot point to an open form.
    fn confirm_form(&mut self, id: &str, answered: bool) {
        let Some(OpenForm::Sent(claim)) = self.forms.remove(id) else {
            return;
        };
        let expected_answer = matches!(
            &claim.request,
            SteerRequest::Answer { reply } if reply.answers.is_some()
        );
        let reply = if answered == expected_answer {
            SteerReply::Accepted
        } else {
            SteerReply::Rejected {
                reason: "opencode closed the form with a different outcome".to_owned(),
            }
        };
        self.write_steer_reply(&claim, &reply);
    }

    /// Record a steer opencode took, then tell its sender.
    fn deliver(&mut self, claim: &ClaimedSteer) -> Result<(), String> {
        let steer = json!({"text": claim.request.message(), "type": "agentmux.steer"}).to_string();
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
        let body = json!({
            "id": id, "text": claim.request.message(), "delivery": "steer", "resume": false,
        });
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
        let form_reply = SteerReply::Unconfirmed {
            reason: "the turn ended before its form resolution reached the capture".to_owned(),
        };
        for form in std::mem::take(&mut self.forms).into_values() {
            if let OpenForm::Sent(claim) = form {
                self.write_steer_reply(&claim, &form_reply);
            }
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

    /// `data`, an event of the turn parsed as `event`, as the capture keeps it: verbatim, or with
    /// every string that holds the provider's key redacted.
    ///
    /// Returns `None` when the key is in the event's type, an id the driver routes it by, or a
    /// member name, none of which can be redacted without changing what the event says.
    fn capturable(&self, data: &str, event: &Value) -> Option<String> {
        let Some(key) = self.key else {
            return Some(data.to_owned());
        };
        let routed_by_key = ROUTING.iter().any(|pointer| {
            event
                .pointer(pointer)
                .and_then(Value::as_str)
                .is_some_and(|value| value.contains(key))
        });
        if routed_by_key {
            return None;
        }
        let mut redacted = event.clone();
        match scrub(&mut redacted, key) {
            Scrubbed::Clean => Some(data.to_owned()),
            Scrubbed::Redacted => Some(redacted.to_string()),
            Scrubbed::Unredactable => None,
        }
    }
}

/// What [`scrub`] did to a value, ordered from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scrubbed {
    /// Nothing held the key.
    Clean,
    /// Every string that held the key was replaced with [`REDACTED`].
    Redacted,
    /// A member name holds the key, which cannot be replaced without changing what the value says.
    Unredactable,
}

/// Replace every string in `value` that holds `key` with [`REDACTED`], at any depth.
///
/// Admission holds a key to letters, digits and `._~-`, which no JSON serializer escapes, so a key
/// in a string, or in JSON serialised inside a string, is found as it is.
fn scrub(value: &mut Value, key: &str) -> Scrubbed {
    match value {
        Value::String(text) if text.contains(key) => {
            *text = REDACTED.to_owned();
            Scrubbed::Redacted
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|item| scrub(item, key))
            .fold(Scrubbed::Clean, Ord::max),
        Value::Object(members) => {
            if members.keys().any(|name| name.contains(key)) {
                return Scrubbed::Unredactable;
            }
            members
                .values_mut()
                .map(|member| scrub(member, key))
                .fold(Scrubbed::Clean, Ord::max)
        }
        _ => Scrubbed::Clean,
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

/// Whether `version` is a release of the line this driver was checked against: 2.4.1 or a later
/// 2.x, and no prerelease or build of one.
///
/// Earlier 2.x releases read the catalog's `GITHUB_TOKEN` as a Copilot login.
fn supported_release(version: &str) -> bool {
    let numbers: Vec<Option<u64>> = version.split('.').map(|part| part.parse().ok()).collect();
    match numbers.as_slice() {
        [Some(major), Some(minor), Some(patch)] => *major == 2 && (*minor, *patch) >= (4, 1),
        _ => false,
    }
}

/// The models a `/api/model` answer lists.
fn models(catalog: &Value) -> impl Iterator<Item = &Value> {
    catalog
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// A catalog model's name, `provider/id`.
fn model_name(model: &Value) -> String {
    format!("{}/{}", text(model, "providerID"), text(model, "id"))
}

/// How a turn whose images cannot be read back ends.
fn unreadable_images(error: &std::io::Error) -> Stop {
    Stop::Failed(format!("cannot read the attachments: {error}"))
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

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{OpencodePlan, OpencodeSession, config_content};
    use crate::config::{NamedProvider, OpencodeModel, OpencodeProvider};
    use crate::delegate::{Billing, Effort, ModelId, SessionRef};

    /// A plan of the model `local/qwen`, on a provider that reads its key from `api_key_env`.
    fn plan_on(api_key_env: Option<&str>) -> Result<OpencodePlan> {
        let provider = OpencodeProvider {
            base_url: "https://gateway.example/v1".to_owned(),
            api_key_env: api_key_env.map(str::to_owned),
            billing: Some(Billing::Api),
            models: std::collections::BTreeMap::new(),
        };
        Ok(OpencodePlan {
            program: "opencode".to_owned(),
            args: Vec::new(),
            model: ModelId::parse("local/qwen").or_fail()?,
            effort: None,
            session: OpencodeSession {
                id: SessionRef::parse("ses_agentmux_test").or_fail()?,
                continues: false,
            },
            home: "home".into(),
            user_config: None,
            cwd: ".".into(),
            read_dirs: Vec::new(),
            turn_dir: "turn".into(),
            provider: Some(NamedProvider {
                id: "local".to_owned(),
                provider,
            }),
        })
    }

    /// Only a keyed plan hands opencode the key.
    #[gtest]
    fn only_a_keyed_plan_hands_opencode_the_key() -> Result<()> {
        let keyed = plan_on(Some("GATEWAY_KEY"))?;
        let keyless = plan_on(None)?;

        expect_that!(
            keyed.server_env("pw", Some("k")).get(super::KEY_ENV),
            some(eq("k"))
        );
        expect_that!(
            keyless.server_env("pw", Some("k")).get(super::KEY_ENV),
            none()
        );
        Ok(())
    }

    /// A keyless provider on loopback is an OpenAI-compatible endpoint with its models' limits.
    #[gtest]
    fn a_keyless_provider_names_its_endpoint_and_limits() {
        let provider = NamedProvider {
            id: "local-llm".to_owned(),
            provider: OpencodeProvider {
                base_url: "http://127.0.0.1:28282/v1".to_owned(),
                api_key_env: None,
                billing: None,
                models: [(
                    "qwen-3.8-64K".to_owned(),
                    OpencodeModel {
                        context: 65536,
                        output: None,
                        efforts: Vec::new(),
                    },
                )]
                .into(),
            },
        };

        expect_that!(
            config_content(&provider),
            eq(
                r#"{"providers":{"local-llm":{"models":{"qwen-3.8-64K":{"limit":{"context":65536}}},"package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":"http://127.0.0.1:28282/v1"}}}}"#
            )
        );
    }

    /// A keyed provider reads its key from the driver's own variable, never the configured one,
    /// and a model's listed efforts become its reasoning variants.
    #[gtest]
    fn a_keyed_provider_names_the_variable_of_its_key() -> Result<()> {
        let provider = NamedProvider {
            id: "kimi".to_owned(),
            provider: OpencodeProvider {
                base_url: "https://api.moonshot.ai/v1".to_owned(),
                api_key_env: Some("MOONSHOT_API_KEY".to_owned()),
                billing: Some(Billing::Api),
                models: [(
                    "kimi-k3".to_owned(),
                    OpencodeModel {
                        context: 262_144,
                        output: Some(32768),
                        efforts: ["low", "high", "xhigh"]
                            .into_iter()
                            .map(Effort::parse)
                            .collect::<std::result::Result<_, _>>()
                            .or_fail()?,
                    },
                )]
                .into(),
            },
        };

        expect_that!(
            config_content(&provider),
            eq(
                r#"{"providers":{"kimi":{"env":["AGENTMUX_OPENCODE_API_KEY"],"models":{"kimi-k3":{"capabilities":{"reasoning":{"effort":["low","high","xhigh"],"supported":true}},"limit":{"context":262144,"output":32768}}},"package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":"https://api.moonshot.ai/v1"}}}}"#
            )
        );
        Ok(())
    }
}
