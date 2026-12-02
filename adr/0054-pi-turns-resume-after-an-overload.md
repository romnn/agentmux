# 54. A pi turn is resumed after an overload, as Claude and Codex turns are

**Status:** accepted · **Date:** 2026-12-02

## Context

A pi turn's supervisor plan carried no automatic resume, because pi retries an overloaded provider itself ([0037](0037-pi-driven-over-rpc-with-the-users-configuration.md)).
pi 1.7.0's retries are short: 3 of them from a 2 s backoff, about 14 s in all.
agentmux waits out an overload for up to 12 resumes, from 30 s doubling up to 15 minutes ([0027](0027-automatic-resume-after-overload.md)), so a long review on a remote provider failed through pi where a Codex one would have waited
([#123](https://github.com/romnn/agentmux/issues/123)).

## Decision

**A pi turn's supervisor plan carries the automatic resume, as a Claude or Codex turn's does.**
It runs only once pi's own retries have ended in a failure the turn reads as an overload, so the two stack: pi's covers a blip, agentmux's the minutes an overload lasts.
The failure is read from the provider's own error text, which pi passes on, with the same phrases as every vendor's (`overloaded_error`, `server_is_overloaded`, `model is at capacity`); a provider that words an overload otherwise is not resumed, as before.

The plan names the store's driver beside Codex's, so a store that runs Codex turns with `codex exec` still drives the resumed pi turn; a plan an earlier agentmux wrote names only Codex's, and keeps meaning what it meant.

An opencode turn keeps no resume yet: its terminal error drops the overload code a resume is decided on, and a resume would lose an account's configuration directory ([#137](https://github.com/romnn/agentmux/issues/137)).

This supersedes the sentence in 0037 that kept the resume from pi.

## Consequences

- A resume needs the consultation to have said something first, as for every vendor: a session with nothing in it has nothing to continue.
- An endpoint that words its own failure with one of those phrases is resumed too, local or not.
