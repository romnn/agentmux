# 60. Steers and queued follow-ups are separate consultation operations

**Status:** accepted · **Date:** 2026-12-03

A caller either wants a correction in a particular running turn or wants a separate turn once
the current work settles. [0059](0059-agy-turns-use-acp.md) records why an Antigravity steer can
cross its native prompt boundary. Claude's streaming input has a similar boundary.

**The run store owns delivery intent and consultation state.** The CLI and MCP server share its
operations. A numbered steer targets the observed turn under its run lock and requires a
transport that cannot turn the request into another native prompt. Unnumbered steers retain
their existing delivery semantics. Clients that render their own views can read a typed
consultation snapshot with the status, transcript, and latest reply fragment.

The follow-up queue persists alongside the consultation. Dispatch holds the same run lock as a
manual follow-up and uses the same account, permissions, and configuration checks at launch.
The next turn records its queue entry before its supervisor can start the delegate, so recovery
can identify a launch even if the worker exited before removing the pending entry.

Queue dispatch survives the caller's exit. It waits for successful settlement and gives
scheduled automatic recovery precedence. Failure or cancellation holds the queue. An explicit
resume can retry dispatch after a resumable failure. Pending entries can be withdrawn until
their turns are claimed for launch.
