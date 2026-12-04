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
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use googletest::prelude::*;
use indoc::formatdoc;
use serde_json::{Value, json};

use scripted::cli::Agentmux;
use scripted::conversation::{self, Heard, Message, Role};
use scripted::lifecycle;
use scripted::{Endpoint, Reply, Request, TURN_WAIT, printed, real_executable, shell_quoted};

/// The model the consultation asks for, and the route agy sends its turn to, which drops the
/// effort agentmux selects separately.
const MODEL: &str = "gemini-4-carbon-low";
const MODEL_ROUTE: &str = "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse";

/// What the scripted endpoint saw, in order, but for agy's title requests.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// The question, answered with a call to `run_command`.
    Question,
    /// The command's result, answered with the final reply.
    CommandResult(String),
    /// A request the script did not expect, on any route, answered with an error.
    Unexpected(String),
}

/// A scripted Gemini endpoint that answers the question with one `run_command` call of
/// `command`, and the command's result with `reply`.
fn gemini(command: &str, reply: &str) -> Result<Endpoint<Seen>> {
    let (command, reply) = (command.to_owned(), reply.to_owned());
    Endpoint::serve(
        move |request| {
            let Request {
                method, path, body, ..
            } = request;
            let (step, parts) = if method == "POST" && path == MODEL_ROUTE {
                let (step, parts) = script(body, &command, &reply);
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
fn script(body: &Value, command: &str, reply: &str) -> (Seen, Option<Value>) {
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
        .filter(|response| response.get("name").and_then(Value::as_str) == Some("run_command"));
    if let Some(result) = result {
        let output = result
            .pointer("/response/output")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return (Seen::CommandResult(output), Some(json!([{"text": reply}])));
    }
    let offers_command = body
        .pointer("/tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("functionDeclarations").and_then(Value::as_array))
        .flatten()
        .any(|declaration| declaration.get("name").and_then(Value::as_str) == Some("run_command"));
    if offers_command && last.to_string().contains(command) {
        let call = json!({"functionCall": {"name": "run_command", "args": {
            "CommandLine": command,
            "toolSummary": "Run the probe",
            "WaitMsBeforeAsync": 5000,
        }}});
        return (Seen::Question, Some(json!([call])));
    }
    (Seen::Unexpected(last.to_string()), None)
}

/// A directory holding an `agy` that runs the real one against `endpoint` with a dummy key.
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

/// The user and model messages a Gemini request shows the model, in order.
fn messages(body: &Value) -> Vec<Message> {
    body.pointer("/contents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|content| {
            let role = match content.get("role").and_then(Value::as_str) {
                Some("user") => Role::User,
                Some("model") => Role::Assistant,
                _ => return None,
            };
            let text = content
                .get("parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect();
            Some((role, text))
        })
        .collect()
}

/// A scripted Gemini endpoint that holds [`conversation`] with agy.
fn conversing() -> Result<Endpoint<Heard>> {
    Endpoint::serve(
        |request| {
            let Request {
                method, path, body, ..
            } = request;
            if method == "POST" && path == MODEL_ROUTE {
                let (heard, text) = conversation::answer(&messages(body));
                let reply = text.map_or(Reply::Refused, |text| {
                    Reply::Events(gemini_events(&json!([{ "text": text }])))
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
/// machine file's `[agy.defaults] launch` or its default, against a scripted endpoint that answers
/// the question with `command` and the command's result with `reply`.
///
/// Everything it writes besides the checkout is under `root`: agy's home, whose settings use the
/// Gemini API and ask before a write to `target/`, as a user's often do, the wrapper, the machine
/// file and the store.
async fn consult(
    root: &Path,
    launch: Option<&str>,
    sandbox: SandboxMode,
    checkout: &Path,
    command: &str,
    reply: &str,
) -> Result<Consulted> {
    let gemini = gemini(command, reply)?;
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
        .map(|launch| format!("[agy.defaults]\nlaunch = \"{launch}\"\n\n"))
        .unwrap_or_default();
    let machine = root.join("agentmux.toml");
    std::fs::write(
        &machine,
        format!("{defaults}[agy.limits]\nmax_sandbox = \"danger_full_access\"\n"),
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
        question: command.to_owned(),
        cwd: checkout.to_path_buf(),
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
            matches_pattern!(Seen::CommandResult(predicate(|output: &String| printed(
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
                    matches_pattern!(Seen::CommandResult(predicate(|output: &String| printed(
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

/// An agy consultation, over ACP and headless alike, runs through the commands of its life through the `agentmux` binary; see
/// [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs agy installed; CI's agy job runs it"]
async fn an_agy_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").or_fail()?).or_fail()?;
    for (launch, mode) in [("acp", "app_server"), ("headless", "exec")] {
        let dir = root.path().join(launch);
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(&checkout).or_fail()?;
        let endpoint = conversing()?;
        let agentmux = Agentmux::new(
            &dir,
            &format!("[agy.defaults]\nlaunch = \"{launch}\"\n"),
            &wrapper_dir(&dir, &endpoint.address)?,
            [],
        )?;
        let settings = dir.join("home/.gemini/antigravity-cli");
        std::fs::create_dir_all(&settings).or_fail()?;
        std::fs::write(
            settings.join("settings.json"),
            r#"{"modelProvider":"gemini"}"#,
        )
        .or_fail()?;

        lifecycle::run_through_the_commands(
            &agentmux,
            &endpoint,
            &checkout,
            &[
                "--delegate",
                "agy",
                "--model",
                MODEL,
                "--sandbox",
                "read-only",
                "--ignore-user-config=false",
            ],
            mode,
        )
        .await
        .with_failure_message(|| launch.to_owned())?;
    }
    Ok(())
}
