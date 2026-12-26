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
What `start` does ask the CLI is which model a name runs ([0078](0078-a-model-rule-holds-for-every-name-the-cli-has-for-the-model.md)).

**Every listed name is put to the checks `start` makes of a model.**
The names are the machine file's aliases, the models it declares for the opencode providers it defines, and what the CLI listed.
`RunStore::models` asks `pin_defaults` and `Delegate::admitted` about each, the steps a new consultation takes before it launches, so the list has no rule of its own for what can run.
A name they admit is described by the model it runs, with the efforts the CLI or the machine file names for it.
A name they refuse carries the refusal `start` would answer with: a blocked model, a model its opencode provider does not declare, or a provider whose key is not set or cannot be used.
That holds for an alias as for the name it stands for, since both are resolved before either is judged.

**A CLI that could not be asked is reported as that, never as one without models.**
That covers a CLI that is missing, fails or does not answer, and an account that names its own endpoint for Claude or Codex, whose CLI would list the vendor's models instead of the endpoint's.
The catalog then holds only the names the machine file defines and says why it is `incomplete`, which is how a caller tells a partial list from a complete one.
opencode prints what its providers had loaded by the time it looked, even nothing, and does not say whether that was all, so its catalog always says so.

## Consequences

- A listed model can still be refused by its provider when a turn runs, and an alias can still name one the CLI no longer offers.
  Neither is marked, since a CLI may take an identifier it does not list, as Claude Code does.
- `opencode models` runs with `--standalone`, since it would otherwise start a service that every opencode on the machine shares.
- An isolated Codex consultation runs over `codex exec`, while its list comes from the app-server, which cannot ignore the user's configuration.
  The query names Codex's own provider, as such a consultation uses, so the two differ only for a user whose configuration names a catalog of its own, with `model_catalog_json` or `model_providers.openai.model_catalog_url`: the app-server honours either, and an isolated `codex exec` skips both.
- A refusal is listed in the words `start` uses, so a blocked model's line ends in "No delegate was launched."
