# Architecture decision records

Each record states one design decision agentmux made and why.
Read the record before changing the area it governs.

ADRs own design decisions and their rationale.
Implementation details and API contracts live beside the code; repeatable procedures live in project
skills (`.agents/skills/`).
Other documents summarize and link to those sources.

## Format

A record is `NNNN-<decision-in-kebab-case>.md`, numbered in the order written; a number is never
reused or changed.
Its title states the decision as a claim, such as `# 7. agentmux refuses to run inside its own
delegate`.
A status line follows the title:

```markdown
**Status:** accepted · **Date:** 2026-10-19
```

The status is `proposed`, `accepted`, `superseded by [ADR N](NNNN-….md)` or `deprecated`.
The body is `## Context`, `## Decision` and `## Consequences`, with further sections where a
decision needs them.
Write one sentence per source line.

## Keeping them true

An accepted record is a record: fix its facts and code pointers, but never change its decision in
place.
A change that alters a decision adds a new record that supersedes the old one, and sets the old
one's status to `superseded by [ADR N](…)`.
A type, function or file a record names to show where the decision is enforced must be renamed there
too.
A new decision gets a record with the next number.

## Identity, configuration and billing

- [0001](0001-opaque-models-and-efforts.md): Model ids and efforts are opaque, forwarded unchanged
  but for a machine-file rewrite.
- [0067](0067-models-are-listed-by-asking-the-delegates-cli.md): A delegate's models are listed by
  asking its CLI as a consultation would launch it.
- [0002](0002-opaque-accounts-and-quota-payloads.md): Account aliases and quota payloads are opaque;
  accounts are never ranked.
- [0008](0008-request-env-allowlist.md): Per-request environment overrides are checked against an
  operator-written allowlist.
- [0011](0011-machine-files-define-project-files-select.md): Only a machine file defines; a project
  file only selects an account.
- [0012](0012-model-rewrites.md): Model rewrites are one machine-file substitution, pinned at
  `start`.
- [0013](0013-default-efforts.md): A default effort follows the running model; omission preserves
  the CLI default.
- [0014](0014-typed-config-parsing.md): Configuration is parsed into its types as it is read.
- [0015](0015-unknown-config-keys-reported.md): An unknown configuration key is reported, never
  refused.
- [0017](0017-billing-env-scrub.md): Billing-sensitive environment variables require machine-file
  opt-in.
- [0022](0022-delegate-env-from-allowlist.md): A delegate's environment is built from empty by
  allowlist.
- [0024](0024-blocked-models.md): A blocked model is refused at `start`, naming what to ask for
  instead.
- [0078](0078-a-model-rule-holds-for-every-name-the-cli-has-for-the-model.md): A rule for a model
  holds for every name the CLI has for it, which the CLI is asked.
- [0052](0052-three-configuration-modes-and-model-cost-control.md): A delegate runs in one of three
  configuration modes, and what it may cost is decided by its model.
- [0057](0057-pi-and-agy-configuration-modes.md): pi and agy use the shared configuration modes.

## Quota observations

- [0003](0003-failed-quota-probe-is-unavailable.md): A failed quota probe is `Unavailable`, never
  zero usage.
- [0004](0004-quota-from-vendor-sources.md): Quota comes free from each vendor's own records.

## Isolation and delegation

- [0005](0005-isolation-by-argument.md): Isolation is imposed by argument, never by environment;
  superseded by 0036.
- [0006](0006-server-denies-own-vendor.md): An MCP server denies its own harness's vendor; the store
  enforces it.
- [0007](0007-recursion-guard.md): agentmux refuses to run inside its own delegate.
- [0076](0076-a-damaged-record-stops-only-its-own-consultation.md): A damaged record stops only its
  own consultation, which can still be removed.
- [0016](0016-unsaved-session-store.md): Session-store write restrictions are probed before every
  turn.
- [0026](0026-delegate-permissions.md): A delegate's permissions are the CLI's own controls,
  bounded by machine-file limits.
- [0079](0079-the-machine-file-says-which-claude-calls-a-caller-may-preapprove.md): The machine file
  says which Claude calls a caller may preapprove.
- [0042](0042-a-writer-never-holds-agentmuxs-policy.md): A delegate that may write is refused a
  directory that holds agentmux's policy or state.
- [0035](0035-agy-isolation-through-a-home-of-its-own.md): An isolated agy delegate runs in a home
  of its own.
- [0036](0036-isolation-imposed-by-the-launch-agentmux-builds.md): Isolation is imposed by the
  launch agentmux builds: by argument, or by environment it sets after every other layer.
- [0037](0037-pi-driven-over-rpc-with-the-users-configuration.md): A pi turn is driven over
  `pi --mode rpc`, read-only, with the user's own configuration.
- [0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md): An opencode turn is driven over
  `opencode serve --stdio`, read-only, in a home of its own.
- [0075](0075-acp-agents-from-the-machine-file.md): An agent that speaks ACP is a delegate the
  machine file defines, which agentmux gives a question and cannot confine.
- [0081](0081-an-acp-agent-decides-which-model-it-takes.md): An ACP agent decides which model and
  effort it takes, not the list it gave as the session began.
- [0039](0039-opencode-providers-from-the-machine-file.md): An opencode consultation reaches only
  the providers the machine file defines, one at a time.
- [0047](0047-keyed-opencode-stderr-kept-redacted.md): A keyed opencode launch keeps opencode's
  stderr, with the key replaced.
- [0041](0041-agy-writes-through-its-terminal-sandbox.md): An agy delegate writes only through its
  terminal sandbox, where the owner allows it.
- [0043](0043-agy-reads-the-whole-disk.md): An agy delegate reads the whole disk, and a turn that
  only worked can be continued.
- [0044](0044-agy-reviewers-run-commands-read-only.md): A read-only agy delegate runs commands in
  its read-only sandbox.
- [0045](0045-agy-quota-probe-runs-in-the-users-home.md): agy's quota probe runs in the user's own
  home, where agy finds its login on every platform.
- [0048](0048-isolated-agy-runs-on-the-users-own-login.md): An isolated agy delegate runs on the
  user's own login, which its home takes before each turn.
- [0050](0050-agy-turns-take-no-steer.md): An agy turn takes no steer, because agy runs a line
  written mid-turn as a turn of its own.
- [0051](0051-pi-loads-the-users-extensions.md): A pi delegate loads the user's extensions unless the
  owner or the caller says not to.
- [0053](0053-agy-ask-rules-carried-as-deny-rules.md): Under full access, a user's agy ask rules
  for writes and commands are carried as deny rules, because only a deny lets the turn go on.

- [0059](0059-agy-turns-use-acp.md): Antigravity turns use ACP and can be steered.
- [0062](0062-agy-acp-answers-by-sandbox-mode.md): Over ACP, agentmux answers agy's permission
  requests by sandbox mode, and an agy builder runs headless.

## Run lifecycle and transcripts

- [0009](0009-append-only-transcript.md): The transcript is append-only; a settled turn's fold input
  is frozen.
- [0010](0010-pids-and-start-times.md): A pid on disk is trusted only with its start time.
- [0020](0020-run-state-locking.md): A run changes shape only under its lock.
- [0023](0023-resume-after-delegate-exit.md): A follow-up resumes a session only once its delegate
  has exited.
- [0025](0025-eager-settlement-and-terminal-waiting.md): A supervisor settles each turn as its
  delegate leaves, and waits return only then.
- [0077](0077-a-supervisor-is-known-to-run-by-the-lock-it-holds.md): A supervisor is known to run
  by the lock it holds.
- [0027](0027-automatic-resume-after-overload.md): A turn that fails because the model is
  overloaded is resumed by its own supervisor.
- [0070](0070-a-turn-whose-delegate-died-is-resumed.md): A turn whose delegate died in the middle of
  it is `interrupted`, and is resumed up to three times.
- [0054](0054-pi-turns-resume-after-an-overload.md): A pi turn is resumed after an overload, as
  Claude and Codex turns are.
- [0056](0056-opencode-turns-resume-after-an-overload.md): An opencode turn resumes after an
  overload.
- [0028](0028-labels-belong-to-turns.md): A label belongs to the turn it was given for, and later
  turns inherit it.
- [0029](0029-continue-in-a-fresh-session.md): A session that cannot go on is continued by a new
  consultation that reads the old one.
- [0066](0066-start-can-continue-a-consultation-with-another-delegate.md): `start` can
  continue a consultation, which hands it to another delegate.
- [0069](0069-a-fork-is-a-consultation-in-a-copy-of-the-session.md): A fork is a new consultation in
  a copy of the delegate's session, and holds only its own turns and spend.
- [0071](0071-a-consultation-can-begin-with-a-session-of-the-users.md): A consultation can begin as
  a fork of a Codex session agentmux did not start.
- [0073](0073-a-consultation-is-given-the-mcp-servers-it-names.md): A consultation is given the MCP
  servers it names, which the machine file defines.
- [0068](0068-a-question-carries-its-images-to-every-launch.md): A question carries its images to
  every way a delegate is launched, or is refused.
- [0030](0030-refuse-to-launch-from-a-replaced-executable.md): A store refuses to launch once the
  executable it launches from has been replaced.
- [0031](0031-spend-derived-from-vendor-reports.md): What a consultation spent is derived from the
  vendors' reports, which stay evidence.
- [0046](0046-a-settled-turn-is-final-across-releases.md): A settled turn's outcome and transcript
  bytes are final across releases.
- [0049](0049-automatic-resume-when-the-usage-window-reopens.md): A rate-limited turn is resumed
  by its own supervisor once its usage window reopens.
- [0055](0055-a-turn-ended-mid-reply-keeps-what-it-wrote.md): A turn that ends mid-reply keeps the
  reply it was writing, at the cost of larger captures.
- [0074](0074-a-child-agent-shows-by-its-task-and-its-report.md): A child agent a delegate starts
  shows by its task and its report, not by what it says on the way.

- [0058](0058-native-delegate-questions.md) reports questions across vendors and lets `steer`
  answer the ones waiting for a native reply.
- [0072](0072-a-pi-dialog-marked-as-a-question-waits-for-the-caller.md): A dialog a pi extension
  marks as a question waits for the caller; every other one is declined.
- [0060](0060-steers-and-queued-follow-ups-are-separate.md) gives clients separate operations for
  steering a numbered turn and scheduling a subsequent one.

## Codex integration

- [0018](0018-codex-app-server-driver.md): A Codex turn that loads the user's configuration is
  driven over `codex app-server`, so it steers.
- [0065](0065-a-codex-steer-is-accepted-when-it-joins-the-turn.md): A codex steer is accepted when
  its user message joins the turn, not when codex answers the request.
- [0019](0019-generated-app-server-protocol.md): The app-server protocol is generated from codex's
  schema.
- [0021](0021-mock-validates-against-codex-schema.md): The mock app-server validates messages
  against codex's schema, independently of the generated types.
- [0032](0032-leftover-processes-reported.md): A delegate is told its leftovers may be stopped,
  and what a driven turn left running is reported.
- [0064](0064-commands-a-turn-left-running-are-named.md): The commands a delegate left running are
  named, and `wait` exits 13 for a turn that left work running.
- [0033](0033-delegate-questions-surfaced.md): A delegate's questions are surfaced as asked, never
  as answered, and a wait can return on one.
- [0040](0040-a-caller-message-after-a-question-is-reported.md): A question a steer or follow-up
  followed is reported as such, and `list` counts only the others.
- [0080](0080-a-wait-returns-on-a-question.md): A wait returns on a delegate's question unless it is
  told to wait for settlement alone.
- [0063](0063-codex-api-accounts-run-on-a-provider-of-agentmuxs-own.md): A codex API-key account
  runs on a model provider of agentmux's own, which carries its endpoint and key.

## Claude integration

- [0034](0034-claude-input-held-by-its-supervisor.md): A Claude turn reads its input from its
  supervisor, so it takes a steer until its result.
