# 52. A delegate runs in one of three configuration modes, and what it may cost is decided by its model

**Status:** accepted · **Date:** 2026-12-01

## Context

Which configuration a delegate reads, and who it bills, grew vendor by vendor: an isolation switch, accounts for Claude and Codex, a home of its own for agy and opencode, pi always on the user's configuration.
A guard the user runs as a hook or a plugin should see a consultation's tool calls in every harness ([#119](https://github.com/romnn/agentmux/issues/119), [#131](https://github.com/romnn/agentmux/issues/131)), and a delegate can run on paid API models through pi or opencode.
This record defines both once.

## Decision

**Every delegate runs in one of three configuration modes, chosen the same way for every vendor.**

| Mode | Chosen by | The delegate reads |
| --- | --- | --- |
| Isolated | `ignore_user_config: true` | nothing of the user's configuration |
| Live | `ignore_user_config: false`, no account | the user's own configuration |
| Dedicated | an account with a `config_dir`, named per consultation or by `[defaults.<vendor>] account` | that directory, such as one holding only guard hooks or plugins |

`[<vendor>.defaults] ignore_user_config` names the default and `[<vendor>.limits] allow_user_config` bounds it; an account a project file selected runs isolated ([0011](0011-machine-files-define-project-files-select.md)).
A machine-wide dedicated directory is the default account's `config_dir`, so there is no second setting for it.
How each vendor isolates is its own record's ([0036](0036-isolation-imposed-by-the-launch-agentmux-builds.md)):

| Vendor | Isolated | Live | Dedicated |
| --- | --- | --- | --- |
| Claude | yes | yes, the default | `config_dir` as `CLAUDE_CONFIG_DIR` |
| Codex | yes, over `codex exec` | yes, the default | `config_dir` as `CODEX_HOME` |
| agy | yes, a home of its own with the user's login ([0048](0048-isolated-agy-runs-on-the-users-own-login.md)) | yes, the default | not yet: one login per machine ([#131](https://github.com/romnn/agentmux/issues/131)) |
| pi | no: no flag skips its settings ([0037](0037-pi-driven-over-rpc-with-the-users-configuration.md)) | yes, the only mode | not yet: `PI_CODING_AGENT_DIR` ([#131](https://github.com/romnn/agentmux/issues/131)) |
| opencode | yes, the default | yes | `config_dir` as `OPENCODE_CONFIG_DIR` |

opencode reads the chosen directory as `OPENCODE_CONFIG_DIR`, while its database, which holds the user's logins, and its state and cache stay the consultation's own, so it never finds or touches the user's own `opencode serve --service` ([0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md) is superseded only in refusing the user's configuration).
An opencode account may set only `config_dir`, absolute or under `~/`, `description` and `inherit_settings`; naming it loads its directory.

**Subscription harnesses get a billing promise; key-priced ones do not.**
Claude, Codex and agy bill a subscription login.
Under `subscription`, the default, every variable that would put them on a key or another endpoint is withheld from every layer, and only an account marked `billing = "api"` lifts that ([0017](0017-billing-env-scrub.md)).
pi and opencode have no subscription: they reach whatever providers their configuration keys, which may be paid API models, such as ones on OpenRouter, and that is a legitimate use.
Once a delegate of theirs reads a configuration of the user's, agentmux makes no billing promise for it, since the CLI can key or route a provider in ways no scan could vouch for; an isolated opencode delegate reaches only the providers the machine file defines, which carry their own `billing` ([0039](0039-opencode-providers-from-the-machine-file.md)).

**What a consultation may cost is decided by the model it names.**
Every launch names its model, and `[blocked.<vendor>]` refuses one the owner does not want reached, naming what to ask for instead ([0024](0024-blocked-models.md)).
That is the owner's control over paid models in every harness.
agentmux guards only the launches it makes: an agent that can run a CLI itself is beyond it either way.

## Consequences

- A guard runs in a consultation in the live or the dedicated mode; a dedicated directory keeps out the rest of the user's configuration, such as MCP servers and remote instructions.
- A delegate that reads a configuration runs its hooks or plugins as the user's own code; agentmux's own permission rules still bound what its tools may do, and win over the configuration's, narrower read denials included.
- An opencode plugin that fails to install leaves the turn running without it.
- `XDG_CONFIG_HOME` names opencode's live directory only when the machine forwards it.
