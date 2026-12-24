# 69. A fork is a new consultation in a copy of the delegate's session

**Status:** accepted · **Date:** 2026-12-24

## Context

A follow-up changes the consultation it is asked in: everything asked later is asked after it.
A caller who wants several answers from the same point, or wants to try a question and take it back, had to pay for the whole consultation again.
`continue_fresh` ([0029](0029-continue-in-a-fresh-session.md)) starts a new consultation too, but its delegate reads the old transcript rather than remembering the work.

Every vendor CLI can branch a session, each in its own way.
Claude has `--resume <id> --fork-session`, Codex has `codex exec fork` and the app-server's `thread/fork`, and agy has ACP's `session/fork`.
pi and opencode keep the session in the consultation's own directory.

## Decision

**A fork is a follow-up that runs as the first turn of a new consultation.**
`RunStore::fork` (`crates/agentmux/src/run/fork.rs`) asks what a follow-up asks: the newest turn has settled, its delegate has gone, the session was saved and is still held.
The new record is the old one with an id of its own, so the model, account, pricing and permissions stay as they were pinned, and no model rule is applied a second time.

**A launch says whether it resumes a session or forks it.**
`FromSession` (`crates/agentmux/src/delegate.rs`) is `Resume` or `Fork`, and each launch path turns that into its CLI's own request.
For pi and opencode the store copies the session files, and the new consultation resumes the copy.

**The new consultation holds only its own turns.**
Copying the old turns into it was considered and dropped.
A turn's directory is evidence of one delegate process: its lock, its settlement, its place in the transcript and its share of the quota would each have needed a rule for turns that another consultation ran.
Instead the old transcript is copied beside the new one as `forked-from.md`, so it outlives the old consultation.

**It counts only what it spends.**
Claude and Codex report a session's running total, and a fork's goes on from the total of the session it forked.
The record keeps that total, and the accounting starts from it.
When the old consultation's newest turn reported none, the total is not known, so the fork's first report only sets where the next is counted from.

**The old consultation's next turn starts once every fork has read the session.**
The CLI of a Claude, Codex or agy fork reads the old session at some moment after its launch, and announces a session of its own after that, usually within seconds.
A turn the old consultation took meanwhile would change the session under it, and the fork would begin with part of a turn its record places it before.
So `fork` notes the fork in the old consultation, as `forking/<fork id>`, under the lock a turn is claimed under and before the fork's CLI is launched.
The supervisor of the old consultation's next turn, whether a follow-up, a queued one or an automatic resume asked for it, admits no delegate while a noted fork still reads (`admit` in `crates/agentmux/src/run/supervise.rs`), and asks again ten times a second.
It asks under that same lock, in the hold it starts the delegate in, so a note it reads is of a fork that was launched or never will be, and no fork begins between the look and the start.
A fork has read once its first turn announced a session, and will read nothing once its process has gone (`LockedRun::fork_reading`).
That is read from the fork's own turn, which outlives the caller, the fork's supervisor and its CLI, so the death of any of them changes nothing.
`fork` waits for nothing and returns at once, like `start`.
The next question is accepted at once too, and any number of forks read together.
The lock is held for each look alone: the old consultation is read, and its waiting turn cancelled, as ever.
A turn that forks nothing looks once whether there is a note, before its delegate starts.

Five other shapes were dropped:

- **Holding the old consultation's lock until the fork has a session.**
  Every `status`, `list` and `wait` of it would wait as long as the CLI takes to start, and a lock held across an await deadlocks the MCP server on one worker thread.
- **Letting the old consultation go on, and ending a fork that may hold part of the turn.**
  `fork` waited for the fork's session while the fork's supervisor looked, as the session was announced, whether the old consultation had taken a turn since.
  Two processes watched for one event: the caller could see the session and ask the next question before the supervisor had looked, and a CLI that left between two looks was never checked.
  The decision belongs to whoever starts the turn that would do the harm, which makes it once.
- **Refusing a follow-up while a fork reads.**
  A caller that forks and then asks at once, the ordinary sequence, would be refused by a race.
- **A second lock on the session, shared by the supervisors of forks and taken alone by a turn's.**
  The system releases it when a fork's supervisor dies, while its CLI reads on, and a supervisor that waits for a lock cannot see its turn cancelled.
- **Copying the vendor's session under the lock, as for pi and opencode.**
  That needs the layout of three private session stores, which change with the CLIs' releases.

## Consequences

- agy forks over ACP only, so a consultation with `workspace_write`, which runs headless ([0062](0062-agy-acp-answers-by-sandbox-mode.md)), is refused.
- A fork is taken after the newest turn. Codex could fork at an earlier one, the others could not.
- The footer of a fork's turn quotes the vendor's own figure, as every footer does, and for Claude's price and Codex's tokens that figure includes the session it forked.
- agy records an attached image by a path in the consultation it was attached in, so a fork loses it when that consultation is pruned.
- Both consultations work in the same directory.
- A turn asked of a consultation while a fork reads its session shows as running, and its delegate starts that much later.
  Its supervisor's log names the fork it waits for.
- A fork whose CLI never announces a session holds that turn up until the CLI has gone, so cancelling the fork lets it start.
- A consultation that was asked something runs, and is not forked until that turn has settled, even while the turn still waits for an earlier fork.
- A fork whose supervisor died between starting its CLI and recording it can never settle ([0025](0025-eager-settlement-and-terminal-waiting.md)), and nothing can go on with it.
  It is not waited for, although its CLI may still be reading.
- A store opened without a supervisor starts every delegate at once and waits for no fork.
  Only tests open one.
- Nothing holds back a session that is resumed outside agentmux.
- An agentmux from before this shows a fork without the line in its header that names the old consultation, counts what the old one spent as the fork's, and starts a turn without waiting for a fork.
