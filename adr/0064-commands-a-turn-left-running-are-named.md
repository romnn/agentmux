# 64. The commands a delegate left running are named, and `wait` exits 13 for a turn that left work running

**Status:** accepted · **Date:** 2026-12-05

## Context

agy can end an ACP turn while a command it started is still running
([#200](https://github.com/romnn/agentmux/issues/200)).
Probes of agy 1.5.23 and 1.5.24 with a scripted Gemini endpoint showed when:

- For an ordinary background command, agy keeps the `session/prompt` open, wakes the model when
  the command finishes, and only then answers `end_turn`.
- For a command the model starts with `run_command`'s `IsDaemon: true`, meant for dev servers,
  agy answers `end_turn` at once.
  Its ACP tool call (`kind: execute`, `rawInput.CommandLine`, `rawInput.toolSummary`) is still
  `in_progress` then, and agy runs the command as its direct child, `bash -c <command line>`.
  agy tells the model a task id and a log file, never a pid.

The driver's sweep ([0032](0032-leftover-processes-reported.md)) stops such a command once agy
has exited, but its report names only processes that had already left the server's process tree,
since what is still below the server cannot be told from the server's own helpers.
So a model that ran its tests as a daemon had them stopped silently, the turn read as completed,
`wait` exited 0, and the next turn's model waited for a task that no longer existed.

## Decision

**A delegate's own word says which of its commands were still running.**
The agy ACP driver follows each `execute` tool call's status, command line and label through
agy's updates (`vendor::agy::acp::prompts::Commands`).
When the turn ends, the calls still `in_progress`, or still `pending`, go to `driver::stop_server`.

**Each is named with the one process found running it.**
Before closing the server's input, `stop_server` reads the arguments of the processes it already
found, and keeps them in memory only.
A command's process is the one below the server whose arguments end in a shell, `-c` and its
command line, as agy starts it, inside a sandbox's wrapper or not
(`driver::leftovers::process_running`).
With no such process, or more than one, or another command with the same command line, the
command is named without a pid; a shell that replaced itself with a single command no longer
shows its command line, so such a command has none either.
A `pending` command is named only if its process is found, which shows it started.
The sweep signals the command's process with everything else, and the report gives the fate its
last look saw; a command without a pid has no fate.

**The record carries them by label, never by command line.**
`LeftRunning::commands` holds each command's label, agy's `toolSummary` (such as
`Unit test execution`), bounded as a process name is, its pid and its fate.
A command line can carry a secret, so, as with process arguments, it never leaves the driver.
The label is prose the model wrote to describe the command, which the transcript's other model
text, already shown by `result` and `wait`, is too; it is accepted on the same terms.
The field is optional, so `version` stays 1 and a record without it reads as before.
The transcript's epilogue, `status`, `result` and `wait` name the commands, MCP `wait` in its
header too, so a page that ends early cannot leave the warning out.

**`agentmux wait` exits 13 for a completed turn that left work running.**
A settled turn whose report the transcript shows, its named commands or the cohort of
[0032](0032-leftover-processes-reported.md), codex's included, makes `wait` exit 13
(`WaitStatus::LeftRunning`).
A failure still outranks a cancellation, which outranks 13, which outranks 0.
`wait` reads the report by the rule the fold applies (`RunStore::settled_left_running`,
`settle::read_left_running`), so it reports exactly what the transcript does, and a turn a caller
cancelled, whose report the transcript leaves out, never exits 13.
`wait --json` gives each settled turn's report as `left_running`.
`ask` and `follow-up` keep their exit status ([0025](0025-eager-settlement-and-terminal-waiting.md)):
their wait returns on the stream's terminal event, before the driver has written the report.

This supersedes the clause of 0032 that a job still below the server when the turn ends is not
reported, for a command its delegate names, and the clause of 0025 that `wait` exits 0 for every
completed turn.

## Consequences

- A caller learns from `wait`'s exit status alone that work was still running when a completed
  turn ended, and may be incomplete.
- A script that took any 0 as success and anything else as failure sees exit 13 where it saw 0,
  for agy and codex turns alike; this is a breaking change.
- The command lines stay in the turn's capture, where every other tool call's input is.
- The command is still signalled with everything else: agentmux does not keep a turn open for
  agy's daemon commands, which by agy's design do not hold its turn, and a dev server's would
  never end.
- On Windows the driver's job object stops the command and nothing enumerates processes, so a
  command is named without a pid.
