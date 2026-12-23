# 41. An agy delegate writes only through its terminal sandbox, where the owner allows it

**Status:** accepted · **Date:** 2026-11-29

## Context

[0035](0035-agy-isolation-through-a-home-of-its-own.md) pinned what an agy delegate may do on
every launch: deny rules for commands, file writes, MCP calls, browser actions and downloads, which
no file could change.
That keeps a second opinion read-only, and rules agy out as a builder: a lane that runs `cargo` or
`git apply --check` and writes inside its own clone had to run agy outside agentmux.

agy has no sandbox of Codex's kind that a flag selects; what its commands may write follows from
settings.
Probes of agy 1.5.20 on Linux, with each overlay passed through `--settings`, established:

- `--sandbox` runs commands in agy's terminal sandbox, a mount namespace of their own.
  Without user namespaces, which Ubuntu 23.10 and later deny an unconfined binary, agy logs
  "Terminal sandbox unavailable", and `toolPermission: "proceed-in-sandbox"` then refuses every
  command.
- Under agy's default execution mode the sandbox mounts everything read-only, the working
  directory too, so nothing can be built.
- `agentMode: "auto"` mounts the working directory writable, but a command asking to leave the
  sandbox goes to a reviewing model, which approved one that wrote outside.
  No setting turns that review off, and an `unsandboxed(...)` deny rule is ignored on a personal
  account.
- `agentMode: "accept-edits"` with `proceed-in-sandbox` mounts the working directory writable and
  `.git` read-only, leaves the home and `/tmp` read-only and other directories unmounted, and
  refuses a command that asks to leave the sandbox.
  A symlink out of the working directory does not resolve; a hard link already in it writes
  through to its target.
- With an allow rule `write_file(<cwd>/)` and a deny rule `write_file(<cwd>/.git/)`, agy's own
  file tools wrote the working directory only.
- `--add-dir` makes a directory writable inside the sandbox; an allow rule `read_file(<dir>/)` lets
  the file tools read it instead, while the sandboxed shell cannot see it.
- The sandbox hides the home, so under the isolated home `cargo` finds no toolchain; in the user's
  own home it builds.
- With `command(*)` allowed and no `--sandbox`, every command runs outside any sandbox, unless
  the user's settings save `enableTerminalSandbox: true`, which still runs them in one that
  mounts the working directory read-only; `enableTerminalSandbox: false` in the overlay wins.
- agy documents its own temporary and build-cache directories as writable in the sandbox; the
  probes above are of one Linux host.

Probes of agy 1.6.2 on Linux, with a working directory under the home, established:

- In `read_only` and in `workspace_write`, under the settings agentmux pins, an HTTPS request, a TCP
  connection to a public address and one to a listener on the host's loopback all failed.
- An allow rule `read_url(*)` gives the sandbox an HTTP proxy, named by `HTTPS_PROXY`, through which
  a request to a host name succeeds.
  The proxy refuses an IP address ("Direct IP access is not allowed"), and TCP connections still
  fail.
- `--settings` refuses `sandboxAllowNetwork` as an unknown setting.
- `/tmp` is writable in both modes, where 1.5.20 mounted it read-only.

On macOS agy's terminal sandbox is Seatbelt (`sandbox-exec`), whose documented writable set differs.
Probes of agy 1.5.20 on macOS 26.6.2, through the settings agentmux pins for each mode (`read_only`'s
are [0044](0044-agy-reviewers-run-commands-read-only.md)'s), in the user's own home, established:

- Under `read_only` a command runs, and a write to the working directory, its `.git` or a directory
  beside it fails with `Operation not permitted`, where Linux reports a read-only file system.
  `/tmp` and the user's temporary directory (`$TMPDIR`) stay writable.
- Under `workspace_write` the working directory is writable, while its `.git`, a directory beside it,
  the home, `~/.cache` and `~/Library/Caches` are not; `/tmp` and `$TMPDIR` are writable here too.
- The sandbox does not hide the home: a sandboxed command listed it, found mise's shims and ran
  `cargo --version`.
- Under `danger_full_access` a command writes the working directory, its `.git` and a directory
  beside it.

## Decision

**An agy delegate has a `sandbox` mode, the one Codex has.**
`Permissions::Agy` carries a `SandboxMode`, which a record written before it reads as `read_only`,
and the request's `sandbox` (`--sandbox`) chooses it, as for Codex.
`[agy.limits] max_sandbox` caps it, `workspace_write` unless the machine file sets it
(`BUILT_IN_MAX_SANDBOX`, Codex's): a consultation reads unless its caller asks for more, and only
the owner allows full access.
The guarantee rests on settings agentmux pins rather than on a sandbox agy keeps itself, measured
with agy 1.5.20 on Linux and on macOS 26.6.2.
`a_live_agy_command_writes_only_where_its_mode_allows` (`crates/agentmux-cli/tests/live.rs`) measures it
again against the installed agy; its headless form passed on macOS 26.6.2.
There is no `[agy.defaults]` sandbox: a consultation writes only when its caller asks, apart from
the temporary directories agy's sandbox leaves writable on macOS.
The limit is held before every turn, and a follow-up may change the mode within it, as for Codex.

**Each mode pins its own settings** (`vendor::agy::agy_settings`), all with `useG1Credits: false`
and deny rules for MCP calls, browser actions and downloads:

- `read_only` is 0035's overlay, unchanged.
- `workspace_write` passes `--sandbox`, `agentMode: "accept-edits"` and
  `toolPermission: "proceed-in-sandbox"`, allows `write_file(<cwd>/)`, denies
  `write_file(<cwd>/.git/)`, and sets `allowNonWorkspaceAccess: false`.
  Where the sandbox cannot start, every command would be refused, so the run store asks agy before
  each such turn (`Launcher::agy_sandbox_unavailable`, `agy --sandbox --print=/help` in a scratch
  home, which calls no model) and refuses the launch with agy's reason
  (`RunError::AgySandboxUnavailable`).
- `danger_full_access` keeps agy's default mode and `request-review`, allows `command(*)` and the
  same file writes, passes no `--sandbox` and sets `enableTerminalSandbox: false`: commands are
  not confined.

**agy takes no `network_access`.**
Codex's lets a command open any connection, and nothing found in agy's sandbox does.
Offering `read_url(*)` under that name would promise what a command that opens its own socket, or
talks to a device by its address, does not get.
The `sandbox` parameter says so before the caller spends a turn, and names what to ask for instead:
`danger_full_access` or a Codex delegate with `network_access`, whichever the machine allows.

The working directory in those rules is the one the launch runs the child in (`TurnPlan::cwd`),
never the server's own.
In both write modes a directory the turn must read is granted by a `read_file` rule instead of
`--add-dir` (superseded by [0043](0043-agy-reads-the-whole-disk.md): every mode reads the whole
disk, and `danger_full_access` lifts `allowNonWorkspaceAccess`), and a path a rule cannot name, one holding `(`, `)` or `*` or not UTF-8, refuses the
launch (`DelegateError::AgyPathUnnameable`).
The user's `deny` and `ask` rules are carried over as before.

**The transcript does not name the mode.**
`Delegate::summary` is in the transcript's header, which a server still running the previous patch
must render byte for byte alike; the mode is in the delegate record and in what `accounts` and
`quota` report.

## Consequences

- `workspace_write` confines commands to a checkout the caller trusts: a hard link already in it
  writes outside, and the project's own `.agents` tooling still runs.
- Where AppArmor restricts unprivileged user namespaces, as Ubuntu does by default,
  `workspace_write` needs a profile granting agy's binary `userns`; without it the delegate can
  edit files but run no command.
- A builder's working directory is the caller's to choose: one that holds agentmux's machine file
  or its state directory lets the builder edit them, as a Codex `workspace_write` delegate can.
- A builder needs `ignore_user_config: false` to find toolchains in the user's home, and on Linux
  does not find tools under paths the sandbox hides.
- On macOS neither sandboxed mode confines writes to `/tmp` and `$TMPDIR`, so a `read_only` command
  can leave files there; the probes' writes to a working directory under the home, its `.git` and
  a directory beside it failed, and a working directory inside a temporary directory was not
  probed. This is a known limit: denying commands instead would refuse a reviewer its every
  `git diff`, which [0044](0044-agy-reviewers-run-commands-read-only.md) fixed;
  [0053](0053-agy-ask-rules-carried-as-deny-rules.md) records which refusals end the turn.
- `danger_full_access` lets a command write anywhere the user can, agentmux's state directory and
  agy's shared isolated home included.
- `an_agy_delegate_that_may_build_writes_only_its_working_directory` and
  `an_agy_delegate_with_full_access_runs_every_command_unsandboxed`
  (`crates/agentmux/tests/invocation.rs`) pin the settings, and
  `an_agy_delegate_writes_only_where_the_owner_allows_it` (`crates/agentmux/tests/permissions.rs`)
  the limit.
  The sandbox's behaviour itself is measured only by the live test, which CI does not run.
