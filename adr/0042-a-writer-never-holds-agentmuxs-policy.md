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
The check runs where a consultation starts, before every follow-up and before an automatic
resume.
The working directory is recorded as the check resolves it, so the check and the launch of every
turn use one place; on Windows without the `\\?\` prefix of a disk path, which the CLIs would be
handed as is.

## Consequences

- A builder runs in a project directory, not the home.
- A Claude continuation in an edit-permitting mode was refused, until it was granted only its own
  copy of the earlier transcript ([0066](0066-start-can-continue-a-consultation-with-another-delegate.md)).
- Codex's `workspace_write` writes only what agentmux grants: `writable_roots` is pinned empty, so
  the user's configuration adds no place, and of the temporary directories it adds, `/tmp` and
  `TMPDIR` are excluded when they overlap the state directory or a machine-file location, either
  way round (`vendor::codex::CodexTempRoots`), rather than refused, since a build needs them
  otherwise. `TMPDIR` is read from the child's own environment, once it is final.
  Not covered: Codex's Windows sandbox, which grants `TEMP` and `TMP` instead; an automatic
  resume, as below; and a thread started before this pin over the app-server, which can restore a
  workspace root an earlier `writable_roots` gave it.
- A consultation started before its working directory was recorded resolved runs in the
  directory as spelled, where a link re-pointed between a turn's check and its launch is not seen.
- An automatic resume's supervisor has only the delegate's filtered environment, so its check, and
  its Codex temporary-directory exclusions, find the state directory, but the machine file only
  where that environment would read it.
- `a_writer_is_refused_a_working_directory_holding_agentmuxs_policy`
  (`crates/agentmux/tests/permissions.rs`) pins the refusal.
