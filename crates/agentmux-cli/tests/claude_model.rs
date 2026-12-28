//! The real `claude`, driven by the real `agentmux`, against a scripted Anthropic endpoint in
//! place of Anthropic's models.
//!
//! These run Claude's own transport, permission handling and tools for free and
//! deterministically, through the API-key account path agentmux itself configures.
//! They need Claude Code installed, so they are `#[ignore]`d; CI's `claude` job installs a pinned
//! release and runs them:
//!
//! ```text
//! cargo nextest run -p agentmux-cli --test claude_model --run-ignored only
//! ```
//!
//! `AGENTMUX_TEST_CLAUDE` names the claude executable, or `claude` is looked up on `PATH`.
//! A wrapper script named `claude`, first on the store's `PATH`, turns off Claude's updater and
//! its traffic besides the model's, and runs the real one; the endpoint and the key reach it
//! through an `[accounts.claude.mock]` of the test's machine file.

#![cfg(unix)]

mod scripted;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentmux::delegate::{AccountAlias, AccountChoice, Delegate, Isolation, ModelId, Permissions};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use agentmux::vendor::claude::{ClaudePermissionMode, ClaudePermissions, ClaudeTool};
use googletest::prelude::*;
use indoc::formatdoc;
use serde_json::{Value, json};

use scripted::cli::Agentmux;
use scripted::conversation::{self, Answer, Gate, Heard, Message, Role};
use scripted::lifecycle::{
    self, CHILD_REPORT, CHILD_TASK, PARENT_ANSWER, PARENT_QUESTION, Steering,
};
use scripted::{Endpoint, Reply, Request, TURN_WAIT, printed, real_executable, shell_quoted};

/// The route Claude sends every model request to.
const MESSAGES_ROUTE: &str = "/v1/messages?beta=true";

/// The key the test's account gives Claude, which every turn request must carry.
const KEY: &str = "scripted-key";

/// The id of the one tool call the script makes.
const CALL_ID: &str = "toolu_probe";

/// What the scripted endpoint saw, in order, but for Claude's requests that offer no tools.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// The question, answered with a call to `Bash`.
    Question,
    /// The command's result, answered with the final reply.
    CommandResult(String),
    /// A request the script did not expect, answered with an error.
    Unexpected(String),
}

/// One Anthropic message as the events of a streamed response, with `content` as its only
/// content block, a text or a tool call, which Claude reads from the block's deltas.
fn message_events(content: &Value, stop_reason: &str) -> String {
    let (start, delta) = match content.get("type").and_then(Value::as_str) {
        Some("tool_use") => {
            let input = content.get("input").cloned().unwrap_or_default();
            let mut start = content.clone();
            if let Some(block) = start.as_object_mut() {
                block.insert("input".to_owned(), json!({}));
            }
            (
                start,
                json!({"type": "input_json_delta", "partial_json": input.to_string()}),
            )
        }
        _ => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": content.get("text").cloned().unwrap_or_default()}),
        ),
    };
    let events = [
        json!({"type": "message_start", "message": {
            "id": "msg_scripted", "type": "message", "role": "assistant", "model": "scripted",
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 1},
        }}),
        json!({"type": "content_block_start", "index": 0, "content_block": start}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": 5},
        }),
        json!({"type": "message_stop"}),
    ];
    events.iter().fold(String::new(), |mut stream, event| {
        let name = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let _ = indoc::writedoc!(
            stream,
            "
            event: {name}
            data: {event}

        "
        );
        stream
    })
}

/// A scripted Anthropic endpoint that answers the question with one `Bash` call of `command`,
/// and the command's result with `reply`.
fn anthropic(command: &str, reply: &str) -> Result<Endpoint<Seen>> {
    let (command, reply) = (command.to_owned(), reply.to_owned());
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method != "POST" || path != MESSAGES_ROUTE {
                return (
                    Some(Seen::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            let offers_bash = body
                .pointer("/tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|tool| tool.get("name").and_then(Value::as_str) == Some("Bash"));
            if !offers_bash {
                // Claude asks a model of its own choosing for side answers, such as a title.
                let text = json!({"type": "text", "text": "Probe"});
                return (None, Reply::Events(message_events(&text, "end_turn")));
            }
            // The account's key, not another credential Claude found.
            if request.header("x-api-key") != Some(KEY) {
                return (
                    Some(Seen::Unexpected(
                        "a request without the account's key".to_owned(),
                    )),
                    Reply::Refused,
                );
            }
            let (step, content, stop_reason) = script(body, &command, &reply);
            let reply = content.map_or(Reply::Refused, |content| {
                Reply::Events(message_events(&content, stop_reason))
            });
            (Some(step), reply)
        },
        Seen::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// What a request offering `Bash` is answered with, and what it saw: the question gets the call,
/// the call's result, wherever Claude puts it among the messages, gets the reply, and anything
/// else gets no answer.
fn script(body: &Value, command: &str, reply: &str) -> (Seen, Option<Value>, &'static str) {
    let messages = body.pointer("/messages").cloned().unwrap_or_default();
    let result = messages
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .flatten()
        .find(|block| {
            block.get("type").and_then(Value::as_str) == Some("tool_result")
                && block.get("tool_use_id").and_then(Value::as_str) == Some(CALL_ID)
        });
    if let Some(result) = result {
        // A result is a string, or a list of text blocks.
        let output = match result.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect(),
            _ => String::new(),
        };
        let text = json!({"type": "text", "text": reply});
        return (Seen::CommandResult(output), Some(text), "end_turn");
    }
    if messages.to_string().contains(command) {
        let call = json!({"type": "tool_use", "id": CALL_ID, "name": "Bash",
            "input": {"command": command, "description": "Run the probe"}});
        return (Seen::Question, Some(call), "tool_use");
    }
    (Seen::Unexpected(messages.to_string()), None, "end_turn")
}

/// The user and assistant messages an Anthropic request shows the model, in order, each tool
/// result after the message that carries it.
fn messages(body: &Value) -> Vec<Message> {
    body.pointer("/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|message| {
            let role = match message.get("role").and_then(Value::as_str) {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                _ => return Vec::new(),
            };
            // Content is a string, or a list of blocks, whose text blocks are read, and a tool
            // result's own text.
            match message.get("content") {
                Some(Value::String(text)) => vec![(role, text.clone())],
                Some(Value::Array(blocks)) => {
                    let text = blocks
                        .iter()
                        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|block| block.get("text").and_then(Value::as_str))
                        .collect();
                    let results = blocks
                        .iter()
                        .filter(|block| {
                            block.get("type").and_then(Value::as_str) == Some("tool_result")
                        })
                        .map(|block| {
                            (
                                Role::Tool,
                                block.get("content").map(texts).unwrap_or_default(),
                            )
                        });
                    std::iter::once((role, text)).chain(results).collect()
                }
                _ => Vec::new(),
            }
        })
        .collect()
}

/// The text of a tool result's content: a string, or a list of text blocks.
fn texts(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// A scripted Anthropic endpoint that holds [`conversation`] with Claude, whose held answers wait
/// on `gate`.
fn conversing(gate: Gate) -> Result<Endpoint<Heard>> {
    let calls = AtomicUsize::new(0);
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method != "POST" || path != MESSAGES_ROUTE {
                return (
                    Some(Heard::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            let offers_bash = body
                .pointer("/tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|tool| tool.get("name").and_then(Value::as_str) == Some("Bash"));
            if !offers_bash {
                // Claude asks a model of its own choosing for side answers, such as a title.
                let text = json!({"type": "text", "text": "Probe"});
                return (None, Reply::Events(message_events(&text, "end_turn")));
            }
            if request.header("x-api-key") != Some(KEY) {
                return (
                    Some(Heard::Unexpected(
                        "a request without the account's key".to_owned(),
                    )),
                    Reply::Refused,
                );
            }
            let (heard, answer) = conversation::answer(&messages(body), &gate);
            let reply = answer.map_or(Reply::Refused, |answer| match answer {
                Answer::Text(text) => Reply::Events(message_events(
                    &json!({"type": "text", "text": text}),
                    "end_turn",
                )),
                Answer::KeepWorking => {
                    let call = calls.fetch_add(1, Ordering::Relaxed);
                    let glob = json!({"type": "tool_use", "id": format!("toolu_work_{call}"),
                        "name": "Glob", "input": {"pattern": "*"}});
                    Reply::Events(message_events(&glob, "tool_use"))
                }
                Answer::Read(path) => {
                    let call = calls.fetch_add(1, Ordering::Relaxed);
                    let read = json!({"type": "tool_use", "id": format!("toolu_read_{call}"),
                        "name": "Read", "input": {"file_path": path}});
                    Reply::Events(message_events(&read, "tool_use"))
                }
            });
            (Some(heard), reply)
        },
        Heard::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// A directory holding a `claude` that runs the real one without its updater or its traffic
/// besides the model's.
fn wrapper_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("bin");
    std::fs::create_dir_all(&dir).or_fail()?;
    let wrapper = dir.join("claude");
    std::fs::write(
        &wrapper,
        formatdoc! {r#"
            #!/bin/sh
            export DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
            exec {claude} "$@"
        "#, claude = shell_quoted(&real_executable("AGENTMUX_TEST_CLAUDE", "claude")?.to_string_lossy())},
    )
    .or_fail()?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    Ok(dir)
}

/// A Claude consultation on an API-key account runs a command its permissions preapprove and
/// completes: agentmux points Claude at the account's endpoint with its key, holds its input as
/// its supervisor, and folds what it streams.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_turn_on_an_api_account_runs_its_command() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let command = "mkdir -p target/x && touch target/x/probe && echo PROBE_RAN";
    let endpoint = anthropic(command, "PROBE_FINISHED")?;

    // An account of the machine file's own, on the scripted endpoint, with a key from the store's
    // environment; a key bills per token, so the account says it may.
    let machine = root.path().join("agentmux.toml");
    std::fs::write(
        &machine,
        formatdoc! {r#"
            [accounts.claude.mock]
            base_url = "{address}"
            api_key_env = "MOCK_ANTHROPIC_KEY"
            billing = "api"

            [claude.limits]
            allowed_tools = ["Bash"]
        "#, address = endpoint.address},
    )
    .or_fail()?;
    let path = std::env::join_paths(std::iter::once(wrapper_dir(root.path())?).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .or_fail()?;
    let env = BTreeMap::from([
        ("PATH".to_owned(), path.to_string_lossy().into_owned()),
        (
            "HOME".to_owned(),
            root.path().join("home").to_string_lossy().into_owned(),
        ),
        (
            "AGENTMUX_CONFIG".to_owned(),
            machine.to_string_lossy().into_owned(),
        ),
        ("MOCK_ANTHROPIC_KEY".to_owned(), KEY.to_owned()),
    ]);
    let store = RunStore::open(
        root.path().join("state"),
        Arc::new(ProcessLauncher::new()),
        env,
    )
    .or_fail()?
    .with_supervisor(env!("CARGO_BIN_EXE_agentmux"));
    let started = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse("haiku").or_fail()?,
            effort: None,
            account: AccountChoice::Named(AccountAlias::parse("mock").or_fail()?),
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Claude(ClaudePermissions {
                permission_mode: Some(ClaudePermissionMode::AcceptEdits),
                tools: Some(ClaudeTool::parse_all(&["Bash"]).or_fail()?),
                allowed_tools: Some(ClaudeTool::parse_all(&["Bash"]).or_fail()?),
                disallowed_tools: None,
            }),
        },
        question: command.to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: checkout.clone(),
        retention: Retention::UntilReleased,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let id = started.run_id.clone();
    let turn = store.pin_turn(&id, Some(1))?;
    let settled = tokio::time::timeout(TURN_WAIT, store.wait_for_settlement(&turn)).await;
    if settled.is_err() {
        store.cancel(&id).await?;
    }
    settled.or_fail()??;

    // The supervisor held Claude's input, which a turn reading its question once would not need.
    let turn_dir = started
        .transcript_path
        .parent()
        .or_fail()?
        .join("turns/0001");
    let invocation: Value =
        serde_json::from_str(&std::fs::read_to_string(turn_dir.join("invocation.json")).or_fail()?)
            .or_fail()?;
    assert_that!(invocation["mode"].as_str(), some(eq("claude_stream_input")));
    assert_that!(turn_dir.join("supervisor.json").is_file(), eq(true));

    // Claude asked for the command, ran it, and sent back its output.
    assert_that!(
        endpoint.seen(),
        elements_are![
            eq(&Seen::Question),
            matches_pattern!(Seen::CommandResult(predicate(|output: &String| printed(
                output,
                "PROBE_RAN"
            ))))
        ]
    );
    assert_that!(checkout.join("target/x/probe").exists(), eq(true));
    let (status, page) = store.view(&id, 0, usize::MAX)?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(page.text, contains_substring("PROBE_FINISHED"));
    Ok(())
}

/// The delegate arguments of a Claude consultation on the scripted account.
const DELEGATE: [&str; 7] = [
    "--delegate",
    "claude",
    "--model",
    "haiku",
    "--account",
    "mock",
    "--ignore-user-config",
];

/// The launch a Claude turn records.
const MODE: &str = "claude_stream_input";

/// The binary on a store under `dir`, whose `[accounts.claude.mock]` reaches a scripted endpoint
/// holding [`conversation`] on `gate`, and a checkout to consult in.
fn harness(dir: &Path, gate: Gate) -> Result<(Agentmux, Endpoint<Heard>, PathBuf)> {
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = conversing(gate)?;
    Ok((reaching(dir, &endpoint.address)?, endpoint, checkout))
}

/// The binary on a store under `dir`, whose `[accounts.claude.mock]` reaches the scripted endpoint
/// at `address` and whose callers may preapprove child agents.
fn reaching(dir: &Path, address: &str) -> Result<Agentmux> {
    Agentmux::new(
        dir,
        &formatdoc! {r#"
            [accounts.claude.mock]
            base_url = "{address}"
            api_key_env = "MOCK_ANTHROPIC_KEY"
            billing = "api"

            [claude.limits]
            allowed_tools = ["Agent"]
        "#},
        &wrapper_dir(dir)?,
        [("MOCK_ANTHROPIC_KEY".to_owned(), KEY.to_owned())],
    )
}

/// A scripted Anthropic endpoint whose parent has one child agent work in the foreground and then
/// answers, and whose child reports.
fn having_a_child() -> Result<Endpoint<()>> {
    let script = |request: &Request| {
        let messages = messages(&request.body);
        let say = |text: &str| message_events(&json!({"type": "text", "text": text}), "end_turn");
        if !messages
            .iter()
            .any(|(_, text)| text.contains(PARENT_QUESTION))
        {
            return say(CHILD_REPORT);
        }
        if messages.iter().any(|(role, _)| *role == Role::Tool) {
            return say(PARENT_ANSWER);
        }
        let agent = json!({"type": "tool_use", "id": "toolu_child", "name": "Agent", "input": {
            "description": "Check the parser", "prompt": CHILD_TASK,
            "subagent_type": "general-purpose", "run_in_background": false,
        }});
        message_events(&agent, "tool_use")
    };
    Endpoint::serve(
        move |request: &Request| (None, Reply::Events(script(request))),
        (),
    )
}

/// A child agent Claude starts shows in the transcript; see
/// [`lifecycle::have_a_child_agent_work`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_child_agent_shows_in_the_transcript() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = having_a_child()?;
    let agentmux = reaching(root.path(), &endpoint.address)?;
    // A delegate is offered no child agents unless the caller asks for the tool.
    let agents = ["--tools", "Agent,Read"];
    let delegate = [&DELEGATE[..], &agents, &["--permission-mode", "dontAsk"]].concat();
    lifecycle::have_a_child_agent_work(&agentmux, &checkout, &delegate, MODE).await
}

/// A plain `wait` returns on Claude's question, and not again once the caller has declined it.
///
/// agentmux knows the caller's decline by the words Claude ends its question tool with, so this
/// holds only while Claude passes on the ones it was given.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_question_the_caller_declines_does_not_return_a_wait_again() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let gate = Gate::default();
    let held = gate.clone();
    // Asks the caller, and holds its answer to the reply so that the turn still runs meanwhile.
    let endpoint = Endpoint::serve(
        move |request: &Request| {
            let replied = messages(&request.body)
                .iter()
                .any(|(role, _)| *role == Role::Tool);
            let content = if !request.body.to_string().contains("AskUserQuestion") {
                json!({"type": "text", "text": "Probe"})
            } else if replied {
                held.hold();
                json!({"type": "text", "text": "ASKED_AND_DONE"})
            } else {
                json!({"type": "tool_use", "id": "toolu_ask", "name": "AskUserQuestion",
                "input": {"questions": [{
                    "question": "Which direction?", "header": "Direction", "multiSelect": false,
                    "options": [
                        {"label": "Left", "description": "Go left"},
                        {"label": "Right", "description": "Go right"},
                    ],
                }]}})
            };
            let stop_reason = match content.get("type").and_then(Value::as_str) {
                Some("tool_use") => "tool_use",
                _ => "end_turn",
            };
            (None, Reply::Events(message_events(&content, stop_reason)))
        },
        (),
    )?;
    let agentmux = reaching(root.path(), &endpoint.address)?;
    let question = [&DELEGATE[..], &["Ask me which direction to take."]].concat();
    let id = agentmux.start(&checkout, &question).await?;

    let asked = ["--json", "wait", &id, "--timeout", "60s"];
    let asked = agentmux.run(&checkout, &asked).await?;
    assert_that!(asked.code, some(eq(12)), "{asked:?}");
    let report: Value = serde_json::from_str(&asked.stdout).or_fail()?;
    let reply_to = report
        .pointer("/asked/delegate_questions/0/reply_to")
        .and_then(Value::as_str)
        .or_fail()?;
    let decline = ["steer", &id, "--reply-to", reply_to, "--decline"];
    agentmux.json(&checkout, &decline).await?;

    let running = agentmux
        .run(&checkout, &["wait", &id, "--timeout", "3s"])
        .await?;
    assert_that!(running.code, some(eq(124)), "{running:?}");
    gate.release();
    let settled = agentmux
        .run(&checkout, &["wait", &id, "--timeout", "60s"])
        .await?;
    assert_that!(settled.code, some(eq(0)), "{settled:?}");
    assert_that!(
        settled.stdout,
        contains_substring("Answer to delegate question: declined")
    );
    Ok(())
}

/// A Claude consultation on an API-key account runs through the commands of its life through the
/// `agentmux` binary; see [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::run_through_the_commands(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// Claude says which model a name of its own runs, so a block on that model refuses the name
/// before anything is launched, and without a word to Anthropic.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_blocked_claude_model_is_refused_by_claudes_own_name_for_it() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    // Every request counts, a side question of Claude's included.
    let endpoint = Endpoint::serve(
        |Request { method, path, .. }| (Some(format!("{method} {path}")), Reply::Refused),
        "a request that is not JSON over HTTP".to_owned(),
    )?;
    // What `opus` stands for changes with the release, so the test decides it.
    let agentmux = Agentmux::new(
        root.path(),
        &formatdoc! {r#"
            [accounts.claude.mock]
            base_url = "{address}"
            api_key_env = "MOCK_ANTHROPIC_KEY"
            billing = "api"

            [launch.env]
            ANTHROPIC_DEFAULT_OPUS_MODEL = "claude-scripted-9"

            [blocked.claude]
            "claude-scripted-9" = "haiku"
        "#, address = endpoint.address},
        &wrapper_dir(root.path())?,
        [("MOCK_ANTHROPIC_KEY".to_owned(), KEY.to_owned())],
    )?;

    for name in ["opus", "opus[1m]"] {
        let start = [
            "start",
            "--delegate",
            "claude",
            "--model",
            name,
            "--account",
            "mock",
            "question",
        ];
        let refused = agentmux.run(&checkout, &start).await?;
        expect_that!(refused.code, some(not(eq(0))));
        expect_that!(
            refused.stderr,
            contains_substring(format!(
                r#""{name}" runs "claude-scripted-9", which is blocked"#
            ))
        );
    }
    assert_that!(endpoint.seen(), is_empty());
    Ok(())
}

/// Claude is shown the images attached to a question; see [`lifecycle::attach_an_image`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_question_carries_its_images() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::attach_an_image(&agentmux, &endpoint, &checkout, &DELEGATE, &[]).await
}

/// A Claude consultation is forked, and both go on alone; see [`lifecycle::fork`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_consultation_is_forked() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::fork(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// A Claude turn whose CLI dies in the middle of it is resumed; see [`lifecycle::die_mid_turn`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_turn_that_dies_is_resumed() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = harness(root.path(), gate.clone())?;
    lifecycle::die_mid_turn(&agentmux, &endpoint, &gate, &checkout, &DELEGATE).await
}

/// A Claude consultation continues in a fresh one that reads its transcript; see
/// [`lifecycle::continue_fresh`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_consultation_continues_in_a_fresh_one() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::continue_fresh(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// A Claude consultation runs the follow-ups queued on it; see
/// [`lifecycle::queue_follow_ups`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_consultation_runs_its_queued_follow_ups() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = harness(root.path(), gate.clone())?;
    lifecycle::queue_follow_ups(&agentmux, &endpoint, &gate, &checkout, &DELEGATE, MODE).await
}

/// A Claude consultation runs through `agentmux mcp`; see [`lifecycle::over_mcp`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_consultation_runs_over_mcp() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::over_mcp(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// A chat with Claude answers what is typed into it; see [`lifecycle::chat`].
#[cfg(feature = "chat")]
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_chat_with_claude_answers_in_the_terminal() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::chat(
        &agentmux,
        &endpoint,
        &checkout,
        &[
            "chat",
            "--delegate",
            "claude",
            "--model",
            "haiku",
            "--account",
            "mock",
        ],
        MODE,
    )
    .await
}

/// A Claude turn is steered, and another is cancelled; see [`lifecycle::steer_and_cancel`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_turn_is_steered_and_cancelled() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = harness(root.path(), gate.clone())?;
    lifecycle::steer_and_cancel(
        &agentmux,
        &endpoint,
        &gate,
        &checkout,
        &DELEGATE,
        MODE,
        Steering::Takes,
    )
    .await
}
