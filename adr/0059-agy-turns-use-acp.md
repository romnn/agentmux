# 59. Antigravity turns use ACP and can be steered

**Status:** accepted · **Date:** 2026-12-03

## Context

[0050](0050-agy-turns-take-no-steer.md) measured how the headless Antigravity CLI handles an instruction written mid-turn.
It runs that instruction as a follow-up.
Antigravity 1.5 adds an ACP v1 server that can redirect active work when it receives another prompt.
A live test on 1.5.22 confirmed that the first prompt returns `end_turn` as the second takes over.

## Decision

**Agentmux drives Antigravity 1.5.15 and newer through the official Rust ACP SDK.**
That release keeps a prompt open while its background work can still wake it.
Each delegate process opens or resumes one native session and accepts instructions through the existing steer mailbox.
The driver keeps the logical turn open through the incoming prompt's result when Antigravity yields the original prompt to it.
A rejected replacement leaves any active prompt running.
ACP has no atomic steer-only request, so AGY can take an instruction as its next native prompt if the previous prompt ends in transit.
Agentmux keeps that response within the current consultation turn and sums the usage each request reports.
A silent prompt times out after 15 minutes without model or tool progress, with the timer paused while a reported tool is active.

The headless interface stays available with `[agy.defaults] launch = "headless"`.
That ACP drives every turn is superseded, for `workspace_write` turns, by
[0062](0062-agy-acp-answers-by-sandbox-mode.md): they run headless.
Agentmux also uses it when the installed version is unknown or predates 1.5.15.
Both interfaces use the same conversation store.

ACP accepts the effective policy from a private settings file under `--gemini-dir`.
The driver carries forward the selected profile's settings and overrides the same permission and credit settings as headless.
The profile's conversations and artifacts stay in their native locations.
The driver gives AGY a private scratch directory because AGY treats its temporary directory as writable even when a client declines file writes.
With private scratch, a read-only live turn could no longer write into a checkout under the host's temporary directory.

## Consequences

- Antigravity responds to `steer` without cancelling the session.
- ACP usage covers individual turns, while headless usage reports a session total.
- Some provider failures arrive over ACP as a warning followed by `end_turn`.
  Agentmux checks the terminal error step in AGY's native transcript, starting after the last step present before the prompt.
  A recognized terminal warning also fails the turn if the native transcript has no error step.
  Only native or structured error evidence can schedule a quota resume.
- MCP servers running an earlier release need to restart on 0.6.0 to read ACP captures.
