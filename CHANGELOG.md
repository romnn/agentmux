# Changelog

## Unreleased

- **Breaking: `wait` returns when the delegate asks a question,** on one consultation or several,
  where it kept silent unless told otherwise: `agentmux wait` exits 12 then, so a script that takes
  every exit for a finished turn has to handle it or pass `--until-settled` (`until_settled` on the
  MCP tool). Once you have replied, a wait does not return on that question again. A count in
  `--delegate-questions-seen` now has to name its turn, with `--turn` or as `RUN:TURN=N`, and
  `delegate_questions_seen` on the MCP tool with `turn`.

- **`quota` says when each Codex window resets,** as it does for claude and agy, with the time left,
  and names the window `weekly` or `5h` rather than by its minutes.

- **`agentmux models` and the `models` tool list the models a delegate can run,** with the efforts each
  takes, this machine's aliases, and what `start` would refuse and why, by asking its CLI, without a
  model turn.

- **The transcript notes the child agents a Codex or Claude delegate starts,** with the task each was
  given, how it ended and what it reported.

- **Any agent that speaks the Agent Client Protocol can be consulted:** define its command under
  `[acp_agents.<name>]` in the machine file and ask it with `--delegate acp --model <name>`.

- **`sandbox` says that agy's sandbox can block the network,** and what to ask for when a
  delegate's commands need it, in the MCP parameter and in `--sandbox`'s help.

- **A question can be asked with images,** PNG or JPEG: `--attach` on `start`, `ask` and `follow-up`,
  and `attachments` on their MCP tools.

- **A finished consultation can be forked:** `agentmux fork` and the `fork` tool ask it something in a
  new consultation whose delegate remembers everything, and leave the old one as it is.

- **A consultation can begin with a Codex session of your own:** `--fork-session <id>` on `start` and
  `ask` (`fork_session` on their MCP tools) gives the delegate everything said there up to the last
  completed turn, in a session of its own, and leaves yours as it is.

- **A Codex consultation can be given an MCP server:** define it under `[mcp_servers.<name>]` in the
  machine file and name it with `--mcp-server` (`mcp_servers` on the MCP tools `start` and `ask`).

- **Breaking: a delegate that dies in the middle of a turn is `interrupted`,** not `launch_failed`, and
  agentmux resumes the turn in the same session, up to three times in a row. Restart a running
  `agentmux mcp` after the upgrade: an older one cannot read such a turn.

- **agy still finds the files it kept in earlier turns of a consultation,** such as its artifacts,
  where it recorded them under a path that was gone by the next turn.

- **A consultation with a damaged record no longer stops every other one,** as a crash of the machine
  could leave it; `start`, `follow-up` and `mcp` run, and `prune <run-id>` removes it.

- **A Codex steer is reported accepted once it has joined the conversation,** not when codex queues
  it, so one the turn ended without is unconfirmed, and two identical steers are told apart.

- **Codex's messages that an account is out of credit or over its spend cap are `budget exceeded`,**
  rather than an unrecognised `error`.

- **A failed Claude turn gives the reason Claude lists for it,** such as a session it no longer has,
  where the transcript said only `delegate reported an error`.

- **A Claude that npm installed on Windows can be steered,** and `cancel` stops it: agentmux runs
  the `claude.exe` behind npm's `claude.cmd` rather than the shim.

- **Setting the system clock on Linux no longer fails a running consultation,** as a laptop does
  when it corrects its clock after a sleep; the delegate worked on, but its report was lost.

- **`agentmux wait` waits in a shell that cannot see the turn's processes,** such as one in Codex's
  sandbox on Linux, where it failed at once; `status` and `list` no longer end a running turn there,
  nor does `prune` remove it.

- **A blocked Claude model is refused under every name Claude has for it,** such as `opus` or one
  ending in `[1m]`, and its default effort in `[efforts.claude]` applies to them too.

- **A blocked agy model is refused under its names with an effort,** such as `gemini-4-carbon-high`,
  which are the ones agy lists.

- **A steer refused just as its turn ends is reported refused, with the reason,** where the
  delegate's exit could hide the refusal and leave the steer unconfirmed.

- **A turn on Windows no longer opens a console window,** which stayed in front of everything else
  until the turn ended, and ended the turn when it was closed.

- **`quota` asks a codex or claude that npm installed on Windows,** where it reported codex as
  unavailable and claude's figures only as old as the CLI last kept them.

- **An agy turn no longer waits forever for a tool agy never reported finished,** over ACP: it fails
  after two hours without progress, naming the tool and keeping everything agy sent.

- **An agy turn that ends because Google wants the account verified is reported failed,** where over
  ACP it was reported completed, with how to get the link.

- **An agy session whose saved thinking the provider rejects points to `continue_fresh`,** since every
  follow-up in it fails the same way.

- **An answer to a Claude delegate's question is reported accepted only if the transcript shows it,**
  where one Claude took after a cancellation had closed the transcript was reported accepted too.
  An MCP server still running the previous release reports such answers as unconfirmed until it is
  restarted.

- **A steered agy turn that ends in agy's own error is reported failed,** where the steer could hide
  the error and the turn was reported completed.

- **A late answer to a Claude question is refused at once after Claude's first result, too,** where its
  caller waited 15 seconds to be told that it was not picked up.

- **A slow opencode start no longer fails the turn:** one answer that took longer than three seconds
  ended it, although the setup has two minutes.

- **A question agy asks over ACP can be answered while the turn runs,** with `steer --reply-to` as for
  Claude and opencode, where it was declined at once; the transcript shows its options.

- **A pi extension can ask the caller:** a dialog whose title begins with `[agentmux:question] ` waits
  for an answer with `steer --reply-to`, where every dialog was declined at once.

- **`start` and `ask` can take a settled consultation over with another delegate, model or account:**
  with `continues` (`--continues`), the new one reads the old transcript and working tree first.

- **A Claude consultation that continues another may edit its working directory,** where it was
  refused in every mode but `plan`.

- **Breaking: a named Claude account no longer runs on a `CLAUDE_CODE_OAUTH_TOKEN` from `[launch]`,**
  which Claude prefers to the account's own login: an account that is to run on a token sets it in
  its own `env`.

- **Breaking: a caller may preapprove only the Claude calls the machine file allows,** in follow-ups
  of older consultations too: to keep using `--allowed-tools`, list the calls in
  `[claude.limits].allowed_tools`, those that `[claude.defaults].allowed_tools` names included.

- **`status` says when a Claude, Codex, opencode or pi delegate is retrying its model or compacting its
  context,** with the attempt and the time of the next one where the CLI reports it (`activity`).

- **`list` with a label or state no longer reads every consultation in the store,** which took seconds
  on one with a week of long ones.

- **A Claude turn that retried an overloaded model or compacted its context no longer warns of
  unrecognised events.**

- **A consultation over ACP whose agy finds no login says how to sign in,** as a headless one does,
  rather than only `Authentication required`.

## v0.8.0

- **Breaking: `wait` exits 13 for a completed turn that left work running,** where it exited 0;
  this includes codex turns whose report already said so, and older turns waited on again. The
  commands agy left running as daemons are now named in that report, by label and pid, in
  `status`, `wait` and `result`.

- **A cancelled agy turn keeps what agy sent while it stopped,** over ACP: the text, tool activity,
  accepted steer and usage that arrived after the cancellation, which were dropped.

- **Breaking: `ask` and `follow-up` exit with how their turn ended,** as `wait` does: 10 for a
  failed turn, 11 for a cancelled one and 124 when `--wait` elapsed first, where they exited 0.

- **`resume-follow-up-queue` refuses a consultation it cannot continue,** such as one whose turn
  failed before the delegate said anything, rather than succeeding and leaving the queue to be held
  again; the MCP tool `resume_follow_up_queue` does the same.

- **A cancelled headless agy turn settles as cancelled, not failed,** where agy reported its stop
  as `interrupted` before agentmux recorded the cancellation; `wait` now exits 11 for it.

- **Breaking: a follow-up of a codex consultation on an API-key account started before this
  release is refused by `codex exec`,** since the conversation was saved on Codex's built-in
  provider; `continue_fresh` starts it anew.

- **A codex account's `base_url` and API key reach codex again,** over the app-server and with
  `codex exec`: codex no longer reads `OPENAI_BASE_URL` or `OPENAI_API_KEY`, so agentmux now
  defines a model provider for the account with `--config`, and `quota` reports an account with a
  key as having no subscription window even beside a stored ChatGPT login.

## v0.7.0

- **Breaking: an agy consultation under `danger_full_access` runs commands again,** because over
  ACP agentmux now allows every permission request agy sends in that mode: neither your agy `deny`
  rules nor agentmux's own denials of MCP calls, browser actions and downloads hold there.
- **Breaking: an agy `workspace_write` consultation runs headless and cannot be steered,** so its
  commands can write the working directory, `target/` included, and its `.git` stays protected:
  over ACP agy 1.5.23 mounted the working directory read-only and let its own file tools write
  `.git`.
- **`continue_fresh` takes the same permission changes as `follow_up`,** such as `sandbox`,
  rather than ignoring them; one past the machine file's limits is refused.
- **Breaking: an agy consultation over ACP may read any file,** as a headless one may, so a
  `continue_fresh` successor can read the old transcript; your agy `read_file` deny rules do not
  hold over ACP.

- **Chat with any supported delegate in the terminal.**
  Build with the `chat` feature to enable `agentmux chat`.
- **Steer a numbered turn or queue a separate follow-up.**
  Use `steer --turn` for strict delivery and `queue-follow-up` for a new turn after settlement.

## v0.6.0

- **Breaking:** Running Antigravity turns take a steer over ACP and use a new capture format.
  Restart existing MCP servers with agentmux 0.6.0 before reading ACP consultations.
  Set `launch = "headless"` under `[agy.defaults]` to use stream-json.

## v0.5.0

- **pi and agy can run on a dedicated configuration directory.** pi also supports
  `ignore_user_config: true` for an isolated profile.
- **A Claude or Codex turn cancelled or failed mid-reply keeps the part of the reply it had
  written,** as agy, pi and opencode turns do; Claude runs with `--include-partial-messages`, and a
  Codex turn keeps it only when driven over `codex app-server`.
- **A pi or opencode model, or an opencode variant, that is not offered fails as
  `model unavailable`,** as it does for the other vendors, rather than as `launch failed`.
- **A running pi or opencode turn's spend shows as "at least" until the turn ends,** as an agy
  turn's does, rather than as its final figure.
- **A pi turn that fails because its provider stayed overloaded is resumed automatically,** as
  Claude and Codex turns are, once pi's own short retries give up.
- **Claude, opencode, pi and agy surface delegate questions in their transcripts and status.**
  Use an addressed `steer` to answer a live Claude or opencode question.
- **Opencode turns resume automatically after their provider's overload outlasts opencode's
  retries.** The resume keeps the configuration directory from the previous turn.
- **`continue_fresh` on an opencode consultation can read the old transcript,** which opencode
  refused as outside its working directory.
- **Under `danger_full_access`, an agy write or command that one of your `ask` rules holds is
  refused without ending the turn,** since a consultation has nobody to ask: those rules reach
  agy's `--settings` as `deny` rules.
- **Breaking: a pi delegate loads your pi extensions,** so a guard you run as one sees its tool
  calls; `enable_extensions = false` in `[pi.defaults]`, `--enable-extensions=false` or the MCP
  `enable_extensions` parameter keeps them out, and `[pi.limits] allow_extensions` bounds it.
- **An opencode delegate can load a configuration and its plugins,** your own with
  `ignore_user_config: false` or a dedicated one an `[accounts.opencode.<alias>] config_dir` names,
  while its database stays its own; such a consultation carries no billing promise, and
  `[blocked.opencode]` keeps paid models out.

## v0.4.0

- **An isolated agy delegate on macOS runs on your own agy login, instead of failing until agy is
  signed in a second time inside agentmux's state directory.** `ignore_user_config: true` copies
  only the login into agy's isolated home before each turn.
- **Breaking: a `read_only` agy delegate runs commands, in agy's terminal sandbox, which mounts
  every directory read-only on Linux,** so a reviewer's `git diff` or `rg` no longer ends its
  turn; a sandboxed command can reach the network, and on macOS write `/tmp` and `$TMPDIR`.
- **`agentmux quota` reports agy's windows on macOS, instead of timing out,** because the probe
  now runs agy in your own home, where macOS keeps its login; an agy that is not signed in is
  reported as such.
- **An agy turn that ran out of its usage window fails as `rate limited`, not as an unclassified
  error,** with agy's own note of when the window resets, and the failure reports agy's windows
  from `/usage` where that answers.
- **A running agy turn shows the tokens it has spent so far,** counted from agy's steps, in
  `status` and `list`, instead of `nothing reported yet` until the turn ends.
- **A rate-limited turn reports the accounts' figures probed when it failed,** not those an
  earlier rate-limited turn of the same consultation cached.
- **A settled turn keeps the transcript and outcome it was committed with when a later release
  reads it,** so `wait`, `tail` cursors and `status` agree after an upgrade.
- **`wait` on a rate-limited turn reports what each account has left,** as `status` does, so the
  caller learns where else to send the work without a second call; `agentmux wait --json` carries
  it as `quota`.
- **A keyed opencode consultation keeps opencode's stderr, with the key replaced by `[redacted]`,**
  so a gateway that fails at startup says why in the turn's `stderr.log`.
- **Breaking: a rate-limited Claude or agy consultation resumes itself a minute after its usage
  window reopens,** with `continue` as for an overloaded model; `cancel` it before moving the work
  to another account, or both will run.
- **A Codex turn refused with "You've hit your usage limit" fails as `rate limited`,** and over the
  app-server it shows the window Codex reported.
- **An agy turn that could not authenticate says to sign agy in by running `agy` once,** which
  isolated consultations then use too.
- **`steer` on an agy turn says why it cannot reach the turn, and what to do instead:** wait and
  `follow_up`, or `cancel` and `continue_fresh`.
- **`steer` on a cancelled consultation points at `continue_fresh`,** not at `follow_up`, which
  refuses one.

## v0.3.0

- **An agy `workspace_write` consultation is refused, with agy's own reason and fix, where agy's
  terminal sandbox cannot start,** instead of running a turn whose every command is refused; the
  check calls no model and takes about two seconds.
- **Breaking: `sandbox_workspace_write.writable_roots` in your Codex configuration no longer
  applies to a Codex `workspace_write` delegate,** and `/tmp` or `TMPDIR` is not writable to it
  where it overlaps agentmux's state or machine file. Codex's Windows sandbox and a thread started
  before this release are not covered; ADR 0042 lists the limits.
- **Breaking: an agy delegate reads the whole disk in every mode, as a Codex delegate does, and one
  in `danger_full_access` writes outside its working directory too,** since headless agy ends its
  turn on any call it denies; a `read_only` agy consultation can now read any file you can,
  credentials included. Writes under `workspace_write` stay in the working directory.
- **A consultation whose delegate only called tools before its turn failed can be followed up,**
  such as an agy turn agy ended on a denied call, instead of being refused as one that said
  nothing.
- **A consultation records its working directory with its symlinks resolved, and an automatic
  resume is checked as a follow-up is,** so re-pointing a link cannot move a delegate that may
  write onto agentmux's own policy or state.
- **An agy `workspace_write` delegate can run commands again when your agy settings hold relative
  file rules,** such as `write_file(.git/)`; they are made absolute below the working directory,
  since agy's terminal sandbox refused to start with them.

## v0.2.0

- **Breaking: a delegate that may write its working directory is refused one that holds
  agentmux's own policy or state,** such as the home holding the machine file, since it could raise
  its own limits; so is a Claude `continue_fresh` in an edit-permitting mode, which is given the
  earlier run's directory in the state directory. `read_only` and `plan` consultations are
  unaffected.
- **A long agy turn's context checkpoints no longer report stream drift.** agy 1.5.20's
  `step_update.checkpoint` steps are read as narration.
- **An agy delegate can build.** `sandbox: workspace_write` runs its commands in agy's terminal
  sandbox, writing only the working directory, and `danger_full_access` runs them unsandboxed
  where `[agy.limits] max_sandbox` allows it.
- **`status` offers a follow-up only when one with the consultation's own settings would be
  accepted, and says why not otherwise,** such as a machine file that no longer loads or no longer
  allows the run's request environment; `status --json` names it in `follow_up_refused`.
- **`list` counts only the delegate questions no steer or follow-up has followed, and `status`
  marks the others.** Both add `unreplied_delegate_questions` to their `--json`.

## v0.1.0

- **An opencode consultation can reach an OpenAI-compatible endpoint the machine file defines,**
  local or remote; `[opencode.providers.<id>]` names its `base_url`, models and, for a paid one,
  `api_key_env` and `billing = "api"`.
- **opencode is a fifth delegate, and its running turns can be steered.** `--delegate opencode`
  (`delegate: "opencode"`) runs `opencode serve` read-only, in a home of the consultation's own,
  on the model named as `provider/id`.
- **pi is a fourth delegate, and its running turns can be steered.** `--delegate pi`
  (`delegate: "pi"`) runs `pi --mode rpc` with your pi configuration, read-only, on the model
  named as `provider/id`.
- **agy, Google's Antigravity CLI, is a third delegate.** `--delegate agy` (`delegate: "agy"`)
  reaches Gemini models on a Google AI subscription, read-only; it always runs the project's own
  `.agents` tooling, and `ignore_user_config` keeps out only the user's.
- **A running Claude turn can be steered.** Its supervisor holds Claude's input, so `steer` reaches
  it until Claude reports its result.
- **A Claude turn ends when Claude exits, and keeps what Claude answers after its first result,**
  to a late steer or a background task that finished.
- **Breaking: agentmux v0.0.13 and older cannot read a steerable Claude turn.** Restart every MCP
  server started before upgrading.
- **A follow-up is refused once the vendor no longer holds the session,** pruned, deleted or
  archived, instead of running from an empty context; `status` no longer reports it `resumable`,
  and the refusal points to `continue_fresh`.

## v0.0.13

- **The codex app-server protocol is pinned to codex-cli 0.171.0,** up from 0.162.1.

## v0.0.12

- **A delegate's mid-turn questions are surfaced.** A codex question shows as
  `### assistant (question)`, `status` and `list` report them, and `wait` with
  `or_delegate_question` (`agentmux wait --or-delegate-question`, exit 12) returns on one.

## v0.0.11

- **A consultation's spend is counted per turn.** `status` summed codex's cumulative reports into
  many times the real spend; `status` and `list` now show per-turn and total spend, and `list`
  gains `--since`.
- **A turn reports the processes it left running.** The first question tells the delegate that
  background jobs may be stopped with the turn, and `status` warns when a codex app-server turn
  left processes behind.
- **A launch is refused once the agentmux executable was replaced.** An MCP server that outlived
  an upgrade failed its consultations long after `start`; restart it after upgrading.
- **Breaking: the store no longer renumbers zero-based turn directories.** Open runs left by
  agentmux v0.0.9 or older with v0.0.10 first.

## v0.0.10

- **An overloaded model no longer stops a consultation.** Its turn resumes with "continue" after
  30 seconds, backing off to 15 minutes, at most 12 times in a row; `cancel` stops a pending
  resume.
- **Label consultations and filter them.** `start` and `follow_up` take a `label`, and `list`
  filters by `label` and `state`.
- **Continue in a fresh session when a consultation's own cannot go on.** `continue_fresh`
  (`agentmux continue-fresh`) hands the transcript and working tree to a new consultation.
- **`tail` can start from the end of the transcript.** `tail { from_end: true }` or
  `agentmux tail --from-end`.
- **Breaking: turns are numbered from 1 everywhere, directories included.** `turns/0001` is
  turn 1, and existing runs are renumbered when the store opens.
- **Breaking: earlier failed turns are reported beside the state, not inside it.** `status --json`
  replaces `earlier_failure` with `earlier_failures`.
- **Breaking: a usage window "reopens" only when it is exhausted.** `status --json` replaces the
  rate limit with `usage_window`, which carries `exhausted` and `used_percent`.

## v0.0.9

- **Steer a running codex turn.** A codex consultation that inherits its account's settings runs
  over `codex app-server`, so `steer` reaches it mid-turn; `codex_exec` keeps `codex exec`.
- **Delegates stay on their subscription.** API keys, endpoints and auth tokens are removed from a
  delegate's environment unless its account sets `billing = "api"`.
- **Choose what a delegate loads and may do.** Delegates load your CLI configuration, codex runs
  read-only and claude in plan mode by default, and `[codex|claude.defaults]` and `.limits` in
  the machine file, request parameters and flags change that.
- **`wait` returns when a turn's delegate exits.** `agentmux wait` and the MCP `wait` tool block
  until the turn settles instead of polling.
- **The machine file can block a model and name the one to use instead.** `[blocked.<vendor>]`.
- **Consultations are kept for a week by default.** The machine file's `retention` sets another
  window.
- **A group-writable config file is accepted when its owner is the group's only member,** as on
  distributions with user-private groups.
- **Installing with Homebrew no longer warns about the macOS quarantine step.**

## v0.0.8

- **A follow-up warns up front when the delegate cannot save its session.** Every launch checks the
  vendor's session store, which a sandboxed shell may deny.
- **A failed turn's status quotes its stderr** when no exit record explains it.
- **More of claude's task events read as known.** Task updates and background task events no
  longer report stream drift.

## v0.0.7

- **A claude resume against a conversation the CLI no longer holds reads as that failure, not as
  drift.**
- **Claude's task and tool progress events no longer report stream drift.**

## v0.0.6

- **Breaking: a model's reasoning effort falls back to the machine file's `[efforts.<vendor>]`.**
  `effort` is now optional; a model no file names runs at the CLI's own default.

## v0.0.5

- **Rewrite model identifiers per machine.** `[models.<vendor>]` in the machine file maps the
  identifier asked for to the one launched.
- **Unknown config keys are warnings, not errors.** `agentmux accounts` lists them.

## v0.0.4

- **The transcript records the model the vendor reports running,** and `result` says "answered by"
  when it differs from the identifier asked for.
- **`follow_up` pages from the new turn** instead of re-sending the whole consultation.
- **Quota reads the login a codex account actually uses** and says whether a claude cache refresh
  succeeded.
- **`result` ends with the next call to make.** Cost is labelled as list price.

## v0.0.3

- No user-facing changes.

## v0.0.2

- **First release: delegate a question to the other vendor's coding agent and keep the whole
  transcript,** over `agentmux mcp` or the CLI.
- **A rate limit carries the time its usage window reopens.**
