# 79. The machine file says which Claude calls a caller may preapprove

**Status:** accepted · **Date:** 2026-12-24

## Context

Claude runs a preapproved call without asking, also in a permission mode that would deny it otherwise.
So `allowed_tools` decides what a delegate does on the owner's machine as much as the permission mode does.
[0026](0026-delegate-permissions.md) bounds the mode by the machine file, and had no limit for the list.

## Decision

**`[claude.limits].allowed_tools` names the calls a caller may preapprove.**
A request that names another is refused by the one check every limit goes through (`ClaudePolicy::hold` in `crates/agentmux/src/config/permissions.rs`).

**Where it is not set, the calls `[claude.defaults].allowed_tools` lists are the limit.**
The owner wrote those too, and without a machine file there are none.

**Entries are compared as written.**
Whether `Bash(git diff *)` lies within `Bash(git *)` is a question of Claude's own rule language, which agentmux does not interpret.

**`tools` has no limit.**
A call that is offered but not preapproved is left to the permission mode, which has one.

## Consequences

- A caller that needs a call preapproved asks the owner to list it, and the refusal names the key.
- The limits are current before every turn, so a consultation that started with other calls is refused its next turn until it asks for fewer or the owner lists them.
