//! Asking a delegate's CLI for its models, through scripts that stand in for the CLIs.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use agentmux::delegate::{AccountAlias, Delegate, PermissionOptions, Vendor};
use agentmux::models::ModelCatalog;
use agentmux::run::{Retention, RunStore, StartRequest};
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

    /// A store on this machine, whose environment holds one key too short for agentmux to
    /// redact and one it can.
    fn store(&self) -> Result<RunStore> {
        let env = BTreeMap::from([
            (
                "PATH".to_owned(),
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            ),
            ("HOME".to_owned(), self.path("home").display().to_string()),
            ("TEAM_KEY".to_owned(), "the-team-key".to_owned()),
            (
                "PAID_KEY".to_owned(),
                "a-key-long-enough-to-find".to_owned(),
            ),
        ]);
        let launcher = Arc::new(ScriptedLauncher::new([]));
        Ok(RunStore::open(self.path("state"), launcher, env)
            .or_fail()?
            .with_driver("/opt/agentmux"))
    }

    fn models(&self, vendor: Vendor, account: Option<&str>) -> Result<ModelCatalog> {
        let account = account.map(AccountAlias::parse).transpose().or_fail()?;
        self.store()?
            .models(vendor, account.as_ref(), &self.path("project"))
            .or_fail()
    }

    /// The model `start` launches for a consultation naming `model`, or its refusal.
    fn started(&self, vendor: Vendor, model: &str) -> Result<std::result::Result<String, String>> {
        let started = self.start(vendor, model)?;
        Ok(started.map(|delegate| delegate.model.to_string()))
    }

    /// What `start` launches for a consultation naming `model` and no effort, or its refusal.
    fn start(&self, vendor: Vendor, model: &str) -> Result<std::result::Result<Delegate, String>> {
        let delegate =
            Delegate::from_parts(vendor, model, None, None, PermissionOptions::default())
                .or_fail()?;
        let started = self.store()?.start(&StartRequest {
            delegate,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: self.path("project"),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        });
        Ok(started
            .map(|status| status.delegate)
            .map_err(|refusal| refusal.to_string()))
    }
}

fn listed(catalog: &ModelCatalog) -> Result<serde_json::Value> {
    serde_json::to_value(&catalog.models).or_fail()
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
            "vendor": "codex", "account": "team",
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
        machine.models(Vendor::Codex, Some("gateway"))?.incomplete,
        some(contains_substring("names its own endpoint"))
    );
    Ok(())
}

/// The machine file for the opencode tests: a provider that needs no key, one whose key is not
/// set, one whose key agentmux cannot redact and one whose key it can, with an alias onto each of
/// the first two, an alias onto a model its provider does not declare, and a block.
const OPENCODE_PROVIDERS: &str = indoc::indoc! {r#"
    [models.opencode]
    quick = "local/small"
    review = "keyed/big"
    stray = "local/undeclared"

    [blocked.opencode]
    "found/old" = "quick"

    [opencode.providers.local]
    base_url = "http://127.0.0.1:9/v1"

    [opencode.providers.local.models.small]
    context = 1000
    efforts = ["low", "high"]

    [opencode.providers.keyed]
    base_url = "https://keyed.example/v1"
    api_key_env = "UNSET_KEY"
    billing = "api"

    [opencode.providers.keyed.models.big]
    context = 1000

    [opencode.providers.short]
    base_url = "https://short.example/v1"
    api_key_env = "TEAM_KEY"
    billing = "api"

    [opencode.providers.short.models.mid]
    context = 1000

    [opencode.providers.paid]
    base_url = "https://paid.example/v1"
    api_key_env = "PAID_KEY"
    billing = "api"

    [opencode.providers.paid.models.large]
    context = 1000
"#};

/// opencode is asked in a home of its own, as a consultation runs it, and every name is listed as
/// `start` treats it, whether an alias, a model the machine file declares or one opencode found.
#[gtest]
fn opencode_lists_each_name_as_start_treats_it() -> Result<()> {
    let machine = Machine::new(OPENCODE_PROVIDERS)?;
    machine.cli(
        "opencode",
        indoc::indoc! {r#"
            [ "$HOME" = "$(dirname "$0")/../home" ] && exit 9
            [ "$2" = --standalone ] && printf 'local/undeclared\nfound/tiny\nfound/old\n'
        "#},
    )?;

    let catalog = machine.models(Vendor::Opencode, None)?;
    // opencode may still have been loading a provider when it answered.
    assert_that!(catalog.incomplete, some(contains_substring("ask again")));
    let outcomes: Vec<String> = catalog
        .models
        .iter()
        .map(|listed| {
            let outcome = match (&listed.runs, &listed.refused) {
                (_, Some(_)) => "refused",
                (Some(runs), None) => runs,
                (None, None) => "runs",
            };
            format!("{}: {outcome}", listed.model)
        })
        .collect();
    assert_that!(
        outcomes,
        elements_are![
            eq("quick: local/small"),
            eq("review: refused"),
            eq("stray: refused"),
            eq("keyed/big: refused"),
            eq("local/small: runs"),
            eq("paid/large: runs"),
            eq("short/mid: refused"),
            eq("local/undeclared: refused"),
            eq("found/tiny: runs"),
            eq("found/old: refused"),
        ]
    );
    // An alias is described by the model it runs.
    assert_that!(
        listed(&catalog)?.get(0),
        some(eq(&serde_json::json!(
            {"model": "quick", "runs": "local/small", "efforts": ["low", "high"]}
        )))
    );

    // The list is `start`'s own answer for each name, so the two agree on all of them.
    for listed in &catalog.models {
        let launched = listed.runs.as_ref().unwrap_or(&listed.model);
        let expected = listed.refused.clone().map_or(Ok(launched.clone()), Err);
        expect_that!(
            machine.started(Vendor::Opencode, &listed.model)?,
            eq(&expected),
            "for {}",
            listed.model
        );
    }
    let refusal = |model: &str| {
        let listed = catalog.models.iter().find(|listed| listed.model == model);
        listed.and_then(|listed| listed.refused.clone())
    };
    expect_that!(
        refusal("review"),
        some(contains_substring("reads its key from $UNSET_KEY"))
    );
    expect_that!(
        refusal("stray"),
        some(contains_substring("declares no model `undeclared`"))
    );
    expect_that!(
        refusal("short/mid"),
        some(contains_substring("holds no key"))
    );
    expect_that!(refusal("found/old"), some(contains_substring("is blocked")));
    Ok(())
}

/// What the machine file defines is listed whether or not the CLI can be asked, and the list says
/// that more may be missing.
#[gtest]
fn a_list_without_the_clis_own_models_says_so() -> Result<()> {
    let machine = Machine::new(OPENCODE_PROVIDERS)?;
    machine.cli("opencode", "echo 'no home' >&2; exit 3\n")?;

    let mut catalog = machine.models(Vendor::Opencode, None)?;
    assert_that!(
        agentmux::report::model_catalog(&catalog).first(),
        some(contains_substring(
            "7 model(s), maybe more: `opencode` failed: no home"
        ))
    );

    catalog.retain_matching("SMALL");
    assert_that!(
        listed(&catalog)?,
        eq(&serde_json::json!([
            {"model": "quick", "runs": "local/small", "efforts": ["low", "high"]},
            {"model": "local/small", "efforts": ["low", "high"]},
        ]))
    );
    Ok(())
}

/// A name the machine file rewrites is described by the model that runs, not by what the CLI lists
/// under that name, which leaves that model its full identifier, and a blocked model says what to
/// use instead.
#[gtest]
fn claude_lists_an_alias_as_the_model_it_runs() -> Result<()> {
    let machine = Machine::new(indoc::indoc! {r#"
        [models.claude]
        deep = "claude-deep-9"
        new = "claude-unlisted"

        [blocked.claude]
        tiny = "deep"
    "#})?;
    machine.cli(
        "claude",
        indoc::indoc! {r#"
            read -r request
            printf '%s\n' '{"type":"control_response","response":{"response":{"models":[{"value":"deep","resolvedModel":"claude-deep-9-1","displayName":"Deep 9.1"},{"value":"steady","resolvedModel":"claude-deep-9","displayName":"Deep 9","supportedEffortLevels":["high"]},{"value":"tiny","displayName":"Tiny"}]}}}'
        "#},
    )?;

    let catalog = machine.models(Vendor::Claude, None)?;
    assert_that!(
        serde_json::to_value(&catalog).or_fail()?,
        eq(&serde_json::json!({
            "vendor": "claude", "account": null,
            "models": [
                {"model": "deep", "runs": "claude-deep-9", "name": "Deep 9", "efforts": ["high"]},
                {"model": "new", "runs": "claude-unlisted"},
                {"model": "claude-deep-9-1", "name": "Deep 9.1"},
                {"model": "steady", "name": "Deep 9", "efforts": ["high"]},
                {"model": "claude-deep-9", "name": "Deep 9", "efforts": ["high"]},
                {"model": "tiny", "refused": "claude model \"tiny\" is blocked by this machine's \
                    agentmux configuration; use model \"deep\" instead. No delegate was launched."},
            ],
        }))
    );
    Ok(())
}

/// A `claude` that lists two names and says which model it runs for a name as Claude Code does:
/// `deep`, `deep[1m]` and `claude-deep-9[1m]` all run `claude-deep-9`, whose wider context it keeps
/// in the answer to one of them.
const CLAUDE: &str = indoc::indoc! {r#"
    echo "$*" >> "$HOME/claude-args"
    answer() { printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":%s}}\n' "$id" "$1"; }
    while IFS= read -r line; do
      id=${line#*'"request_id":"'}
      id=${id%%'"'*}
      case "$line" in
        *'"initialize"'*) answer '{"models":[{"value":"deep","resolvedModel":"claude-deep-9"},{"value":"tiny","resolvedModel":"claude-tiny-2"}]}';;
        *'"apply_flag_settings"'*)
          name=${line#*'"model":"'}
          name=${name%%'"'*}
          printf '{"type":"system","subtype":"status"}\n'
          answer '{}';;
        *'"get_settings"'*)
          case "$name" in
            "deep[1m]") answer '{"applied":{"model":"claude-deep-9[1m]"}}';;
            *deep*) answer '{"applied":{"model":"claude-deep-9"}}';;
            tiny) answer '{"applied":{"model":"claude-tiny-2"}}';;
            *) answer "{\"applied\":{\"model\":\"$name\"}}";;
          esac;;
      esac
    done
"#};

/// Rules keyed by the models Claude runs, and aliases onto names of Claude's own.
const CLAUDE_RULES: &str = indoc::indoc! {r#"
    [models.claude]
    review = "deep"
    wide = "claude-deep-9[1m]"
    lost = "gone"

    [efforts.claude]
    claude-tiny-2 = "low"

    [blocked.claude]
    claude-deep-9 = "tiny"
"#};

/// A block and a default effort hold for the model Claude runs, by whatever name it is asked for,
/// and the list says of each name what `start` does.
#[gtest]
fn claudes_own_names_get_the_rules_of_the_model_they_run() -> Result<()> {
    let machine = Machine::new(CLAUDE_RULES)?;
    machine.cli("claude", CLAUDE)?;
    let runs = |name: &str| {
        Err(format!(
            r#"claude model "{name}" runs "claude-deep-9", which is blocked by this machine's agentmux configuration; use model "tiny" instead. No delegate was launched."#
        ))
    };

    // Refused by a name of Claude's, by one the machine file gives it, and by one only Claude
    // knows, which it does not list.
    expect_that!(machine.started(Vendor::Claude, "deep")?, eq(&runs("deep")));
    expect_that!(
        machine.started(Vendor::Claude, "review")?,
        eq(&runs("review"))
    );
    expect_that!(
        machine.started(Vendor::Claude, "deep[1m]")?,
        eq(&runs("deep[1m]"))
    );
    expect_that!(
        machine.started(Vendor::Claude, "claude-deep-9")?,
        err(contains_substring(r#"model "claude-deep-9" is blocked"#))
    );

    // Launched by the name that was asked for, at the effort of the model it runs.
    let tiny = machine.start(Vendor::Claude, "tiny")?.ok().or_fail()?;
    expect_that!(tiny.model.as_str(), eq("tiny"));
    expect_that!(
        tiny.effort.map(|effort| effort.to_string()),
        some(eq("low"))
    );

    // One process answers for all the names of the list.
    std::fs::remove_file(machine.path("home/claude-args")).or_fail()?;
    let catalog = machine.models(Vendor::Claude, None)?;
    let args = std::fs::read_to_string(machine.path("home/claude-args")).or_fail()?;
    let args: Vec<&str> = args.lines().collect();
    expect_that!(args, len(eq(2)));
    // None of the user's hooks or MCP servers runs for a question about models.
    expect_that!(
        args,
        each(all![
            contains_substring(r#"{"disableAllHooks":true}"#),
            contains_substring("--strict-mcp-config")
        ])
    );

    let names: Vec<&str> = catalog
        .models
        .iter()
        .map(|listed| listed.model.as_str())
        .collect();
    expect_that!(
        names,
        elements_are![
            eq(&"lost"),
            eq(&"review"),
            eq(&"wide"),
            eq(&"deep"),
            eq(&"claude-deep-9"),
            eq(&"tiny"),
            eq(&"claude-tiny-2"),
        ]
    );
    for listed in &catalog.models {
        let launched = listed.runs.as_ref().unwrap_or(&listed.model);
        let expected = listed.refused.clone().map_or(Ok(launched.clone()), Err);
        expect_that!(
            machine.started(Vendor::Claude, &listed.model)?,
            eq(&expected),
            "for {}",
            listed.model
        );
    }
    Ok(())
}

/// Claude is asked nothing for a machine file without a rule for the model that runs, and one that
/// cannot answer launches a consultation by the name it was asked for, which is still checked.
#[gtest]
fn a_launch_does_not_depend_on_what_claude_says_of_a_name() -> Result<()> {
    let machine = Machine::new(indoc::indoc! {r#"
        [models.claude]
        review = "deep"
    "#})?;
    machine.cli("claude", CLAUDE)?;
    expect_that!(machine.started(Vendor::Claude, "review")?, ok(eq("deep")));
    expect_that!(machine.path("home/claude-args").exists(), eq(false));

    let machine = Machine::new(CLAUDE_RULES)?;
    for cli in [
        "exit 0\n",
        // It does not take the name, and its settings hold the model it starts with.
        indoc::indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *apply_flag_settings*) printf '%s\n' '{"type":"control_response","response":{"subtype":"error","request_id":"apply","error":"unsupported"}}';;
                *) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"read","response":{"applied":{"model":"claude-deep-9"}}}}';;
              esac
            done
        "#},
        // It takes the name and does not say which model it runs.
        indoc::indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *apply_flag_settings*) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"apply"}}';;
                *) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"read","response":{}}}';;
              esac
            done
        "#},
    ] {
        machine.cli("claude", cli)?;
        expect_that!(machine.started(Vendor::Claude, "deep")?, ok(eq("deep")));
        expect_that!(
            machine.started(Vendor::Claude, "claude-deep-9")?,
            err(contains_substring("is blocked"))
        );
    }
    Ok(())
}

/// agy lists each model once per effort, so a block on the model holds for all of those names,
/// and a default effort leaves the one a name carries alone.
#[gtest]
fn agys_names_with_an_effort_get_the_rules_of_the_model() -> Result<()> {
    let machine = Machine::new(indoc::indoc! {r#"
        [blocked.agy]
        gemini-9-carbon = "gemini-9-neon"

        [efforts.agy]
        gemini-9-neon = "high"
    "#})?;
    machine.cli(
        "agy",
        indoc::indoc! {r"
            printf 'Fetching available models...\n'
            printf 'gemini-9-carbon-low\tCarbon (Low)\ngemini-9-neon-low\tNeon (Low)\n'
        "},
    )?;

    let refusal = r#"agy model "gemini-9-carbon-low" runs "gemini-9-carbon", which is blocked by this machine's agentmux configuration; use model "gemini-9-neon" instead. No delegate was launched."#;
    assert_that!(
        listed(&machine.models(Vendor::Agy, None)?)?,
        eq(&serde_json::json!([
            {"model": "gemini-9-carbon-low", "refused": refusal},
            {"model": "gemini-9-neon-low", "name": "Neon (Low)"},
        ]))
    );
    expect_that!(
        machine.started(Vendor::Agy, "gemini-9-carbon-low")?,
        err(eq(refusal))
    );

    let effort = |model: &str| -> Result<Option<String>> {
        let delegate = machine.start(Vendor::Agy, model)?.or_fail()?;
        Ok(delegate.effort.map(|effort| effort.to_string()))
    };
    expect_that!(effort("gemini-9-neon")?, some(eq("high")));
    expect_that!(effort("gemini-9-neon-low")?, none());
    Ok(())
}

/// A CLI that is missing, fails or ends without an answer is reported as one that could not be
/// asked, with what it said, and never as one without models.
#[gtest]
fn a_cli_that_cannot_be_asked_is_not_one_without_models() -> Result<()> {
    let machine = Machine::new("")?;
    assert_that!(
        machine.models(Vendor::Codex, None)?.incomplete,
        some(contains_substring("cannot run `codex`"))
    );

    machine.cli("codex", "echo 'not logged in' >&2; exit 3\n")?;
    assert_that!(
        machine.models(Vendor::Codex, None)?.incomplete,
        some(eq("`codex` failed: not logged in"))
    );

    machine.cli("codex", "exit 0\n")?;
    assert_that!(
        machine.models(Vendor::Codex, None)?.incomplete,
        some(contains_substring("ended without listing its models"))
    );
    Ok(())
}
