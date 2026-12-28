<h1 align="center">agentmux</h1>

<p align="center">
    <a href="https://github.com/romnn/agentmux/actions/workflows/build.yaml"
        ><img
            alt="build status"
            src="https://img.shields.io/github/actions/workflow/status/romnn/agentmux/build.yaml?branch=main&label=build"
    /></a>
    <a href="https://github.com/romnn/agentmux/actions/workflows/test.yaml"
        ><img
            alt="test status"
            src="https://img.shields.io/github/actions/workflow/status/romnn/agentmux/test.yaml?branch=main&label=test"
    /></a>
    <a href="https://deps.rs/repo/github/romnn/agentmux"
        ><img alt="dependency status" src="https://deps.rs/repo/github/romnn/agentmux/status.svg"
    /></a>
</p>

`agentmux` delegates a question to another vendor's coding agent and captures the whole transcript.

A coding agent running inside one harness — Claude Code, Codex — spawns the *other* vendor's CLI,
runs a prompt through it, and gets back every message of that run: the assistant turns, the injected
hook feedback, the warnings, the failure, and where each of them came from. The delegate's tool calls
are left out, so the transcript stays short to read; each turn's `events.jsonl` keeps them.

### Why

Delegating to a subagent of your *own* vendor is already native to both harnesses. Reaching across
vendors is not, and the naive way to do it — shell out, read the final message — loses precisely the
part worth having:

- A blocking `Stop` hook can reopen a finished turn and leave the final result an **empty string**
  while the run reports success. The actual report is an earlier message; a last-message-only reader
  sees nothing at all.
- Codex emits `item.completed` events of type `error` that are **warnings**, not failures. Treating
  them as terminal turns every successful consultation with a warning into a failed one.
- An unknown model comes back as an ordinary "success" envelope with an error flag set inside it.

`agentmux` reads the streaming JSON every CLI already emits, keeps every message with its source
attached, and never hides a failure by discarding the messages collected before it.

It is deliberately **model-agnostic**: model ids and reasoning-effort values are opaque strings
passed straight through. A new model never requires an `agentmux` release, and when a value is
wrong, the delegate CLI's own error — which names the values it does accept — is surfaced verbatim.

### Installation

Pick one:

```bash
# With Homebrew
brew install --cask romnn/tap/agentmux

# From source, which compiles it and takes a few minutes
cargo install --locked --git https://github.com/romnn/agentmux agentmux-cli
```

There is no crates.io release: the name is taken by an unrelated crate.

You also need whichever delegate CLIs you intend to use (`claude`, `codex`, `agy`, `pi`, `opencode`) on your
`PATH`, already authenticated.

### Use as an MCP server

`agentmux mcp` speaks the Model Context Protocol over stdio.

**Claude Code**

```bash
claude mcp add agentmux -- agentmux mcp --deny claude
```

That writes the entry below, which can also be added by hand: to `~/.claude.json` under
`mcpServers` for every project (`--scope user`), or to a checkout's `.mcp.json` (`--scope project`).

```json
{
  "mcpServers": {
    "agentmux": {
      "command": "agentmux",
      "args": ["mcp", "--deny", "claude"]
    }
  }
}
```

**Codex** — add to `~/.codex/config.toml`:

```toml
[mcp_servers.agentmux]
command = "agentmux"
args = ["mcp", "--deny", "codex"]
# Codex kills a tool call after 60 seconds by default, which is shorter than the wait `ask` and
# `result` accept. Raising it lets a caller block for a whole short consultation; a long one is
# waited for with `agentmux wait` in a shell, which no tool timeout ends.
tool_timeout_sec = 600
```

`--deny <vendor>` keeps the server to the job it exists for. Each registration denies the vendor of
the harness it is registered in, because that harness already spawns same-vendor subagents itself —
natively, in-process, and under its own supervision, which is cheaper and better managed than
anything `agentmux` can start for it. So under Claude Code the tools offer `codex`, `agy`, `pi`,
`opencode` and `acp`, and under Codex they offer `claude`, `agy`, `pi`, `opencode` and `acp`.

A denied vendor is left out of the `delegate` choices `ask` and `start` advertise, so a calling
model does not spend a call discovering it; one that names it anyway is refused before any process
starts, and so is a `follow_up` that would resume it. `quota` still reports every vendor — denial
restricts consultations, not usage probes, which may start a CLI but never ask a model.
`--deny claude-code` is accepted as another spelling of `--deny claude`, and denying every vendor is
refused rather than served, since it would leave nothing to consult. The flag is a server flag only:
`agentmux ask` in a terminal still reaches any vendor. Leave it off when the server is how you
reach a second account of your own vendor — it refuses the vendor as a whole, not one account.

### Tools

Both hosts cap how long a tool may block — Codex at 60 seconds by default, Claude Code at ten
minutes — and both cap how much a tool may return. A review takes longer than either. So `start`
returns an id the moment the delegate is running, the child is detached and survives an `agentmux`
restart, and every result carries the path to the transcript on disk. The inline text is a bounded
convenience; the file is the record. `wait` is the one tool that blocks for as long as a turn
takes; see [Waiting for a consultation](#waiting-for-a-consultation).

| Tool             | What it does                                                                               |
| ---------------- | ------------------------------------------------------------------------------------------ |
| `ask`            | Start a consultation and wait up to `wait_seconds` for it — the one-call path              |
| `start`          | Start one and return the id immediately, for work that will take minutes                   |
| `status`         | State, elapsed time, message count, token usage, and anything that needs a warning         |
| `tail`           | The transcript since a cursor, or its newest bytes, plus the next cursor                   |
| `result`         | The complete transcript, paged, optionally after blocking for the consultation             |
| `follow_up`      | Ask one more question, resuming the delegate's own session so the brief is retained        |
| `queue_follow_up` | Queue a separate turn after successful settlement                                          |
| `withdraw_follow_up` | Remove a pending question before it starts                                                |
| `resume_follow_up_queue` | Resume dispatch after a hold                                                          |
| `fork`           | Ask a finished consultation something in a copy of its session, leaving it as it is        |
| `continue_fresh` | Continue in a new session that reads the old transcript, when the old session cannot go on |
| `steer`          | Steer a running consultation, with an optional turn number for strict delivery            |
| `wait`           | Block until a turn has settled or its delegate asks you something, with no time limit      |
| `cancel`         | Stop a running consultation or a pending automatic resume, keeping what was collected      |
| `list`           | Recent consultations with their ids, labels and totals, by `label`, `state` or `since`     |
| `quota`          | What each configured account has left, in the vendor's own numbers — free, no tokens       |
| `models`         | The models a delegate can run, and the efforts each takes — free, no tokens                |

### Use from the command line

The same consultation operations are available on the command line for every vendor.

```bash
# One consultation, start to finish.
agentmux ask --delegate codex --model astra --effort high \
  'Review the diff against main for correctness bugs. Cite file:line.'

# A long review, watched as it arrives, then collected once it has settled.
agentmux start --delegate claude --model opus --effort xhigh --keep --label 'REVIEW CRD G1' \
  --file review/brief.md
agentmux tail <run-id> --follow
agentmux tail <run-id> --from-end --max-bytes 2000    # just the latest output
agentmux wait <run-id>    # exits 0 completed, 10 failed, 11 cancelled, 12 asked, 13 left work running

# A correction targeted at the first running turn, from another terminal.
agentmux start --delegate codex --model sol --effort high \
  'Review the diff against main for correctness bugs. Cite file:line.'
agentmux steer <run-id> --turn 1 'Leave the tests alone; the bug is in src/run.rs.'

# One more question, in the delegate's own session.
# A `--label` labels this turn and the ones after it; without one the turn keeps the current one.
agentmux follow-up <run-id> 'Which of those would you fix first, and why?'
agentmux follow-up <run-id> --label 'RE-REVIEW after rework' 'The fix is in; review it again.'

# The same question from the same point, in a consultation of its own.
agentmux fork <run-id> 'What would you change if we dropped the cache?'

# A session a content filter refuses whatever is asked, handed over to a new one.
agentmux continue-fresh <run-id> 'Finish the alias-expansion limit.'

# Read-only, but with network, for a question that needs `cargo` or `gh` to answer.
agentmux ask --delegate codex --model sol --effort high --network-access \
  'Does the latest tokio release still support our MSRV?'

agentmux list
# A heartbeat in one call: label, cwd, model, effort, newest outcome and last activity per run.
agentmux list --label review --state failed --json
agentmux list --since 2026-10-31T16:00:00+01:00   # started at or after an RFC 3339 instant
agentmux prune            # drop consultations past their retention

# Every command takes --json; a consultation's state is always under `outcome`.
agentmux status <run-id> --json | jq -r .outcome.state

# Which accounts this machine has, and what each has left.
agentmux accounts
agentmux quota

# The models a delegate can run, here those whose name contains "opus".
agentmux models --delegate claude opus
```

### Chat in the terminal

```bash
cargo run -p agentmux-cli --features chat -- chat --delegate codex --model sol
cargo run -p agentmux-cli --features chat -- chat --resume <run-id>
```

Type your message and press <kbd>Enter</kbd> to send or queue it. <kbd>Alt</kbd>+<kbd>Enter</kbd>
adds a newline. Send `/steer <message>` to steer a running turn when supported.
Chat uses your terminal's scrollback, including tmux copy mode. <kbd>Ctrl</kbd>+<kbd>C</kbd> closes
chat and leaves the consultation running.

### Accounts

An agent asking for a second opinion knows it wants "the personal account". It has no way to know
where that account's credentials live, and the answer differs on every machine. `agentmux.toml`
is the map between the two, so one prompt works everywhere:

```toml
# ~/.config/agentmux/agentmux.toml

# Applied to every delegate launch, before any account chooses an identity.
[launch]
env = { DISABLE_HOOKS = "true" }
env_passthrough = ["AWS_REGION"]
# The only names a single call's `env` may set. Nothing, unless listed here.
request_env = ["REVIEW_MODE"]

# Used when a caller names no account.
[defaults.claude]
account = "personal"

# A second logged-in profile.
[accounts.claude.personal]
config_dir = "~/.claude-personal"
description = "Personal Max subscription"
# Run this account's delegates with its own settings, hooks and MCP servers, whatever the vendor's
# `ignore_user_config` default says; `false` runs them isolated.
inherit_settings = true

# A key kept out of the file, read from the environment at launch.
# A key is billed per token, so the account must say it may be: see "Billing safety".
[accounts.claude.ci]
api_key_env = "CI_ANTHROPIC_KEY"
billing = "api"

# A gateway that authenticates with a bearer token rather than a key (Claude only).
[accounts.claude.gateway]
base_url = "https://llm-gateway.example.com"
auth_token_env = "GATEWAY_TOKEN"
billing = "api"

# A locally served OpenAI-compatible endpoint.
[accounts.codex.local]
base_url = "http://localhost:11434/v1"
api_key = "ollama"
billing = "api"
```

Aliases are opaque, exactly like model identifiers: agentmux keeps no roster, and naming one that
does not exist returns an error listing the ones that do. Omit `account` entirely and the
`[defaults]` alias is used, or the vendor CLI's own configuration when the file names none, which
is right on a machine with one login per vendor and needs no file at all.

Choosing an account **withholds** that vendor's credential variables from the host environment —
and from the `[launch]` layer — so an exported `ANTHROPIC_API_KEY` cannot silently outrank the
account you asked for. That is the whole point: without it a caller believes it switched accounts
while spending another. A `CLAUDE_CODE_OAUTH_TOKEN` in `[launch]` is withheld from a named account
too; one that is to run on such a token sets it in its own `env`. With no account named, a Codex
delegate follows the host's `CODEX_HOME`; a Claude delegate deliberately does not follow the host's
`CLAUDE_CONFIG_DIR`, because under Claude Code that variable names the launching session's own
identity, and runs against the CLI's default directory instead.

**Two files, two jobs.** A *machine* file — `$AGENTMUX_CONFIG`, `~/.config/agentmux/agentmux.toml`,
`~/agentmux.toml`, or the platform config directory when it lies under your home — may define
accounts, model rewrites, default efforts, the retention window, and what a delegate loads and may
do. `AGENTMUX_CONFIG` must be
absolute and is the one way to keep the file anywhere else; `XDG_CONFIG_HOME` and `APPDATA` count
only when they point under your home, so a container that points them at a workspace cannot turn a
checkout into a machine file. A *project* file, found by walking up from the delegate's working
directory to the root of its repository (the nearest `.git`), or to just below `$HOME` when it is in
none, may only **select** an account:

```toml
# <repo>/agentmux.toml — safe to commit
[defaults.claude]
account = "clientx"
```

A project file that tries to define an account, a `[launch]` table, a `[models]` rewrite, an
`[efforts]` default, a `[blocked]` model, a `retention`, or a `[codex]` or `[claude]` permission
table is refused by name. It has to be, because
such a file arrives with a `git clone`: were it able to name a `base_url` and an `api_key_env`,
cloning a repository and asking for one second opinion would send your key to whoever wrote it. For
the same reason a project file may choose *which* of your accounts pays but nothing more: an account
it selects runs isolated unless the call says otherwise, and does not bring its own `request_env`
with it. On Unix either file is read only when you own it and nobody else can write it: a group
write bit is accepted only when the account databases report you as the group's sole member, as in
the user-private groups behind Ubuntu's default umask `002` (other platforms check only that it is a
regular file), and a file that cannot be parsed is reported by position, never by quoting the line.

**A key agentmux does not know is a warning, not a failure.** One machine file is read by every
agentmux on the machine, including the MCP servers that have been running since before you added
the key; refusing the file would take those servers out entirely over a table they have no use for.
So an unknown key is ignored, named on stderr and listed by `agentmux accounts` as `ignored`, and
the rest of the file takes effect. The same warning is what a misspelling gets — `configdir` for
`config_dir` can leave that account on the CLI's own login, and an account left with nothing
understood is refused — so read the `ignored` lines: the two need
opposite fixes, and only one of them is fixed by upgrading.

### Listing models

`agentmux models --delegate <vendor>`, and the `models` tool, ask the delegate's own CLI which models
it can run, and list the reasoning efforts each takes where the CLI says so. It costs no model turn.
The CLI is asked as a consultation would launch it, on the account you name or the default one, so
the list can differ from the one you get by running the CLI yourself: a pi or opencode delegate, for
example, does not load your own configuration unless you ask for it. This machine's aliases come
first, with what each one runs, then the models the machine file declares for its opencode
providers, then the CLI's own. Each name is put to the checks `start` makes, so one that `start`
would refuse is listed as `refused` with the same answer: a blocked model, or a model of an opencode
provider whose key is not set. When the CLI cannot be asked, the list holds only the names the
machine file defines and says why it is `incomplete`, which does not mean that there are no other
models. An opencode list always says so, because opencode lists only the providers it has loaded by
then: ask again for a model that is missing. Why is in [ADR 0067](adr/0067-models-are-listed-by-asking-the-delegates-cli.md).

### Model rewrites

A caller names the model it wants, and the name it names is often one a person wrote into a prompt
weeks ago — "fable", the family rather than whichever point release is current. The machine file is
where the two are reconciled, so a rule written once outlives every prompt that predates it, and a
family alias on the left is what a caller is told to prefer:

```toml
# ~/.config/agentmux/agentmux.toml

[models.claude]
# Asked for on the left, launched on the right.
"opus" = "claude-opus-5-5[1m]"
"fable" = "claude-fable-5-1"
"sonnet" = "claude-sonnet-5"

[models.codex]
"sol" = "gpt-6.1-sol"
"astra" = "gpt-6-astra"
```

agentmux still keeps no roster of models: an identifier the file says nothing about reaches the CLI
untouched, so a model released this morning works this morning and a rewrite for it is one line you
add when you want it. A rewrite is exactly one substitution — the result is never looked up again,
and a file whose rules would chain is refused when it is read, so what one line says is what runs.
Rules are per vendor, matched exactly as the CLI matches them, and pinned at `start`: a file edited
between two questions cannot answer the second half of one transcript with a different model.

A consultation whose model was rewritten says so wherever it is described — `codex gpt-6-astra …
(asked for astra)` — because a caller that pinned a model and read a different one back would
otherwise have no way to tell a rule of its own machine from a pin agentmux ignored. `agentmux
accounts` lists the rules alongside the accounts. Only a machine file may define one, for the same
reason only a machine file may define an account: a project file arrives with a `git clone`, and
which model answers is a decision about what you pay and what you are told.

### Default efforts

Most callers pin the reasoning effort, and should: a review left to a default is how it silently
runs at the wrong depth. For the ones that leave it out, the machine file names an effort per
model, keyed by the identifier that runs — after any rewrite above — so every consultation of that
model shares it whatever name it asked by:

```toml
# ~/.config/agentmux/agentmux.toml

[efforts.claude]
"claude-fable-5-1" = "high"

[efforts.codex]
"gpt-6-astra" = "medium"
```

The effort also reaches a consultation that asks for the model by a name of Claude's own, as a
block does; see [below](#blocked-models). It does not replace the effort in an agy name such as
`gemini-4-carbon-high`.

A fallback only: an effort the caller names is never overridden, and a model the file says nothing
about runs with no effort passed at all, at the CLI's own default. Both columns are plain strings
that reach the CLI verbatim, like the rewrites, so a vendor's new effort vocabulary is a line in
this file and never an `agentmux` release. A default keyed by a model the same file rewrites away
is refused when the file is read, because it could never apply and would read as though it did.
Every description of a consultation names the effort that ran, and `agentmux accounts` lists the
defaults under `efforts`.

### Blocked models

A model can be too expensive, or retired in favour of a cheaper one, while prompts written weeks ago
still name it. The machine file can block it and say what to ask for instead, either as the
recommendation alone or as a table that also says why:

```toml
# ~/.config/agentmux/agentmux.toml

[blocked.codex]
# Blocked on the left; the model to ask for instead on the right.
"gpt-5.6-sol" = "sol"
"gpt-6-sol" = { use = "sol", reason = "gpt-6.1-sol is much cheaper" }

[blocked.claude]
"claude-opus-5" = "opus"
"claude-fable-5" = "fable"
```

A new consultation whose model is blocked is refused before anything is launched, naming the model
to use instead: `codex model "gpt-6-sol" is blocked by this machine's agentmux configuration; use
model "sol" instead (gpt-6.1-sol is much cheaper). No delegate was launched.` The recommendation is
never launched in the caller's place, because which model answers is the caller's choice to make
knowingly. The model checked is the one that would run, after any rewrite above, so an old
spelling the file rewrites to an allowed model still works. A follow-up is not checked: it keeps the
model its consultation started with, so a block added later does not strand a review that is
already paid for.

Claude Code has names of its own for its models, such as `opus`, `best` or `claude-opus-5[1m]`.
Block the full identifier, as above, and the block holds for each name that runs it: `claude model
"opus" runs "claude-opus-5", which is blocked by …`. For that, `start` asks the CLI what the name
stands for when the machine file blocks a Claude model or names a default effort for one, which
takes a fraction of a second and no model turn. If the CLI does not say, agentmux warns on stderr
and checks the name alone. A rule for a name that ends in `[1m]` covers that name only.

agy lists each model once per effort, such as `gemini-4-carbon-high`. Block `gemini-4-carbon`, and the
block holds for all of them. A rule for a name with an effort covers that name only.

A file whose rules contradict each other is refused when it is read: a rewrite onto a blocked model,
a block keyed by a model the same file rewrites away, and a recommendation that is itself blocked.
Nothing else is checked about the recommendation, which reaches the CLI like any other model a
caller names. The MCP server's instructions list the aliases and blocked models it found when it
started, for the vendors it launches, and `quota` lists them again from the current file on every
call, saying so when there are none; `agentmux accounts` lists them under `blocked`. Only a machine
file may block a model.

### Retention

A consultation is kept until its delegate has written nothing for a week, then removed by the sweep
that runs when an MCP server starts or by `agentmux prune`. The clock runs from the delegate's last
write, not from the start, so a long review is not stale the moment it ends. The machine file can
set another window, in `humantime` units (`36h`, `30d`, `1w`, `2w 3d`, `1 week`):

```toml
# ~/.config/agentmux/agentmux.toml
retention = "30d"
```

A value that is not a duration, or is zero, fails the load. `keep: true` on `start` or `ask`
(`--keep` on the command line) exempts one consultation from the sweep altogether, until
`agentmux prune <run_id>` removes it. Neither a kept consultation nor one whose delegate is still
running is ever swept. When the configuration cannot be read, a starting MCP server skips the sweep
rather than falling back to the default window.

### Launching from a sandboxed agent

A delegate runs with whatever confines the process that launched it. Run `agentmux start` or
`agentmux follow-up` from the shell tool of a sandboxed agent, such as Codex in `workspace-write`
mode, and the delegate inherits that sandbox. If the sandbox cannot write the directory where the
delegate CLI saves its sessions, the question is still answered, but the session is lost and every
follow-up fails.

agentmux checks for this every time it launches a turn. When it cannot write there, the turn in the
transcript and every status say the consultation cannot be followed up, and `follow-up` refuses with
the reason instead of paying for a resume that cannot work. Two ways to avoid it:

- **Launch through the MCP server.** A host runs its MCP servers outside its sandbox.
- **Grant write access to the session directory alone:** `~/.claude/projects` for Claude,
  `~/.codex/sessions` for Codex, `~/.gemini/antigravity-cli/conversations` for agy. The rest of
  each configuration directory holds settings and hooks.

A turn that fails for a reason its CLI printed only to stderr has that reason quoted by `status`.

### Rate limits

Every consultation records the usage window its vendor reported, and a rate-limited failure says
when the window reopens rather than only that it closed — the difference between "wait four
minutes" and "wait nine hours, go elsewhere". On a refusal, agentmux also reports what the
machine's *other* accounts have left, so the next call is obvious.

When Claude or agy said, with the refusal, when the exhausted window reopens, agentmux resumes the
consultation itself a minute after that, as it resumes an overloaded model
([below](#overloaded-models)), sending `continue` in the same session: Claude reports the window
in its stream, and agy in its error's `Resets in 1h40m53s`, counted from when agy wrote it. A
pending resume may be hours away; `cancel` stops it, so you can ask with another account instead.
A rate-limited Codex turn is not resumed: Codex reports its windows apart from the refusal, so
none of them says which one refused it.

`agentmux quota` asks the same question at any time. It costs nothing and spends no tokens: Claude
answers from the cache it keeps itself, refreshed with its own free `/usage`; Codex answers over
its app-server protocol; agy answers its own `/usage` locally, with a `reset_time` at the Unix epoch
for a window nobody has used yet.

The numbers are the vendor's own, passed through unchanged. agentmux does not rank accounts,
because a percentage means nothing without the plan behind it — every absolute figure comes back
null on a subscription — and because a per-model window like `Fable` is reported by display name
while agentmux only ever sees an opaque model id. An account that could not be asked is reported
as **unavailable, not idle**; an unauthenticated configuration directory answers "0% used"
cheerfully, and anything ranking on "least used" would route straight to the broken one.

### Overloaded models

A turn whose model is at capacity reports `failed (model overloaded)` in `status`.
If its session can be resumed, the supervisor waits 30 seconds and sends `continue` with the same
session and model. A session must have a reply or tool call to continue. Each
further overload in a row doubles the wait, up to 15 minutes, and after 12 automatic resumes in a
row that all failed again, overloaded or [rate limited](#rate-limits), agentmux stops and says so.
A turn that ends any other way, or a follow-up of your own, ends the run.

While a resume is pending, `status` and a `wait` on the failed turn say when it is due and which
turn it starts (`agentmux resumes this automatically at … as turn 2 (attempt 1 of 12)`), and the turn
to wait for next can be waited for once that time has passed. The transcript notes under the
automatic turn's `continue` that agentmux sent it, why, and with which attempt, and its
`invocation.json` records the same as `auto_resume`. `cancel` stops a pending resume and leaves the
turn failed. Why it works this way is in [ADR 0027](adr/0027-automatic-resume-after-overload.md), and
the resume after a rate limit in
[ADR 0049](adr/0049-automatic-resume-when-the-usage-window-reopens.md).

### A delegate that dies

A turn whose CLI is killed or crashes after it had begun to work reports `failed (interrupted)` and
keeps what it had written. If its session can be resumed, the supervisor resumes it as after an
overload, up to three times in a row. It tells the delegate that its process died and to check what
its last command or edit left behind. A CLI that dies before it says anything reports
`failed (launch failed)`, and you ask again. To stop a delegate use `cancel`: one you kill by hand is
resumed too. After a reboot nothing resumes by itself, and a follow-up continues the consultation. Why
is in [ADR 0070](adr/0070-a-turn-whose-delegate-died-is-resumed.md).

### A delegate that has gone quiet

A turn can say nothing for a while because its CLI is asking an overloaded model again, or is
summarizing the conversation to make room in the model's context. `status` says so as `activity`
while the CLI reports it, with the attempt and, for Claude and opencode, when it asks again; Codex
counts its attempts only in the reason. This retry is the CLI's own, inside the turn; a turn agentmux
resumes after a failure is shown as `auto_resume`.

Codex says when a request failed but never that the next one got through, so its retry is shown only
for as long as it is the last thing Codex reported about the turn. agy reports neither, and Codex
only over its app-server, not with `codex exec`.

### Sessions a content filter keeps refusing

A turn a provider's guardrail refuses fails as `content flagged`, and a rephrased follow-up usually
gets past it. Sometimes the session's own context is what trips the filter, and every later turn
is refused however it is worded. `status` counts the refused turns in a row as
`content_flagged_in_a_row`, and from two on it suggests `continue_fresh` (`agentmux
continue-fresh <run-id> '…'`) instead of a follow-up. That starts a new consultation with the same
delegate, model, effort, permissions, working directory, environment and label, whose first
question names the old consultation, gives its transcript's path, says the working tree may hold
its uncommitted work, and then asks the new question. It takes the same permission changes as a
follow-up, such as `sandbox` (`--sandbox`), and what it is not given keeps what the old
consultation's newest turn ran with; unlike a follow-up, it may change an agy delegate's
`ignore_user_config`, since it starts a new session. The new consultation's `meta.json` records
`continues`, the old one's `continued-by.json` names its successor, and each one's `status` points
at the other. A Claude delegate is given `--add-dir` for its copy of the old transcript, so it
can read the transcript; an agy delegate reads the whole disk anyway. Why it works this way is in
[ADR 0029](adr/0029-continue-in-a-fresh-session.md).

### Forking a consultation

`fork` (`agentmux fork <run-id> '…'`) asks a finished consultation something in a new one. Its
delegate begins with everything the old one has seen and said, in a session of its own, and the old
consultation stays as it is. Use it to put several questions to one long review, or to try a line of
questions you may want to drop.

The fork runs as a follow-up would: the same delegate, account, permissions, working directory and
label, with the changes you give it. It has its own transcript, which starts with its own first
question, and counts only what it spends itself. The transcript of what it forked is kept beside it
as `forked-from.md`, and its `status` names the consultation and the turn as `forked_from`. Two
delegates that may write share one working tree, so give the second something to read.

`fork` returns at once, like `start`. Whatever you ask the old consultation next is no part of the
fork, however soon you ask it: that turn's delegate starts once the fork has read the session, which
usually takes seconds.

`agy` with `workspace_write` cannot be forked, since only agy's ACP can, and neither can an `acp`
delegate. Hand such a consultation over with `start --continues` instead. Why it works this way is in
[ADR 0069](adr/0069-a-fork-is-a-consultation-in-a-copy-of-the-session.md).

### Beginning with a session of your own

`--fork-session <id>` on `start` and `ask` (`fork_session` on their MCP tools) begins a consultation
with everything a Codex session of yours knows, such as one you have open in a terminal:

```bash
agentmux start --fork-session <session-id> --delegate codex --model sol \
  --ignore-user-config=false 'Which of the options we discussed is the safest?'
```

The id is the one `codex resume <id>` takes. The delegate works in a session of its own that begins
as a copy of yours, up to the last turn completed there, so you can go on in yours meanwhile, and
nothing you say there later reaches the consultation. Its transcript holds its own turns alone and
names your session, as `status` does under `forked_from`.

The session must have worked in the consultation's directory, and is looked for in the Codex home of
the consultation's account, whichever login it was had with. It works for Codex delegates that load
your configuration, the ones agentmux runs over Codex's app-server; any other is refused. What your
session had spent is not known, so `status` leaves the usage of the consultation's first turn out of
its total, and the line under that turn includes what your session had used. Why it works this way is
in
[ADR 0071](adr/0071-a-consultation-can-begin-with-a-session-of-the-users.md).

### Handing a consultation to another delegate

When an account runs out of quota, or another model should take a finished consultation up, start
that one with `continues` (`--continues`):

```bash
agentmux start --continues <run-id> --delegate claude --model opus 'Check the last finding.'
```

The new delegate gets the old transcript and working tree as `continue_fresh` gives them, and each
consultation's `status` names the other. Everything else is as for any `start`: the delegate,
account, permissions and label are the ones you give, and only the working directory defaults to the
old consultation's. A pending automatic resume of the old one has to be cancelled first. Why is in
[ADR 0066](adr/0066-start-can-continue-a-consultation-with-another-delegate.md).

### Environment

Three layers reach the delegate, each overriding the last: the `[launch]` table above, then the
chosen account's own `env`, then whatever one call asks for — `--env KEY=VALUE` on the CLI, an
`env` object on the MCP tools. Useful when a consultation inherits its account's settings and that
tooling reads configuration of its own; an isolated delegate loads nothing that would read it.

A per-request `env` may set only the names `agentmux.toml` lists under `request_env`, and by
default that is nothing. A request arrives from a delegating agent acting on text it was given, and
there is no list of names dangerous enough to refuse that stays complete: `PATH` chooses which
binary runs, `NODE_OPTIONS` runs code inside the CLI before it reads a setting, and the next runtime
will read one more. So the operator names what may be set, in a file no request can reach. An
account's own `request_env` applies when the machine file or the call chose the account, not when
a checkout's project file did. The values of `env` are never printed back, so a key put there
stays there. On Windows, where the operating system reads environment names without regard to
case, agentmux spells every name in upper case on the way in, so `path` and `PATH` are one name
everywhere it looks.

### Billing safety

A delegate runs on the subscription its CLI is logged in with, unless the machine file says
otherwise for the account it runs on. A key or endpoint override found in the environment can move
a CLI onto per-token API billing — which one wins over a stored login depends on the vendor and the
login — so without this a key the launching shell happened to export could quietly turn a
consultation into a paid one.

**`billing = "subscription"` is the default**, and needs no configuration:

- Every API-key and billing-override variable is removed from the delegate's environment at the
  launch itself, whichever layer put it there: the host, `[launch]`, an account's `env`, or a
  call's `env`. That is any name ending in `_API_KEY` or `_API_KEY_FILE`, any `ANTHROPIC_`,
  `CLAUDE_`, `OPENAI_`, `AZURE_OPENAI_` or `CODEX_` name that names a URL (`_BASE_URL`,
  `_URL_OVERRIDE` and the like) or ends in `_ISSUER` or `_AUTH_TOKEN`, and
  `ANTHROPIC_CUSTOM_HEADERS`, `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`,
  `CLAUDE_CODE_USE_FOUNDRY`, `AWS_BEARER_TOKEN_BEDROCK` and `CODEX_ACCESS_TOKEN`, in any case.
  A subscription token such as `CLAUDE_CODE_OAUTH_TOKEN` is not among them.
- A call whose `env` names one of those is refused, even when `request_env` lists it.
- An account that sets `api_key`, `api_key_env`, `auth_token`, `auth_token_env` or `base_url` is
  refused at launch, naming the field; `agentmux accounts` marks it in advance.
- The quota probes run with the same base environment a delegate starts from and the account's
  configuration directory, always scrubbed of those names, and without the `[launch]` or account
  layers.

**`billing = "api"`** on an account in the machine file lifts exactly those restrictions for that
account, as in the [examples above](#accounts): it permits API pricing, and agentmux cannot
tell whether the CLI then uses the account's key or a login. Every report on such a consultation
says so:
`billing=api` beside the delegate in the header every tool and `agentmux status` print and in
`list`, `"billing": "api"` in `--json`, and a line under the question in the transcript. The key is
still the account's own; a key the host exported is withheld, as it is for any account that was
named.

A call may pin the pricing it expects, with `billing` on `start` and `ask` (`--billing` on the
command line), as it pins a model. `api` is refused unless the account opted in, so it cannot
switch API pricing on; it only makes a consultation that is meant to use the account's key fail
rather than run under the subscription rule. `subscription` keeps even an account that allows API
pricing on its login, and is refused for one that authenticates only with a key. Whatever the
first turn was allowed is pinned for the consultation's follow-ups, however the files change in
between.

A project `agentmux.toml` may select an account that opts in, but the opt-in does not come with it:
the consultation runs under the subscription rule, and an account that names a key is refused.
That file arrives with a clone, so it may say which account runs, never that a key reaches it.

The rule is about the environment, because that is where a key a project needs for its own
backend ends up by accident. What a CLI's own configuration says is left alone: a provider or an
endpoint in `~/.codex/config.toml`, a Codex login made with `codex login --with-api-key`, or a key
in the `settings.json` an inheriting Claude delegate loads is a choice the user made for that CLI.
A Claude delegate names the key source it used when its turn starts, so a turn that did not run
on the subscription says so in the transcript.

**Upgrading from 0.0.8**, which passed keys through: an account that names a key or an endpoint
(`api_key`, `api_key_env`, `auth_token`, `auth_token_env`, `base_url`) needs `billing = "api"`
added to its table in the machine file, or its launches are refused naming the field, and
`agentmux accounts` marks it until then. A key exported in the shell that starts `agentmux`
reaches no delegate any more; to keep using it, give it to an account with `api_key_env` and
`billing = "api"`. Nothing else in the file changes.

### Permissions: what a delegate loads and may do

Every launch passes each CLI's own controls explicitly, so a delegate never takes its sandbox or
permission mode from the user's configuration. The machine file sets what a consultation gets when
the caller names nothing, and the most a caller may ask for:

```toml
# ~/.config/agentmux/agentmux.toml
[codex.defaults]
ignore_user_config = false   # load ~/.codex/config.toml: providers, MCP servers, hooks
sandbox = "read_only"        # or "workspace_write", "danger_full_access"
network_access = true        # unset: Codex's own configuration decides

[codex.limits]
allow_user_config = true
max_sandbox = "workspace_write"
allow_network = true

[claude.defaults]
ignore_user_config = true    # load no settings, hooks or MCP servers
permission_mode = "plan"
tools = ["Bash", "Read", "Grep", "Glob", "WebFetch", "WebSearch"]
disallowed_tools = ["Bash(git push *)"]

[claude.limits]
allowed_permission_modes = ["plan", "default", "acceptEdits", "dontAsk", "auto"]
allowed_tools = ["WebFetch", "Bash(cargo check *)"]  # calls a caller may preapprove, as written

[agy.limits]
max_sandbox = "danger_full_access"  # unset: "workspace_write", as for Codex

[pi.defaults]
enable_extensions = false    # unset: load pi's extensions wherever the limits allow

[pi.limits]
allow_extensions = true
```

Callers choose within those limits: `ignore_user_config`, `sandbox` and `network_access` for
Codex, `ignore_user_config`, `permission_mode`, `tools`, `allowed_tools` and `disallowed_tools`
for Claude, `ignore_user_config` and `sandbox` for agy, and `enable_extensions` for pi, as MCP
parameters on `start` and `ask` or as `--ignore-user-config`, `--sandbox`, `--network-access`,
`--permission-mode`, `--tools`, `--allowed-tools`, `--disallowed-tools` and
`--enable-extensions`. A request beyond a limit is refused before anything is
launched, naming the limit and the file, and never lowered to fit:

```text
cannot launch codex: sandbox="danger_full_access" exceeds codex.limits.max_sandbox="workspace_write"
in /home/you/.config/agentmux/agentmux.toml. Request sandbox="workspace_write" or "read_only". Only
the owner can raise this limit.
```

With no file, every vendor loads the user's configuration, Codex runs read-only with its network
left to Codex's own configuration, and Claude runs in plan mode with the read-only tool list.
`danger_full_access` and `bypassPermissions` can be asked for only when the machine file allows
them, and a default its own limits refuse fails the load. A caller may preapprove a Claude call only
when `[claude.limits].allowed_tools` lists it as written or, where that is not set,
`[claude.defaults].allowed_tools` does. `allow_network = false` also switches the network off for a
consultation that did not choose, so the user's configuration cannot switch it on. Every limit is
the machine file's alone; `agentmux accounts`, `quota` and the MCP server's instructions list each
vendor's defaults and limits.

A delegate that may write its working directory — Codex or agy under `workspace_write`, Claude in
any mode but `plan` and `bypassPermissions` — is refused one that holds agentmux's state directory
or a place it reads the machine file from, such as your home, since it could change its own limits
or other consultations' records. A Claude continuation is refused the same way, because the
earlier consultation's directory it is given lies in the state directory. Codex's
`workspace_write` writes only the working directory and the temporary directories Codex adds:
`writable_roots` in your Codex configuration is overridden, and `/tmp` or `TMPDIR` is excluded
where it overlaps agentmux's state or machine file. Codex's Windows sandbox, which grants `TEMP`
and `TMP`, is not covered.

The transcript header names what a consultation started with, as `sandbox=read-only+network`, and
never changes. `status` and `list` name what its newest turn ran with, and `wait` what the turn it
returns ran with. A follow-up keeps that
unless it passes the same parameters or flags to change them, and a turn that ran with other
settings than the header names says so under its question. The current limits
are checked again before every turn, so a limit tightened since refuses the next turn until it asks
for less.

**How each choice reaches the CLI.** Codex's sandbox goes as `--sandbox` (as `-c sandbox_mode=…`
on a resume, which rejects `--sandbox`), and a workspace-write delegate's network as
`-c sandbox_workspace_write.network_access=…`. Codex's legacy read-only mode has no network switch,
so read-only *with* network runs under a native permission profile defined and selected with `-c`
on every turn: `extends = ":read-only"` with `network.enabled = true`, under a random name drawn
afresh for each launch so no configuration file can extend it. Every `codex exec` turn also pins
`approval_policy="never"` and `approvals_reviewer="user"`, so an `auto_review` reviewer in your
configuration cannot approve a command out of the sandbox; app-server threads get the same.
That was measured against codex-cli 0.163.0, and agentmux refuses it on a codex older than 0.162.1
when it runs over `codex exec`; a turn driven over `codex app-server` sends the same policy as the
`sandboxPolicy` of every `turn/start` instead. Claude gets `--permission-mode`, `--tools` and, when
chosen, `--allowedTools` and `--disallowedTools`. Codex's sandbox governs the commands the delegate
runs, not the MCP servers or hooks a delegate that loads the user's configuration starts.

**A limit is a ceiling on what agentmux requests, not on what your own Codex rules allow.** An
allow-rule in your `.rules` files, or a trusted project's, runs the commands it matches outside the
sandbox, as in your own sessions. `ignore_user_config: true` does not drop the rules in
`$CODEX_HOME/rules`; it drops a project's only when your configuration was what trusted it.

### Loading the user's configuration, or not

Set `ignore_user_config: true` for isolation or `false` to load a configuration.
With `false`, the delegate reads the named account's `config_dir` when it has one.
Without an account or a configured default, it reads your live configuration.

| Delegate | Isolated | Live | Dedicated `config_dir` |
| --- | --- | --- | --- |
| Claude | Empty setting sources | Your settings | `CLAUDE_CONFIG_DIR` |
| Codex | Isolated `codex exec` | Your settings | `CODEX_HOME` |
| agy | Store-owned `agy-home` | Your agy home | An agy home, using the machine's login |
| pi | Store-owned agent directory | Your pi agent directory | `PI_CODING_AGENT_DIR` and home |
| opencode | Private home | Your settings | `OPENCODE_CONFIG_DIR` |

Use `[defaults.<vendor>] account` to select a dedicated profile by default.
The vendor's `allow_user_config` limit applies to live and dedicated configurations.
See [ADR 0052](adr/0052-three-configuration-modes-and-model-cost-control.md).

Isolation skips the user configuration that supplies hooks and MCP servers.
Codex still applies exec-policy rules, and agy still loads project tooling.

```bash
agentmux ask --delegate claude --model opus --effort xhigh \
  --ignore-user-config "Review the diff against main for correctness bugs."
```

An account selected by a checkout's `agentmux.toml` runs isolated unless the call explicitly
asks to load the configuration.

Every delegate is launched with `AGENTMUX_DELEGATE=1`, and `agentmux` refuses to launch a
delegate — or to serve as an MCP server at all — when it finds itself inside one. An isolated
delegate could never reach `agentmux` anyway; one that loads your configuration loads your own MCP
servers, and `agentmux` may be among them: that server then refuses to start, which the delegate
reports as a server that failed. The variable is not the only witness, because Codex starts its MCP
servers with an environment of its own choosing that does not carry it: `agentmux` also walks its
own ancestry and refuses when any ancestor — however many shells or version-manager shims sit in
between — is a delegate it launched that is still running. That second witness needs both
processes to open the same state directory, which Codex's own allowlist cannot tell the nested
one about; with `AGENTMUX_STATE_DIR` or `XDG_STATE_HOME` set to something other than the
platform default, a Codex delegate that loads an MCP configuration naming `agentmux` is
guarded by the variable alone.

### Giving a consultation an MCP server

An isolated delegate has no MCP servers, and one that loads your configuration has all of yours. To
give one consultation the server it needs, define it in your `agentmux.toml` and name it:

```toml
[mcp_servers.docs]
command = "docs-mcp" # a name to find on PATH, or an absolute path
args = ["--index", "/home/me/docs"]
```

```bash
agentmux start --mcp-server docs --delegate codex --model sol 'Which option does the guide recommend?'
```

`mcp_servers: ["docs"]` does the same on the MCP tools `start` and `ask`. A request can only name a
server: what it runs is the machine file's to say. The delegate gets it whatever configuration it
loads, no other consultation sees it, and `status` and the transcript name it.

- **Only Codex delegates** can be given one, and only one that speaks over stdio.
- **A server acts with its own access.** It runs as you, outside the delegate's sandbox, and nobody is
  asked before one of its tools is called. A consultation with `--sandbox read-only` can still write
  through a server that writes, so define a server that only reads where that matters. By defining
  one you let every caller of agentmux hand it to a delegate.
- **`command` and `args` are recorded** with every turn and visible to other processes: keep secrets
  out of them. Codex passes a server only a few of the environment's variables, so one that needs a
  token has to read it from a file of its own.
- **A server that does not start fails the turn**, rather than let the delegate answer without it.
- **Follow-ups keep the server.** Once its definition has changed or gone, a follow-up is refused.
  `continue-fresh` goes on with a changed definition, and `start --continues` without the server.
- Do not define agentmux itself.

Why it works this way is in
[ADR 0073](adr/0073-a-consultation-is-given-the-mcp-servers-it-names.md).

### agy, Google's Antigravity CLI

`--delegate agy` reaches Gemini models, and the others Google's subscription offers, through the
Antigravity CLI, which is what a Google AI Pro or Ultra subscription runs on; `agy models` lists
them. It differs from the other two in five ways; how it is isolated and how its permissions are
pinned is in [ADR 0035](adr/0035-agy-isolation-through-a-home-of-its-own.md) and
[ADR 0041](adr/0041-agy-writes-through-its-terminal-sandbox.md):

- **It always runs the project's own tooling.** agy runs the hooks, MCP servers and plugins of the
  project's `.agents` directory in both modes: agy 1.5.18 loads them from any directory it can
  read, and no setting turns them off. Do not point agy at a checkout you do not trust.
- **It is isolated by a home of its own.** agy has no argument that skips its user settings, hooks
  or MCP servers, so an agy delegate with `ignore_user_config: true` runs with `HOME` set to
  `agy-home` in agentmux's state directory, which agentmux owns and where its conversations stay
  too. It runs on your own agy login, the one `agentmux quota` reports unless your configuration
  sets agy's `HOME`: on Linux the login is in
  the operating system's keyring, and on macOS, where it is a file in the home, agentmux copies it
  there from your home before each turn. The same login is used in the dedicated home named by
  an account. A follow-up keeps the home that holds the conversation.
  `[agy.defaults] ignore_user_config` and `[agy.limits] allow_user_config` work as they do for the
  other vendors.
- **Its permissions are pinned per `sandbox` mode.** Every launch passes these settings, with deny
  rules for MCP calls, browser actions and downloads, which win over any rule allowing them, and
  `useG1Credits: false`, so a model whose quota is used up stops rather than spending AI credits.
  Over ACP, which runs `read_only` and `danger_full_access` turns, agy 1.5.23 applies none of these
  rules: agentmux answers what agy asks about instead, allowing reads in every mode, your
  `read_file` deny rules notwithstanding, refusing everything else under `read_only` and allowing
  everything under `danger_full_access`, MCP calls, browser actions and downloads included.
  Every mode allows reading any file on the disk, as a Codex delegate can, because headless agy
  ends its turn on any call it would have to ask about. `read_only`, the default, runs commands in agy's terminal
  sandbox, so a reviewer can run `git diff` or `rg`, and a command whose write the sandbox blocks
  fails without ending the turn. Probed on Linux with agy 1.6.2, the sandbox let
  neither an HTTPS request nor a TCP connection out, in this mode or the next; agy 1.5.20 let a
  `curl` out, and macOS was not probed for it. On Linux it mounts the working directory and your
  home read-only, while `/tmp` was writable with agy 1.6.2. On macOS it is Seatbelt, which still lets a command write `/tmp` and your temporary
  directory; probed there, writes to a working directory under your home, its `.git` and a
  directory beside it failed, and a checkout inside a temporary directory was not probed. agy's own file writes are denied, and fetching a URL with its own tool asks, which
  headless agy denies.
  On Linux the sandbox hides your home, so tools under hidden paths such as mise's shims are not
  found by a sandboxed command, in this mode or the next; on macOS, probed in your own home, a
  sandboxed command found mise's shims and ran `cargo`. Where the sandbox cannot start, every
  command is refused.
  The two modes that write are asked for with `sandbox`, within `[agy.limits] max_sandbox`, which
  is `workspace_write` unless set:
  - `workspace_write` runs commands in agy's terminal sandbox (`--sandbox`, `accept-edits`,
    `proceed-in-sandbox`), and a command asking to leave the sandbox is refused. agy documents
    its own temporary and build-cache directories as writable there too; probed on Linux, the
    working directory was writable, and with agy 1.6.2 `/tmp` too, while `.git` and the home were
    read-only and other directories were not there. Probed on macOS in your own home, the working directory, `/tmp`
    and your temporary directory were writable, while `.git`, a directory beside the working
    directory, the home, `~/.cache` and `~/Library/Caches` were not. agy's own file tools may write the working directory, and not its `.git`.
    A command that needs the network, such as a test that talks to a device on yours, can fail, or
    end the turn when agy asks to run it outside the sandbox. agentmux has no `network_access` for
    agy, so ask from the start for whichever your machine file allows, `danger_full_access` or a
    Codex delegate with `network_access`. Before
    each such turn agentmux asks agy whether its sandbox starts
    (`agy --sandbox --print=/help`, which calls no model), and refuses the launch with agy's own
    reason where it does not, since every command would be refused: where AppArmor restricts
    unprivileged user namespaces, as Ubuntu does by default, it needs a profile granting agy's
    binary `userns`. Building with `cargo` needs `ignore_user_config: false`. A hard link already in the working directory still writes through to its
    target, and the project's own tooling still runs.
  - `danger_full_access` runs every command outside any sandbox, even one your settings switch
    on, so a command may write anywhere you can, agentmux's state directory included, and so may
    agy's own file tools, except in the working directory's `.git`.
    Over ACP, which full access runs on, your `deny` rules and agentmux's own do not hold, and agy's
    own file tools may write `.git` too.

  A delegate carries over the `deny` and `ask` rules of its profile's
  `~/.gemini/antigravity-cli/settings.json`.
  Agentmux supplies the effective rules through a private settings file for ACP and through
  `--settings` for headless turns.
  A settings file that cannot be parsed refuses the launch.
  See [ADR 0053](adr/0053-agy-ask-rules-carried-as-deny-rules.md) for how sandbox modes apply
  your `ask` rules.
- **One login, so at most one account.** `[accounts.agy.<alias>]` can name a dedicated home with
  `config_dir`, or label the machine's login as the default account. `quota` reports one login.
- **Steer a running turn.** `agy acp` is the default with Antigravity 1.5.15 or later.
  Set `launch = "headless"` under `[agy.defaults]` in `agentmux.toml` to use stream-json.
  A `workspace_write` turn always runs headless and cannot be steered: over ACP, agy 1.5.23
  leaves its commands unable to write the working directory and lets its own file tools write
  `.git`.
  A follow-up can use either interface with the same conversation.
  [ADR 0059](adr/0059-agy-turns-use-acp.md), [ADR 0062](adr/0062-agy-acp-answers-by-sandbox-mode.md)

Agentmux automatically resumes an Antigravity turn after an exhausted usage window when AGY
reports its reopening time.
ACP reports usage per turn and headless reports it per conversation.

### pi, the pi coding agent

`--delegate pi` runs [pi](https://pi.dev) 1.6.0 against whichever providers its own configuration
names: `--model` is `provider/id`, exactly as one of the models `pi --list-models` lists, such as
`ollama/qwen3.6:27b-64k` for a local Ollama model. Why it runs the way it does is in
[ADR 0037](adr/0037-pi-driven-over-rpc-with-the-users-configuration.md):

- **Live configuration is the default.** A named `[accounts.pi.<alias>] config_dir` chooses a
  dedicated agent directory. An isolated pi starts with a store-owned profile and skips
  trust-gated project resources and context files. It can reach only models available to that
  profile. Every launch uses `--offline`.
- **It loads extensions from the selected profile**, so a guard you run as one sees the
  delegate's tool calls, unless
  `enable_extensions` is `false`, from the caller or `[pi.defaults]`, or `[pi.limits]
  allow_extensions = false` rules them out; without them, every launch passes `--no-extensions`.
  With them, `--no-mcp` keeps pi's MCP servers out. An extension runs as your own code and can do
  anything you can, whatever tools the delegate is offered. A dialog it opens is declined, since it
  can be a guard's, and noted in the transcript, unless the extension
  [marks it as a question](#questions-from-a-pi-extension); a message it adds to the conversation is
  shown as injected text, never as a steer. One that opens a dialog while pi starts, or starts a
  model run of its own before the question, fails the turn, saying so.
- **Its tools only read.** They are `read`, `grep`, `find` and `ls`, which an extension cannot add
  to, though it can change what one of them does: pi itself runs no command and writes no file,
  and takes none of the `sandbox`, `network_access`, `permission_mode` or tool-list options.
- **pi reports no usage window.** `quota` reports pi as unavailable.
- **A turn can be steered** until it settles; agentmux drives every pi turn over `pi --mode rpc`,
  as it drives a Codex turn over its app-server.
- **Its session is kept with the consultation**, in `pi/session.jsonl` of its directory, which a
  follow-up resumes; `continue_fresh` starts another.

After pi's provider retries give up on an overload, agentmux can [resume the turn](#overloaded-models).
A turn's spend is every usage pi reported during it, with cache reads and writes counted beside the input;
pi's price is an estimate from its model catalog and is not kept.

### opencode

`--delegate opencode` runs [opencode](https://opencode.ai) 2.4.1 or a later 2.x as a server of its
own, `opencode serve --stdio`, on loopback: `--model` is `provider/id`, as opencode lists it, such
as `ollama/qwen3.6:27b-64k` for a local Ollama model, which it finds without configuration. Why it
runs the way it does, and what it still loads, is in
[ADR 0038](adr/0038-opencode-driven-over-serve-in-a-home-of-its-own.md):

- **It never loads your logins.** opencode keeps them in the same database as its sessions, so
  every consultation keeps its database, state and cache in a home of its own, `opencode/` of its
  directory, with opencode's project configuration and Claude Code files off. A provider it
  reaches needs no login: a local Ollama, LM Studio or vLLM, one configured system-wide in
  `/etc/opencode`, or one your machine file defines, below.
- **It loads a configuration only when asked**, with `ignore_user_config: false` or
  `[opencode.defaults] ignore_user_config = false`, within `[opencode.limits] allow_user_config`.
  It then reads the `config_dir` of its account, an `[accounts.opencode.<alias>]` table that may
  set only that, a `description` and `inherit_settings`, or else your own `~/.config/opencode`, or
  `$XDG_CONFIG_HOME/opencode` when the machine forwards that variable. A directory of its own,
  holding only the guard plugins you want, keeps the rest of your configuration out:

  ```toml
  [accounts.opencode.guarded]
  config_dir = "~/.config/opencode-agentmux"   # absolute or `~/`; naming the account loads it

  [defaults.opencode]
  account = "guarded"   # or `account: "guarded"` on one consultation
  ```

  opencode reads all of that directory: its providers and their keys, agents, `AGENTS.md`, MCP
  servers, remote instructions and plugins, so a guard you run as a plugin sees the delegate's
  tool calls; it has no switch that loads a configuration without its plugins. A consultation that
  loads a configuration can therefore reach any provider it defines, a paid one on OpenRouter
  included, and agentmux makes no billing promise for it: every launch names its model, and a
  model you do not want reached goes in `[blocked.opencode]`. The session's read-only rules win
  over the configuration's, its narrower read denials included, a plugin runs as your own code,
  and one that fails to install leaves the turn running without it.
- **It only reads.** Its session allows only `read`, `grep` and `glob`, and takes none of the
  `sandbox`, `network_access`, `permission_mode` or tool-list options.
- **There are no opencode accounts**, and `quota` reports opencode as unavailable.
- **A turn can be steered** until it ends; `cancel` interrupts it.
- **Its session is kept with the consultation**, which a follow-up continues; `continue_fresh`
  starts another.

Any other OpenAI-compatible endpoint is a provider in the machine file, and opencode is handed only
the one a consultation's model names, as
[ADR 0039](adr/0039-opencode-providers-from-the-machine-file.md) records:

```toml
# Keyless on loopback: bills nothing.
[opencode.providers.local-llm]
base_url = "http://127.0.0.1:28282/v1"
models."qwen-3.8-64K" = { context = 65536 }

# Remote, or keyed: runs on API pricing, with the key read from this machine's environment.
[opencode.providers.kimi]
base_url = "https://api.moonshot.ai/v1"
api_key_env = "MOONSHOT_API_KEY"
billing = "api"
models.kimi-k3 = { context = 262144, output = 32768, efforts = ["low", "high"] }
```

`--model local-llm/qwen-3.8-64K` then reaches the first. A model's `efforts` are what the
endpoint's `reasoning_effort` accepts, which `--effort` may then name; opencode offers `low`,
`medium` and `high` when none are listed. `http://` is accepted only on
`127.0.0.1` or `[::1]`, a remote or keyed provider must say `billing = "api"` and refuses a
consultation that asks for `subscription`, and a follow-up is refused once its provider's
`base_url` or `api_key_env` changes.

After opencode's provider retries give up on an overload, agentmux can
[resume the turn](#overloaded-models) with the same configuration directory.
A turn's spend is every step's and compaction's usage, with cache reads and writes counted beside
the input; opencode's price is an estimate from its model catalog and is not kept.

### Agents that speak ACP

Any other agent that speaks the [Agent Client Protocol](https://agentclientprotocol.com) over stdio
is a delegate once the machine file defines it:

```toml
[acp_agents.goose]
command = "goose" # a name to find on PATH, or an absolute path
args = ["acp"]
```

```bash
agentmux start --delegate acp --model goose 'What does the retry loop in src/net.rs miss?'
agentmux start --delegate acp --model goose/gpt-6-astra --effort high 'And the timeout?'
agentmux models --delegate acp   # each agent's models and efforts, and which takes no follow-up
```

- **agentmux does not confine it.** It runs as you, with its own configuration, tools and MCP
  servers. When it asks before a tool call, agentmux allows it to read and search and refuses the
  rest, but an agent that does not ask writes what it likes. Give it the arguments of its own
  read-only mode where it has one.
- **It uses its own login.** Log in to it once yourself: there are no `acp` accounts, and no API key
  from the environment reaches it.
- **It takes a question and gives an answer.** It cannot be steered, asked with images, forked, or
  given an MCP server, and it is refused `ignore_user_config`. A follow-up works when the agent can
  go on with a session.
- **Follow-ups keep the agent.** Once its definition has changed or gone, a follow-up is refused.
  `continue-fresh` goes on with a changed definition.

Why it works this way is in [ADR 0075](adr/0075-acp-agents-from-the-machine-file.md).

### What the delegate does and does not see

The child environment is built as an **allowlist from empty**, never by filtering a denylist. It
gets `PATH`, `HOME`, locale, proxy and CA settings, and the credential variables its own vendor
reads, less the API keys [Billing safety](#billing-safety) removes — and nothing else. None of the
launching agent's session identity reaches it
([ADR 0022](adr/0022-delegate-env-from-allowlist.md)).

What it loads besides depends on [the selected configuration mode](#loading-the-users-configuration-or-not).
An isolated Claude
delegate runs with `--setting-sources ""`, so no user, project or local settings load and no hook
can reopen its finished turn, and with `--strict-mcp-config` and an empty MCP config so it cannot
re-enter `agentmux`. An isolated Codex delegate runs with `--ignore-user-config`, which is what
actually detaches the machine's configured MCP servers — `-c mcp_servers={}` looks like it should
and does not. Measured against codex-cli 0.153.4, a delegate launched with that override still
called a configured server's tool, so a machine with `agentmux` in its own Codex config could have
had a delegate call `agentmux` and recurse. It also runs with `features.hooks=false`. It still
loads the exec-policy rules in `$CODEX_HOME/rules`, as described under Permissions. An isolated
agy delegate runs in a home of its own, but still runs the project's own hooks, MCP servers and
plugins, as described under [agy, Google's Antigravity CLI](#agy-googles-antigravity-cli).

Either way, a Claude delegate runs in plan mode and is offered no editing tools, and a Codex
delegate runs read-only, unless the consultation's permissions say otherwise.

One thing reaches a Claude delegate even when isolated: `--setting-sources ""` does **not**
suppress `CLAUDE.md` discovery, so a project's own instruction file is part of the delegate's
prompt. `agentmux` says so in the result rather than hiding it.

### Asking about an image

`agentmux start --delegate codex --attach shot.png "What is wrong with this page?"` asks the question
with the image itself, and `ask` and `follow-up` take `--attach` too. Repeat it for more images: PNG
or JPEG, up to 10 MiB together. The MCP tools take absolute paths as `attachments`. agentmux keeps a
copy with the turn, so the file can change or go afterwards, and the delegate need not be allowed to
read it. The question names each image, so the transcript shows what was attached.

A delegate known not to see images is not asked at all: `agy` with `workspace_write`, `acp`, and a
model that pi, opencode, or Codex over its app-server lists as taking none. Over `codex exec`, or for
a model Codex does not list, agentmux cannot tell, and Codex may hand the model a line of text in an
image's place. Steers and queued follow-ups are text only. Put a log or other text in the question,
or name a file the delegate can read. Why is in
[ADR 0068](adr/0068-a-question-carries-its-images-to-every-launch.md).

### Steering a running turn

`steer` adds an instruction to the turn that is running now. The delegate reads it before its next
model call, and the transcript shows it where it arrived, under `### user (steer)`. It is for the
correction you notice ten minutes into a review; a new question, once the turn has ended, is a
`follow_up`.

```bash
agentmux steer <run-id> 'Leave the tests alone; the bug is in src/run.rs.'
```

`status` says `steerable: yes` while a turn can take one: a **Claude turn until it has reported
its result**, an **Antigravity ACP turn**, which a `workspace_write` one is not, a **pi turn until it settles**, an **opencode turn
until it ends**, and a **Codex turn whose delegate loads its account's configuration**, which is the default, because only `codex app-server` accepts input for a running
Codex turn and only such a delegate can run over it:

- `codex exec`, which reads its prompt once, is what an isolated Codex delegate needs: the
  app-server has no equivalent of `--ignore-user-config` (codex-cli 0.159.3), and a private
  `CODEX_HOME` holding only the login cannot stand in for it — a keyring login is filed under the
  directory's path, a copied login's token refresh would log your own codex out, and sessions
  would land where your codex cannot find them. So isolation is never traded for steering
  silently: a consultation with `ignore_user_config: true` runs over `codex exec` and cannot be
  steered. The codex release whose app-server takes the flag lifts this.
- A Claude turn reads its input as stream-json lines while it runs, and takes a steer once the
  tool it is running has finished, before its next model call. Once it has reported its result it
  takes no more; a message sent before then and taken after it is answered as a further turn of
  its own, and that answer is the turn's. On Windows a `claude` behind
  the `.cmd` shim npm writes runs as the `claude.exe` that shim starts; behind any other shim, an
  edited one included, it runs as `claude --print`, which reads its question once and cannot be
  steered.

If Antigravity finishes its native prompt while a steer is in flight, it can take the message as
its next prompt. Agentmux keeps that reply in the current consultation turn.

Use `steer --turn` (MCP `steer` with `turn`) to target a specific turn. The strict form is
available for driven Codex, Pi, and OpenCode and is advertised in `status`.

`steerable: yes` appears once the turn is running; for the first seconds, while the delegate opens
its thread, a steer is refused with a request to send it again shortly.

Everything else is refused with the reason, and a refused message is never in the transcript: a
consultation that is not running or is being cancelled, a delegate launched another way, a message
the server rejected, and one the turn ended before picking up (it is withdrawn unsent). A message
that was sent but never confirmed — the turn or the server ended first, or no confirmation came
within 30 seconds — is reported as unconfirmed rather than refused, because the delegate may have
taken it, and one Claude or Codex has not taken within those 30 seconds may still arrive; read the
transcript before sending it again. A Codex steer is confirmed when it joins the conversation, not
when codex queues it.

**How a Claude turn takes a steer.** The turn's supervisor starts `claude` with the arguments
`--print` would have, plus `--input-format stream-json --replay-user-messages`, and holds its input:
it writes the question, then each steer as a line of its own, and closes the input once Claude has
reported its result. Claude writes its stream to the turn's capture itself, and echoes each line it
takes; a steer is delivered once its echo is there, which is also where the transcript shows it.
[ADR 0034](adr/0034-claude-input-held-by-its-supervisor.md) explains why it is built this way.

**How a driven Codex turn runs.** `agentmux` itself, run as a detached child exactly where
`codex exec` would be, starts `codex app-server`, runs the one turn with `approvalPolicy: never`,
writes what the server reports in the event format `codex exec --json` writes, and exits. So
`status`, `tail`, `result` and the files on disk read the same in either mode, and the turn survives
a restart of the `agentmux` that started it. An approval request the server sends anyway is
declined and noted in the transcript. A `follow_up` starts a new turn that resumes the same thread,
and `cancel` asks the server to interrupt the turn before it signals anything. When a turn ends, the
commands it left running are stopped too, within a time budget and on a best-effort basis; on
macOS, a command started by a crashed server's command after the driver's last once-a-second check
is out of reach.
[ADR 0018](adr/0018-codex-app-server-driver.md) explains why it is built this way, and
`crates/agentmux/src/driver/mod.rs` how the process tree is found on each platform.

**How a pi turn takes a steer.** A steer is confirmed when pi takes it, between its model calls,
which on a slow model can take longer than `steer` waits; an unconfirmed steer may still be taken,
so read the transcript before sending it again. A steer that arrives after the turn has settled is
refused. `cancel` aborts the run over RPC.
[ADR 0037](adr/0037-pi-driven-over-rpc-with-the-users-configuration.md) explains why.
An opencode steer is confirmed the same way, when opencode takes it at its next step; one it has not
taken when the turn ends is refused.

`--codex-launch exec`, or `AGENTMUX_CODEX_LAUNCH=exec` for an MCP server, launches every Codex turn
with `codex exec` instead, for a CLI whose app-server cannot run them; no Codex turn is steerable
then.
`codex_exec: true` on `start` or `ask` does the same for one consultation, and its follow-ups keep
it. When a driven turn fails, or codex sends something agentmux cannot read, the status says so and
points at these switches: that is what a codex whose app-server protocol has moved looks like.
A running turn keeps the mode it started in.

### Queuing a follow-up

```bash
agentmux queue-follow-up <run-id> 'Next, review the session expiry tests.'
agentmux status <run-id>
agentmux withdraw-follow-up <run-id> <follow-up-id>
```

Queued questions start separate turns, in order, after successful settlement. They survive
disconnects and wait behind any scheduled automatic recovery.
After a failure or cancellation, use `resume-follow-up-queue` when the consultation can continue.
MCP exposes the same operations with underscores.

### Waiting for a consultation

A turn **settles** once its delegate has gone, or once a cancellation has frozen it even if the
delegate could not be made to stop: its transcript through that turn is published and will never
change, and `turns/<n>/settled.json` beside it says so, with the turn's outcome and where its
section of `transcript.md` ends. Turn directories are numbered from 1, as `wait --turn` and the
transcript's headings number turns: turn 2 is `turns/0002`. Every turn runs under a supervisor —
the hidden `agentmux supervise`, which starts the delegate itself and settles the turn the moment it
leaves — so the settlement is on disk within moments whether or not anything is asking, and a file
watch on `settled.json` sees it.

Two waits return then, or as soon as the delegate asks you something (below), and have no deadline
of their own:

- the `wait` tool, which sends a progress notification every 30 seconds to a caller that asked for
  progress, and
- `agentmux wait <run-id>... [--turn N] [--any | --all] [--until-settled] [--timeout D] [--json]`,
  which prints the turn and exits 0 completed, 10 failed, 11 cancelled, 12 when a delegate that still
  runs asked a question, 13 when the turn completed but left work running, 124 when `--timeout`
  passed first, 1 when agentmux itself failed and 2 for an id or a turn there is not.

A child agent that a Codex or Claude delegate starts appears in the transcript as notes: the task it
was given, how it ended and what it reported. A long task or report is cut there and whole in the
turn's `events.jsonl`; what the child said on the way is not kept. The turn's token counts leave the
child out, while the cost Claude reports includes it. Codex may start one whatever the
consultation's permissions are, Claude only when `--tools` names `Agent`. Why it works this way is
in [ADR 0074](adr/0074-a-child-agent-shows-by-its-task-and-its-report.md).

Delegate questions appear in the transcript under `### assistant (question)`. Use `status` for
the turn number, prompt and choices. A wait returns on a question while the turn still runs, and
prints it with how to reply and the command that goes on waiting. Once you have replied, or
declined, a wait does not return on that question again. To leave one unanswered, wait again with
the printed command, which counts the questions you have seen in `--delegate-questions-seen`. A wait
on several consultations returns on the first that asks. `--until-settled` (`until_settled: true` in
MCP) waits for settlement alone.

```bash
agentmux wait <run-id>                                 # exits 12: the delegate asks where to deploy
agentmux steer <run-id> --reply-to '1:<request-id>' --answers '["Staging"]'
agentmux wait <run-id>                                 # exits 0: the turn has settled
```

- **Claude, opencode, Antigravity over ACP and a pi extension** can wait for an addressed reply. Use the `reply_to` value from
  `status` or `wait` and give one answer per prompt in order. A multiple-choice prompt that
  accepts several selections takes an array of strings. In MCP, send
  `steer {"run_id":"…","reply_to":"…","answers":["…"]}`.
  Use `--decline` or omit the MCP `answers` to decline. Agentmux declines an unanswered request
  after two minutes. OpenCode enables the question tool on newly created sessions.
- **Codex over its app-server** can carry on after asking. Reply with an ordinary `steer` while
  it runs or a `follow-up` after settlement.
- **Pi** declines the dialogs of its extensions and reports them, except those marked as below. One it
  declined ends no wait.
- **Headless Antigravity**, which every `workspace_write` turn is, reports questions when the turn
  settles. Use a `follow-up` to reply.

#### Questions from a pi extension

pi tells agentmux nothing of what a dialog is for, so one that asks about the work looks like a guard
that asks for permission, and is declined. An extension of yours marks the first kind by beginning
the title of a `select`, `input` or `editor` with `[agentmux:question] `:

```ts
const mark = process.env.AGENTMUX_DELEGATE ? "[agentmux:question] " : "";
const database = await ctx.ui.select(`${mark}Which database?`, ["Postgres", "SQLite"]);
```

The caller sees the title without the mark, and answers as above; the answer to a `select` has to be
one of its options. An extension gets no answer when the caller declines, when nobody has answered
after two minutes or the dialog's own `timeout`, and when the turn is cancelled. A `confirm` is
always declined, and so is a dialog opened between pi's start and the turn's model run. pi does not
say when an extension dismisses its own dialog, so an answer to one of those is sent and never read.
Why it works this way is in [ADR
0072](adr/0072-a-pi-dialog-marked-as-a-question-waits-for-the-caller.md).

A wait is pinned to one turn — the newest when it starts, or `--turn N`, counted from 1 — and a
follow-up started meanwhile is not returned in its place. `ask`, `result` with `wait_seconds`, and
`follow_up` stay bounded: one that comes back still running has observed the consultation, not seen
it finish. `agentmux ask` and `agentmux follow-up` exit as `wait` does for the turn they start: 0
completed, 10 failed, 11 cancelled, and 124 when `--wait` elapsed first. They classify the outcome
the delegate's stream reported, and can return before the turn has settled, so they never exit 13:
only `wait` knows what a settled turn left running.

- **Claude Code**: `start` through the MCP server, then call `wait`, or run
  `agentmux wait <run-id> --turn <n>` with `run_in_background`; the background task ends when the
  turn has settled or the delegate asks something, and its exit status says which.
- **Codex**: `start` through the MCP server, then run `agentmux wait <run-id> --turn <n>` as a
  shell command and wait for it to finish. Codex ends a tool call after its `tool_timeout_sec`
  however much progress the call reports, so the `wait` tool suits only consultations shorter than
  that.

The command reads the same store as the server: give it the server's `AGENTMUX_STATE_DIR`, if the
server has one.

### Stopping, and what survives a restart

`cancel` marks the turn as cancelling, asks the delegate to stop, waits a few seconds, makes it
stop if it did not, waits a few seconds more, and then records the cancellation. A turn run over
`codex app-server` is first interrupted through the protocol and given up to about twenty seconds to
close and clear up after itself. The record freezes the transcript at what the child had written by
then: whatever the child wrote before is kept, and nothing it writes afterwards is read. What is
kept includes a reply the child was still writing, except from a Codex turn run with `codex exec`,
which reports a reply only whole. A delegate that had already finished its turn when the signal
landed is reported as having finished, but for a Claude turn, which ends when Claude exits and may
still be answering a steer after its result. A delegate that has already exited keeps its exit's
outcome; `cancel` still stops a pending automatic resume. A `status` or `tail` that happens to see
the child go first records the same cancellation.
The record does not prove the child left: one that somehow survives both signals is stopped again by
the next `cancel`, and `prune` refuses a running consultation — or a finished or cancelled one whose
process is still there — because deleting its record would leave the child running, billing, and
unreachable. On a consultation whose last turn failed because the model was overloaded or the usage
window ran out, `cancel` stops the automatic resume agentmux scheduled, before it starts.

A delegate that exits without a closing event is recorded once, with its exit status and the tail
of its stderr, and the transcript is rendered from that record from then on — never from files a
tool subprocess the delegate started may still be writing to.

A delegate outlives the `agentmux` that started it. Its supervisor holds the child's handle and
records how it exited; any other process trusts the pid on disk only together with the process
start time recorded beside it, so a recycled pid is never mistaken for a delegate. A supervisor
that dies leaves its delegate running in a process group of its own, and the next `status`, `wait`
or other read settles the turn once the delegate has gone. One that dies in the instant between
starting the delegate and recording it leaves a turn nothing can tell is running: it is neither
settled nor removed, and a wait on it says so. On Windows a restarted `agentmux`
can stop a delegate but its signal reaches only the delegate process: a turn run over
`codex app-server` holds its descendants in a job that ends with the driver, while a directly
launched CLI's tool subprocesses are not contained.

### Versioning

agentmux stays at `0.x`. A patch release (`0.1.0` → `0.1.1`) needs no change on your side; a minor
release (`0.1.1` → `0.2.0`) may need one, and [`CHANGELOG.md`](CHANGELOG.md) marks each such change
**Breaking**. A patch keeps working:

- the `agentmux` command line: its subcommands, flags, exit codes and `--json` output;
- the MCP server's tools: their names, parameters and results;
- the machine and project config files, and the `AGENTMUX_CONFIG`, `AGENTMUX_STATE_DIR` and
  `AGENTMUX_LOG` variables;
- the consultations on disk: a release reads every run an earlier release of the same minor version
  wrote, and an MCP server still running the previous patch can go on reading them.

### License

MIT — see [LICENSE](LICENSE).
