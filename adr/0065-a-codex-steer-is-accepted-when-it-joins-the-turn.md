# 65. A Codex steer is accepted when its message joins the turn

**Status:** accepted · **Date:** 2026-12-23

## Context

[0018](0018-codex-app-server-driver.md) accepted a steer once codex answered `turn/steer` with the
expected turn.
That answer says only that codex queued the instruction.
A turn that ended first, or a codex that died, left a steer reported as delivered, and shown in the
transcript, that the delegate never read.

`turn/steer` takes a `clientUserMessageId`, and the `userMessage` item the instruction becomes
carries it back as `clientId`.
Measured with codex-cli 0.179.0: of two steers with the same text, sent just after a command that
ran for 45 seconds had started, both were answered within 0.2 seconds, and their items followed 0.2
and 1.8 seconds after they were sent, each with its own id, while the command still ran.

## Decision

**The completed `userMessage` item with a steer's id is what accepts it.**
The driver sends each steer under the key its mailbox gives it, records the steer in the capture
when that item arrives, and only then answers the sender.
The transcript therefore shows the instruction where it joined the conversation, and identical
steers are told apart.

**The answer to `turn/steer` can only refuse.**
A refusal is passed on with codex's reason.
Any other answer means only that no refusal will follow, so the driver does not read what it says.
Codex can end the turn before it refuses a steer that came too late, so the driver waits up to
`DriverTimeouts::steer_settlement` after the end for each steer codex has not answered.

**A steer that was not seen to join is unconfirmed,** whether the turn ended, was cancelled, or
codex left.

## Consequences

- A steer waits for codex to give it to the delegate, so one that codex holds for longer than
  `steer` waits is reported unconfirmed and can still be accepted into the transcript later.
- A codex that does not send `clientId` back leaves every steer unconfirmed.
  Matching by text or by order instead would bring back the mistaken acceptance.
