# 73. A consultation is given the MCP servers it names, which the machine file defines

**Status:** accepted · **Date:** 2026-12-25

## Context

Which MCP servers a delegate reached followed from whose configuration it loaded ([0052](0052-three-configuration-modes-and-model-cost-control.md)): none when isolated, and all of the user's otherwise, with their hooks and settings.
A caller who needed one tool, such as a documentation index, had to load everything.

A server is a program that runs as the user, so a request must not be able to describe one.

What Codex does, measured on 0.180.0 with a scripted model over `codex exec` and the app-server, except the second, which its source says:

- `-c mcp_servers.<name>={…}` registers a server for that process alone, `--ignore-user-config` included.
- A server under a name the user's configuration also defines is merged with that one, field by field.
- With `required = true` a server that does not start fails the turn, and the error names it.
- With `default_tools_approval_mode = "approve"` its tools run under `approval_policy = "never"`, those without any annotation included.

## Decision

**The machine file defines the servers, and a request names them.**
`[mcp_servers.<name>]` holds a `command` and its `args`.
A project file may define none, and a relative `command` is refused, since a checkout could supply either.
Defining a server is the owner's consent to every caller handing it to a delegate; there is no second switch.

**The consultation pins the definitions, as it pins an opencode provider.**
They are in its record (`Meta::mcp_servers`), so an automatic resume, which reads no configuration, runs with what the turn it continues ran with.
A turn that a caller asks for is refused once the machine file no longer says the same (`prepare_follow_up` in `crates/agentmux/src/run/spawn.rs`), whether the server is gone or only changed: the owner may have changed it to take something away.
`continue_fresh` takes the names over and the definitions as they are then.

**Codex gets each under a name of agentmux's, required and approved.**
`agentmux_<name>` keeps it apart from a server of the user's (`mcp_server_args` in `crates/agentmux/src/vendor/codex/mod.rs`).
It is required because a delegate that answers without the source it was asked to use is worse than a failed turn.
It is approved because nobody is there to ask.

**Only Codex, and only stdio, for now.**
- Claude's plan mode, the default here, refuses a tool its server did not annotate as read-only, even an allowed one (measured on 2.1.358), so many servers would connect and be of no use.
- agy takes servers in ACP's `session/new`, but how it asks about their tools under a read-only consultation is not known.
- opencode's read-only session rules deny every tool they do not name, and pi's MCP support is switched off with everything else an extension could add.

**No secrets.**
Arguments are recorded with every turn, and other processes can read them.
Forwarding variables by name was left out: what a request's `env` may set would have to be kept apart from what the machine's owner set.

## Consequences

- A read-only delegate can write through a server that writes.
  The transcript's header says that a server acts with its own access, and `status` that it is outside the sandbox.
- What a tool returned is in the turn's `events.jsonl`, not in its transcript, as for Codex's other tools.
- Codex stops its servers as it exits.
  One that a killed `codex exec` leaves behind is not looked for.
- A machine file that defines agentmux as a server is not refused.
  A delegate that starts it is still turned away as a delegate of agentmux ([0007](0007-recursion-guard.md)), unless Codex kept both the marker and the state directory from it.
- A consultation given a server is read by an older agentmux as one without, whose follow-up then runs without it.
