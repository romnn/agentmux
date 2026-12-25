//! Deciding what happened to a delegate that has stopped speaking.
//!
//! Changes when process semantics or a vendor's exit behaviour changes.
//!
//! [`super`] owns where a consultation lives on disk; this module owns what its capture files
//! mean once the child is gone.
//! Those have different reasons to change, which is why they are different files: a new directory
//! layout does not touch this code, and a CLI that starts reporting failure differently does not
//! touch the store.
//!
//! Terminal state is decided in one order, and the order is the point:
//!
//! 1. a terminal event in the stream, which is authoritative because it survives everything else;
//! 2. `exit.json`, when the child was reaped, observed gone, cancelled, or never started;
//! 3. process liveness, as a last resort — and only for a turn nothing has settled yet, so a
//!    settled turn is never observed again and a recycled pid cannot be mistaken for it.
//!
//! A turn's departure is left to its supervisor while the supervisor lives, because only the
//! supervisor holds the handle that knows the exit status; a supervisor gone settles nothing, and
//! the next observer records the departure in its place.
//!
//! # Why a settled turn's fold input is frozen
//!
//! The rendered transcript is paged by byte offset, so once a turn's footer has been handed out
//! nothing may land above it.
//! A turn becomes terminal in exactly three ways, and each freezes what will be folded: a
//! terminal event ends the fold at that line; a child observed gone is recorded together with
//! how much capture existed and what its stderr said, and the fold reads neither past that
//! length nor from the live stderr again; and a cancellation records the capture length once
//! the child was asked and then made to stop, so nothing that could be written afterwards is read.
//! A cancellation record freezes the capture without proving the child left, which is why
//! removing a run still asks about a cancelled turn's child.
//! Whatever record settles a turn, the turn is rendered from exactly the capture length that
//! record froze, whichever caller wrote it.
//!
//! # Committing a settlement
//!
//! A terminal outcome is what the stream or a record says; a settled turn is one whose final
//! transcript is published and committed by `settled.json`.
//! [`RunStore::finalize_turn`] is the one step that commits, and every fold that publishes takes
//! it for each turn that is ready: the outcome is terminal, and either a record settled it or the
//! delegate has gone, so nothing it renders — a recovered reply above all — can still arrive.
//! The marker is written after the transcript, never rewritten, and from then on it is the
//! turn's frozen input: the capture and the recovered reply are read only as far as it says, and
//! no reply is recovered into the turn again.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::SystemTime;

use super::id::RunId;
use super::layout::TurnDir;
use super::lock::LockedRun;
use super::records::{
    ExitRecord, InvocationRecord, LaunchMode, Meta, SettledRecord, SettledTurn, SupervisorPhase,
    SupervisorRecord, TurnFiles, read_complete_records, read_if_present, read_json, tail_of_file,
    write_json_once,
};
use super::{NewestTurn, RunError, RunState, RunStore, SettledBy};
use crate::delegate::{Delegate, SessionRef, Vendor};
use crate::launch::{ExitStatus, Liveness};
use crate::left_running::LeftRunning;
use crate::stream::{self, Fold, InputTaken, StreamInput, TurnInput};
use crate::transcript::{FailureKind, Message, Outcome, Role, Transcript, Turn, UsageWindow};
use crate::vendor::agy::questions as agy_questions;

/// How many bytes of a departed child's stderr are kept with its exit record.
const STDERR_TAIL: usize = 2000;

/// One turn, folded from its own files.
#[derive(Debug)]
pub(super) struct FoldedTurn {
    pub(super) turn: Turn,
    pub(super) streaming_reply: Option<String>,
    /// The session this turn announced, if it announced one.
    pub(super) session: Option<SessionRef>,
    /// The newest write to any of this turn's capture files.
    pub(super) last_activity: Option<SystemTime>,
    /// What decided the outcome, once something has.
    ///
    /// An outcome the record settled already quotes the stderr tail the record froze; a reader
    /// that would quote stderr again asks this rather than the disk, which may have gained a
    /// record since the fold.
    pub(super) settled_by: Option<SettledBy>,
    /// How the turn's delegate was launched.
    pub(super) launch_mode: LaunchMode,
    /// Whether the turn takes an instruction now, as its capture says.
    pub(super) input: TurnInput,
    /// What its capture shows Claude took of the input it was sent.
    pub(super) taken: InputTaken,
    /// Where its usage window is still to be read from, when its stream carried none.
    pub(super) pending_rate_limit_lookup: Option<RateLimitLookup>,
    /// Whether its settlement is committed, can be, or cannot be yet.
    pub(super) finality: Finality,
    /// Whether its delegate has gone, as this fold observed it once.
    pub(super) delegate_gone: bool,
}

/// Whether a folded turn's settlement can be committed with `settled.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Finality {
    /// Its marker is on disk, and the fold read only what the marker froze.
    Committed {
        /// Where the marker says the turn's section ends in the published transcript.
        transcript_end: u64,
    },
    /// Its outcome and everything its render reads are final, so the marker can be written.
    Ready(Frozen),
    /// It is still running, or it ended while its delegate may still write what it renders.
    Open,
    /// Its supervisor left while spawning the delegate and recorded none, so nothing can say
    /// whether a delegate is running: it is neither settled nor replaced.
    UncertainStart,
}

/// What a turn ready to settle was folded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Frozen {
    pub(super) settled_by: SettledBy,
    /// The complete-record prefix of the capture the fold read.
    pub(super) events_len: u64,
    /// The length of the recovered reply the turn renders, if it renders one.
    pub(super) recovered_bytes: Option<u64>,
}

/// A finished Codex turn whose usage window is still to be read from its session rollout.
///
/// Searched for outside the run's lock, by [`RunStore::resolve_rate_limit_lookups`]: the search
/// walks the vendor's whole session tree, and the transcript does not depend on what it finds.
#[derive(Debug)]
pub(super) struct RateLimitLookup {
    /// The turn's index.
    turn_index: u32,
    /// The turn's directory, which caches the answer.
    turn_dir: TurnDir,
    /// The `CODEX_HOME` the launch recorded, when it recorded one.
    codex_home: Option<std::path::PathBuf>,
    /// The thread whose rollout to read.
    thread_id: SessionRef,
    /// Whether the turn's delegate had gone before the search, so its rollout was final.
    delegate_has_exited: bool,
}

/// What one observation of a child that had gone established.
struct Departure {
    status: Option<ExitStatus>,
    events_len: u64,
    stderr_tail: String,
}

/// What an observation of a turn nothing has settled established.
enum Evidence {
    /// Its delegate was observed gone.
    Departed {
        departure: Departure,
        /// The capture read after the departure was observed, which is final.
        final_events: String,
    },
    /// Its supervisor left before spawning anything, which a record says once.
    NeverStarted {
        /// Why, for the record.
        reason: String,
    },
}

/// Recover a report the event stream lost but the CLI wrote out anyway.
///
/// Codex's `--output-last-message` file is written by the codex process rather than by the agent,
/// so it survives cases the event stream does not.
/// This only fires when the turn has finished and the stream yielded no report at all — a stream
/// whose shape drifted, or a closing event that never landed.
/// It is the difference between a caller seeing an empty transcript and a caller seeing the answer
/// with a note about where it came from.
///
/// The recovered text lands in [`Turn::recovered`] rather than in [`Turn::messages`], because it
/// becomes readable strictly after the terminal event and so must render after the footer.
/// Codex writes the file about 228 ms after `turn.completed` reaches stdout, which is wider than
/// any poll interval, so a transcript really can be rendered complete before this text exists.
///
/// It is still append-only for the consultation, because a reply is only ever recovered into the
/// newest turn — checked under the run lock, at the moment it is kept — and once kept it is read
/// from beside the turn by every later fold.
/// A file that lands for an earlier turn after a later one exists is left where it is rather
/// than inserted above the turn that followed; one kept before then stays.
impl LockedRun<'_> {
    /// When `committing`, the turn is about to be settled, and a reply that cannot be kept is an
    /// error rather than a warning: a marker must never vouch for a transcript that left out a
    /// reply it could have shown.
    fn recover_from_last_message(
        &self,
        files: &TurnFiles,
        turn: &mut Turn,
        committing: bool,
    ) -> Result<(), RunError> {
        let dir = &files.dir;
        if !turn.outcome.is_terminal() || turn.messages.iter().any(Message::is_report_content) {
            return Ok(());
        }
        if let Some(kept) = read_if_present(&dir.recovered(), std::fs::read_to_string)? {
            turn.recovered = Some(kept);
            return Ok(());
        }
        let Some(text) = read_if_present(&dir.last_message(), std::fs::read_to_string)?
            .filter(|text| !text.trim().is_empty())
        else {
            return Ok(());
        };
        // Kept before it is rendered, so what a reader is handed cannot later go missing, and
        // only into the newest turn, which the lock makes a fact rather than a guess: no turn can
        // be claimed while it is held.
        // Text that cannot be kept is not rendered either; a note the turn never gains keeps
        // every page a prefix of the next, where a note that came and went would not.
        if self
            .store
            .turn_dir(&self.run_id, files.index.saturating_add(1))
            .root
            .exists()
        {
            return Ok(());
        }
        if let Err(err) = crate::atomic_file::write_whole(&dir.recovered(), text.as_bytes()) {
            if committing {
                return Err(RunError::Io {
                    context: format!(
                        "keeping the reply recovered into {}",
                        dir.recovered().display()
                    ),
                    source: err,
                });
            }
            tracing::warn!(
                ?err,
                path = %dir.recovered().display(),
                "cannot keep a recovered reply"
            );
            return Ok(());
        }
        turn.recovered = Some(text);
        Ok(())
    }
}

/// The ids a turn launched as `mode` was sent its input under, which its capture folds by: `None`
/// but for a Claude turn reading stream-json input, whose question went under its `launch_id`.
///
/// Its mailbox is listed after its capture was read, so every steer Claude echoed there is one
/// this lists, whether or not the run's lock is held: a request is written before anything can
/// send it.
///
/// # Errors
///
/// Returns [`RunError::Io`] when the mailbox cannot be listed: a fold that went on without it
/// would show a steer as something else, and then as a steer again.
pub(super) fn stream_input(
    dir: &TurnDir,
    mode: LaunchMode,
    supervisor: Option<&SupervisorRecord>,
) -> Result<Option<StreamInput>, RunError> {
    if mode != LaunchMode::ClaudeStreamInput {
        return Ok(None);
    }
    Ok(Some(StreamInput {
        question: supervisor.and_then(|record| uuid::Uuid::try_parse(&record.launch_id).ok()),
        steers: dir
            .mailbox()
            .request_ids()
            .map_err(RunError::io("listing a turn's steers"))?,
    }))
}

/// Fold a turn's capture, read as `input` says it was written when it says anything.
pub(super) fn fold_events(
    vendor: Vendor,
    index: u32,
    question: &str,
    events: &str,
    input: Option<&StreamInput>,
) -> Fold {
    match input {
        Some(input) => {
            crate::vendor::claude::fold::fold_stream_input(index, question, events, input)
        }
        None => stream::fold(vendor, index, question, events),
    }
}

/// Whether a turn that asked to continue a session actually did.
///
/// Both CLIs accept a resume against a session they no longer hold and answer from an empty
/// context rather than failing, so the only evidence is the identifier they hand back.
/// A turn that asked to continue one conversation and opened another is a fresh consultation
/// wearing a follow-up's clothes.
/// A resumed turn that announced no session at all is counted as drift: the field the evidence
/// lives in has moved, and continuity can no longer be checked.
fn note_continuity(asked_for: Option<&SessionRef>, opened: Option<&SessionRef>, turn: &mut Turn) {
    let Some(asked_for) = asked_for else {
        return;
    };
    match opened {
        Some(opened) if opened != asked_for => turn.broke_continuity = true,
        None if turn.outcome.is_terminal() => {
            turn.unrecognised.record("session.<not announced>");
        }
        _ => {}
    }
}

/// The newest modification time among a turn's capture files.
pub(super) fn last_write(dir: &TurnDir) -> Option<SystemTime> {
    [dir.events(), dir.stderr()]
        .iter()
        .filter_map(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok())
        .max()
}

impl RunStore {
    /// Read every usage window the fold left to a rate-limit lookup, and remember each answer.
    ///
    /// The absence of one is remembered too, once the delegate has gone.
    /// Its rollout does not gain rate limits after that, so a fruitless search repeated on every
    /// `status` would walk the vendor's whole session tree for nothing.
    /// Before then the CLI may still be writing it, and a miss remembered early would hide the
    /// window for good.
    /// The first answer remembered is the one every caller adopts: a follow-up resuming the same
    /// thread appends to the same rollout, so two searches can disagree, and overwriting would let
    /// a later miss erase an earlier hit.
    pub(super) fn resolve_rate_limit_lookups(&self, meta: &Meta, state: &mut RunState) {
        for lookup in std::mem::take(&mut state.pending_rate_limit_lookups) {
            let found = match read_json::<Option<UsageWindow>>(&lookup.turn_dir.usage_window()) {
                Ok(Some(remembered)) => remembered,
                Ok(None) | Err(_) => self.search_rate_limit(meta, &lookup),
            };
            if let Some(turn) = state
                .transcript
                .turns
                .iter_mut()
                .find(|turn| turn.index == lookup.turn_index)
            {
                turn.usage_window = found;
            }
        }
    }

    /// Search the rollout `lookup` names for its turn's usage window, and remember what it finds,
    /// or that it found nothing once the delegate has exited and nothing more will be written.
    fn search_rate_limit(&self, meta: &Meta, lookup: &RateLimitLookup) -> Option<UsageWindow> {
        let found = self.codex_rate_limit(
            meta,
            lookup.codex_home.as_deref(),
            lookup.thread_id.as_str(),
        );
        if found.is_some() || lookup.delegate_has_exited {
            write_json_once(&lookup.turn_dir.usage_window(), &found).unwrap_or_else(|err| {
                tracing::debug!(?err, "not remembering a turn's usage window");
                found
            })
        } else {
            found
        }
    }

    /// The usage window Codex recorded while running one turn.
    ///
    /// Its rollout files live under the `CODEX_HOME` the launch recorded.
    /// A turn launched before agentmux recorded it is searched where the account resolves now.
    fn codex_rate_limit(
        &self,
        meta: &Meta,
        codex_home: Option<&Path>,
        thread_id: &str,
    ) -> Option<UsageWindow> {
        let codex_home = if let Some(recorded) = codex_home {
            recorded.to_path_buf()
        } else {
            let config = crate::config::Config::load(&self.host_env, &meta.cwd).ok()?;
            let env = meta.delegate.identity_env(&self.host_env, &config).ok()?;
            Vendor::Codex.config_dir(&env)?
        };

        crate::vendor::codex::quota::rollout_usage_window(&codex_home, thread_id)
    }
}

impl NewestTurn {
    /// What a fold of the turn in `files`, `folded`, established about it, were it the newest.
    pub(super) fn of(files: &TurnFiles, folded: &FoldedTurn) -> Self {
        Self {
            index: files.index,
            settled_by: folded.settled_by,
            launch_mode: folded.launch_mode,
            input: folded.input,
            settled: matches!(
                folded.finality,
                Finality::Committed { .. } | Finality::Ready(_)
            ),
            delegate_gone: folded.delegate_gone,
            delegate: files.launch.as_ref().map(|record| record.launched),
            supervisor: files.supervisor.as_ref().map(|record| record.launched),
        }
    }
}

impl LockedRun<'_> {
    /// Rebuild a consultation from its capture files.
    ///
    /// This is the only place a `Transcript` comes from.
    /// Nothing is cached in memory between calls, which is what makes an agentmux restart
    /// mid-review a non-event.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when a capture file exists but cannot be read.
    /// A file that is not there yet is an empty capture; one that cannot be read is not, because
    /// treating it as empty would make the transcript shrink and grow with the failure.
    pub(super) fn fold_run(&self, meta: &Meta) -> Result<RunState, RunError> {
        let mut transcript = Transcript::default();
        let mut session = None;
        let mut newest = None;
        let mut streaming_reply = None;
        let mut last_activity: Option<SystemTime> = None;
        let mut pending_rate_limit_lookups = Vec::new();
        let mut finality = BTreeMap::new();

        let all_files = self.store.turn_files(&self.run_id)?;
        for files in &all_files {
            let folded = self.fold_turn(meta, files)?;
            newest = Some(NewestTurn::of(files, &folded));
            streaming_reply = folded.streaming_reply;
            pending_rate_limit_lookups.extend(folded.pending_rate_limit_lookup);
            finality.insert(files.index, folded.finality);
            if folded.session.is_some() {
                session = folded.session;
            }
            if let Some(seen) = folded.last_activity {
                last_activity = Some(last_activity.map_or(seen, |known| known.max(seen)));
            }
            transcript.turns.push(folded.turn);
        }

        Ok(RunState {
            transcript,
            streaming_reply,
            session,
            newest,
            last_activity,
            pending_rate_limit_lookups,
            finality,
        })
    }

    /// The outcome of the run's newest turn, folded on its own, or `None` for a run with no turn.
    ///
    /// A run's outcome is its newest turn's, and a turn folds from its own files alone, so the
    /// callers that only need to know whether a consultation is over — the poll loop and the
    /// sweep — do not re-read every settled turn's capture to find out.
    pub(super) fn fold_newest_turn(&self, meta: &Meta) -> Result<Option<FoldedTurn>, RunError> {
        let turns = self.store.turn_files(&self.run_id)?;
        let Some(newest) = turns.last() else {
            return Ok(None);
        };
        Ok(Some(self.fold_turn(meta, newest)?))
    }

    /// Whether a folded turn's delegate has gone, asked once per fold.
    ///
    /// A record says so for one that left or never started.
    /// A cancellation record does not, since a delegate can survive being stopped, so its
    /// process is asked whether or not the turn is committed.
    /// Otherwise a committed turn's delegate had gone when it was committed, and the process is
    /// asked only for a turn whose stream has ended: nothing waits on a running one's departure.
    fn delegate_gone(
        &self,
        files: &TurnFiles,
        record: Option<&ExitRecord>,
        outcome: &Outcome,
    ) -> bool {
        match record.or(files.exit.as_ref()) {
            Some(ExitRecord::Exited { .. } | ExitRecord::NotStarted { .. }) => true,
            Some(ExitRecord::Cancelled { .. }) => self.store.delegate_has_exited(files),
            None => {
                files.settled.is_some()
                    || (outcome.is_terminal() && self.store.delegate_has_exited(files))
            }
        }
    }

    /// Fold one turn from its own files, settling it if its child has gone, and keeping a reply
    /// the CLI wrote out late when the turn is the newest.
    ///
    /// Reading a turn never depends on another turn's capture, which is what lets a caller that
    /// only needs the newest turn's state fold that one alone.
    /// A turn whose settlement is committed is read only as far as its marker froze, and is never
    /// observed or recovered into again.
    pub(super) fn fold_turn(&self, meta: &Meta, files: &TurnFiles) -> Result<FoldedTurn, RunError> {
        let vendor = meta.delegate.vendor();
        let dir = &files.dir;
        let question =
            read_if_present(&dir.question(), std::fs::read_to_string)?.unwrap_or_default();
        // What the launch recorded before the spawn: how the delegate was run, which decides how
        // its capture folds, which session it asked to resume, and whether the child was ever
        // going to be able to save its own.
        let invocation = read_json::<InvocationRecord>(&dir.invocation())?.unwrap_or_default();
        let (events, capture_len) = read_complete_records(&dir.events(), files.frozen_len())?;
        let mut folded_len = capture_len;
        let input = stream_input(dir, invocation.launch_mode, files.supervisor.as_ref())?;
        let fold_events =
            |events: &str| fold_events(vendor, files.index, &question, events, input.as_ref());
        let mut fold = fold_events(&events);
        // The marker owns the outcome it committed, so the turn is never settled again (ADR 0046).
        if let Some(settled) = &files.settled {
            fold.turn.outcome = settled.outcome.clone();
        }

        // Reaping goes through the handle this process retained, whatever the turn's state: it
        // costs a lookup, cannot mistake another process for the child, and is what keeps a
        // finished child from lingering as a zombie.
        // A zombie keeps its process group, so asking about liveness first would report it alive
        // forever and the consultation would poll without end.
        let reaped = files
            .launch
            .as_ref()
            .and_then(|record| self.store.launcher.reap(record.launched));

        // One observation, made only while nothing has settled the turn, so a settled turn's pid
        // is never asked about again.
        let evidence = if awaits_departure(files, &fold.turn.outcome) {
            self.observe_unsettled(files, reaped)?
        } else {
            None
        };
        if let Some(Evidence::Departed {
            departure,
            final_events,
        }) = &evidence
        {
            if final_events.len() != events.len() {
                fold = fold_events(final_events);
            }
            folded_len = departure.events_len;
        }

        // Settle, and then render from exactly what the record froze.
        // Another caller may have settled this turn first with a different reading, and the
        // record it wrote is the one every later fold reads, so this fold reads it too rather
        // than publishing the reading it happened to make.
        let record = if decided_by_stream(&fold.turn.outcome, dir) {
            None
        } else {
            RunStore::settle_unfinished(dir, files.exit.as_ref(), evidence)?
        };
        if let Some(record) = &record
            && record.events_len() != folded_len
        {
            let (frozen, frozen_len) =
                read_complete_records(&dir.events(), Some(record.events_len()))?;
            fold = fold_events(&frozen);
            folded_len = frozen_len;
        }

        let mut turn = fold.turn;
        let turn_session = fold.session;
        let settled_by = files.settled.as_ref().map_or_else(
            || RunStore::settle_outcome(&mut turn, dir, record.as_ref(), fold.last_result, vendor),
            |settled| Some(settled.settled_by),
        );
        let streaming_reply = settle_reply(&mut turn, fold.unfinished);
        turn.queued_follow_up = read_json(&dir.queued_follow_up())?;

        note_launch_record(
            &mut turn,
            &invocation,
            &meta.delegate,
            turn_session.as_ref(),
        );

        // One answer to whether the delegate has gone, read by everything in this fold that
        // depends on it — whether the turn can settle, and so whether a follow-up may continue it,
        // and whether a usage-window miss is final — so no two of them can disagree.
        let delegate_gone = self.delegate_gone(files, record.as_ref(), &turn.outcome);
        turn.left_running = left_running(files, record.as_ref(), &turn.outcome, delegate_gone)?;

        let pending_rate_limit_lookup = usage_window_or_lookup(
            vendor,
            files,
            &mut turn,
            turn_session.as_ref(),
            invocation.config_dir.as_deref(),
            delegate_gone,
        );

        let finality = self.settle_inputs(
            files,
            &mut turn,
            SettlementInputs {
                // Any exit record, including a cancellation over a stream that ended anyway: its
                // frozen length is what the turn is read to, whichever source gives the outcome.
                recorded: record.is_some() || files.exit.is_some(),
                delegate_gone,
                settled_by,
                folded_len,
                took_question: invocation.launch_mode == LaunchMode::DirectCli
                    || fold.input != TurnInput::Pending,
            },
        )?;

        if vendor == Vendor::Agy {
            let source = invocation.config_dir.as_deref().zip(turn_session.as_ref());
            let captured = (folded_len == capture_len).then_some(events.as_str());
            record_agy_questions(&mut turn, dir, &finality, source, captured)?;
        }

        Ok(FoldedTurn {
            delegate_gone,
            turn,
            streaming_reply,
            session: turn_session,
            last_activity: last_write(dir),
            settled_by,
            launch_mode: invocation.launch_mode,
            input: fold.input,
            taken: fold.taken,
            pending_rate_limit_lookup,
            finality,
        })
    }
}

/// Return the reply a running `turn` is still giving, `unfinished`; one that has ended keeps it as
/// said.
fn settle_reply(turn: &mut Turn, unfinished: Option<String>) -> Option<String> {
    if !turn.outcome.is_terminal() {
        return unfinished;
    }
    if let Some(text) = unfinished {
        turn.messages.push(Message::delegate(Role::Assistant, text));
    }
    None
}

/// Call a turn that died interrupted, rather than one whose launch failed, when the delegate had
/// said or done anything in it.
fn tell_interruption(turn: &mut Turn) {
    if turn.has_delegate_content()
        && let Outcome::Failed { kind, .. } = &mut turn.outcome
        && *kind == FailureKind::LaunchFailed
    {
        *kind = FailureKind::Interrupted;
    }
}

/// Keep the question batch with the settled turn, even if agy later compacts the session.
fn record_agy_questions(
    turn: &mut Turn,
    dir: &TurnDir,
    finality: &Finality,
    source: Option<(&Path, &SessionRef)>,
    captured: Option<&str>,
) -> Result<(), RunError> {
    let path = dir.agy_questions();
    if let Some(recorded) = read_json(&path)? {
        agy_questions::record(turn, recorded);
    } else if let Finality::Ready(frozen) = finality
        && let Some((config_dir, session)) = source
    {
        let questions = if let Some(events) = captured {
            agy_questions::read(config_dir, session, events)
        } else {
            let (events, _) = read_complete_records(&dir.events(), Some(frozen.events_len))?;
            agy_questions::read(config_dir, session, &events)
        };
        if !questions.is_empty() {
            agy_questions::record(turn, write_json_once(&path, &questions)?);
        }
    }
    Ok(())
}

impl LockedRun<'_> {
    /// Decide whether a folded turn can settle, keeping a reply its CLI wrote out late first and
    /// then telling whether it was interrupted, or read a settled one's recovered reply back as far
    /// as its marker froze it.
    ///
    /// A record settles a turn by itself: it was written once the delegate had gone, was never
    /// started, or was cancelled, and a cancellation freezes the capture whether or not the child
    /// left.
    /// A terminal event settles it only once its delegate has gone, because both CLIs save the
    /// session, and Codex writes the closing message a reply is recovered from, on their way out.
    fn settle_inputs(
        &self,
        files: &TurnFiles,
        turn: &mut Turn,
        inputs: SettlementInputs,
    ) -> Result<Finality, RunError> {
        if let Some(settled) = files.settled.as_ref() {
            turn.recovered = read_recovered(&files.dir, settled.recovered_bytes)?;
            return Ok(Finality::Committed {
                transcript_end: settled.transcript_end,
            });
        }
        let final_inputs = turn.outcome.is_terminal() && (inputs.recorded || inputs.delegate_gone);
        self.recover_from_last_message(files, turn, final_inputs)?;
        if inputs.took_question {
            tell_interruption(turn);
        }
        Ok(match inputs.settled_by {
            _ if files.start_is_uncertain() => Finality::UncertainStart,
            Some(settled_by) if final_inputs => Finality::Ready(Frozen {
                settled_by,
                events_len: inputs.folded_len,
                recovered_bytes: turn
                    .recovered
                    .as_ref()
                    .map(|text| u64::try_from(text.len()).unwrap_or(u64::MAX)),
            }),
            Some(_) | None => Finality::Open,
        })
    }
}

/// What a fold established that decides whether its turn can settle.
#[derive(Debug, Clone, Copy)]
struct SettlementInputs {
    /// Whether an exit record settled the turn.
    recorded: bool,
    /// Whether the turn's delegate has gone, as this fold observed it once.
    delegate_gone: bool,
    settled_by: Option<SettledBy>,
    /// The complete-record prefix the fold read.
    folded_len: u64,
    /// Whether the delegate had taken the turn's question.
    ///
    /// What a driven session says before that belongs to an earlier turn.
    took_question: bool,
}

impl LockedRun<'_> {
    /// Look at a turn nothing has settled: whether its delegate has gone, or its supervisor left
    /// before starting one.
    ///
    /// A delegate a live supervisor will see go is left to that supervisor, which alone holds the
    /// exit status.
    fn observe_unsettled(
        &self,
        files: &TurnFiles,
        reaped: Option<ExitStatus>,
    ) -> Result<Option<Evidence>, RunError> {
        let dir = &files.dir;
        let Some(record) = files.launch.as_ref() else {
            // A supervised turn whose delegate is not recorded yet: its supervisor is waiting to
            // start it, or left before it could.
            // One that left while spawning is an uncertain start, which no observation resolves.
            let never_started = files.supervisor.as_ref().is_some_and(|supervisor| {
                supervisor.phase == SupervisorPhase::Prepared
                    && !super::is_this_process(supervisor.launched)
                    && !self.store.supervisor_runs(dir, supervisor)
            });
            return Ok(never_started
                .then(|| supervisor_left_before_starting(dir))
                .transpose()?
                .map(|reason| Evidence::NeverStarted { reason }));
        };
        let liveness = if reaped.is_some() {
            Liveness::Gone
        } else {
            self.store.launcher.liveness(record.launched)
        };
        if liveness != Liveness::Gone || self.store.supervisor_will_settle(files) {
            return Ok(None);
        }
        // If it is gone, the capture is read again.
        // The first read happened before this observation and a child can flush its terminal
        // event in between, so settling on the older read would record a failure that the next
        // call re-folds as a success, moving bytes a `tail` cursor had already passed.
        // A child observed gone has written everything it will write, so this read is final, and
        // its length is what the record freezes.
        let (final_events, events_len) = read_complete_records(&dir.events(), None)?;
        // The record freezes what was folded, by construction rather than by timing.
        Ok(Some(Evidence::Departed {
            departure: Departure {
                status: reaped,
                events_len,
                stderr_tail: tail_of_file(&dir.stderr(), STDERR_TAIL)?,
            },
            final_events,
        }))
    }
}

/// Give a turn the usage window its vendor reported outside its stream, or say where to search for
/// one: a Codex turn's session rollout, or the reopening an agy turn's error names.
fn usage_window_or_lookup(
    vendor: Vendor,
    files: &TurnFiles,
    turn: &mut Turn,
    session: Option<&SessionRef>,
    codex_home: Option<&Path>,
    delegate_gone: bool,
) -> Option<RateLimitLookup> {
    match vendor {
        Vendor::Codex => rate_limit_lookup(files, turn, session, codex_home, delegate_gone),
        Vendor::Agy => {
            turn.usage_window = agy_exhausted_window(&files.dir, &turn.outcome);
            None
        }
        Vendor::Claude | Vendor::Pi | Vendor::Opencode | Vendor::Acp => None,
    }
}

/// Where to find a finished Codex turn's usage window, when its own capture reported none.
///
/// Codex records usage in the session rollout it writes, which `codex exec`'s stream leaves out.
/// The window found there, or remembered from an earlier search, is applied only when a report
/// resolves the lookup, after the lock and after settlement: it describes the turn, but never
/// times an automatic resume, which only a window the turn's own capture reported may do.
/// Only once the turn is over: a running turn's rollout is still being written, and the search is
/// too expensive to repeat on every fold.
fn rate_limit_lookup(
    files: &TurnFiles,
    turn: &Turn,
    thread_id: Option<&SessionRef>,
    codex_home: Option<&Path>,
    delegate_gone: bool,
) -> Option<RateLimitLookup> {
    let thread_id =
        thread_id.filter(|_| turn.usage_window.is_none() && turn.outcome.is_terminal())?;
    Some(RateLimitLookup {
        turn_index: files.index,
        turn_dir: files.dir.clone(),
        codex_home: codex_home.map(Path::to_path_buf),
        thread_id: thread_id.clone(),
        delegate_has_exited: delegate_gone,
    })
}

/// The window an agy turn that failed rate limited waits on, from the duration its error names.
///
/// A relative deadline is counted from the last write to the turn's capture.
/// The capture of a settled turn is never written again, so every fold reads the same time.
fn agy_exhausted_window(dir: &TurnDir, outcome: &Outcome) -> Option<UsageWindow> {
    let Outcome::Failed {
        kind: FailureKind::RateLimited,
        detail,
    } = outcome
    else {
        return None;
    };
    let reported_at = chrono::DateTime::<chrono::Utc>::from(last_write(dir)?);
    Some(UsageWindow {
        resets_at: crate::vendor::agy::quota_reset_at(detail, reported_at)?,
        window: None,
        exhausted: true,
        used_percent: None,
    })
}

/// What a turn left running, read like a recovered reply: only once the turn is over and its
/// delegate has gone, and never for a turn being cancelled.
///
/// The driver writes the record before it exits and never again, so every fold that reads it
/// after the delegate has gone reads the same one, a committed turn's included.
/// A cancelled turn's leftovers are the cancellation's doing, and its transcript is frozen at
/// the cancellation: a record its driver kept must not add to it, even when a terminal event
/// gave the turn its outcome.
/// The `cancelling` marker decides that, not only the cancellation's record: `cancel` creates the
/// marker under the run's lock, only after a fold under that same hold found the turn still
/// running, and records the cancellation later, once the delegate is stopped.
/// A fold in between, which sees the marker and no record yet, must already leave the note out,
/// or the record's arrival would take back what that fold published.
/// And a turn some fold found over can never be marked, so a note once published stays.
///
/// # Errors
///
/// Returns [`RunError::Io`] when the record is there but cannot be read: a fold that went on
/// without it would publish the turn without a note an earlier fold published.
fn left_running(
    files: &TurnFiles,
    record: Option<&ExitRecord>,
    outcome: &Outcome,
    delegate_gone: bool,
) -> Result<Option<LeftRunning>, RunError> {
    let cancelled = matches!(
        record.or(files.exit.as_ref()),
        Some(ExitRecord::Cancelled { .. })
    );
    if !outcome.is_terminal() || !delegate_gone {
        return Ok(None);
    }
    read_left_running(&files.dir, cancelled)
}

/// What the turn in `dir`, over and its delegate gone, left running, unless it was `cancelled`
/// or is being cancelled; see [`left_running`] for why both decide it.
///
/// # Errors
///
/// Returns [`RunError::Io`] when the record is there but cannot be read.
pub(super) fn read_left_running(
    dir: &TurnDir,
    cancelled: bool,
) -> Result<Option<LeftRunning>, RunError> {
    if cancelled || dir.cancelling().exists() {
        return Ok(None);
    }
    let path = dir.left_running();
    LeftRunning::read(&path).map_err(|source| RunError::Io {
        context: format!("reading {}", path.display()),
        source,
    })
}

/// Why a supervised turn's delegate never started, when its supervisor left before spawning it.
///
/// Whatever the supervisor printed is the only evidence, so its tail is quoted.
fn supervisor_left_before_starting(dir: &TurnDir) -> Result<String, RunError> {
    let log = tail_of_file(&dir.supervisor_log(), STDERR_TAIL)?;
    let log = log.trim();
    Ok(if log.is_empty() {
        "its agentmux supervisor exited before starting it and wrote nothing".to_owned()
    } else {
        format!("its agentmux supervisor exited before starting it: {log}")
    })
}

/// The reply a settled turn recovered, read back only as far as its marker froze it.
fn read_recovered(dir: &TurnDir, recovered_bytes: Option<u64>) -> Result<Option<String>, RunError> {
    let Some(len) = recovered_bytes else {
        return Ok(None);
    };
    let mut text = read_if_present(&dir.recovered(), std::fs::read_to_string)?.unwrap_or_default();
    text.truncate(text.floor_char_boundary(usize::try_from(len).unwrap_or(usize::MAX)));
    Ok(Some(text))
}

impl RunStore {
    /// Commit a turn's settlement if it can be, and return it once it is.
    ///
    /// The one step every party that settles a turn takes — the turn's supervisor once its
    /// delegate has gone, a waiter, `cancel`, a follow-up's admission, and every read — so all of
    /// them commit the same thing.
    /// Under the run's lock it adopts a marker already there, or folds the consultation from its
    /// frozen inputs, publishes the transcript, and only then writes the turn's `settled.json`.
    ///
    /// Returns `None` while the turn cannot settle yet: it is running, or its stream has ended
    /// and its delegate may still be writing what the turn renders.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation,
    /// [`RunError::NoSuchTurn`] when it has no turn `turn`, counted from 1,
    /// [`RunError::UncertainStart`] when the turn's supervisor left while starting its delegate
    /// without recording one, and [`RunError::InvalidSettlement`] when a marker on disk does not
    /// hold.
    pub fn finalize_turn(
        &self,
        run_id: &RunId,
        turn: u32,
    ) -> Result<Option<SettledTurn>, RunError> {
        let target = self.pin_turn(run_id, Some(turn))?;
        self.finalize_turn_index(run_id, target.turn_index())
    }

    /// [`RunStore::finalize_turn`] of the turn with zero-based `turn_index`.
    pub(super) fn finalize_turn_index(
        &self,
        run_id: &RunId,
        turn_index: u32,
    ) -> Result<Option<SettledTurn>, RunError> {
        let meta = self.meta(run_id)?;
        self.lock(run_id)?.finalize(&meta, turn_index)
    }

    /// [`RunStore::finalize_turn`] if the lock is free now, or `None` when another process
    /// holds it, which a waiter takes as "not settled yet" and looks again.
    pub(super) fn try_finalize_turn(
        &self,
        run_id: &RunId,
        turn_index: u32,
    ) -> Result<Option<SettledTurn>, RunError> {
        let meta = self.meta(run_id)?;
        match self.try_lock(run_id)? {
            Some(run) => run.finalize(&meta, turn_index),
            None => Ok(None),
        }
    }
}

impl LockedRun<'_> {
    /// [`RunStore::finalize_turn`] under a lock already held.
    fn finalize(&self, meta: &Meta, turn_index: u32) -> Result<Option<SettledTurn>, RunError> {
        let run_id = &self.run_id;
        // A marker is adopted as it is, unless the transcript it vouches for has gone or been cut
        // short: that is a cache, and the fold below writes it again from the frozen inputs while
        // keeping the marker.
        if let Some(settled) = self.store.read_settled(run_id, turn_index)?
            && settled.is_published()
        {
            return Ok(Some(settled));
        }
        let state = self.fold_and_publish(meta)?.state;
        match state.finality.get(&turn_index) {
            None => Err(RunError::NoSuchTurn {
                run_id: run_id.clone(),
                turn: turn_index.saturating_add(1),
                turns: u32::try_from(state.transcript.turns.len()).unwrap_or(u32::MAX),
            }),
            Some(Finality::UncertainStart) => Err(RunError::UncertainStart {
                run_id: run_id.clone(),
                turn: turn_index.saturating_add(1),
                dir: self.store.turn_dir(run_id, turn_index).root,
            }),
            Some(Finality::Committed { .. } | Finality::Ready(_) | Finality::Open) => {
                self.store.read_settled(run_id, turn_index)
            }
        }
    }
}

impl RunStore {
    /// A turn's committed settlement, validated, or `None` while it has none.
    ///
    /// Read without the lock: the marker is written whole and never rewritten, and every file it
    /// vouches for only grows.
    pub(super) fn read_settled(
        &self,
        run_id: &RunId,
        turn_index: u32,
    ) -> Result<Option<SettledTurn>, RunError> {
        let dir = self.turn_dir(run_id, turn_index);
        let Some(record) = read_json::<SettledRecord>(&dir.settled())? else {
            return Ok(None);
        };
        SettledTurn::validate(
            run_id,
            &dir,
            turn_index,
            &self.transcript_path(run_id),
            &record,
        )
        .map(Some)
    }
}

/// Note on `turn` what its launch record says before the child ran: whether it could save its
/// session, its pricing, its isolation, its label, the delegate it ran as when a follow-up
/// changed that from `header`, the one the transcript header names, and the CLI's release.
fn note_launch_record(
    turn: &mut Turn,
    invocation: &InvocationRecord,
    header: &Delegate,
    session: Option<&SessionRef>,
) {
    turn.unsaved_session_store
        .clone_from(&invocation.unsaved_session_store);
    turn.billing = invocation.billing;
    turn.auto_resume = invocation.auto_resume;
    turn.label.clone_from(&invocation.label);
    let ran_as = invocation.delegate.as_ref();
    turn.isolation = ran_as.and_then(|delegate| delegate.isolation);
    turn.ran_as = ran_as
        .map(Delegate::summary)
        .filter(|summary| *summary != header.summary());
    // The release the stream names wins where it names one, since that process wrote the figures;
    // the one asked before the launch stands in for a stream that does not.
    if let Some(report) = &mut turn.spend_report
        && report.cli_version.is_none()
    {
        report.cli_version.clone_from(&invocation.cli_version);
    }
    note_continuity(invocation.resumed_from.as_ref(), session, turn);
}

impl RunStore {
    /// The record that settles a turn whose stream carries no terminal event, if anything does.
    ///
    /// The stream comes first precisely because it survives everything else; only when it is
    /// silent do `exit.json` and process liveness get a say.
    fn settle_unfinished(
        dir: &TurnDir,
        exit: Option<&ExitRecord>,
        evidence: Option<Evidence>,
    ) -> Result<Option<ExitRecord>, RunError> {
        match (exit, evidence) {
            (Some(record), _) => Ok(Some(record.clone())),
            // Alive, or unobservable: nothing to settle.
            // Guessing "dead" for a platform that cannot answer would abandon a live review.
            (None, None) => Ok(None),
            (None, Some(Evidence::NeverStarted { reason })) => {
                write_json_once(&dir.exit(), &ExitRecord::NotStarted { reason }).map(Some)
            }
            // Recorded once, so a second caller observing the same departure adopts this record
            // rather than settling on its own, possibly different, reading.
            (None, Some(Evidence::Departed { departure, .. })) => {
                // A child that went after a cancellation was asked for went because of it, and
                // is recorded as cancelled by whichever caller sees it go first.
                let record = if dir.cancelling().exists() {
                    ExitRecord::Cancelled {
                        events_len: departure.events_len,
                    }
                } else {
                    tracing::warn!(
                        status = ?departure.status,
                        "delegate exited without a completion event in its stream"
                    );
                    ExitRecord::Exited {
                        status: departure.status,
                        events_len: departure.events_len,
                        stderr_tail: departure.stderr_tail,
                    }
                };
                write_json_once(&dir.exit(), &record).map(Some)
            }
        }
    }

    /// Say what decided a folded turn's outcome, if anything has, and give a turn an exit
    /// `record` settles the outcome the record leaves it.
    ///
    /// Without a record that is the stream's terminal event, where [`decided_by_stream`] says it
    /// decides; a failure it does not decide leaves the turn running until the record does.
    /// With one it is the record, but for a Claude turn reading stream-json input whose last
    /// `result`, `last_result`, still stands:
    ///
    /// - A cancellation decides over it, because the turn was still running, and so does a launch
    ///   that never happened.
    /// - An exit known to be abnormal decides over a success, which the CLI then did not finish,
    ///   but not over a failure the CLI reported itself, which says more.
    /// - After a clean exit, or one whose status nobody saw, it stands.
    fn settle_outcome(
        turn: &mut Turn,
        dir: &TurnDir,
        record: Option<&ExitRecord>,
        last_result: Option<Outcome>,
        vendor: Vendor,
    ) -> Option<SettledBy> {
        let Some(record) = record else {
            if !turn.outcome.is_terminal() {
                return None;
            }
            if !decided_by_stream(&turn.outcome, dir) {
                // Running until the cancellation decides, so no reader publishes a failure that
                // settlement would then replace.
                turn.outcome = Outcome::Running;
                return None;
            }
            return Some(SettledBy::TerminalEvent);
        };
        let reported = match (record, last_result) {
            (ExitRecord::Exited { status, .. }, Some(reported)) => {
                let abnormal = status.is_some_and(|status| !status.is_success());
                (!abnormal || matches!(reported, Outcome::Failed { .. })).then_some(reported)
            }
            (
                ExitRecord::Exited { .. }
                | ExitRecord::Cancelled { .. }
                | ExitRecord::NotStarted { .. },
                _,
            ) => None,
        };
        Some(if let Some(reported) = reported {
            turn.outcome = reported;
            SettledBy::TerminalEvent
        } else {
            turn.outcome = Self::outcome_of(dir, record, vendor);
            SettledBy::ExitRecord
        })
    }

    /// What a settled turn's record says happened.
    fn outcome_of(dir: &TurnDir, record: &ExitRecord, vendor: Vendor) -> Outcome {
        match record {
            ExitRecord::Cancelled { .. } => Outcome::Cancelled,
            ExitRecord::NotStarted { reason } => {
                let cli = cli_name(vendor);
                let detail = format!("{cli} was never started: {reason}");
                Outcome::Failed {
                    kind: classify_exit(vendor, &detail),
                    detail,
                }
            }
            ExitRecord::Exited {
                status,
                stderr_tail,
                ..
            } => Self::died_without_saying_so(dir, *status, stderr_tail, vendor),
        }
    }

    /// Build a failure for a child that exited without a terminal event in its stream.
    ///
    /// The delegate's stderr is the only remaining evidence, so the tail recorded with its exit
    /// goes into the detail — this is the difference between "it failed" and a message a caller
    /// can act on.
    fn died_without_saying_so(
        dir: &TurnDir,
        status: Option<ExitStatus>,
        stderr_tail: &str,
        vendor: Vendor,
    ) -> Outcome {
        let cli = cli_name(vendor);
        if status.is_some_and(|status| status.is_success()) {
            // Exit 0 with no terminal event means the CLI's output format changed under us.
            return Outcome::Failed {
                kind: FailureKind::Unclassified,
                detail: format!(
                    "{cli} exited successfully but its event stream carried no \
                     completion event. Its output format may have changed; the raw stream is at {}",
                    dir.events().display()
                ),
            };
        }
        let how = match status {
            Some(status) => format!("exited with {status}"),
            // The child was reparented before it ended, which happens when agentmux was
            // restarted underneath it.
            None => {
                "exited while agentmux was not its parent, so its exit status is unknown".to_owned()
            }
        };
        let stderr = stderr_tail.trim();
        let detail = if stderr.is_empty() {
            format!("{cli} {how} and wrote nothing to stderr")
        } else {
            format!("{cli} {how}: {stderr}")
        };
        Outcome::Failed {
            kind: classify_exit(vendor, &detail),
            detail,
        }
    }
}

/// Whether a turn's child is still to be observed: nothing has recorded its departure or settled
/// it, and its stream has not decided its `outcome`.
///
/// A turn already settled is not observed again, as one an older agentmux settled by a failure
/// reported while it was being cancelled would otherwise be.
fn awaits_departure(files: &TurnFiles, outcome: &Outcome) -> bool {
    files.exit.is_none() && files.settled.is_none() && !decided_by_stream(outcome, &files.dir)
}

/// Whether a turn's stream decided its `outcome`, so it settles by its terminal event rather than
/// by an exit record.
///
/// A failure while the turn is being cancelled, as its marker in `dir` says, is not decided: a CLI
/// stopped by the cancellation may report the stop as a failure of its own, such as agy's
/// `interrupted`, and the cancellation's record, written once the CLI has gone, decides instead.
/// An answer the CLI finished as it was stopped still stands.
fn decided_by_stream(outcome: &Outcome, dir: &TurnDir) -> bool {
    let stopped = matches!(outcome, Outcome::Failed { .. }) && dir.cancelling().exists();
    outcome.is_terminal() && !stopped
}

/// What a failure calls the process that ran a `vendor` turn.
fn cli_name(vendor: Vendor) -> String {
    match vendor {
        Vendor::Acp => "the ACP agent".to_owned(),
        _ => format!("the {vendor} CLI"),
    }
}

/// Classify a failure a `vendor` CLI described only outside its event stream: agy's as its own
/// reports are, the others' by the phrases they share, and anything unfamiliar as a launch that
/// failed.
fn classify_exit(vendor: Vendor, detail: &str) -> FailureKind {
    let kind = match vendor {
        Vendor::Agy => crate::vendor::agy::fold::classify(detail),
        Vendor::Claude | Vendor::Codex | Vendor::Pi | Vendor::Opencode | Vendor::Acp => {
            stream::classify(detail)
        }
    };
    match kind {
        FailureKind::Unclassified => FailureKind::LaunchFailed,
        classified => classified,
    }
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{ExitRecord, RunStore, SettledBy, TurnDir};
    use crate::delegate::Vendor;
    use crate::launch::ExitStatus;
    use crate::transcript::{FailureKind, Outcome, Turn, Usage};

    /// How a turn settled: its outcome, and what decided it.
    #[derive(Debug, PartialEq)]
    struct Settled {
        outcome: Outcome,
        by: Option<SettledBy>,
    }

    /// How a turn whose last `result` reported `last_result` settles once `record` is known.
    fn settled(record: &ExitRecord, last_result: Option<Outcome>) -> Settled {
        let mut turn = Turn::new(0, "q");
        let dir = TurnDir {
            root: "/work/turn".into(),
        };
        let by =
            RunStore::settle_outcome(&mut turn, &dir, Some(record), last_result, Vendor::Claude);
        Settled {
            outcome: turn.outcome,
            by,
        }
    }

    fn exited(status: Option<ExitStatus>) -> ExitRecord {
        ExitRecord::Exited {
            status,
            events_len: 0,
            stderr_tail: String::new(),
        }
    }

    fn completed() -> Outcome {
        Outcome::Completed {
            usage: Usage::default(),
            cost_usd: None,
        }
    }

    /// A turn being cancelled does not settle by the failure its CLI reports as it is stopped, as
    /// agy's headless stream does with `interrupted`, but reads as running until the
    /// cancellation's record decides; a
    /// turn nobody is cancelling settles by its terminal event, and so does an answer finished as
    /// the turn was being cancelled.
    #[gtest]
    fn a_turn_being_cancelled_waits_for_the_cancellation() -> Result<()> {
        let root = tempfile::tempdir().or_fail()?;
        let dir = TurnDir {
            root: root.path().to_path_buf(),
        };
        let interrupted = || {
            let mut turn = Turn::new(0, "q");
            turn.outcome = Outcome::Failed {
                kind: FailureKind::Unclassified,
                detail: "interrupted".to_owned(),
            };
            turn
        };

        let mut turn = interrupted();
        let by = RunStore::settle_outcome(&mut turn, &dir, None, None, Vendor::Agy);
        assert_that!(by, some(eq(SettledBy::TerminalEvent)));

        std::fs::write(dir.cancelling(), "").or_fail()?;
        let mut turn = interrupted();
        let by = RunStore::settle_outcome(&mut turn, &dir, None, None, Vendor::Agy);
        assert_that!(by, none());
        assert_that!(turn.outcome, eq(&Outcome::Running));

        let mut finished = Turn::new(0, "q");
        finished.outcome = completed();
        let by = RunStore::settle_outcome(&mut finished, &dir, None, None, Vendor::Agy);
        assert_that!(by, some(eq(SettledBy::TerminalEvent)));

        let cancelled = ExitRecord::Cancelled { events_len: 0 };
        let mut turn = interrupted();
        let by = RunStore::settle_outcome(&mut turn, &dir, Some(&cancelled), None, Vendor::Agy);
        assert_that!(by, some(eq(SettledBy::ExitRecord)));
        assert_that!(turn.outcome, eq(&Outcome::Cancelled));
        Ok(())
    }

    /// A Claude turn reading stream-json input settles with its last `result` only where nothing
    /// says the turn ended otherwise: a cancellation of the running turn and an abnormal exit
    /// after a success each decide instead, while a failure Claude reported itself still stands
    /// over the abnormal exit that follows it.
    #[gtest]
    fn the_last_result_stands_only_where_the_exit_record_allows() {
        let failed_by_the_record = || {
            matches_pattern!(Settled {
                outcome: matches_pattern!(Outcome::Failed { .. }),
                by: some(eq(&SettledBy::ExitRecord)),
            })
        };

        // A cancellation decides over a success.
        assert_that!(
            settled(&ExitRecord::Cancelled { events_len: 0 }, Some(completed())),
            eq(&Settled {
                outcome: Outcome::Cancelled,
                by: Some(SettledBy::ExitRecord),
            })
        );

        // An abnormal exit decides over a success, whether a code or a signal says so.
        let signalled = ExitStatus {
            code: None,
            signal: Some(9),
        };
        for status in [ExitStatus::from(1), signalled] {
            assert_that!(
                settled(&exited(Some(status)), Some(completed())),
                failed_by_the_record()
            );
        }

        // A failure Claude reported stands over the abnormal exit after it.
        let overloaded = Outcome::Failed {
            kind: FailureKind::Overloaded,
            detail: "API Error: overloaded_error".to_owned(),
        };
        assert_that!(
            settled(&exited(Some(1.into())), Some(overloaded.clone())),
            eq(&Settled {
                outcome: overloaded,
                by: Some(SettledBy::TerminalEvent),
            })
        );

        // After a clean exit, or one whose status nobody saw, a success stands.
        for status in [Some(0.into()), None] {
            assert_that!(
                settled(&exited(status), Some(completed())),
                eq(&Settled {
                    outcome: completed(),
                    by: Some(SettledBy::TerminalEvent),
                })
            );
        }

        // With no `result` left standing, the exit record explains the turn as it would any.
        assert_that!(
            settled(&exited(Some(0.into())), None),
            failed_by_the_record()
        );
    }
}
