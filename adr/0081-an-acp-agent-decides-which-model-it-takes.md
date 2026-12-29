# 81. An ACP agent decides which model and effort it takes

**Status:** accepted · **Date:** 2026-12-29

## Context

An ACP agent lists its models and efforts as a session begins, and agentmux refused a turn that named another one ([0075](0075-acp-agents-from-the-machine-file.md)).
An agent can still be finding its models then ([#271](https://github.com/romnn/agentmux/issues/271)).
With twelve opencode 2.5.1 sharing two cores, the first list lacked the configured model in 24 of 24 sessions, and setting it at once anyway worked in all 24.

The default model of that first list was no better.
Of five sessions that named no model, three began with a default that did not answer.
The one that did was announced during the prompt, before the first text.

## Decision

**The agent is asked for the model and the effort a turn names, and its answer decides.**
The list only says which option to set.
A turn the agent refuses fails before its question is sent, with the agent's reason first and then what it was asked for and had offered.
The kind of failure is read from the agent's reason alone, as the names beside it can hold any word.

**A turn that names no model is said to be answered by the last one the capture holds from before the agent's first text or tool call.**

This supersedes the rule of 0075 that a turn is refused for what the first list lacks.

Waiting for the list to be complete was dropped: ACP has no sign of it.

## Consequences

- An agent that accepts a value it does not have is asked the question. The transcript names the model it says it is set to.
- An effort without a model is refused when the first default takes none, as there is then no option to set.
- An announcement in the instant between the session's start and the prompt is lost, and the transcript then names the first default.
