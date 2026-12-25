# 38. An opencode turn is driven over `opencode serve --stdio`, read-only, in a home of its own

**Status:** accepted · **Date:** 2026-11-28

## Context

opencode is a fifth delegate (issue #50), probed at 2.4.1.
opencode 2.x is a server: `opencode serve --stdio --hostname 127.0.0.1 --port 0` prints
`{"url": …}` on stdout once it is bound, answers HTTP under `/api/*` with HTTP Basic credentials of
user `opencode` and the password in `OPENCODE_PASSWORD`, which it then deletes from its own
environment, and exits when its stdin closes.
What the probe and the live runs established:

- **Readiness.** `GET /api/info` answers 503 until the routes are up, and `GET /api/model` lists a
  provider's models only once its plugin has settled, about two seconds later.
- **Events.** `GET /api/event` streams every session's events as server-sent events, each one
  `data:` line, starting with `server.connected`; it is volatile, so an event the stream lost is
  lost.
  One terminal event ends each busy period: `session.execution.succeeded`, `failed` or
  `interrupted`.
- **Steering.** A prompt with `delivery: "steer"`, which is also what a prompt without one gets, is
  queued in the session's durable inbox under the message id the caller picks, and
  `session.inbox.delivered` with that id comes when opencode takes it at its next step boundary.
  With `resume: false` a steer that finds the session idle stays parked and starts nothing; a
  later prompt would deliver it.
- **Sessions.** The caller may choose a session's id; a session is kept in opencode's SQLite
  database, and a new server on the same database continues it.
- **Models.** `POST /api/session` takes an unknown model or variant, which fails only once a
  prompt runs.
- **Configuration.** opencode loads system-managed configuration (`/etc/opencode`, macOS managed
  preferences, `%ProgramData%\opencode`), remote configuration for every credential in its
  database, the global directory under `XDG_CONFIG_HOME`, `~/.agents` and `~/.claude`, the
  project's `opencode.json` and `.opencode/` up the tree, `OPENCODE_CONFIG` and
  `OPENCODE_CONFIG_CONTENT`.
- **Credentials.** opencode 2.x keeps the user's logins in the same database as its sessions, and a
  session a stdio server interrupts at shutdown keeps its claim, which the user's own
  `opencode serve --service` resumes.
  The free `opencode/*` models need no login at all, and a local Ollama, LM Studio or vLLM is
  found without configuration.
- **Tools.** Session permission rules are ordered, the last match wins, and a tool every rule
  denies is not offered to the model at all.
- **Startup.** The CLI sets up its home and its log file before it reads its arguments, so even
  `opencode --version` writes into whatever home it is given.
- **Shutdown.** opencode left within a quarter of a second of its stdin closing or a SIGTERM, idle
  or mid-turn, and started no process during a read-only turn.

## Decision

**An opencode turn is always driven by agentmux, as `agentmux opencode-serve <plan>`, in
opencode's place.**
`vendor::opencode::driver` shares the process with the other drivers through `crate::driver`; the
one change there is that `spawn_server` sets variables for the server alone, after the billing
scrub, so the password the driver generates is never written down.
A store without a driver refuses an opencode launch with `DelegateError::OpencodeUndriven`.
Its HTTP client is `ureq` without TLS, proxies or redirects, and every request is bounded by the
deadline of the step under way: the setup, opencode taking the question, or the cancellation's
grace.
Once the question is sent, three seconds bound it too, so that the driver goes on seeing events,
steers and a cancellation.
The store never asks opencode its version, which would run it in the user's own home; the driver's
release check below stands in for it.
Its supervisor plan carries no automatic resume, because opencode retries a failed provider call
itself; [#137](https://github.com/romnn/agentmux/issues/137) tracks resuming it once its own retries
give up, as [0054](0054-pi-turns-resume-after-an-overload.md) does for pi.

That this refusal is absolute is superseded by
[0052](0052-three-configuration-modes-and-model-cost-control.md): a delegate asked to reads the user's
configuration directory, while its home, database and the rest below stay its own.

**opencode always runs isolated, in a home of the consultation's own.**
`ignore_user_config: false` is refused with `DelegateError::OpencodeInherits`, under
[0036](0036-isolation-imposed-by-the-launch-agentmux-builds.md): sharing the user's database would
let a consultation bill any of the user's logins and be resumed by the user's own service.
There is no `[opencode]` table and no opencode account; an `[accounts.opencode.*]` table is
refused.
That statement about the table is superseded by
[0039](0039-opencode-providers-from-the-machine-file.md): `[opencode.providers.<id>]` defines the
providers a consultation may reach, and opencode is handed the one its model selects.
The launch removes every `OPENCODE_*` name, and the driver then sets, over every other layer:

- `HOME`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA` and `XDG_{CONFIG,DATA,STATE,CACHE}_HOME` below
  `opencode/` of the consultation's directory, which holds its configuration, database and cache
  for every turn and is pruned with it;
- `OPENCODE_DISABLE_PROJECT_CONFIG`, `OPENCODE_DISABLE_CLAUDE_CODE` and
  `OPENCODE_DISABLE_FREE_MODELS`;
- `OPENCODE_DISABLE_MODELS_FETCH`, so the catalog in use is the one bundled with the release, which
  the billing names below were read from;
- `OPENCODE_PASSWORD`.

What still loads: system-managed configuration, which can add providers, plugins or MCP servers;
opencode's internal plugins; the local Ollama, LM Studio and vLLM it finds; and `AGENTS.md` files
next to what the read tool opens.

**The driver checks what it is handed before it sends the question.**
The announced address must be a loopback HTTP origin, and `/api/info` must report 2.4.1 or a later
2.x release, and no prerelease or build of one: earlier 2.x releases read the catalog's
`GITHUB_TOKEN` as a Copilot login.
The event stream is open, at `server.connected`, before anything is created.
The model must be listed by `/api/model` as exactly `provider/id`, and an effort must be one of its
variants or `default`; either mistake fails naming what opencode offers.
A first turn creates the session under an id agentmux picks, with a title, so no model call names
it, and with read-only rules: deny everything, then allow `read`, `grep` and `glob`.
A follow-up gets the session its plan names, and fails when opencode has none.
All of it is done within the setup deadline, which a slow answer only uses up, and a cancellation
stops it at once, also while an answer is awaited; a question the setup left no time for is not
sent.

**The capture is the session's events, and the driver records what it decided from them.**
Every event of the turn's session is kept as opencode sent it, deltas included, so an answer the
turn ended in the middle of is still recovered; other sessions' events are dropped.
Only the driver knows which events are the question's, so it writes records of its own, and the
fold goes by them rather than by opencode's events:

- `{"type":"session","id":…}`, as soon as the session is verified and before the question, so a
  turn whose stream breaks later still names a session to continue;
- `agentmux.question.taken`, once opencode took the question, which opens the turn to steers;
- `agentmux.steer`, for a steer opencode took;
- `agentmux.turn.ended`, after the terminal event that ended the turn, whose outcome the fold
  reads from it.

A stream that ends before the terminal event, or loses its framing, fails the turn as an incomplete
capture; so does an event without a `type`, or a `session.*` event without a string
`data.sessionID`, which every one of them carries on this route, since either could have been the
turn's.
A plugin's `rpc.*` event names a session in whatever form its plugin chose, so it is kept only when
it names the turn's session as a string, and dropped otherwise.
A `permission.asked`, which with explicit rules only a plugin can raise, is rejected.

**Steers are queued with ids of the driver's, which a follow-up cleans up.**
Every message id the driver issues, the question's and each steer's, starts with `msg_agentmux_`.
The question is sent once the events already received are read, so a stream already lost stops
the turn first.
Only `session.inbox.delivered` naming the question's id shows that opencode took it: a request
that broke may still have delivered it, and a terminal event before it ends a run of the session
that was not the question's, which fails the turn.
Steering opens at that delivery; each steer is posted with `resume: false`, and is accepted at its
own `session.inbox.delivered`.
A steer still undelivered at the terminal event is rejected and stays parked; one still
undelivered when the turn stopped without a terminal event is unconfirmed.
Before its question, a follow-up deletes every parked inbox item with the driver's prefix, and
nothing a plugin queued, so no steer of an earlier turn reaches a later one.
A cancellation before the question sends nothing more; after it, the driver interrupts the
execution once opencode took the question, and waits within the grace for the terminal event.
The capture keeps that event, but an execution the interrupt ended gets no
`agentmux.turn.ended`, so it ends as the store records the cancellation; one that ended on its own
first ends as opencode says.

**Spend is every step's and compaction's usage, once; quota is unavailable.**
A turn counts `session.step.ended`, `session.step.failed`, `session.compaction.ended` and
`session.compaction.failed`, with cache reads and writes beside the input; opencode's price is a
catalog estimate and is not kept.
opencode reports no usage window ([0003](0003-failed-quota-probe-is-unavailable.md)).

**The billing names are the ones opencode 2.4.1 acts on** ([0017](0017-billing-env-scrub.md)),
listed in `vendor::opencode::is_billing_env_name`: every variable its running server registers as
a provider's login once its plugins have settled, with the catalog refresh off, and the credential
and endpoint selectors its provider plugins read, beyond what the suffix rules and the other
vendors' lists already catch.
`GITLAB_TOKEN` is among them; `GITHUB_TOKEN` is not, because the Copilot plugin replaces the
catalog's name with `COPILOT_GITHUB_TOKEN`, which pi's list holds.
Regions are left out, as for pi.
`GOOGLE_CLOUD_PROJECT` is not among the shared names, because agy reads it too; an opencode launch
under subscription billing removes it, because the Vertex plugin bills that project.

## Consequences

- An opencode consultation never sees the user's opencode logins, configuration, skills or
  instructions; it reaches only what needs no login, or what the machine's system-managed
  configuration adds.
- A steer is accepted only at opencode's next step boundary, which on a slow local model can be
  later than `steer` waits; `steer` then reports it unconfirmed, and it still arrives.
- A slow local model must start answering within opencode's own five-minute header timeout, which
  only the configuration agentmux keeps out can raise.
- The billing names are shared by every vendor, so the names opencode reads are withheld from every
  subscription delegate.
- An opencode release that changes its routes or its events is checked by the live test in
  `crates/agentmux-cli/tests/live.rs`, the scripted server in `crates/agentmux/tests/opencode.rs`
  and the recorded capture under `crates/agentmux/fixtures/opencode/`.
