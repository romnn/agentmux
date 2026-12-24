//! The run lock, and [`LockedRun`], the guard every change to a run's shape is made under.
//!
//! Several agentmux processes may address one consultation — an MCP server and a terminal, or a
//! server restarted underneath a `tail` — and every change to a run's shape is a check followed
//! by a write, which another process could act between.
//! So each one runs while a [`LockedRun`] is held, and only [`RunStore::lock`] makes one.
//! Folding a turn (which may settle it), recovering a late reply, publishing the render,
//! committing a turn's settlement, claiming a turn, and noting a fork or asking which forks have
//! yet to read the session are methods of [`LockedRun`].
//! Marking and recording a cancellation, finalizing a turn, a supervisor's admission and the
//! start of its delegate, removing the run, the retention sweep and submitting a steer are
//! methods of [`RunStore`] that hold one across their check and write.
//! Nothing reachable from a [`LockedRun`] takes the lock again, because a second lock on the same
//! file from one process waits on the first for ever.
//!
//! Creating a run and removing what a failed start left happen without it, and so does writing a
//! turn's usage cache, which is written once and never changed.

use std::fs::File;
use std::path::PathBuf;

use super::RunStore;
use super::error::RunError;
use super::id::RunId;

/// A consultation held under its lock.
///
/// Released when dropped.
pub(super) struct LockedRun<'s> {
    /// The store the run belongs to.
    pub(super) store: &'s RunStore,
    /// The run held.
    pub(super) run_id: RunId,
    #[expect(
        dead_code,
        reason = "never read: holding the open file is what holds the advisory lock, and dropping \
                  it releases the lock"
    )]
    lock: File,
}

impl RunStore {
    pub(super) fn lock_path(&self, run_id: &RunId) -> PathBuf {
        self.runs_dir().join(format!("{run_id}.lock"))
    }

    /// Take the consultation's lock, waiting for whoever holds it.
    ///
    /// The lock file sits beside the run directory rather than inside it, so removing the run
    /// removes nothing another process may be holding, and it is never unlinked: two processes
    /// locking two different inodes under one name would each believe they held the lock.
    /// It is an advisory lock the operating system releases when its holder dies, so a crashed
    /// holder leaves nothing to recover from.
    pub(super) fn lock(&self, run_id: &RunId) -> Result<LockedRun<'_>, RunError> {
        let lock = self.open_lock(run_id)?;
        lock.lock().map_err(|source| RunError::Io {
            context: format!("locking {}", self.lock_path(run_id).display()),
            source,
        })?;
        Ok(LockedRun {
            store: self,
            run_id: run_id.clone(),
            lock,
        })
    }

    /// Take the consultation's lock if nobody holds it, or say that somebody does.
    ///
    /// For a wait, which must never sit behind another process's lock: it looks again on its
    /// next poll, keeping one cadence and one deadline, and reading a marker that the holder may
    /// have published meanwhile.
    pub(super) fn try_lock(&self, run_id: &RunId) -> Result<Option<LockedRun<'_>>, RunError> {
        let lock = self.open_lock(run_id)?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(LockedRun {
                store: self,
                run_id: run_id.clone(),
                lock,
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(source)) => Err(RunError::Io {
                context: format!("locking {}", self.lock_path(run_id).display()),
                source,
            }),
        }
    }

    /// Open the consultation's lock file, creating it if needed, without locking it.
    fn open_lock(&self, run_id: &RunId) -> Result<File, RunError> {
        let path = self.lock_path(run_id);
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| RunError::Io {
                context: format!("opening {}", path.display()),
                source,
            })?;
        Ok(lock)
    }
}
