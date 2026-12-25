# 74. A child agent shows by its task and its report

**Status:** accepted · **Date:** 2026-12-25

## Context

A delegate can hand part of its work to an agent of its own.
Codex offers every delegate the tools for it, a read-only one included; Claude offers its `Agent` tool only to a delegate whose caller names it in `tools`.
The transcript said nothing of it: the parent's answer could rest on a report that nobody reading the transcript knew of ([#158](https://github.com/romnn/agentmux/issues/158)).

Captured with a scripted model, on Codex 0.180.0 over the app-server and with `codex exec`, and on Claude Code 2.1.358, the parent's own stream holds what passed between the two:

- Codex's `collab_tool_call` items carry the child's thread, the task on `spawn_agent`, and each child's state with its last message on `wait` and `close_agent`.
- Claude's `system`/`task_started` carries the task, and `task_notification` how the child ended and its whole report, for one in the background too.

## Decision

**The transcript notes that a child started, with its task, and how it ended, with its report.**
They are notes of agentmux's like any other, one line each, so they are never the answer and never an `### assistant` section (`crates/agentmux/src/stream/children.rs`).
Children are numbered within the turn, since the ids the CLIs give them mean nothing to a reader.

**A note is short.**
A task shows 300 characters and a report 2,000, and a longer one says that the rest is in the turn's `events.jsonl`.
Several children that report at length would otherwise push the parent's answer out of the first page of `result`.

**What a child says on the way stays out.**
It is not what the parent's answer rests on, and it would need the child's thread followed on the app-server, where `codex exec` has nothing of it, and Claude asked to forward it.
So it is not kept: the app-server driver goes on dropping other threads before it writes the capture, and Claude's fold skips the messages with a `parent_tool_use_id` that Claude writes unasked.

**An end is noted once.**
Codex repeats a child's state on every later `wait` and `close_agent`, so an end that says what the last one did is left out.

## Consequences

- A child that never ended has a note of its start alone. Codex stops it with the parent's turn.
- A Codex child that an earlier turn started is numbered anew in a turn that waits for it or closes it, without its task and perhaps with a report already shown.
- A further message to a running child is not noted, only what it reports after it.
- opencode's delegates may not start child agents, and pi has none of its own.
- agy lists tools that start agents. What its stream says of one was never captured, so nothing is noted.
- Codex's newer set of agent tools, which it does not offer by default, is written with calls that agentmux does not read, so a child started with it is not noted.
- The tokens shown for a turn are the parent's alone, as the `usage` both CLIs end a turn with is. The cost Claude reports covers its children too.
