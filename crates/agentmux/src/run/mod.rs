//! Run directories, ids, lifecycle, retention and resume state.
//!
//! Changes when storage changes.
//!
//! # The shape on disk
//!
//! ```text
//! runs/<run_id>.lock           held while the run is folded, its render published and its turns
//!                              settled, a turn is claimed or its delegate started, a fork of it
//!                              is launched, a steer is submitted, the follow-up queue changes, a
//!                              cancellation is marked or recorded, or the run is removed
//! runs/<run_id>/
//!   meta.json                  delegate, cwd, retention, created_at, and the consultation this
//!                              one continues
//!   continued-by.json          the consultation that continued this one in a fresh session
//!   forked-from.md             the transcript of the consultation this one forked, as it was then
//!   forking/<run_id>           present from a fork's launch until its CLI is seen to have read
//!                              this consultation's session
//!   transcript.md              the rendered transcript, a cache of the fold below
//!   follow-ups.json            pending questions, their dispatch claim, and the worker identity
//!   follow-up-worker.json      what the queue worker runs, with no environment in it
//!   turns/0001/                one directory per turn, numbered from 1 as the transcript's
//!                              headings number turns
//!     question.md              what was asked; also the child's stdin, or the first line its
//!                              supervisor writes there
//!     invocation.json          what was run, and the label the turn was given, written before the
//!                              spawn
//!     queued-follow-up.json    the queue entry that submitted this turn, when queued
//!     events.jsonl             the delegate's raw event stream, exactly as emitted
//!     stderr.log               the delegate's stderr
//!     last-message.md          Codex's closing message, written by the CLI itself
//!     recovered.md             that message, once agentmux has rendered it in place of a reply
//!                              the stream lost
//!     launch.json              the delegate's pid, start time and process group, so a later call
//!                              can check on it
//!     supervisor-plan.json     what the turn's supervisor runs, with no environment in it
//!     supervisor.json          the supervisor's own pid and start time, and how far it got
//!     supervisor.log           what the supervisor printed
//!     app-server.json          the plan a turn driven over `codex app-server` runs under
//!     steer/                   messages steered into such a turn, or into a Claude turn's
//!                              input, and what its driver or supervisor answered
//!     left-running.json        what such a turn left running once its server had exited, and
//!                              whether each still ran after being signalled; written once by
//!                              the driver before it exits, and only when it found anything
//!     cancelling               present once a cancellation was asked for
//!     auto-resume.json         whether agentmux resumes the consultation itself after this turn
//!                              failed, written once, before settled.json
//!     auto-resume-cancelled    present once a cancellation stopped that resume
//!     exit.json                how the child ended and how much it had written, written once and
//!                              never rewritten
//!     settled.json             the commitment that the turn's transcript is published and final,
//!                              written last and never rewritten
//! ```
//!
//! A turn directory counts as a turn once it holds a launch, a supervisor or an exit record.
//! Before that it is a claim: the directory is created under the run's lock as the claim on its
//! index, and the launch is recorded before the lock is released, so a claim with no record can
//! only have been abandoned by a caller that died in between.
//!
//! A store opened [`with_supervisor`](RunStore::with_supervisor) launches each turn's
//! `agentmux supervise`, which starts the delegate itself and settles the turn the moment the
//! delegate has gone; one opened without launches the delegate directly, and its turns settle
//! when they are next read.
//! Only a supervisor holds a turn's delegate back while a fork reads the consultation's session
//! ([`RunStore::fork`]).
//!
//! A supervised turn that fails for a [`ResumeReason`](crate::transcript::ResumeReason) is resumed
//! by its own supervisor, which waits and then asks the delegate to continue as the next turn, as
//! [`AutoResumePolicy`] says.
//!
//! One directory per turn, because each turn is a separate child process.
//! Nothing ever appends to another turn's capture file, so the "the child owns the file
//! descriptor" invariant holds without coordination.
//!
//! # Where truth lives
//!
//! `events.jsonl` is the state; everything else is derived.
//! `transcript.md` is a cache, rewritten from the fold on every read, so an agentmux that died
//! mid-review loses nothing.
//! `settled.json` is the one record a waiter returns on: written after the transcript holding the
//! turn's final section, by whichever settles the turn first, under the lock.
//! Terminal state is decided in this order:
//!
//! 1. a terminal event in the stream — authoritative, because it survives everything else;
//! 2. `exit.json`, when the child was reaped, observed gone, or cancelled;
//! 3. process liveness, as a last resort.
//!
//! # What the lock is for
//!
//! Several agentmux processes may address one consultation — an MCP server and a terminal, or a
//! server restarted underneath a `tail` — and every change to a run's shape is a check followed
//! by a write that another process could act between.
//! So each runs while a `LockedRun` holds the run's advisory lock, either as one of its
//! methods or inside a store method that holds one; the module says which are which.

mod auto_resume;
mod cancel;
mod claude_input;
mod continue_fresh;
mod error;
mod executable;
mod follow_up_queue;
mod fork;
mod id;
mod label;
pub(crate) mod layout;
mod lock;
mod models;
mod publish;
mod quota;
mod records;
mod retention;
mod settle;
mod spawn;
mod status;
mod steer;
mod supervise;
mod wait;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};

use crate::delegate::{AccountChoice, Billing, SessionRef, Vendor};
use crate::launch::{Launched, Launcher, Liveness, is_this_process};
use crate::stream::TurnInput;
use crate::transcript::{Outcome, Transcript, Turn, TurnState};

use executable::Executable;
use layout::{TurnDir, create_private_dir};
use records::{
    ContinuedBy, ExitRecord, LaunchRecord, SettledRecord, SupervisorRecord, TurnFiles,
    read_if_present, read_json, tail_of_file,
};
pub(crate) use status::first_line;
use status::{STATUS_STDERR_TAIL, elapsed_since, last_page_of, page_of};

pub use auto_resume::{AutoResume, AutoResumePolicy};
pub use continue_fresh::CONTENT_FLAGGED_STREAK;
pub use error::{NotResumable, NotRunningReason, RunError, SteerError, UnsteerableReason};
pub use follow_up_queue::{
    FOLLOW_UP_WORKER_SUBCOMMAND, FollowUpQueue, FollowUpQueueError, QueuedFollowUp,
    drive_follow_up_queue,
};
pub use id::{RunId, RunIdError};
pub use label::{RunLabel, RunLabelError};
pub use quota::QuotaReport;
pub use records::{ForkOrigin, LaunchMode, Meta, SettledTurn};
pub use retention::Retention;
pub(crate) use spawn::plain;
pub use spawn::{StartRequest, TURN_END_NOTICE};
pub use status::{
    ConsultationSnapshot, HookReopening, InvalidSince, ListFilter, RunStatus, RunSummary,
    TranscriptPage, TurnLeftRunning, TurnQuestion, describe_delegate, parse_since,
};
pub use supervise::{SUBCOMMAND as SUPERVISE_SUBCOMMAND, supervise};
pub use wait::{Asked, SettledOrAsked, TurnRef, WaitFor, Waited};

/// The run store: one directory per consultation under a state directory.
pub struct RunStore {
    root: PathBuf,
    launcher: Arc<dyn Launcher>,
    probe: Arc<dyn crate::quota::QuotaProbe>,
    host_env: BTreeMap<String, String>,
    /// Vendors this store will not launch, whatever a caller asks for.
    denied: BTreeSet<Vendor>,
    /// Whether this process runs inside a delegate, decided once: neither witness can change
    /// while the process lives.
    inside_delegate: OnceLock<bool>,
    /// The agentmux executable that drives a delegate's CLI in its place, when this store has
    /// one.
    driver: Option<Executable>,
    /// Whether every Codex turn this store launches runs with `codex exec`, even with a driver.
    codex_exec: bool,
    /// The agentmux executable that supervises each turn this store launches, when it launches
    /// them that way.
    supervisor: Option<Executable>,
    /// How a supervised turn that fails for a [`ResumeReason`](crate::transcript::ResumeReason) is
    /// resumed, or `None` when it is left failed.
    auto_resume: Option<AutoResumePolicy>,
}

struct Snapshot {
    consultation: ConsultationSnapshot,
    rendered: String,
}

impl std::fmt::Debug for RunStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl RunStore {
    /// Environment variable that overrides where run directories live.
    pub const STATE_DIR_ENV: &'static str = "AGENTMUX_STATE_DIR";

    /// First interval between polls, so a question answered in a second returns in about a second.
    const MIN_POLL: Duration = Duration::from_millis(250);

    /// Longest interval a wait backs off to.
    const MAX_POLL: Duration = Duration::from_secs(2);

    /// Open a store rooted at `root`, creating it if needed.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when the directory cannot be created.
    pub fn open(
        root: impl Into<PathBuf>,
        launcher: Arc<dyn Launcher>,
        host_env: BTreeMap<String, String>,
    ) -> Result<Self, RunError> {
        // Absolute, because every path under it is handed to children that run in the
        // delegate's working directory: the driver's plan, and `AGENTMUX_STATE_DIR` itself.
        let root = std::path::absolute(root.into())
            .map_err(RunError::io("resolving the state directory"))?;
        create_private_dir(&root)?;
        Ok(Self {
            root,
            launcher,
            // Asking nothing by default, so embedding this library never spawns a process the
            // embedder did not ask for; the binary installs a real probe in `main`.
            probe: Arc::new(crate::quota::DisabledProbe),
            host_env,
            // Every vendor reachable until an operator says otherwise: a terminal denies none.
            denied: BTreeSet::new(),
            inside_delegate: OnceLock::new(),
            // `exec` for every Codex turn until a caller names a driver: embedding this library
            // must not start an executable the embedder did not provide.
            driver: None,
            codex_exec: false,
            // Unsupervised for the same reason.
            supervisor: None,
            // Resumed only by a supervisor, so nothing runs until one is named.
            auto_resume: Some(AutoResumePolicy::DEFAULT),
        })
    }

    /// Launch every turn under a supervisor, `<supervisor> supervise <plan>`, which starts the
    /// turn's delegate, waits for it to go, and settles the turn the moment it has.
    ///
    /// `supervisor` is an `agentmux` executable, which runs [`supervise`](fn@supervise).
    /// With one, a turn's `settled.json` and its final transcript are on disk within moments of
    /// its delegate leaving, whether or not anything is asking about the consultation.
    /// Without one, the delegate is launched directly and its turn settles when something next
    /// reads it.
    /// Independent of [`RunStore::with_driver`]: a driven turn's driver is the delegate
    /// the supervisor starts.
    ///
    /// The file is remembered as it is now, and once it changes, as an upgrade changes it under a
    /// running server, every launch is refused with [`RunError::ExecutableReplaced`].
    #[must_use]
    pub fn with_supervisor(mut self, supervisor: impl Into<PathBuf>) -> Self {
        self.supervisor = Some(Executable::new(supervisor.into()));
        self
    }

    /// Resume a supervised turn that fails for a [`ResumeReason`](crate::transcript::ResumeReason)
    /// as `policy` says, or never with `None`.
    ///
    /// [`AutoResumePolicy::DEFAULT`] until this is called.
    /// Only a store [`with_supervisor`](RunStore::with_supervisor) resumes anything: the turn's
    /// supervisor is what waits and sends the message, and the policy travels in its plan.
    #[must_use]
    pub fn with_auto_resume(mut self, policy: Option<AutoResumePolicy>) -> Self {
        self.auto_resume = policy;
        self
    }

    /// Drive every Codex turn that can run over `codex app-server`, and every pi and opencode
    /// turn, through `driver`, so they can be steered while they run.
    ///
    /// `driver` is an `agentmux` executable: the run store launches it as
    /// `<driver> codex-app-server <plan>`, which runs [`crate::appserver::drive`], or as
    /// `<driver> pi-rpc <plan>`, which runs [`crate::vendor::pi::driver::drive`], or as
    /// `<driver> opencode-serve <plan>`, which runs [`crate::vendor::opencode::driver::drive`].
    /// Only a Codex delegate that inherits its account's settings runs this way — see
    /// `vendor::codex::prepare` — and every other Codex turn still runs over `codex exec`; a store
    /// without a driver refuses a pi or opencode turn.
    /// [`RunStore::with_codex_exec`] keeps Codex turns on `codex exec` all the same.
    /// Like the supervisor, the file is remembered as it is now, and a launch is refused once it
    /// changes.
    #[must_use]
    pub fn with_driver(mut self, driver: impl Into<PathBuf>) -> Self {
        self.driver = Some(Executable::new(driver.into()));
        self
    }

    /// Run every Codex turn with `codex exec`, whether or not this store has a driver.
    ///
    /// A consultation this store starts records the choice, so its follow-ups run over `exec`
    /// through any store.
    /// A follow-up this store launches runs over `exec` too, even of a consultation another store
    /// started driven.
    #[must_use]
    pub fn with_codex_exec(mut self) -> Self {
        self.codex_exec = true;
        self
    }

    /// The environment this store resolves configuration and delegates against.
    ///
    /// Exposed so that a caller building something environment-dependent, such as the MCP
    /// server's instructions, resolves against the same snapshot a consultation will rather than
    /// against whatever the process happens to hold.
    #[must_use]
    pub fn host_env(&self) -> &BTreeMap<String, String> {
        &self.host_env
    }

    /// Install the probe used to ask accounts what they have left.
    #[must_use]
    pub fn with_quota_probe(mut self, probe: Arc<dyn crate::quota::QuotaProbe>) -> Self {
        self.probe = probe;
        self
    }

    /// Refuse to launch delegates of these vendors, whatever a caller asks for.
    ///
    /// `agentmux mcp --deny <vendor>` is the only thing that sets this, so a terminal keeps both
    /// vendors while a server registered inside a harness gives up the one that harness already
    /// spawns natively.
    /// Set by argument and never by environment, like isolation, so what a server offers is fixed
    /// by its registration rather than by whatever environment the host started it in.
    #[must_use]
    pub fn with_denied_vendors(mut self, denied: impl IntoIterator<Item = Vendor>) -> Self {
        self.denied = denied.into_iter().collect();
        self
    }

    /// The vendors this store will not launch.
    ///
    /// Exposed so that a front end can leave a denied vendor out of what it offers, rather than
    /// advertising a choice every call would refuse.
    #[must_use]
    pub fn denied_vendors(&self) -> &BTreeSet<Vendor> {
        &self.denied
    }

    /// The default state directory: `$AGENTMUX_STATE_DIR`, else the platform's own.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NoStateDir`] when the platform has no home directory.
    pub fn default_root(host_env: &BTreeMap<String, String>) -> Result<PathBuf, RunError> {
        if let Some(explicit) = host_env.get(Self::STATE_DIR_ENV).filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(explicit));
        }
        let dirs = directories::ProjectDirs::from("com", "romnn", "agentmux")
            .ok_or(RunError::NoStateDir)?;
        // `state_dir` exists only on Linux; `data_dir` is the right home elsewhere.
        Ok(dirs
            .state_dir()
            .unwrap_or_else(|| dirs.data_dir())
            .to_path_buf())
    }

    /// Where run directories live.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every turn of a run, with its launch and exit records, in order.
    ///
    /// Stops at the first directory holding neither record: that is a claim, not a turn, and
    /// nothing past it can be one either.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when a record exists but cannot be read, and
    /// [`RunError::CorruptRecord`] when one cannot be parsed.
    fn turn_files(&self, run_id: &RunId) -> Result<Vec<TurnFiles>, RunError> {
        let mut turns = Vec::new();
        for (index, dir) in self.turn_dirs(run_id) {
            let files = self.read_turn_files(run_id, index, dir)?;
            if !files.is_recorded() {
                break;
            }
            turns.push(files);
        }
        Ok(turns)
    }

    /// One turn directory's records, whether or not they make it a turn.
    ///
    /// A settlement marker is validated as it is read, so no reader folds, renders or continues
    /// a turn from a marker that does not hold.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::InvalidSettlement`] for a marker that does not hold, besides what
    /// reading a record fails with.
    fn read_turn_files(
        &self,
        run_id: &RunId,
        index: u32,
        dir: layout::TurnDir,
    ) -> Result<TurnFiles, RunError> {
        let settled = read_json::<SettledRecord>(&dir.settled())?;
        if let Some(record) = &settled {
            SettledTurn::validate(run_id, &dir, index, &self.transcript_path(run_id), record)?;
        }
        Ok(TurnFiles {
            index,
            launch: read_json::<LaunchRecord>(&dir.launch())?,
            exit: read_json::<ExitRecord>(&dir.exit())?,
            supervisor: read_json::<SupervisorRecord>(&dir.supervisor())?,
            settled,
            dir,
        })
    }

    /// Whether a turn's delegate has gone, so nothing it does can still change its session.
    ///
    /// A turn is over the moment its stream says so, but both CLIs save the session on their way
    /// out, and a follow-up that resumed before then could miss the end of the conversation or
    /// write beside the process still saving it.
    /// A child whose identity cannot be checked has not gone: it may be the delegate still
    /// saving, and the uncertainty clears once nothing holds its pid.
    ///
    /// A supervised turn whose delegate is not recorded yet has not gone either: its supervisor
    /// is still starting it, unless a record says it never started.
    fn delegate_has_exited(&self, files: &TurnFiles) -> bool {
        match (&files.exit, &files.launch) {
            // A supervisor starts nothing once a record exists, so a turn cancelled before its
            // delegate was recorded never had one.
            (Some(ExitRecord::Exited { .. } | ExitRecord::NotStarted { .. }), _)
            | (Some(ExitRecord::Cancelled { .. }), None) => true,
            (_, Some(record)) => {
                self.child_has_gone(record.launched) && !self.runs_out_of_sight(files)
            }
            (None, None) => files.supervisor.is_none(),
        }
    }

    /// Whether a turn's processes run where this process cannot find them, so that a pid it does
    /// not find says nothing about them.
    ///
    /// A supervisor that holds its lock is running, and one that is running and cannot be found
    /// runs outside this process's view, with the delegate it started.
    fn runs_out_of_sight(&self, files: &TurnFiles) -> bool {
        files
            .supervisor
            .as_ref()
            .is_some_and(|supervisor| self.child_has_gone(supervisor.launched))
            && files.dir.supervisor_lock_is_held()
    }

    /// Whether the supervisor `supervisor` names, of the turn in `dir`, is still running.
    ///
    /// The lock it holds says so to every reader, also to one that cannot find its pid because it
    /// has a process table of its own, such as a shell in Codex's sandbox.
    /// The pid is asked for as well: a supervisor that is still starting has no lock yet, and an
    /// older agentmux's never takes one.
    fn supervisor_runs(&self, dir: &layout::TurnDir, supervisor: &SupervisorRecord) -> bool {
        !self.child_has_gone(supervisor.launched) || dir.supervisor_lock_is_held()
    }

    /// Whether a live supervisor other than this process will settle its turn's departure.
    ///
    /// Only the supervisor holds its delegate's handle, so only it can record the exit status a
    /// silent failure is explained by; another observer that recorded the departure first would
    /// freeze an exit of unknown status in its place.
    /// A supervisor that has gone settles nothing, and the next observer repairs its turn.
    fn supervisor_will_settle(&self, files: &TurnFiles) -> bool {
        files.supervisor.as_ref().is_some_and(|supervisor| {
            !is_this_process(supervisor.launched) && self.supervisor_runs(&files.dir, supervisor)
        })
    }

    /// Whether a launched child has gone: reaped through the handle this process kept, or no
    /// longer the process its record names.
    ///
    /// Reaped first, because a finished child of this process lingers as a zombie until it is,
    /// and its liveness would read alive.
    /// A child whose identity cannot be checked has not gone.
    pub(super) fn child_has_gone(&self, launched: Launched) -> bool {
        self.launcher.reap(launched).is_some() || self.launcher.liveness(launched) == Liveness::Gone
    }

    /// Everything currently known about a consultation.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation.
    pub fn status(&self, run_id: &RunId) -> Result<RunStatus, RunError> {
        Ok(self.snapshot(run_id)?.consultation.status)
    }

    /// Read a consultation as typed turns and messages, including its current status.
    ///
    /// Use the snapshot to render a consultation started with [`RunStore::start`].
    /// For input, use [`RunStore::steer_turn`] with a target from [`RunStore::pin_turn`], or
    /// [`RunStore::queue_follow_up`] to start a separate turn when the session is ready.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`RunStore::status`].
    pub fn consultation(&self, run_id: &RunId) -> Result<ConsultationSnapshot, RunError> {
        Ok(self.snapshot(run_id)?.consultation)
    }

    /// The state of a consultation and a page of its transcript, from one reading of the files.
    ///
    /// One fold serves both, so the state and the page describe the same instant: a `tail` cannot
    /// say `running` above a page that already carries the completed footer.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation.
    pub fn view(
        &self,
        run_id: &RunId,
        offset: u64,
        max_bytes: usize,
    ) -> Result<(RunStatus, TranscriptPage), RunError> {
        let Snapshot {
            consultation: ConsultationSnapshot { status, .. },
            rendered: full,
        } = self.snapshot(run_id)?;
        Ok((status, page_of(&full, offset, max_bytes)))
    }

    /// The state of a consultation and the last `max_bytes` of its transcript, from one reading of
    /// the files.
    ///
    /// For a caller that wants what the delegate is doing now without paging there from a cursor.
    /// The page's [`TranscriptPage::next_offset`] is the end of the transcript, so a caller
    /// follows on from it with [`RunStore::view`].
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation.
    pub fn view_end(
        &self,
        run_id: &RunId,
        max_bytes: usize,
    ) -> Result<(RunStatus, TranscriptPage), RunError> {
        let Snapshot {
            consultation: ConsultationSnapshot { status, .. },
            rendered: full,
        } = self.snapshot(run_id)?;
        Ok((status, last_page_of(&full, max_bytes)))
    }

    /// One page of the rendered transcript, from the same single fold as [`RunStore::view`].
    ///
    /// Most callers want only the page, and each would otherwise discard the state half of the
    /// pair.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation.
    pub fn page(
        &self,
        run_id: &RunId,
        offset: u64,
        max_bytes: usize,
    ) -> Result<TranscriptPage, RunError> {
        let (_, page) = self.view(run_id, offset, max_bytes)?;
        Ok(page)
    }

    /// Fold once, publish the render, and describe the consultation from that one reading.
    ///
    /// Returns the whole render alongside the status, for the caller to page.
    fn snapshot(&self, run_id: &RunId) -> Result<Snapshot, RunError> {
        let meta = self.meta(run_id)?;
        // Folded and published under the lock, so the reading that is published is one no other
        // caller can settle differently in between; everything slow happens after it.
        // Every turn that has become final is settled by the same hold, so a reader repairs what
        // a supervisor that died left behind, and an older store is settled as it is read.
        let run = self.lock(run_id)?;
        let publish::Published {
            mut state,
            rendered: publish::Rendered { text: full, .. },
        } = run.fold_and_publish(&meta)?;
        let follow_up_queue = run.queue_status()?;
        // Released before the slow lookups below, which need no lock.
        // ast-grep-ignore: no-explicit-drop
        drop(run);
        self.resolve_rate_limit_lookups(&meta, &mut state);

        // A run with no turn yet describes where its first one will be.
        let turn = self.turn_dir(
            run_id,
            state.newest.as_ref().map_or(0, |newest| newest.index),
        );
        let outcome = state.transcript.outcome();
        let turns = &state.transcript.turns;
        let quota = self.quota_for_failure(&turn, &meta, &outcome);
        let delegate_stderr = failure_stderr(&outcome, state.newest.as_ref(), &turn);

        let newest_index = state.newest.as_ref().map(|newest| newest.index);
        let spend = meta.spend(&state.transcript.turns);
        let delegate = self.current_delegate(&meta, newest_index)?;
        // The configuration and the vendor's store are read only for a session the cheap
        // conditions admit, and only a refusal past those is worth naming: the rest follow from
        // the turn's state, which status already reports.
        let follow_up = Self::resumable_session(&meta, &state)
            .ok()
            .map(|session| self.refuse_follow_up(&meta, delegate.clone(), &session, newest_index));
        let steerable = state
            .newest
            .as_ref()
            .is_some_and(|newest| self.steer_server(&outcome, newest, &turn).is_ok());
        let status = RunStatus {
            run_id: run_id.clone(),
            label: match newest_index {
                Some(index) => self.label_of_turn(run_id, index)?,
                None => None,
            },
            delegate,
            cwd: meta.cwd.clone(),
            activity: turns.last().and_then(Turn::activity).cloned(),
            elapsed: elapsed_since(meta.created_at, &outcome, state.last_activity),
            created_at: meta.created_at,
            turns: u32::try_from(state.transcript.turns.len()).unwrap_or(u32::MAX),
            message_count: state.transcript.messages().count(),
            usage: spend.total(),
            cost_usd: spend.total_cost_usd(),
            spend,
            resolved_model: state.transcript.resolved_model().map(ToOwned::to_owned),
            rewritten_from: meta.rewritten_from.clone(),
            unsaved_session_store: state.unsaved_session_store().map(Path::to_path_buf),
            delegate_stderr,
            unrecognised: state.transcript.unrecognised(),
            hook_reopening: HookReopening::of_turns(
                &state.transcript.turns,
                meta.delegate.isolation,
            ),
            earlier_failures: state.transcript.earlier_failures(),
            delegate_questions: TurnQuestion::of_turns(&state.transcript.turns),
            unreplied_delegate_questions: TurnQuestion::unreplied(&state.transcript.turns),
            left_running: TurnLeftRunning::of_turns(&state.transcript.turns),
            quota,
            // The newest window wins: an earlier turn's reading is stale the moment another
            // arrives, and a caller acting on it would wait against a window that already moved.
            usage_window: state
                .transcript
                .turns
                .iter()
                .rev()
                .find_map(|turn| turn.usage_window.clone()),
            broke_continuity: turns.iter().any(|turn| turn.broke_continuity),
            has_undecoded_app_server_messages: turns
                .iter()
                .any(|turn| turn.has_undecoded_app_server_messages),
            transcript_path: self.transcript_path(run_id),
            events_path: turn.events(),
            stderr_path: turn.stderr(),
            transcript_bytes: u64::try_from(full.len()).unwrap_or(u64::MAX),
            // Advertised only when a follow-up would actually work, because `next_steps` turns
            // this into a recommendation and a caller that takes it pays for the turn.
            resumable: matches!(follow_up, Some(Ok(()))),
            follow_up_refused: follow_up.and_then(Result::err).map(|err| err.to_string()),
            steerable,
            strictly_steerable: steerable && steer::strict_steer(meta.delegate.vendor()),
            follow_up_queue,
            billing: state.transcript.turns.last().and_then(|turn| turn.billing),
            settled: state.newest.as_ref().is_some_and(|newest| newest.settled),
            auto_resume: match &state.newest {
                Some(newest) => self.auto_resume_at_index(run_id, newest.index)?,
                None => None,
            },
            content_flagged_in_a_row: state.transcript.content_flagged_in_a_row(),
            mcp_servers: meta.mcp_servers.keys().cloned().collect(),
            continues: meta.continues.clone(),
            forked_from: meta.forked_from.as_ref().map(|from| from.origin.clone()),
            continued_by: read_json::<ContinuedBy>(&self.continued_by_path(run_id))?
                .map(|record| record.run_id),
            outcome,
        };
        Ok(Snapshot {
            consultation: ConsultationSnapshot {
                status,
                transcript: state.transcript,
                streaming_reply: state.streaming_reply,
            },
            rendered: full,
        })
    }

    /// Recent consultations that `filter` admits, newest first, at most `limit` of them.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when the run directory cannot be listed.
    pub fn list(&self, limit: usize, filter: &ListFilter) -> Result<Vec<RunSummary>, RunError> {
        // Ordered by the recorded creation time, not by the id.
        // Ids lead with a second-precision timestamp, so two consultations started in the same
        // second — the common case, since fanning one question out across both vendors starts them
        // back to back — would otherwise be ordered by their random suffix.
        let mut metas: Vec<Meta> = self
            .run_ids()?
            .into_iter()
            // A half-written or hand-mangled run directory must not break `list`, which is the
            // tool a caller reaches for precisely when something has gone wrong.
            .filter_map(|run_id| self.meta(&run_id).ok())
            .collect();
        metas.sort_unstable_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.run_id.cmp(&a.run_id))
        });

        // Summarised lazily, newest first, so a listing summarises only as many runs as it needs
        // to fill `limit` with ones the filter admits.
        Ok(metas
            .into_iter()
            .filter_map(|meta| self.summary(meta, filter))
            .take(limit)
            .collect())
    }

    /// One consultation's line in `list`, or `None` for one `filter` leaves out or whose records
    /// cannot be read.
    fn summary(&self, meta: Meta, filter: &ListFilter) -> Option<RunSummary> {
        // What the records alone decide is asked first, because the fold below reads the whole
        // capture of every turn.
        if filter.since.is_some_and(|since| meta.created_at < since) {
            return None;
        }
        let run = self.lock(&meta.run_id).ok()?;
        let newest = self.turn_files(&meta.run_id).ok()?.pop();
        let label = match &newest {
            Some(newest) => self.label_of_turn(&meta.run_id, newest.index).ok()?,
            None => None,
        };
        if let Some(needle) = &filter.label
            && !label.as_ref().is_some_and(|label| label.matches(needle))
        {
            return None;
        }
        let in_state =
            |outcome: &Outcome| filter.state.is_none_or(|state| outcome.state() == state);
        if let Some(settled) = newest.and_then(|newest| newest.settled)
            && !in_state(&settled.outcome)
        {
            return None;
        }

        // The whole consultation is folded, because what it spent is derived from every turn's
        // report: a Codex turn's figures are its session's running total, which only the turns
        // before it can take apart.
        // The outcome and the pricing are the newest turn's, as `status` reports them, and the
        // question is the first turn's own file.
        let state = run.fold_run(&meta).ok()?;
        let newest = state.transcript.turns.last();
        let newest_index = newest.map(|turn| turn.index);
        let outcome = newest.map_or(Outcome::Running, |turn| turn.outcome.clone());
        if !in_state(&outcome) {
            return None;
        }
        let billing = newest.and_then(|turn| turn.billing);
        let spend = meta.spend(&state.transcript.turns);
        // As the newest turn ran, as `status` describes it.
        let current = self.current_delegate(&meta, newest_index).ok()?;
        let question = std::fs::read_to_string(self.turn_dir(&meta.run_id, 0).question())
            .map(|question| first_line(&question, 120))
            .unwrap_or_default();
        let mut delegate = describe_delegate(&current, meta.rewritten_from.as_ref());
        // Said where every listing shows it, as the status header says it.
        if billing == Some(Billing::Api) {
            delegate.push_str(" billing=api");
        }
        Some(RunSummary {
            run_id: meta.run_id,
            label,
            delegate,
            vendor: current.vendor(),
            model: current.model.clone(),
            effort: current.effort.clone(),
            cwd: meta.cwd,
            outcome,
            last_activity: state.last_activity.map(DateTime::<Utc>::from),
            turns: newest_index.map_or(0, |index| index.saturating_add(1)),
            delegate_questions: state
                .transcript
                .turns
                .iter()
                .map(|turn| turn.delegate_questions.len())
                .sum(),
            unreplied_delegate_questions: TurnQuestion::unreplied(&state.transcript.turns),
            created_at: meta.created_at,
            question,
            billing,
            totals: spend.totals(),
        })
    }

    /// What agentmux recorded when the consultation began.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation, or
    /// [`RunError::Corrupt`] when its metadata cannot be parsed.
    pub fn meta(&self, run_id: &RunId) -> Result<Meta, RunError> {
        let path = self.run_dir(run_id).join("meta.json");
        let Some(text) = read_if_present(&path, std::fs::read_to_string)? else {
            return Err(RunError::NotFound(run_id.clone()));
        };
        let mut meta: Meta = serde_json::from_str(&text).map_err(|source| RunError::Corrupt {
            run_id: run_id.clone(),
            source,
        })?;
        // Every account is resolved when a consultation starts, so an unresolved one is a record
        // written before agentmux pinned the CLI login, which is what such a record ran on.
        if meta.delegate.account == AccountChoice::Default {
            meta.delegate.account = AccountChoice::CliLogin;
        }
        Ok(meta)
    }

    /// Poll until a consultation's newest turn reaches a terminal state, or until `timeout`
    /// elapses.
    ///
    /// Never fails for taking too long: on timeout it simply returns, the consultation carries
    /// on, and the caller's next `status` or `view` says so.
    /// Both hosts cap how long a tool call may block — Codex at sixty seconds by default — so
    /// callers pass a cap well under theirs.
    /// This is a bounded observation, not a completion signal: it returns when the stream says
    /// the turn ended, which may be before the turn has settled.
    /// [`RunStore::wait_for_settlement`] is the wait that returns only then.
    ///
    /// The turn is the newest one when the wait begins, and stays that one: a follow-up started
    /// meanwhile is not waited for in its place.
    /// The wait folds only that turn on each poll, renders and writes nothing, and backs its
    /// interval off towards a two-second ceiling.
    /// A quick answer still returns almost immediately; a ninety-minute review is not re-rendered
    /// several thousand times on its way there.
    ///
    /// Returns the turn's state when the wait ended, [`TurnState::Running`] when the timeout passed
    /// first, and `None` when there was no turn to wait for, or it has gone.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation.
    pub async fn wait_until_terminal(
        &self,
        run_id: &RunId,
        timeout: Duration,
    ) -> Result<Option<TurnState>, RunError> {
        let meta = self.meta(run_id)?;
        let Some(pinned) = self.turn_files(run_id)?.last().map(|files| files.index) else {
            return Ok(None);
        };
        // A timeout too large to add to the clock is a wait with no deadline.
        let deadline = tokio::time::Instant::now().checked_add(timeout);
        let mut interval = Self::MIN_POLL;
        loop {
            let state = {
                let run = self.lock(run_id)?;
                match self
                    .turn_files(run_id)?
                    .iter()
                    .find(|files| files.index == pinned)
                {
                    Some(files) => run.fold_turn(&meta, files)?.turn.outcome.state(),
                    None => return Ok(None),
                }
            };
            if state != TurnState::Running {
                return Ok(Some(state));
            }
            let now = tokio::time::Instant::now();
            let sleep = match deadline {
                Some(deadline) if now >= deadline => return Ok(Some(state)),
                Some(deadline) => interval.min(deadline - now),
                None => interval,
            };
            tokio::time::sleep(sleep).await;
            interval = (interval * 2).min(Self::MAX_POLL);
        }
    }

    fn run_ids(&self) -> Result<Vec<RunId>, RunError> {
        let dir = self.runs_dir();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(RunError::Io {
                    context: format!("listing {}", dir.display()),
                    source,
                });
            }
        };
        Ok(entries
            .flatten()
            // Lock files sit beside the run directories and carry a `.lock` suffix, which is not
            // an id.
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| RunId::parse(entry.file_name().to_str()?).ok())
            .collect())
    }
}

/// Everything the fold over a run's capture files established.
#[derive(Debug)]
pub(super) struct RunState {
    pub(super) transcript: Transcript,
    streaming_reply: Option<String>,
    pub(super) session: Option<SessionRef>,
    /// What the fold established about the newest turn, or `None` for a run with no turn.
    pub(super) newest: Option<NewestTurn>,
    pub(super) last_activity: Option<SystemTime>,
    /// The usage windows the fold left to [`RunStore::resolve_rate_limit_lookups`].
    pending_rate_limit_lookups: Vec<settle::RateLimitLookup>,
    /// Whether each turn, by index, has settled or can.
    finality: BTreeMap<u32, settle::Finality>,
}

/// What the fold established about a run's newest turn, which is the one `status` describes, a
/// steer reaches, and a follow-up continues.
#[derive(Debug, Clone, Copy)]
pub(super) struct NewestTurn {
    /// Its index.
    pub(super) index: u32,
    /// What decided its outcome, once something has.
    pub(super) settled_by: Option<SettledBy>,
    /// How its delegate was launched.
    pub(super) launch_mode: LaunchMode,
    /// Whether it takes an instruction now, as its capture says.
    pub(super) input: TurnInput,
    /// Whether it is settled, committed by this fold or an earlier one, which a follow-up waits
    /// for.
    pub(super) settled: bool,
    /// Whether its delegate has gone, from the same observation the settlement was decided on.
    ///
    /// Apart from `settled` only for a cancellation the delegate survived: the turn is frozen
    /// and settled, but the process saving its session is still there.
    pub(super) delegate_gone: bool,
    /// Its delegate, as its launch record names it.
    pub(super) delegate: Option<Launched>,
    /// Its supervisor, as its supervisor record names it.
    pub(super) supervisor: Option<Launched>,
}

/// What decided a turn's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettledBy {
    /// A terminal event in its stream.
    TerminalEvent,
    /// Its exit record, because the stream carried no terminal event.
    ExitRecord,
}

impl RunState {
    /// Where the newest turn's delegate could not save its session, when it could not.
    ///
    /// The newest turn decides: it is the one a follow-up would resume, and a turn that was not
    /// kept leaves nothing for the CLI to continue from, whatever the earlier turns saved.
    fn unsaved_session_store(&self) -> Option<&Path> {
        self.transcript
            .turns
            .last()
            .and_then(|turn| turn.unsaved_session_store.as_deref())
    }
}

fn failure_stderr(outcome: &Outcome, newest: Option<&NewestTurn>, dir: &TurnDir) -> Option<String> {
    // The exit record already quotes the tail it froze.
    if !matches!(outcome, Outcome::Failed { .. })
        || newest.is_some_and(|newest| newest.settled_by == Some(SettledBy::ExitRecord))
    {
        return None;
    }
    tail_of_file(&dir.stderr(), STATUS_STDERR_TAIL)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}
