# 66. continue_fresh hands a consultation to a delegate the caller names, launched as start launches one

**Status:** accepted · **Date:** 2026-12-24

## Context

`continue_fresh` ([0029](0029-continue-in-a-fresh-session.md)) ran the new consultation as the old one's newest turn ran.
A caller who wants another vendor, model or account to take the work up had to start a consultation and write the handover by hand, which loses what 0029 exists to keep: the old transcript's path, the uncommitted work, and the link between the two records.
A consultation whose account has run out of quota is the plainest case.

## Decision

**A caller can name the successor's delegate, and it is then launched as `start` launches one.**
`RunStore::continue_fresh` takes a `Successor` (`crates/agentmux/src/run/continue_fresh.rs`): `Same`, the old newest turn's delegate with permission changes, as 0029 decided, or `Named`, a complete delegate.
The machine file's defaults, model rules and limits apply to a named one, and the account decides its pricing.

**Nothing about how the old consultation ran is taken over.**
An effort, a permission or an environment chosen for one delegate means nothing certain to another, and one that carried over unseen would decide what the new one may do or who pays.
Only the working directory, the retention and the label carry over, with the handover of 0029: the brief, the copy of the transcript and the links both ways.

**The delegate is named in full.**
`delegate` and `model` go together, also to change only the model or the account of the same vendor, with `effort` and `account` as `start` takes them.
A model alone would leave open whether the old account, effort and permissions still hold.

## Consequences

- agentmux never changes the delegate, model or account of a consultation by itself.
- The old transcript's header names the delegate that wrote it, and the new consultation's its own.
- A permission the old consultation was given has to be given again to a named delegate.
- Where agentmux has scheduled an automatic resume of the old consultation, it has to be cancelled first, as 0029 says.
