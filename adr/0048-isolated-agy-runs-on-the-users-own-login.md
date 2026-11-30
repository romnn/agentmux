# 48. An isolated agy delegate runs on the user's own login

**Status:** accepted · **Date:** 2026-11-30

## Context

An isolated agy delegate runs with `HOME` set to the store's `agy-home`
([0035](0035-agy-isolation-through-a-home-of-its-own.md)), which keeps out the user's settings,
hooks and MCP servers. On Linux agy keeps its login in the operating system's keyring, so it still
reaches that home. On macOS, agy 1.5.20 keeps it as a file in the home,
`~/.gemini/antigravity-cli/antigravity-oauth-token`, so the store's home held none.
[0045](0045-agy-quota-probe-runs-in-the-users-home.md) recorded the consequence: every macOS user
had to sign agy in a second time, with `HOME` set to a directory inside agentmux's state directory,
before an isolated agy delegate could run.

Measured on macOS 26.6.2 with agy 1.5.20, an isolated turn in a home with no login fails at once:
its stream holds one `result` whose error is `authentication failed or timed out`, and agy logs
that print mode cannot complete an interactive login without a controlling terminal. With the
user's login file copied into that home, and nothing else from the user's home, the same isolated
consultation answered.

## Decision

**Before each isolated agy turn, the store's `agy-home` takes the login of the user's own home.**
`vendor::agy::carry_login` copies the login file from agy's configuration directory in the user's
home to the same place in the isolated home, written whole and renamed into place, on Unix readable
by the user alone, and removes the isolated copy when the user's home holds none. A launch with no
home of the user's set leaves the isolated copy as it is.
The user's home owns the login; the isolated home's copy follows it, sign-out included, from the
next turn.

Isolation keeps out the user's configuration, not their identity: an isolated delegate already runs
on the user's keyring login on Linux, and `quota` reports that one login's windows. Copying only
the login file keeps settings, hooks and MCP servers out as before.

This supersedes 0035's "agentmux writes nothing into it", for the login file alone, and 0045's
consequence that the isolated home holds no login until signed in there.

## Consequences

- An isolated agy delegate on macOS needs no sign-in of its own, and runs on the account `quota`
  reports, unless the machine's configuration sets agy's `HOME`.
- A token agy refreshes in the isolated home stays there, and the next turn replaces it with the
  user's.
- A store that has run an isolated agy turn on macOS can hold a copy of the login, readable by the
  user alone, until a later turn removes it or the store is deleted, the stores live tests keep
  under `TMPDIR` included.
- One copy serves every isolated turn of a store, so a turn's launch replaces the copy under a turn
  already running: a login agy refreshed there is overwritten by the user's, and a turn launched
  just after the user switched accounts can find the other account's copy. Neither was observed;
  a lock would not help, since the running agy writes outside it.
- A store whose `agy-home` links to a home outside it has the login there replaced or removed.
- The file name is agy's own and undocumented. Were agy to move its login, nothing would be copied,
  and an isolated turn on macOS would fail as it did before this record.
- A sign-in made inside the isolated home, as 0045 had users do, is replaced by the user's own
  login, or removed when the user's home holds none.
- `an_isolated_agy_turn_runs_on_the_users_own_login` (`crates/agentmux/tests/consultation.rs`)
  pins the copy and its removal, and `a_live_agy_consultation_can_be_followed_up_and_writes_nothing`
  (`crates/agentmux/tests/live.rs`) runs an isolated consultation against the real agy in a fresh
  store.
