# 78. A rule for a model holds for every name the CLI has for it, which the CLI is asked

**Status:** accepted · **Date:** 2026-12-26

## Context

A block ([0024](0024-blocked-models.md)) and a default effort ([0013](0013-default-efforts.md)) are keyed by the model that runs.
Both were looked up by the name agentmux launches, after the machine file's rewrite ([0012](0012-model-rewrites.md)).
Claude Code exchanges some of those names once more: `opus`, `default`, `best`, `opus[1m]` and `claude-opus-5-6[1m]` can all run `claude-opus-5-6`.
So a block on that identifier refused it and launched it for the other names.

agentmux keeps no roster ([0001](0001-opaque-models-and-efforts.md)), and what a name stands for changes with the release, the account and the user's settings.
Only the CLI can say.

## Decision

**Claude is asked which model a name runs, before the launch.**
`ModelRules::resolve` (`crates/agentmux/src/config/model_rules.rs`) looks a rule up by the launched name, and then by the model the CLI runs for it.
It asks only when a block or a default effort in the machine file could depend on the answer.
The question is asked in the environment the consultation would launch in, as for the list of models ([0067](0067-models-are-listed-by-asking-the-delegates-cli.md)).
A Claude that is asked either runs none of the user's hooks and starts none of their MCP servers.

**The launched name stays as it was asked for.**
It is what the CLI gets and what the record names, so a name that carries more than a model, as `[1m]` does, keeps its meaning.

**The name is applied as a setting, and the applied model read back** (`claude::models::runs`), over Claude's control channel.
Claude answers that by itself, in a fraction of a second.
Its `set_model` request gives the same answer, but asks Anthropic about each name it does not list, which took up to a second a name.
The list it answers `initialize` with leaves out `best` and every name ending in `[1m]`.

**agy is not asked.**
It lists every model once per effort, such as `gemini-4-carbon-high`, and agentmux's own driver splits such a name into the model and the effort.
The rules use the same split (`split_effort` in `crates/agentmux/src/vendor/agy/models.rs`).
A default effort for the model does not apply to such a name, which asks for one itself.

**A CLI that does not answer does not stop the launch.**
The requests belong to an interface Claude does not document, and refusing would let a release that drops them stop every Claude consultation on a machine that blocks one model.
agentmux warns, and the name alone is checked.

**`RunStore::models` asks for all its names in one process,** and puts the answers to the same rules, so the list still says of each name what `start` does.

## Consequences

- With a rule for a Claude model in the machine file, a Claude consultation starts a fraction of a second later.
- A rule for a model also holds for its names ending in `[1m]`, and one for such a name covers that name alone.
  Claude's answer keeps the ending for a model that can run without it, and agentmux drops it, because it says how much context the model gets and not which model runs.
- An agy model whose own name ends in `-low`, `-medium`, `-high`, `-xhigh` or `-max` is taken for the model before that ending, as the driver takes it.
- Rules that contradict each other are refused when the file is read only by the names as written.
  A recommendation that runs the blocked model under another name shows when it is asked for.
- `opusplan` is taken for the model it runs outside plan mode.
- pi, opencode and Codex take exact identifiers, so there is nothing to ask them.
- An ACP agent named without a model runs the one it chooses, and a block on that model does not hold for the agent's bare name.
  Asking would begin a session with the agent on every launch ([0075](0075-acp-agents-from-the-machine-file.md)).
