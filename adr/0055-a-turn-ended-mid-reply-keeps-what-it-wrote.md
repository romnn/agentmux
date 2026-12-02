# 55. A turn that ends mid-reply keeps the reply it was writing, at the cost of larger captures

**Status:** accepted · **Date:** 2026-12-02

## Context

A turn cancelled or failed while the delegate is writing a long reply used to lose that reply for
Claude and Codex ([#125](https://github.com/romnn/agentmux/issues/125)).
Both reported a reply only whole: Claude's `assistant` event once a content block is complete, and
Codex's `item.completed` once the item is.
agy, pi and opencode stream every delta into their captures already
([0037](0037-pi-driven-over-rpc-with-the-users-configuration.md),
[0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md)), and their folds hand the text of
a reply under way on as `Fold::unfinished`, which the turn keeps once it has ended
(`keep_unfinished` in `crates/agentmux/src/run/settle.rs`) and never earlier, so the rendered
transcript stays append-only ([0009](0009-append-only-transcript.md)).

Streaming the deltas costs capture size.
On claude 2.1.x, a 400-word answer's capture grew from 51 KB to 87 KB and from 29 lines to 143,
because each delta is a line of its own, though Claude batches them.

## Decision

**Claude and Codex keep a reply under way too, and pay for it in capture size.**

- Claude is launched with `--include-partial-messages`, in every launch mode.
  Its capture then carries the Messages API's events as `stream_event` lines, which the fold
  names, and the text deltas since the model's latest `assistant` event or `message_start` are
  the reply under way (`vendor::claude::fold`).
  The `assistant` message the CLI writes itself to report an API error completes nothing, so the
  reply the error cut short stays under way.
  A successful `result` or the next CLI turn's `init` discards any buffered reply.
  One capture can hold [several CLI turns](0034-claude-input-held-by-its-supervisor.md).
  The fold skips text from subagents and hook continuations.
- A Codex turn driven over `codex app-server` no longer opts out of `item/agentMessage/delta`, and
  the driver writes each one as agentmux's own `agentmux.agent_message_delta` record, with its
  item's id (`appserver::translate`).
  The fold keeps deltas until their item completes as a reply or questions.
  A successful turn discards any deltas left by an abandoned draft from an earlier attempt.
  Every other delta stays suppressed: none of them is part of a reply.
- A Codex turn run with `codex exec` keeps none: `exec --json` writes no deltas.

The deltas are written as they arrive, one capture line each, rather than coalesced by the driver,
so what a cancellation freezes holds every delta the driver had read.

## Consequences

- A Claude capture is larger by a line per streamed delta, and a driven Codex capture by a line per
  token of each reply.
- A Claude or driven Codex turn cancelled or failed mid-reply ends with that reply as its last
  message; a completed turn shows no difference.
- A capture written before this change carries no deltas and folds as it did.
