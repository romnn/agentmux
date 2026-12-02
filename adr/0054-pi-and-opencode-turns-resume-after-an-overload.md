# 54. pi and opencode turns are resumed after an overload, as Claude and Codex turns are

**Status:** accepted · **Date:** 2026-12-02

## Context

A pi or opencode turn's supervisor plan carried no automatic resume, because each CLI retries an overloaded provider itself ([0037](0037-pi-driven-over-rpc-with-the-users-configuration.md), [0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md)).
Their retries are short.
pi 1.7.0 retries 3 times from a 2 s backoff, about 14 s in all.
opencode 2.4.3 retries 10 times, from 2 s doubling up to 10 s a gap, about 84 s in all, and waits longer only when the provider sends `retry-after`, up to 15 minutes.
agentmux waits out an overload for up to 12 resumes, from 30 s doubling up to 15 minutes ([0027](0027-automatic-resume-after-overload.md)), so a long review on a remote provider failed through pi or opencode where a Codex one would have waited
([#123](https://github.com/romnn/agentmux/issues/123)).

## Decision

**A pi or opencode turn's supervisor plan carries the automatic resume, as every vendor's does.**
It runs only once the CLI's own retries have ended in a failure the turn reads as an overload, so the two retries stack: the CLI's covers a blip, agentmux's the minutes an overload lasts.
The failure is read from the provider's own error text, which both CLIs pass on, with the same phrases as every vendor's (`overloaded_error`, `server_is_overloaded`, `model is at capacity`); a provider that words an overload otherwise is not resumed, as before.

This supersedes the sentence in 0037 and the one in 0038 that kept the resume from pi and opencode.

## Consequences

- A turn that fails before saying anything is not resumed, as for every vendor: there is nothing in the session to continue.
- A local model's failure is never an overload in those words, so local consultations are unchanged.
