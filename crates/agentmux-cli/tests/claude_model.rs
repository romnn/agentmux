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

use agentmux::delegate::{AccountAlias, AccountChoice, Delegate, Isolation, ModelId, Permissions};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use agentmux::vendor::claude::{ClaudePermissionMode, ClaudePermissions, ClaudeTool};
use googletest::prelude::*;
use indoc::formatdoc;
use serde_json::{Value, json};

use scripted::cli::Agentmux;
use scripted::conversation::{self, Heard, Message, Role};
use scripted::lifecycle;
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
        let _ = write!(stream, "event: {name}\ndata: {event}\n\n");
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

/// The user and assistant messages an Anthropic request shows the model, in order.
fn messages(body: &Value) -> Vec<Message> {
    body.pointer("/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| {
            let role = match message.get("role").and_then(Value::as_str) {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                _ => return None,
            };
            // Content is a string, or a list of blocks, whose text blocks are read.
            let text = match message.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect(),
                _ => String::new(),
            };
            Some((role, text))
        })
        .collect()
}

/// A scripted Anthropic endpoint that holds [`conversation`] with Claude.
fn conversing() -> Result<Endpoint<Heard>> {
    Endpoint::serve(
        |request| {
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
            let (heard, text) = conversation::answer(&messages(body));
            let reply = text.map_or(Reply::Refused, |text| {
                Reply::Events(message_events(
                    &json!({"type": "text", "text": text}),
                    "end_turn",
                ))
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

/// A Claude consultation on an API-key account runs through the commands of its life through the `agentmux` binary; see
/// [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Claude Code installed; CI's claude job runs it"]
async fn a_claude_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = conversing()?;
    let agentmux = Agentmux::new(
        root.path(),
        &formatdoc! {r#"
            [accounts.claude.mock]
            base_url = "{address}"
            api_key_env = "MOCK_ANTHROPIC_KEY"
            billing = "api"
        "#, address = endpoint.address},
        &wrapper_dir(root.path())?,
        [("MOCK_ANTHROPIC_KEY".to_owned(), KEY.to_owned())],
    )?;
    lifecycle::run_through_the_commands(
        &agentmux,
        &endpoint,
        &checkout,
        &[
            "--delegate",
            "claude",
            "--model",
            "haiku",
            "--account",
            "mock",
            "--ignore-user-config",
        ],
        "claude_stream_input",
    )
    .await
}
