# 58. Native delegate questions use the existing steer channel

**Status:** accepted · **Date:** 2026-12-02

[0033](0033-delegate-questions-surfaced.md) recorded the asynchronous question Codex reports.
[0034](0034-claude-input-held-by-its-supervisor.md) gave Claude a supervised stdin and kept
Claude as the sole writer of its capture. [#128](https://github.com/romnn/agentmux/issues/128)
extends question reporting to the other delegates.

## Decision

**Number every prompt within its captured turn.** A native request that is waiting for input also
gets a reply target made from its turn number and wire request id. The existing steer mailbox
carries either conversational text or an answer addressed to that target. The store checks the
current turn and the receiving driver checks the live request before sending. A reply contains
one answer per prompt, or declines the whole request.

**Answer conversational requests under their own protocol.** Claude's supervisor handles
`can_use_tool` for `AskUserQuestion` over stdio. Other tool approval requests from Claude are
denied. OpenCode opens the built-in question tool under the same read-only session rules and
answers `form.created` through the corresponding form endpoint. Plugin permission requests still
receive rejection. The Claude supervisor and OpenCode driver decline unanswered requests after
two minutes. The native tool result or form resolution closes the reply target in the fold.
Whether Claude took an answer is read from that same fold, as it is for a steer, so an answer is
never reported accepted while the transcript leaves it out.
Claude's control channel follows its opted-in session state to idle, with the result as the
fallback for older CLIs. Ordinary steering still ends at the first result.

**Keep the reporting available when no native answer can be delivered.** Codex's asynchronous
question keeps taking an ordinary steer or follow-up. Pi's four extension dialog methods also
carry guards, and the RPC has no way to distinguish those from a conversational question
([0051](0051-pi-loads-the-users-extensions.md)). The driver declines them while the fold records
their prompts. Startup dialogs still fail the turn because Pi cannot yet read the decline.

A loopback provider reproduces agy 1.5.22's headless `ask_question` behavior. Its step update omits
the prompt and agy records the native answer as skipped. The conversation transcript has the
arguments under the captured planner step's index. At settlement agentmux copies just the questions
matched to the captured turn. The questions append after the terminal footer so readers can keep using their byte cursors.
A later `follow_up` reaches the same conversation. This preserves
the headless launch and permissions in [0050](0050-agy-turns-take-no-steer.md).

## Consequences

The transcript, status and wait use the same question numbering. A timed-out or resolved request
remains visible and its native reply target closes. OpenCode 2.4.3 ends the turn as interrupted
when its question is dismissed. Answers to settled questions go through the
ordinary follow-up path. Reading an agy question requires the vendor's conversation log at
settlement. The stored question survives later log compaction or removal.
