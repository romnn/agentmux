//! The real `pi`, driven by the real `agentmux` over its RPC mode, against a scripted
//! OpenAI-compatible endpoint that a provider of the account's agent directory names.
//!
//! These run pi's own RPC loop, tools and model configuration for free and deterministically.
//! They need pi installed, so they are `#[ignore]`d; CI's `pi` job installs a pinned release and
//! runs them:
//!
//! ```text
//! cargo nextest run -p agentmux-cli --test pi_model --run-ignored only
//! ```
//!
//! `AGENTMUX_TEST_PI` names the pi executable, or `pi` is looked up on `PATH`; a wrapper script
//! named `pi`, first on the store's `PATH`, runs it.

#![cfg(unix)]

mod scripted;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::{AccountAlias, AccountChoice, Delegate, Isolation, ModelId, Permissions};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use googletest::prelude::*;
use indoc::formatdoc;
use serde_json::json;

use scripted::chat::{self, PROBE_TEXT, QUESTION, Seen, completions};
use scripted::cli::Agentmux;
use scripted::lifecycle;
use scripted::{TURN_WAIT, real_executable, shell_quoted};

/// A directory holding a `pi` that runs the real one.
fn wrapper_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("bin");
    std::fs::create_dir_all(&dir).or_fail()?;
    let wrapper = dir.join("pi");
    std::fs::write(
        &wrapper,
        formatdoc! {r#"
            #!/bin/sh
            exec {pi} "$@"
        "#, pi = shell_quoted(&real_executable("AGENTMUX_TEST_PI", "pi")?.to_string_lossy())},
    )
    .or_fail()?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    Ok(dir)
}

/// A pi consultation on an account with an agent directory of its own reads a file of its working
/// directory and completes: agentmux points pi at that directory, whose `models.json` names the
/// scripted endpoint, drives the turn over RPC, and folds what the driver captures.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs pi installed; CI's pi job runs it"]
async fn a_pi_turn_on_an_account_directory_reads_its_file() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    std::fs::write(checkout.join("notes.txt"), format!("{PROBE_TEXT}\n")).or_fail()?;
    let endpoint = completions(Path::new("notes.txt"), "PROBE_FINISHED")?;

    // The account's agent directory, whose only provider is the scripted endpoint.
    let agent_dir = root.path().join("pi-agent");
    std::fs::create_dir_all(&agent_dir).or_fail()?;
    let models = json!({"providers": {"scripted": {
        "baseUrl": format!("{}/v1", endpoint.address),
        "api": "openai-completions",
        "apiKey": "scripted-key",
        "models": [{"id": "scripted-model"}],
    }}});
    std::fs::write(agent_dir.join("models.json"), models.to_string()).or_fail()?;
    let machine = root.path().join("agentmux.toml");
    std::fs::write(
        &machine,
        formatdoc! {r#"
            [accounts.pi.mock]
            config_dir = "{dir}"
        "#, dir = agent_dir.display()},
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
            account: AccountChoice::Named(AccountAlias::parse("mock").or_fail()?),
            // A named account's directory is loaded only by a delegate that inherits settings.
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Pi {
                extensions: Some(false),
            },
        },
        question: QUESTION.to_owned(),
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

    // pi offered no tool that writes, asked to read the file, read it, and sent back what it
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

/// A pi consultation on an account with an agent directory of its own runs through the commands of its life through the `agentmux` binary; see
/// [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs pi installed; CI's pi job runs it"]
async fn a_pi_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = chat::conversing()?;
    let agent_dir = root.path().join("pi-agent");
    std::fs::create_dir_all(&agent_dir).or_fail()?;
    let models = json!({"providers": {"scripted": {
        "baseUrl": format!("{}/v1", endpoint.address),
        "api": "openai-completions",
        "apiKey": "scripted-key",
        "models": [{"id": "scripted-model"}],
    }}});
    std::fs::write(agent_dir.join("models.json"), models.to_string()).or_fail()?;
    let agentmux = Agentmux::new(
        root.path(),
        &formatdoc! {r#"
            [accounts.pi.mock]
            config_dir = "{dir}"
        "#, dir = agent_dir.display()},
        &wrapper_dir(root.path())?,
        [],
    )?;
    lifecycle::run_through_the_commands(
        &agentmux,
        &endpoint,
        &checkout,
        &[
            "--delegate",
            "pi",
            "--model",
            "scripted/scripted-model",
            "--account",
            "mock",
            "--ignore-user-config=false",
            "--enable-extensions=false",
        ],
        "app_server",
    )
    .await
}
