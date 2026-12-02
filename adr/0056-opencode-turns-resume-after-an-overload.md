# 56. An opencode turn resumes after an overload

**Status:** accepted · **Date:** 2026-12-02

## Context

opencode retries a transient provider failure itself.
An HTTP 529 from Anthropic reaches opencode's terminal event as `Overloaded`, with the provider's
`overloaded_error` code in the response body.

## Decision

**When opencode's provider retries give up on an overload, its supervisor resumes the turn.**
The fold recognizes the provider's error code when the message alone leaves it unclassified.
Automatic resumes use the existing supervisor policy ([0027](0027-automatic-resume-after-overload.md)).

An automatic resume reads the preceding opencode driver plan for its resolved configuration
directory, so a dedicated profile and its guards carry forward.
The run keeps its private database and resumes the same session.

This supersedes the exclusion of opencode from automatic resumes in
[0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md) and
[0054](0054-pi-turns-resume-after-an-overload.md).

## Consequences

- The supervisor logs why it could not resume if the preceding plan is unreadable.
- Earlier opencode supervisor plans carry no automatic resume policy.
