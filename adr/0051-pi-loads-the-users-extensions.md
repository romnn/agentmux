# 51. A pi delegate loads the user's extensions unless the owner or the caller says not to

**Status:** accepted · **Date:** 2026-12-01

## Context

[0037](0037-pi-driven-over-rpc-with-the-users-configuration.md) launched every pi turn with `--no-extensions`, so a guard the user runs as a pi extension, such as a policy hook on `tool_call`, never saw a consultation's tool calls, while an inheriting Codex or agy delegate runs the user's hooks ([#118](https://github.com/romnn/agentmux/issues/118)).
Some users want a delegate that runs nothing of theirs, others want their guards in every consultation.

What pi 1.7.0 does with extensions loaded, measured over `pi --mode rpc`:

- **Tools.** `--tools read,grep,find,ls` is an allowlist an extension cannot widen: one that registers a tool and calls `pi.setActiveTools(["read","bash","write",…])` ends with `["read"]` active.
  MCP tools are the exception pi documents, kept unless an entry names `mcp__`; `--no-mcp` keeps pi's built-in MCP from connecting at all.
  An extension can still replace an allowed tool, or act in a hook, with the user's own permissions.
- **Dialogs.** `select`, `confirm`, `input` and `editor` arrive as `extension_ui_request` and block until an `extension_ui_response` with the same `id`; `cancelled: true` gives the extension `false` or nothing.
  pi reads its input only once it has started, so a dialog an extension opens while pi starts can never be answered.
- **Messages.** An extension can queue a `user` message with `pi.sendUserMessage(…, {deliverAs: "steer"})`, which pi delivers exactly as it delivers a caller's steer.
  pi announces each change to its steering queue in `queue_update`, listing the whole queue, before it answers the `steer` command that changed it; the entry is the text pi will deliver, after an extension's `input` handler rewrote it, and pi itself dequeues by that text.
  A steer an extension's handler consumes is answered `handled` and never delivered.
- **Runs.** An extension can start a model run of its own.

## Decision

**A pi delegate loads extensions unless `enable_extensions` is `false`.**
The caller sets it with `enable_extensions` or `--enable-extensions[=BOOL]`, and the machine file with `[pi.defaults] enable_extensions`; unset, it follows `ignore_user_config`, which a pi delegate always leaves inheriting, so extensions load wherever `[pi.limits] allow_extensions` allows them.
`allow_extensions = false` turns them off for a consultation that names nothing and refuses one that asks for them.
A start records the choice; a record from before it, which ran without extensions, keeps running without them.
Without extensions a launch passes `--no-extensions`, as before; with them, `--no-mcp`.

**The driver tells a steer from an extension's message by the text pi queued it as.**
The `queue_update` that grows pi's steering queue while a steer awaits pi's answer names the steer's text as pi will deliver it.
A user message after the question takes the oldest steer pi answered `queued` when its text is that one; any other is an extension's, which the fold shows as injected context, as a `custom` message is.
A steer is never taken before pi's answer, since an extension's input hook can deliver a message of its own while it decides to consume the steer, which pi then answers `handled`, and a steer answered `handled` is rejected.
Once pi took a user message nothing matched, a steer it was not seen to take is unconfirmed rather than rejected, since pi may have delivered it changed, as it does when an input hook attaches an image.
One rule covers both modes: without extensions every queued entry is a steer.

**An extension's dialog is declined at once**, under its own id, and the fold notes it.
One its extension marked as a question waits for the caller instead ([0072](0072-a-pi-dialog-marked-as-a-question-waits-for-the-caller.md)).
**What an extension does before the question's run fails the turn**, saying why: a dialog while pi starts, and a run pi starts before it answered the question `started`, such as the one an extension command the question names starts, whose end would read as the answer's and is kept out of the capture.

## Consequences

- A guard extension sees the consultation's tool calls, and one that asks the user is told no.
- An extension runs as the user's own code: the read-only promise covers which tools the model is offered, not what an extension does.
- An extension that queues a message in the instant between a steer and pi's answer to it could have its text taken for the steer's; an extension that queues the same text as a waiting steer could take its place.
- A follow-up that changes the choice says so in the transcript, as the delegate line names it.
- The default changed, so an existing machine's pi consultations load extensions until `[pi.defaults] enable_extensions = false` says otherwise.
