# 43. An agy delegate reads the whole disk, and a turn that only worked can be continued

**Status:** accepted · **Date:** 2026-11-30

## Context

[0035](0035-agy-isolation-through-a-home-of-its-own.md) and
[0041](0041-agy-writes-through-its-terminal-sandbox.md) let an agy delegate read only its working
directory and the directories a turn was granted. Headless agy cannot ask for an approval, so it
denies the call, and then ends the turn without an answer
([#80](https://github.com/romnn/agentmux/issues/80)). One read outside the working directory
therefore ended a consultation's work, and agentmux refused the follow-up as well. A turn that only
called tools left no messages, and so counted as one in which the delegate said nothing. A Codex
delegate in `read_only` or `workspace_write` reads the whole disk.

## Decision

**Every agy mode allows `read_file(*)`**, as a Codex delegate reads the whole disk. A directory a
turn must read, such as a continued consultation's, needs no `--add-dir` or `read_file(<dir>/)`
rule. Writes are unchanged. `workspace_write` keeps `allowNonWorkspaceAccess: false`, which also
holds agy's own file tools to the working directory for writes. `danger_full_access` sets it to
`true`: that mode already runs every command unconfined, and a denied native write would end the
turn there too.

**A turn whose delegate called a tool counts as part of a conversation that can be continued.**
`Turn::used_tools` is set by every vendor's fold when it sees a tool call. The resumability check
`resumable_session` counts it beside the delegate's messages and a recovered reply. The vendor
still has to hold the session, so a turn that never reached the model is still not continued.

## Consequences

- An agy delegate can read anything the user can, credentials included, as a Codex delegate can.
  This supersedes 0035's and 0041's read limits. Their write rules stand.
- A launch no longer passes `--add-dir`, and only the working directory has to be nameable in a
  rule (`DelegateError::AgyPathUnnameable`).
- A call agy would have to ask about still ends its turn, which agentmux cannot change; a call a
  deny rule refuses does not ([0053](0053-agy-ask-rules-carried-as-deny-rules.md)). The follow-up
  now continues the conversation that holds the turn's work.
