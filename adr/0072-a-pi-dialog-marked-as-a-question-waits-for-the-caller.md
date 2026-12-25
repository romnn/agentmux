# 72. A pi dialog its extension marks as a question waits for the caller

**Status:** accepted · **Date:** 2026-12-25

## Context

[0051](0051-pi-loads-the-users-extensions.md) declines every dialog a pi extension opens, because a guard that asks for permission and an extension that asks about the work send the same request.
So an extension that lets the model ask the user something never got an answer, while Claude, opencode and agy delegates ask the caller ([0058](0058-native-delegate-questions.md)).

What pi 1.7.0's RPC mode does with a dialog, read from its source:

- The request holds `id`, `method`, `title` and, by method, `options`, `message`, `placeholder`, `prefill` and `timeout`.
  Nothing says what the dialog is for.
- Several dialogs can be open at once, each answered by its id.
- Once a dialog's `timeout` has passed, or its extension aborted it, pi goes on without an answer and ignores one that still comes.
  It reports neither.
  An `editor` has no `timeout`.
- pi confirms no answer.
- `abort` leaves a dialog open, and the run waits for an extension that waits for it.

## Decision

**The extension says so, in the title.**
A `select`, `input` or `editor` whose title begins with `[agentmux:question] ` is a question to the caller.
The extension's author knows what the dialog is for, and the title is the only field that can carry it.
A guard that uses the same words without the mark is declined.
A key in the machine file, or a list of trusted extensions, was dropped: neither can tell two dialogs of one extension apart.

**A `confirm` is always declined.**
It is what guards open, and an extension can offer a yes and a no in a `select`.

**The driver holds a marked dialog, and says so in the capture.**
It writes `agentmux.question` around pi's request in place of the request alone, then `agentmux.answer` or `agentmux.question.closed`.
The fold offers a reply target for the first and closes it at the others, so a dialog the driver declined never looks as if it took an answer.
It holds one only while the turn's model run is on.
Before that a caller's answer is refused, while pi would answer nothing until the dialog closed.

**It ends as the other delegates' questions do.**
The caller answers or declines it with `steer --reply-to`, and it is declined after two minutes, or after the dialog's own `timeout` when that is shorter, counted from when the driver read it.
An answer is served while pi has not answered a steer, since an extension that looks at the steer first may be the one that asks.
A cancellation declines the held dialogs together with its `abort`.

**An answer is accepted once it is sent and recorded**, as agy's is, since pi confirms none.
The answer to a `select` must be one of its options: pi would hand the extension any text, which its own dialog never returns.

## Consequences

- An extension that wants to ask in both places marks its titles only under agentmux, which `AGENTMUX_DELEGATE` in its environment tells it.
- An extension can dismiss its own dialog early, which pi does not report.
  The question then stays open here until its time is up, and an answer to it is sent and never read.
  So `steer` says that a reply was sent, not that the delegate took it.
- An extension that marks a request for permission has the caller asked for it.
