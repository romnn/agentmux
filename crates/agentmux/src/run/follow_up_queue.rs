//! Follow-ups wait in the consultation's store and launch under its run lock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::delegate::{Billing, FromSession, Invocation, PermissionOptions};
use crate::launch::{LaunchInput, LaunchSpec, Launched, ProcessLauncher};
use crate::transcript::Outcome;

use super::auto_resume::{AutoResume, AutoResumePolicy};
use super::error::RunError;
use super::lock::LockedRun;
use super::records::{Meta, read_json, write_json};
use super::spawn::{NextTurn, Resolution};
use super::{RunId, RunStore, is_this_process};

/// The hidden command that dispatches a consultation's queued follow-ups.
pub const FOLLOW_UP_WORKER_SUBCOMMAND: &str = "drive-follow-ups";

/// A question waiting to be sent as a separate turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedFollowUp {
    /// The identifier used to withdraw this question.
    pub id: Uuid,
    /// The question as supplied by the caller.
    pub question: String,
}

/// The pending follow-ups and why they are held, if any.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FollowUpQueue {
    /// Pending questions in delivery order.
    pub pending: Vec<QueuedFollowUp>,
    /// What stopped dispatch, if the queue needs to be resumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
}

impl FollowUpQueue {
    /// Whether there are any pending questions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Why a requested queue operation could not run.
#[derive(Debug, thiserror::Error)]
pub enum FollowUpQueueError {
    /// The caller did not supply a question.
    #[error("the queued follow-up question is empty")]
    EmptyQuestion,
    /// A worker could not be started by this store.
    #[error("queuing follow-ups requires an agentmux supervisor")]
    NoSupervisor,
    /// This question already started or is absent.
    #[error("follow-up {0} is no longer queued")]
    NotQueued(Uuid),
    /// The consultation was continued in a fresh session, which takes its follow-ups instead.
    #[error(
        "the consultation was continued in a fresh session; ask the follow-up there, in the \
         consultation its status names"
    )]
    ContinuedFresh,
}

#[derive(Default, Deserialize, Serialize)]
struct Queue {
    pending: Vec<QueuedFollowUp>,
    held: Option<String>,
    worker: Option<Launched>,
    claim: Option<Claim>,
    retry_after: Option<u32>,
}

#[derive(Deserialize, Serialize)]
struct Claim {
    id: Uuid,
    index: u32,
}

#[derive(Deserialize, Serialize)]
struct WorkerPlan {
    root: PathBuf,
    run_id: RunId,
    supervisor: PathBuf,
    driver: Option<PathBuf>,
    codex_exec: bool,
    auto_resume: Option<AutoResumePolicy>,
}

enum Dispatch {
    Wait,
    Settled,
}

impl RunStore {
    fn queue_path(&self, run_id: &RunId) -> PathBuf {
        self.run_dir(run_id).join("follow-ups.json")
    }

    fn read_queue(&self, run_id: &RunId) -> Result<Queue, RunError> {
        let mut queue = read_json::<Queue>(&self.queue_path(run_id))?.unwrap_or_default();
        if let Some(claim) = &queue.claim {
            let turn = self.turn_dir(run_id, claim.index);
            if turn.holds_a_record()
                && read_json::<Uuid>(&turn.queued_follow_up())? == Some(claim.id)
            {
                queue.pending.retain(|entry| entry.id != claim.id);
                queue.claim = None;
            }
        }
        Ok(queue)
    }

    /// Inspect a consultation's pending follow-ups without starting one.
    ///
    /// # Errors
    ///
    /// Returns an error when the consultation or its queue cannot be read.
    pub fn follow_up_queue(&self, run_id: &RunId) -> Result<FollowUpQueue, RunError> {
        self.meta(run_id)?;
        let run = self.lock(run_id)?;
        run.queue_status()
    }

    fn queue_status_locked(&self, run_id: &RunId) -> Result<FollowUpQueue, RunError> {
        let Queue {
            pending,
            held,
            worker,
            ..
        } = self.read_queue(run_id)?;
        let held = held.or_else(|| {
            (!pending.is_empty() && worker.is_none_or(|worker| self.child_has_gone(worker)))
                .then(|| "the follow-up worker is stopped; resume the queue to continue".into())
        });
        Ok(FollowUpQueue { pending, held })
    }

    /// Queue a question for the next available turn of the same native session.
    ///
    /// Automatic recovery of a failed turn takes precedence. An unrecovered failure or a
    /// cancellation holds pending questions until the caller explicitly resumes the queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the question is empty, the consultation cannot be read, or its
    /// store cannot start a worker with permission to launch this delegate.
    pub fn queue_follow_up(
        &self,
        run_id: &RunId,
        question: &str,
    ) -> Result<QueuedFollowUp, RunError> {
        if question.trim().is_empty() {
            return Err(FollowUpQueueError::EmptyQuestion.into());
        }
        let meta = self.meta(run_id)?;
        self.refuse_to_spawn(meta.delegate.vendor())?;
        let _run = self.lock(run_id)?;
        self.meta(run_id)?;
        let mut queue = self.read_queue(run_id)?;
        let entry = QueuedFollowUp {
            id: Uuid::new_v4(),
            question: question.to_owned(),
        };
        queue.pending.push(entry.clone());
        self.save_and_start_queue(&meta, &mut queue)?;
        Ok(entry)
    }

    /// Withdraw a queued follow-up before its turn is launched.
    ///
    /// # Errors
    ///
    /// Returns an error when the question is no longer pending or the queue cannot be saved.
    pub fn withdraw_follow_up(&self, run_id: &RunId, id: Uuid) -> Result<(), RunError> {
        self.meta(run_id)?;
        let _run = self.lock(run_id)?;
        let mut queue = self.read_queue(run_id)?;
        let Some(index) = queue.pending.iter().position(|entry| entry.id == id) else {
            return Err(FollowUpQueueError::NotQueued(id).into());
        };
        queue.pending.remove(index);
        if queue.pending.is_empty() {
            queue.held = None;
            queue.retry_after = None;
            queue.claim = None;
        }
        write_json(&self.queue_path(run_id), &queue)
    }

    /// Restart dispatch, allowing a resumable failure of the current turn to be followed up.
    ///
    /// # Errors
    ///
    /// Returns the refusals the worker would otherwise find only once restarted:
    /// [`FollowUpQueueError::ContinuedFresh`] for a consultation continued in a fresh session, and
    /// [`RunError::NotResumable`] when the newest turn has settled with nothing a follow-up could
    /// continue.
    /// Returns an error too when the consultation or queue cannot be read, or its worker cannot
    /// start.
    pub fn resume_follow_up_queue(&self, run_id: &RunId) -> Result<(), RunError> {
        let meta = self.meta(run_id)?;
        self.refuse_to_spawn(meta.delegate.vendor())?;
        let run = self.lock(run_id)?;
        self.meta(run_id)?;
        let mut queue = self.read_queue(run_id)?;
        if queue.pending.is_empty() {
            return Ok(());
        }
        self.refuse_continued(run_id)?;
        let state = run.fold_run(&meta)?;
        match RunStore::resumable_session(run_id, &state) {
            Ok(_)
            | Err(
                super::NotResumable::StillRunning { .. }
                | super::NotResumable::AwaitingDelegateExit { .. },
            ) => {}
            Err(err) => return Err(err.into()),
        }
        queue.retry_after = state.newest.and_then(|newest| {
            matches!(state.transcript.outcome(), Outcome::Failed { .. }).then_some(newest.index)
        });
        queue.held = None;
        self.save_and_start_queue(&meta, &mut queue)
    }

    /// Refuse to dispatch the queue of a consultation continued in a fresh session.
    fn refuse_continued(&self, run_id: &RunId) -> Result<(), FollowUpQueueError> {
        if self.continued_by_path(run_id).is_file() {
            return Err(FollowUpQueueError::ContinuedFresh);
        }
        Ok(())
    }

    fn save_and_start_queue(&self, meta: &Meta, queue: &mut Queue) -> Result<(), RunError> {
        let path = self.queue_path(&meta.run_id);
        if queue.held.is_some()
            || queue
                .worker
                .is_some_and(|worker| !self.child_has_gone(worker))
        {
            return write_json(&path, queue);
        }
        self.refuse_replaced_executables()?;
        let supervisor = self
            .supervisor
            .as_ref()
            .ok_or(FollowUpQueueError::NoSupervisor)?;
        let run_dir = self.run_dir(&meta.run_id);
        let plan_path = run_dir.join("follow-up-worker.json");
        let plan = WorkerPlan {
            root: self.root.clone(),
            run_id: meta.run_id.clone(),
            supervisor: supervisor.path().to_path_buf(),
            driver: self
                .driver
                .as_ref()
                .map(|driver| driver.path().to_path_buf()),
            codex_exec: self.codex_exec,
            auto_resume: self.auto_resume,
        };
        write_json(&plan_path, &plan)?;
        let mut invocation = Invocation::prepared(
            plan.supervisor.to_string_lossy().into_owned(),
            Vec::new(),
            self.host_env.clone(),
            // This process resolves each launch from the host's environment. The delegate
            // still goes through the normal account allowlist and billing checks.
            Billing::Api,
        );
        invocation.set_driver_command(&plan.supervisor, FOLLOW_UP_WORKER_SUBCOMMAND, &plan_path);
        let log = run_dir.join("follow-up-worker.log");
        let worker = self.launcher.launch(&LaunchSpec {
            invocation: &invocation,
            cwd: &meta.cwd,
            input: LaunchInput::Question(&plan_path),
            events: &log,
            stderr: &log,
        })?;
        queue.worker = Some(worker);
        write_json(&path, queue)
    }
}

impl LockedRun<'_> {
    pub(super) fn queue_status(&self) -> Result<FollowUpQueue, RunError> {
        self.store.queue_status_locked(&self.run_id)
    }

    pub(super) fn hold_follow_up_queue(&self) -> Result<(), RunError> {
        let path = self.store.queue_path(&self.run_id);
        if path.is_file() {
            let mut queue = self.store.read_queue(&self.run_id)?;
            if !queue.pending.is_empty() {
                queue.held = Some("the consultation was cancelled".into());
                write_json(&path, &queue)?;
            }
        }
        Ok(())
    }

    fn advance_queue(&self, meta: &Meta, queue: &mut Queue) -> Result<Dispatch, RunError> {
        let store = self.store;
        store.refuse_continued(&self.run_id)?;
        let Some(newest) = store.turn_files(&self.run_id)?.into_iter().last() else {
            queue.held = Some("the consultation has no turn to follow up".into());
            return Ok(Dispatch::Settled);
        };
        if newest.settled.is_none() && store.supervisor_will_settle(newest.supervisor.as_ref()) {
            return Ok(Dispatch::Wait);
        }
        let index = newest.index;
        if self.automatic_recovery_is_pending(index)? {
            return Ok(Dispatch::Wait);
        }
        let state = self.fold_and_publish(meta)?.state;
        let outcome = state.transcript.outcome();
        if !outcome.is_terminal() {
            return Ok(Dispatch::Wait);
        }
        if newest.settled.is_none() && self.automatic_recovery_is_pending(index)? {
            return Ok(Dispatch::Wait);
        }
        if matches!(outcome, Outcome::Failed { .. }) && queue.retry_after != Some(index) {
            queue.held = Some(format!("turn {} failed", index.saturating_add(1)));
            return Ok(Dispatch::Settled);
        }
        let session = match RunStore::resumable_session(&self.run_id, &state) {
            Ok(session) => session,
            Err(super::NotResumable::AwaitingDelegateExit { .. }) => return Ok(Dispatch::Wait),
            Err(err) => return Err(err.into()),
        };
        let Some(entry) = queue.pending.first() else {
            return Ok(Dispatch::Settled);
        };
        let delegate = store.current_delegate(meta, Some(index))?;
        let (delegate, config) =
            store.prepare_follow_up(meta, delegate, PermissionOptions::default())?;
        let next = NextTurn {
            delegate: &delegate,
            index: index.saturating_add(1),
            question: &entry.question,
            images: &[],
            from_session: Some(&FromSession::Resume(session)),
            label: None,
        };
        // The turn records its queue ID before anything can launch. An observer can recover a
        // completed claim even if this worker exited before it saved the queue again.
        let id = entry.id;
        queue.claim = Some(Claim {
            id,
            index: next.index,
        });
        write_json(&store.queue_path(&self.run_id), queue)?;
        self.launch_turn_from(meta, &next, Resolution::Configured(&config), Some(id))?;
        queue.pending.retain(|entry| entry.id != id);
        queue.claim = None;
        queue.retry_after = None;
        Ok(Dispatch::Settled)
    }

    fn automatic_recovery_is_pending(&self, index: u32) -> Result<bool, RunError> {
        Ok(matches!(
            self.store.auto_resume_at_index(&self.run_id, index)?,
            Some(AutoResume::Scheduled { .. })
        ))
    }
}

/// Dispatch a saved queue until it drains or the consultation needs attention.
#[must_use]
pub async fn drive_follow_up_queue(plan_path: &Path, env: BTreeMap<String, String>) -> i32 {
    match drive(plan_path, env).await {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("agentmux: follow-up queue: {err}");
            1
        }
    }
}

async fn drive(plan_path: &Path, env: BTreeMap<String, String>) -> Result<(), RunError> {
    let Some(plan) = read_json::<WorkerPlan>(plan_path)? else {
        return Ok(());
    };
    let mut store = RunStore::open(&plan.root, Arc::new(ProcessLauncher::new()), env)?
        .with_supervisor(&plan.supervisor)
        .with_auto_resume(plan.auto_resume);
    if let Some(driver) = &plan.driver {
        store = store.with_driver(driver);
    }
    if plan.codex_exec {
        store = store.with_codex_exec();
    }
    while drive_once(&store, &plan.run_id)? {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}

fn drive_once(store: &RunStore, run_id: &RunId) -> Result<bool, RunError> {
    let run = store.lock(run_id)?;
    let mut queue = store.read_queue(run_id)?;
    if !queue.worker.is_some_and(is_this_process) {
        return Ok(false);
    }
    let meta = store.meta(run_id)?;
    if !queue.pending.is_empty() && queue.held.is_none() {
        match run.advance_queue(&meta, &mut queue) {
            Ok(Dispatch::Wait) => return Ok(true),
            Ok(Dispatch::Settled) => {}
            Err(err) => queue.held = Some(err.to_string()),
        }
    }
    let keep_running = !queue.pending.is_empty() && queue.held.is_none();
    if !keep_running {
        queue.worker = None;
    }
    write_json(&store.queue_path(run_id), &queue)?;
    Ok(keep_running)
}
