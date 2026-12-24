//! Forking a consultation: another one whose delegate knows everything the first one's does, and
//! that leaves the first as it is.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::attachment;
use crate::delegate::{FromSession, PermissionOptions};

use super::error::RunError;
use super::id::RunId;
use super::label::RunLabel;
use super::records::{ForkedFrom, Meta};
use super::status::RunStatus;
use super::{RunStore, layout};

/// How long a fork's CLI is given to say that it has a session of its own.
const FORK_WAIT: Duration = Duration::from_secs(60);

impl RunStore {
    /// Ask `question`, with the images at `attachments`, in a new consultation whose delegate
    /// begins with everything `run_id`'s has seen and said, and leave `run_id` as it is.
    ///
    /// Its first turn runs as [`RunStore::follow_up_with`] would run the next one of `run_id`, and
    /// everything recorded when `run_id` started is kept.
    /// It records only its own turns and what they spent, and keeps a copy of the transcript it
    /// forked.
    ///
    /// Returns once the delegate has a session of its own, its turn has ended, or a minute has
    /// passed.
    /// `run_id` takes no other turn until then, so what it is asked next is no part of the fork.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`RunStore::follow_up_with`], and [`RunError::Delegate`] with
    /// [`DelegateError::NoFork`](crate::delegate::DelegateError::NoFork) for a turn whose CLI
    /// cannot fork a session the way it is launched.
    pub async fn fork(
        &self,
        run_id: &RunId,
        question: &str,
        attachments: &[PathBuf],
        overrides: PermissionOptions,
        label: Option<&RunLabel>,
    ) -> Result<RunStatus, RunError> {
        let images = attachment::read(attachments)?;
        let question = attachment::named(question, &images);
        let forked = self.meta(run_id)?;
        let run = self.lock(run_id)?;
        let state = run.fold_and_publish(&forked)?.state;
        let session = Self::resumable_session(run_id, &state)?;
        let turns = &state.transcript.turns;
        let newest = turns.last().map_or(0, |turn| turn.index);
        let delegate = self.current_delegate(&forked, Some(newest))?;
        let (delegate, config) = self.prepare_follow_up(&forked, delegate, overrides)?;
        let label = match label {
            Some(label) => Some(label.clone()),
            None => self.label_of_turn(run_id, newest)?,
        };
        let copied = forked.delegate.vendor().sessions_in_run_dir();

        let (fork_id, _) = self.create_run_dir()?;
        let meta = Meta {
            run_id: fork_id.clone(),
            delegate,
            created_at: Utc::now(),
            continues: None,
            forked_from: Some(ForkedFrom {
                run_id: run_id.clone(),
                turn: newest.saturating_add(1),
                session_totals: forked.spend(turns).session_totals,
            }),
            ..forked
        };
        self.launch_first(&meta, &config, label.as_ref(), &images, |dir| {
            copy(
                &self.transcript_path(run_id),
                &dir.join(layout::FORKED_FROM),
            )?;
            let Some(sessions) = copied else {
                return Ok((question, Some(FromSession::Fork(session))));
            };
            // The CLI keeps its sessions in the consultation's own directory, so a copy of them is
            // the fork, and goes on under the same session id.
            copy(&self.run_dir(run_id).join(sessions), &dir.join(sessions))?;
            Ok((question, Some(FromSession::Resume(session))))
        })?;
        tracing::info!(%run_id, fork = %fork_id, "forked a consultation");
        if copied.is_none() {
            self.wait_for_session(&meta).await?;
        }
        self.status(&fork_id)
    }

    /// Wait until the first turn of `meta`'s consultation has announced its session, or ended, for
    /// at most [`FORK_WAIT`].
    async fn wait_for_session(&self, meta: &Meta) -> Result<(), RunError> {
        let deadline = Instant::now() + FORK_WAIT;
        while Instant::now() < deadline {
            let state = self.lock(&meta.run_id)?.fold_and_publish(meta)?.state;
            if state.session.is_some() || state.transcript.outcome().is_terminal() {
                break;
            }
            tokio::time::sleep(Self::MIN_POLL).await;
        }
        Ok(())
    }
}

/// Copy the file or directory `from` to `to`, and leave out what is neither.
fn copy(from: &Path, to: &Path) -> Result<(), RunError> {
    copy_tree(from, to).map_err(RunError::io(format!("copying {}", from.display())))
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let kind = std::fs::symlink_metadata(from)?.file_type();
    if kind.is_file() {
        std::fs::copy(from, to)?;
    } else if kind.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let name = entry?.file_name();
            copy_tree(&from.join(&name), &to.join(&name))?;
        }
    }
    Ok(())
}
