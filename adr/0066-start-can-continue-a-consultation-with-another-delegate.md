# 66. start can continue a consultation, which hands it to another delegate

**Status:** accepted · **Date:** 2026-12-24

## Context

`continue_fresh` ([0029](0029-continue-in-a-fresh-session.md)) runs the new consultation as the old one ran.
A caller who wants another vendor, model or account to take the work up, as when an account's quota is used up, had to start a consultation and write the handover by hand.
That loses what 0029 exists to keep: the old transcript's path, the uncommitted work in the working tree, and the link between the two records.

## Decision

**`start` and `ask` take the consultation they continue, `continues`, and are otherwise what they were.**
`RunStore::start_continuing` begins the consultation as `RunStore::start` does, with the handover of 0029: the brief, the successor's own copy of the transcript, and the links both ways.
So a handover takes every input a start takes, under the same defaults, model rules and limits.

**Nothing the old consultation ran with is taken over.**
An effort, a permission or an environment chosen for one delegate means nothing certain to another, and one that carried over unseen would decide what the new one may do or who pays.
The front ends default the working directory to the old consultation's, since the handover is about the work there.

`continue_fresh` keeps the one job it had: the same delegate in a new session.
Naming a delegate on it was tried first and dropped.
It would have needed a copy of each of `start`'s inputs, and a rule for each on whether an omitted one is inherited.

**A continuation's grant is no longer checked against agentmux's policy.**
[0042](0042-a-writer-never-holds-agentmuxs-policy.md) refused a Claude continuation that may edit, because `--add-dir` then granted the old consultation's directory.
It grants only the successor's copy of a transcript, which nothing else reads, so the check covers the working directory alone.

## Consequences

- agentmux never changes the delegate, model or account of a consultation by itself.
- The copied transcript's header names the delegate that wrote it, and the new consultation's its own.
- The old consultation has to have settled, and a scheduled automatic resume of it has to be cancelled first, as 0029 says.
