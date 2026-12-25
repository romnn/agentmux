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
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::{AccountChoice, Delegate, ModelId, Permissions};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use serde_json::json;

use scripted::Endpoint;
use scripted::chat::{self, PROBE_TEXT, QUESTION, Seen, completions};
use scripted::cli::Agentmux;
use scripted::conversation::{Gate, Heard};
use scripted::lifecycle::{self, Steering};
use scripted::{TURN_WAIT, real_executable, shell_quoted};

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
    std::fs::write(checkout.join("notes.txt"), format!("{PROBE_TEXT}\n")).or_fail()?;
    let endpoint = completions(Path::new("notes.txt"), "PROBE_FINISHED")?;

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
        question: QUESTION.to_owned(),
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

/// The delegate arguments of an opencode consultation on the scripted provider.
const DELEGATE: [&str; 4] = [
    "--delegate",
    "opencode",
    "--model",
    "scripted/scripted-model",
];

/// The launch an opencode turn records.
const MODE: &str = "app_server";

/// The binary on a store under `dir`, whose machine file names a keyless provider on a scripted
/// endpoint holding [`conversation`] on `gate`, and a checkout to consult in.
fn harness(dir: &Path, gate: Gate) -> Result<(Agentmux, Endpoint<Heard>, PathBuf)> {
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    // What the model reads while it works.
    std::fs::write(checkout.join("notes.txt"), format!("{PROBE_TEXT}\n")).or_fail()?;
    let endpoint = chat::conversing(gate)?;
    let agentmux = Agentmux::new(
        dir,
        &formatdoc! {r#"
            [opencode.providers.scripted]
            base_url = "{address}/v1"
            models."scripted-model" = {{ context = 65536 }}
        "#, address = endpoint.address},
        &wrapper_dir(dir)?,
        [],
    )?;
    Ok((agentmux, endpoint, checkout))
}

/// An opencode consultation on a provider of the machine file runs through the commands of its
/// life through the `agentmux` binary; see [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::run_through_the_commands(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// An opencode consultation is forked, and both go on alone; see [`lifecycle::fork`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_consultation_is_forked() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::fork(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// An opencode turn whose CLI dies in the middle of it is resumed; see [`lifecycle::die_mid_turn`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_turn_that_dies_is_resumed() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = harness(root.path(), gate.clone())?;
    lifecycle::die_mid_turn(&agentmux, &endpoint, &gate, &checkout, &DELEGATE).await
}

/// opencode is shown the images attached to a question; see [`lifecycle::attach_an_image`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_question_carries_its_images() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::attach_an_image(&agentmux, &endpoint, &checkout, &DELEGATE, &[]).await
}

/// An opencode consultation continues in a fresh one that reads its transcript; see
/// [`lifecycle::continue_fresh`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_consultation_continues_in_a_fresh_one() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::continue_fresh(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// An opencode consultation runs the follow-ups queued on it; see
/// [`lifecycle::queue_follow_ups`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_consultation_runs_its_queued_follow_ups() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = harness(root.path(), gate.clone())?;
    lifecycle::queue_follow_ups(&agentmux, &endpoint, &gate, &checkout, &DELEGATE, MODE).await
}

/// An opencode consultation runs through `agentmux mcp`; see [`lifecycle::over_mcp`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_consultation_runs_over_mcp() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::over_mcp(&agentmux, &endpoint, &checkout, &DELEGATE, MODE).await
}

/// A chat with opencode answers what is typed into it; see [`lifecycle::chat`].
#[cfg(feature = "chat")]
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn a_chat_with_opencode_answers_in_the_terminal() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = harness(root.path(), Gate::default())?;
    lifecycle::chat(
        &agentmux,
        &endpoint,
        &checkout,
        &[
            "chat",
            "--delegate",
            "opencode",
            "--model",
            "scripted/scripted-model",
        ],
        MODE,
    )
    .await
}

/// An opencode turn is steered, and another is cancelled; see [`lifecycle::steer_and_cancel`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_turn_is_steered_and_cancelled() -> Result<()> {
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

/// The delegate arguments of a consultation with opencode as an ACP agent of the machine file, on
/// the scripted provider its own configuration names.
const ACP_DELEGATE: [&str; 4] = ["--delegate", "acp", "--model", "oc/scripted/scripted-model"];

/// As [`harness`], with `opencode acp` as an ACP agent, which finds the provider in the user's own
/// opencode configuration.
fn acp_harness(dir: &Path, gate: Gate) -> Result<(Agentmux, Endpoint<Heard>, PathBuf)> {
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    // What the model reads while it works.
    std::fs::write(checkout.join("notes.txt"), format!("{PROBE_TEXT}\n")).or_fail()?;
    let endpoint = chat::conversing(gate)?;
    let config = dir.join("home/.config/opencode");
    std::fs::create_dir_all(&config).or_fail()?;
    let providers = json!({"providers": {"scripted": {
        "package": "@opencode/ai/providers/openai-compatible",
        "settings": {"baseURL": format!("{}/v1", endpoint.address)},
        "models": {"scripted-model": {"limit": {"context": 65_536}}},
    }}});
    std::fs::write(config.join("opencode.json"), providers.to_string()).or_fail()?;
    let agentmux = Agentmux::new(
        dir,
        indoc! {r#"
            [acp_agents.oc]
            command = "opencode"
            args = ["acp"]
        "#},
        &wrapper_dir(dir)?,
        [],
    )?;
    Ok((agentmux, endpoint, checkout))
}

/// A consultation with an ACP agent runs through the commands of its life through the `agentmux`
/// binary; see [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_acp_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = acp_harness(root.path(), Gate::default())?;
    lifecycle::run_through_the_commands(&agentmux, &endpoint, &checkout, &ACP_DELEGATE, MODE).await
}

/// A consultation with an ACP agent continues in a fresh one that reads its transcript, outside the
/// agent's working directory; see [`lifecycle::continue_fresh`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_acp_consultation_continues_in_a_fresh_one() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = acp_harness(root.path(), Gate::default())?;
    lifecycle::continue_fresh(&agentmux, &endpoint, &checkout, &ACP_DELEGATE, MODE).await
}

/// A consultation with an ACP agent runs the follow-ups queued on it; see
/// [`lifecycle::queue_follow_ups`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_acp_consultation_runs_its_queued_follow_ups() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = acp_harness(root.path(), gate.clone())?;
    lifecycle::queue_follow_ups(&agentmux, &endpoint, &gate, &checkout, &ACP_DELEGATE, MODE).await
}

/// A turn of an ACP agent that dies in the middle of it is resumed; see
/// [`lifecycle::die_mid_turn`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_acp_turn_that_dies_is_resumed() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = acp_harness(root.path(), gate.clone())?;
    lifecycle::die_mid_turn(&agentmux, &endpoint, &gate, &checkout, &ACP_DELEGATE).await
}

/// A consultation with an ACP agent runs through `agentmux mcp`; see [`lifecycle::over_mcp`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_acp_consultation_runs_over_mcp() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, endpoint, checkout) = acp_harness(root.path(), Gate::default())?;
    lifecycle::over_mcp(&agentmux, &endpoint, &checkout, &ACP_DELEGATE, MODE).await
}

/// A turn of an ACP agent refuses a steer, and another is cancelled; see
/// [`lifecycle::steer_and_cancel`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_acp_turn_refuses_a_steer_and_is_cancelled() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let gate = Gate::default();
    let (agentmux, endpoint, checkout) = acp_harness(root.path(), gate.clone())?;
    lifecycle::steer_and_cancel(
        &agentmux,
        &endpoint,
        &gate,
        &checkout,
        &ACP_DELEGATE,
        MODE,
        Steering::Refuses,
    )
    .await
}
