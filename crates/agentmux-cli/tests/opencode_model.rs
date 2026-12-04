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
use indoc::formatdoc;

use scripted::chat::{self, PROBE_TEXT, QUESTION, Seen, completions};
use scripted::cli::Agentmux;
use scripted::lifecycle;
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

/// An opencode consultation on a provider of the machine file runs through the commands of its life through the `agentmux` binary; see
/// [`lifecycle::run_through_the_commands`].
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode installed; CI's opencode job runs it"]
async fn an_opencode_consultation_runs_through_the_commands() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let endpoint = chat::conversing()?;
    let agentmux = Agentmux::new(
        root.path(),
        &formatdoc! {r#"
            [opencode.providers.scripted]
            base_url = "{address}/v1"
            models."scripted-model" = {{ context = 65536 }}
        "#, address = endpoint.address},
        &wrapper_dir(root.path())?,
        [],
    )?;
    lifecycle::run_through_the_commands(
        &agentmux,
        &endpoint,
        &checkout,
        &[
            "--delegate",
            "opencode",
            "--model",
            "scripted/scripted-model",
        ],
        "app_server",
    )
    .await
}
