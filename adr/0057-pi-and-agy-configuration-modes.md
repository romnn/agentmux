# 57. pi and agy use the shared configuration modes

**Status:** accepted · **Date:** 2026-12-02

## Context

[0052](0052-three-configuration-modes-and-model-cost-control.md) defines three modes.
pi only loaded its live agent directory.
agy could run live or isolated, and its one account could only label its login.

## Decision

**A pi or agy account can name a dedicated `config_dir`.**
The common account and isolation rules choose the profile before the vendor prepares the launch.
Both live and dedicated settings obey `allow_user_config`.

- **pi** sets both its home and `PI_CODING_AGENT_DIR` for a dedicated or isolated profile.
  Isolated pi uses the run store's `pi-agent` directory and disables trust-gated project resources
  and context file discovery. Live pi continues to honor the host's `PI_CODING_AGENT_DIR`.
- **agy** treats the directory as a home and carries the machine login to it as for isolation.
  The one account can name a directory without becoming the default.
  The invocation records which home held the conversation so a follow-up can refuse a move.

The existing supervisor carries its child environment into an automatic resume.
Legacy pi records that omit isolation continue live.
Records that omit the pi extension choice continue with extensions disabled.

This supersedes the restrictions on account directories and pi isolation in
[0037](0037-pi-driven-over-rpc-with-the-users-configuration.md),
[0048](0048-isolated-agy-runs-on-the-users-own-login.md), and
[0052](0052-three-configuration-modes-and-model-cost-control.md).
