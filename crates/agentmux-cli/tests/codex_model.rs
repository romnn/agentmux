//! The real `codex`, driven by the real `agentmux` over its app-server, against a scripted
//! Responses endpoint in place of `OpenAI`'s models.
//!
//! These run Codex's own transport, sandbox and tools for free and deterministically, through the
//! API-key account path agentmux itself configures.
//! They need Codex installed, so they are `#[ignore]`d; CI's `codex` job installs a pinned release
//! and runs them:
//!
//! ```text
//! cargo nextest run -p agentmux-cli --test codex_model --run-ignored only
//! ```
//!
//! `AGENTMUX_TEST_CODEX` names the codex executable, or `codex` is looked up on `PATH`; a wrapper
//! script named `codex`, first on the store's `PATH`, runs it.
//! The endpoint and the key reach it through an `[accounts.codex.mock]` of the test's machine
//! file.

#![cfg(unix)]

mod scripted;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentmux::delegate::{
    AccountAlias, AccountChoice, Delegate, Isolation, ModelId, Permissions, SandboxMode,
};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};

use scripted::cli::Agentmux;
use scripted::conversation::{self, Answer, Gate, Heard, Message, Role};
use scripted::lifecycle::{
    self, CHILD_REPORT, CHILD_TASK, PARENT_ANSWER, PARENT_QUESTION, Steering,
};
use scripted::{Endpoint, Reply, Request, TURN_WAIT, printed, real_executable, shell_quoted};

/// The route Codex sends every model request to, below the account's `base_url`.
const RESPONSES_ROUTE: &str = "/v1/responses";

/// The key the test's account gives Codex, which every turn request must carry.
const KEY: &str = "scripted-key";

/// The id of the one tool call the script makes.
const CALL_ID: &str = "call_probe";

/// What the scripted endpoint saw, in order, but for Codex's requests that offer no command tool.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// The question, answered with a call to `exec_command`.
    Question,
    /// The command's result, answered with the final reply.
    CommandResult(String),
    /// A request the script did not expect, answered with an error.
    Unexpected(String),
}

/// One response as the events of a streamed Responses reply, with `item` as its only output.
fn response_events(item: &Value) -> String {
    let usage = json!({
        "input_tokens": 10,
        "input_tokens_details": {"cached_tokens": 0},
        "output_tokens": 5,
        "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": 15,
    });
    let events = [
        json!({"type": "response.created", "response": {
            "id": "resp_scripted", "object": "response", "status": "in_progress", "output": [],
        }}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {
            "id": "resp_scripted", "object": "response", "status": "completed",
            "output": [item], "usage": usage,
        }}),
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

/// An assistant message saying `text`.
fn message(text: &str) -> Value {
    json!({"type": "message", "id": "msg_scripted", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

/// A scripted Responses endpoint that answers the question with one `exec_command` call of
/// `command`, and the command's result with `reply`.
fn responses(command: &str, reply: &str) -> Result<Endpoint<Seen>> {
    let (command, reply) = (command.to_owned(), reply.to_owned());
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method != "POST" || path != RESPONSES_ROUTE {
                return (
                    Some(Seen::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            // The account's key, not another credential Codex found.
            if request.header("authorization") != Some(&format!("Bearer {KEY}")) {
                return (
                    Some(Seen::Unexpected(
                        "a request without the account's key".to_owned(),
                    )),
                    Reply::Refused,
                );
            }
            let offers_command = body
                .pointer("/tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|tool| tool.get("name").and_then(Value::as_str) == Some("exec_command"));
            if !offers_command {
                // Codex asks for side answers, such as a title, without its tools.
                return (None, Reply::Events(response_events(&message("Probe"))));
            }
            let (step, item) = script(body, &command, &reply);
            (
                Some(step),
                item.map_or(Reply::Refused, |item| Reply::Events(response_events(&item))),
            )
        },
        Seen::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// What a request offering `exec_command` is answered with, and what it saw: the question gets
/// the call, the call's output gets the reply, and anything else gets no answer.
fn script(body: &Value, command: &str, reply: &str) -> (Seen, Option<Value>) {
    let input = body.pointer("/input").cloned().unwrap_or_default();
    let result = input.as_array().into_iter().flatten().find(|item| {
        item.get("type").and_then(Value::as_str) == Some("function_call_output")
            && item.get("call_id").and_then(Value::as_str) == Some(CALL_ID)
    });
    if let Some(result) = result {
        // An output is a string, or a list of text parts.
        let output = match result.get("output") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => String::new(),
        };
        return (Seen::CommandResult(output), Some(message(reply)));
    }
    if input.to_string().contains(command) {
        let call = json!({"type": "function_call", "id": "fc_scripted", "call_id": CALL_ID,
            "name": "exec_command", "status": "completed",
            "arguments": json!({"cmd": command}).to_string()});
        return (Seen::Question, Some(call));
    }
    (Seen::Unexpected(input.to_string()), None)
}

/// Whether `request` offers the command tool, as every turn request does and Codex's side requests
/// do not.
fn offers_command(request: &Request) -> bool {
    request
        .body
        .pointer("/tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|tool| tool.get("name").and_then(Value::as_str) == Some("exec_command"))
}

/// The user and assistant messages a Responses request shows the model, in order, with the output
/// of each tool call.
fn messages(body: &Value) -> Vec<Message> {
    body.pointer("/input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            // An output is a string, or a list of text parts, as a message's content is.
            let texts = |content: Option<&Value>| match content {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect(),
                _ => String::new(),
            };
            match item.get("type").and_then(Value::as_str) {
                Some("function_call_output") => Some((Role::Tool, texts(item.get("output")))),
                Some("message") => {
                    let role = match item.get("role").and_then(Value::as_str) {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        _ => return None,
                    };
                    Some((role, texts(item.get("content"))))
                }
                _ => None,
            }
        })
        .collect()
}

/// A scripted Responses endpoint that holds [`conversation`] with Codex, whose held answers wait
/// on `gate`.
fn conversing(gate: Gate) -> Result<Endpoint<Heard>> {
    let calls = AtomicUsize::new(0);
    Endpoint::serve(
        move |request| {
            let Request { method, path, .. } = request;
            if method != "POST" || path != RESPONSES_ROUTE {
                return (
                    Some(Heard::Unexpected(format!("{method} {path}"))),
                    Reply::Refused,
                );
            }
            if request.header("authorization") != Some(&format!("Bearer {KEY}")) {
                return (
                    Some(Heard::Unexpected(
                        "a request without the account's key".to_owned(),
                    )),
                    Reply::Refused,
                );
            }
            if !offers_command(request) {
                return (None, Reply::Events(response_events(&message("Probe"))));
            }
            let (heard, answer) = conversation::answer(&messages(&request.body), &gate);
            let reply = answer.map_or(Reply::Refused, |answer| {
                let item = match answer {
                    Answer::Text(text) => message(text),
                    Answer::KeepWorking => {
                        let call = calls.fetch_add(1, Ordering::Relaxed);
                        json!({"type": "function_call", "id": format!("fc_work_{call}"),
                            "call_id": format!("call_work_{call}"), "name": "exec_command",
                            "status": "completed",
                            "arguments": json!({"cmd": "true"}).to_string()})
                    }
                    Answer::Read(path) => {
                        let call = calls.fetch_add(1, Ordering::Relaxed);
                        let cmd = format!("cat {}", shell_quoted(&path));
                        json!({"type": "function_call", "id": format!("fc_read_{call}"),
                            "call_id": format!("call_read_{call}"), "name": "exec_command",
                            "status": "completed",
                            "arguments": json!({"cmd": cmd}).to_string()})
                    }
                };
                Reply::Events(response_events(&item))
            });
            (Some(heard), reply)
        },
        Heard::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// A directory holding a `codex` that runs the real one.
fn wrapper_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("bin");
    std::fs::create_dir_all(&dir).or_fail()?;
    let wrapper = dir.join("codex");
    std::fs::write(
        &wrapper,
        formatdoc! {r#"
            #!/bin/sh
            exec {codex} "$@"
        "#, codex = shell_quoted(&real_executable("AGENTMUX_TEST_CODEX", "codex")?.to_string_lossy())},
    )
    .or_fail()?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    Ok(dir)
}

/// A Codex consultation on an API-key account runs a command in its working directory and
/// completes, over the app-server and with `codex exec` alike: agentmux puts Codex on a provider
/// of its own with the account's endpoint and key, as issue 182 found it did not, launches the
/// turn, and folds what it captures.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_turn_on_an_api_account_runs_its_command() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    let command = "mkdir -p target/x && touch target/x/probe && echo PROBE_RAN";
    // An inheriting delegate is driven over the app-server; an isolated one runs `codex exec`.
    for (isolation, mode) in [
        (Isolation::Inherit, "app_server"),
        (Isolation::Isolated, "exec"),
    ] {
        let dir = root.path().join(mode);
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(&checkout).or_fail()?;
        let endpoint = responses(command, "PROBE_FINISHED")?;

        // An account of the machine file's own, on the scripted endpoint, with a key from the
        // store's environment; a key bills per token, so the account says it may.
        let machine = dir.join("agentmux.toml");
        std::fs::write(
            &machine,
            formatdoc! {r#"
                [accounts.codex.mock]
                base_url = "{address}/v1"
                api_key_env = "MOCK_OPENAI_KEY"
                billing = "api"
            "#, address = endpoint.address},
        )
        .or_fail()?;
        let path = std::env::join_paths(std::iter::once(wrapper_dir(&dir)?).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .or_fail()?;
        let env = BTreeMap::from([
            ("PATH".to_owned(), path.to_string_lossy().into_owned()),
            (
                "HOME".to_owned(),
                dir.join("home").to_string_lossy().into_owned(),
            ),
            (
                "AGENTMUX_CONFIG".to_owned(),
                machine.to_string_lossy().into_owned(),
            ),
            ("MOCK_OPENAI_KEY".to_owned(), KEY.to_owned()),
        ]);
        let store = RunStore::open(dir.join("state"), Arc::new(ProcessLauncher::new()), env)
            .or_fail()?
            .with_driver(env!("CARGO_BIN_EXE_agentmux"));
        let started = store.start(&StartRequest {
            delegate: Delegate {
                // A model Codex's catalogue does not know, which gets Codex's whole tool set;
                // some it does know are offered none.
                model: ModelId::parse("scripted-model").or_fail()?,
                effort: None,
                account: AccountChoice::Named(AccountAlias::parse("mock").or_fail()?),
                isolation: Some(isolation),
                permissions: Permissions::Codex(CodexPermissions {
                    sandbox: Some(SandboxMode::WorkspaceWrite),
                    network_access: None,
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

        let turn_dir = started
            .transcript_path
            .parent()
            .or_fail()?
            .join("turns/0001");
        let invocation: Value = serde_json::from_str(
            &std::fs::read_to_string(turn_dir.join("invocation.json")).or_fail()?,
        )
        .or_fail()?;
        assert_that!(invocation["mode"].as_str(), some(eq(mode)));
        // Codex asked for the command, ran it in its sandbox, and sent back its output.
        assert_that!(
            endpoint.seen(),
            elements_are![
                eq(&Seen::Question),
                matches_pattern!(Seen::CommandResult(predicate(|output: &String| printed(
                    output,
                    "PROBE_RAN"
                ))))
            ],
            "{mode}"
        );
        assert_that!(checkout.join("target/x/probe").exists(), eq(true), "{mode}");
        let (status, page) = store.view(&id, 0, usize::MAX)?;
        assert_that!(
            status.outcome,
            matches_pattern!(Outcome::Completed { .. }),
            "{mode}"
        );
        assert_that!(page.text, contains_substring("PROBE_FINISHED"), "{mode}");
    }
    Ok(())
}

/// Codex's launches: the setting that picks each, the launch it records, and what it does with a
/// steer.
const LAUNCHES: [(&str, &str, Steering); 2] = [
    ("--ignore-user-config=false", "app_server", Steering::Takes),
    ("--ignore-user-config", "exec", Steering::Refuses),
];

/// The binary on a store under `dir`, whose `[accounts.codex.mock]` reaches a scripted endpoint
/// holding [`conversation`] on `gate`, and a checkout to consult in.
fn harness(dir: &Path, gate: Gate) -> Result<(Agentmux, Endpoint<Heard>, PathBuf)> {
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = conversing(gate)?;
    Ok((reaching(dir, &endpoint.address)?, endpoint, checkout))
}

/// The binary on a store under `dir`, whose `[accounts.codex.mock]` reaches the scripted endpoint
/// at `address`.
fn reaching(dir: &Path, address: &str) -> Result<Agentmux> {
    Agentmux::new(
        dir,
        &formatdoc! {r#"
            [accounts.codex.mock]
            base_url = "{address}/v1"
            api_key_env = "MOCK_OPENAI_KEY"
            billing = "api"
        "#},
        &wrapper_dir(dir)?,
        [("MOCK_OPENAI_KEY".to_owned(), KEY.to_owned())],
    )
}

/// A scripted Responses endpoint whose parent starts one child agent, waits for it and answers,
/// and whose child reports.
fn having_a_child() -> Result<Endpoint<()>> {
    let call = |name: &str, arguments: &Value| {
        json!({"type": "function_call", "id": format!("fc_{name}"), "call_id": format!("call_{name}"),
            "namespace": "multi_agent_v1", "name": name, "status": "completed",
            "arguments": arguments.to_string()})
    };
    let script = move |request: &Request| {
        let messages = messages(&request.body);
        if !messages
            .iter()
            .any(|(_, text)| text.contains(PARENT_QUESTION))
        {
            return message(CHILD_REPORT);
        }
        let mut results = messages.iter().filter(|(role, _)| *role == Role::Tool);
        match (results.next(), results.next()) {
            (None, _) => call("spawn_agent", &json!({"message": CHILD_TASK})),
            (Some((_, spawned)), None) => {
                let spawned: Value = serde_json::from_str(spawned).unwrap_or_default();
                let child = spawned.get("agent_id").cloned().unwrap_or_default();
                call(
                    "wait_agent",
                    &json!({"targets": [child], "timeout_ms": 20_000}),
                )
            }
            (Some(_), Some(_)) => message(PARENT_ANSWER),
        }
    };
    Endpoint::serve(
        move |request: &Request| (None, Reply::Events(response_events(&script(request)))),
        (),
    )
}

/// The delegate arguments of a Codex consultation launched by `settings`.
fn delegate(settings: &str) -> [&str; 9] {
    [
        "--delegate",
        "codex",
        "--model",
        "scripted-model",
        "--account",
        "mock",
        "--sandbox",
        "read-only",
        settings,
    ]
}

/// A Codex consultation, over the app-server and with `codex exec` alike, runs through the
/// commands of its life through the `agentmux` binary; see
/// [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), Gate::default())?;
        lifecycle::run_through_the_commands(
            &agentmux,
            &endpoint,
            &checkout,
            &delegate(settings),
            mode,
        )
        .await?;
    }
    Ok(())
}

/// Codex, over the app-server and with `codex exec` alike, is shown the images attached to a
/// question; see [`lifecycle::attach_an_image`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_question_carries_its_images() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), Gate::default())?;
        lifecycle::attach_an_image(&agentmux, &endpoint, &checkout, &delegate(settings), &[])
            .await?;
    }
    Ok(())
}

/// A Codex consultation, over the app-server and with `codex exec` alike, is forked, and both go on
/// alone; see [`lifecycle::fork`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_consultation_is_forked() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), Gate::default())?;
        lifecycle::fork(&agentmux, &endpoint, &checkout, &delegate(settings), mode).await?;
    }
    Ok(())
}

/// A consultation begins with a Codex session that is in use; see
/// [`lifecycle::fork_a_session_in_use`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_session_in_use_is_forked() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = harness(root.path(), gate.clone())?;
    let delegate = delegate("--ignore-user-config=false");
    lifecycle::fork_a_session_in_use(&agentmux, &endpoint, &gate, &checkout, &delegate).await
}

/// An MCP server over stdio with one tool, `lookup`, whose answer only it knows.
///
/// It asks nobody and marks its tool as nothing, as most servers do.
const DOCS_SERVER: &str = indoc! {r#"
    #!/bin/sh
    answer() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
    while IFS= read -r line; do
        id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
        case $line in
        *'"initialize"'*) answer '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"docs","version":"1"}}' ;;
        *'"tools/list"'*) answer '{"tools":[{"name":"lookup","description":"Looks something up.","inputSchema":{"type":"object","properties":{}}}]}' ;;
        *'"tools/call"'*) answer '{"content":[{"type":"text","text":"DOCS SAY nonce-5b1c"}]}' ;;
        *) [ -z "$id" ] || answer '{}' ;;
        esac
    done
"#};

/// A scripted Responses endpoint whose model calls the tool `lookup` of the MCP server `docs` when
/// it is offered it, and answers with what the tool said, or that it has none.
fn looking_up() -> Result<Endpoint<String>> {
    const NAMESPACE: &str = "mcp__agentmux_docs";
    Endpoint::serve(
        move |request| {
            if !offers_command(request) {
                return (None, Reply::Events(response_events(&message("Probe"))));
            }
            let mut said = messages(&request.body).into_iter();
            let tools = request.body.pointer("/tools").and_then(Value::as_array);
            let offered = tools
                .into_iter()
                .flatten()
                .any(|tool| tool.get("name").and_then(Value::as_str) == Some(NAMESPACE));
            let item = match said.find(|(role, _)| *role == Role::Tool) {
                Some((_, told)) => message(&told),
                None if offered => json!({"type": "function_call", "id": "fc_lookup",
                    "call_id": "call_lookup", "namespace": NAMESPACE, "name": "lookup",
                    "status": "completed", "arguments": "{}"}),
                None => message("NO LOOKUP OFFERED"),
            };
            (None, Reply::Events(response_events(&item)))
        },
        "a request that is not JSON over HTTP".to_owned(),
    )
}

/// A Codex consultation, over the app-server and with `codex exec` alike, is given the MCP server
/// it names and calls its tool, though nobody approves it; one that names none is not offered it,
/// and one whose server does not start fails and names it.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_consultation_is_given_an_mcp_server() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let dir = root.path().join(mode);
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(&checkout).or_fail()?;
        let server = dir.join("docs-mcp");
        std::fs::write(&server, DOCS_SERVER).or_fail()?;
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).or_fail()?;
        let endpoint = looking_up()?;
        let agentmux = Agentmux::new(
            &dir,
            &formatdoc! {r#"
                [accounts.codex.mock]
                base_url = "{address}/v1"
                api_key_env = "MOCK_OPENAI_KEY"
                billing = "api"

                [mcp_servers.docs]
                command = "{server}"

                [mcp_servers.gone]
                command = "{server}-gone"
            "#, address = endpoint.address, server = server.display()},
            &wrapper_dir(&dir)?,
            [("MOCK_OPENAI_KEY".to_owned(), KEY.to_owned())],
        )?;

        for (servers, code, said) in [
            (&["--mcp-server", "docs"][..], 0, "DOCS SAY nonce-5b1c"),
            (&[], 0, "NO LOOKUP OFFERED"),
            (&["--mcp-server", "gone"], 10, "agentmux_gone"),
        ] {
            let ask = [&delegate(settings)[..], servers, &["Look it up."]].concat();
            let id = agentmux.start(&checkout, &ask).await?;
            let wait = ["wait", &id, "--turn", "1", "--timeout", "60s"];
            let waited = agentmux.run(&checkout, &wait).await?;
            verify_that!(waited.code, some(eq(code)))
                .with_failure_message(|| format!("{servers:?}: {waited:?}"))?;
            verify_that!(waited.stdout, contains_substring(said))?;
        }
    }
    Ok(())
}

/// A Codex turn whose CLI dies in the middle of it, over the app-server and with `codex exec`
/// alike, is resumed; see [`lifecycle::die_mid_turn`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_turn_that_dies_is_resumed() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let gate = Gate::default();
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), gate.clone())?;
        lifecycle::die_mid_turn(&agentmux, &endpoint, &gate, &checkout, &delegate(settings))
            .await?;
    }
    Ok(())
}

/// A Codex consultation, over the app-server and with `codex exec` alike, continues in a fresh
/// one that reads its transcript; see [`lifecycle::continue_fresh`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_consultation_continues_in_a_fresh_one() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), Gate::default())?;
        lifecycle::continue_fresh(&agentmux, &endpoint, &checkout, &delegate(settings), mode)
            .await?;
    }
    Ok(())
}

/// A Codex consultation, over the app-server and with `codex exec` alike, runs the follow-ups
/// queued on it; see [`lifecycle::queue_follow_ups`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_consultation_runs_its_queued_follow_ups() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let gate = Gate::default();
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), gate.clone())?;
        lifecycle::queue_follow_ups(
            &agentmux,
            &endpoint,
            &gate,
            &checkout,
            &delegate(settings),
            mode,
        )
        .await?;
    }
    Ok(())
}

/// A Codex consultation, over the app-server and with `codex exec` alike, runs through `agentmux
/// mcp`; see [`lifecycle::over_mcp`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_consultation_runs_over_mcp() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), Gate::default())?;
        lifecycle::over_mcp(&agentmux, &endpoint, &checkout, &delegate(settings), mode).await?;
    }
    Ok(())
}

/// A chat with Codex, over the app-server and with `codex exec` alike, answers what is typed into
/// it; see [`lifecycle::chat`].
#[cfg(feature = "chat")]
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_chat_with_codex_answers_in_the_terminal() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode) in [("app-server", "app_server"), ("exec", "exec")] {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), Gate::default())?;
        lifecycle::chat(
            &agentmux,
            &endpoint,
            &checkout,
            &[
                "--codex-launch",
                launch,
                "chat",
                "--delegate",
                "codex",
                "--model",
                "scripted-model",
                "--account",
                "mock",
            ],
            mode,
        )
        .await?;
    }
    Ok(())
}

/// A child agent Codex starts shows in the transcript over the app-server and with `codex exec`
/// alike; see [`lifecycle::have_a_child_agent_work`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_child_agent_shows_in_the_transcript() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let dir = root.path().join(mode);
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(&checkout).or_fail()?;
        let endpoint = having_a_child()?;
        let agentmux = reaching(&dir, &endpoint.address)?;
        lifecycle::have_a_child_agent_work(&agentmux, &checkout, &delegate(settings), mode).await?;
    }
    Ok(())
}

/// A Codex turn over the app-server is steered and one with `codex exec` refuses a steer, and a
/// turn on either is cancelled; see [`lifecycle::steer_and_cancel`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Codex installed; CI's codex job runs it"]
async fn a_codex_turn_is_steered_and_cancelled() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (settings, mode, steering) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {mode}");
        let gate = Gate::default();
        let (agentmux, endpoint, checkout) = harness(&root.path().join(mode), gate.clone())?;
        lifecycle::steer_and_cancel(
            &agentmux,
            &endpoint,
            &gate,
            &checkout,
            &delegate(settings),
            mode,
            steering,
        )
        .await?;
    }
    Ok(())
}
