//! How a tool's answer reaches the calling agent.
//!
//! Changes when the tool output text changes.
//!
//! The reader is another language model, mid-task, that will act on this text without re-reading
//! any documentation.
//! Three rules follow from that:
//!
//! - **Header first.**
//!   A host that truncates a long result truncates the end, so the run id, the state and the
//!   paging cursor go at the top where truncation cannot reach them.
//! - **Warnings above the content.**
//!   Anything that changes how the transcript must be read — a reopened turn, an unrecognised
//!   event — is useless underneath the thing it is about.
//! - **Say what to call next, with the arguments filled in.**
//!   A caller that has to derive the next call is a caller that will guess.
//!
//! There is deliberately no `answer`, `final_message` or `summary` anywhere in this module.
//! That absence is the product, and [`crate`]'s tests guard it.

use std::borrow::Cow;
use std::fmt::Write as _;

use agentmux::config::ModelRules;
use agentmux::delegate::Delegate;
use agentmux::left_running::LeftRunning;
use agentmux::quota::{AccountQuota, Observation};
use agentmux::report::{
    self, Warning, auto_resume_line, delegate_line, duration, earlier_failures_line, outcome_line,
    quota_block, quota_report, summarise,
};
use agentmux::run::{
    Asked, AutoResume, HookReopening, Meta, QuotaReport, RunLabel, RunStatus, RunSummary,
    SettledTurn, TranscriptPage, TurnLeftRunning, TurnQuestion, describe_delegate,
};
use agentmux::transcript::{
    FailureKind, Outcome, ResumeReason, UsageWindow, describe_unsaved_session_store,
};
use chrono::Utc;

use crate::tools::MAX_WAIT_SECONDS;

/// Which tool is speaking, so the paging advice in the header names that tool rather than another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// A result that carries no transcript text.
    State,
    /// `result`, which pages the whole transcript from an offset.
    Result,
    /// `tail`, which follows the end of a growing transcript from a cursor.
    Tail,
}

/// The header every tool result opens with.
///
/// `page` is present when the result carries transcript bytes, so the caller can see what it has
/// and what remains.
#[must_use]
pub fn header(status: &RunStatus, caller: Caller, page: Option<&TranscriptPage>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "run_id:     {}", status.run_id);
    if let Some(label) = &status.label {
        let _ = writeln!(out, "label:      {label}");
    }
    if let Some(continued_by) = &status.continued_by {
        let _ = writeln!(
            out,
            "continued:  in {continued_by}, a fresh session; follow that consultation instead"
        );
    }
    if let Some(continues) = &status.continues {
        let _ = writeln!(
            out,
            "continues:  {continues}, whose session could not go on; its transcript is in the brief"
        );
    }
    if let Some(from) = &status.forked_from {
        let _ = writeln!(
            out,
            "forked:     from {} after turn {}, everything until then in its session",
            from.run_id(),
            from.turn_number()
        );
    }
    let _ = writeln!(out, "state:      {}", outcome_line(&status.outcome));
    if !status.earlier_failures.is_empty() {
        // On a line of its own, beside the state rather than inside it: the state reports the
        // newest turn, and without this a follow-up onto a failed turn would present the
        // consultation as completed and leave the failure buried in the body.
        let _ = writeln!(
            out,
            "earlier:    {} — see the transcript",
            earlier_failures_line(&status.earlier_failures),
        );
    }
    let _ = indoc::writedoc! {out, "
        delegate:   {delegate}
        reading:    {reading}
        progress:   {elapsed} elapsed · {turns} turn(s) · {messages} message(s)",
        delegate = delegate_line(status),
        reading = status.cwd.display(),
        elapsed = duration(status.elapsed),
        turns = status.turns,
        messages = status.message_count,
    };
    out.push('\n');
    if let Some(activity) = &status.activity {
        let _ = writeln!(out, "activity:   {}", report::activity_line(activity));
    }
    let _ = write!(out, "usage:      {}", report::usage_line(status));
    for line in report::spend_lines(status) {
        out.push('\n');
        let _ = write!(out, "            {line}");
    }
    if status.steerable {
        let _ = write!(
            out,
            "\nsteerable:  yes — `steer` adds an instruction to the running turn"
        );
    }
    if status.strictly_steerable {
        let _ = write!(
            out,
            "\nstrictly steerable: yes — pass turn={}",
            status.turns
        );
    }
    for line in report::follow_up_queue_lines(&status.follow_up_queue) {
        let _ = write!(out, "\n{line}");
    }
    let _ = writeln!(out, "\ntranscript: {}", status.transcript_path.display());

    match page {
        Some(page) if page.at_end => {
            let _ = writeln!(
                out,
                "bytes:      {}-{} of {}",
                page.offset, page.next_offset, page.total_bytes
            );
        }
        Some(page) => {
            let follow_on = match caller {
                Caller::Tail => "call tail again with cursor",
                Caller::State | Caller::Result => "call result with offset",
            };
            let _ = writeln!(
                out,
                "bytes:      {}-{} of {} — more follows; {follow_on} {}",
                page.offset, page.next_offset, page.total_bytes, page.next_offset,
            );
        }
        None => {
            let _ = writeln!(out, "bytes:      {} so far", status.transcript_bytes);
        }
    }
    out.push_str(&warnings(status));
    out
}

/// Warnings and disclosures that change how the transcript must be read.
#[must_use]
pub fn warnings(status: &RunStatus) -> String {
    let mut out = String::new();
    for warning in status.warnings() {
        match warning {
            Warning::Failed {
                kind,
                detail,
                stderr,
            } => {
                let _ = indoc::writedoc!(
                    out,
                    "
                    warning:    this consultation failed ({}), and the failure did not discard the work.
                                {} message(s) arrived before it and are all in the transcript below.
                                {}
                                The delegate said: {}
                    ",
                    kind.label(),
                    status.message_count,
                    failure_advice(status, kind),
                    summarise(detail, 600),
                );
                if let Some(stderr) = stderr {
                    // Where a CLI explains what its stream only calls an error.
                    let _ = writeln!(
                        out,
                        "\x20           Its CLI wrote to stderr: {}",
                        summarise(stderr, 600)
                    );
                }
                // The alternatives, where the failure itself made them worth fetching.
                for line in quota_block(&status.quota, &status.delegate) {
                    let _ = writeln!(out, "\x20           {line}");
                }
            }
            // Both said elsewhere: an automatic resume as the failure's advice above, in the place
            // of what the caller should do, and earlier failures on the header's own `earlier:`
            // line, beside the state they must not be read as.
            Warning::AutoResume(_) | Warning::EarlierFailures(_) => {}
            Warning::Asked {
                questions,
                replied,
                steerable,
                resumable,
            } => out.push_str(&status_asked_warning(
                questions, replied, steerable, resumable,
            )),
            Warning::LeftRunning(left_running) => out.push_str(&left_running_warning(left_running)),
            Warning::SessionNotSaved { store } => out.push_str(&session_not_saved_warning(store)),
            Warning::FollowUpRefused { reason } => out.push_str(&follow_up_refused_warning(reason)),
            Warning::BrokeContinuity => out.push_str(indoc::indoc! {"
                warning:    a follow-up did not resume the earlier session.
                            The delegate CLI accepted the resume and silently started a new
                            conversation, so that turn answered with no memory of the earlier
                            ones. Read it as a fresh consultation, and restate the brief if the
                            answer looks context-free.
            "}),
            Warning::HookReopened(HookReopening::Expected) => out.push_str(indoc::indoc! {"
                note:       a hook in the account's settings reopened a finished turn, which is
                            expected because this run inherited them. The answer is above the
                            injection, which is marked in the transcript.
            "}),
            Warning::HookReopened(HookReopening::Unexpected) => out.push_str(indoc::indoc! {"
                warning:    a hook reopened a finished turn even though this run loaded no
                            settings. That should not be possible: treat this transcript as
                            untrusted, and re-run with `ignore_user_config: true` set
                            explicitly. The last thing the delegate said is NOT the answer —
                            the answer is above the injection.
            "}),
            Warning::Unrecognised {
                total,
                summary,
                events_path,
                has_undecoded_app_server_messages,
            } => {
                let _ = indoc::writedoc!(
                    out,
                    "
                    warning:    agentmux did not recognise {total} event(s) from the delegate CLI ({summary}).
                                The CLI may have changed its output format and this transcript may be
                                missing content. The raw stream is at {}.
                    ",
                    events_path.display(),
                );
                if has_undecoded_app_server_messages {
                    let _ = writeln!(
                        out,
                        "            codex sent messages agentmux could not read: {}.",
                        agentmux::appserver::EXEC_FALLBACK_HINT
                    );
                }
            }
            Warning::InstructionFiles { cwd } => {
                let _ = write!(
                    out,
                    "note:       a Claude delegate also reads any CLAUDE.md or AGENTS.md it finds at or \n\
                     \x20           above {}. Those become part of its prompt and you did not write them.\n",
                    cwd.display(),
                );
            }
        }
    }
    out
}

/// How a reply to the delegate's questions can reach it, as far as the result can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyPath {
    /// The turn is running and takes a steer.
    Steer,
    /// The turn has ended and the consultation takes a follow-up.
    FollowUp,
    /// The turn has ended, and whether a follow-up is possible is for `status` to say: a settled
    /// turn alone does not tell, because a cancellation or a newer turn rules one out.
    FollowUpIfResumable,
    /// Nothing can reach the delegate now.
    Nowhere,
}

impl ReplyPath {
    /// The way a status says a reply can go: the running turn first, then a follow-up.
    fn of(steerable: bool, resumable: bool) -> Self {
        if steerable {
            Self::Steer
        } else if resumable {
            Self::FollowUp
        } else {
            Self::Nowhere
        }
    }
}

/// The status warning for a session the delegate could not save in `store`.
fn session_not_saved_warning(store: &std::path::Path) -> String {
    indoc::formatdoc! {"
        warning:    this consultation cannot be followed up: {fact}.
                    Launching from an agent's sandboxed shell does that, because the delegate
                    inherits the sandbox. The answer is unaffected; for a follow-up, start a
                    new consultation through the agentmux MCP server, which runs outside the
                    sandbox.
        ",
        fact = describe_unsaved_session_store(store),
    }
}

/// The status warning for a follow-up that would be refused for `reason`.
fn follow_up_refused_warning(reason: &str) -> String {
    format!(
        "warning:    a follow-up with the consultation's own settings would be refused: {reason}\n"
    )
}

/// The `asked:` block of a status, which summarises the questions and names the way a reply can
/// go.
fn status_asked_warning(
    questions: &[TurnQuestion],
    replied: usize,
    steerable: bool,
    resumable: bool,
) -> String {
    // Once a caller message followed every question, advising a reply would only invite a second.
    let reply = if replied < questions.len() {
        ReplyPath::of(steerable, resumable)
    } else {
        ReplyPath::Nowhere
    };
    asked_warning(questions, reply, QuestionDetail::Summary { replied })
}

/// How much of each question an `asked:` block shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuestionDetail {
    /// Every question, whole, for a result that hands them over.
    Full,
    /// The newest few, clipped, for a header a caller may poll, saying which of the oldest
    /// `replied` a caller message followed.
    Summary { replied: usize },
}

/// The warning that the delegate asked questions, and how a reply reaches it.
///
fn asked_warning(questions: &[TurnQuestion], reply: ReplyPath, detail: QuestionDetail) -> String {
    let has_target = questions
        .iter()
        .any(|asked| asked.question.reply_to.is_some());
    let reply = match reply {
        _ if has_target => {
            "Use `steer` with the reply_to target and one answer per prompt. Omit the answers to decline."
        }
        ReplyPath::Steer => {
            "Reply with `steer` while the turn runs; the delegate reads it before its next model \
             call."
        }
        ReplyPath::FollowUp => {
            "The turn has ended; reply with `follow_up` if an answer still matters."
        }
        ReplyPath::FollowUpIfResumable => {
            "The turn has ended; only a `follow_up` can reply now, where `status` reports the \
             consultation resumable."
        }
        // Nothing to recommend: whatever else status warns of, such as a refused follow-up, says
        // what a reply would take.
        ReplyPath::Nowhere => "",
    };
    let mut out = format!(
        "asked:      the delegate asked {} question(s)\n",
        questions.len()
    );
    if !reply.is_empty() {
        let _ = writeln!(out, "            {reply}");
    }
    let lines = match detail {
        QuestionDetail::Full => report::asked_lines(questions),
        QuestionDetail::Summary { replied } => report::asked_summary_lines(questions, replied),
    };
    for line in lines {
        let _ = writeln!(out, "            {line}");
    }
    out
}

/// The warning that a turn left processes running, which the caller must not take as still
/// working.
fn left_running_warning(left_running: &TurnLeftRunning) -> String {
    indoc::formatdoc! {"
        warning:    {line}.
                    The transcript names them at the end of that turn: do not rely on work the
                    delegate left running there having finished.
        ",
        line = report::left_running_line(left_running),
    }
}

/// What a caller should do about the newest turn's failure, or what agentmux is doing about it in
/// the caller's place.
fn failure_advice(status: &RunStatus, kind: FailureKind) -> Cow<'static, str> {
    if status.suggests_continue_fresh() {
        return Cow::Owned(format!(
            "A content filter refused the last {} turns in a row, which suggests this session's \
             own context is what it refuses, so another rephrased follow-up is likely to be \
             refused too. `continue_fresh` starts a new consultation that reads this transcript \
             and the working tree, and carries on.",
            status.content_flagged_in_a_row
        ));
    }
    let advice = recovery_advice(
        kind,
        status.exhausted_window(),
        &status.quota,
        status.delegate.vendor(),
        status.delegate.account.alias(),
    );
    match &status.auto_resume {
        Some(resume) => Cow::Owned(auto_resume_advice(resume, &advice)),
        None => advice,
    }
}

/// What a caller should do about a particular failure.
///
/// A failure is not automatically a reason to retry.
/// The most valuable case is the one where retrying is exactly wrong: a blocked closing message
/// means the analysis is already in the transcript and paying for it again would produce the same
/// block.
fn recovery_advice(
    kind: FailureKind,
    exhausted_window: Option<&UsageWindow>,
    quota: &[AccountQuota],
    vendor: agentmux::delegate::Vendor,
    consultation_account: Option<&agentmux::delegate::AccountAlias>,
) -> Cow<'static, str> {
    // A rate limit is the only failure whose advice inverts on a number, so it is decided before
    // the table of fixed answers below.
    if kind == FailureKind::RateLimited {
        // A window that has already reopened, or reopens within the longest wait one call can
        // block for, beats every other remedy: switching accounts spends a different
        // subscription to solve a problem that is about to solve itself, or has already.
        if let Some(limit) = exhausted_window
            && limit.resets_in(Utc::now()).is_none_or(|remaining| {
                remaining <= std::time::Duration::from_secs(MAX_WAIT_SECONDS)
            })
        {
            return Cow::Owned(rate_limit_advice(limit));
        }
        // Otherwise another account of the same vendor that answered is the cheapest remedy, and
        // advising a vendor switch while listing one two lines below reads as a contradiction the
        // caller has to resolve.
        let alternatives = quota
            .iter()
            .filter(|entry| {
                // The vendor is checked here rather than trusted from the caller: the advice names
                // an alias the caller will pass back as `account`, and an alias from the other
                // vendor's table resolves to nothing but a paid round trip.
                entry.vendor == vendor
                    && entry.account.as_ref() != consultation_account
                    && matches!(entry.observation, Observation::Reported { .. })
            })
            .filter_map(|entry| entry.account.as_ref().map(ToString::to_string))
            .collect::<Vec<_>>();
        if !alternatives.is_empty() {
            // Said only when a window was recovered: without one, "too far off" would be a
            // claim about a number nobody has.
            let window = exhausted_window.map_or(
                "and no reopening time was reported",
                |_| "and the window is too far off to wait for",
            );
            // A run on the CLI's own login cannot be told apart from an alias that points at
            // that same login, so the aliases are offered as candidates, not as different
            // subscriptions.
            let candidates = if consultation_account.is_some() {
                format!(
                    "you also have {} configured for this vendor",
                    alternatives.join(", ")
                )
            } else {
                format!(
                    "this machine configures {} for this vendor, though one of them may be the \
                     same login this consultation ran on",
                    alternatives.join(", ")
                )
            };
            return Cow::Owned(format!(
                "Nothing to fix in your call, {window}. Retry with a different `account` — \
                 {candidates}, listed below with what each has left — or another vendor. \
                 `start` with `continues` hands it over with this transcript."
            ));
        }
        if let Some(limit) = exhausted_window {
            return Cow::Owned(rate_limit_advice(limit));
        }
    }

    Cow::Borrowed(fixed_advice(kind))
}

/// What agentmux is doing about a turn that failed, and what that leaves the caller to do.
///
/// While a resume is pending the caller has nothing to do but wait for the turn it starts, which
/// can only be waited for once it has begun, though a window can be hours from reopening, and a
/// caller with another account may rather not wait for it.
/// Once agentmux has stopped resuming, `failure_advice`, the advice for the failure itself,
/// applies.
fn auto_resume_advice(resume: &AutoResume, failure_advice: &str) -> String {
    let line = auto_resume_line(resume);
    match resume {
        AutoResume::Scheduled {
            turn,
            reason: ResumeReason::Overloaded | ResumeReason::Interrupted,
            ..
        } => format!(
            "{line}. Nothing to do but wait: once that time has passed, wait for turn {turn}."
        ),
        AutoResume::Scheduled {
            turn,
            reason: ResumeReason::WindowReopened,
            ..
        } => format!(
            "{line}. Once that time has passed, wait for turn {turn}; to go on sooner with \
             another account or vendor, `cancel` this first, so the resume does not run beside \
             it."
        ),
        AutoResume::Resumed { turn, .. } | AutoResume::Unknown { turn, .. } => {
            format!("{line}; wait for turn {turn}.")
        }
        AutoResume::Cancelled { .. }
        | AutoResume::Abandoned { .. }
        | AutoResume::Exhausted { .. } => format!("{line}. {failure_advice}"),
    }
}

/// Advice for a rate limit whose window reopening time the vendor disclosed.
///
/// The choice between waiting and switching is not a matter of taste: within the longest wait one
/// call can block for, waiting costs a few minutes and one retry, and beyond it waiting strands
/// the caller for longer than it would spend asking elsewhere.
/// The advice is to wait and then retry, never to retry with a wait: a retry before the window
/// reopens fails the same way at once, whatever it waits for afterwards.
fn rate_limit_advice(limit: &UsageWindow) -> String {
    let window = limit
        .window
        .as_deref()
        .map_or_else(String::new, |name| format!(" ({name})"));

    let Some(remaining) = limit.resets_in(Utc::now()) else {
        return format!(
            "The usage window{window} has already reopened, so this failure is stale — `start` \
             the same question again."
        );
    };

    if remaining <= std::time::Duration::from_secs(MAX_WAIT_SECONDS) {
        format!(
            "Nothing to fix in your call. The window{window} reopens in {}: wait that long, then \
             `start` the same question again rather than switching vendor.",
            duration(remaining)
        )
    } else {
        format!(
            "Nothing to fix in your call, and waiting is not worth it: the window{window} does \
             not reopen for {}. `start` another vendor, or a model this account has not \
             exhausted, with `continues` naming this consultation, so it reads this transcript.",
            duration(remaining)
        )
    }
}

/// Advice that depends only on the kind of failure.
fn fixed_advice(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::ContentFlagged => {
            "A guardrail refused the write-up, not the work — the findings above are usually \
             complete, so read them before retrying. If you do retry, rephrase rather than \
             escalate: the vocabulary of adversarial review trips this on ordinary code review."
        }
        FailureKind::ModelUnavailable => {
            "The delegate CLI named what it does accept in the detail below. Correct `model` and \
             try again."
        }
        FailureKind::RateLimited => {
            "Nothing to fix in your call. Wait, or `start` another vendor with `continues` naming \
             this consultation, so it reads this transcript."
        }
        FailureKind::BudgetExceeded => {
            "The account is out of credit or over a cap. Nothing to retry until that changes."
        }
        FailureKind::Overloaded => {
            "The model was at capacity for the moment, which is nothing to do with your call or \
             your account. Its session is intact, so after a short wait a `follow_up` asking it to \
             continue picks the work up where it stopped."
        }
        FailureKind::TurnLimit => {
            "The delegate ran out of turns with work still to do. Its session is still open, so a \
             `follow_up` asking it to continue is cheaper than starting over."
        }
        FailureKind::LaunchFailed => {
            "The delegate CLI did not start, or ended before it said anything. Check that it is \
             installed, on PATH, and logged in, then ask again."
        }
        FailureKind::Interrupted => {
            "The delegate's process died in the middle of the turn; what it had done is above. Its \
             session is usually intact, so a `follow_up` asking it to continue picks the work up. \
             A command it was running may be half done."
        }
        FailureKind::Unclassified => {
            "agentmux does not recognise this failure. The delegate's own words are below, and \
             the raw stream is at the events path."
        }
    }
}

/// The `follow_up` call, filled in, under whichever lead-in the caller needs.
///
/// Shared, because a transcript that has just been handed over must offer the follow-up as a next
/// step in its own right rather than underneath a `result` the caller has already made.
fn follow_up_step(status: &RunStatus, lead: &str) -> String {
    let id = &status.run_id;
    indoc::formatdoc! {r#"
        {lead}follow_up {{"run_id": "{id}", "question": "…"}} — continues the
                    delegate's own session, so do not restate the brief
    "#}
}

/// The `continue_fresh` call, filled in, under whichever lead-in the caller needs, offered in the
/// place of a follow-up the session's own context would see refused.
fn continue_fresh_step(status: &RunStatus, lead: &str) -> String {
    let id = &status.run_id;
    indoc::formatdoc! {r#"
        {lead}continue_fresh {{"run_id": "{id}", "question": "…"}} — a new session
                    that reads this transcript and the working tree, then the question
    "#}
}

/// The `status` call for the consultation that continued this one, under whichever lead-in the
/// caller needs, offered in the place of anything more on this one.
fn successor_step(status: &RunStatus, lead: &str) -> Option<String> {
    let successor = status.continued_by.as_ref()?;
    Some(indoc::formatdoc! {r#"
        {lead}status {{"run_id": "{successor}"}} — the consultation that took this one over
    "#})
}

/// The calls that follow an automatic resume agentmux is about to send, under whichever lead-in
/// the caller needs, or `None` when none is pending.
///
/// A follow-up would take the resume's place, so these are offered instead of one: the turn the
/// resume starts, and the way to stop it.
fn pending_resume_steps(status: &RunStatus, lead: &str) -> Option<String> {
    let Some(AutoResume::Scheduled { turn, due_at, .. }) = &status.auto_resume else {
        return None;
    };
    let id = &status.run_id;
    Some(indoc::formatdoc! {r#"
        {lead}wait {{"run_id": "{id}", "turn": {turn}}} — after {due}, once agentmux
                    has resumed it
                    cancel {{"run_id": "{id}"}} — stop the automatic resume
    "#,
        due = due_at.to_rfc3339(),
    })
}

/// What to call next, with the arguments filled in.
#[must_use]
pub fn next_steps(status: &RunStatus) -> String {
    let id = &status.run_id;
    if status.is_terminal() {
        let mut next_steps_text = indoc::formatdoc! {r#"

            next:       result {{"run_id": "{id}"}}
        "#};
        if let Some(step) = successor_step(status, "            ") {
            next_steps_text.push_str(&step);
        } else if let Some(steps) = pending_resume_steps(status, "            ") {
            next_steps_text.push_str(&steps);
        } else if status.suggests_continue_fresh() {
            next_steps_text.push_str(&continue_fresh_step(status, "            "));
        } else if status.resumable {
            next_steps_text.push_str(&follow_up_step(status, "            "));
        }
        next_steps_text
    } else {
        let cursor = status.transcript_bytes;
        let turn = status.turns.max(1);
        let mut next_steps_text = indoc::formatdoc! {r#"

            Still working. The delegate is detached and survives an agentmux restart.
            next:       wait {{"run_id": "{id}", "turn": {turn}}} — returns once it has settled
                        tail {{"run_id": "{id}", "cursor": {cursor}}} — new output only
                        cancel {{"run_id": "{id}"}} — stop it, keeping what was collected
        "#};
        // Offered only where it would be accepted, because a caller that takes the suggestion
        // otherwise spends a call on a refusal.
        if status.steerable {
            let _ = indoc::writedoc! {next_steps_text, r#"
                            steer {{"run_id": "{id}", "message": "…"}} — redirect the running turn
            "#};
        }
        next_steps_text
    }
}

/// What `steer` returns: the confirmation, then the consultation's state.
#[must_use]
pub fn steer_confirmation(status: &RunStatus) -> String {
    indoc::formatdoc!(
        "
        steered:    the delegate accepted the message; the transcript records it as `### user (steer)`
        {}",
        self::status(status)
    )
}

/// A consultation's state, with no transcript text.
///
/// What both `start` and `status` return: the same facts and the same next call, because a
/// consultation that has just begun and one being polled need exactly the same thing said about
/// them.
#[must_use]
pub fn status(status: &RunStatus) -> String {
    format!(
        "{}{}",
        header(status, Caller::State, None),
        next_steps(status)
    )
}

/// A transcript, with the header a reader needs in order to trust it.
#[must_use]
pub fn transcript(status: &RunStatus, page: &TranscriptPage) -> String {
    let mut out = header(status, Caller::Result, Some(page));
    if !status.is_terminal() {
        out.push_str("note:       still running; what follows is only what has arrived so far.\n");
    }
    out.push_str("\n---\n\n");
    out.push_str(&page.text);
    if !page.at_end {
        let _ = indoc::writedoc!(
            out,
            "


            ---
            [truncated. Continue with result {{\"run_id\": \"{}\", \"offset\": {}}}, or \
            read the whole transcript from the file named above with your own file tools.]
            ",
            status.run_id,
            page.next_offset,
        );
    }
    // A finished consultation's one remaining move is the follow-up, and a running one still needs
    // the whole watch loop, so neither is left for a caller holding the answer to reconstruct.
    if status.is_terminal() {
        if let Some(step) = successor_step(status, "\nnext:       ") {
            out.push_str(&step);
        } else if let Some(steps) = pending_resume_steps(status, "\nnext:       ") {
            out.push_str(&steps);
        } else if status.suggests_continue_fresh() {
            out.push_str(&continue_fresh_step(status, "\nnext:       "));
        } else if status.resumable {
            out.push_str(&follow_up_step(status, "\nnext:       "));
        }
    } else {
        out.push_str(&next_steps(status));
    }
    out
}

/// What a settled turn's header is built from, besides its settlement and its page.
///
/// Nothing in it depends on a later turn, so a follow-up that is running, or one whose records
/// cannot be read, neither delays nor fails a wait for a turn that has settled.
#[derive(Debug, Clone, Copy)]
pub struct SettledContext<'a> {
    /// What the consultation recorded when it began.
    pub meta: &'a Meta,
    /// Who the settled turn ran as.
    pub delegate: &'a Delegate,
    /// What the settled turn was for, when it was given a label.
    pub label: Option<&'a RunLabel>,
    /// The newest turn's number where it could be read, which names a follow-up that has begun
    /// since.
    pub newest: Option<u32>,
    /// What agentmux does about the settled turn having failed, when it does anything.
    pub auto_resume: Option<&'a AutoResume>,
    /// The questions the settled turn asked, from the capture its settlement froze.
    pub questions: &'a [TurnQuestion],
    /// What each account had left when the settled turn failed for a rate limit, or nothing.
    pub quota: &'a [AccountQuota],
    /// What the settled turn left running, as its transcript reports it, which a page that ends
    /// early would leave out.
    pub left_running: Option<&'a LeftRunning>,
}

/// What `wait` returns: a settled turn's transcript, under a header built from the settlement
/// and its [`SettledContext`].
///
/// The page is the settlement's own, ending where the settled turn does.
#[must_use]
pub fn settled(
    settled: &SettledTurn,
    context: &SettledContext<'_>,
    page: &TranscriptPage,
) -> String {
    let SettledContext {
        meta,
        delegate,
        label,
        newest,
        auto_resume,
        questions,
        quota,
        left_running,
    } = *context;
    let id = settled.run_id();
    let turn = settled.turn_number();
    // Its own line under the id, ending in a newline, or nothing.
    let mut label_line = String::new();
    if let Some(label) = label {
        let _ = writeln!(label_line, "label:      {label}");
    }
    let mut out = indoc::formatdoc! {"
        run_id:     {id}
        {label_line}state:      {state}
        delegate:   {delegate}
        reading:    {cwd}
        settled:    turn {turn} is final; its record is {marker}
        transcript: {transcript}
        ",
        state = outcome_line(settled.outcome()),
        delegate = describe_delegate(delegate, meta.rewritten_from.as_ref()),
        cwd = meta.cwd.display(),
        marker = settled.marker_path().display(),
        transcript = settled.transcript_path().display(),
    };
    let bytes = format!(
        "{}-{} of {}",
        page.offset, page.next_offset, page.total_bytes
    );
    if page.at_end {
        let _ = writeln!(out, "bytes:      {bytes}");
    } else {
        let next = page.next_offset;
        let _ = writeln!(
            out,
            "bytes:      {bytes} — more follows; call wait with offset {next}"
        );
    }
    if let (Some(resume), Outcome::Failed { kind, .. }) = (auto_resume, settled.outcome()) {
        let advice = auto_resume_advice(resume, fixed_advice(*kind));
        let _ = writeln!(out, "resume:     {advice}");
    }
    if let Some(report) = left_running {
        let line = report::left_running_line(&TurnLeftRunning {
            turn: settled.turn_number(),
            report: report.clone(),
        });
        let _ = writeln!(out, "warning:    {line}");
    }
    // Where else the work can go, as `status` reports it while the turn is the newest.
    for (position, line) in quota_block(quota, delegate).into_iter().enumerate() {
        let lead = if position == 0 {
            "quota:      "
        } else {
            "            "
        };
        let _ = writeln!(out, "{lead}{line}");
    }
    if !questions.is_empty() {
        // A settled turn takes no steer, and whether it takes a follow-up depends on more than
        // this settlement.
        out.push_str(&asked_warning(
            questions,
            ReplyPath::FollowUpIfResumable,
            QuestionDetail::Summary { replied: 0 },
        ));
    }
    if let Some(newest) = newest.filter(|newest| *newest > turn) {
        let _ = indoc::writedoc! {out, r#"
            newer:      turn {newest} has begun since;
                        wait {{"run_id": "{id}", "turn": {newest}}} for it
        "#};
    }
    out.push_str("\n---\n\n");
    out.push_str(&page.text);
    if !page.at_end {
        let next = page.next_offset;
        let _ = indoc::writedoc! {out, r#"


            ---
            [truncated. Continue with wait {{"run_id": "{id}", "turn": {turn}, "offset": {next}}}, or
            read the transcript from the file named above with your own file tools.]
        "#};
    }
    out
}

/// What `wait` with `or_delegate_question` returns when the running turn asked something first.
///
/// The turn has not settled, so there is no final transcript to return; the questions and the way
/// to reply are the whole result.
#[must_use]
pub fn asked(asked: &Asked) -> String {
    let id = asked.target.run_id();
    let turn = asked.target.turn_number();
    let seen = asked
        .delegate_questions
        .last()
        .map_or(0, |question| question.question.number);
    let mut out = indoc::formatdoc! {"
        run_id:     {id}
        state:      running — turn {turn} has not settled; this wait returned because the
                    delegate asked a question
        "};
    out.push_str(&asked_warning(
        &asked.delegate_questions,
        ReplyPath::Steer,
        QuestionDetail::Full,
    ));
    if let Some(reply_to) = asked
        .delegate_questions
        .iter()
        .find_map(|asked| asked.question.reply_to.as_deref())
    {
        let call = serde_json::json!({"run_id": id, "reply_to": reply_to, "answers": ["…"]});
        let _ = writeln!(out, "next:       steer {call} — reply to the question");
    } else {
        let call = serde_json::json!({"run_id": id, "message": "…"});
        let _ = writeln!(out, "next:       steer {call} — reply in the conversation");
    }
    let _ = indoc::writedoc! {out, r#"
                    wait {{"run_id": "{id}", "turn": {turn}, "or_delegate_question": true, "delegate_questions_seen": {seen}}} — keep waiting, and hear of the next question
                    tail {{"run_id": "{id}", "from_end": true}} — what the delegate said around it
    "#};
    out
}

/// New transcript bytes since a cursor.
#[must_use]
pub fn tail(status: &RunStatus, page: &TranscriptPage) -> String {
    let mut out = header(status, Caller::Tail, Some(page));
    let _ = writeln!(out, "next_cursor: {}", page.next_offset);
    if page.text.is_empty() {
        let _ = write!(
            out,
            "\nNo new output since byte {}. Call tail again with the cursor above.\n",
            page.offset,
        );
        return out;
    }
    out.push_str("\n---\n\n");
    out.push_str(&page.text);
    if !page.at_end {
        out.push_str(indoc::indoc! {"


            ---
            [more is already waiting; call tail again with next_cursor.]
        "});
    } else if !status.is_terminal() {
        let _ = indoc::writedoc!(
            out,
            "


            ---
            [caught up. Call tail again with next_cursor {}, or wait to block until the turn has \
            settled.]
            ",
            page.next_offset,
        );
    }
    out
}

/// Recent consultations, as `filtered` by the caller's `label`, `state` or `since` or not.
#[must_use]
pub fn list(runs: &[RunSummary], filtered: bool) -> String {
    if runs.is_empty() {
        // A caller that filtered may well have consultations, and starting another would only
        // duplicate one it could not find.
        return if filtered {
            "no consultations match the `label`, `state` and `since` you passed. Call `list` \
             without them to see every recent one."
        } else {
            "no consultations yet. Start one with `ask`, or with `start` if it will take minutes."
        }
        .to_owned();
    }
    let mut out = String::new();
    for run in runs {
        let _ = writeln!(
            out,
            "{run_id}  {state:<9}  {turns} turn(s)  {created_at}  {usage}",
            run_id = run.run_id,
            state = run.outcome.state(),
            turns = run.turns,
            created_at = run.created_at.to_rfc3339(),
            usage = report::usage_column(&run.totals),
        );
        if let Some(label) = &run.label {
            let _ = writeln!(out, "    label: {label}");
        }
        if run.unreplied_delegate_questions > 0 {
            let _ = writeln!(
                out,
                "    asked: {} question(s) no steer or follow-up has followed; `status` lists them",
                run.unreplied_delegate_questions
            );
        }
        let _ = writeln!(out, "    {}", run.delegate);
        let _ = writeln!(out, "    {}", run.question);
    }
    out
}

/// Every account's quota, for the `quota` tool, with this machine's model aliases, blocked models
/// and permission defaults and limits for the same vendors.
///
/// Header first, like every other tool result: a host that truncates cuts the end, and the reason
/// a caller asked is usually the account at the bottom of a long list.
/// The model rules and permissions sit in the header too, because this is the one call that
/// re-reads them for a caller whose server instructions were delivered once, at start.
#[must_use]
pub fn quota(report: &QuotaReport) -> String {
    let scope = match report.asked {
        Some(vendor) => format!("for {vendor}"),
        None => "across every vendor".to_owned(),
    };
    let mut out = String::new();
    let _ = indoc::writedoc!(
        out,
        "
        accounts:   {} {scope}
        note:       figures are the vendor's own; agentmux does not rank accounts, because a \
        percentage means nothing without the plan behind it.
        warning:    an account reported unavailable is NOT an idle account — it could not be asked.
        ",
        report.accounts.len()
    );
    if let Some(error) = &report.project_error {
        let _ = writeln!(
            out,
            "warning:    the project agentmux.toml could not be read, so these are the machine \
             file's accounts alone: {error}"
        );
    }
    // Both categories are always stated, empty or not: this is the reading that corrects the
    // instructions' start-time snapshot, and a rule removed since start is only corrected by
    // saying there is none.
    let rules: Vec<ModelRules<'_>> = report
        .vendors()
        .iter()
        .map(|vendor| report.model_rules(*vendor))
        .collect();
    let scope = match report.asked {
        Some(vendor) => format!(" for {vendor}"),
        None => String::new(),
    };
    let aliases = model_aliases(&rules)
        .unwrap_or_else(|| format!("No model aliases on this machine{scope}."));
    let blocked = blocked_models(&rules).unwrap_or_else(|| format!("No blocked models{scope}."));
    let _ = writeln!(
        out,
        "models:     {aliases} {blocked} Read from the machine's file just now, as every launch \
         reads it."
    );
    for vendor in report.vendors() {
        let _ = writeln!(out, "permits:    {vendor}: {}", report.permissions(*vendor));
    }
    let _ = writeln!(
        out,
        "note:       a permission above its limit is refused, never lowered to fit; omitted, \
         a consultation gets the default."
    );
    out.push('\n');
    for entry in &report.accounts {
        for line in quota_report(entry) {
            let _ = writeln!(out, "{line}");
        }
        out.push('\n');
    }
    out
}

/// The model aliases and blocked models in `rules`, as compact prose, or `None` when there are
/// neither.
///
/// For the server instructions, which leave out what is not there.
/// The `quota` tool renders the same two sentences through [`model_aliases`] and
/// [`blocked_models`], so the snapshot a host delivered at start and the fresh reading say the
/// same thing in the same words.
#[must_use]
pub(crate) fn model_rules(rules: &[ModelRules<'_>]) -> Option<String> {
    let sentences: Vec<String> = [model_aliases(rules), blocked_models(rules)]
        .into_iter()
        .flatten()
        .collect();
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

/// The model aliases in `rules` as one sentence, or `None` when there are none.
#[must_use]
pub(crate) fn model_aliases(rules: &[ModelRules<'_>]) -> Option<String> {
    let aliases = rules
        .iter()
        .filter_map(|rules| {
            let entries: Vec<String> = rules
                .aliases()
                .map(|(from, to)| format!("`{from}` → `{to}`"))
                .collect();
            (!entries.is_empty()).then(|| format!("{}: {}", rules.vendor(), entries.join(", ")))
        })
        .collect::<Vec<_>>();
    (!aliases.is_empty())
        .then(|| format!("Model aliases on this machine — {}.", aliases.join("; ")))
}

/// The blocked models in `rules` as one sentence, or `None` when there are none.
#[must_use]
pub(crate) fn blocked_models(rules: &[ModelRules<'_>]) -> Option<String> {
    let blocked = rules
        .iter()
        .flat_map(|rules| {
            rules
                .blocked()
                .map(move |(model, block)| format!("{} `{model}`: {block}", rules.vendor()))
        })
        .collect::<Vec<_>>();
    (!blocked.is_empty()).then(|| {
        format!(
            "Blocked models, refused when a new consultation would launch them — {}.",
            blocked.join("; ")
        )
    })
}
