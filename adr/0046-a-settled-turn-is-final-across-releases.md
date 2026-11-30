# 46. A settled turn's outcome and transcript bytes are final across releases

**Status:** accepted · **Date:** 2026-11-30

## Context

[0025](0025-eager-settlement-and-terminal-waiting.md) commits each settled turn in `settled.json`:
its outcome, the frozen capture it was folded from, and where its section lies in
`transcript.md`. Every read still folds every turn from its frozen capture and renders the whole
transcript again. Within one release that render never changes. Across releases it can: PR #94
reclassified agy's `Individual quota reached` failure from `error` to `rate limited`, and earlier
agy fold changes altered rendered messages. A release that read an older settled turn then
rewrote `transcript.md` with new bytes, while the marker kept the old offsets and outcome:

- `wait` cut the new section at the old `transcript_end`, or failed as "shorter than it commits";
- a `tail` cursor saved before the upgrade re-read or skipped bytes;
- `status` reported the refolded outcome while `wait` reported the marker's, so the two disagreed.

([#97](https://github.com/romnn/agentmux/issues/97))

## Decision

**The marker owns a settled turn's outcome.** `fold_turn` (`crates/agentmux/src/run/settle.rs`)
takes the outcome and `settled_by` from `settled.json` before it would observe or settle the turn,
so `status`, `list` and `wait` report what was committed. The frozen capture is still folded, for
the session, the messages and the spend.

**The published transcript owns a settled turn's bytes.** Under the run lock,
`LockedRun::fold_and_publish` (`crates/agentmux/src/run/publish.rs`) starts the transcript from the
published bytes through the newest marker's `transcript_end`, and renders only the turns after it.
Committed turns are always a prefix, because a follow-up waits for the turn it continues to be
committed. A run with no committed turn is rendered from its header, as before.

## Consequences

- A release that folds or renders a settled turn differently changes nothing about it: its bytes,
  outcome and offsets stay as committed, and the next turn's section starts where it ended.
- A transcript that was deleted or cut short by hand is rendered again from the start, as before,
  and may then disagree with its markers. A transcript that exists but cannot be read is an error,
  never replaced.
- A run that a release before this one already rewrote keeps the rewritten bytes: the marker alone
  cannot restore what was published.
- The header, rendered only from values fixed at creation, can still change with a release until
  the first turn is committed, since it is part of that turn's prefix.
