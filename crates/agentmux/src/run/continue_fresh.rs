//! Continuing a consultation in a new one, for a consultation whose own session cannot go on or
//! that another delegate is to take up.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;

use crate::delegate::{Delegate, PermissionOptions};
use crate::transcript::{FailureKind, Outcome};

use super::RunStore;
use super::auto_resume::AutoResume;
use super::error::RunError;
use super::id::RunId;
use super::records::{ContinuedBy, write_json};
use super::spawn::{Admission, StartRequest};
use super::status::RunStatus;

/// How many turns in a row must have been refused by a content filter before every reader
/// suggests [`RunStore::continue_fresh`] instead of a rephrased follow-up.
///
/// A heuristic: one refusal is usually the prompt's wording, which a rephrased follow-up gets
/// round, and a second in a row suggests the session's own context is what the filter refuses.
pub const CONTENT_FLAGGED_STREAK: u32 = 2;

/// Who runs the consultation that continues another.
#[derive(Debug, Clone)]
pub enum Successor {
    /// The delegate of the old consultation's newest turn, with its account, effort, isolation
    /// and permissions, and these changes applied as [`RunStore::follow_up_with`] applies them.
    ///
    /// The environment the caller asked for and the pricing carry over too.
    Same(PermissionOptions),
    /// Another delegate, or the same vendor's under another model or account.
    ///
    /// It is launched as [`RunStore::start`] launches one: the machine file's defaults fill in
    /// what it leaves out, and nothing about how the old consultation ran is taken over.
    Named(Delegate),
}

impl RunStore {
    /// Continue a consultation in a new one, run by `successor`, whose first question points the
    /// delegate at the old transcript and adds `question`.
    ///
    /// The working directory, retention and label carry over, and the delegate is held to the
    /// machine file's current limits.
    /// For a consultation whose session cannot go on, such as one whose context a content
    /// filter refuses turn after turn, and for handing one to another delegate.
    /// The new consultation records which one it continues, and the old one which consultation
    /// continued it, so each `status` names the other.
    /// The model of [`Successor::Same`] is the one the old consultation asked for, so this
    /// machine's model rules apply to it as to any new consultation.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation, [`RunError::Delegate`]
    /// with [`DelegateError::NotForVendor`](crate::delegate::DelegateError::NotForVendor) for an
    /// override of another vendor,
    /// [`RunError::StillRunning`] while its newest turn has not settled, its delegate has not
    /// exited, or agentmux has
    /// scheduled an automatic resume of it, and whatever [`RunStore::start`] refuses the new
    /// consultation for.
    pub fn continue_fresh(
        &self,
        run_id: &RunId,
        question: Option<&str>,
        successor: Successor,
    ) -> Result<RunStatus, RunError> {
        let meta = self.meta(run_id)?;
        // Held until the successor is linked, so nothing can remove the consultation, or begin a
        // turn of it, between the reading the brief describes and the link that names the
        // successor.
        let run = self.lock(run_id)?;
        let state = run.fold_and_publish(&meta)?.state;
        // Gone as well as settled: a delegate that survived a cancellation is settled, and is
        // still a writer in the working tree the successor would share.
        let Some(newest) = state
            .newest
            .filter(|newest| newest.settled && newest.delegate_gone)
        else {
            return Err(RunError::StillRunning {
                run_id: run_id.clone(),
            });
        };
        // A resume agentmux has scheduled would run the old session beside the new one.
        if let Some(AutoResume::Scheduled { .. }) =
            self.auto_resume_at_index(run_id, newest.index)?
        {
            return Err(RunError::StillRunning {
                run_id: run_id.clone(),
            });
        }
        // The transcript as it stands now, read under the lock, which the successor keeps a copy of.
        let published = self.transcript_path(run_id);
        let continuation = Continuation {
            from: run_id.clone(),
            transcript: std::fs::read(&published)
                .map_err(RunError::io(format!("reading {}", published.display())))?,
            outcome: state.transcript.outcome(),
            task: question.map(ToOwned::to_owned),
            by_named_delegate: matches!(successor, Successor::Named(_)),
        };
        let mut request = StartRequest {
            delegate: self.current_delegate(&meta, Some(newest.index))?,
            // The brief, which names the successor's copy, is written once its directory exists.
            question: String::new(),
            cwd: meta.cwd.clone(),
            retention: meta.retention,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: self.label_of_turn(run_id, newest.index)?,
        };
        match successor {
            Successor::Named(delegate) => request.delegate = delegate,
            Successor::Same(overrides) => {
                let isolation = request.delegate.recorded_isolation();
                request.delegate.isolation = Some(isolation);
                request.delegate = request.delegate.with_options(overrides)?;
                if let Some(asked_for) = &meta.rewritten_from {
                    request.delegate.model.clone_from(asked_for);
                }
                request.env.clone_from(&meta.env);
                request.billing = meta.billing;
                request.force_codex_exec = meta.force_codex_exec;
            }
        }
        let status = self.begin(&request, Admission::Continuing(&continuation))?;
        tracing::info!(%run_id, continued_by = %status.run_id, "continued a consultation afresh");
        write_json(
            &self.continued_by_path(run_id),
            &ContinuedBy {
                run_id: status.run_id.clone(),
                at: Utc::now(),
            },
        )?;
        Ok(status)
    }
}

/// What a consultation that continues another starts from: the one it continues, that one's
/// transcript as it stood, and what the brief says besides.
#[derive(Debug)]
pub(super) struct Continuation {
    /// The consultation it continues.
    pub(super) from: RunId,
    /// That consultation's published transcript, as it stood when it was continued.
    transcript: Vec<u8>,
    /// How that consultation's newest turn ended.
    outcome: Outcome,
    /// What to do now, when the caller said.
    task: Option<String>,
    /// Whether the caller named the delegate, which then takes the machine file's defaults as a
    /// started one does, rather than running as the old consultation did.
    pub(super) by_named_delegate: bool,
}

impl Continuation {
    /// Write the transcript into `dir`, the successor's own directory for it, which holds nothing
    /// else, and return the brief that names the copy.
    ///
    /// The copy is the successor's, so neither a later turn nor a later continuation of the old
    /// consultation changes what it reads, and pruning that consultation does not take it away.
    /// The brief names it by its resolved path, as a delegate's CLI resolves the paths it checks.
    pub(super) fn brief_in(&self, dir: &Path, cwd: &Path) -> Result<String, RunError> {
        super::layout::create_private_dir(dir)?;
        let dir = super::layout::resolved(dir)
            .map_err(RunError::io(format!("resolving {}", dir.display())))?;
        let transcript = dir.join("transcript.md");
        crate::atomic_file::write_whole(&transcript, &self.transcript)
            .map_err(RunError::io(format!("writing {}", transcript.display())))?;
        Ok(brief(
            &self.from,
            &transcript,
            cwd,
            &self.outcome,
            self.task.as_deref(),
        ))
    }
}

/// The first question of a consultation that continues `run_id`: where its transcript is, that
/// the working directory may hold its uncommitted work, and what to do now.
fn brief(
    run_id: &RunId,
    transcript: &Path,
    cwd: &Path,
    outcome: &Outcome,
    question: Option<&str>,
) -> String {
    let why = match outcome {
        Outcome::Failed {
            kind: FailureKind::ContentFlagged,
            ..
        } => "a content filter kept refusing its turns".to_owned(),
        Outcome::Failed { kind, .. } => format!("its last turn failed ({})", kind.label()),
        Outcome::Cancelled => "its last turn was cancelled".to_owned(),
        Outcome::Running | Outcome::Completed { .. } => {
            "its session was not to be continued".to_owned()
        }
    };
    let task = question
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || {
                "Carry on with the work that consultation was doing, from where it stopped."
                    .to_owned()
            },
            ToOwned::to_owned,
        );
    indoc::formatdoc! {"
        This continues agentmux consultation {run_id}, which could not go on in its own session: \
        {why}.

        Its transcript, with every question it was asked and everything found and decided, is at \
        {transcript}. Nothing of it is in this conversation: start with its last turns, and read \
        earlier ones as you need them.

        The working directory, {cwd}, may hold uncommitted work from that consultation. Look at it \
        first, with `git status` and `git diff` in a git checkout if you can run commands, and \
        build on that work rather than starting over.

        ## What to do now

        {task}
        ",
        transcript = transcript.display(),
        cwd = cwd.display(),
    }
}
