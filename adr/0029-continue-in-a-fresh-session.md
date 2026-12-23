# 29. A session that cannot go on is continued by a new consultation that reads the old one

**Status:** accepted · **Date:** 2026-10-26

## Context

A provider's guardrail can refuse a turn, which fails as `content_flagged`. A rephrased follow-up
usually gets past a refusal of the wording, but sometimes the session's own context is what the
filter refuses, and every later turn in that session fails however neutral its question. The only
way forward is a new consultation, and handing the work over by hand loses things: the old
transcript's path, the uncommitted work in the working tree, what had been decided.

## Decision

**`continue_fresh` starts a new consultation from the old one's settled state, whose first
question points the delegate at the old transcript and working tree, and the two records link each
other.** `RunStore::continue_fresh` (`crates/agentmux/src/run/continue_fresh.rs`) refuses with
`RunError::StillRunning` until the old consultation's newest turn has settled, so the transcript
it points at is published, and its delegate has exited, since one that survived a cancellation is
still a writer in the working tree the successor would share
([0023](0023-resume-after-delegate-exit.md)); and while agentmux has scheduled an automatic resume of it
([0027](0027-automatic-resume-after-overload.md)), which would run the old session beside the new
one. It holds the old run's lock ([0020](0020-run-state-locking.md)) from that check until the
successor is linked, so nothing can remove the old run or begin a turn of it in between.

Since [0066](0066-continue-fresh-hands-a-consultation-to-a-named-delegate.md) the caller can name
another delegate instead, and what follows holds where it does not.
The new consultation is admitted as `start` admits one, but as `Admission::Continuing`
(`crates/agentmux/src/run/spawn.rs`): it runs as the old newest turn ran — delegate, account,
effort, isolation and permissions, a turn recorded before isolation was kept counting as isolated
— and the machine file's defaults are not filled in again, as a follow-up's are not
([0026](0026-delegate-permissions.md)). Only the model rules and the limits apply afresh: the model
is the one the old consultation asked for, resolved under this machine's current rules, and a
permission beyond the current limits is refused. The working directory, the environment the caller
asked for, pricing, retention, `codex exec` choice and current label
([0028](0028-labels-belong-to-turns.md)) carry over. The first question names the old consultation
and why it could not go on, gives its transcript's path, starting with its last turns, says the
working directory may hold its uncommitted work, and ends with the caller's question, or with
carrying on.

The transcript is pointed at, not copied into the question: a long review's transcript can be
larger than a prompt should be, and the delegate reads what it needs. It points at the new
consultation's own copy of the old one's published transcript, taken under the old one's lock and
written to the new one's `continuation/` directory, which holds nothing else. So a grant of that
directory reads none of the old consultation's private state, such as an opencode delegate's
database, and neither a later turn nor a later continuation of the old one changes what the new
one reads. A Claude delegate reads only its working directory unless granted more, so every turn
of a consultation that continues another is launched with `--add-dir` for that directory, as
opencode's session is given an `external_directory` rule for it. The directory is named by its
resolved path, as the CLIs resolve the paths they check, and on Windows without the `\\?\` prefix
resolving adds. The copy keeps the old consultation's private state out of reach only for those
two: agy reads the whole disk in every mode ([0043](0043-agy-reads-the-whole-disk.md)), as Codex's
sandboxes and pi do.

The new consultation's `meta.json` records `continues`, which its transcript header shows, and the
old one's `continued-by.json` names the newest consultation that continued it. `status` reports
both, and `content_flagged_in_a_row`, the newest turns refused in a row. From
`CONTENT_FLAGGED_STREAK`, two, every reader suggests `continue_fresh` in place of a follow-up: a
heuristic, since a count cannot say why the filter refused. Once something has continued the
consultation, every reader points at the successor instead.

## Consequences

- The old consultation is unchanged and can still be followed up; continuing it afresh only adds
  a pointer to its successor.
- The new consultation keeps its own copy of the transcript, so pruning or sweeping the old one
  does not take it away.
- The brief names the copy by its absolute path, so a state directory moved elsewhere leaves the
  brief naming the old place.
- A consultation continued before successors kept a copy loses its grant of the old one's
  directory on its next turn; it was briefed, and read the transcript, on its first.
- Continuing the same consultation twice starts two successors, and the old one names the newer.
