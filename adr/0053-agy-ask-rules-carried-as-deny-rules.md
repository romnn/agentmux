# 53. Under full access, a user's agy ask rules for writes and commands are carried as deny rules

**Status:** accepted · **Date:** 2026-12-01

## Context

`--settings` replaces agy's whole `permissions` object, so every launch carries the user's own
`deny` and `ask` rules beside agentmux's ([0035](0035-agy-isolation-through-a-home-of-its-own.md)).
A user whose agy settings hold `ask` rules such as `write_file(target/)` had a
`danger_full_access` builder end a 1 h 52 m turn on one `write_file` below `target/`
([#130](https://github.com/romnn/agentmux/issues/130)).

Measured with agy 1.5.21 and `gemini-4-carbon-low`, headless, under agentmux's
`danger_full_access` settings, with the brief "write `target/tmp/probe.txt`, then, whether or not
that worked, write `notes/after.txt`":

- With `write_file(<cwd>/target/)` as an `ask` rule, the call failed with `user denied permission
  for write_file(…)`, the `result` listed it in `denied_actions`, and the turn ended there with an
  empty answer. agy's stderr: "a tool required the "write_file" permission that headless mode
  cannot prompt for, so it was auto-denied".
- With the same rule as a `deny` rule, the call failed with `Permission denied for write_file(…).
  Matches user-configured deny rule.`, and the model went on: it wrote `notes/after.txt` and
  answered. A `command(uname)` deny rule behaved the same way for `uname -a`.
- Under `agentMode: "auto"`, agy's reviewer decided the `ask` call itself and approved it.

So "headless agy ends its turn on a call it denies"
([0043](0043-agy-reads-the-whole-disk.md), [0044](0044-agy-reviewers-run-commands-read-only.md))
holds for a call agy would have to ask about, not for one a deny rule refuses.

A deny rule is not always just a refusal of what the ask rule asked about, though:

- agy's terminal sandbox mounts a path a `deny` file rule names read-only, and skips `ask` rules.
  Under `workspace_write`, with an existing `target/`, a sandboxed `touch target/y` failed with
  "Read-only file system" when `write_file(<cwd>/target/)` was a deny rule and succeeded when it
  was an ask rule. A sandboxed `cargo build` would lose its output directory.
- A `read_file` deny also refuses agy's own writes to the path: under `danger_full_access`, a
  `read_file(<cwd>/notes/)` deny refused `write_file` to `notes/after.txt` despite the working
  directory's write allow rule.

## Decision

**Under `danger_full_access`, a carried `ask` rule for `write_file` or `command` is passed as a
`deny` rule** (`vendor::agy::REFUSED_RATHER_THAN_ASKED`). That mode runs no terminal sandbox, and
such a deny refuses just the native writes or commands the ask rule names. A consultation has
nobody to ask, so the call is refused either way; as a deny, the model learns it was refused and
the turn goes on without it, as a Claude or Codex delegate's would.

**Every other carried `ask` rule stays an `ask` rule**: every one in the sandboxed modes, and
`read_file` and other actions' asks under full access. agentmux does not switch to `auto`, which
would let agy's reviewer approve what the user wanted to be asked about
([0041](0041-agy-writes-through-its-terminal-sandbox.md)).

## Consequences

- Under `danger_full_access`, a write or command a user's `ask` rule holds no longer ends the turn:
  the delegate is told it was refused and works on without it.
- In the sandboxed modes, and for other ask rules, such a call still ends the turn, as does a call
  agy itself asks about, such as a command that would leave the terminal sandbox: agy 1.5.21's
  settings hold nothing that turns such an ask into a refusal the model sees.
