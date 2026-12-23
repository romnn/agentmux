# 44. A read-only agy delegate runs commands in its read-only sandbox

**Status:** accepted · **Date:** 2026-11-30

## Context

[0035](0035-agy-isolation-through-a-home-of-its-own.md) kept a `read_only` agy delegate read-only
by denying every command. Headless agy ends its turn on the first call it denies
([0043](0043-agy-reads-the-whole-disk.md); measured on agy 1.5.21, this holds for a call agy would
have to ask about, not for one a deny rule refuses,
[0053](0053-agy-ask-rules-carried-as-deny-rules.md)), so a reviewer that ran `git diff` or `rg` lost its
turn without an answer ([#86](https://github.com/romnn/agentmux/issues/86)). A Codex `read_only`
delegate runs such commands in a read-only sandbox.
[0041](0041-agy-writes-through-its-terminal-sandbox.md) had measured that agy's terminal sandbox,
under agy's default execution mode, mounts everything read-only, the working directory too.

## Decision

**`read_only` runs under `--sandbox` with `agentMode: ""` and
`toolPermission: "proceed-in-sandbox"`.** It needs no `command(*)` allow rule, as
`workspace_write` needs none, and must not have one: where the sandbox cannot start,
`proceed-in-sandbox` falls back to a review, which such a rule would approve outside the sandbox;
and where it starts, agy offers a model whose command failed in it to retry with `BypassSandbox`,
a request for permission that the rule would grant too. Without it, headless agy denies both.
Native file writes stay denied
(`write_file(*)`). A command that writes fails with "Read-only file system", which is a failed
command rather than a denial, so the turn goes on. This was measured on Linux with agy 1.5.20.
On macOS 26.6.2, where the sandbox is Seatbelt, the same agy fails such a write with "Operation not
permitted", and still lets a command write `/tmp` and `$TMPDIR`
([0041](0041-agy-writes-through-its-terminal-sandbox.md)).
This supersedes 0035's denial of commands.

`--sandbox` overrides a user's saved `enableTerminalSandbox`. Because the sandbox refuses a rule
with a relative path, the user's carried-over rules are made absolute in `read_only` too
(`vendor::agy::absolute_rule`), except where a rule cannot name the working directory, which keeps
them as written rather than refusing a read-only launch.

## Consequences

- Whether a sandboxed command reaches the network depends on the agy release: under 1.5.20 a `curl`
  from the sandbox got an answer, so a reviewer could send what it reads over the network, and
  under 1.6.2 on Linux it did not ([0041](0041-agy-writes-through-its-terminal-sandbox.md)).
- Where the sandbox cannot start, `proceed-in-sandbox` refuses every command, which is what the
  denial did before, so such a host behaves as it used to. Only a builder is refused up front.
- `a_live_agy_command_writes_only_where_its_mode_allows` (`crates/agentmux-cli/tests/live.rs`) measures
  all three modes against the installed agy.
