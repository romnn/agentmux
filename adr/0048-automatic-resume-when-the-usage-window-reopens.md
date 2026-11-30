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

**A rate-limited turn is resumed when the vendor said when its window reopens.**
`schedule_auto_resume` in `crates/agentmux/src/run/auto_resume.rs` qualifies a turn that failed
`FailureKind::RateLimited` when its `Turn::usage_window` is exhausted and its `resets_at` is still
to come, besides one that failed overloaded.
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

**Each vendor's reopening comes from what it reports by the time the turn settles.**

- **Claude:** its stream's `rate_limit_event`, folded by `vendor/claude/fold.rs`.
- **Codex over `codex app-server`:** `account/rateLimits/updated`, which `appserver/translate.rs`
  writes as agentmux's own `agentmux.rate_limits` capture event.
  The latest report decides on its own (`vendor/codex/quota.rs` `reported_usage_window`): of the
  windows that read as exhausted, the one reopening first, because the server rounds each
  percentage to a whole number and a window at 99.6% reads as used up. When that was not the
  window that refused, the resumed turn is refused at once and timed again by its own report.
- **agy:** the `Resets in 1h40m53s.` that ends its `Individual quota reached` error
  (`vendor/agy/fold.rs` `resets_in`), counted from the last write to the turn's capture
  (`run/settle.rs`).
- **Codex over `codex exec`:** none, because its window is read from the session rollout only after
  the settlement. A window found there, or remembered in `usage-window.json`, is applied only when
  a report resolves its lookup, never in the fold that decides a resume, so it cannot time one
  whoever reads the consultation first.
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
- A Codex turn over `codex exec` that fails rate limited is not resumed, and neither is one whose
  rate-limits notification never arrived; the caller follows it up by hand, as before.
  A lookup after the settlement is not built for it: the decision is made, and recorded, as the
  turn settles.
- A supervisor that dies while waiting leaves the resume abandoned, as in 0027; with a reopening
  hours away, that window is wider than for an overload.
- agy's reopening is approximate: agy names a duration, not a time, and the capture's last write
  stands in for when it named it, which is at most the moment agy took to exit.
- A pending resume after a rate limit holds the consultation for hours: `continue_fresh` refuses
  it and `prune` keeps it, until the resume runs or `cancel` stops it.
