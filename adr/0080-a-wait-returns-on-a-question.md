# 80. A wait returns on a delegate's question unless it is told to wait for settlement alone

**Status:** accepted · **Date:** 2026-12-28

## Context

A wait returned only on settlement ([0025](0025-eager-settlement-and-terminal-waiting.md)), and hearing of a delegate's question took an option on it ([0033](0033-delegate-questions-surfaced.md)).
A caller had to know of the option, and nothing it was likely to read named it: the next step every launch prints left it out, and a host that shortens the MCP instructions cut them off before they came to it.
One caller ran about 20 delegates, each with a plain wait in the background.
Four of them asked something, and nobody noticed for between 42 minutes and two and a half hours.
Claude, opencode, agy and pi hold a question for two minutes only ([0058](0058-native-delegate-questions.md)), so there a plain wait told of it once it could no longer be answered.

A missed question looks like a delegate that is still working.
A caller that is woken and did not expect it sees at once that it was.

## Decision

**Every wait returns on settlement or on a question, whichever comes first.**
That holds for the MCP `wait` tool and for `agentmux wait`, which exits 12 on a question.
A caller that wants settlement alone says so, with `until_settled` or `--until-settled`.
`RunStore::wait_for` is the one wait behind both, and each turn it waits for carries which of its questions end the wait (`WakeOn`).
The option that used to ask for this is still accepted and does nothing.

**Each question knows whether its caller has replied to it** (`AskedQuestion::reply`), and `wait`, `status` and `list` all go by that.
The fold sets it from what happened to that question:

- *Given*, once the caller answered or declined that very question.
  It says nothing of the others: a delegate can hold several at once, and one that nobody answered in time has had no reply because another got one.
- *Presumed*, once a steer that names no question, or a follow-up, came after it, as [0040](0040-a-caller-message-after-a-question-is-reported.md) has it.
  One that still waits for a reply of its own is left out.
- *Declined on arrival*, when agentmux declined it as it came: a dialog a pi extension did not mark as a question ([0072](0072-a-pi-dialog-marked-as-a-question-waits-for-the-caller.md)), which may be a guard's, or a form agy sent for something else than a question.
  No caller could answer it, and an extension that guards every command would end a wait at each.
- *Missing* otherwise.
  So a question agentmux declined because nobody answered it still ends a wait begun afterwards.

One count for the turn, of the questions before its last steer, was dropped: an answer to one question moved it past the others.

**A question ends a wait while its reply is missing**, so a caller that answers simply waits again.

**A caller's decline is a reply.**
pi and agy turns recorded one, while a Claude or opencode turn only closed the question, as for one nobody answered in time.
For Claude the fold knows it by the words agentmux gives Claude for it, which Claude ends its question tool with, and for opencode the driver writes it.

**A caller can say how many questions it has seen, and is then told of every later one** without a given reply, even if a steer came after it (`WakeOn::QuestionsAfter`).
Such a steer may have been written before the caller knew of the last question it follows.
The answer that hands questions over prints that call, which is right whether the caller replies or leaves them unanswered, and a reply for each request that waits for one.
Questions are numbered within a turn, and agentmux begins turns of its own ([0027](0027-automatic-resume-after-overload.md)), so a count is taken only together with its turn: it could otherwise pass over the first question of the next one.

**A wait on several consultations returns on the first that asks, in the order they were named.**
Another that asked too ends the next wait at once.
There a count names its turn as `RUN:TURN=N`, so that one command goes on waiting for them all.
Two commands, one for the consultation that asked and one for the others, were dropped: each question left unanswered would have added a process to watch.

**The MCP instructions say this beside what they say of waiting**, near their start, where a host that shortens them still delivers it.

This supersedes what [0025](0025-eager-settlement-and-terminal-waiting.md) and [0033](0033-delegate-questions-surfaced.md) say of the option, and of [0040](0040-a-caller-message-after-a-question-is-reported.md) that a wait hands over a question whatever followed it, and that the unreplied questions are always the newest.

## Consequences

- The exit of a background `agentmux wait` no longer means that the turn is over.
  A script that treats it so has to handle 12, or pass `--until-settled`.
- A steer that was sent and never confirmed is not in the capture, so a plain wait after it returns on the question again.
- A caller that steers a Codex delegate about one question while it asks the next, and then waits without a count, is not returned the second by the wait.
  The steer's own answer lists it, as `status` does.
- Every wait now reads the capture of each running turn it waits for every two seconds.
  Measured with `status`, process start included, a usual one of 0.4 MB takes about 10 ms, and the largest of a store that holds 1,147, 6.9 MB, about a tenth of a second.
