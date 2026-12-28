//! What a caller is told about a consultation.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::records::ForkOrigin;
use crate::accounting::{Accounting, Tokens, Totals};
use crate::delegate::{Billing, Delegate, Effort, Isolation, ModelId, Vendor};
use crate::left_running::LeftRunning;
use crate::transcript::{
    Activity, AskedQuestion, EarlierFailure, Outcome, TurnState, UnrecognisedEvents, UsageWindow,
};

use super::id::RunId;
use super::label::RunLabel;

/// One reading of a consultation for clients that render their own transcript.
#[derive(Debug, Clone, Serialize)]
pub struct ConsultationSnapshot {
    /// State and available actions.
    pub status: RunStatus,
    /// Vendor-neutral turns and messages in transcript order.
    pub transcript: crate::transcript::Transcript,
    /// The newest reply still streaming, which has not joined the published transcript.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streaming_reply: Option<String>,
}

/// A consultation as a caller sees it.
///
/// Serialises as the machine-readable form both front ends print, so a field added here reaches
/// `--json` without anyone remembering to copy it.
#[derive(Debug, Clone, Serialize)]
pub struct RunStatus {
    /// The consultation's id.
    pub run_id: RunId,
    /// What the consultation is for now: the label its newest turn was given, or else the latest
    /// one an earlier turn was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<RunLabel>,
    /// Who is being consulted, as its newest turn ran: the isolation and permissions a follow-up
    /// keeps unless it changes them.
    pub delegate: Delegate,
    /// The directory the delegate is reading the project from.
    ///
    /// Reported because getting it wrong is silent: a delegate pointed at the wrong worktree
    /// returns a confident review of code that was never under review.
    pub cwd: PathBuf,
    /// `running`, `completed`, `failed` or `cancelled`, with the detail of a failure.
    pub outcome: Outcome,
    /// What the delegate's CLI says it is busy with instead of the answer, while the newest turn
    /// runs.
    ///
    /// A turn agentmux itself is going to resume is not this but [`Self::auto_resume`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    /// When `start` was called.
    pub created_at: DateTime<Utc>,
    /// How long the consultation has been going, or how long it took.
    #[serde(rename = "elapsed_seconds", serialize_with = "whole_seconds")]
    pub elapsed: Duration,
    /// How many turns the consultation has.
    pub turns: u32,
    /// How many messages the transcript holds across every turn.
    ///
    /// Counts hook injections and agentmux's own notes alongside the delegate's replies, because
    /// a caller polling this wants to know that *something* arrived.
    pub message_count: usize,
    /// The run total across all turns, in tokens, every prompt token counted in `input_tokens`.
    ///
    /// Derived from the vendors' reports by [`Accounting`], so a running total is counted once
    /// rather than once per turn that reported it.
    pub usage: Tokens,
    /// The run total across all turns, in US dollars at list price, where the vendor reports a
    /// price agentmux can attribute.
    pub cost_usd: Option<f64>,
    /// What each turn, or each run of turns a running total covered, spent, and which turns
    /// reported nothing.
    pub spend: Accounting,
    /// The model identifier the vendor reported running, where it reported one.
    ///
    /// Kept beside the requested identifier rather than replacing it: a vendor may expand an alias
    /// into a full identifier, and a caller comparing two consultations needs to see which of the
    /// two it is looking at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    /// The model the caller named, when this machine's configuration rewrote it to another.
    ///
    /// `delegate` names the model that ran.
    /// Reported so that a caller which pinned a model and reads another back can see that a rule
    /// of its own machine moved it, rather than reading it as a pin agentmux ignored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewritten_from: Option<ModelId>,
    /// The directory the delegate CLI saves its sessions in, when agentmux could not write to it
    /// as the newest turn was launched, which means the delegate could not save its session either.
    ///
    /// Carried so every reader says it: the answer is unaffected, but no follow-up can resume the
    /// consultation, which is also why `resumable` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsaved_session_store: Option<PathBuf>,
    /// What the delegate CLI wrote to stderr, when the newest turn failed and its failure detail
    /// does not already quote it.
    ///
    /// A CLI often explains a refusal only there: a resume that finds no saved conversation says so
    /// on stderr and hands the stream nothing but a bare error.
    /// A failure its exit record settled already quotes the stderr tail that record froze, so the
    /// stderr is quoted here only when no exit record settled the failure, and never twice.
    /// This is a snapshot kept outside the append-only transcript, so reading a file that may
    /// still grow moves nothing already published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegate_stderr: Option<String>,
    /// Event types the parser met but does not model.
    pub unrecognised: UnrecognisedEvents,
    /// What it means that a hook reopened a finished turn, when one did.
    ///
    /// Decided here rather than by each front end, because the same event means opposite things
    /// depending on what the run loaded and every reader has to say the same thing about it.
    pub hook_reopening: Option<HookReopening>,
    /// Every turn before the newest that failed, oldest first.
    ///
    /// Without this a follow-up onto a failed turn would report the consultation as `completed`
    /// and leave the failure visible only deep inside the transcript body.
    /// Kept apart from [`RunStatus::outcome`], which describes the newest turn alone.
    pub earlier_failures: Vec<EarlierFailure>,
    /// Every question the delegate asked the caller, across every turn, oldest first.
    ///
    /// A question stays listed whatever follows it, because agentmux cannot tell whether a later
    /// steer or follow-up answered it: the delegate went on without an answer either way.
    pub delegate_questions: Vec<TurnQuestion>,
    /// How many of [`Self::delegate_questions`] the caller has not replied to: those no message
    /// of the caller's has followed, and those of a request that still waits for its own reply.
    ///
    /// The caller's last message is the newest steer the capture recorded or follow-up the caller
    /// started, whichever came later; an automatic resume or a hook is not the caller.
    /// The questions before it may have been answered by it, and the rest cannot have been.
    /// One agentmux declined as it came was never the caller's to answer, and is not counted.
    pub unreplied_delegate_questions: usize,
    /// What each turn that left processes running when it ended left, oldest first.
    ///
    /// Work in those processes may be incomplete, which nothing the delegate said tells.
    pub left_running: Vec<TurnLeftRunning>,
    /// What each account of this vendor had left, when the consultation was rate limited.
    ///
    /// Empty for every other outcome: probing costs a process, and the answer is only actionable
    /// when the caller has just been refused.
    pub quota: Vec<crate::quota::AccountQuota>,
    /// The most recent usage window the delegate reported, when it reported one.
    ///
    /// Carried out of the transcript because the right response to a rate limit depends on how
    /// long the window has left, and a caller should not have to read the transcript body to find
    /// a timestamp the stream already gave up.
    pub usage_window: Option<UsageWindow>,
    /// Whether any turn asked to continue a session and silently opened a new one instead.
    pub broke_continuity: bool,
    /// Whether codex sent app-server messages the generated protocol could not read, which
    /// running the consultation over `codex exec` gets round.
    #[serde(rename = "undecoded_messages")]
    pub has_undecoded_app_server_messages: bool,
    /// Where the rendered transcript is written.
    pub transcript_path: PathBuf,
    /// Where the delegate's raw event stream for the newest turn is written.
    pub events_path: PathBuf,
    /// Where the delegate's stderr for the newest turn is written.
    pub stderr_path: PathBuf,
    /// The size of the rendered transcript, which is also the cursor a `tail` would end at.
    pub transcript_bytes: u64,
    /// Whether a follow-up with the consultation's own settings would be accepted: the delegate
    /// announced a resumable session, the machine file loads and admits the consultation's
    /// permissions and environment, and the vendor still holds the session.
    pub resumable: bool,
    /// Why a follow-up of the session the delegate announced, with the consultation's own
    /// settings, would be refused, such as a machine file that no longer loads; `None` when it
    /// would be accepted or there is no such session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up_refused: Option<String>,
    /// Whether `steer` can reach the newest turn: it is running and takes input now, as a Codex
    /// turn over `codex app-server` does, and a Claude turn until it has reported its result.
    pub steerable: bool,
    /// Whether this turn offers steering that cannot open another native prompt.
    pub strictly_steerable: bool,
    /// Follow-ups waiting to start separate turns.
    #[serde(skip_serializing_if = "super::FollowUpQueue::is_empty")]
    pub follow_up_queue: super::FollowUpQueue,
    /// The pricing the newest turn was launched on, or `None` for a turn recorded before agentmux
    /// kept it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// Whether the newest turn's settlement is committed: its transcript is published and final,
    /// and `wait` returns it.
    ///
    /// Apart from [`RunStatus::outcome`], which says what the stream reported: a turn whose
    /// stream has ended settles once its delegate has gone, a moment later.
    pub settled: bool,
    /// What agentmux does about the newest turn having failed, when it does anything: resume it
    /// automatically, or say why it no longer will.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_resume: Option<super::AutoResume>,
    /// How many of the newest turns in a row a content filter refused.
    ///
    /// From [`super::CONTENT_FLAGGED_STREAK`] on, the session's own context is what trips the
    /// filter, and the way forward is [`super::RunStore::continue_fresh`] rather than a rephrased
    /// follow-up.
    pub content_flagged_in_a_row: u32,
    /// The MCP servers it was given, by their names in the machine file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    /// The consultation this one continues in a fresh session, when it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continues: Option<RunId>,
    /// What this consultation's session began as a fork of, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkOrigin>,
    /// The consultation that continued this one in a fresh session, the most recent when there
    /// were several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continued_by: Option<RunId>,
}

pub(super) fn whole_seconds<S: serde::Serializer>(
    duration: &Duration,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(duration.as_secs())
}

impl RunStatus {
    /// Whether nothing more can arrive.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.outcome.is_terminal()
    }

    /// Whether the way forward is a fresh session: the newest turn has settled, nothing has
    /// continued the consultation yet, and a content filter refused enough turns in a row that
    /// the session's own context is what it refuses.
    #[must_use]
    pub fn suggests_continue_fresh(&self) -> bool {
        self.settled
            && self.continued_by.is_none()
            && self.content_flagged_in_a_row >= super::CONTENT_FLAGGED_STREAK
    }
}

/// A question the delegate asked, with the turn it asked it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnQuestion {
    /// The turn's number, counted from 1.
    pub turn: u32,
    /// The question.
    #[serde(flatten)]
    pub question: AskedQuestion,
    /// Whether it was the caller's to answer and got no reply.
    #[serde(skip)]
    pub unreplied: bool,
}

impl TurnQuestion {
    /// The questions every turn in `turns` asked, oldest first.
    pub(crate) fn of_turns(turns: &[crate::transcript::Turn]) -> Vec<Self> {
        let mut questions: Vec<Self> = Vec::new();
        for turn in turns {
            // A follow-up is the caller's message, and so is a steer; either replies to every
            // turn before its own.
            let followed_up = turn.index > 0 && turn.auto_resume.is_none();
            if followed_up || turn.questions_before_last_steer.is_some() {
                for question in &mut questions {
                    question.unreplied = false;
                }
            }
            questions.extend(Self::of_turn(turn));
        }
        questions
    }

    /// How many of `questions` were the caller's to answer and got no reply.
    pub(crate) fn count_unreplied(questions: &[Self]) -> usize {
        questions.iter().filter(|asked| asked.unreplied).count()
    }

    /// The questions one turn asked.
    pub(crate) fn of_turn(turn: &crate::transcript::Turn) -> impl Iterator<Item = Self> + '_ {
        turn.delegate_questions.iter().map(|question| {
            let unreplied = turn.is_unreplied(question);
            let mut question = question.clone();
            if turn.outcome.is_terminal() {
                question.reply_to = None;
            }
            Self {
                turn: turn.index.saturating_add(1),
                question,
                unreplied,
            }
        })
    }
}

/// What one turn left running when it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnLeftRunning {
    /// The turn's number, counted from 1.
    pub turn: u32,
    /// What it left running, and what became of each process.
    #[serde(flatten)]
    pub report: LeftRunning,
}

impl TurnLeftRunning {
    /// The reports of every turn in `turns` that has one, oldest first.
    pub(super) fn of_turns(turns: &[crate::transcript::Turn]) -> Vec<Self> {
        turns
            .iter()
            .filter_map(|turn| {
                turn.left_running.clone().map(|report| Self {
                    turn: turn.index.saturating_add(1),
                    report,
                })
            })
            .collect()
    }
}

/// What it means that a hook reopened a finished turn.
///
/// Ordered by how alarming it is, so the most alarming of several turns' readings is their
/// maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookReopening {
    /// The run inherited the account's settings, so a hook is a documented consequence of what
    /// the caller asked for.
    Expected,
    /// The run loaded no settings, so no hook should have been able to reach it, and the whole
    /// transcript is suspect.
    Unexpected,
}

impl HookReopening {
    /// What the reopenings in `turns` mean, each judged by its own turn's isolation, or by
    /// `recorded`, the consultation's, for a turn that predates agentmux keeping it per turn.
    ///
    /// One reopening of a turn that loaded no settings is alarming whatever the others were, so
    /// it decides.
    pub(super) fn of_turns(
        turns: &[crate::transcript::Turn],
        recorded: Option<Isolation>,
    ) -> Option<Self> {
        turns
            .iter()
            .filter(|turn| turn.was_reopened_by_hook())
            .filter_map(|turn| Self::of(true, turn.isolation.or(recorded)))
            .max()
    }

    /// What a reopening means for a run with this isolation, when one happened.
    fn of(reopened: bool, isolation: Option<Isolation>) -> Option<Self> {
        if !reopened {
            return None;
        }
        Some(match isolation {
            Some(Isolation::Inherit) => Self::Expected,
            // `None` means the run predates isolation being recorded, so the safe reading is the
            // alarming one: it is written out rather than wildcarded so a third mode cannot land
            // here by default.
            None | Some(Isolation::Isolated) => Self::Unexpected,
        })
    }
}

/// One line about a consultation, for `list`.
///
/// Carries what a caller watching many consultations needs from one call: what each is for, where
/// it reads, what it runs, how its newest turn stands and when it last did anything.
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    /// The consultation's id.
    pub run_id: RunId,
    /// What the consultation is for now, as [`RunStatus::label`] says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<RunLabel>,
    /// A one-line description of the delegate.
    pub delegate: String,
    /// Which CLI the consultation runs.
    pub vendor: Vendor,
    /// The model its newest turn ran.
    pub model: ModelId,
    /// The effort its newest turn ran at, or `None` for the CLI's own default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The directory the delegate reads the project from.
    pub cwd: PathBuf,
    /// How the consultation stands: the newest turn's outcome, with the failure's kind.
    pub outcome: Outcome,
    /// The newest write to any of the consultation's capture files, or `None` before one was
    /// written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<DateTime<Utc>>,
    /// How many turns the consultation has, which is also the newest turn's number.
    pub turns: u32,
    /// How many questions the delegate asked the caller, across every turn, as
    /// [`RunStatus::delegate_questions`] lists them.
    pub delegate_questions: usize,
    /// How many of them the caller has not replied to, as
    /// [`RunStatus::unreplied_delegate_questions`] counts them.
    pub unreplied_delegate_questions: usize,
    /// When `start` was called.
    pub created_at: DateTime<Utc>,
    /// The first line of the question, truncated.
    pub question: String,
    /// The pricing the newest turn was launched on, or `None` for one recorded before agentmux
    /// kept it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// The run totals across all turns, as [`RunStatus::usage`] and [`RunStatus::cost_usd`]
    /// count them, and whether each is all that was spent.
    #[serde(flatten)]
    pub totals: Totals,
}

/// Which consultations `list` shows.
///
/// The default shows every one.
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    /// Only consultations whose current label holds this text, ignoring case.
    pub label: Option<String>,
    /// Only consultations whose newest turn stands so.
    pub state: Option<TurnState>,
    /// Only consultations created at or after this instant.
    ///
    /// The consultation's creation, not when its turns spent anything: a consultation started
    /// before it and followed up since is not listed.
    pub since: Option<DateTime<Utc>>,
}

impl ListFilter {
    /// Whether the filter can leave a consultation out, so an empty listing says why.
    #[must_use]
    pub fn filters(&self) -> bool {
        self.label.is_some() || self.state.is_some() || self.since.is_some()
    }
}

/// A `since` for [`ListFilter`] that is not an RFC 3339 instant.
#[derive(Debug, thiserror::Error)]
#[error(
    "`{text}` is not an RFC 3339 instant; write one such as `2026-10-31T16:00:00Z` or \
     `2026-10-31T16:00:00+01:00`"
)]
pub struct InvalidSince {
    text: String,
    #[source]
    source: chrono::ParseError,
}

/// Read the instant a [`ListFilter::since`] is given as, an RFC 3339 timestamp with its offset.
///
/// # Errors
///
/// Returns [`InvalidSince`], naming the expected format, when `text` is not one.
pub fn parse_since(text: &str) -> Result<DateTime<Utc>, InvalidSince> {
    DateTime::parse_from_rfc3339(text.trim())
        .map(|instant| instant.with_timezone(&Utc))
        .map_err(|source| InvalidSince {
            text: text.to_owned(),
            source,
        })
}

/// A slice of the rendered transcript.
#[derive(Debug, Clone)]
pub struct TranscriptPage {
    /// The text, from `offset`.
    pub text: String,
    /// Where this slice started.
    pub offset: u64,
    /// Where the next slice starts.
    /// Pass it back as the next `offset` or `cursor`.
    pub next_offset: u64,
    /// Total size of the rendered transcript right now.
    pub total_bytes: u64,
    /// Whether `next_offset` has reached the end of what exists so far.
    pub at_end: bool,
}

/// One line naming the delegate, and the model that was asked for when another one ran.
///
/// The one phrasing of a rewrite, so the transcript header, `list` and every front end say the
/// same thing about it.
/// A consultation whose model was rewritten is otherwise indistinguishable from one that asked
/// for the rewritten model outright, and the two are worth different amounts to a reader working
/// out why an answer looks the way it does.
#[must_use]
pub fn describe_delegate(delegate: &Delegate, rewritten_from: Option<&ModelId>) -> String {
    let summary = delegate.summary();
    match rewritten_from {
        Some(asked) => format!("{summary} (asked for {asked})"),
        None => summary,
    }
}

pub(crate) fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        return line.to_owned();
    }
    let cut: String = line.chars().take(max).collect();
    format!("{cut}…")
}

/// How much of a failed turn's stderr a status carries.
///
/// Half of what an exit record keeps: a status is read on every poll and shown inline, the few
/// lines a CLI explains a refusal in fit, and the whole file is named beside it.
pub(super) const STATUS_STDERR_TAIL: usize = 1000;

/// Slice a render by byte offset without ever splitting a character.
pub(super) fn page_of(full: &str, offset: u64, max_bytes: usize) -> TranscriptPage {
    let total = u64::try_from(full.len()).unwrap_or(u64::MAX);
    let start = usize::try_from(offset.min(total)).unwrap_or(usize::MAX);
    // Never split a UTF-8 character: walk back to a boundary, then forward for the end.
    let start = full.floor_char_boundary(start);
    let mut end = full.floor_char_boundary(start.saturating_add(max_bytes).min(full.len()));
    if end <= start && start < full.len() {
        // `max_bytes` was smaller than the next character — every turn heading contains an em
        // dash, so this is reachable with an accepted page size.
        // Returning an empty page would leave the cursor where it was and a polling caller
        // would spin forever, so emit one whole character instead.
        end = full.ceil_char_boundary(start.saturating_add(1));
    }
    let text = full.get(start..end).unwrap_or_default().to_owned();
    let next = u64::try_from(end).unwrap_or(total);
    TranscriptPage {
        text,
        offset: u64::try_from(start).unwrap_or(offset),
        next_offset: next,
        total_bytes: total,
        at_end: next >= total,
    }
}

/// The last `max_bytes` of a render, never starting inside a character.
pub(super) fn last_page_of(full: &str, max_bytes: usize) -> TranscriptPage {
    // Rounded forward rather than back, so the page never holds more than `max_bytes`.
    let start = full.ceil_char_boundary(full.len().saturating_sub(max_bytes));
    page_of(full, u64::try_from(start).unwrap_or(u64::MAX), max_bytes)
}

/// How long a consultation has been going, or how long it took.
///
/// A finished consultation's clock stops at the last write to a capture file rather than at now,
/// so a run collected an hour after it finished does not report a one-hour duration.
pub(super) fn elapsed_since(
    created_at: DateTime<Utc>,
    outcome: &Outcome,
    last_activity: Option<SystemTime>,
) -> Duration {
    let end = if outcome.is_terminal() {
        last_activity.map_or_else(Utc::now, DateTime::<Utc>::from)
    } else {
        Utc::now()
    };
    end.signed_duration_since(created_at)
        .to_std()
        .unwrap_or_default()
}
