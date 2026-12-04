# 62. Over ACP, agentmux answers agy's permission requests by sandbox mode, and an agy builder runs headless

**Status:** accepted · **Date:** 2026-12-04

## Context

[0059](0059-agy-turns-use-acp.md) made ACP the default agy launch and kept the permission policy of
[0041](0041-agy-writes-through-its-terminal-sandbox.md): the settings agentmux writes under
`--gemini-dir`, with the client refusing every permission request.
agy's documentation says permission rules still apply over ACP.
Probes of agy 1.5.23 on Linux, with `gemini-4-carbon-low`, showed they do not
([#173](https://github.com/romnn/agentmux/issues/173)):

- Under `danger_full_access` agy sent a `session/request_permission` for every command and every
  native write, `command(*)` allow rule notwithstanding, so every command was refused and the turn
  ended.
  With the client allowing them, a command named by the user's `command(doas)` deny rule ran too,
  and a native write to `.git` went through despite the `write_file(<cwd>/.git/)` deny rule.
  Headless, with the same settings, agy refused both itself.
- Under `workspace_write` a sandboxed command failed with `Read-only file system` writing the
  working directory, as a `cargo` build writing `target/` did on macOS
  ([#170](https://github.com/romnn/agentmux/issues/170)), and a native write to `.git` went through without a request, with agentmux's
  rules alone (`ignore_user_config: true`) as well.
  Headless, the command wrote the working directory and agy refused the `.git` write; with the
  user's `write_file(<cwd>/target/)` ask rule carried, a command and agy's own file tool both
  wrote `target/`.
  `--add-dir` naming the working directory changed neither.
- Under `read_only` native writes were requested, and refused, and commands ran in a read-only
  sandbox, as headless.

## Decision

**The ACP client answers agy's permission requests by the turn's sandbox mode**
(`vendor::agy::acp::permission_answer`): it allows a read or a search in every mode, as the
headless launch's `read_file(*)` rule does; under `danger_full_access` it allows every other
request too, and under `read_only` it refuses them.
A read the user's `read_file` deny rule names is allowed too: matching agy's rules in the client
would duplicate agy's matcher, and refusing every read outside the working directory ended the
turn at the first one, as a `continue_fresh` successor's read of its brief did
([#171](https://github.com/romnn/agentmux/issues/171)).
Full access lifts every limit, so neither the user's `deny` rules nor agentmux's own denials of
MCP calls, browser actions and downloads, which agy 1.5.23 does not apply over ACP, hold there.

**A `workspace_write` turn runs headless even where ACP is the launch** (`Delegate::prepare`),
since over ACP it can build nothing and its `.git` is not protected.
That supersedes 0059's decision that ACP drives every turn of a supporting agy, for this mode.

## Consequences

- A full-access agy builder runs commands over ACP and can be steered.
- An agy `workspace_write` turn cannot be steered; `steer` refuses it.
  [#175](https://github.com/romnn/agentmux/issues/175) proposes confining agy with an OS sandbox
  of agentmux's own, which would bring this mode back to ACP.
- A consultation that moves between ACP and headless turns, a review followed by a build, can
  undercount the headless turn's tokens: the first cumulative headless report after a per-turn ACP
  one becomes a baseline, and the usage is marked incomplete.
- `a_live_agy_command_writes_only_where_its_mode_allows` (`crates/agentmux-cli/tests/live.rs`)
  runs each mode through the test's own driver and checks which launch each turn used.
