//! Forking a consultation: another one whose delegate knows everything the first one's does, and
//! that leaves the first as it is.
//!
//! Claude, Codex and agy fork a session themselves.
//! Such a CLI reads the session from its vendor's store at some moment after it was launched, and
//! announces the session of its own after that.
//! A turn the forked consultation took meanwhile would change the session under it, and the fork
//! would begin with part of a turn its record places it before.
//!
//! So the forked consultation is told of each fork before its CLI is launched, by a note in
//! `forking/`, and the supervisor of its next turn admits no delegate while a fork
//! [has yet to read](LockedRun::fork_reading).
//! Whether one has is read from the fork's own first turn, which survives every process that took
//! part: the caller that made the fork waits for nothing, and its supervisor does nothing a
//! turn's supervisor does not do.
//! A store opened without a supervisor starts every delegate at once, so nothing there waits.

use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::attachment;
use crate::delegate::{FromSession, PermissionOptions};

use super::error::RunError;
use super::id::RunId;
use super::label::RunLabel;
use super::lock::LockedRun;
use super::records::{ForkOrigin, ForkedFrom, Meta, read_if_present};
use super::settle::Finality;
use super::status::RunStatus;
use super::wait::TurnRef;
use super::{RunStore, layout};

impl RunStore {
    /// Ask `question`, with the images at `attachments`, in a new consultation whose delegate
    /// begins with everything `run_id`'s has seen and said, and leave `run_id` as it is.
    ///
    /// Its first turn runs as [`RunStore::follow_up_with`] would run the next one of `run_id`, and
    /// everything recorded when `run_id` started is kept.
    /// It records only its own turns and what they spent, and keeps a copy of the transcript it
    /// forked.
    ///
    /// Returns as soon as that turn is launched.
    /// What `run_id` is asked next is no part of the fork, however soon it is asked: the delegate
    /// of that turn starts once the fork has read the session.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`RunStore::follow_up_with`], and [`RunError::Delegate`] with
    /// [`DelegateError::NoFork`](crate::delegate::DelegateError::NoFork) for a turn whose CLI
    /// cannot fork a session the way it is launched.
    pub fn fork(
        &self,
        run_id: &RunId,
        question: &str,
        attachments: &[PathBuf],
        overrides: PermissionOptions,
        label: Option<&RunLabel>,
    ) -> Result<RunStatus, RunError> {
        let images = attachment::read(attachments)?;
        let question = attachment::named(question, &images);
        // Asked before the lock, which would otherwise leave a lock file for a run that is not
        // there.
        self.meta(run_id)?;
        let fork_id = {
            // Held until the fork's first turn is launched, as a follow-up holds it: the turn
            // forked after, the copy of its transcript and the note of the fork are all of one
            // moment, and `run_id` takes no turn before the note is there.
            let run = self.lock(run_id)?;
            let forked = self.meta(run_id)?;
            let state = run.fold_and_publish(&forked)?.state;
            let session = Self::resumable_session(&forked, &state)?;
            let turns = &state.transcript.turns;
            let newest = turns.last().map_or(0, |turn| turn.index);
            let delegate = self.current_delegate(&forked, Some(newest))?;
            let (delegate, config) = self.prepare_follow_up(&forked, delegate, overrides)?;
            let label = match label {
                Some(label) => Some(label.clone()),
                None => self.label_of_turn(run_id, newest)?,
            };

            let fork_id = self.create_run_dir()?;
            let meta = Meta {
                run_id: fork_id.clone(),
                delegate,
                created_at: Utc::now(),
                continues: None,
                forked_from: Some(ForkedFrom {
                    origin: ForkOrigin::Turn(TurnRef {
                        run_id: run_id.clone(),
                        turn_index: newest,
                    }),
                    session_totals: forked.spend(turns).session_totals,
                }),
                ..forked
            };
            self.launch_first(&meta, &config, label.as_ref(), &images, |dir| {
                let source = self.run_dir(run_id);
                copy(
                    &self.transcript_path(run_id),
                    &dir.join(layout::FORKED_FROM),
                )?;
                let Some(sessions) = meta.delegate.vendor().sessions_in_run_dir() else {
                    run.note_fork(&fork_id)?;
                    return Ok((question, Some(FromSession::Fork(session))));
                };
                // The CLI keeps its sessions in the consultation's own directory, so a copy of
                // them is the fork, and goes on under the same session id.
                copy(&source.join(sessions), &dir.join(sessions))?;
                Ok((question, Some(FromSession::Resume(session))))
            })?;
            fork_id
        };
        tracing::info!(%run_id, fork = %fork_id, "forked a consultation");
        self.status(&fork_id)
    }

    /// Whether the CLI of the fork `fork` may still read the session it forks, asked with the
    /// forked consultation's lock held.
    ///
    /// It has read once its first turn announced a session of its own, and never will once it has
    /// gone, or when no turn of the fork was launched.
    /// A CLI whose start was never recorded may still read, but whether it has cannot be known, so
    /// it is not waited for.
    fn is_reading(&self, fork: &RunId) -> Result<bool, RunError> {
        // Asked before the lock, which would otherwise leave a lock file for a run that is gone.
        let meta = match self.meta(fork) {
            Ok(meta) => meta,
            Err(RunError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(err),
        };
        // Whoever holds the fork's lock is not waited for under another consultation's: the
        // supervisor looks again.
        let Some(run) = self.try_lock(fork)? else {
            return Ok(true);
        };
        let first = self.read_turn_files(fork, 0, self.turn_dir(fork, 0))?;
        if !first.is_recorded() {
            return Ok(false);
        }
        let first = run.fold_turn(&meta, &first)?;
        Ok(first.session.is_none()
            && !first.delegate_gone
            && first.finality != Finality::UncertainStart)
    }
}

impl LockedRun<'_> {
    /// Note that the CLI of `fork` is about to read this consultation's session.
    ///
    /// The lock is held from before this until the fork's first turn is recorded, so a note read
    /// under it is of a fork that was launched, or never will be.
    fn note_fork(&self, fork: &RunId) -> Result<(), RunError> {
        let dir = self.store.forking_dir(&self.run_id);
        layout::create_private_dir(&dir)?;
        let note = dir.join(fork.as_str());
        std::fs::write(&note, "").map_err(RunError::io(format!("writing {}", note.display())))
    }

    /// A fork of this consultation whose CLI has yet to read its session, which a turn of the
    /// consultation would change.
    ///
    /// The note of a fork that has read, which nothing takes back, is dropped, and so is one
    /// whose fork is not there, as after a launch that failed, or has a damaged record, which only
    /// a crash of the machine leaves and no CLI outlives.
    ///
    /// # Errors
    ///
    /// Returns what reading a fork's first turn fails with.
    pub(super) fn fork_reading(&self) -> Result<Option<RunId>, RunError> {
        let dir = self.store.forking_dir(&self.run_id);
        let Some(notes) = read_if_present(&dir, std::fs::read_dir)? else {
            return Ok(None);
        };
        for note in notes {
            let note = note
                .map_err(RunError::io(format!("listing {}", dir.display())))?
                .path();
            let fork = note
                .file_name()
                .and_then(|name| RunId::parse(name.to_str()?).ok());
            if let Some(fork) = fork {
                let reading = match self.store.is_reading(&fork) {
                    Err(
                        RunError::Corrupt { .. }
                        | RunError::CorruptRecord { .. }
                        | RunError::InvalidSettlement { .. },
                    ) => false,
                    asked => asked?,
                };
                if reading {
                    return Ok(Some(fork));
                }
            }
            read_if_present(&note, std::fs::remove_file)?;
        }
        Ok(None)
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    use googletest::prelude::*;

    use crate::delegate::{Delegate, PermissionOptions, Vendor};
    use crate::run::{Retention, RunId, RunStore, StartRequest};
    use crate::testing::{Script, ScriptedLauncher};

    /// A Codex turn that completes.
    const ANSWER: &str = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"t-1"}
        {"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Yes."}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};

    /// A finished consultation, and what it takes to fork it.
    struct Forked {
        store: RunStore,
        launcher: Arc<ScriptedLauncher>,
        source: RunId,
    }

    impl Forked {
        /// A store in `dir` with a finished consultation, whose forks' CLIs are still running
        /// and have yet to announce a session.
        fn new(dir: &Path) -> Result<Self> {
            let launcher = Arc::new(
                ScriptedLauncher::new([
                    Script::completed(ANSWER),
                    Script::running(""),
                    Script::running(""),
                ])
                .saving_sessions_in(dir),
            );
            let home = dir.join("home").to_string_lossy().into_owned();
            let env = BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin".to_owned()),
                ("HOME".to_owned(), home),
            ]);
            let store = RunStore::open(dir.join("state"), Arc::clone(&launcher) as Arc<_>, env)
                .or_fail()?;
            let delegate = Delegate::from_parts(
                Vendor::Codex,
                "sol",
                None,
                None,
                PermissionOptions::default(),
            )
            .or_fail()?;
            let source = store
                .start(&StartRequest {
                    delegate,
                    question: "Is it sound?".to_owned(),
                    attachments: Vec::new(),
                    mcp_servers: Vec::new(),
                    cwd: dir.join("project"),
                    retention: Retention::Ttl,
                    env: BTreeMap::new(),
                    billing: None,
                    force_codex_exec: false,
                    label: None,
                })
                .or_fail()?
                .run_id;
            Ok(Self {
                store,
                launcher,
                source,
            })
        }

        fn fork(&self) -> Result<RunId> {
            let same = PermissionOptions::default();
            let fork = self.store.fork(&self.source, "And fast?", &[], same, None);
            Ok(fork.or_fail()?.run_id)
        }

        /// Have the CLI of `fork`'s first turn announce its session.
        fn announce(&self, fork: &RunId) -> Result<()> {
            let session = indoc::indoc! {r#"
                {"type":"thread.started","thread_id":"t-2"}
            "#};
            std::fs::write(self.store.turn_dir(fork, 0).events(), session).or_fail()
        }

        /// A fork whose CLI has yet to read the consultation's session.
        fn reading(&self) -> Result<Option<RunId>> {
            self.store
                .lock(&self.source)
                .or_fail()?
                .fork_reading()
                .or_fail()
        }
    }

    /// A fork reads from its launch until its CLI has a session of its own, which it announces only
    /// after it read the consultation's, and one that has read does not answer for another.
    #[gtest]
    fn a_fork_reads_until_its_cli_announces_a_session() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let forked = Forked::new(dir.path())?;
        assert_that!(forked.reading()?, none());

        let first = forked.fork()?;
        assert_that!(forked.reading()?, some(eq(&first)));
        let second = forked.fork()?;
        forked.announce(&first)?;
        assert_that!(forked.reading()?, some(eq(&second)));
        forked.announce(&second)?;
        assert_that!(forked.reading()?, none());
        Ok(())
    }

    /// A CLI that left without announcing a session will read nothing any more.
    #[gtest]
    fn a_fork_whose_cli_has_gone_reads_no_more() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let forked = Forked::new(dir.path())?;
        forked.fork()?;

        // The second launch, after the consultation's own first turn.
        forked
            .launcher
            .mark_process_gone(forked.launcher.launch_handle(1));
        assert_that!(forked.reading()?, none());
        Ok(())
    }

    /// A fork with a damaged record, as a crash of the machine leaves it, holds up nothing.
    #[gtest]
    fn a_fork_with_a_damaged_record_reads_nothing() -> Result<()> {
        for damage_meta in [false, true] {
            let dir = tempfile::tempdir().or_fail()?;
            let forked = Forked::new(dir.path())?;
            let fork = forked.fork()?;
            let record = if damage_meta {
                forked.store.run_dir(&fork).join("meta.json")
            } else {
                forked.store.turn_dir(&fork, 0).launch()
            };
            std::fs::write(record, "").or_fail()?;
            assert_that!(forked.reading()?, none(), "meta.json: {damage_meta}");
        }
        Ok(())
    }

    /// A fork's turn can end before its CLI has gone, which can read the session until then.
    #[gtest]
    fn a_fork_that_failed_reads_until_its_cli_has_gone() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let forked = Forked::new(dir.path())?;
        let fork = forked.fork()?;
        let failed = indoc::indoc! {r#"
            {"type":"turn.failed","error":{"message":"the fork timed out"}}
        "#};
        std::fs::write(forked.store.turn_dir(&fork, 0).events(), failed).or_fail()?;

        assert_that!(forked.reading()?, some(eq(&fork)));
        forked
            .launcher
            .mark_process_gone(forked.launcher.launch_handle(1));
        assert_that!(forked.reading()?, none());
        Ok(())
    }

    /// A note outlives a fork whose launch failed after it was written, and stands for no reader.
    #[gtest]
    fn a_fork_that_was_never_launched_reads_nothing() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let forked = Forked::new(dir.path())?;
        let run = forked.store.lock(&forked.source).or_fail()?;
        run.note_fork(&RunId::generate()).or_fail()?;

        assert_that!(run.fork_reading().or_fail()?, none());
        Ok(())
    }
}
