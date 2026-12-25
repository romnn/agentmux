//! A scripted launcher, so the whole transcript pipeline runs with no credentials and no network.
//!
//! This is why [`Launcher`] is a trait.
//! Every claim the crate makes — that a blocking hook cannot replace the report, that a failure
//! keeps what it collected, that the child does not inherit the host session — is about what
//! happens between a spawn and a stream, and none of it is testable against a real CLI in CI.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use parking_lot::Mutex;

use crate::delegate::{Invocation, Vendor};
use crate::launch::{
    ExitStatus, LaunchError, LaunchInput, LaunchSpec, Launched, Launcher, Liveness,
};
use strum::VariantArray as _;

/// What one scripted child does when it is launched.
#[derive(Debug, Clone, Default)]
pub struct Script {
    /// The event stream the child writes to `events.jsonl`.
    pub events: String,
    /// What the child writes to `stderr.log`.
    pub stderr: String,
    /// The exit status a later reap reports, or `None` for a child that is still running.
    pub exit: Option<ExitStatus>,
    /// Events appended to the capture file the first time this child is observed leaving.
    ///
    /// A child that exits on its own flushes at its first observation; one that is still running
    /// flushes once it has been asked to stop.
    /// Both model a real child flushing the tail of its stream as it exits, which is what makes
    /// the gap between reading the capture file and observing the process a race worth testing.
    pub flush_on_departure: Option<String>,
    /// Whether the child outlives every request to stop, as one stuck in an uninterruptible
    /// wait does.
    pub survives_stop: bool,
    /// Whether the launcher cannot tell the running child from another process holding its pid,
    /// as an agentmux restarted without a recorded start time cannot.
    ///
    /// Such a child reports [`Liveness::Unknown`] until it is
    /// [marked gone](ScriptedLauncher::mark_process_gone).
    pub unidentifiable: bool,
    /// How many observations — reaps and liveness checks — the child is still there for, after
    /// which it has exited cleanly; `None` for a child whose [`Script::exit`] decides.
    ///
    /// For the race between two observations of one child in one reading of the store.
    pub alive_for_observations: Option<usize>,
    /// What such a child writes to `last-message.md` as it leaves, as Codex writes its closing
    /// message on its way out.
    pub last_message_on_departure: Option<String>,
}

impl Script {
    /// A child that emits `events` and exits cleanly.
    #[must_use]
    pub fn completed(events: impl Into<String>) -> Self {
        Self {
            events: events.into(),
            exit: Some(0.into()),
            ..Self::default()
        }
    }

    /// A child that emits `events`, writes `stderr`, and exits with `code`.
    #[must_use]
    pub fn exited(events: impl Into<String>, stderr: impl Into<String>, code: i32) -> Self {
        Self {
            events: events.into(),
            stderr: stderr.into(),
            exit: Some(code.into()),
            ..Self::default()
        }
    }

    /// A child that emits `events` and is still running.
    #[must_use]
    pub fn running(events: impl Into<String>) -> Self {
        Self {
            events: events.into(),
            ..Self::default()
        }
    }

    /// A child that emits `events`, then flushes `tail` and exits at the moment it is first
    /// observed.
    ///
    /// This reproduces the one interleaving that matters: agentmux reads the capture file, the
    /// child writes its terminal event and exits, and only then is the process observed.
    #[must_use]
    pub fn flushes_as_it_exits(events: impl Into<String>, tail: impl Into<String>) -> Self {
        Self {
            events: events.into(),
            exit: Some(0.into()),
            flush_on_departure: Some(tail.into()),
            ..Self::default()
        }
    }

    /// A child that emits `events` and keeps running however it is asked to stop.
    #[must_use]
    pub fn survives_stop(events: impl Into<String>) -> Self {
        Self {
            events: events.into(),
            survives_stop: true,
            ..Self::default()
        }
    }

    /// A child that emits `events` and keeps running, which the launcher cannot identify.
    #[must_use]
    pub fn unidentifiable(events: impl Into<String>) -> Self {
        Self {
            events: events.into(),
            unidentifiable: true,
            ..Self::default()
        }
    }

    /// A child that emits `events` and is still there for the first `observations` times anything
    /// reaps it or asks after it, and has exited cleanly from then on.
    #[must_use]
    pub fn leaves_after(events: impl Into<String>, observations: usize) -> Self {
        Self {
            events: events.into(),
            alive_for_observations: Some(observations),
            ..Self::default()
        }
    }

    /// A child that emits `events`, keeps running, and flushes `tail` as it dies once it has been
    /// asked to stop.
    ///
    /// Models a delegate that had already finished its turn when the signal landed and got its
    /// terminal event out before going.
    #[must_use]
    pub fn flushes_when_stopped(events: impl Into<String>, tail: impl Into<String>) -> Self {
        Self {
            events: events.into(),
            flush_on_departure: Some(tail.into()),
            ..Self::default()
        }
    }
}

/// Write a configuration file that only its owner can write, whatever the umask.
///
/// `Config::load` refuses a file other users could write, and a shell with `umask 002` would
/// otherwise make every file a test writes one of those.
///
/// # Errors
///
/// Whatever writing the file or setting its permissions fails with.
pub fn write_config_file(
    path: impl AsRef<std::path::Path>,
    contents: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    let path = path.as_ref();
    std::fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// What a scripted launcher was actually asked to run.
#[derive(Debug, Clone)]
pub struct RecordedLaunch {
    /// The executable name.
    pub program: String,
    /// The argument vector, excluding `argv[0]`.
    pub args: Vec<String>,
    /// The child's entire environment.
    pub env: BTreeMap<String, String>,
    /// The directory the child was started in.
    pub cwd: PathBuf,
    /// Where the child's event stream was captured.
    pub events: PathBuf,
    /// The question, read back out of the file that would have been the child's stdin, or empty
    /// for a child handed a pipe.
    pub question: String,
}

impl RecordedLaunch {
    /// Whether the argument vector contains `flag` followed by exactly `value`.
    #[must_use]
    pub fn has_flag_with(&self, flag: &str, value: &str) -> bool {
        self.args.windows(2).any(|pair| {
            pair.first().is_some_and(|f| f == flag) && pair.get(1).is_some_and(|v| v == value)
        })
    }

    /// Whether the argument vector contains `flag` at all.
    #[must_use]
    pub fn has_flag(&self, flag: &str) -> bool {
        self.args.iter().any(|arg| arg == flag)
    }
}

/// A launcher that plays back canned event streams instead of starting processes.
///
/// Each launcher hands out pids from a range of its own, so two launchers serving one store, as
/// two agentmux processes would, never name each other's children; a pid a launcher did not hand
/// out is a process it cannot see, which it reports gone, as the real launcher reports a process
/// that is not there.
#[derive(Debug)]
pub struct ScriptedLauncher {
    /// The first pid this launcher hands out.
    first_pid: u32,
    scripts: Mutex<VecDeque<Script>>,
    launches: Mutex<Vec<RecordedLaunch>>,
    terminated: Mutex<Vec<u32>>,
    killed: Mutex<Vec<u32>>,
    flushed: Mutex<BTreeSet<u32>>,
    gone_pids: Mutex<BTreeSet<u32>>,
    cli_version: Option<String>,
    /// What [`Launcher::agy_sandbox_unavailable`] reports, set by
    /// [`ScriptedLauncher::with_agy_sandbox_unavailable`].
    agy_sandbox_unavailable: Option<String>,
    /// The directory, owned by the test, that each scripted CLI may save the session it announces
    /// in, or `None` for one that saves nothing.
    sessions_in: Option<PathBuf>,
    /// How many times each child has been reaped or asked after.
    observations: Mutex<BTreeMap<u32, usize>>,
}

impl ScriptedLauncher {
    /// A launcher that will play `scripts` in order, one per launch.
    #[must_use]
    pub fn new(scripts: impl IntoIterator<Item = Script>) -> Self {
        let launcher_index = NEXT_LAUNCHER_INDEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            first_pid: FAKE_PID_BASE
                .saturating_add(launcher_index.saturating_mul(PIDS_PER_LAUNCHER)),
            scripts: Mutex::new(scripts.into_iter().collect()),
            launches: Mutex::new(Vec::new()),
            terminated: Mutex::new(Vec::new()),
            killed: Mutex::new(Vec::new()),
            flushed: Mutex::new(BTreeSet::new()),
            gone_pids: Mutex::new(BTreeSet::new()),
            cli_version: None,
            agy_sandbox_unavailable: None,
            sessions_in: None,
            observations: Mutex::new(BTreeMap::new()),
        }
    }

    /// The same launcher, answering `version` for every CLI as `version`, which a launch that
    /// depends on the release it runs, such as a Codex permission profile, reads.
    #[must_use]
    pub fn with_cli_version(mut self, version: &str) -> Self {
        self.cli_version = Some(version.to_owned());
        self
    }

    /// The same launcher, on a machine where agy's terminal sandbox cannot start, for the
    /// `reason` agy gives.
    #[must_use]
    pub fn with_agy_sandbox_unavailable(mut self, reason: &str) -> Self {
        self.agy_sandbox_unavailable = Some(reason.to_owned());
        self
    }

    /// The same launcher, whose scripted CLIs save the session each announces, as the real CLI
    /// does, when that lands in `dir`, a directory the test owns; see [`save_announced_session`].
    #[must_use]
    pub fn saving_sessions_in(mut self, dir: &Path) -> Self {
        self.sessions_in = Some(dir.to_path_buf());
        self
    }

    /// Everything the launcher was asked to run, in order.
    #[must_use]
    pub fn launches(&self) -> Vec<RecordedLaunch> {
        self.launches.lock().clone()
    }

    /// The handle this launcher returns for its `index`th launch, counting from zero, so a test
    /// can stop that child as a real one would stop.
    #[must_use]
    pub fn launch_handle(&self, index: usize) -> Launched {
        Launched {
            pid: self
                .first_pid
                .saturating_add(u32::try_from(index).unwrap_or(u32::MAX)),
            process_group: None,
            started: None,
            start_ticks: None,
        }
    }

    /// Which of this launcher's launches `pid` is, or `None` for a pid it never handed out.
    fn launch_index_for_pid(&self, pid: u32) -> Option<usize> {
        pid.checked_sub(self.first_pid)
            .filter(|offset| *offset < PIDS_PER_LAUNCHER)
            .and_then(|offset| usize::try_from(offset).ok())
    }

    /// The pids the launcher was asked to terminate.
    #[must_use]
    pub fn terminated(&self) -> Vec<u32> {
        self.terminated.lock().clone()
    }

    /// The pids the launcher was asked to kill outright, after termination was not enough.
    #[must_use]
    pub fn killed(&self) -> Vec<u32> {
        self.killed.lock().clone()
    }

    /// Take a child out of the process table without being asked, as one agentmux cannot signal
    /// leaves when it is done.
    pub fn mark_process_gone(&self, launched: Launched) {
        self.gone_pids.lock().insert(launched.pid);
    }

    /// Whether a scripted child has been asked to stop.
    ///
    /// A scripted child is cooperative: it dies on the first request, the way both real CLIs do
    /// on `SIGTERM`.
    /// A script that flushes on liveness still gets to flush first, which is how the "outran the
    /// signal" interleaving is reproduced.
    fn stopped(&self, pid: u32) -> bool {
        self.terminated.lock().contains(&pid) || self.killed.lock().contains(&pid)
    }

    fn script_for(&self, index: usize) -> Script {
        self.scripts.lock().get(index).cloned().unwrap_or_default()
    }

    /// Count one observation of `pid`, and say whether a child that leaves after a number of
    /// them has left by this one, writing its closing message as it goes.
    fn observe_departure(&self, pid: u32, index: usize, script: &Script) -> bool {
        let Some(alive_for) = script.alive_for_observations else {
            return false;
        };
        let seen = {
            let mut observations = self.observations.lock();
            let seen = observations.entry(pid).or_insert(0);
            *seen = seen.saturating_add(1);
            *seen
        };
        if seen == alive_for.saturating_add(1)
            && let Some(text) = &script.last_message_on_departure
            && let Some(recorded) = self.launches.lock().get(index)
        {
            std::fs::write(recorded.events.with_file_name("last-message.md"), text)
                .inspect_err(|err| {
                    tracing::warn!(?err, "a scripted closing message was not written");
                })
                .ok();
        }
        seen > alive_for
    }

    /// Append the script's late tail the first time the child is observed.
    ///
    /// The flush happens before the answer, so a caller that reads the capture file and then
    /// observes the process sees exactly the interleaving a real exiting child produces.
    fn flush_on_first_observation(&self, pid: u32, index: usize, script: &Script) {
        let leaving = script.exit.is_some() || self.stopped(pid);
        if leaving
            && let Some(tail) = &script.flush_on_departure
            && self.flushed.lock().insert(pid)
            && let Some(recorded) = self.launches.lock().get(index)
            && let Ok(mut existing) = std::fs::read_to_string(&recorded.events)
        {
            existing.push_str(tail);
            let _ = std::fs::write(&recorded.events, existing);
        }
    }
}

impl Default for ScriptedLauncher {
    fn default() -> Self {
        Self::new([])
    }
}

/// Pids above `i32::MAX` so a stray reap can never name a real process.
const FAKE_PID_BASE: u32 = 4_000_000_000;

/// How many pids each launcher's range holds, which is more launches than any test makes.
const PIDS_PER_LAUNCHER: u32 = 1024;

/// How many launchers this process has made, which places the next one's pid range.
static NEXT_LAUNCHER_INDEX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl Launcher for ScriptedLauncher {
    /// A scripted delegate is no CLI, and names itself after the program it stands in for, unless
    /// [`ScriptedLauncher::with_cli_version`] gave it a release to claim.
    fn version(&self, invocation: &Invocation, _cwd: &Path) -> Option<String> {
        Some(
            self.cli_version
                .clone()
                .unwrap_or_else(|| format!("{} (scripted)", invocation.program())),
        )
    }

    fn agy_sandbox_unavailable(&self, _invocation: &Invocation) -> Option<String> {
        self.agy_sandbox_unavailable.clone()
    }

    fn launch(&self, spec: &LaunchSpec<'_>) -> Result<Launched, LaunchError> {
        let mut launches = self.launches.lock();
        let index = launches.len();
        let script = self.script_for(index);

        std::fs::write(spec.events, &script.events).map_err(|source| LaunchError::Io {
            path: spec.events.to_owned(),
            source,
        })?;
        std::fs::write(spec.stderr, &script.stderr).map_err(|source| LaunchError::Io {
            path: spec.stderr.to_owned(),
            source,
        })?;
        if let Some(dir) = &self.sessions_in {
            save_announced_session(spec.invocation.env(), spec.cwd, &script.events, dir);
        }

        launches.push(RecordedLaunch {
            program: spec.invocation.program().to_owned(),
            args: spec.invocation.args().to_vec(),
            env: spec.invocation.env().clone(),
            cwd: spec.cwd.to_owned(),
            events: spec.events.to_owned(),
            question: match spec.input {
                LaunchInput::Question(path) => std::fs::read_to_string(path).unwrap_or_default(),
                LaunchInput::Pipe(_) => String::new(),
            },
        });

        Ok(self.launch_handle(index))
    }

    fn liveness(&self, launched: Launched) -> Liveness {
        let Some(index) = self.launch_index_for_pid(launched.pid) else {
            return Liveness::Gone;
        };
        let script = self.script_for(index);
        self.flush_on_first_observation(launched.pid, index, &script);

        if script.exit.is_some()
            || self.observe_departure(launched.pid, index, &script)
            || (self.stopped(launched.pid) && !script.survives_stop)
            || self.gone_pids.lock().contains(&launched.pid)
        {
            Liveness::Gone
        } else if script.unidentifiable {
            Liveness::Unknown
        } else {
            Liveness::Alive
        }
    }

    // Both stop requests are recorded only for a child that is still there, as the real
    // launcher delivers them: a test counting terminations sees what a process would have seen.
    fn terminate(&self, launched: Launched) {
        if self.liveness(launched) == Liveness::Alive {
            self.terminated.lock().push(launched.pid);
        }
    }

    fn kill(&self, launched: Launched) {
        if self.liveness(launched) == Liveness::Alive {
            self.killed.lock().push(launched.pid);
        }
    }

    fn reap(&self, launched: Launched) -> Option<ExitStatus> {
        let index = self.launch_index_for_pid(launched.pid)?;
        let script = self.script_for(index);
        self.flush_on_first_observation(launched.pid, index, &script);
        if self.observe_departure(launched.pid, index, &script) {
            return Some(0.into());
        }
        script.exit.or_else(|| {
            // A stopped child reports the signal that stopped it, as a real one would.
            (self.stopped(launched.pid) && !script.survives_stop).then_some(ExitStatus {
                code: None,
                signal: Some(15),
            })
        })
    }
}

/// Save the session `events` announce where the CLI that wrote them, run in `cwd` with `env`,
/// keeps it, as the real CLI does, so that a follow-up finds it.
///
/// Each vendor's own fold decides whether `events` announce one of its sessions.
/// Only a file inside `within`, a directory the test owns, is written, and only when nothing is
/// there yet: a home outside it, a path that climbs out of it through `..`, or a session already
/// saved, is left as it is.
/// Best effort otherwise: a store the test cannot write keeps nothing, which a follow-up then
/// finds gone.
pub fn save_announced_session(
    env: &BTreeMap<String, String>,
    cwd: &Path,
    events: &str,
    within: &Path,
) {
    for &vendor in Vendor::VARIANTS {
        let session = crate::stream::fold(vendor, 0, "", events).session;
        let store = vendor
            .config_dir(env)
            .and_then(|dir| vendor.session_store(&cwd.join(dir)));
        if let (Some(session), Some(store)) = (session, store)
            && let Some(path) = saved_session(vendor, &store, session.as_str())
            && path.starts_with(within)
            && !path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            path.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                })
                .ok();
        }
    }
}

/// Where a scripted `vendor` CLI saves `session` in its session store `store`: the shape the real
/// CLI gives the file, in a project or day of its own; `None` for pi, opencode and acp, which name
/// no store.
#[must_use]
pub fn saved_session(vendor: Vendor, store: &Path, session: &str) -> Option<PathBuf> {
    match vendor {
        Vendor::Claude => Some(store.join("scripted").join(format!("{session}.jsonl"))),
        Vendor::Codex => Some(
            store
                .join("2026/01/01")
                .join(format!("rollout-2026-01-01T00-00-00-{session}.jsonl")),
        ),
        Vendor::Agy => Some(store.join(format!("{session}.db"))),
        Vendor::Pi | Vendor::Opencode | Vendor::Acp => None,
    }
}

/// Keeps this process's standard handles out of the processes it starts, as agentmux does before
/// every spawn of its own.
///
/// A test that runs the real `agentmux` with its output captured calls it before each spawn.
/// On Windows the test's own standard handles are the runner's capture pipes, and without it
/// they would pass to `agentmux` beside the pipes the test gives it, and on from there into the
/// detached supervisor and delegate, where agentmux cannot tell them from any other handle.
/// Elsewhere it does nothing.
pub fn keep_std_handles_from_children() {
    crate::launch::keep_std_handles_from_children();
}

/// A recorded event stream, committed under `fixtures/`.
///
/// Every fixture was captured from a real CLI run with the exact flags [`crate::delegate`] builds,
/// or, for agy, with the output flags it builds and the question given as an argument, which agy
/// answers with the same stream.
/// They are the only thing that keeps this crate honest about vendor JSON it does not control.
pub mod fixtures {
    /// A short Claude consultation that answered and finished cleanly.
    pub const CLAUDE_HAPPY: &str = include_str!("../fixtures/claude/happy.jsonl");

    /// The `claude.cmd` that npm's `cmd-shim` 9.0.2 generates for Claude Code 2.1.356.
    pub const NPM_CLAUDE_SHIM: &str = include_str!("../fixtures/claude/npm-shim.cmd");

    /// A Claude consultation resumed with `--resume`.
    ///
    /// Establishes two things the reopening rule depends on.
    /// A resumed stream carries only the new turn — prior turns are not replayed as `user` text —
    /// so a genuine follow-up never trips the hook warning.
    /// And `system/init` reports the same session id that was resumed, which is what makes a
    /// silently-abandoned resume detectable.
    pub const CLAUDE_RESUME: &str = include_str!("../fixtures/claude/resume.jsonl");

    /// A Claude consultation that used a tool.
    ///
    /// Its `user` event carries a `tool_result` block, never a `text` one, which is what makes
    /// reopening detection structural rather than a string match.
    pub const CLAUDE_TOOL_USE: &str = include_str!("../fixtures/claude/tool-use.jsonl");

    /// A Claude consultation that used a tool, launched with `--include-partial-messages`.
    ///
    /// Each message streams as `stream_event` lines, its tool call's input in `input_json_delta`
    /// chunks and its text in `text_delta` ones, before the CLI writes the block whole as an
    /// `assistant` event; a `system`/`status` line precedes each model call.
    pub const CLAUDE_PARTIAL_MESSAGES: &str =
        include_str!("../fixtures/claude/partial-messages.jsonl");

    /// The fixture this project exists for.
    ///
    /// A blocking `Stop` hook reopened the finished turn eight times.
    /// The report is the second assistant message; `result.result` came back as the **empty
    /// string** with `is_error: false`, `subtype: "success"` and `terminal_reason: "completed"`.
    /// Anything that read the last message, or the CLI's own `result` field, would have reported a
    /// clean run and lost the answer.
    pub const CLAUDE_STOP_HOOK: &str =
        include_str!("../fixtures/claude/stop-hook-reopens-the-turn.jsonl");

    /// An unknown Claude model: exit 1, `subtype: "success"`, `is_error: true`,
    /// `terminal_reason: "api_error"`, `api_error_status: 404`.
    pub const CLAUDE_UNKNOWN_MODEL: &str = include_str!("../fixtures/claude/unknown-model.jsonl");

    /// A Claude account that has exhausted one model's usage window.
    ///
    /// The refusal arrives as `api_error_status: 429` alongside `subtype: "success"`, so the
    /// classification is structural and survives the vendor rewording the message.
    /// It also carries the `rate_limit_event` this crate reads the reopening time out of, which is
    /// the only thing that distinguishes a window worth waiting for from one worth switching away
    /// from.
    pub const CLAUDE_RATE_LIMITED: &str = include_str!("../fixtures/claude/rate-limited.jsonl");

    /// A Claude turn whose supervisor held its input, steered while its command ran.
    ///
    /// Claude's own output: the question's echo first, the steer's echo where Claude took it,
    /// after the command's result, and the `command_lifecycle` events it writes for each input
    /// message, before and after its `result`.
    /// It folds under [`claude_steered_input`].
    pub const CLAUDE_STEERED: &str = include_str!("../fixtures/claude/steered.jsonl");

    /// The ids [`CLAUDE_STEERED`]'s turn was sent its question and its steer under, spelled as
    /// agentmux records them, which is not as Claude echoes them.
    #[must_use]
    pub fn claude_steered_input() -> crate::stream::StreamInput {
        crate::stream::StreamInput {
            question: uuid::Uuid::try_parse("2ed4a8c6ab6c4ddbafa974ad5632136f").ok(),
            steers: uuid::Uuid::try_parse("562bf134d91443ebb26274ccb386e2b8")
                .into_iter()
                .collect(),
        }
    }

    /// A Claude turn that had a child agent do part of its work and waited for it, recorded against
    /// a scripted model.
    ///
    /// The child's task and its report are in `system`/`task_started` and `task_notification`; the
    /// child's own messages carry a `parent_tool_use_id`.
    /// It folds under [`claude_child_agent_input`].
    pub const CLAUDE_CHILD_AGENT: &str = include_str!("../fixtures/claude/child-agent.jsonl");

    /// The id [`CLAUDE_CHILD_AGENT`]'s turn was sent its question under.
    #[must_use]
    pub fn claude_child_agent_input() -> crate::stream::StreamInput {
        crate::stream::StreamInput {
            question: uuid::Uuid::try_parse("15d3625ea7a344b1a9b9dbfaf0f7db4f").ok(),
            steers: std::iter::empty().collect(),
        }
    }

    /// A short Codex consultation that answered and finished cleanly.
    pub const CODEX_HAPPY: &str = include_str!("../fixtures/codex/happy.jsonl");

    /// A Codex consultation that ran a shell command, so `command_execution` items appear.
    pub const CODEX_TOOL_USE: &str = include_str!("../fixtures/codex/tool-use.jsonl");

    /// A Codex consultation that started a child agent and waited for its report, recorded against a
    /// scripted model.
    pub const CODEX_CHILD_AGENT: &str = include_str!("../fixtures/codex/child-agent.jsonl");

    /// A Codex resume whose model differed from the recorded one.
    ///
    /// It emits `item.completed` with `item.type: "error"` — and then completes successfully.
    /// That event is a warning, not a failure.
    pub const CODEX_RESUME_WARNING: &str =
        include_str!("../fixtures/codex/resume-with-model-mismatch-warning.jsonl");

    /// A Codex model the account cannot use: one advisory item error, one top-level `error`, and
    /// `turn.failed`, all for a single failure.
    pub const CODEX_UNSUPPORTED_MODEL: &str =
        include_str!("../fixtures/codex/unsupported-model.jsonl");

    /// An agy turn whose command needed an approval nobody could give: agy denied it, the model
    /// said nothing more, and the run reported success.
    pub const AGY_SOFT_DENIED: &str = include_str!("../fixtures/agy/soft-denied.jsonl");

    /// An agy turn launched with its permissions skipped, which ran a command and answered with
    /// its output.
    pub const AGY_TOOL_USE: &str = include_str!("../fixtures/agy/tool-use.jsonl");

    /// The follow-up to [`AGY_TOOL_USE`] in the same conversation, whose `result` counts the
    /// tokens of both turns.
    pub const AGY_RESUME: &str = include_str!("../fixtures/agy/resume.jsonl");

    /// An agy turn launched with its permissions skipped, whose command ran in the background:
    /// agy waited for it, answered again, and wrote one `result` holding both answers, with a
    /// payload-free `error_message` step on the way.
    pub const AGY_BACKGROUND: &str = include_str!("../fixtures/agy/background.jsonl");

    /// An agy model the CLI does not know: a lone `result` with `status: "ERROR"` and no session.
    pub const AGY_UNKNOWN_MODEL: &str = include_str!("../fixtures/agy/unknown-model.jsonl");

    /// An agy turn refused because its Gemini usage window was exhausted: a payload-free
    /// `error_message` step, then a `result` with `status: "ERROR"` whose `error` says when the
    /// window resets.
    pub const AGY_QUOTA_REACHED: &str = include_str!("../fixtures/agy/quota-reached.jsonl");

    /// An agy turn under agentmux's deny rules, read as a stream-json question: its write and its
    /// command failed as `tool` steps ending `ERROR`, and it answered.
    pub const AGY_RULE_DENIED: &str = include_str!("../fixtures/agy/rule-denied.jsonl");

    /// A pi turn the driver ran against a local model at thinking level `low`: it read a file and
    /// answered, and the capture names the session pi saved.
    pub const PI_TOOL_USE: &str = include_str!("../fixtures/pi/tool-use.jsonl");

    /// An opencode turn the driver ran against a local model: it read a file and answered, and
    /// the capture names the session the driver opened.
    pub const OPENCODE_TOOL_USE: &str = include_str!("../fixtures/opencode/tool-use.jsonl");

    /// An ACP turn, of `opencode acp` against a scripted model, that read a file and answered.
    pub const ACP_TOOL_USE: &str = include_str!("../fixtures/acp/tool-use.jsonl");

    /// What `agy --print /usage --output-format json` printed: the usage groups under
    /// `command.data`, one of whose windows nobody had used yet.
    pub const AGY_USAGE: &str = include_str!("../fixtures/agy/usage.json");

    /// A committed fixture, and how the turn it was recorded from folds.
    #[derive(Debug, Clone)]
    pub struct Fixture {
        /// The vendor whose CLI wrote it.
        pub vendor: crate::delegate::Vendor,
        /// Its path under `fixtures/`, without the extension.
        pub name: &'static str,
        /// The recorded stream.
        pub stream: &'static str,
        /// The ids its turn was sent its input under, for a Claude turn that read its input as
        /// stream-json.
        pub input: Option<crate::stream::StreamInput>,
    }

    impl Fixture {
        /// Fold `stream`, all of the fixture's or a prefix of it, as its turn folds.
        #[must_use]
        pub fn fold(&self, stream: &str) -> crate::stream::Fold {
            match &self.input {
                Some(input) => {
                    crate::vendor::claude::fold::fold_stream_input(0, "q", stream, input)
                }
                None => crate::stream::fold(self.vendor, 0, "q", stream),
            }
        }
    }

    /// Every committed fixture.
    #[must_use]
    pub fn all() -> Vec<Fixture> {
        use crate::delegate::Vendor::{self, Acp, Agy, Claude, Codex, Opencode, Pi};
        let fixture = |vendor: Vendor, name, stream| Fixture {
            vendor,
            name,
            stream,
            input: None,
        };
        vec![
            fixture(Claude, "claude/happy", CLAUDE_HAPPY),
            fixture(Claude, "claude/rate-limited", CLAUDE_RATE_LIMITED),
            fixture(Claude, "claude/tool-use", CLAUDE_TOOL_USE),
            fixture(Claude, "claude/partial-messages", CLAUDE_PARTIAL_MESSAGES),
            fixture(Claude, "claude/resume", CLAUDE_RESUME),
            fixture(
                Claude,
                "claude/stop-hook-reopens-the-turn",
                CLAUDE_STOP_HOOK,
            ),
            fixture(Claude, "claude/unknown-model", CLAUDE_UNKNOWN_MODEL),
            Fixture {
                input: Some(claude_steered_input()),
                ..fixture(Claude, "claude/steered", CLAUDE_STEERED)
            },
            Fixture {
                input: Some(claude_child_agent_input()),
                ..fixture(Claude, "claude/child-agent", CLAUDE_CHILD_AGENT)
            },
            fixture(Codex, "codex/happy", CODEX_HAPPY),
            fixture(Codex, "codex/child-agent", CODEX_CHILD_AGENT),
            fixture(Codex, "codex/tool-use", CODEX_TOOL_USE),
            fixture(
                Codex,
                "codex/resume-with-model-mismatch-warning",
                CODEX_RESUME_WARNING,
            ),
            fixture(Codex, "codex/unsupported-model", CODEX_UNSUPPORTED_MODEL),
            fixture(Agy, "agy/soft-denied", AGY_SOFT_DENIED),
            fixture(Agy, "agy/tool-use", AGY_TOOL_USE),
            fixture(Agy, "agy/resume", AGY_RESUME),
            fixture(Agy, "agy/background", AGY_BACKGROUND),
            fixture(Agy, "agy/unknown-model", AGY_UNKNOWN_MODEL),
            fixture(Agy, "agy/quota-reached", AGY_QUOTA_REACHED),
            fixture(Agy, "agy/rule-denied", AGY_RULE_DENIED),
            fixture(Pi, "pi/tool-use", PI_TOOL_USE),
            fixture(Opencode, "opencode/tool-use", OPENCODE_TOOL_USE),
            fixture(Acp, "acp/tool-use", ACP_TOOL_USE),
        ]
    }
}
