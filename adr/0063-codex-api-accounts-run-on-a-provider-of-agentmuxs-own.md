# 63. A codex API-key account runs on a model provider of agentmux's own

**Status:** accepted · **Date:** 2026-12-04

## Context

A codex account with an API key or a `base_url` handed both to codex as `OPENAI_API_KEY` and
`OPENAI_BASE_URL`.
Codex no longer reads them for its built-in provider
([#182](https://github.com/romnn/agentmux/issues/182)), measured with codex-cli 0.171.0 (the
pinned release) and 0.174.0 against a scripted endpoint:

- `codex exec` with `OPENAI_BASE_URL` set sent its requests to `api.openai.com`, without a key.
- `-c openai_base_url=…` reached the configured endpoint, but `codex exec` sent a key only from
  `CODEX_API_KEY`, and the app-server sent none from the environment at all.
- A provider defined in the configuration, with `base_url`, `env_key` and `wire_api =
  "responses"`, reached its endpoint with the key from the variable `env_key` names, over the
  app-server and with `codex exec` alike, and skipped the WebSocket transport the built-in provider
  tries first.

The app-server can log in with a key over its protocol (`account/login/start`), and keep that login
out of the codex home with `cli_auth_credentials_store = "ephemeral"`, but that is a second path
beside `codex exec`'s, with a login exchange of its own.

## Decision

**A codex account with a key or a `base_url` runs on a provider agentmux defines with `--config`
on every launch** (`vendor::codex::provider_args`): `model_providers.agentmux_account` with the account's
`base_url`, or OpenAI's own endpoint when it names none, `wire_api = "responses"`, and
`env_key = "OPENAI_API_KEY"` when it has a key, which agentmux sets from the account as before;
`model_provider = "agentmux_account"` selects it; its id is not plainly `agentmux`, a name a
user may already have given a provider of their own.
A consultation on the CLI's own login defines none.
No login is written to the codex home; Codex saves the provider's id with each thread.

## Consequences

- A codex API-key account reaches its endpoint with its key, over the app-server and with
  `codex exec`.
- A key in the launch environment is what the delegate spends, even beside a stored `chatgpt`
  login, so `quota` reports such an account as having no subscription window.
- A thread started on the built-in provider before this change keeps it: `codex exec` refuses to
  resume it on `agentmux_account`, and the app-server resumes it on the built-in provider.
  `continue_fresh` starts it anew.
- The endpoint is now an argument, so it is in the turn's recorded arguments, its app-server plan
  and the launch line `AGENTMUX_LOG=info` prints; a URL that carries a secret in its path is kept
  and shown there.
- A table `model_providers.agentmux_account` in an inheriting user's own configuration would be
  merged with agentmux's, as Codex merges its configuration layers, its `http_headers` included.
- `a_codex_api_account_runs_on_a_provider_of_its_own` (`crates/agentmux/tests/permissions.rs`) pins
  the overrides, and `a_codex_turn_on_an_api_account_runs_its_command`
  (`crates/agentmux-cli/tests/codex_model.rs`) runs the pinned codex against a scripted endpoint
  through both launches.
