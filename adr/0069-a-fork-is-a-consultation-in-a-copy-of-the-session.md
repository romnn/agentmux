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

**A fork that may hold part of a later turn is ended.**
The CLI reads the old session at some moment before it announces its own, and the old consultation can be asked something meanwhile.
`fork` returns once the new session is announced, usually within seconds, so a caller that asks one thing after another never gets there.
For the others, the fork's supervisor looks once, as the session is announced, whether the old consultation has taken a turn since, and if so stops the fork and says to make it again.
Holding the old consultation's lock over that time was tried first and dropped: every `status` and `list` that reads it would wait as long as the CLI takes to start.

## Consequences

- agy forks over ACP only, so a consultation with `workspace_write`, which runs headless ([0062](0062-agy-acp-answers-by-sandbox-mode.md)), is refused.
- A fork is taken after the newest turn. Codex could fork at an earlier one, the others could not.
- The footer of a fork's turn quotes the vendor's own figure, as every footer does, and for Claude's price and Codex's tokens that figure includes the session it forked.
- agy records an attached image by a path in the consultation it was attached in, so a fork loses it when that consultation is pruned.
- Both consultations work in the same directory.
- An agentmux from before this shows a fork without the line in its header that names the old consultation, and counts what the old one spent as the fork's.
