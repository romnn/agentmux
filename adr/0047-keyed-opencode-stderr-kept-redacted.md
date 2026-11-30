# 47. A keyed opencode launch keeps opencode's stderr, with the key replaced

**Status:** accepted · **Date:** 2026-11-30

## Context

[0039](0039-opencode-providers-from-the-machine-file.md) discarded opencode's stderr on a launch
whose provider reads its key from `api_key_env`, because an endpoint may echo the key into an
error, and stderr reaches the turn's `stderr.log` and the failures that quote it. A keyed gateway
that fails at startup, through a bad URL, a rejected key or a provider package that will not load,
then left only agentmux's own diagnostics, which say that the turn failed but not why
([#57](https://github.com/romnn/agentmux/issues/57)).

## Decision

**The driver keeps a keyed launch's stderr, with every occurrence of the key replaced by
`[redacted]`.** The opencode driver has `driver::spawn_server` (`crates/agentmux/src/driver/mod.rs`)
pipe the server's stderr, and `copy_stderr_redacted` copies it on a thread a line at a time to the
driver's own stderr, with the key replaced. A line is read whole before it is written, so a key is
never split across two writes. Once the server has stopped, `drain_stderr` waits up to two
seconds for the copier, so opencode's last words reach the turn's stderr before the driver's own
reason; it is bounded because a process the server left behind can hold the pipe open. Without a
key, the server inherits the driver's stderr, as before. stderr is plain text, so replacing the key
is enough, which is not true of the JSON capture that 0039 redacts event by event.

## Consequences

- A keyed opencode turn that fails before its first event says why in `stderr.log`, as an unkeyed
  one does.
- A key that opencode prints transformed, such as URL-encoded or base64, is not recognised and is
  kept as printed. opencode has not been seen to print one that way.
- Bytes that are not UTF-8 are written as replacement characters.
