# 68. A question carries its images to every way a delegate is launched, or is refused

**Status:** accepted · **Date:** 2026-12-24

## Context

A question was a string from the caller to the delegate's CLI, so a caller could not ask about a screenshot.
Claude Code, Codex, agy over ACP, pi and opencode all take images beside a prompt, each in its own form, and a delegate can be launched in eight ways, not all of which carry more than text.
An image lost on the way is worse than one refused: the delegate answers anyway, and nothing in the answer says that it saw none.

## Decision

**The store reads the images, and keeps copies with the question.**
`start`, `ask` and `follow_up` name PNG or JPEG files (`attachments`, `--attach`).
They are read before anything is started, up to 10 MiB together, and typed by their content.
The copies sit in the turn's directory beside `question.md` (`crates/agentmux/src/attachment.rs`), and whatever launches or drives the delegate reads them there.
The question itself gets a line that names them, which the delegate reads and every agentmux that shows the turn renders alike, one still running an earlier release included.
The caller's files can change or go once the call returns, and a delegate need not be allowed to read them.

**Every launch says whether it carries them.**
`PreparedLaunch::text_only` gives the reason a launch cannot, and `Delegate::prepare` refuses the turn with it before anything runs.
A new way to launch a delegate does not compile until it answers.
Those that refuse today are a Claude without a supervisor and agy without ACP, which every `workspace_write` turn is.

**pi, Codex and opencode are asked whether the model takes images.**
All three put a line of text in an image's place for a model that takes none, and the model answers without having seen it, so their drivers refuse the turn instead.
opencode lists every model of a provider `agentmux.toml` defines as one that takes images, so there the endpoint's own refusal stands.
For the other CLIs the vendor's own refusal stands.

**Text is not attached.**
A caller can put it in the question, and a delegate can read a file.

**Steers and queued follow-ups stay text.**
Their MCP tools, and `continue_fresh`, refuse `attachments`, which would otherwise be dropped.

## Consequences

- An image is part of the same message as the question, so a session that kept one kept the other, and an automatic resume needs nothing of its own.
  The scripted-model tests check that a follow-up's request still holds the first turn's image for all five CLIs.
- agy records an attached image by its path through the profile it runs on over ACP.
  That profile has one path for all turns of a consultation, and its link to what agy keeps stays between them, so a headless follow-up finds the image too.
- `codex exec` cannot be asked about a model beforehand, so a turn it runs on a model that takes no images is not refused.
  Neither is one on a model Codex does not list, such as a versioned name it resolves by prefix to an entry of a custom catalog.
- A file is checked by its first bytes alone; one cut short is the vendor's to refuse.
- A CLI that echoes its input writes the images into the turn's capture.
- Once the images of an opencode session pass about 25 MiB, opencode sends the newest and puts a note in the place of the older ones.
