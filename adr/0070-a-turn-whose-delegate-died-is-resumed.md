# 70. A turn whose delegate died in the middle of it is resumed

**Status:** accepted · **Date:** 2026-12-24

## Context

A delegate's CLI can die in the middle of a long turn: killed for memory, or by a crash of its own.
agentmux kept what it had written, but settled the turn as `launch_failed`, the kind of a CLI that never started, and left the consultation there.
Its session is usually saved, so a follow-up that says to continue carries on, as after an overload ([0027](0027-automatic-resume-after-overload.md)).

## Decision

**A delegate that died after it had said or done something in the turn was interrupted.**
`FailureKind::Interrupted` is decided as the turn settles (`crates/agentmux/src/run/settle.rs`), from an exit with no end of the turn before it and from the delegate's own words or tool calls in the turn, half a reply and a tool that had only started included.
What a driven session says before it takes the question belongs to an earlier turn and does not count.
One that died in silence stays `launch_failed`: nothing shows that it was ever asked, so nothing is sent in its place and the caller asks again.
Every launch reaches that one place, because a driver whose CLI has gone exits with an error too.

**Its supervisor resumes it, as after an overload.**
The same schedule, conditions and `cancel` apply (`crates/agentmux/src/run/auto_resume.rs`), and the prompt itself is never sent again.
Only the message differs: it tells the delegate that its process died, and to look at what its last command or edit left behind before repeating it.
A session can hold a tool call without its result, which says nothing of whether the call took effect.

**It stops after three automatic resumes in a row,** whatever each was for, where an overload may take twelve.
A crash that repeats is no passing condition, and each one costs what its turn spent.

**That the session holds the question was measured.**
The scripted-model tests kill the installed CLI with `SIGKILL` after its first tool call, a second after it asked the model again, and the resumed turn must show the model the question and the call.
It does for Claude, Codex over the app-server and with `codex exec`, agy over ACP and headless, pi and opencode.
Reading each vendor's store for the exact prompt was considered and dropped: it would be a parser for each private format, to rule out a gap of a fraction of a second.

## Consequences

- Claude 2.1.358 asks the model before it has saved the turn. Killed at once in a consultation's first turn it left no session in 8 of 8 runs, and killed 100 ms later it left a whole one in 8 of 8. Without a session the resume fails, and says so.
- A turn whose supervisor died with it, as in a reboot, is not resumed. The next read settles it as interrupted, and a `follow_up` continues it.
- A delegate killed by hand is resumed like one that crashed. `cancel` is how to stop one.
- A driver that gives up on a CLI it no longer understands ends the turn the same way, so such a turn is resumed up to three times too.
- pi announces its session only as its driver closes, so when that driver dies in a consultation's first turn no session is known, and the turn is left to the caller.
  In a later turn it is known, and the turn is resumed: the CLI goes with its driver, and its session holds the question.
- An agentmux from before this cannot read a turn settled as `interrupted`.
