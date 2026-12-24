//! Turns a prepared invocation into a detached child whose output goes to files.
//!
//! Changes when process handling changes.
//!
//! # Why the child writes to files rather than to a pipe
//!
//! **The capture file is the state.**
//! The child writes its event stream through a file descriptor agentmux hands it, not through a
//! pipe agentmux must keep draining.
//! If agentmux dies mid-review the child keeps writing, and a later fold reconstructs everything
//! by re-reading the file.
//! There is no in-memory buffer whose loss loses the report.
//!
//! # Why the child is detached
//!
//! A review can run for ninety minutes.
//! Restarting or upgrading the MCP server must not kill it, so the child gets its own process
//! group and does not share this process's terminal.
//!
//! # What survives an agentmux restart
//!
//! While agentmux lives it keeps the child handle, so exit status, termination and a forced kill
//! work on every platform.
//! After a restart the handle is gone, and all that is left is the pid on disk.
//! A pid is recycled, so it is recorded together with when the process started, and a process
//! found under that pid is the child only if it started then; the exit status is lost, which the
//! store records as an exit with an unknown status.
//!
//! # The one trait in the crate
//!
//! [`Launcher`] exists because tests need to exercise the whole transcript pipeline — including
//! the hook-reopen case — with no credentials and no network.
//! It is the seam that pays; everything else stays concrete.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Child;

use serde::{Deserialize, Serialize};

use crate::delegate::{Billing, Invocation, scrub_billing_env};

/// A child process could not be started.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// A capture file could not be created, or the question file could not be opened.
    #[error("cannot open {path}: {source}")]
    Io {
        /// The file involved.
        path: PathBuf,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// The directory the delegate was to read from is not there.
    ///
    /// Reported apart from a spawn failure: the operating system reports both as "not found",
    /// and telling a caller its CLI is missing when its path was mistyped sends it to reinstall a
    /// working tool.
    #[error("the working directory {path} is not a directory")]
    WorkingDirectory {
        /// The directory that was asked for.
        path: PathBuf,
    },
    /// The pipe the child was to read its input from could not be handed to it.
    #[error("cannot hand `{program}` its input: {source}")]
    Input {
        /// The executable that was to read it.
        program: String,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// The delegate CLI could not be executed.
    #[error("cannot run `{program}`: {source}. Is it installed and on PATH?")]
    Spawn {
        /// The executable that was not runnable.
        program: String,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
}

/// Everything a launcher needs in order to start one turn's child.
#[derive(Debug, Clone, Copy)]
pub struct LaunchSpec<'a> {
    /// What to run, with which arguments and environment.
    pub invocation: &'a Invocation,
    /// The directory the delegate reads the project from.
    pub cwd: &'a Path,
    /// What the child reads as its stdin.
    pub input: LaunchInput<'a>,
    /// File the child's stdout is redirected to.
    /// This is the event stream.
    pub events: &'a Path,
    /// File the child's stderr is redirected to.
    pub stderr: &'a Path,
}

/// What a child reads as its stdin.
#[derive(Debug, Clone, Copy)]
pub enum LaunchInput<'a> {
    /// The file holding the question, which the child reads once.
    Question(&'a Path),
    /// The read end of a pipe, which the child reads for as long as whoever holds the write end
    /// writes to it.
    Pipe(&'a std::io::PipeReader),
}

/// A started child, identified well enough to check on and to stop later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launched {
    /// The child's process id.
    pub pid: u32,
    /// The process group agentmux created for it, when the platform has process groups.
    ///
    /// Equal to `pid`, because the child is the group leader.
    /// Kept explicitly because it is the address a termination is sent to: a delegate CLI spawns
    /// tool subprocesses, and stopping only the leader would leave them running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_group: Option<u32>,
    /// When the child started, in seconds since the epoch, as the operating system reports it.
    ///
    /// The pid alone does not identify a process across an agentmux restart: it is recycled, and
    /// a recycled pid that happens to lead a process group of its own passes every other test.
    /// A process found under this pid is the child only if it also started at this time, and
    /// without a start time on record, it is never taken to be the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    /// When the child started, in clock ticks since the machine booted, as Linux reports it.
    ///
    /// Decides in place of [`Launched::started`] where it is recorded: Linux derives that time
    /// from the system clock, so it moves for every running process when the clock is set, while
    /// the ticks never do.
    /// Absent on other platforms, whose start times are fixed when a process starts, and from a
    /// record older than agentmux keeping it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ticks: Option<u64>,
}

/// How a child ended, as recorded once it has been reaped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitStatus {
    /// The exit code, absent when the child was killed by a signal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    /// The signal that killed the child, where the platform reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

impl ExitStatus {
    /// Whether the child exited cleanly.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.code == Some(0) && self.signal.is_none()
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.code, self.signal) {
            (Some(code), _) => write!(f, "exit code {code}"),
            (None, Some(signal)) => write!(f, "signal {signal}"),
            (None, None) => f.write_str("an unknown status"),
        }
    }
}

impl From<i32> for ExitStatus {
    /// A plain exit code, with no signal.
    fn from(code: i32) -> Self {
        Self {
            code: Some(code),
            signal: None,
        }
    }
}

impl From<std::process::ExitStatus> for ExitStatus {
    fn from(status: std::process::ExitStatus) -> Self {
        let signal = cfg_select! {
            unix => {{
                use std::os::unix::process::ExitStatusExt as _;
                status.signal()
            }}
            _ => None,
        };
        Self {
            code: status.code(),
            signal,
        }
    }
}

/// Whether a child is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The process exists and is the one that was launched.
    Alive,
    /// The process is gone, or the pid now belongs to something else.
    Gone,
    /// This platform cannot answer without the child handle, which an agentmux restart lost.
    Unknown,
}

/// Starts delegate processes.
///
/// Implemented for real by [`ProcessLauncher`] and substituted in tests by a scripted fake.
pub trait Launcher: Send + Sync {
    /// Start a child for one turn.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError`] when a capture file cannot be created or the CLI cannot be executed.
    fn launch(&self, spec: &LaunchSpec<'_>) -> Result<Launched, LaunchError>;

    /// Whether a previously launched child is still running.
    fn liveness(&self, launched: Launched) -> Liveness;

    /// Ask a running child, and everything it spawned, to stop.
    ///
    /// Best effort: a child that has already exited is not an error.
    fn terminate(&self, launched: Launched);

    /// Stop a child that did not honour [`Launcher::terminate`].
    ///
    /// Best effort, like `terminate`.
    fn kill(&self, launched: Launched);

    /// Collect the exit status of a child that has finished, without blocking.
    ///
    /// Only meaningful while agentmux is still the child's parent; after an agentmux restart the
    /// child has been reparented and this reports nothing.
    /// Reaping also stops a finished child lingering as a zombie, which would otherwise make
    /// [`Launcher::liveness`] report it alive forever.
    /// Asking again reports the same status again.
    fn reap(&self, launched: Launched) -> Option<ExitStatus>;

    /// What the CLI an invocation runs says its version is, as it prints it, or `None` when it
    /// cannot say.
    ///
    /// Asked with the environment and working directory the delegate gets, so it names the
    /// program the turn runs, and bounded by [`VERSION_TIMEOUT`], because it is asked before every
    /// launch and a launch must not wait on it.
    fn version(&self, invocation: &Invocation, cwd: &Path) -> Option<String>;

    /// What agy says keeps its terminal sandbox from starting, as it logs it, or `None` when the
    /// sandbox starts or the check could not tell.
    ///
    /// Asked of the agy an invocation runs with `--sandbox --print=/help`, which calls no model,
    /// in a home of its own so that none of the user's MCP servers start, and bounded by
    /// [`AGY_SANDBOX_CHECK_TIMEOUT`].
    fn agy_sandbox_unavailable(&self, invocation: &Invocation) -> Option<String>;
}

/// How long a CLI is given to say its version.
pub const VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long agy is given to say whether its terminal sandbox starts; it took two seconds on Linux.
pub const AGY_SANDBOX_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// What one non-blocking wait on a retained handle said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observed {
    Running,
    Finished(ExitStatus),
    /// The handle could not be waited on, so the platform's own answer has to decide.
    Unobservable,
}

/// Wait on a retained handle without blocking.
///
/// The standard library remembers a collected status inside the handle, so asking twice is safe
/// and the child is reaped by whichever call sees it finish first.
fn observe(child: &mut Child) -> Observed {
    match child.try_wait() {
        Ok(Some(status)) => Observed::Finished(status.into()),
        Ok(None) => Observed::Running,
        Err(_) => Observed::Unobservable,
    }
}

/// A child this process started, kept by its pid together with the identity that pid had.
#[derive(Debug)]
struct Tracked {
    /// The identity handed out at launch, so a pid the platform has since given to a later
    /// child of this same process is not mistaken for the earlier one.
    launched: Launched,
    state: State,
}

#[derive(Debug)]
enum State {
    /// The handle is kept while the child may still be running.
    Running(Child),
    /// Waited on already; the handle — and on some platforms the descriptor behind it — has been
    /// released, and the status stays for whoever asks, however often.
    Finished(ExitStatus),
}

impl Tracked {
    fn observe(&mut self) -> Observed {
        match &mut self.state {
            State::Finished(status) => Observed::Finished(*status),
            State::Running(child) => {
                let observed = observe(child);
                if let Observed::Finished(status) = observed {
                    self.state = State::Finished(status);
                }
                observed
            }
        }
    }
}

/// The real launcher: a detached child with its output redirected to files.
///
/// Keeps the handle of every child it started until that child has finished, and its status
/// after that, so exit status and termination work without platform process-table tricks for
/// as long as agentmux lives.
#[derive(Debug, Default)]
pub struct ProcessLauncher {
    children: parking_lot::Mutex<HashMap<u32, Tracked>>,
}

impl ProcessLauncher {
    /// A launcher tracking no children yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn children(&self) -> parking_lot::MutexGuard<'_, HashMap<u32, Tracked>> {
        self.children.lock()
    }

    /// The retained entry for `launched`, if it is still the child that was launched.
    fn tracked(children: &mut HashMap<u32, Tracked>, launched: Launched) -> Option<&mut Tracked> {
        children
            .get_mut(&launched.pid)
            .filter(|tracked| tracked.launched == launched)
    }

    /// Wait on every retained child that has finished, so none lingers as a zombie.
    ///
    /// A consultation nobody reads again after its terminal event is never reaped by a fold, and
    /// a long-lived server would otherwise keep one defunct process, and one open handle, per
    /// consultation.
    fn collect_finished(&self) {
        for tracked in self.children().values_mut() {
            let _ = tracked.observe();
        }
    }
}

/// A child's stdin, opened once for every attempt to start it.
enum OpenedInput<'a> {
    Question { file: File, path: &'a Path },
    Pipe(&'a std::io::PipeReader),
}

fn open_read(path: &Path) -> Result<File, LaunchError> {
    File::open(path).map_err(|source| LaunchError::Io {
        path: path.to_owned(),
        source,
    })
}

fn open_append(path: &Path) -> Result<File, LaunchError> {
    File::options()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| LaunchError::Io {
            path: path.to_owned(),
            source,
        })
}

impl Launcher for ProcessLauncher {
    fn version(&self, invocation: &Invocation, cwd: &Path) -> Option<String> {
        run_bounded(
            invocation,
            &["--version"],
            cwd,
            &BTreeMap::new(),
            VERSION_TIMEOUT,
        )
        .filter(|version| !version.is_empty())
    }

    fn agy_sandbox_unavailable(&self, invocation: &Invocation) -> Option<String> {
        /// What agy logs, at the start of a session, when the sandbox cannot start.
        const UNAVAILABLE: &str = "Terminal sandbox unavailable:";

        let scratch = tempfile::tempdir().ok()?;
        let home = scratch.path().join("home");
        std::fs::create_dir(&home).ok()?;
        let log = scratch.path().join("agy.log");
        let log_arg = log.to_string_lossy().into_owned();
        // Its exit says nothing about the sandbox; the log does.
        let _ = run_bounded(
            invocation,
            &["--sandbox", "--print=/help", "--log-file", &log_arg],
            scratch.path(),
            // `USERPROFILE` too, which agy reads for its home on Windows.
            &BTreeMap::from(
                ["HOME", "USERPROFILE"]
                    .map(|name| (name.to_owned(), home.to_string_lossy().into_owned())),
            ),
            AGY_SANDBOX_CHECK_TIMEOUT,
        );
        let logged = std::fs::read_to_string(&log).ok()?;
        logged
            .lines()
            .find_map(|line| line.split_once(UNAVAILABLE))
            .map(|(_, reason)| reason.trim().to_owned())
    }

    fn launch(&self, spec: &LaunchSpec<'_>) -> Result<Launched, LaunchError> {
        self.collect_finished();
        if !spec.cwd.is_dir() {
            return Err(LaunchError::WorkingDirectory {
                path: spec.cwd.to_owned(),
            });
        }
        let input = match spec.input {
            LaunchInput::Question(path) => OpenedInput::Question {
                file: open_read(path)?,
                path,
            },
            LaunchInput::Pipe(pipe) => OpenedInput::Pipe(pipe),
        };
        let stdout = open_append(spec.events)?;
        let stderr = open_append(spec.stderr)?;

        // The guarantee is kept here, where the child is made, rather than trusted to every layer
        // that built the environment: a subscription delegate is never handed a key.
        let mut env = spec.invocation.env().clone();
        if spec.invocation.billing() == Billing::Subscription {
            scrub_billing_env(&mut env);
        }

        let spawn = |program: &str| -> Result<Child, LaunchError> {
            let clone = |file: &File, path: &Path| {
                file.try_clone().map_err(|source| LaunchError::Io {
                    path: path.to_owned(),
                    source,
                })
            };
            let mut command = std::process::Command::new(program);
            command
                .args(spec.invocation.args())
                .current_dir(spec.cwd)
                .stdin(match &input {
                    OpenedInput::Question { file, path } => {
                        std::process::Stdio::from(clone(file, path)?)
                    }
                    OpenedInput::Pipe(pipe) => {
                        std::process::Stdio::from(pipe.try_clone().map_err(|source| {
                            LaunchError::Input {
                                program: program.to_owned(),
                                source,
                            }
                        })?)
                    }
                })
                .stdout(clone(&stdout, spec.events)?)
                .stderr(clone(&stderr, spec.stderr)?);
            // env_clear plus the allowlist the delegate built.
            // Never a denylist: the host that launched agentmux is itself an agent session, and
            // its environment carries that session's identity.
            command.env_clear();
            for (key, value) in &env {
                command.env(key, value);
            }
            #[cfg(unix)]
            command.process_group(0);
            // Detached from this process's console and its Ctrl+C, the Windows counterpart of a
            // process group of its own.
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                /// `DETACHED_PROCESS`: no console is inherited.
                const DETACHED_PROCESS: u32 = 0x0000_0008;
                /// `CREATE_NEW_PROCESS_GROUP`: a console Ctrl+C is not delivered to it.
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
            }
            command.spawn().map_err(|source| LaunchError::Spawn {
                program: program.to_owned(),
                source,
            })
        };

        keep_std_handles_from_children();
        let program = spec.invocation.program();
        let child = match spawn(program) {
            Ok(child) => child,
            // An npm-installed CLI on Windows is a `.cmd` shim, which `Command` does not find
            // by its bare name.
            #[cfg(windows)]
            Err(LaunchError::Spawn { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                spawn(&format!("{program}.cmd")).map_err(|_| LaunchError::Spawn {
                    program: program.to_owned(),
                    source,
                })?
            }
            Err(error) => return Err(error),
        };
        let pid = child.id();
        // Read before the handle is put away, so a child that has already exited is still a
        // zombie holding its pid and its start time is still on record.
        let started = identity::start_time(pid);
        let launched = Launched {
            pid,
            process_group: if cfg!(unix) { Some(pid) } else { None },
            started,
            start_ticks: identity::start_ticks(pid),
        };
        self.children().insert(
            pid,
            Tracked {
                launched,
                state: State::Running(child),
            },
        );
        Ok(launched)
    }

    fn liveness(&self, launched: Launched) -> Liveness {
        let observed = Self::tracked(&mut self.children(), launched).map(Tracked::observe);
        match observed {
            Some(Observed::Running) => Liveness::Alive,
            Some(Observed::Finished(_)) => Liveness::Gone,
            None | Some(Observed::Unobservable) => identity::liveness(launched),
        }
    }

    fn terminate(&self, launched: Launched) {
        self.signal(launched, Signal::Terminate);
    }

    fn kill(&self, launched: Launched) {
        self.signal(launched, Signal::Kill);
    }

    fn reap(&self, launched: Launched) -> Option<ExitStatus> {
        // The status stays collectable, and the entry stays: two callers folding the same turn
        // must both see the same status, or the one that lost the race would settle the turn
        // as an exit of unknown status first and the other would adopt that.
        match Self::tracked(&mut self.children(), launched)?.observe() {
            Observed::Finished(status) => Some(status),
            Observed::Running | Observed::Unobservable => None,
        }
    }
}

/// Which of the two stop requests to deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    /// Ask nicely; both CLIs exit on it.
    Terminate,
    /// Do not ask.
    Kill,
}

impl ProcessLauncher {
    /// Deliver a stop request to a child that is still this child.
    ///
    /// For a child whose handle is retained, the check and the signal happen under the one lock a
    /// concurrent `reap` would need to free the pid, so the pid cannot be recycled between them.
    /// After a restart there is no handle, and the recorded identity is the only check.
    fn signal(&self, launched: Launched, signal: Signal) {
        {
            let mut children = self.children();
            match Self::tracked(&mut children, launched).map(|tracked| &mut tracked.state) {
                Some(State::Running(child)) => match observe(child) {
                    Observed::Running => {
                        platform::signal(launched, Some(child), signal);
                        return;
                    }
                    Observed::Finished(_) => return,
                    // A handle that cannot be waited on decides nothing; the process table does.
                    Observed::Unobservable => {}
                },
                Some(State::Finished(_)) => return,
                None => {}
            }
        }
        if identity::liveness(launched) == Liveness::Alive {
            platform::signal(launched, None, signal);
        }
    }
}

/// Telling the launched child apart from whatever else has held its pid since.
///
/// The operating system's process table is the only witness that outlives agentmux, and it is
/// asked through a crate rather than through platform calls of our own so the answer is the same
/// shape on every release target and needs no `unsafe` here.
/// Only Linux's start ticks are read past it, since it does not hand them out.
mod identity {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

    use super::{Launched, Liveness};

    /// The process table entry for one pid, freshly read, or `None` where the table cannot be
    /// read at all.
    pub(super) fn lookup(pid: u32) -> Option<System> {
        let mut system = System::new().ok()?;
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
            false,
            ProcessRefreshKind::nothing(),
        );
        Some(system)
    }

    /// When a process started, if it is in the table.
    pub(super) fn start_time(pid: u32) -> Option<u64> {
        lookup(pid)?
            .process(Pid::from_u32(pid))
            .map(sysinfo::Process::start_time)
    }

    /// When a process started, in clock ticks since boot: field 22 of Linux's `/proc/<pid>/stat`,
    /// which other platforms do not have.
    pub(super) fn start_ticks(pid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Field 2, the process's name in brackets, may hold spaces and brackets itself, so fields
        // are counted from the last closing one.
        let (_, from_field_3) = stat.rsplit_once(')')?;
        from_field_3.split_ascii_whitespace().nth(19)?.parse().ok()
    }

    /// The pid of a process's parent, if both are in the table.
    pub(super) fn parent_of(pid: u32) -> Option<u32> {
        lookup(pid)?
            .process(Pid::from_u32(pid))
            .and_then(sysinfo::Process::parent)
            .map(Pid::as_u32)
    }

    pub(super) fn liveness(launched: Launched) -> Liveness {
        let Some(system) = lookup(launched.pid) else {
            return Liveness::Unknown;
        };
        let Some(process) = system.process(Pid::from_u32(launched.pid)) else {
            return Liveness::Gone;
        };
        // A zombie has exited; it lingers only until a parent that is not us waits on it.
        if matches!(
            process.status(),
            ProcessStatus::Zombie | ProcessStatus::Dead
        ) {
            return Liveness::Gone;
        }
        // When it started is the identity; a pid handed to a different process since is not this
        // child, however much else it has in common.
        // Without it, a process holding the pid may or may not be the child, and nothing here
        // can tell: it is not called alive, so it is never signalled, nor gone, so its run is
        // never deleted under it.
        let is_the_child = match (launched.start_ticks, launched.started) {
            (Some(ticks), _) => start_ticks(launched.pid) == Some(ticks),
            (None, Some(started)) => process.start_time() == started,
            (None, None) => return Liveness::Unknown,
        };
        if is_the_child {
            Liveness::Alive
        } else {
            Liveness::Gone
        }
    }
}

cfg_select! {
    windows => {
        /// What npm writes as `claude.cmd`, whose last line runs [`NPM_CLAUDE`].
        const NPM_CLAUDE_SHIM: &str = indoc::indoc! {r#"
            @ECHO off
            GOTO start
            :find_dp0
            SET dp0=%~dp0
            EXIT /b
            :start
            SETLOCAL
            CALL :find_dp0
            "%dp0%\node_modules\@anthropic-ai\claude-code\bin\claude.exe"   %*
        "#};

        /// Where npm keeps Claude's executable, from the directory of its shim.
        const NPM_CLAUDE: &str = r"node_modules\@anthropic-ai\claude-code\bin\claude.exe";

        /// Name the executable behind npm's shim as the program of `invocation`, a Claude's, where
        /// that shim is what the launcher would run.
        ///
        /// Only the shim exactly as npm writes it is seen through: running Claude directly would
        /// skip what a version manager's or an edited one does before it starts Claude.
        pub(crate) fn resolve_npm_claude(invocation: &mut Invocation) {
            if starts_natively(invocation) {
                return;
            }
            let executable = search_path(invocation)
                .find(|dir| dir.join("claude.cmd").is_file())
                .filter(|dir| {
                    std::fs::read_to_string(dir.join("claude.cmd"))
                        .is_ok_and(|text| text.lines().eq(NPM_CLAUDE_SHIM.lines()))
                })
                .map(|dir| dir.join(NPM_CLAUDE))
                .filter(|executable| executable.is_file())
                // The delegate starts in another directory than this process's.
                .and_then(|executable| std::path::absolute(executable).ok());
            if let Some(executable) = executable {
                invocation.set_program(&executable);
            }
        }

        /// Whether the launcher starts `invocation`'s program as the process it records, rather
        /// than through a shim.
        ///
        /// On Windows an npm-installed CLI is a `.cmd` shim, which the launcher falls back to when
        /// the bare name finds no executable, and whose process is the command interpreter rather
        /// than the CLI.
        /// Only a `.exe` on the child's `PATH`, or named by its path, is taken to start natively.
        pub(crate) fn starts_natively(invocation: &Invocation) -> bool {
            let program = Path::new(invocation.program());
            let executable = match program.extension() {
                None => program.with_extension("exe"),
                Some(extension) if extension.eq_ignore_ascii_case("exe") => program.to_path_buf(),
                Some(_) => return false,
            };
            if executable.components().count() > 1 {
                return executable.is_file();
            }
            search_path(invocation).any(|dir| dir.join(&executable).is_file())
        }

        /// The directories of the child's `PATH`, in order.
        fn search_path(invocation: &Invocation) -> impl Iterator<Item = PathBuf> {
            invocation
                .env()
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                .into_iter()
                .flat_map(|(_, path)| std::env::split_paths(path))
        }
    }
    _ => {
        /// Every program starts natively off Windows.
        pub(crate) fn starts_natively(_invocation: &Invocation) -> bool {
            true
        }

        /// npm writes no `.cmd` shim off Windows.
        pub(crate) fn resolve_npm_claude(_invocation: &mut Invocation) {}
    }
}

/// Start a vendor's CLI by its bare name through `spawn`, or by the `.cmd` shim npm installs it as
/// on Windows, which `Command` does not find by that name.
pub(crate) fn spawn_cli<T>(
    program: &str,
    spawn: impl Fn(&str) -> std::io::Result<T>,
) -> std::io::Result<T> {
    match spawn(program) {
        Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::NotFound => {
            spawn(&format!("{program}.cmd")).map_err(|_| error)
        }
        spawned => spawned,
    }
}

/// Keep this process's own standard handles out of every child it starts.
///
/// On Windows a child is handed every inheritable handle of its parent, whatever its own stdio
/// is, and the standard library always asks for that.
/// A process whose standard handles are pipes — an MCP server, or `agentmux start` under a
/// caller that captures its output — holds them as inheritable handles, since it inherited them
/// itself.
/// A detached supervisor or delegate started from it would then hold the caller's pipes open for
/// as long as the turn runs, and the caller would never see the end of the output it is reading.
/// Each child is still given its own stdio, which the standard library duplicates for it, so the
/// originals never need to be inheritable.
/// Called before every spawn, because it is the process's state that is changed, and a library
/// cannot know what its embedder did with it since.
///
/// Only the standard handles are covered.
/// Any other inheritable handle the process holds, such as one an embedder opened as inheritable
/// or one this process inherited beside its standard handles, still reaches every child;
/// excluding those would take a per-child list of the handles to inherit, which the standard
/// library does not offer.
///
/// Elsewhere nothing is needed: a child's standard descriptors are replaced by its own, and every
/// other descriptor the standard library opens is closed on exec.
pub(crate) fn keep_std_handles_from_children() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

        let handles = [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ];
        for handle in handles {
            // A process without one, such as a detached supervisor's missing console, has none to
            // keep.
            if handle.is_null() {
                continue;
            }
            // SAFETY: The call dereferences no memory through `handle`.
            // It only clears the inherit flag in the entry the process's handle table holds for
            // that value, which changes nothing but whether later children receive the handle.
            // A value that names no open handle, such as `INVALID_HANDLE_VALUE` or a standard
            // handle closed since, makes the call fail without effect.
            // A value reused by another handle since would make that one non-inheritable instead,
            // which is equally harmless to memory.
            #[expect(
                unsafe_code,
                reason = "the standard library offers no safe way to stop a handle being inherited, \
                          and this call only clears that flag on the process's own std handles"
            )]
            let cleared = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
            if cleared == 0 {
                tracing::debug!(
                    error = %std::io::Error::last_os_error(),
                    "a standard handle stays inheritable"
                );
            }
        }
    }
}

/// Whether a recorded process is this one, which a supervisor asks of its own record so that it
/// never waits on itself.
///
/// The pid alone would also name the process that holds it in another container on the same store.
/// The start time is not asked: it moves with the clock on Linux, and a supervisor that no longer
/// knew itself would leave its own turn unsettled.
pub(crate) fn is_this_process(launched: Launched) -> bool {
    launched.pid == std::process::id()
        && (launched.start_ticks.is_none()
            || launched.start_ticks == identity::start_ticks(launched.pid))
}

/// The pids of this process's ancestors, nearest first.
///
/// Read from the process table rather than from `getppid` alone, so a wrapper between a delegate
/// and the agentmux it started — a version manager's shim, a shell — does not hide the delegate.
/// The walk is bounded, and stops where the table stops answering.
#[must_use]
pub fn ancestors() -> Vec<u32> {
    const MAX_DEPTH: usize = 32;
    let mut chain = Vec::new();
    let Ok(current) = sysinfo::get_current_pid() else {
        return chain;
    };
    let mut pid = current.as_u32();
    while chain.len() < MAX_DEPTH {
        let Some(parent) = identity::parent_of(pid) else {
            break;
        };
        // pid 0 and pid 1 are the platform's own, and a chain that reaches them is complete; a
        // parent equal to the child would loop.
        if parent <= 1 || parent == pid || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        pid = parent;
    }
    chain
}

cfg_select! {
    unix => {
        mod platform {
            use std::process::Child;

            use nix::sys::signal::killpg;
            use nix::unistd::Pid;

            use super::{Launched, Signal};

            /// Signal the whole process group.
            ///
            /// A delegate CLI spawns tool subprocesses, and signalling only the leader would leave
            /// them running and still writing; the retained handle is not needed because the group
            /// is the address.
            pub(super) fn signal(launched: Launched, _child: Option<&mut Child>, signal: Signal) {
                let Some(group) = launched.process_group.and_then(|g| i32::try_from(g).ok()) else {
                    return;
                };
                let signal = match signal {
                    Signal::Terminate => nix::sys::signal::Signal::SIGTERM,
                    Signal::Kill => nix::sys::signal::Signal::SIGKILL,
                };
                let _ = killpg(Pid::from_raw(group), signal);
            }
        }
    }
    _ => {
        mod platform {
            use std::process::Child;

            use sysinfo::Pid;

            use super::{Launched, Signal};

            /// Windows has no graceful signal; both requests terminate the process outright.
            ///
            /// Only the direct child is reached: nothing here creates a job object, so a tool
            /// subprocess the delegate started may outlive it.
            /// The handle is used while agentmux still holds it; afterwards the process is found by
            /// pid, which the caller has already verified is still this child.
            pub(super) fn signal(launched: Launched, child: Option<&mut Child>, _signal: Signal) {
                if let Some(child) = child {
                    let _ = child.kill();
                    return;
                }
                if let Some(system) = super::identity::lookup(launched.pid)
                    && let Some(process) = system.process(Pid::from_u32(launched.pid))
                {
                    let _ = process.kill();
                }
            }
        }
    }
}

/// What `invocation`'s program prints on stdout for `args`, run in `cwd` with the delegate's
/// environment and `env_overrides` over it, when it exits successfully within `timeout`; `None`
/// when it cannot be run, fails, or outlasts the deadline, which kills it.
fn run_bounded(
    invocation: &Invocation,
    args: &[&str],
    cwd: &Path,
    env_overrides: &BTreeMap<String, String>,
    timeout: std::time::Duration,
) -> Option<String> {
    use std::io::{Read as _, Seek as _};
    use std::process::Stdio;

    /// The most of what the CLI prints that is read, which a version fits many times over.
    const MAX_OUTPUT_BYTES: u64 = 4096;

    let mut env = invocation.env().clone();
    if invocation.billing() == Billing::Subscription {
        scrub_billing_env(&mut env);
    }
    env.extend(env_overrides.clone());
    // Into a file rather than a pipe: a descendant that inherited a pipe can hold it open after
    // the CLI itself has exited, and reading it would then outlast the deadline, where a file is
    // read for what it holds.
    let mut output_file = tempfile::tempfile().ok()?;
    let spawn = |program: &str| {
        std::process::Command::new(program)
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(output_file.try_clone()?))
            .stderr(Stdio::null())
            .spawn()
    };
    keep_std_handles_from_children();
    let program = invocation.program();
    let spawned = spawn(program);
    // An npm-installed CLI on Windows is a `.cmd` shim, which `Command` does not find by its bare
    // name.
    #[cfg(windows)]
    let spawned = spawned.or_else(|_| spawn(&format!("{program}.cmd")));
    let mut child = spawned.ok()?;

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(Some(_) | None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    output_file.rewind().ok()?;
    let mut bytes = Vec::new();
    output_file
        .take(MAX_OUTPUT_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).trim().to_owned())
}
