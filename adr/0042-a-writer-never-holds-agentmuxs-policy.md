# 42. A delegate that may write is refused a directory that holds agentmux's policy or state

**Status:** accepted · **Date:** 2026-11-29

## Context

Codex's `workspace_write` ([0026](0026-delegate-permissions.md)), agy's
([0041](0041-agy-writes-through-its-terminal-sandbox.md)) and Claude's edit-permitting modes let a
delegate write its working directory, which the caller chooses.
Nothing checked what that directory held.
Started in the home, or in a checkout holding the file `AGENTMUX_CONFIG` names, a delegate could
raise `max_sandbox` in the machine file, which the next follow-up reads again, or rewrite other
consultations' records in the state directory.

## Decision

**A delegate that may write its working directory is refused one that holds
agentmux's policy or state** (`RunStore::refuse_writable_policy`,
`RunError::WorkingDirectoryHoldsPolicy`).
`Delegate::writes_working_directory` names those: Codex and agy under `workspace_write`, and Claude
in any mode but `plan` and `bypassPermissions`, since its tool lists can allow edits in each.
The full-access modes write anywhere by the owner's choice, so a check of the working directory
would only pretend to confine them.

The directories checked are the working directory and, for Claude, the earlier consultation's
directory a continuation is given with `--add-dir`, which Claude may edit as it edits the working
directory; agy's write modes grant it by a read rule instead.
They are refused when they hold the state directory, or lie inside it, or hold a place the machine
file is read from: the one `AGENTMUX_CONFIG` names, or else every fallback, since a file created at
any of them would be read.
Paths are compared with their symlinks resolved as far as they exist, and every symlink on the way
to the machine file or the state directory counts where the link is, which a writer could
replace, as well as where it points.
The check runs where a consultation starts and before every follow-up.
On Unix the working directory is recorded canonical, so the check and the launch of every turn use
one place; Windows keeps it absolute, since a canonical path's `\\?\` prefix would reach the CLIs.

## Consequences

- A builder runs in a project directory, not the home.
- A Claude continuation in an edit-permitting mode is refused; a new `start` that quotes what it
  needs of the earlier consultation is not.
- What a CLI makes writable besides is not seen: the temporary directories Codex's
  `workspace_write` adds, which hold agentmux's state only where `AGENTMUX_STATE_DIR` points
  there, and `writable_roots` in the user's Codex configuration.
- A consultation started before its working directory was recorded canonical, or on Windows,
  runs in the directory as spelled, where a link re-pointed between a turn's check and its launch
  is not seen.
- An automatic resume relaunches as the turn it continues ran, without the check: its supervisor
  has only the delegate's filtered environment, which does not name where the machine file is.
- `a_writer_is_refused_a_working_directory_holding_agentmuxs_policy`
  (`crates/agentmux/tests/permissions.rs`) pins the refusal.
