# 76. A damaged record stops only its own consultation

**Status:** accepted · **Date:** 2026-12-25

## Context

Before it starts a delegate, or serves MCP, agentmux asks whether it runs inside one of the store's delegates ([0007](0007-recursion-guard.md)).
It asked by reading every record of every turn, and any it could not parse ended the check with an error.
So one old consultation with a damaged record stopped every new one, for every vendor and project, and could not be removed either.
Records are written whole but not synced, so a crash of the machine can leave one that was just written empty.

## Decision

**The check reads the launch records alone.**
They name the processes it looks for, and nothing else of a turn matters to it.

**A record that cannot be parsed names no process.**
Records are written whole, so it is a crash of the machine that damages one, and no process outlives that.
A file that cannot be read at all still ends the check.

**Removing a consultation reads only the records of its processes**, by the same rule (`RunStore::a_child_is_alive` in `crates/agentmux/src/run/retention.rs`).
It does not fold the turns first: a consultation is removed when none of its processes may be running, whatever its turns came to.

## Consequences

- `prune <run-id>` removes a consultation whose records are damaged, and the sweep does once it is old enough, unless it is `meta.json` that is damaged, which says how long to keep it.
- `status` and `follow_up` of such a consultation still fail, naming the record.
- A fork with a damaged record no longer holds up the consultation it was forked from ([0069](0069-a-fork-is-a-consultation-in-a-copy-of-the-session.md)): its CLI is taken for gone.
- A record damaged by hand, or written by a newer agentmux in a form this one cannot read, names no process either, although one may be running. The check then relies on the marker alone, and `prune <run-id>` on the lock a running supervisor holds ([0075](0075-a-supervisor-is-known-to-run-by-the-lock-it-holds.md)).
