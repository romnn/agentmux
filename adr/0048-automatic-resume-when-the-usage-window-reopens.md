# 48. A rate-limited turn is resumed by its own supervisor once its usage window reopens

**Status:** accepted · **Date:** 2026-11-30

## Context

[0027](0027-automatic-resume-after-overload.md) resumes a turn that failed because the model was
overloaded, and leaves every other failure to the caller.
A turn that fails `rate limited` because the account's usage window ran out is in the same
position: its session is intact, and a `continue` once the window has reopened carries on where it
stopped.
A long builder consultation that runs out of its five-hour window at night otherwise waits for a
follow-up by hand after the reset; #91 hit this with agy, where two builders stopped at the same
moment.
Unlike an overload, a rate limit does not cure itself after a guessed delay: the window reopens at
a time only the vendor knows, which can be hours away.

## Decision

**A rate-limited turn is resumed when the vendor said, with the refusal itself, when its window
reopens.**
`schedule_auto_resume` in `crates/agentmux/src/run/auto_resume.rs` qualifies a turn of Claude or
agy that failed `FailureKind::RateLimited` when its `Turn::usage_window` is exhausted and its
`resets_at` is still to come, besides one that failed overloaded.
Its resume is due one minute after `resets_at` (`WINDOW_REOPENING_MARGIN`), so a vendor whose clock
runs a little behind has reopened the window; the overload's growing delay does not apply.
A rate-limited turn with no window, one not exhausted, or one already reopened is not resumed, and
its failure advice stands.
Everything else is as 0027 decides: the decision is made as the settlement is committed, under the
lock, only while the turn's supervisor is alive and the session is resumable; the supervisor waits,
claims under the lock, and sends `continue` in the same session with the same model; `cancel` and a
caller's own follow-up take precedence.
It is on by default, with no setting: a caller who would rather switch accounts than wait cancels
the pending resume, and the advice says so.

**Only a reopening reported with the refusal times a resume.**

- **Claude:** its stream's `rate_limit_event`, which marks the refused window and when it reopens,
  folded by `vendor/claude/fold.rs`.
- **agy:** the `Resets in 1h40m53s.` that ends its `Individual quota reached` error
  (`vendor/agy/fold.rs` `resets_in`), counted from the last write to the turn's capture
  (`run/settle.rs`).
- **Codex:** none. Over its app-server, `account/rateLimits/updated` reports the windows, which
  `appserver/translate.rs` writes as agentmux's own `agentmux.rate_limits` capture event and the
  Codex fold shows as the turn's window, the latest report deciding on its own. But those reports
  roll in apart from the refusal, sparse, with percentages rounded to whole numbers, so none of
  them says which window refused a turn: a window at 99.6% reads as used up, and an earlier
  report's window may not be the one that refused. A first design that timed Codex resumes by them
  kept finding a case it timed wrong, so Codex is left out. Over `codex exec`, the window is read
  from the session rollout only after the settlement, and applied only when a report resolves that
  lookup, never in the fold that decides a resume.
- **pi and opencode:** none, because neither reports a window.

Codex's own usage-limit message, `You’ve hit your usage limit…` (`UsageLimitReachedError` in
codex-rs), is classified `rate limited` by `stream::classify`, on the words "hit your usage limit".

**The reason is recorded and reported.**
`ResumeReason` (`overloaded`, `window_reopened`) is kept in `auto-resume.json`, in the resumed
turn's `invocation.json` (`ResumeAttempt::reason`) and in `AutoResume::Scheduled` and
`AutoResume::Resumed`.
A record written before it existed names none and reads as `overloaded`.
The transcript's note under the resumed turn's question says it was sent once the usage window that
refused the turn reopened; the note after an overload keeps its bytes.
`report::auto_resume_line` and the MCP advice say the resume is due when the window reopens.

**One counter for both reasons.**
`AutoResumePolicy::attempts`, twelve, caps automatic resumes in a row whatever each was for, counted
as 0027 counts them: a turn that ends any other way, or a caller's follow-up, ends the run.

## Consequences

- A consultation that runs out of its window overnight continues once the window reopens, with
  nobody asking, and the transcript says why agentmux sent each `continue`.
- A Codex turn that fails rate limited is not resumed; the caller follows it up by hand, as
  before, with the window the report shows. Resuming it waits on Codex reporting the refused window
  with the refusal.
- A supervisor that dies while waiting leaves the resume abandoned, as in 0027; with a reopening
  hours away, that window is wider than for an overload.
- agy's reopening is approximate: agy names a duration, not a time, and the capture's last write
  stands in for when it named it, which is at most the moment agy took to exit.
- A pending resume after a rate limit holds the consultation for hours: `continue_fresh` refuses
  it and `prune` keeps it, until the resume runs or `cancel` stops it.
