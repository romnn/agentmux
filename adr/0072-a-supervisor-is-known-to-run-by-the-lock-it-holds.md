# 72. A supervisor is known to run by the lock it holds

**Status:** accepted · **Date:** 2026-12-24

## Context

While a turn's supervisor runs, every other reader leaves the turn to it ([0025](0025-eager-settlement-and-terminal-waiting.md)), and a reader used to find out by looking up the supervisor's pid.
A shell in Codex's sandbox on Linux has a process table of its own, as a container has, and finds none of the turn's processes there.
Such a reader took the supervisor and its delegate for gone.
On a store it could write it settled the running turn as failed, or removed it, and `agentmux wait`, which Codex is told to run as a shell command, ended at once.

## Decision

**A supervisor holds `supervisor.lock` in its turn's directory for as long as it lives**, a wait for an automatic resume included (`RunStore::take_supervisor_lock` in `crates/agentmux/src/run/supervise.rs`).
The operating system releases an advisory lock when its holder exits, however it exits.
A reader in another process table sees it held, also on a read-only mount, where it can open the file and ask for a shared lock.
A supervisor runs while its lock is held or its pid is found (`RunStore::supervisor_runs` in `crates/agentmux/src/run/mod.rs`).
The pid still decides for one that has not taken its lock yet, and for one an older agentmux started, which never does.

**A supervisor that holds its lock and cannot be found says that the reader cannot see the turn's processes**, so that reader does not take the delegate for gone either (`RunStore::runs_out_of_sight`).

Recording the PID namespace beside each pid was considered and dropped.
A namespace that is not the reader's own may still be there or have ended with its container, and a turn whose container has gone would then never settle.

## Consequences

- `wait`, `status`, `list` and `prune` leave a running turn alone wherever they run, and `cancel` from such a reader leaves the stop to the supervisor and returns once it has settled the turn.
- A reader that cannot find a turn's processes still takes them for gone when nobody holds the lock: once the supervisor has died, although its delegate may be running, and in the moment before a supervisor just launched has taken it.
- The worker of a follow-up queue holds no such lock, so such a reader reports it as stopped, and resuming the queue from there starts a second one.
- A store shared between machines whose file system does not share locks is read as before.
