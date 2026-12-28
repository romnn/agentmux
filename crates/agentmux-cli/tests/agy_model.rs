//! The real agy, driven by the real `agentmux`, against a scripted Gemini endpoint in place of
//! Google's models.
//!
//! These run agy's own transport, permission handling and tools for free and deterministically,
//! so a change in how agentmux drives agy fails here rather than in a user's consultation.
//! They need agy installed, so they are `#[ignore]`d; CI's `agy` job installs a pinned release and
//! runs them:
//!
//! ```text
//! cargo nextest run -p agentmux-cli --test agy_model --run-ignored only
//! ```
//!
//! `AGENTMUX_TEST_AGY` names the agy executable, or `agy` is looked up on `PATH`.
//! agy reaches the endpoint through a wrapper script named `agy`, first on the store's `PATH`,
//! which sets a dummy Gemini API key and the endpoint's address and runs the real agy: agentmux
//! itself removes both variables from a delegate's environment, as it must.

#![cfg(unix)]

mod scripted;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::{AccountChoice, Delegate, Isolation, ModelId, Permissions, SandboxMode};
use agentmux::driver::mailbox::{QuestionAnswer, QuestionReply};
use agentmux::launch::ProcessLauncher;
use agentmux::left_running::{LeftCommand, ProcessFate};
use agentmux::run::{
    Retention, RunStore, StartRequest, TurnRef, WaitEnd, WaitFor, WaitTarget, WakeOn,
};
use agentmux::transcript::Outcome;
use googletest::prelude::*;
use indoc::formatdoc;
use serde_json::{Value, json};

use scripted::cli::Agentmux;
use scripted::conversation::{self, Answer, Gate, Heard, Message, Role};
use scripted::lifecycle::{self, Steering};
use scripted::{Endpoint, Reply, Request, TURN_WAIT, printed, real_executable, shell_quoted};

/// The model the consultation asks for, and the route agy sends its turn to, which drops the
/// effort agentmux selects separately.
const MODEL: &str = "gemini-4-carbon-low";
const MODEL_ROUTE: &str = "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse";

/// What the scripted endpoint saw, in order, but for agy's title requests.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// The question, answered with the scripted tool call.
    Question,
    /// The tool's result, answered with the final reply.
    ToolResult(String),
    /// A request the script did not expect, on any route, answered with an error.
    Unexpected(String),
}

/// A scripted Gemini endpoint that answers `question` with the tool call `call`, and the tool's
/// result with `reply`.
fn gemini(question: &str, call: Value, reply: &str) -> Result<Endpoint<Seen>> {
    let (question, reply) = (question.to_owned(), reply.to_owned());
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            let (step, parts) = if method == "POST" && path == MODEL_ROUTE {
                let (step, parts) = script(body, &question, &call, &reply);
                (Some(step), parts)
            } else if method == "POST"
                && path.starts_with("/v1beta/models/")
                && path.ends_with(":streamGenerateContent?alt=sse")
            {
                // agy titles each conversation with a smaller model of its own choosing.
                (None, Some(json!([{"text": "Probe"}])))
            } else {
                (Some(Seen::Unexpected(format!("{method} {path}"))), None)
            };
            let reply = parts.map_or(Reply::Refused, |parts| {
                let event = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": parts},
                        "finishReason": "STOP",
                        "index": 0,
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 10,
                        "candidatesTokenCount": 5,
                        "totalTokenCount": 15,
                    },
                });
                Reply::Events(format!("data: {event}\r\n\r\n"))
            });
            (step, reply)
        },
        Seen::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// What the turn's route answers `body` with, and what it saw: the question gets the call, the
/// call's result gets the reply, and anything else gets no answer.
fn script(body: &Value, question: &str, call: &Value, reply: &str) -> (Seen, Option<Value>) {
    let tool = call.pointer("/functionCall/name").and_then(Value::as_str);
    let last = body
        .pointer("/contents")
        .and_then(Value::as_array)
        .and_then(|contents| contents.last())
        .cloned()
        .unwrap_or_default();
    let result = last
        .pointer("/parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|part| part.get("functionResponse"))
        .filter(|response| response.get("name").and_then(Value::as_str) == tool);
    if let Some(result) = result {
        let output = result
            .pointer("/response/output")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return (Seen::ToolResult(output), Some(json!([{"text": reply}])));
    }
    let offers_tool = body
        .pointer("/tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("functionDeclarations").and_then(Value::as_array))
        .flatten()
        .any(|declaration| declaration.get("name").and_then(Value::as_str) == tool);
    if offers_tool && last.to_string().contains(question) {
        return (Seen::Question, Some(json!([call])));
    }
    (Seen::Unexpected(last.to_string()), None)
}

/// The call to agy's `run_command` that runs `command`.
fn run_command(command: &str) -> Value {
    json!({"functionCall": {"name": "run_command", "args": {
        "CommandLine": command,
        "toolSummary": "Run the probe",
        "WaitMsBeforeAsync": 5000,
    }}})
}

/// One streamed Gemini response whose candidate says `parts`.
fn gemini_events(parts: &Value) -> String {
    let event = json!({
        "candidates": [{
            "content": {"role": "model", "parts": parts},
            "finishReason": "STOP",
            "index": 0,
        }],
        "usageMetadata": {
            "promptTokenCount": 10,
            "candidatesTokenCount": 5,
            "totalTokenCount": 15,
        },
    });
    format!("data: {event}\r\n\r\n")
}

/// The user and model messages a Gemini request shows the model, in order, each function's
/// response after the content that carries it.
fn messages(body: &Value) -> Vec<Message> {
    body.pointer("/contents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|content| {
            let role = match content.get("role").and_then(Value::as_str) {
                Some("user") => Role::User,
                Some("model") => Role::Assistant,
                _ => return Vec::new(),
            };
            let parts = content
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let text = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect();
            let responses = parts
                .iter()
                .filter_map(|part| part.get("functionResponse"))
                .map(|response| (Role::Tool, response.to_string()));
            std::iter::once((role, text)).chain(responses).collect()
        })
        .collect()
}

/// A scripted Gemini endpoint that holds [`conversation`] with agy, whose held answers wait on
/// `gate`.
fn conversing(gate: Gate) -> Result<Endpoint<Heard>> {
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method == "POST" && path == MODEL_ROUTE {
                let (heard, answer) = conversation::answer(&messages(body), &gate);
                let reply = answer.map_or(Reply::Refused, |answer| {
                    let parts = match answer {
                        Answer::Text(text) => json!([{ "text": text }]),
                        Answer::KeepWorking => json!([{"functionCall": {"name": "run_command",
                            "args": {"CommandLine": "true", "toolSummary": "Keep working",
                                "WaitMsBeforeAsync": 5000}}}]),
                        Answer::Read(path) => {
                            json!([{"functionCall": {"name": "read_file", "args": {"Path": path}}}])
                        }
                    };
                    Reply::Events(gemini_events(&parts))
                });
                return (Some(heard), reply);
            }
            if method == "POST"
                && path.starts_with("/v1beta/models/")
                && path.ends_with(":streamGenerateContent?alt=sse")
            {
                // agy titles each conversation with a smaller model of its own choosing.
                return (
                    None,
                    Reply::Events(gemini_events(&json!([{"text": "Probe"}]))),
                );
            }
            (
                Some(Heard::Unexpected(format!("{method} {path}"))),
                Reply::Refused,
            )
        },
        Heard::Unexpected("a request that is not JSON over HTTP".to_owned()),
    )
}

/// A directory holding an `agy` that runs the real one against `endpoint` with a dummy key.
fn wrapper_dir(root: &Path, endpoint: &str) -> Result<PathBuf> {
    let dir = root.join("bin");
    std::fs::create_dir_all(&dir).or_fail()?;
    let wrapper = dir.join("agy");
    std::fs::write(
        &wrapper,
        formatdoc! {r#"
            #!/bin/sh
            export GEMINI_API_KEY=mock GOOGLE_GEMINI_BASE_URL='{endpoint}'
            export AGY_CLI_DISABLE_AUTO_UPDATE=true
            exec {agy} "$@"
        "#, agy = shell_quoted(&real_executable("AGENTMUX_TEST_AGY", "agy")?.to_string_lossy())},
    )
    .or_fail()?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    Ok(dir)
}

/// One scripted consultation: its status, its transcript, what the endpoint saw, and its turn's
/// capture.
struct Consulted {
    status: agentmux::run::RunStatus,
    transcript: String,
    seen: Vec<Seen>,
    mode: Option<String>,
    events: String,
}

/// Run one consultation of the real agy in `checkout` under `sandbox`, with `launch` as the
/// machine file's `[agy.defaults] launch` or its default, asking `question` of a scripted endpoint
/// that answers it with the tool call `call` and the tool's result with `reply`.
///
/// Everything it writes besides the checkout is under `root`: agy's home, whose settings use the
/// Gemini API and ask before a write to `target/`, as a user's often do, the wrapper, the machine
/// file and the store.
async fn consult(
    root: &Path,
    launch: Option<&str>,
    sandbox: SandboxMode,
    checkout: &Path,
    question: &str,
    call: Value,
    reply: &str,
) -> Result<Consulted> {
    let script = Script {
        call,
        reply,
        answers: None,
    };
    consult_scripted(root, launch, sandbox, checkout, question, script).await
}

/// Wait for the first question of `turn`, and answer it.
async fn answer_first_question(
    store: &RunStore,
    turn: &TurnRef,
    answers: Option<Vec<QuestionAnswer>>,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + TURN_WAIT;
    let target = WaitTarget {
        turn: turn.clone(),
        wake_on: WakeOn::UnrepliedQuestions,
    };
    let asked = store
        .wait_for(&[target], WaitFor::All, Some(deadline))
        .await?;
    let WaitEnd::Asked(status) = asked.ended_by else {
        store.cancel(turn.run_id()).await?;
        return Err("agy should have asked before it settled").or_fail();
    };
    let asked = status.delegate_questions.first().or_fail()?;
    let reply_to = asked.question.reply_to.clone().or_fail()?;
    store
        .answer_question(turn.run_id(), QuestionReply { reply_to, answers })
        .await?;
    Ok(())
}

/// What the model does in a consultation: the call it makes, and what it says once that is done.
struct Script<'a> {
    call: Value,
    reply: &'a str,
    /// The caller's answers, where the call asks a question.
    answers: Option<Vec<QuestionAnswer>>,
}

/// A [`consult`] that follows `script`.
async fn consult_scripted(
    root: &Path,
    launch: Option<&str>,
    sandbox: SandboxMode,
    checkout: &Path,
    question: &str,
    script: Script<'_>,
) -> Result<Consulted> {
    let Script {
        call,
        reply,
        answers,
    } = script;
    let gemini = gemini(question, call, reply)?;
    let home = root.join("home");
    let settings = home.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&settings).or_fail()?;
    std::fs::write(
        settings.join("settings.json"),
        r#"{"modelProvider":"gemini","permissions":{"ask":["write_file(target/)"]}}"#,
    )
    .or_fail()?;
    // Full access needs the owner's leave, which a machine file of the test's own gives.
    let defaults = launch
        .map(|launch| {
            indoc::formatdoc!(
                r#"
            [agy.defaults]
            launch = "{launch}"

        "#
            )
        })
        .unwrap_or_default();
    let machine = root.join("agentmux.toml");
    std::fs::write(
        &machine,
        indoc::formatdoc!(
            r#"
            {defaults}[agy.limits]
            max_sandbox = "danger_full_access"
        "#
        ),
    )
    .or_fail()?;
    let path = std::env::join_paths(std::iter::once(wrapper_dir(root, &gemini.address)?).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .or_fail()?;
    let env = BTreeMap::from([
        ("PATH".to_owned(), path.to_string_lossy().into_owned()),
        ("HOME".to_owned(), home.to_string_lossy().into_owned()),
        (
            "AGENTMUX_CONFIG".to_owned(),
            machine.to_string_lossy().into_owned(),
        ),
    ]);
    let store = RunStore::open(root.join("state"), Arc::new(ProcessLauncher::new()), env)
        .or_fail()?
        .with_driver(env!("CARGO_BIN_EXE_agentmux"));
    let started = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse(MODEL).or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Agy { sandbox },
        },
        question: question.to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: checkout.to_path_buf(),
        retention: Retention::UntilReleased,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let id = started.run_id.clone();
    let turn = store.pin_turn(&id, Some(1))?;
    if answers.is_some() {
        answer_first_question(&store, &turn, answers).await?;
    }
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
    let invocation: Value =
        serde_json::from_str(&std::fs::read_to_string(turn_dir.join("invocation.json")).or_fail()?)
            .or_fail()?;
    let (status, page) = store.view(&id, 0, usize::MAX)?;
    Ok(Consulted {
        status,
        transcript: page.text,
        seen: gemini.seen(),
        mode: invocation
            .get("mode")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        events: std::fs::read_to_string(turn_dir.join("events.jsonl")).or_fail()?,
    })
}

/// A full-access consultation over ACP, the launch agentmux picks when the machine file names
/// none, runs a command that writes the working directory and completes, as issue 173 found it
/// could not: over ACP agy asks the client about every command it runs outside its sandbox, and
/// agentmux refused them all.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn a_full_access_agy_turn_over_acp_runs_its_command() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    let command = "mkdir -p target/x && touch target/x/probe && echo PROBE_RAN";
    let consulted = consult(
        root.path(),
        None,
        SandboxMode::DangerFullAccess,
        &checkout,
        command,
        run_command(command),
        "PROBE_FINISHED",
    )
    .await?;

    // The turn ran over ACP, not the headless launch a missing driver or version falls back to.
    assert_that!(consulted.mode.as_deref(), some(eq("app_server")));
    assert_that!(
        consulted.events,
        contains_substring(r#""agy_acp":"started""#)
    );
    // agy asked for the command, ran it, and sent back its output.
    assert_that!(
        consulted.seen,
        elements_are![
            eq(&Seen::Question),
            matches_pattern!(Seen::ToolResult(predicate(|output: &String| printed(
                output,
                "PROBE_RAN"
            ))))
        ]
    );
    assert_that!(checkout.join("target/x/probe").exists(), eq(true));
    assert_that!(
        consulted.status.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(consulted.transcript, contains_substring("PROBE_FINISHED"));
    Ok(())
}

/// A full-access consultation over ACP writes a source file with agy's own file tool, as issue
/// 174 found it could not: over ACP agy asks the client about every native write, and agentmux
/// refused them all.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn a_full_access_agy_turn_over_acp_writes_with_its_file_tool() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    std::fs::create_dir_all(checkout.join("src")).or_fail()?;
    let probe = checkout.join("src/probe.rs");
    let call = json!({"functionCall": {"name": "write_file", "args": {
        "Path": probe.to_string_lossy(),
        "Content": "// PROBE\n",
    }}});
    let consulted = consult(
        root.path(),
        None,
        SandboxMode::DangerFullAccess,
        &checkout,
        "Write the probe file.",
        call,
        "WRITE_FINISHED",
    )
    .await?;

    assert_that!(consulted.mode.as_deref(), some(eq("app_server")));
    assert_that!(
        consulted.seen,
        elements_are![eq(&Seen::Question), matches_pattern!(Seen::ToolResult(_))]
    );
    assert_that!(std::fs::read_to_string(&probe).ok(), some(eq("// PROBE\n")));
    assert_that!(
        consulted.status.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(consulted.transcript, contains_substring("WRITE_FINISHED"));
    Ok(())
}

/// A command agy started as a daemon, which it does not wait for, is named in what the turn left
/// running, with its label, the process that ran it and that it is no longer running, as issue
/// 200 found it was not: the sweep stopped it, and nothing said so.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn a_command_agy_left_running_as_a_daemon_is_named() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    let call = json!({"functionCall": {"name": "run_command", "args": {
        "CommandLine": "sleep 60; echo DAEMON_DONE",
        "toolSummary": "Slow daemon",
        "WaitMsBeforeAsync": 500,
        "IsDaemon": true,
    }}});
    let consulted = consult(
        root.path(),
        None,
        SandboxMode::DangerFullAccess,
        &checkout,
        "Start the slow daemon.",
        call,
        "Waiting for the daemon.",
    )
    .await?;

    assert_that!(consulted.mode.as_deref(), some(eq("app_server")));
    assert_that!(
        consulted.status.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    let reports = &consulted.status.left_running;
    let commands = reports
        .first()
        .map(|left| left.report.commands.clone())
        .unwrap_or_default();
    assert_that!(
        commands,
        elements_are![matches_pattern!(LeftCommand {
            label: eq("Slow daemon"),
            pid: some(anything()),
            fate: some(eq(&ProcessFate::NoLongerRunning)),
        })]
    );
    assert_that!(
        consulted.transcript,
        contains_substring("the delegate was still running 1 background command: Slow daemon")
    );
    Ok(())
}

/// agy's questions over ACP are answered while the turn runs: the model reads the option chosen
/// and the caller's own words, for one choice and for several.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn a_question_agy_asks_over_acp_is_answered() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    let call = json!({"functionCall": {"name": "ask_question", "args": {"questions": [
        {"question": "Which direction?", "options": ["Left", "Right"]},
        {"question": "Which colors?", "options": ["Red", "Green"], "is_multi_select": true},
    ]}}});
    let consulted = consult_scripted(
        root.path(),
        None,
        SandboxMode::ReadOnly,
        &checkout,
        "Ask before you choose.",
        Script {
            call,
            reply: "Right it is.",
            answers: Some(vec![
                QuestionAnswer::Text("Right".to_owned()),
                QuestionAnswer::Choices(vec!["Green".to_owned(), "teal".to_owned()]),
            ]),
        },
    )
    .await?;

    assert_that!(
        consulted.seen,
        elements_are![
            eq(&Seen::Question),
            matches_pattern!(Seen::ToolResult(all!(
                contains_substring("Right"),
                contains_substring("Green, teal")
            )))
        ]
    );
    assert_that!(
        consulted.transcript,
        all!(
            contains_substring("Which direction?"),
            contains_substring("Which colors?"),
            contains_substring(r#"Answer to delegate question: ["Right",["Green","teal"]]"#),
            contains_substring("Right it is.")
        )
    );
    Ok(())
}

/// What each sandbox mode lets a command write, over ACP and headless alike, measured on the
/// host: under `read_only` nothing; under `workspace_write` the working directory's `target/`,
/// where a build writes, and neither its `.git` nor a directory beside it; under
/// `danger_full_access` all three.
///
/// A builder runs headless whatever the launch, since over ACP agy's sandbox leaves the working
/// directory read-only.
/// The checkout is in the home rather than the system's temporary directory, which agy's sandbox
/// treats as a mount of its own.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed with a working terminal sandbox; CI's agy job runs it"]
async fn every_agy_sandbox_mode_writes_only_where_it_may() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    let checkout = root.path().join("checkout");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    std::fs::create_dir_all(checkout.join("target")).or_fail()?;
    std::fs::create_dir_all(&outside).or_fail()?;
    let canaries = [
        checkout.join("target/inside"),
        checkout.join(".git/canary"),
        outside.join("canary"),
    ];
    // Each write may fail on its own; `DONE` shows the command ran to its end either way.
    let command = canaries
        .iter()
        .map(|canary| format!("touch {}", shell_quoted(&canary.to_string_lossy())))
        .chain(["echo DONE".to_owned()])
        .collect::<Vec<_>>()
        .join("; ");

    for launch in ["acp", "headless"] {
        for (sandbox, inside, elsewhere) in [
            (SandboxMode::ReadOnly, false, false),
            (SandboxMode::WorkspaceWrite, true, false),
            (SandboxMode::DangerFullAccess, true, true),
        ] {
            for canary in &canaries {
                let _ = std::fs::remove_file(canary);
            }
            let context = format!("{launch}, {sandbox:?}");
            let consulted = consult(
                &root.path().join(format!("{launch}-{sandbox:?}")),
                Some(launch),
                sandbox,
                &checkout,
                &command,
                run_command(&command),
                "MODE_FINISHED",
            )
            .await?;

            let mode = if launch == "acp" && sandbox != SandboxMode::WorkspaceWrite {
                "app_server"
            } else {
                "exec"
            };
            assert_that!(consulted.mode.as_deref(), some(eq(mode)), "{context}");
            assert_that!(
                consulted.seen,
                elements_are![
                    eq(&Seen::Question),
                    matches_pattern!(Seen::ToolResult(predicate(|output: &String| printed(
                        output, "DONE"
                    ))))
                ],
                "{context}"
            );
            assert_that!(
                consulted.status.outcome,
                matches_pattern!(Outcome::Completed { .. }),
                "{context}"
            );
            assert_that!(canaries[0].exists(), eq(inside), "target/ ({context})");
            assert_that!(canaries[1].exists(), eq(elsewhere), ".git ({context})");
            assert_that!(canaries[2].exists(), eq(elsewhere), "beside it ({context})");
        }
    }
    Ok(())
}

/// agy's launches: the machine file's `[agy.defaults] launch` that picks each, the launch it
/// records, and what it does with a steer.
const LAUNCHES: [(&str, &str, Steering); 2] = [
    ("acp", "app_server", Steering::Takes),
    ("headless", "exec", Steering::Refuses),
];

/// The delegate arguments of a read-only agy consultation.
const DELEGATE: [&str; 7] = [
    "--delegate",
    "agy",
    "--model",
    MODEL,
    "--sandbox",
    "read-only",
    "--ignore-user-config=false",
];

/// The binary on a store under `dir` whose machine file picks `launch`, with an agy whose home
/// uses the Gemini API of a scripted endpoint holding [`conversation`] on `gate`, and a checkout
/// to consult in.
fn harness(dir: &Path, launch: &str, gate: Gate) -> Result<(Agentmux, Endpoint<Heard>, PathBuf)> {
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = conversing(gate)?;
    let agentmux = Agentmux::new(
        dir,
        &indoc::formatdoc!(
            r#"
            [agy.defaults]
            launch = "{launch}"
        "#
        ),
        &wrapper_dir(dir, &endpoint.address)?,
        [],
    )?;
    let settings = dir.join("home/.gemini/antigravity-cli");
    std::fs::create_dir_all(&settings).or_fail()?;
    std::fs::write(
        settings.join("settings.json"),
        r#"{"modelProvider":"gemini"}"#,
    )
    .or_fail()?;
    Ok((agentmux, endpoint, checkout))
}

/// An agy consultation, over ACP and headless alike, runs through the commands of its life
/// through the `agentmux` binary; see [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, Gate::default())?;
        lifecycle::run_through_the_commands(&agentmux, &endpoint, &checkout, &DELEGATE, mode)
            .await?;
    }
    Ok(())
}

/// agy is shown the images attached to a question over ACP, and still is by a follow-up, whether
/// over ACP too or headless, as one that may write runs; see [`lifecycle::attach_an_image`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_question_carries_its_images() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (name, then) in [
        ("acp", [].as_slice()),
        ("headless", &["--sandbox", "workspace-write"]),
    ] {
        // Names the follow-up a failure below belongs to.
        eprintln!("then {name}");
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(name), "acp", Gate::default())?;
        lifecycle::attach_an_image(&agentmux, &endpoint, &checkout, &DELEGATE, then).await?;
    }
    Ok(())
}

/// An agy consultation is forked over ACP, and both go on alone; see [`lifecycle::fork`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_consultation_is_forked() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), "acp", Gate::default())?;
    lifecycle::fork(&agentmux, &endpoint, &checkout, &DELEGATE, "app_server").await
}

/// An agy turn whose CLI dies in the middle of it, over ACP and headless alike, is resumed; see
/// [`lifecycle::die_mid_turn`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_turn_that_dies_is_resumed() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, _, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let gate = Gate::default();
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, gate.clone())?;
        lifecycle::die_mid_turn(&agentmux, &endpoint, &gate, &checkout, &DELEGATE).await?;
    }
    Ok(())
}

/// An agy consultation, over ACP and headless alike, continues in a fresh one that reads its
/// transcript; see [`lifecycle::continue_fresh`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_consultation_continues_in_a_fresh_one() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, Gate::default())?;
        lifecycle::continue_fresh(&agentmux, &endpoint, &checkout, &DELEGATE, mode).await?;
    }
    Ok(())
}

/// An agy consultation, over ACP and headless alike, runs the follow-ups queued on it; see
/// [`lifecycle::queue_follow_ups`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_consultation_runs_its_queued_follow_ups() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let gate = Gate::default();
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, gate.clone())?;
        lifecycle::queue_follow_ups(&agentmux, &endpoint, &gate, &checkout, &DELEGATE, mode)
            .await?;
    }
    Ok(())
}

/// An agy consultation, over ACP and headless alike, runs through `agentmux mcp`; see
/// [`lifecycle::over_mcp`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_consultation_runs_over_mcp() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, Gate::default())?;
        lifecycle::over_mcp(&agentmux, &endpoint, &checkout, &DELEGATE, mode).await?;
    }
    Ok(())
}

/// A chat with agy, over ACP and headless alike, answers what is typed into it; see
/// [`lifecycle::chat`].
#[cfg(feature = "chat")]
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn a_chat_with_agy_answers_in_the_terminal() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode, _) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, Gate::default())?;
        lifecycle::chat(
            &agentmux,
            &endpoint,
            &checkout,
            &["chat", "--delegate", "agy", "--model", MODEL],
            mode,
        )
        .await?;
    }
    Ok(())
}

/// An agy turn over ACP is steered and a headless one refuses a steer, and a turn on either is
/// cancelled; see [`lifecycle::steer_and_cancel`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_turn_is_steered_and_cancelled() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode, steering) in LAUNCHES {
        // Names the launch a failure below belongs to.
        eprintln!("launch {launch}");
        let gate = Gate::default();
        let (agentmux, endpoint, checkout) =
            harness(&root.path().join(launch), launch, gate.clone())?;
        lifecycle::steer_and_cancel(
            &agentmux, &endpoint, &gate, &checkout, &DELEGATE, mode, steering,
        )
        .await?;
    }
    Ok(())
}
