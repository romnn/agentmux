# 50. An agy turn takes no steer, because agy runs a line written mid-turn as a turn of its own

**Status:** superseded by [ADR 0059](0059-agy-turns-use-acp.md) · **Date:** 2026-12-01

## Context

agentmux launches agy as `agy --print= --input-format stream-json --output-format stream-json` and writes the question to its stdin as one `{"event":"user",…}` line.
agy's help says stream-json input "reads one NDJSON message per line from stdin and runs a turn for each", so its stdin could carry a steer the way Claude's does ([0034](0034-claude-input-held-by-its-supervisor.md)), if agy took a line written while a turn runs into that turn ([#114](https://github.com/romnn/agentmux/issues/114)).

On agy 1.5.20 it does not.
A turn was asked to read six files one tool call at a time, and a second user line was written while it read the first.
The turn made five more model calls without it and ended with its own `result`.
Only then did the line appear, as the `user_input` step of a new turn in the same conversation, which answered it with a second `result`.
agy's stream input knows only the `user` event, with no field that asks for a line to interrupt or join the running turn.

## Decision

**`steer` refuses an agy turn, and the refusal says why and what to do instead:** wait for the turn and ask with `follow_up`, or `cancel` it and go on with `continue_fresh`.
agentmux does not offer a queued line under the name `steer`, since it would reach the delegate only after the turn it was meant to change, and the caller would wait on a turn agentmux then had to split in two.
agy's stdin stays as it is: the question, then end of input, which ends the session once the turn is over.

## Consequences

- A long agy turn that drifts can only be waited on or cancelled.
- A later agy that takes a line into the running turn would make steering possible; this record is the measurement to repeat before building it.
