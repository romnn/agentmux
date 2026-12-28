# 40. A question a steer or follow-up followed is reported as such, and `list` counts only the others

**Status:** accepted · **Date:** 2026-11-29

## Context

[0033](0033-delegate-questions-surfaced.md) surfaces a delegate's questions as asked, never as
answered, and `list` counted every question a consultation ever asked.
A caller polling `list` then could not tell a question it answered hours ago from one just asked,
and had to open `status` for every flagged run.
Whether a reply answered a question stays unknowable: a steer or follow-up is plain text that names
no question.
Whether one came after it is known, because the transcript records both.

## Decision

**A question is followed by a caller message when the caller's last message came after it.**
The caller's messages are the steers the capture recorded, which the driver writes once Codex has
accepted one ([0018](0018-codex-app-server-driver.md)), and the follow-ups the caller started.
An automatic resume ([0027](0027-automatic-resume-after-overload.md)) and a hook are not the
caller, so they leave a question unreplied; a steer into an automatically resumed turn counts.
A follow-up counts from the moment it is recorded, even if it fails before its delegate starts,
because the caller has replied and that turn's own failure is reported.

**The questions no caller message followed are always the newest, so one count says which.**
The codex fold notes on the turn how many questions came before its last recorded steer, and the
turns are walked once: a follow-up resets the count, a steer leaves only the questions after it, and
every other question adds to it.
Superseded by [0080](0080-a-wait-returns-on-a-question.md): each question carries whether it has had
a reply, and the answer to one says nothing of another.
Nothing new is stored: it is derived from the capture on every read, as the rest of the
transcript is.

**Reports.**
`status` keeps listing every question in `delegate_questions` and adds
`unreplied_delegate_questions`; each question its header shows that a caller message followed says
so.
`list` keeps `delegate_questions`, the total, adds `unreplied_delegate_questions`, and its text
names only the unreplied ones.
A wait is unchanged: `--or-delegate-question` hands over every question beyond
`delegate_questions_seen`, and a settled wait lists its turn's questions, whatever followed them.
Superseded by [0080](0080-a-wait-returns-on-a-question.md) too: a wait on a running turn passes over
a question a steer has followed, unless the caller says how many it has seen.

## Consequences

- A steer sent while the delegate was asking a question can be recorded either side of it, in the
  order the driver read the server's messages; one recorded before leaves the question unreplied.
- A steer the server never accepted is not in the capture, so it replies to nothing.
- `a_steer_or_follow_up_after_a_question_leaves_it_replied`
  (`crates/agentmux/tests/settlement.rs`) pins the count.
