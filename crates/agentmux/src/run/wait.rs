//! Waiting for a turn to settle.
//!
//! Changes when what a wait returns on changes.
//!
//! A wait returns once a turn has settled or, unless the caller wants settlement alone, once its
//! delegate has asked something the caller has neither seen nor replied to.
//! It knows a settlement by the turn's `settled.json`, never by a transcript that merely looks
//! finished: the marker is written after the final transcript, by whoever settles the turn, so a
//! waiter that finds it finds the bytes it vouches for.
//! It is read from disk on every poll rather than signalled, which works the same on every
//! platform and whether or not the turn's supervisor is still there to signal anything.
//! Where nothing is left to settle the turn — no supervisor, or one that died — the waiter settles
//! it itself, through the same [`RunStore::finalize_turn`] every other party uses.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::delegate::Vendor;
use crate::left_running::LeftRunning;
use crate::stream::Fold;
use crate::transcript::{ReplyState, Turn, turn_index_of_number, turn_number};
use crate::vendor::agy::questions as agy_questions;

use super::RunStore;
use super::error::RunError;
use super::id::RunId;
use super::records::{
    ExitRecord, InvocationRecord, SettledRecord, SettledTurn, SupervisorRecord,
    read_complete_records, read_if_present, read_json,
};
use super::settle;
use super::status::{TranscriptPage, TurnQuestion, page_of};

/// One turn of one consultation, chosen once.
///
/// A wait holds on to the turn it was asked about, so a follow-up that begins while it waits is
/// never handed out in its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRef {
    pub(super) run_id: RunId,
    #[serde(
        rename = "turn",
        serialize_with = "turn_number",
        deserialize_with = "turn_index_of_number"
    )]
    pub(super) turn_index: u32,
}

impl TurnRef {
    /// The consultation.
    #[must_use]
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// The turn's zero-based position among the consultation's turns.
    #[must_use]
    pub(crate) fn turn_index(&self) -> u32 {
        self.turn_index
    }

    /// The turn's one-based number, as the transcript's headings and its directory show it.
    #[must_use]
    pub fn turn_number(&self) -> u32 {
        self.turn_index.saturating_add(1)
    }
}

/// When a wait on several turns returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaitFor {
    /// Once every one has settled.
    #[default]
    All,
    /// Once any one has; among several settled at once, the first asked for.
    Any,
}

/// A turn to wait for, and which of its questions end the wait before it settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitTarget {
    /// The turn.
    pub turn: TurnRef,
    /// What ends the wait while the turn runs.
    pub wake_on: WakeOn,
}

/// Which questions of a running turn end a wait for it.
///
/// Never one the caller answered or declined, or one agentmux declined as it came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeOn {
    /// None: the wait ends only once the turn has settled.
    SettlementOnly,
    /// Those the caller has not replied to.
    UnrepliedQuestions,
    /// Those after the first so many, which the caller has seen.
    ///
    /// A steer that followed one is not taken for a reply here: the caller may have written it
    /// before it knew of the question.
    QuestionsAfter(u32),
}

/// What a wait returned with.
#[derive(Debug, Clone)]
pub struct Waited {
    /// The settled turns it returns, in the order they were asked for: every one under
    /// [`WaitFor::All`], and the one it returned on under [`WaitFor::Any`].
    /// When something else ended the wait, every one that had settled by then.
    pub settled: Vec<SettledTurn>,
    /// The turns that had not settled, in the order they were asked for.
    pub pending: Vec<TurnRef>,
    /// What ended the wait.
    pub ended_by: WaitEnd,
}

/// What ended a wait.
#[derive(Debug, Clone)]
pub enum WaitEnd {
    /// The turns settled, as many as were waited for.
    Settled,
    /// A turn, still running, asked something first.
    Asked(Asked),
    /// The deadline passed first.
    TimedOut,
}

/// Questions a running turn asked that its caller has neither seen nor replied to.
#[derive(Debug, Clone, Serialize)]
pub struct Asked {
    /// The turn that asked them.
    #[serde(flatten)]
    pub target: TurnRef,
    /// The questions, oldest first, numbered among every question the turn asked.
    pub delegate_questions: Vec<TurnQuestion>,
}

impl Asked {
    /// The reply target of each request that still waits for one, in the order they came.
    #[must_use]
    pub fn reply_targets(&self) -> Vec<&str> {
        let mut targets: Vec<&str> = self
            .delegate_questions
            .iter()
            .filter_map(|asked| asked.question.reply_to.as_deref())
            .collect();
        // The prompts of one request share its target, and come one after another.
        targets.dedup();
        targets
    }
}

/// How often a wait looks for a question.
///
/// Less often than for a settlement, because each look folds the turn's whole capture, and two
/// seconds are little beside the two minutes a delegate that needs an answer waits for one.
const QUESTION_POLL: Duration = Duration::from_secs(2);

/// A turn a wait looks at, and its settlement once it was found.
struct Watched<'a> {
    target: &'a WaitTarget,
    settled: Option<SettledTurn>,
}

/// First interval between looks for a settlement.
const MIN_POLL: Duration = Duration::from_millis(100);

/// Longest interval a wait backs off to, which bounds how late it returns after a settlement.
const MAX_POLL: Duration = Duration::from_millis(500);

impl RunStore {
    /// Choose the turn a wait is about: `turn`, counted from 1, or the newest turn there is now.
    ///
    /// Decided once, from which records are on disk and without taking the lock, so it never
    /// waits on another process: a turn whose launch is recorded a moment later is simply not
    /// the one chosen.
    /// No record is read, so a damaged one — in another turn, or another consultation of the
    /// same wait — stops nothing here; a turn's settlement is validated when the wait looks at
    /// that turn.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation, and
    /// [`RunError::NoSuchTurn`] when it has no turn `turn`; a turn that has not begun yet is not
    /// one to wait for.
    pub fn pin_turn(&self, run_id: &RunId, turn: Option<u32>) -> Result<TurnRef, RunError> {
        self.meta(run_id)?;
        let turns = u32::try_from(
            self.turn_dirs(run_id)
                .take_while(|(_, dir)| dir.holds_a_record())
                .count(),
        )
        .unwrap_or(u32::MAX);
        let number = turn.unwrap_or(turns);
        if number == 0 || number > turns {
            return Err(RunError::NoSuchTurn {
                run_id: run_id.clone(),
                turn: number.max(1),
                turns,
            });
        }
        Ok(TurnRef {
            run_id: run_id.clone(),
            turn_index: number - 1,
        })
    }

    /// Wait until `target` has settled, however long that takes.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when the consultation is removed underneath the wait,
    /// [`RunError::UncertainStart`] when its turn can never settle, and
    /// [`RunError::InvalidSettlement`] when its marker does not hold.
    pub async fn wait_for_settlement(&self, target: &TurnRef) -> Result<SettledTurn, RunError> {
        let mut interval = MIN_POLL;
        loop {
            if let Some(settled) = self.look_for_settlement(target)? {
                return Ok(settled);
            }
            tokio::time::sleep(interval).await;
            interval = (interval * 2).min(MAX_POLL);
        }
    }

    /// What the turn of `target` asked that ends a wait for it, while it still runs.
    ///
    /// Read without the run's lock, so a waiter never holds up a turn being settled or
    /// cancelled, nor waits on one.
    /// A turn that anything has begun to end — its stream, a settlement, an exit record or a
    /// cancellation — asks nothing here, and is looked at again after the capture is read:
    /// a cancellation chooses the length it freezes before it records it, and a question
    /// written past that length is not part of the turn.
    fn look_for_delegate_questions(
        &self,
        WaitTarget {
            turn: target,
            wake_on,
        }: &WaitTarget,
    ) -> Result<Option<Asked>, RunError> {
        if *wake_on == WakeOn::SettlementOnly {
            return Ok(None);
        }
        let dir = self.turn_dir(&target.run_id, target.turn_index);
        let ending = || dir.settled().exists() || dir.exit().exists() || dir.cancelling().exists();
        if ending() {
            return Ok(None);
        }
        let turn = self.fold_capture(target, None)?;
        if turn.outcome.is_terminal() || ending() {
            return Ok(None);
        }
        let questions: Vec<TurnQuestion> = TurnQuestion::of_turn(&turn)
            .filter(|asked| match *wake_on {
                WakeOn::SettlementOnly => false,
                WakeOn::UnrepliedQuestions => asked.is_unreplied(),
                WakeOn::QuestionsAfter(seen) => {
                    asked.question.number > seen
                        && matches!(
                            asked.question.reply,
                            ReplyState::Missing | ReplyState::Presumed
                        )
                }
            })
            .collect();
        Ok((!questions.is_empty()).then(|| Asked {
            target: target.clone(),
            delegate_questions: questions,
        }))
    }

    /// The questions a settled turn asked, from exactly the capture its settlement froze.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when the consultation has gone, and [`RunError::Io`] when
    /// the turn's records cannot be read.
    pub fn settled_questions(&self, settled: &SettledTurn) -> Result<Vec<TurnQuestion>, RunError> {
        let target = TurnRef {
            run_id: settled.run_id().clone(),
            turn_index: settled.turn_index(),
        };
        let dir = self.turn_dir(&target.run_id, target.turn_index);
        let frozen_len =
            read_json::<SettledRecord>(&dir.settled())?.map(|record| record.events_len);
        let turn = self.fold_capture(&target, frozen_len)?;
        Ok(TurnQuestion::of_turn(&turn)
            .map(|mut asked| {
                asked.question.reply_to = None;
                asked
            })
            .collect())
    }

    /// What a settled turn left running, as its transcript reports it, by the fold's own rule:
    /// nothing for a turn a caller cancelled, whose leftovers are the cancellation's doing.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when the turn's records cannot be read.
    pub fn settled_left_running(
        &self,
        settled: &SettledTurn,
    ) -> Result<Option<LeftRunning>, RunError> {
        let dir = self.turn_dir(settled.run_id(), settled.turn_index());
        let cancelled = matches!(
            read_json::<ExitRecord>(&dir.exit())?,
            Some(ExitRecord::Cancelled { .. })
        );
        settle::read_left_running(&dir, cancelled)
    }

    /// Fold one turn's capture, as far as `limit` bytes of it, with no side effect: nothing is
    /// settled, observed or published.
    fn fold_capture(&self, target: &TurnRef, limit: Option<u64>) -> Result<Turn, RunError> {
        let dir = self.turn_dir(&target.run_id, target.turn_index);
        let vendor = self.meta(&target.run_id)?.delegate.vendor();
        let question =
            read_if_present(&dir.question(), std::fs::read_to_string)?.unwrap_or_default();
        let mode = read_json::<InvocationRecord>(&dir.invocation())?
            .unwrap_or_default()
            .launch_mode;
        let (events, _) = read_complete_records(&dir.events(), limit)?;
        let supervisor = read_json::<SupervisorRecord>(&dir.supervisor())?;
        let input = settle::stream_input(&dir, mode, supervisor.as_ref())?;
        let Fold { mut turn, .. } = settle::fold_events(
            vendor,
            target.turn_index,
            &question,
            &events,
            input.as_ref(),
        );
        if vendor == Vendor::Agy
            && let Some(recorded) = read_json(&dir.agy_questions())?
        {
            agy_questions::record(&mut turn, recorded);
        }
        Ok(turn)
    }

    /// Wait until `targets` have settled, as `until` says, until one of them asks something that
    /// ends the wait for it, or until `deadline`.
    ///
    /// Each look reads the markers; a turn without one is settled here only when nothing else
    /// will — its exit is recorded or its delegate has gone, and no live supervisor is about to —
    /// so a running turn's growing capture is not folded on every look.
    /// Targets are looked at in the order given, and under [`WaitFor::Any`] the first one found
    /// settled ends the wait before any later one is looked at, so a later target's failure
    /// cannot take the place of a settlement already found.
    /// The interval backs off from a tenth of a second to half of one, so a settlement is seen
    /// within half a second whenever it happens.
    ///
    /// Questions are looked for after settlements, so one never stands in for a turn that has
    /// ended: its delegate can no longer be steered, and what it asked is in the settled
    /// transcript.
    /// The first target that asked something ends the wait, and a wait begun again finds the next.
    ///
    /// The last sleep before `deadline` ends at it, and the turns are looked at once more there,
    /// so neither a settlement nor a question that came before it is missed.
    ///
    /// # Errors
    ///
    /// As [`RunStore::wait_for_settlement`].
    pub async fn wait_for(
        &self,
        targets: &[WaitTarget],
        until: WaitFor,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Waited, RunError> {
        let mut watched: Vec<Watched<'_>> = targets
            .iter()
            .map(|target| Watched {
                target,
                settled: None,
            })
            .collect();
        let mut interval = MIN_POLL;
        let mut next_question_look = tokio::time::Instant::now();
        loop {
            let settled = self.look_for_settlements(&mut watched, until)?;
            let now = tokio::time::Instant::now();
            let timed_out = deadline.is_some_and(|deadline| now >= deadline);
            let ended_by = if settled {
                Some(WaitEnd::Settled)
            } else if timed_out || now >= next_question_look {
                next_question_look = now + QUESTION_POLL;
                self.look_for_a_question(&watched)?.map(WaitEnd::Asked)
            } else {
                None
            };
            if let Some(ended_by) = ended_by.or(timed_out.then_some(WaitEnd::TimedOut)) {
                let mut waited = Waited {
                    settled: Vec::new(),
                    pending: Vec::new(),
                    ended_by,
                };
                for entry in watched {
                    match entry.settled {
                        Some(turn) => waited.settled.push(turn),
                        None => waited.pending.push(entry.target.turn.clone()),
                    }
                }
                return Ok(waited);
            }
            let sleep = deadline.map_or(interval, |deadline| interval.min(deadline - now));
            tokio::time::sleep(sleep).await;
            interval = (interval * 2).min(MAX_POLL);
        }
    }

    /// Look at each turn that had not settled, and say whether as many have as `until` asks.
    fn look_for_settlements(
        &self,
        watched: &mut [Watched<'_>],
        until: WaitFor,
    ) -> Result<bool, RunError> {
        let mut all = true;
        for entry in watched {
            if entry.settled.is_none() {
                entry.settled = self.look_for_settlement(&entry.target.turn)?;
            }
            all &= entry.settled.is_some();
            if entry.settled.is_some() && until == WaitFor::Any {
                return Ok(true);
            }
        }
        Ok(all)
    }

    /// The questions of the first running turn that has any to end the wait.
    fn look_for_a_question(&self, watched: &[Watched<'_>]) -> Result<Option<Asked>, RunError> {
        for entry in watched.iter().filter(|entry| entry.settled.is_none()) {
            let asked = self.look_for_delegate_questions(entry.target)?;
            if asked.is_some() {
                return Ok(asked);
            }
        }
        Ok(None)
    }

    /// The turn's settlement if it has one now, settling it first when nothing else will.
    ///
    /// One attempt, which never waits for the run's lock: while another process holds it, the
    /// turn is not settled yet as far as this look can tell, and the next look tries again.
    fn look_for_settlement(&self, target: &TurnRef) -> Result<Option<SettledTurn>, RunError> {
        let settled = self.read_settled(&target.run_id, target.turn_index)?;
        if settled.as_ref().is_some_and(SettledTurn::is_published) {
            return Ok(settled);
        }
        let files = self.read_turn_files(
            &target.run_id,
            target.turn_index,
            self.turn_dir(&target.run_id, target.turn_index),
        )?;
        // A marker whose transcript is missing is settled already and only needs it written
        // again; otherwise a live supervisor settles its own turn, with the exit status only it
        // holds.
        // That holds between its writing the exit and the marker too: a waiter that may not write
        // the store, such as one in Codex's sandbox, could only fail there.
        let left_to_this_waiter = settled.is_some()
            || (!self.supervisor_will_settle(&files)
                && (files.exit.is_some()
                    || files
                        .launch
                        .as_ref()
                        .is_none_or(|record| self.child_has_gone(record.launched))));
        if left_to_this_waiter {
            self.try_finalize_turn(&target.run_id, target.turn_index)
        } else {
            Ok(None)
        }
    }
}

impl SettledTurn {
    /// Whether the published transcript still holds everything this settlement commits.
    ///
    /// It is a cache a fold writes again, so one that has gone or been cut short is repaired by
    /// finalizing the turn, which keeps the marker; [`SettledTurn::page`] refuses it.
    #[must_use]
    pub fn is_published(&self) -> bool {
        std::fs::metadata(self.transcript_path())
            .is_ok_and(|metadata| metadata.len() >= self.transcript_end())
    }

    /// A page of the transcript a settlement vouches for, which ends where the settled turn does
    /// however much a later turn has appended since.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when the transcript cannot be read, and
    /// [`RunError::InvalidSettlement`] when it no longer holds what the settlement committed.
    pub fn page(&self, offset: u64, max_bytes: usize) -> Result<TranscriptPage, RunError> {
        let path = self.transcript_path();
        let mut bytes = std::fs::read(path).map_err(RunError::io(format!(
            "reading the transcript at {}",
            path.display()
        )))?;
        let end = usize::try_from(self.transcript_end()).unwrap_or(usize::MAX);
        let invalid = |reason: &str| RunError::InvalidSettlement {
            path: self.marker_path().to_path_buf(),
            reason: reason.to_owned(),
        };
        if bytes.len() < end {
            return Err(invalid("the transcript is shorter than it commits"));
        }
        bytes.truncate(end);
        let text = String::from_utf8(bytes)
            .map_err(|_| invalid("the transcript does not end where it commits on a character"))?;
        Ok(page_of(&text, offset, max_bytes))
    }
}
