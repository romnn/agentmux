//! Asking a delegate's CLI for its models, through scripts that stand in for the CLIs.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use agentmux::delegate::{AccountAlias, Vendor};
use agentmux::models::{Listing, ModelCatalog};
use agentmux::run::RunStore;
use agentmux::testing::ScriptedLauncher;
use googletest::prelude::*;

/// A machine with its own home, on whose `PATH` the CLIs a test writes come first.
struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new(config: &str) -> Result<Self> {
        let dir = tempfile::tempdir().or_fail()?;
        for name in ["home", "bin", "project"] {
            std::fs::create_dir(dir.path().join(name)).or_fail()?;
        }
        agentmux::testing::write_config_file(dir.path().join("home/agentmux.toml"), config)
            .or_fail()?;
        Ok(Self { dir })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn cli(&self, name: &str, script: &str) -> Result<()> {
        let path = self.path("bin").join(name);
        std::fs::write(&path, ["#!/bin/sh", script].join("\n")).or_fail()?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).or_fail()
    }

    fn models(&self, vendor: Vendor, account: Option<&str>) -> Result<ModelCatalog> {
        let env = BTreeMap::from([
            (
                "PATH".to_owned(),
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            ),
            ("HOME".to_owned(), self.path("home").display().to_string()),
            ("TEAM_KEY".to_owned(), "the-team-key".to_owned()),
        ]);
        let launcher = Arc::new(ScriptedLauncher::new([]));
        let store = RunStore::open(self.path("state"), launcher, env).or_fail()?;
        let account = account.map(AccountAlias::parse).transpose().or_fail()?;
        store
            .models(vendor, account.as_ref(), &self.path("project"))
            .or_fail()
    }
}

fn unavailable(catalog: &ModelCatalog) -> &str {
    match &catalog.listing {
        Listing::Unavailable { reason } => reason,
        Listing::Listed { .. } => "it was listed",
    }
}

/// Codex is asked over its app-server, with the key of the account it is asked for.
#[gtest]
fn codex_lists_the_models_of_the_account_asked_for() -> Result<()> {
    let machine = Machine::new(indoc::indoc! {r#"
        [codex.defaults]
        ignore_user_config = true

        [accounts.codex.team]
        api_key_env = "TEAM_KEY"
        billing = "api"

        [accounts.codex.gateway]
        base_url = "https://gateway.example/v1"
        api_key_env = "TEAM_KEY"
        billing = "api"
    "#})?;
    machine.cli(
        "codex",
        indoc::indoc! {r#"
            env > "$HOME/codex-env"
            echo "$*" > "$HOME/codex-args"
            while IFS= read -r line; do
              case "$line" in
                *'"initialize"'*) printf '{"id":1,"result":{}}\n{"method":"warning","params":{}}\n';;
                *'"model/list"'*) printf '{"id":2,"result":{"data":[{"id":"m","model":"gpt-6","displayName":"GPT-6","description":"","hidden":false,"isDefault":true,"defaultReasoningEffort":"low","supportedReasoningEfforts":[{"reasoningEffort":"low","description":""},{"reasoningEffort":"high","description":""}]}],"nextCursor":null}}\n';;
              esac
            done
        "#},
    )?;

    let catalog = machine.models(Vendor::Codex, Some("team"))?;
    assert_that!(
        serde_json::to_value(&catalog).or_fail()?,
        eq(&serde_json::json!({
            "vendor": "codex", "account": "team", "state": "listed",
            "models": [{"model": "gpt-6", "name": "GPT-6", "efforts": ["low", "high"]}],
        }))
    );
    let env = std::fs::read_to_string(machine.path("home/codex-env")).or_fail()?;
    assert_that!(env, contains_substring("=the-team-key"));

    // A consultation that ignores the user's configuration runs on Codex's own provider, whatever
    // provider that configuration names.
    machine.models(Vendor::Codex, None)?;
    assert_that!(
        std::fs::read_to_string(machine.path("home/codex-args")).or_fail()?,
        contains_substring(r#"model_provider="openai""#)
    );

    // The CLI's own list says nothing about an endpoint of the account's own.
    assert_that!(
        unavailable(&machine.models(Vendor::Codex, Some("gateway"))?),
        contains_substring("names its own endpoint")
    );
    Ok(())
}

/// opencode is asked in a home of its own, as a consultation runs it, and a provider the machine
/// file defines offers what the file declares, since a launch refuses its other models.
#[gtest]
fn opencode_lists_what_a_consultation_could_run() -> Result<()> {
    let machine = Machine::new(indoc::indoc! {r#"
        [opencode.providers.kimi]
        base_url = "http://127.0.0.1:9/v1"

        [opencode.providers.kimi.models.k3]
        context = 1000
        efforts = ["low", "high"]

        [opencode.providers.keyed]
        base_url = "https://models.example/v1"
        api_key_env = "UNSET_KEY"
        billing = "api"

        [opencode.providers.keyed.models.big]
        context = 1000
    "#})?;
    machine.cli(
        "opencode",
        indoc::indoc! {r#"
            [ "$HOME" = "$(dirname "$0")/../home" ] && exit 9
            [ "$2" = --standalone ] && printf 'kimi/undeclared\nollama/qwen:9b\n'
        "#},
    )?;

    let mut catalog = machine.models(Vendor::Opencode, None)?;
    let parts = |catalog: &ModelCatalog| -> Result<_> {
        let listing = serde_json::to_value(&catalog.listing).or_fail()?;
        let part = |name: &str| listing.get(name).cloned().unwrap_or_default();
        Ok((part("models"), part("missing").to_string()))
    };
    let (models, missing) = parts(&catalog)?;
    assert_that!(
        models,
        eq(&serde_json::json!([
            {"model": "kimi/k3", "efforts": ["low", "high"]},
            {"model": "ollama/qwen:9b"},
        ]))
    );
    // A launch on this provider would be refused for the same reason.
    assert_that!(missing, contains_substring("reads its key from $UNSET_KEY"));

    catalog.retain_matching("QWEN");
    let (models, _) = parts(&catalog)?;
    assert_that!(
        models,
        eq(&serde_json::json!([{"model": "ollama/qwen:9b"}]))
    );

    // What the machine file declares does not depend on what opencode finds.
    machine.cli("opencode", "exit 0\n")?;
    let (models, missing) = parts(&machine.models(Vendor::Opencode, None)?)?;
    assert_that!(
        models,
        eq(&serde_json::json!([{"model": "kimi/k3", "efforts": ["low", "high"]}]))
    );
    assert_that!(missing, contains_substring("ask again"));
    Ok(())
}

/// A CLI that is missing, fails or ends without an answer is reported as one that could not be
/// asked, with what it said, and never as one without models.
#[gtest]
fn a_cli_that_cannot_be_asked_is_not_one_without_models() -> Result<()> {
    let machine = Machine::new("")?;
    assert_that!(
        unavailable(&machine.models(Vendor::Codex, None)?),
        contains_substring("cannot run `codex`")
    );

    machine.cli("codex", "echo 'not logged in' >&2; exit 3\n")?;
    assert_that!(
        unavailable(&machine.models(Vendor::Codex, None)?),
        eq("`codex` failed: not logged in")
    );

    machine.cli("codex", "exit 0\n")?;
    assert_that!(
        unavailable(&machine.models(Vendor::Codex, None)?),
        contains_substring("ended without listing its models")
    );

    machine.cli("opencode", "exit 0\n")?;
    assert_that!(
        unavailable(&machine.models(Vendor::Opencode, None)?),
        contains_substring("ask again")
    );
    Ok(())
}
