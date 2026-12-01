# 52. An opencode delegate reads the user's configuration when asked, and keeps its database to itself

**Status:** accepted · **Date:** 2026-12-01

## Context

[0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md) refused `ignore_user_config: false` for opencode, because opencode 2.x keeps the user's logins in the same database as its sessions.
A guard the user runs as an opencode plugin therefore never saw a consultation's tool calls, while an inheriting Codex or agy delegate runs the user's hooks ([#119](https://github.com/romnn/agentmux/issues/119)).
The configuration is separable from the database: opencode 2.4.3 reads its global configuration from `OPENCODE_CONFIG_DIR` when that is set, and keeps its database, state and cache under the XDG data, state and cache homes.

Measured with opencode 2.4.3 driven over `serve --stdio`:

- With `OPENCODE_CONFIG_DIR` naming a configuration directory, opencode loads its `opencode.json`, its `plugins/` files and its MCP servers, and a plugin's `tool.execute.before` hook sees the session's tool calls.
- A configuration whose permission rules allow everything (`"*": "allow"`) does not widen the session's own rules: a `bash` call the session denies is refused.
- The user's `service.json` in the configuration directory is not written, and the server neither finds nor touches the user's own `opencode serve --service`, whose registration lies in the state home.
- opencode has no switch that loads a configuration without its plugins.

## Decision

**An opencode delegate loads the user's configuration when the caller or the machine file asks for it, and its database stays its own.**
`[opencode.defaults] ignore_user_config` names the default, which stays `true`, and `[opencode.limits] allow_user_config` bounds it, as for the other vendors.
An inheriting turn's plan names the user's configuration directory, `$XDG_CONFIG_HOME/opencode` or `~/.config/opencode` from the delegate's environment, and the driver sets `OPENCODE_CONFIG_DIR` to it; the home, the XDG homes and every other switch of 0038 stay the consultation's own.
The session's read-only rules are unchanged, and a plugin's `permission.asked` is still rejected.
There is no separate plugin setting: loading the configuration loads its plugins, which opencode cannot separate.

## Consequences

- A guard plugin sees an inheriting consultation's tool calls, and the user's MCP servers start for it, though the session's rules deny their tools.
- A plugin runs as the user's own code: the read-only promise covers the session's rules, not what a plugin does.
- `XDG_CONFIG_HOME` names the directory only when the machine forwards it, as agy finds the user's home from `HOME` alone.
