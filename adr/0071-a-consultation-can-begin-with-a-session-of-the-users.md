# 71. A consultation can begin with a session agentmux did not start

**Status:** accepted · **Date:** 2026-12-25

## Context

A user talks to a vendor's CLI in a terminal, and then wants agentmux to go on from there.
Until now that took a handoff written by hand, since agentmux only goes on with sessions of its own consultations.

Such a session belongs to its user.
It may be open, in the middle of a turn, or have worked in another directory, and agentmux holds no record of any of its turns.

## Decision

**It is forked, never resumed.**
The consultation's first turn forks the session, as [0069](0069-a-fork-is-a-consultation-in-a-copy-of-the-session.md) forks a consultation's, and every later turn resumes the fork.
The user's session is only read, so there is no second writer to refuse or to wait for.

**The fork ends at the last completed turn.**
A turn that runs there, or was cut off, would hand the delegate half a thought.
Codex names the turns of a thread with their states, and `thread/fork` takes the turn to end at, so the user may go on in the session while it is forked.
A session without a completed turn is refused.

**The session must have worked in the consultation's directory.**
Its delegate knows files by what it read there, and would take another checkout's for them.
Codex forks a thread into any directory, so the driver compares the two before it asks for the fork.

**Only Codex over its app-server can begin this way.**
The record names the session, and the first turn's launch reads it from there (`Meta::native_source`), so no other CLI's command is ever built with it.
Every launch but that one is refused before a vendor's home or login is touched (`refuse_native_fork` in `crates/agentmux/src/run/spawn.rs`).
The app-server answers where a thread worked and which turns it completed (`thread/read` and `thread/turns/list`), and `last_completed_turn` in `crates/agentmux/src/appserver/driver.rs` asks it.
For the other CLIs, and for `codex exec`, both would have to be read from private session files, whose layout changes with their releases.

**The record names the session and holds none of its history.**
`forked_from` in `status` and in `meta.json` is a turn of a consultation or a session (`ForkOrigin`).
The transcript names the session, and says that it does not hold its history and that codex's figures include its usage.
Copying the history into the transcript was dropped: agentmux could not say which of it the user, a hook or a tool had written, and it would read as output of the consultation.

**What it had spent is unknown.**
Codex reports a thread's running total, which goes on from the session's.
The accounting begins from an unknown total, as for a fork whose source reported none, so the first turn's report only sets where the next is counted from.

## Consequences

- The first turn's usage is missing from the consultation's total, which `status` says is incomplete.
  Its footer quotes codex's figure, as every footer does, and that includes the session's.
- An isolated Codex delegate is refused, since it runs with `codex exec`.
- The session is looked for in the Codex home of the account the consultation runs as.
  One that is not there fails the first turn with codex's own message.
  A home that several logins share holds the sessions of all of them.
- A session is checked by the driver, after the consultation was recorded, so one that cannot be forked leaves a failed first turn.
- Only the newest page of a thread's turns is looked at, so a session whose last turns were all cut off is refused although an earlier one was completed.
