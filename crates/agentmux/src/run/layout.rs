//! Where a consultation and its turns live on disk.

use std::path::{Path, PathBuf};

use crate::delegate::Vendor;
use crate::driver::mailbox::Mailbox;
use crate::launch::Launched;

use super::RunStore;
use super::error::RunError;
use super::id::RunId;
use super::records::{LaunchRecord, Meta, read_json};

/// Where one turn's files live, and what agentmux knows about its child.
///
/// The one place a turn's file names are spelled; the driver of a turn over the app-server reads
/// its files through this too.
#[derive(Debug, Clone)]
pub(crate) struct TurnDir {
    pub(crate) root: PathBuf,
}

impl TurnDir {
    pub(crate) fn question(&self) -> PathBuf {
        self.root.join("question.md")
    }
    /// The images attached to the question, a file each; absent when it has none.
    pub(crate) fn attachments(&self) -> PathBuf {
        self.root.join("attachments")
    }
    /// The question as a CLI that reads it as a record takes it, which only a launch whose vendor
    /// has a [`Vendor::question_encoder`] writes.
    pub(super) fn encoded_question(&self) -> PathBuf {
        self.root.join("question.jsonl")
    }
    /// What a `vendor` delegate reads as its stdin, unless its supervisor holds a pipe in its
    /// place: the encoded question for a vendor with a [`Vendor::question_encoder`], and the
    /// question itself for the others.
    pub(super) fn stdin(&self, vendor: Vendor) -> PathBuf {
        match vendor.question_encoder() {
            Some(_) => self.encoded_question(),
            None => self.question(),
        }
    }
    pub(super) fn events(&self) -> PathBuf {
        self.root.join("events.jsonl")
    }
    /// The questions recovered from agy's transcript at settlement.
    pub(super) fn agy_questions(&self) -> PathBuf {
        self.root.join("agy-questions.json")
    }
    pub(super) fn stderr(&self) -> PathBuf {
        self.root.join("stderr.log")
    }
    pub(crate) fn last_message(&self) -> PathBuf {
        self.root.join("last-message.md")
    }
    /// The reply recovered from the CLI's own output file, kept once it has been rendered.
    pub(super) fn recovered(&self) -> PathBuf {
        self.root.join("recovered.md")
    }
    /// What the turn left running when it ended, kept by the driver of a turn over the
    /// app-server before it exits, and only when it found anything.
    pub(crate) fn left_running(&self) -> PathBuf {
        self.root.join("left-running.json")
    }
    pub(crate) fn launch(&self) -> PathBuf {
        self.root.join("launch.json")
    }
    /// The child the turn's launch record names, or `None` while the turn has no record.
    ///
    /// # Errors
    ///
    /// Returns an error when the record is there but cannot be read or parsed.
    pub(crate) fn read_launch_identity(&self) -> Result<Option<Launched>, RunError> {
        Ok(read_json::<LaunchRecord>(&self.launch())?.map(|record| record.launched))
    }
    pub(super) fn invocation(&self) -> PathBuf {
        self.root.join("invocation.json")
    }
    /// Where the usage window recovered from a vendor's own session record is kept.
    ///
    /// Cached because finding it means searching the vendor's session tree, and a fold runs on
    /// every `status` and every page of a `tail`.
    pub(super) fn usage_window(&self) -> PathBuf {
        self.root.join("usage-window.json")
    }
    pub(super) fn exit(&self) -> PathBuf {
        self.root.join("exit.json")
    }
    /// Where the accounts' figures probed after this turn's rate-limited failure are kept.
    pub(super) fn quota(&self) -> PathBuf {
        self.root.join("quota.json")
    }
    /// Present from the moment a cancellation was asked for.
    ///
    /// Whoever then observes the child gone — this caller, or a concurrent `status` — records
    /// the departure as a cancellation rather than as a death, so the two cannot disagree.
    /// A turn driven over the app-server also watches for it, and interrupts its turn when it
    /// appears.
    pub(crate) fn cancelling(&self) -> PathBuf {
        self.root.join("cancelling")
    }
    /// The plan a turn driven over the app-server runs under.
    pub(crate) fn app_server_plan_path(&self) -> PathBuf {
        self.root.join("app-server.json")
    }
    /// The plan an Antigravity ACP turn's driver runs under.
    pub(crate) fn agy_plan_path(&self) -> PathBuf {
        self.root.join("agy-acp.json")
    }
    /// The plan a pi turn's driver runs under.
    pub(crate) fn pi_plan_path(&self) -> PathBuf {
        self.root.join("pi-rpc.json")
    }
    /// The plan an opencode turn's driver runs under.
    pub(crate) fn opencode_plan_path(&self) -> PathBuf {
        self.root.join("opencode-serve.json")
    }

    /// The plan an ACP turn's driver runs under.
    pub(crate) fn acp_plan_path(&self) -> PathBuf {
        self.root.join("acp.json")
    }
    /// The plan the turn's supervisor runs under.
    pub(super) fn supervisor_plan_path(&self) -> PathBuf {
        self.root.join("supervisor-plan.json")
    }
    /// The supervisor's identity and how far it got, written by whoever launched it.
    pub(super) fn supervisor(&self) -> PathBuf {
        self.root.join("supervisor.json")
    }
    /// The file the turn's supervisor holds locked for as long as it lives, and never writes.
    pub(super) fn supervisor_lock(&self) -> PathBuf {
        self.root.join("supervisor.lock")
    }
    /// Whether a supervisor holds [`TurnDir::supervisor_lock`] now.
    pub(super) fn supervisor_lock_is_held(&self) -> bool {
        // Asked for a shared lock on a file opened to read, so a reader that may not write the
        // store can look too.
        std::fs::File::open(self.supervisor_lock()).is_ok_and(|lock| {
            matches!(
                lock.try_lock_shared(),
                Err(std::fs::TryLockError::WouldBlock)
            )
        })
    }
    /// Everything the supervisor itself prints, which is never part of the capture.
    pub(super) fn supervisor_log(&self) -> PathBuf {
        self.root.join("supervisor.log")
    }
    /// Whether agentmux resumes the consultation automatically after this turn, decided as the
    /// turn's settlement is committed, and written before it.
    pub(super) fn auto_resume(&self) -> PathBuf {
        self.root.join("auto-resume.json")
    }
    /// Present once a `cancel` stopped the automatic resume of this turn.
    pub(super) fn auto_resume_cancelled(&self) -> PathBuf {
        self.root.join("auto-resume-cancelled")
    }
    /// The commitment that the turn's transcript is published and final, written last.
    pub(super) fn settled(&self) -> PathBuf {
        self.root.join("settled.json")
    }
    /// Whether the directory holds a record that makes it a turn rather than a claim, judged by
    /// which records exist rather than by what they say: every record is written whole.
    pub(super) fn holds_a_record(&self) -> bool {
        [self.launch(), self.exit(), self.supervisor()]
            .iter()
            .any(|record| record.exists())
    }

    pub(super) fn queued_follow_up(&self) -> PathBuf {
        self.root.join("queued-follow-up.json")
    }
    /// Where steered messages wait for the driver of a driven Codex, pi or opencode turn, or for the
    /// supervisor of a Claude turn that reads its input from it.
    pub(crate) fn steer_dir(&self) -> PathBuf {
        self.root.join("steer")
    }
    pub(super) fn mailbox(&self) -> Mailbox {
        Mailbox::new(self.steer_dir())
    }
}

/// A fork's copy of the transcript it forked, beside its own.
pub(super) const FORKED_FROM: &str = "forked-from.md";

impl RunStore {
    pub(super) fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    pub(super) fn run_dir(&self, run_id: &RunId) -> PathBuf {
        self.runs_dir().join(run_id.as_str())
    }

    /// The directory of the turn with zero-based `index`, named by its one-based number, as the
    /// transcript's headings and every front end count turns.
    pub(super) fn turn_dir(&self, run_id: &RunId, index: u32) -> TurnDir {
        TurnDir {
            root: self
                .run_dir(run_id)
                .join("turns")
                .join(format!("{:04}", index.saturating_add(1))),
        }
    }

    pub(super) fn transcript_path(&self, run_id: &RunId) -> PathBuf {
        self.run_dir(run_id).join("transcript.md")
    }

    /// The directory of a consultation that continues another that holds only its copy of the
    /// other's transcript, so a grant of it grants nothing else.
    pub(super) fn continuation_dir(&self, run_id: &RunId) -> PathBuf {
        self.run_dir(run_id).join("continuation")
    }

    /// The directories a turn of `meta`'s consultation reads besides its working directory: for
    /// one that continues another, its own copy of the other's transcript, by the path the brief
    /// named it by.
    pub(super) fn read_dirs(&self, meta: &Meta) -> Vec<PathBuf> {
        if meta.continues.is_none() {
            return Vec::new();
        }
        let dir = self.continuation_dir(&meta.run_id);
        vec![resolved(&dir).unwrap_or(dir)]
    }

    pub(super) fn continued_by_path(&self, run_id: &RunId) -> PathBuf {
        self.run_dir(run_id).join("continued-by.json")
    }

    /// Where a consultation keeps a note of each fork whose CLI has yet to read its session, named
    /// by the fork's id.
    pub(super) fn forking_dir(&self, run_id: &RunId) -> PathBuf {
        self.run_dir(run_id).join("forking")
    }

    /// Every turn directory of a run, in order, ending at the first index that has none.
    pub(super) fn turn_dirs(&self, run_id: &RunId) -> impl Iterator<Item = (u32, TurnDir)> {
        (0..u32::MAX)
            .map(move |index| (index, self.turn_dir(run_id, index)))
            .take_while(|(_, dir)| dir.root.is_dir())
    }
}

/// Claim a directory, failing if it — or the directory it belongs in — already exists or does
/// not.
///
/// Never creates the parent: a turn directory whose run has been removed must not come back as
/// an orphan holding a running child.
pub(super) fn reserve_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)?;
    restrict(path);
    Ok(())
}

/// The path of the directory `dir` by which a delegate's CLI checks what it may read: links and
/// `..` resolved, and on Windows without the `\\?\` prefix resolving adds, which a CLI would not
/// match the ordinary spelling of a path against.
pub(super) fn resolved(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(dir).map(super::spawn::plain)
}

pub(super) fn create_private_dir(path: &Path) -> Result<(), RunError> {
    std::fs::create_dir_all(path).map_err(RunError::io(format!("creating {}", path.display())))?;
    restrict(path);
    Ok(())
}

/// Keep a run directory readable only by its owner.
///
/// Transcripts contain whatever the caller asked about, which is often a private codebase.
pub(super) fn restrict(path: &Path) {
    cfg_select! {
        unix => {
            use std::os::unix::fs::PermissionsExt as _;
            // A filesystem without Unix permissions refuses this, and refusing the store on it
            // would refuse every consultation, so the failure is said rather than returned.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .inspect_err(|err| {
                    tracing::warn!(
                        ?err,
                        path = %path.display(),
                        "cannot make a run directory private"
                    );
                })
                .ok();
        }
        _ => {
            let _ = path;
        }
    }
}
