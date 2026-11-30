# 45. agy's quota probe runs in the user's own home

**Status:** accepted · **Date:** 2026-11-30

## Context

[0035](0035-agy-isolation-through-a-home-of-its-own.md) ran the quota probe, `agy --print /usage`,
in a fresh temporary home, because agy starts the MCP servers of the home it runs in even to answer
that command. That relied on agy's login being in the operating system's keyring, which holds on
Linux. On macOS, agy 1.5.20 keeps its login as a file under `~/.gemini/antigravity-cli/`. In a
fresh home it finds none, prints `Authentication required` with a sign-in URL, and waits about 25
seconds for a browser sign-in. The probe gave up first, after 15 seconds, so `agentmux quota`
reported agy as `did not answer within 15s` while the same command in the user's shell answered in
about three seconds ([#92](https://github.com/romnn/agentmux/issues/92)).

## Decision

**The probe runs agy in the user's own home**, the `HOME` of the host environment, as a
consultation that loads the user's configuration does. That is where agy finds its login on every
platform. It starts the user's MCP servers, as such a consultation does: with a configured
`mcp_config.json`, `/usage` still answered in under four seconds on Linux.

**A probe that agy asked to sign in is reported as not signed in.** The probe keeps agy's standard
error in a file, and when it holds `Authentication required`, the probe is unavailable with "agy is
not signed in on this machine", whether agy exited or the probe timed out.

## Consequences

- `agentmux quota` reports agy's windows on macOS, and a rate-limited agy failure reports when the
  exhausted window reopens there too.
- The user's MCP servers start for each probe, and a slow one can push the probe past its timeout.
- An isolated agy delegate on macOS runs in the store's `agy-home`, which holds no login until agy
  is signed in there once, with `HOME` set to that directory.
  agentmux labels one agy login, so that sign-in is meant to be the same Google account as the
  user's own home: signed in as another, its consultations run on that account while `quota`
  reports the windows of the user's own login.
  That consequence is superseded by [0048](0048-isolated-agy-runs-on-the-users-own-login.md): the
  isolated home takes the user's own login before each turn, so no sign-in there is needed.
