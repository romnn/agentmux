# 39. An opencode consultation reaches only the providers the machine file defines, one at a time

**Status:** accepted · **Date:** 2026-11-29

## Context

An opencode consultation runs in a home of its own
([0038](0038-opencode-driven-over-serve-in-a-home-of-its-own.md)): no user configuration loads,
and every inherited `OPENCODE_*` name is removed.
By itself it finds only a local Ollama, LM Studio or vLLM, so a model rewrite can already name
`airtype-local/<id>` or a remote API such as Kimi, but opencode cannot reach either.

opencode 2.4.1 reads configuration from `OPENCODE_CONFIG_CONTENT` even with project configuration
off, and system-managed configuration loads after it.
A provider there is `providers.<id>` with a `package`, `settings.baseURL`, an `env` list of the
variables its key is read from, and `models.<id>.limit`.
Before parsing, opencode replaces every `{env:…}` and `{file:…}` in that text.

Reading the user's own opencode configuration instead would mean following its layering, its
JSONC, its substitutions and its headers to decide what a definition means; `opencode debug
config` redacts what it prints, so even opencode cannot hand back a faithful copy.

## Decision

**The machine file defines the providers: `[opencode.providers.<id>]`, which a project file may
not set** ([0011](0011-machine-files-define-project-files-select.md)).
Each has a `base_url`, an optional `api_key_env` naming the machine variable that holds its key,
`billing`, and `models.<id>` with a `context` and an optional `output` in tokens, and the
`efforts` the endpoint's `reasoning_effort` accepts; each context size of a model is its own entry.
There is no field for a literal key.
`config::OpencodeConfig` checks every provider as the file is read:

- `base_url` is `https://`, or `http://` on `127.0.0.1` or `[::1]`, and carries no credentials,
  query or fragment, which opencode would append its routes after;
  `localhost` is not loopback here, because it resolves however the machine says;
- no value holds `{`, so opencode substitutes nothing into what it is handed;
- `api_key_env` is a usable name, and not an `OPENCODE_*` one, which the launch removes;
- a provider that reaches any other host, or reads a key, sets `billing = "api"`, and a keyless one
  on loopback does not, because it bills nothing.

**opencode is handed the one provider the consultation's model selects.**
The provider is the part of `provider/id` before the slash, after model rewrites.
The driver generates `OPENCODE_CONFIG_CONTENT` from the provider's fields alone, with the package
`@opencode/ai/providers/openai-compatible`, and sets it for opencode only, as it sets the password.
A model's `efforts` become its `capabilities.reasoning`, from which opencode makes one variant per
effort that sends it as `reasoning_effort`; without them opencode offers `low`, `medium` and
`high`, so an effort such as `xhigh` would be refused before the question.
A provider is any OpenAI-compatible endpoint, a local Ollama included: opencode's own discovery of
Ollama takes a base model's context, so a curated tag with its real limits is defined here.
A model whose provider is not configured is left to opencode's own catalog, as before.
A model its configured provider does not declare is refused at `start`, naming the declared ones,
because opencode's bundled catalog may list it under the same provider id; the driver still checks
that opencode offers the model it was handed.

**The provider decides the pricing, through the same admission as an account.**
`delegate::resolve_identity` asks the provider where it would ask an account, since opencode has
none.
A provider with `billing = "api"` runs the consultation on `Billing::Api`, and a caller that asked
for `subscription` is refused; asking for `api` on a keyless provider is refused with
`DelegateError::ApiBillingNotPermitted`.
The key is read from the environment agentmux was launched with; a variable that is not set
refuses the launch.
A request that sets that variable is refused at `start`, before anything is written, whatever
`request_env` allows.
The key reaches opencode only as `AGENTMUX_OPENCODE_API_KEY` (`vendor::opencode::driver::KEY_ENV`),
which the generated provider's `env` alone lists: opencode's bundled catalog binds a name such as
`MOONSHOT_API_KEY` to providers of its own.
The billing scrub still applies to a consultation on a provider, at admission and in the driver,
which hands the key to opencode after it; only the variable's name is written down.
**The driver keeps the key out of what it takes from opencode, since an endpoint may echo it.**
Admission refuses a key shorter than 16 bytes or with a character outside `[A-Za-z0-9._~-]`,
naming the variable; no JSON serializer escapes those characters (Gson escapes `=`, for one), so the key appears as it is in any
decoded string, and in JSON serialised inside one, at any depth.
The driver routes each event of the turn by its original type and ids, then replaces every string
value that holds the key with `[redacted]`, and writes an event without it byte for byte; an event
whose type, routing id or member name holds the key is not written, and fails the turn as an
incomplete capture.
An HTTP reply's decoded body is cleaned the same way before any failure, warning or steer refusal
quotes it, and a body that is not JSON or cannot be cleaned is left out.
agentmux's own records are written as they are, and on a keyed launch opencode's raw stderr is
discarded, so only the driver's own diagnostics reach the turn's.
That discarding is superseded by [0047](0047-keyed-opencode-stderr-kept-redacted.md): the stderr is
kept with the key replaced.

**The first turn pins the provider for the consultation.**
`Meta::opencode_provider` records the definition, which holds no secret, and every turn's plan
carries it.
A follow-up whose machine file no longer defines that provider with the same `base_url` and
`api_key_env` is refused with `NotResumable::OpencodeProviderChanged`, because it would send the
conversation to another endpoint or bill another key.
Any other change, such as a model's limits, waits for a new consultation; a key rotated under the
same variable is simply read again.
A consultation recorded before this pin runs without a provider, as before.
`continue_fresh` starts a new consultation under the rules of the moment
([0029](0029-continue-in-a-fresh-session.md)), so it reaches the provider as the machine file now
defines it.

## Consequences

- An OpenAI-compatible endpoint on the machine, or a paid API, is one table in the machine file, and
  the model rewrites that already name it start working.
- A consultation never sees a provider its model does not select, nor anything else of the user's
  opencode configuration.
- System-managed configuration still loads after the provider and can override one with the same
  id, so a provider id should not repeat one `/etc/opencode` defines.
- Only the first destination is checked: an endpoint that forwards requests, or a redirect opencode
  follows, can still take the prompt elsewhere.
- Only OpenAI-compatible endpoints can be defined; another protocol would need another package.
- opencode keeps an error an endpoint returned, key and all, in its own database, which lives in
  the consultation's private home and is pruned with it; only agentmux's own records are redacted.
- A key an endpoint or a model deliberately encodes or splits, such as in base64 or across text
  deltas, is not found; redacting it would mean giving up a faithful capture of that output.
- A keyed launch keeps none of opencode's own startup diagnostics.
