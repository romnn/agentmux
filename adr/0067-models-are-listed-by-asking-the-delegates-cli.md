# 67. A delegate's models are listed by asking its CLI as a consultation would launch it

**Status:** accepted · **Date:** 2026-12-24

## Context

agentmux keeps no roster of models ([0001](0001-opaque-models-and-efforts.md)), so a caller had to know a vendor's identifiers and learned at launch that one was wrong.
Every CLI agentmux drives can list its models without a model turn: Claude Code answers its `initialize` control request with them, Codex's app-server has `model/list`, pi's RPC mode has `get_available_models`, and `agy models` and `opencode models` print them.

What a CLI lists depends on how it is run.
A pi or opencode delegate runs by default without the user's configuration, whose providers the same command in a shell lists, and an account's key or home decides the rest.

## Decision

**The CLI is asked in the environment a consultation would launch it in.**
`RunStore::models` (`crates/agentmux/src/run/models.rs`) admits a delegate as a launch does, from the same configuration, account, isolation and limits, and each vendor's `models` module asks its CLI there.
Nothing is cached, and `start` does not check a model against the list: the CLI stays the authority.

**The answer lists what can be passed as `model`.**
The machine file's rules apply as a launch applies them, so an alias is described by the model it runs, and a blocked model says what to use instead.
A provider the machine file defines for opencode offers what the file declares, since a launch refuses anything else, and nothing while its key is not set.
Efforts are listed where the CLI names them, and left out where it does not.

**A CLI that could not be asked is reported as that, never as one without models.**
That covers a CLI that is missing, fails or does not answer, and an account that names its own endpoint for Claude or Codex, whose CLI would list the vendor's models instead of the endpoint's.
opencode can exit successfully with an empty list before its providers have loaded, so an empty list of its own is reported the same way.
Its list has two sources, so what could be had is listed with the reason the rest is missing.

## Consequences

- A listed model can still be refused by its provider when a turn runs.
- `opencode models` runs with `--standalone`, since it would otherwise start a service that every opencode on the machine shares.
- An isolated Codex consultation runs over `codex exec`, while its list comes from the app-server, which cannot ignore the user's configuration.
  The query names Codex's own provider, as such a consultation uses, so the two differ only for a user whose configuration names a catalog of its own (`model_catalog_json`).
