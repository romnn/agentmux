//! The real `opencode`, driven by the real `agentmux`, against a scripted OpenAI-compatible
//! endpoint that a provider of the machine file names.
//!
//! These run opencode's own server, tools and permissions for free and deterministically.
//! They need opencode installed, so they are `#[ignore]`d; CI's `opencode` job installs a pinned
//! release and runs them:
//!
//! ```text
//! cargo nextest run -p agentmux-cli --test opencode_model --run-ignored only
//! ```
//!
//! `AGENTMUX_TEST_OPENCODE` names the opencode executable, or `opencode` is looked up on `PATH`;
//! a wrapper script named `opencode`, first on the store's `PATH`, runs it.

#![cfg(unix)]

mod scripted;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::{AccountChoice, Delegate, ModelId, Permissions};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use googletest::prelude::*;
use indoc::formatdoc;
use serde_json::{Value, json};

use scripted::{Endpoint, Reply, Request, TURN_WAIT, real_executable, shell_quoted};

/// The route opencode sends every model request to, below the provider's `base_url`.
const COMPLETIONS_ROUTE: &str = "/v1/chat/completions";

/// The id of the one tool call the script makes.
const CALL_ID: &str = "call_probe";

/// What the file the delegate reads holds, which neither the question nor the call names.
const PROBE_TEXT: &str = "The colour of the probe is teal.";

/// Tools that run a command or write a file, which agentmux's read-only session must not offer.
const WRITING_TOOLS: [&str; 5] = ["bash", "shell", "edit", "write", "patch"];

/// What the scripted endpoint saw, in order, but for opencode's requests that offer no tools.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// The question, answered with a call to `read`.
    Question,
    /// What the read returned, answered with the final reply.
    ReadResult(String),
    /// A request the script did not expect, answered with an error.
    Unexpected(String),
    /// A turn request that offered a tool which runs a command or writes a file.
    Offered(String),
}

/// One streamed chat completion whose only choice says `delta`, then ends for `finish_reason`.
fn completion_events(delta: &Value, finish_reason: &str) -> String {
    let chunk = |delta: &Value, finish_reason: Option<&str>| {
        json!({"id": "chatcmpl-scripted", "object": "chat.completion.chunk", "created": 0,
        "model": "scripted-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        "usage": finish_reason.map(|_| json!({
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
        }))})
    };
    let events = [chunk(delta, None), chunk(&json!({}), Some(finish_reason))];
    let mut stream = events.iter().fold(String::new(), |mut stream, event| {
        let _ = write!(stream, "data: {event}\n\n");
        stream
    });
    stream.push_str("data: [DONE]\n\n");
    stream
}

/// A scripted chat-completions endpoint that answers the question with one `read` of `file`, and
/// what the read returned with `reply`.
fn completions(file: &Path, reply: &str) -> Result<Endpoint<Seen>> {
    let (file, reply) = (file.to_string_lossy().into_owned(), reply.to_owned());
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method != "POST" || path != COMPLETIONS_ROUTE {
                return (
                    Some(Seen::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            let offered: Vec<&str> = body
                .pointer("/tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
                .collect();
            if let Some(tool) = offered.iter().find(|tool| WRITING_TOOLS.contains(tool)) {
                return (Some(Seen::Offered((*tool).to_owned())), Reply::Refused);
            }
            if !offered.contains(&"read") {
                // opencode asks for side answers, such as a title, without its tools.
                let text = json!({"role": "assistant", "content": "Probe"});
                return (None, Reply::Events(completion_events(&text, "stop")));
            }
            let (step, delta, finish_reason) = script(body, &file, &reply);
            (
                Some(step),
                delta.map_or(Reply::Refused, |delta| {
                    Reply::Events(completion_events(&delta, finish_reason))
                }),
            )
        },
        Seen::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// What a request offering `read` is answered with, and what it saw: the question gets the call,
/// the call's result gets the reply, and anything else gets no answer.
fn script(body: &Value, file: &str, reply: &str) -> (Seen, Option<Value>, &'static str) {
    let messages = body.pointer("/messages").cloned().unwrap_or_default();
    let result = messages.as_array().into_iter().flatten().find(|message| {
        message.get("role").and_then(Value::as_str) == Some("tool")
            && message.get("tool_call_id").and_then(Value::as_str) == Some(CALL_ID)
    });
    if let Some(result) = result {
        // Content is a string, or a list of text parts.
        let output = match result.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => String::new(),
        };
        let text = json!({"role": "assistant", "content": reply});
        return (Seen::ReadResult(output), Some(text), "stop");
    }
    if messages.to_string().contains("READ THE PROBE") {
        let call = json!({"role": "assistant", "tool_calls": [{"index": 0, "id": CALL_ID,
            "type": "function", "function": {"name": "read",
                "arguments": json!({"path": file}).to_string()}}]});
        return (Seen::Question, Some(call), "tool_calls");
    }
    (Seen::Unexpected(messages.to_string()), None, "stop")
}

/// A directory holding an `opencode` that runs the real one.
fn wrapper_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("bin");
    std::fs::create_dir_all(&dir).or_fail()?;
    let wrapper = dir.join("opencode");
    std::fs::write(
        &wrapper,
        formatdoc! {r#"
            #!/bin/sh
            exec {opencode} "$@"
        "#, opencode = shell_quoted(&real_executable("AGENTMUX_TEST_OPENCODE", "opencode")?.to_string_lossy())},
    )
    .or_fail()?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    Ok(dir)
}

/// An opencode consultation on a keyless provider of the machine file reads a file of its working
/// directory and completes: agentmux hands opencode that provider alone, drives the turn, and
/// folds what the driver captures.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_turn_on_a_machine_provider_reads_its_file() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let file = checkout.join("notes.txt");
    std::fs::write(&file, format!("{PROBE_TEXT}\n")).or_fail()?;
    let endpoint = completions(&file, "PROBE_FINISHED")?;

    // A keyless provider on loopback, which bills nothing.
    let machine = root.path().join("agentmux.toml");
    std::fs::write(
        &machine,
        formatdoc! {r#"
            [opencode.providers.scripted]
            base_url = "{address}/v1"
            models."scripted-model" = {{ context = 65536 }}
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
    ]);
    let store = RunStore::open(
        root.path().join("state"),
        Arc::new(ProcessLauncher::new()),
        env,
    )
    .or_fail()?
    .with_driver(env!("CARGO_BIN_EXE_agentmux"));
    let started = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse("scripted/scripted-model").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Opencode,
        },
        question: "READ THE PROBE and say what colour it is.".to_owned(),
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

    // opencode offered no tool that writes, asked to read the file, read it, and sent back what it
    // holds.
    assert_that!(
        endpoint.seen(),
        elements_are![
            eq(&Seen::Question),
            matches_pattern!(Seen::ReadResult(contains_substring(PROBE_TEXT)))
        ]
    );
    let (status, page) = store.view(&id, 0, usize::MAX)?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(page.text, contains_substring("PROBE_FINISHED"));
    Ok(())
}
