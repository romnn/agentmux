# 75. An agent that speaks ACP is a delegate the machine file defines

**Status:** accepted · **Date:** 2026-12-25

## Context

agentmux knows five CLIs, each with a module of its own.
Many more coding agents speak the Agent Client Protocol (ACP) over stdio, and a user who has one could not consult it ([#164](https://github.com/romnn/agentmux/issues/164)).

Such an agent runs its own tools as the user.
It asks the client before a tool call only when it chooses to, so nothing agentmux says or refuses holds an unknown agent to reading.
What it can do beyond answering, it says as a session begins: whether it can go on with one later, and which models and efforts it offers.

## Decision

**One delegate, `acp`, whose model names the agent.**
`[acp_agents.<name>]` in the machine file gives a `command` and its `args`, and a consultation asks for `<name>`, or for `<name>/<model>` to choose one of that agent's models.
A delegate per agent was left out: the vendors are a closed set that records, permissions and tool schemas are built on, and an agent is only known to one machine.
Rewrites, blocks and default efforts apply to such a model as to any other.

**Only the machine file defines one, and that is its consent.**
A definition is pinned and refused as an MCP server's is ([0073](0073-a-consultation-is-given-the-mcp-servers-it-names.md)): a request names it, a project file cannot set it, and a follow-up is refused once it has changed.

**It is said, not pretended, that the agent is not confined.**
`accounts`, `quota`, the server instructions and the transcript's header say that it acts with its own access and configuration.
There is no `ignore_user_config`, sandbox or account for it, since each would claim a hold agentmux does not have, and one that is asked for is refused.
When the agent does ask, it may read and search, and is refused everything else, as nobody is there to decide.

**Its driver is its own.**
`crates/agentmux/src/vendor/acp/driver.rs` shares the process handling with the other drivers and nothing with agy's, most of which works around agy: its private transcript, its overlapping prompts, its profile.
It gives the agent the question and takes its answer: no steer, no questions back, no images, no fork.
The turn's input says so (`TurnInput::QuestionOnly`), so `steer` is refused with the reason.

**What an agent cannot do is known before it is asked.**
`models` starts each agent, begins a session and asks nothing in it, and lists its models, its efforts and whether it takes a follow-up.
A turn's model and effort are set before its question is sent, and the agent decides whether it takes them: one that is still finding its models as a session begins takes some it has not offered yet ([#271](https://github.com/romnn/agentmux/issues/271)).
A turn that names one the agent refuses fails there, with the agent's reason and what it had offered.
When a consultation names no model, the one the transcript names is the last the agent announces before it begins to answer.
An agent that cannot go on with a session has none to resume, so a follow-up is refused, and nothing is resumed automatically.

**No API key reaches it,** as no delegate gets one that no account asked for ([0022](0022-delegate-env-from-allowlist.md)).
An agent uses its own login, and one that wants a login fails with that advice.

## Consequences

- An agent writes if it writes without asking. The machine's owner decides which agent to define, and with which arguments, such as a read-only mode of its own.
- `models` leaves an empty session in the agent's own history each time.
- `models` lists what an agent offers as a session begins, so it misses a model the agent finds later.
- An agent that authenticates only with a variable cannot be used, unless `[launch]` forwards it under a name that is no key's.
- A session id with characters agentmux takes from no delegate, such as `:`, counts as one the agent cannot go on with.
- A provider's overload or a usage limit is recognised only by the words the shared rules know.
- An agent that never ends its turn keeps it running until it is cancelled.
- `--deny acp` denies every agent at once.
- An agent's commands that outlive a turn are found by its processes alone, since ACP does not name them.
- Sessions the agent keeps are its own: agentmux cannot tell that one was deleted until a follow-up fails.
