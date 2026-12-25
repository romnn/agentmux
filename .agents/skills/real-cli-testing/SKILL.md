---
name: real-cli-testing
description:
    Run agentmux's live tests against the real claude, codex, agy, pi and opencode CLIs, re-record or add stream
    fixtures under crates/agentmux/fixtures, scrub the recording machine's identity from a capture,
    or decide which test harness a change needs (live, codex-app-server-mock, ScriptedLauncher). Use
    after upgrading either CLI, when a CLI's output format may have changed, when a fixture test
    fails, or when adding a fixture or an app-server driver test.
---

# Testing against the real CLIs

agentmux parses vendor JSON it does not control. Live tests run against the real CLIs and spend
money; tests of the app-server driver run against `codex-app-server-mock`; everything else runs
against recorded fixtures.

## Choosing a harness

| What needs verification                | Harness                                      |
| -------------------------------------- | -------------------------------------------- |
| Stream folding and rendering           | Recorded fixtures                            |
| Run-store behavior                     | `agentmux::testing::ScriptedLauncher`        |
| Driver protocol ordering and deadlines | A scripted `Peer`; `tests/pi.rs`, `tests/opencode.rs` |
| Driver process launch and teardown     | The CLI against the mock `codex` binary      |
| A Claude turn's input and supervisor   | The CLI against a fake `claude` shell script |
| How agentmux drives a real CLI         | The real CLI against a scripted model        |
| Compatibility with the installed CLIs  | Live tests                                   |

## The real CLI against a scripted model

`crates/agentmux-cli/tests/agy_model.rs` runs the real agy, driven by the `agentmux` built with
the test, against a Gemini endpoint the test serves on loopback. It exercises agy's own transport,
permission requests, tools and sandbox for free and deterministically, which is where agentmux's
agy bugs have been: a full-access turn over ACP, and what each sandbox mode lets a command write
over each launch, measured on the host. CI's `agy` job installs a pinned agy release from Google's
archive on Linux and macOS, checks its checksum, allows the user namespaces agy's Linux sandbox
needs, and runs them; locally they use `AGENTMUX_TEST_AGY` or the `agy` on `PATH`. The sandbox,
steer and queue tests need a working terminal sandbox: on Ubuntu, without
`kernel.apparmor_restrict_unprivileged_userns=0`, agy cannot start it, so agentmux refuses a
read-only turn's commands and those tests fail:

```bash
cargo nextest run -p agentmux-cli --test agy_model --run-ignored only --no-tests fail
```

agy reaches the endpoint through a wrapper script named `agy`, first on the store's `PATH`, that
sets a dummy `GEMINI_API_KEY` and `GOOGLE_GEMINI_BASE_URL` and runs the real agy, since agentmux
removes both from a delegate's environment; the test's home holds agy settings with
`modelProvider: "gemini"`. Each test scripts exactly the requests it expects on the turn's model
route, answers anything else with an error, and asserts what it saw, so a CLI that never reached
the endpoint or a launch that fell back to another transport fails. agy also titles each
conversation with another model, which the endpoint answers with plain text.

`crates/agentmux-cli/tests/claude_model.rs` does the same for Claude Code against a scripted
Anthropic endpoint, which it reaches through an `[accounts.claude.mock]` with a `base_url`, an
`api_key_env` and `billing = "api"` in the test's machine file, so agentmux's own API-key path is
exercised; its `claude` wrapper only turns off Claude's updater and other traffic. CI's `claude`
job installs a pinned Claude Code from npm. Claude reads a tool call's input from
`input_json_delta` events, not from the block that starts it, and appends messages after a tool
result, so the script finds the result among all the messages.

`crates/agentmux-cli/tests/opencode_model.rs` runs opencode against a scripted chat-completions
endpoint, a keyless loopback `[opencode.providers.scripted]` of the test's machine file, and has it
`read` a file of the checkout; opencode 2.x names that tool's argument `path`. The endpoint refuses
a turn that offers a tool which runs a command or writes a file. CI's `opencode` job downloads a
pinned release binary and checks its digest.

The same file runs `opencode acp` as an ACP agent of the test's machine file, through the same
commands: opencode finds the scripted provider in the configuration the test writes into its home.
What a real agent does not show, such as one that keeps no session or wants a login, is in
`crates/agentmux-cli/tests/acp.rs`, against a shell script, which needs nothing installed.

`crates/agentmux-cli/tests/pi_model.rs` has pi read the same file through the same endpoint, from
an `[accounts.pi.mock] config_dir` whose `models.json` names it as an `openai-completions`
provider; the delegate inherits settings, since only then does it load the account's directory.
CI's `pi` job installs a pinned `@earendil-works/pi-coding-agent` from npm.

`crates/agentmux-cli/tests/codex_model.rs` runs the pinned codex against a scripted Responses
endpoint through an `[accounts.codex.mock]`, over the app-server and with `codex exec`; CI's
`codex` job installs the release `codex-app-server-codegen pin` names. It asks for a model Codex's
catalogue does not know, which gets Codex's whole tool set: some catalogued models are offered no
tools.

The tests share the endpoint in `tests/scripted/`, and opencode and pi share its chat-completions
script in `tests/scripted/chat.rs`.

Each of those files also runs one consultation through the commands of its life on every launch it
has: `start`, `wait`, `follow-up`, `status`, `tail`, `result`, `list`, `ask` and `prune`, run
through the real `agentmux` binary (`tests/scripted/lifecycle.rs`). `tests/scripted/cli.rs` runs
the binary with a machine file, state directory and home of the test's own, gives every command a
deadline, and cancels the consultations it started when the test ends. The model holds the
text-only conversation of `tests/scripted/conversation.rs`: its first answer carries a nonce only
the model says, so a follow-up's request that holds it shows the CLI resumed its own session. Each
wire reads a request's user and assistant messages itself; agy adds notices as user messages after
the question, so the script answers the latest user message that asks one.

Each file also steers a turn and cancels another on every launch (`lifecycle::steer_and_cancel`).
To be steered, the model works a harmless tool call at a time, 200 ms apart, until a request holds
the steer, and then answers; so the test needs no vendor's delivery handshake, only `status` saying
the turn takes a steer once the model is at work. `codex exec` and headless agy must refuse the
steer while a turn is held at its first model call. A held turn is cancelled: `wait` must exit 11,
and every process the turn's records name, by pid and start time, must be gone.

`lifecycle::continue_fresh` continues a finished consultation with `continue-fresh`: the model reads
the transcript copy its brief names with the CLI's own read tool (`Read`, `cat`, `read_file`,
`read`), and answers only once a tool result holds the old first answer. `lifecycle::queue_follow_ups`
queues a follow-up and queues and withdraws another while a turn is held, then checks the first
runs next and the withdrawn one never reaches the model; and it fails a turn after a tool call,
which leaves a session to continue, checks the queue holds, and that `resume-follow-up-queue`
dispatches exactly one turn. Only the first failing request is held: Claude retries the refusal.
The endpoint refuses in the shape every vendor's client reads as an invalid request.

`lifecycle::run_through_the_commands` also checks `accounts` and `quota`. `lifecycle::over_mcp`
drives `agentmux mcp` over its stdio as an MCP host does (`tests/scripted/mcp.rs`): it lists the
tools and carries a consultation through `start`, `wait`, `follow_up` and `result`, with each
harness's delegate flags as the `start` parameters. `lifecycle::chat` types into `agentmux chat`
running in a private tmux server (`tests/scripted/terminal.rs`) and reads its screen; it needs the
`chat` feature, so CI runs these tests with `--features chat` and installs tmux. `chat` takes no
permission flags, so a launch is picked by configuration: agy's machine file, and codex's global
`--codex-launch exec`.

`.github/workflows/latest-clis.yaml` runs the same tests every week, and on demand, against each
CLI's newest release, so a release that breaks agentmux shows before users upgrade to it.
`.github/scripts/install-latest-cli.sh` resolves each one: npm's latest for claude, codex and pi,
opencode's newest GitHub release, and for agy the archive Homebrew's `antigravity-cli` cask names,
since Google publishes no index of releases. A leg whose tests fail opens an issue, and a later
run where they pass closes it; only the default branch's runs report. To test a release locally,
install it and point the tests at it with that vendor's `AGENTMUX_TEST_*` variable.

## Live tests

Run live tests where the delegates can write their session stores, normally from an unsandboxed
terminal; see ADR [0016](../../../adr/0016-unsaved-session-store.md). Both CLIs must be logged
in, and the tests spend money; they are `#[ignore]`d, and CI passes without them. Use the operator's
chosen accounts: the library suite uses the configured default accounts, and
`AGENTMUX_LIVE_CODEX_ACCOUNT` and `AGENTMUX_LIVE_CLAUDE_ACCOUNT` select an account only for the CLI
steering tests.

`crates/agentmux/tests/live.rs` drives real `claude`, `codex` and `agy` processes; one agy test
runs a consultation in the user's own home and one in the home agentmux keeps. Run it after
upgrading a CLI:

```bash
cargo nextest run -p agentmux --run-ignored all -E 'test(live)'
```

The library helper retains its store after startup, waiting, and status retrieval succeed,
including when later assertions fail. Earlier errors may remove it.

A steered turn of each vendor has a live test of its own in the crate that builds the executable,
`crates/agentmux-cli/tests/live.rs`, which runs the `agentmux` built with the test as the Codex
pi and opencode turns' driver and as the Claude turn's supervisor, which holds Claude's input.
Its agy test runs a command under each `sandbox` mode, over ACP and headless, and checks canary
files on the host. On a Mac it is the only check of agy's Seatbelt sandbox.
A test that runs a delegate through a driver belongs there: the library's store has none, so an
agy turn it starts runs headless whatever the launch.
The pi and opencode tests run a local Ollama model, `ollama/qwen3.6:27b-64k`. pi's configuration
must name it: point `PI_CODING_AGENT_DIR` at a directory whose `models.json` does, never at a copy
of a real `auth.json`. opencode finds it on the local Ollama by itself.

```bash
AGENTMUX_LIVE_CODEX_ACCOUNT=<chosen-account> AGENTMUX_LIVE_CLAUDE_ACCOUNT=<chosen-account> \
  PI_CODING_AGENT_DIR=<agent-dir-naming-the-model> \
  cargo nextest run -p agentmux-cli --run-ignored all -E 'test(live)' --no-capture
```

Each variable names that vendor's account from the machine's `agentmux.toml`; without it the
file's default, or the CLI's own login, is used.
The keyed opencode test runs one API turn on an OpenAI-compatible provider, and is skipped unless
three variables name it: `AGENTMUX_LIVE_OPENCODE_URL` its `base_url`,
`AGENTMUX_LIVE_OPENCODE_MODEL` a model it serves, and `AGENTMUX_LIVE_OPENCODE_KEY_ENV` the variable
that holds its key. It runs once with a key the endpoint rejects and once with the real one, and
checks that neither key is in anything agentmux keeps. The CLI steering tests retain their directory
before launch and print the transcript's path.

When a capture reads differently than expected, trace it to what wrote it: each turn's
`invocation.json` records what the delegate's CLI printed for `--version` (`Launcher::version`,
asked before the launch with the child's environment) and the agentmux release that launched it.

## Mock app-server tests

- `crates/agentmux/tests/appserver.rs` scripts the server's side of each conversation with a `Peer`
  over real pipes — what it expects, what it answers, in order — with payloads built by the mock's
  `fixtures` from the generated types. It shortens the driver's `DriverTimeouts` to reach what a
  deadline ends. Each wait requests one line; a timed-out wait leaves that read pending. To simulate
  a server that stops reading, finish any pending read and keep the script blocked without another
  receive. Returning successfully starts the harness's drain loop.
- `crates/agentmux-cli/tests/claude_input.rs` runs the real `agentmux` as a Claude turn's
  supervisor against a fake `claude` shell script on the delegate's `PATH`, which reads its input
  and echoes it as Claude does.
- `crates/agentmux-cli/tests/steer.rs` runs the real `agentmux` as the driver against the mock's
  `codex` binary, which plays a `scenario` as a process. The test builds that binary with `escargot`
  (nothing else builds another package's binary for a test) and configures it through
  `app-server-mock.json` in the turn's codex home, because the driver's environment is an allowlist.

Both check messages against codex's own schema; see ADR
[0021](../../../adr/0021-mock-validates-against-codex-schema.md).

## Fixture tests

The recorded streams live under `crates/agentmux/fixtures/{claude,codex,agy,pi,opencode}/`, registered in
`agentmux::testing::fixtures`. They were captured from real runs with the exact flags
each vendor's module under `crates/agentmux/src/vendor/` builds.
`crates/agentmux/tests/capture.rs` checks them:
`no_committed_fixture_contains_an_unnamed_event_type` fails if a fixture contains an event type the
parser does not name, which is how a CLI's format change becomes loud instead of lossy, and
`every_fixture_renders_monotonically_over_its_prefixes` renders every fixture at every line cut.

When a live test fails, first determine whether the failure reflects changed vendor output.
Authentication failures, session-store failures and agentmux regressions do not justify changing
recorded expectations. If the vendor's output did change:

1. Record the relevant behavior. A real consultation is such a recording: a turn's `events.jsonl`
   (under `runs/<id>/turns/<NNNN>/` in the store a live test keeps) is the CLI's stdout verbatim,
   launched with the argv recorded in that turn's `invocation.json`. For Codex, record an `exec`
   turn; a turn driven over `codex app-server` holds the driver's translation, not codex's own
   output. A Claude turn whose supervisor held its input folds by the ids it was sent its input
   under: its `launch_id` in `supervisor.json`, and the UUID each request stem in `steer/` ends in.
   A pi or opencode turn is always the driver's capture, which is the CLI's events verbatim plus
   the driver's own records, so record it through `agentmux`.
2. Scrub the capture (below).
3. Add or replace the fixture, and register a new one in `agentmux::testing::fixtures`: its
   constants and `fixtures::all()`.
4. Update the parser as needed.
5. Run `cargo nextest run -p agentmux -E 'binary(capture)'` to check folding, rendering, event
   coverage, and the path guard.

## Scrubbing a capture before committing it

A real capture arrives carrying the recording machine's identity. Claude's `system`/`init` event
contains several recording-machine details:

- your home directory;
- the uid in a temp path;
- the absolute path of your checkout;
- the session UUID encoded into the memory-directory slug;
- the list of skills and slash commands you have installed.

Inspect the entire capture for machine identity, including tool arguments and output; Codex and agy
captures need inspection too.
An agy capture names the checkout in `init.cwd`, in tool parameters and in the assistant's text,
which arrives as `text_delta` chunks that can split a path across lines: scrub each step's joined
text, then split it again, so `result.response` still repeats it exactly.
A pi capture's `system` message lists the recording machine's skills and documentation paths in its
`sections`, which a fixture replaces with pi's stock `preamble`, `tools` and `rules`, and its
`thinking_delta` and `text_delta` chunks split paths the same way, to be scrubbed per message.
An opencode capture names the checkout in every event's `location` and in tool input and output.
None of it is read by either parser. Replace those fields with mocked values
before committing, following the committed fixtures: `/work/project` for the checkout, `/home/dev`
for the home directory, `-work-project` for the memory slug, `/tmp/socket` for a socket path, and an
empty or stock list of skills and slash commands.

`no_committed_fixture_carries_a_recording_machine_path` rejects several known path markers, and
every home directory other than `/home/dev`, when the capture tests run. It does not replace manual
scrubbing.
A chunk that splits a word can trip `task spellcheck`; add a pattern for that one chunk to
`.typos.toml`'s `extend-ignore-re`, as the one there for `resume.jsonl` does, rather than excluding
the fixture.
