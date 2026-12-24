//! Forking a consultation: another one whose delegate knows everything the first one's does, and
//! that leaves the first as it is.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::attachment::{self, Image};
use crate::delegate::{FromSession, PermissionOptions};

use super::error::RunError;
use super::id::RunId;
use super::label::RunLabel;
use super::records::{ForkedFrom, Meta};
use super::settle::FoldedTurn;
use super::status::RunStatus;
use super::wait::TurnRef;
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
    /// passed, so what `run_id` is asked next is no part of the fork.
    /// Should `run_id` be asked something before that, the fork's supervisor
    /// [ends the turn](RunStore::check_fork).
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
        let meta = self.begin_fork(run_id, question, &images, overrides, label)?;
        tracing::info!(%run_id, fork = %meta.run_id, "forked a consultation");
        if meta.forks_natively(0) {
            self.wait_for_session(&meta).await?;
        }
        self.status(&meta.run_id)
    }

    /// Launch the first turn of a fork of `run_id`, and return the fork's record.
    fn begin_fork(
        &self,
        run_id: &RunId,
        question: String,
        images: &[Image],
        overrides: PermissionOptions,
        label: Option<&RunLabel>,
    ) -> Result<Meta, RunError> {
        let forked = self.meta(run_id)?;
        let run = self.lock(run_id)?;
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

        let (fork_id, _) = self.create_run_dir()?;
        let meta = Meta {
            run_id: fork_id,
            delegate,
            created_at: Utc::now(),
            continues: None,
            forked_from: Some(ForkedFrom {
                turn: TurnRef {
                    run_id: run_id.clone(),
                    turn_index: newest,
                },
                session_totals: forked.spend(turns).session_totals,
            }),
            ..forked
        };
        self.launch_first(&meta, &config, label.as_ref(), images, |dir| {
            let source = self.run_dir(run_id);
            copy(
                &self.transcript_path(run_id),
                &dir.join(layout::FORKED_FROM),
            )?;
            let Some(sessions) = meta.delegate.vendor().sessions_in_run_dir() else {
                return Ok((question, Some(FromSession::Fork(session))));
            };
            // The CLI keeps its sessions in the consultation's own directory, so a copy of them is
            // the fork, and goes on under the same session id.
            copy(&source.join(sessions), &dir.join(sessions))?;
            Ok((question, Some(FromSession::Resume(session))))
        })?;
        Ok(meta)
    }

    /// Wait until the first turn of `meta`'s consultation has announced its session, or ended, for
    /// at most [`FORK_WAIT`].
    async fn wait_for_session(&self, meta: &Meta) -> Result<(), RunError> {
        let deadline = Instant::now() + FORK_WAIT;
        while Instant::now() < deadline {
            let first = self.first_turn(meta)?;
            if first.is_none_or(|first| first.session.is_some() || first.turn.outcome.is_terminal())
            {
                break;
            }
            tokio::time::sleep(Self::MIN_POLL).await;
        }
        Ok(())
    }

    fn first_turn(&self, meta: &Meta) -> Result<Option<FoldedTurn>, RunError> {
        let run = self.lock(&meta.run_id)?;
        let files = self.turn_files(&meta.run_id)?;
        files
            .first()
            .map(|files| run.fold_turn(meta, files))
            .transpose()
    }

    /// Look whether the CLI has made the fork that `forking`'s first turn begins with, which it is
    /// until then, and say why the fork cannot be used, if it cannot.
    ///
    /// The CLI reads the other session at some moment before it announces its own, and nothing
    /// keeps that consultation from taking another turn meanwhile.
    pub(super) fn check_fork(
        &self,
        forking: &mut Option<Meta>,
    ) -> Result<Option<&'static str>, RunError> {
        let Some(meta) = forking else {
            return Ok(None);
        };
        if self
            .first_turn(meta)?
            .is_none_or(|first| first.session.is_none())
        {
            return Ok(None);
        }
        let taken_since = meta.forked_from.as_ref().is_some_and(|from| {
            let index = from.turn.turn_index().saturating_add(1);
            self.turn_dir(from.turn.run_id(), index).root.exists()
        });
        *forking = None;
        Ok(taken_since.then_some(
            "the consultation took another turn while it was being forked, and the fork may hold \
             part of it; fork it again",
        ))
    }
}

impl Meta {
    /// Whether the delegate's CLI makes a fork as turn `index` begins.
    pub(super) fn forks_natively(&self, index: u32) -> bool {
        index == 0
            && self.forked_from.is_some()
            && self.delegate.vendor().sessions_in_run_dir().is_none()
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
    use crate::run::{Meta, Retention, RunStore, StartRequest};
    use crate::testing::{Script, ScriptedLauncher};

    fn session(id: &str) -> String {
        format!("{{\"type\":\"thread.started\",\"thread_id\":\"{id}\"}}\n")
    }

    /// A Codex turn in the thread `id` that completes.
    fn answer(id: &str) -> Script {
        Script::completed(indoc::formatdoc! {r#"
            {{"type":"thread.started","thread_id":"{id}"}}
            {{"type":"item.completed","item":{{"id":"item_0","type":"agent_message","text":"Yes."}}}}
            {{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}
        "#})
    }

    /// A store in `dir` with a finished consultation, and a fork of it whose CLI has yet to
    /// announce a session, followed by the scripts in `later`.
    fn forking(dir: &Path, later: impl IntoIterator<Item = Script>) -> Result<(RunStore, Meta)> {
        let scripts = [answer("t-1"), Script::running("")];
        let launcher =
            ScriptedLauncher::new(scripts.into_iter().chain(later)).saving_sessions_in(dir);
        let home = dir.join("home").to_string_lossy().into_owned();
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), home),
        ]);
        let store = RunStore::open(dir.join("state"), Arc::new(launcher), env).or_fail()?;
        let same = PermissionOptions::default;
        let source = store
            .start(&StartRequest {
                delegate: Delegate::from_parts(Vendor::Codex, "sol", None, None, same())
                    .or_fail()?,
                question: "Is it sound?".to_owned(),
                attachments: Vec::new(),
                cwd: dir.join("project"),
                retention: Retention::Ttl,
                env: BTreeMap::new(),
                billing: None,
                force_codex_exec: false,
                label: None,
            })
            .or_fail()?;
        let fork = store
            .begin_fork(&source.run_id, "And fast?".to_owned(), &[], same(), None)
            .or_fail()?;
        Ok((store, fork))
    }

    /// Have the CLI of `fork`'s first turn announce its session.
    fn announce(store: &RunStore, fork: &Meta) -> Result<()> {
        let events = store.turn_dir(&fork.run_id, 0).events();
        std::fs::write(events, session("t-2")).or_fail()
    }

    /// A fork is good once its CLI has its own session and the consultation it forked has taken no
    /// turn since, whatever that one is asked afterwards.
    #[gtest]
    fn a_fork_is_checked_once_as_it_opens() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let (store, fork) = forking(dir.path(), [answer("t-1")])?;
        let mut forking = Some(fork.clone());

        assert_that!(store.check_fork(&mut forking).or_fail()?, none());
        assert_that!(forking.is_some(), eq(true));
        announce(&store, &fork)?;
        assert_that!(store.check_fork(&mut forking).or_fail()?, none());
        assert_that!(forking.is_none(), eq(true));

        let source = fork.forked_from.as_ref().or_fail()?.turn.run_id();
        store.follow_up(source, "And now?").or_fail()?;
        assert_that!(store.check_fork(&mut forking).or_fail()?, none());
        Ok(())
    }

    /// A consultation that is asked something while its session is still being read may have put
    /// that into the fork, which is then not the one asked for.
    #[gtest]
    fn a_turn_taken_while_forking_spoils_the_fork() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let (store, fork) = forking(dir.path(), [answer("t-1")])?;
        let mut forking = Some(fork.clone());

        let source = fork.forked_from.as_ref().or_fail()?.turn.run_id();
        store.follow_up(source, "And now?").or_fail()?;
        announce(&store, &fork)?;
        assert_that!(
            store.check_fork(&mut forking).or_fail()?,
            some(contains_substring("fork it again"))
        );
        Ok(())
    }
}
