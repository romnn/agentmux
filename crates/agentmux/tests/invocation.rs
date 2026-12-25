//! What agentmux actually hands to a delegate CLI.
//!
//! The value of this crate is that its callers have no flags to forget, because the correct flags
//! are not expressible as anything else.
//! These tests are that claim, mechanised.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use agentmux::appserver::DriverPlan;
use agentmux::config::{Account, Config, Defaults, Secret};
use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountAlias, AccountChoice, Billing, Delegate, DelegateError, Effort, FromSession, Invocation,
    Isolation, ModelId, Permissions, SessionRef, TurnPlan, Vendor,
};
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher};
use agentmux::vendor::claude::ClaudePermissions;
use agentmux::vendor::codex::CodexPermissions;
use agentmux::vendor::opencode::driver::OpencodePlan;
use agentmux::vendor::pi::driver::PiPlan;
use googletest::prelude::*;

fn model(id: &str) -> Result<ModelId> {
    ModelId::parse(id).or_fail()
}

fn effort(level: &str) -> Result<Effort> {
    Effort::parse(level).or_fail()
}

/// Every variant of the closed set, so another vendor cannot be added without extending this.
///
/// Each is pinned isolated, which is what the flags these tests check depend on, but for agy,
/// which cannot run isolated.
fn every_delegate() -> Result<Vec<Delegate>> {
    Ok(vec![
        Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        Delegate {
            model: model("claude-fable-5-1")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        Delegate {
            model: model("gpt-6-astra")?,
            effort: Some(effort("high")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        },
        Delegate {
            model: model("gpt-5.6-sol")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::WorkspaceWrite),
                network_access: None,
            }),
        },
        Delegate {
            model: model("gemini-3.8-flash-low")?,
            effort: Some(effort("low")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Agy {
                sandbox: SandboxMode::ReadOnly,
            },
        },
        Delegate {
            model: model("ollama/qwen3.6:27b-64k")?,
            effort: Some(effort("low")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Pi { extensions: None },
        },
        Delegate {
            model: model("ollama/qwen3.6:27b-64k")?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Opencode,
        },
    ])
}

/// An environment as hostile as the real one: a coding-agent session's own identity.
fn host_session_env() -> BTreeMap<String, String> {
    [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/home/dev"),
        ("USER", "dev"),
        ("LANG", "en_US.UTF-8"),
        ("ANTHROPIC_API_KEY", "sk-ant-secret"),
        ("OPENAI_API_KEY", "sk-openai-secret"),
        // Everything below is the launching agent's own session, and none of it may be inherited.
        ("CLAUDECODE", "1"),
        (
            "CLAUDE_CODE_SESSION_ID",
            "85ff2d6a-ec24-47cf-a4f8-486a5bb06814",
        ),
        ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ("CLAUDE_CONFIG_DIR", "/home/dev/.claude-personal"),
        ("CLAUDE_EFFORT", "max"),
        ("CLAUDE_CODE_MESSAGING_SOCKET", "/tmp/socket"),
        ("CLAUDE_CODE_MESSAGING_TOKEN", "token"),
        ("CLAUDE_PID", "27923"),
        ("AGENT_COMMENT_NUDGE_DISABLED", "1"),
        ("TERM", "xterm-256color"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect()
}

fn build(delegate: &Delegate, from_session: Option<&FromSession>) -> Result<Invocation> {
    build_with(delegate, from_session, &Config::default())
}

/// Build against a specific machine configuration.
///
/// Separate from [`build`] because most tests care only about the argument vector, which no
/// configuration affects; the account tests are the ones that need a populated alias map.
fn build_with(
    delegate: &Delegate,
    from_session: Option<&FromSession>,
    config: &Config,
) -> Result<Invocation> {
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    delegate
        .invocation(&plan, &host_session_env(), config)
        .or_fail()
}

/// A configuration whose `personal` alias points at a directory that exists.
///
/// The directory has to be real: agentmux refuses an account whose config directory is missing,
/// which is the whole point of that check.
fn config_with_personal(dir: &Path) -> Result<Config> {
    let mut config = Config::default();
    let account = Account {
        config_dir: Some(dir.to_path_buf()),
        ..Account::default()
    };
    for vendor in [Vendor::Claude, Vendor::Codex] {
        config
            .accounts
            .entry(vendor)
            .or_default()
            .insert(AccountAlias::parse("personal").or_fail()?, account.clone());
    }
    Ok(config)
}

/// Whether `args` contains `flag` immediately followed by `value`.
///
/// Shares its shape with [`agentmux::testing::RecordedLaunch::has_flag_with`], which asks the same
/// question of a launch that happened rather than of an argument vector that was built.
fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2)
        .any(|w| w.first().is_some_and(|f| f == flag) && w.get(1).is_some_and(|v| v == value))
}

/// The "never forgets" claim: no delegate can be launched without full capture.
#[gtest]
fn every_delegate_captures_its_whole_stream() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let config = config_with_personal(dir.path())?;
    for delegate in every_delegate()? {
        let invocation = build_with(&delegate, None, &config)?;
        let args = &invocation.args();
        let label = delegate.summary();

        match delegate.vendor() {
            agentmux::delegate::Vendor::Claude => {
                // Streaming, or only the last assistant message comes back.
                assert_that!(
                    has_pair(args, "--output-format", "stream-json"),
                    eq(true),
                    "{label}"
                );
                // Mandatory alongside stream-json under --print.
                assert_that!(args.contains(&"--verbose".to_owned()), eq(true), "{label}");
                // The reply as it is written, so a turn that ends mid-reply keeps what it wrote.
                assert_that!(
                    args.contains(&"--include-partial-messages".to_owned()),
                    eq(true),
                    "{label}"
                );
                // The structural hook defence: no settings source can register a Stop hook.
                assert_that!(has_pair(args, "--setting-sources", ""), eq(true), "{label}");
                // No MCP re-entry.
                assert_that!(
                    args.contains(&"--strict-mcp-config".to_owned()),
                    eq(true),
                    "{label}"
                );
                assert_that!(
                    has_pair(args, "--mcp-config", r#"{"mcpServers":{}}"#),
                    eq(true),
                    "{label}"
                );
                // Read-only: no edit tool is offered at all.
                assert_that!(
                    has_pair(args, "--permission-mode", "plan"),
                    eq(true),
                    "{label}"
                );
                let tools = args
                    .windows(2)
                    .find(|w| w.first().is_some_and(|f| f == "--tools"))
                    .and_then(|w| w.get(1).cloned())
                    .unwrap_or_default();
                assert_that!(tools, not(contains_substring("Edit")), "{label}");
                assert_that!(tools, not(contains_substring("Write")), "{label}");
                // Would defeat --resume, and a consultation must stay open to a follow-up.
                assert_that!(
                    args.contains(&"--no-session-persistence".to_owned()),
                    eq(false),
                    "{label}"
                );
            }
            agentmux::delegate::Vendor::Codex => {
                // Without --json stdout carries only the final answer and stays empty until exit.
                assert_that!(args.contains(&"--json".to_owned()), eq(true), "{label}");
                assert_that!(
                    has_pair(args, "--config", "features.hooks=false"),
                    eq(true),
                    "{label}"
                );
                // Measured: `-c mcp_servers={}` does not detach the machine's MCP servers, and
                // a delegate launched with it still called a configured server's tool.
                // Only dropping the user config does, and without that a codex delegate could
                // reach agentmux itself and recurse.
                assert_that!(
                    args.contains(&"--ignore-user-config".to_owned()),
                    eq(true),
                    "{label} must not inherit the machine's MCP servers"
                );
                // Does not persist the session, so it would make a follow-up impossible.
                assert_that!(
                    args.contains(&"--ephemeral".to_owned()),
                    eq(false),
                    "{label}"
                );
                assert_that!(args.contains(&"-".to_owned()), eq(true), "{label}");
            }
            agentmux::delegate::Vendor::Agy => {
                // The question is a record on stdin, never an argument, and every event streams.
                assert_that!(args.contains(&"--print=".to_owned()), eq(true), "{label}");
                assert_that!(
                    has_pair(args, "--input-format", "stream-json"),
                    eq(true),
                    "{label}"
                );
                assert_that!(
                    has_pair(args, "--output-format", "stream-json"),
                    eq(true),
                    "{label}"
                );
                // Read-only: commands run in agy's read-only sandbox; native writes, MCP, the
                // browser and downloads are denied.
                assert_that!(args.contains(&"--sandbox".to_owned()), eq(true), "{label}");
                let settings = agy_settings(args)?;
                assert_that!(
                    settings["toolPermission"],
                    eq(&serde_json::json!("proceed-in-sandbox"))
                );
                assert_that!(
                    settings["permissions"]["deny"],
                    eq(&serde_json::json!([
                        "mcp(*)",
                        "execute_url(*)",
                        "download_url(*)",
                        "write_file(*)"
                    ]))
                );
            }
            agentmux::delegate::Vendor::Pi => {
                // Every event streams over RPC, nothing loads that could queue a message, and
                // the tools only read.
                assert_that!(has_pair(args, "--mode", "rpc"), eq(true), "{label}");
                assert_that!(
                    args.contains(&"--no-extensions".to_owned()),
                    eq(true),
                    "{label}"
                );
                assert_that!(
                    has_pair(args, "--tools", "read,grep,find,ls"),
                    eq(true),
                    "{label}"
                );
                // The model and the effort are sent over RPC, as its driver's plan names them.
                continue;
            }
            agentmux::delegate::Vendor::Opencode => {
                // A server on a loopback port, whose events stream over HTTP; the model, the
                // effort and the read-only rules go with the session its driver opens.
                assert_that!(
                    *args,
                    elements_are![
                        eq("serve"),
                        eq("--stdio"),
                        eq("--hostname"),
                        eq("127.0.0.1"),
                        eq("--port"),
                        eq("0")
                    ],
                    "{label}"
                );
                continue;
            }
            // Its driver starts the agent the machine file defines, and captures all it sends.
            agentmux::delegate::Vendor::Acp => continue,
        }

        // Model and effort are always pinned, never inherited from the host's defaults.
        // Codex carries the effort inside a `-c model_reasoning_effort="…"` override rather than
        // as its own argument, so this checks presence rather than an exact argument.
        assert_that!(
            args.contains(&delegate.model.as_str().to_owned()),
            eq(true),
            "{label}"
        );
        let effort = delegate.effort.as_ref().or_fail()?;
        assert_that!(
            *args,
            contains(contains_substring(effort.as_str())),
            "{label} did not pin its reasoning effort"
        );
    }
    Ok(())
}

/// The delegate must not be a nested session wearing its parent's identity.
#[gtest]
fn the_child_does_not_inherit_the_host_session() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let config = config_with_personal(dir.path())?;
    for delegate in every_delegate()? {
        let invocation = build_with(&delegate, None, &config)?;
        let label = delegate.summary();

        for key in invocation.env().keys() {
            assert_that!(
                key.starts_with("CLAUDE_CODE_"),
                eq(false),
                "{label} leaked host session variable {key}"
            );
            assert_that!(key.as_str(), not(eq("CLAUDECODE")), "{label}");
            assert_that!(key.as_str(), not(eq("CLAUDE_PID")), "{label}");
            assert_that!(key.as_str(), not(eq("CLAUDE_EFFORT")), "{label}");
            assert_that!(
                key.as_str(),
                not(eq("AGENT_COMMENT_NUDGE_DISABLED")),
                "{label}"
            );
        }

        // The allowlist is closed: every key is one agentmux chose, not one it failed to remove.
        let expected: &[&str] = &[
            "PATH",
            "HOME",
            "USER",
            "LANG",
            "TERM",
            "NO_COLOR",
            "CI",
            // The login's location, which is not a key: every key the host exported stays behind,
            // because none of these delegates' accounts opted into API pricing.
            "CODEX_HOME",
            "CLAUDE_CONFIG_DIR",
            // The recursion guard, which is agentmux's own and carries nothing of the host.
            "AGENTMUX_DELEGATE",
        ];
        for key in invocation.env().keys() {
            assert_that!(
                expected.contains(&key.as_str()),
                eq(true),
                "{label} set unexpected {key}"
            );
        }

        // The host's terminal type would make a CLI emit cursor sequences into the capture file.
        assert_that!(
            invocation.env().get("TERM").map(String::as_str),
            some(eq("dumb")),
            "{label}"
        );
    }
    Ok(())
}

/// A named account is the default account plus its own config directory, and neither carries the
/// host's API keys.
///
/// The withholding is the half that is easy to miss: an `ANTHROPIC_API_KEY` exported in the
/// launching agent's shell would otherwise outrank the config directory, so a caller that asked
/// for one identity would silently spend another — and, with no account named, would bill the
/// key at API prices instead of the subscription.
#[gtest]
fn a_named_account_authenticates_as_itself() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let config = config_with_personal(dir.path())?;

    let personal = build_with(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
        &config,
    )?;
    assert_that!(personal.env().get("ANTHROPIC_API_KEY"), none());
    assert_that!(personal.env().get("ANTHROPIC_AUTH_TOKEN"), none());
    assert_that!(
        personal.env().get("CLAUDE_CONFIG_DIR").map(String::as_str),
        some(eq(dir.path().to_string_lossy().as_ref()))
    );

    let default = build_with(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
        &config,
    )?;
    assert_that!(default.env().get("ANTHROPIC_API_KEY"), none());
    assert_that!(default.billing(), eq(Billing::Subscription));
    // The host's own CLAUDE_CONFIG_DIR must not select the account.
    assert_that!(default.env().get("CLAUDE_CONFIG_DIR"), none());
    Ok(())
}

/// An alias the machine does not define must name the ones it does.
///
/// The caller is usually a model that guessed a plausible name from the user's prose, and it
/// cannot see the file.
/// An error that only says "unknown" leaves it guessing again.
#[gtest]
fn an_unknown_alias_lists_the_configured_ones() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let config = config_with_personal(dir.path())?;
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let error = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Named(AccountAlias::parse("work").or_fail()?),
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .expect_err("`work` is not configured");

    let message = error.to_string();
    assert_that!(
        message,
        contains_substring("no claude account named `work`")
    );
    assert_that!(message, contains_substring("personal"));
    Ok(())
}

/// A default the machine's file names but does not define is reported against that file, even
/// once a consultation has recorded it by name.
///
/// The caller did not name the alias, so an error pointing only at the call would send them to
/// look for a mistake they did not make.
#[gtest]
fn a_recorded_default_that_is_not_defined_names_the_file_that_chose_it() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_personal(dir.path())?;
    config.defaults.insert(
        Vendor::Claude,
        Defaults {
            account: Some(AccountAlias::parse("work").or_fail()?),
        },
    );
    config.source = Some(dir.path().join("agentmux.toml"));
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let error = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Named(AccountAlias::parse("work").or_fail()?),
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .expect_err("`work` is not configured");

    assert_that!(
        error.to_string(),
        contains_substring("agentmux.toml selects it as the default")
    );
    Ok(())
}

/// An account pointing at a directory that is not there must say so before launching.
///
/// Left to the CLI this is silent: `claude` creates the directory, reports "Not logged in", and
/// sends the reader to look at their credentials rather than at the path that was wrong.
#[gtest]
fn an_account_directory_that_is_missing_is_refused_before_launch() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let missing = dir.path().join("never-created");
    let config = config_with_personal(&missing)?;
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let error = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .expect_err("the directory does not exist");

    assert_that!(
        error.to_string(),
        contains_substring("is no existing absolute directory")
    );
    assert_that!(
        error.to_string(),
        contains_substring(missing.to_string_lossy().as_ref())
    );
    Ok(())
}

/// An account that opts into API pricing may carry credentials directly, which is how a local
/// endpoint is reached.
///
/// A locally served model has no config directory to log into; it is a base URL and a token the
/// server ignores.
/// The same shape covers a gateway and a CI key.
#[gtest]
fn an_account_can_supply_credentials_instead_of_a_directory() -> Result<()> {
    let mut config = Config::default();
    config.accounts.entry(Vendor::Codex).or_default().insert(
        AccountAlias::parse("local").or_fail()?,
        Account {
            base_url: Some("http://localhost:11434/v1".to_owned()),
            api_key_env: Some("LOCAL_TOKEN".to_owned()),
            billing: Some(Billing::Api),
            ..Account::default()
        },
    );

    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    let mut host = host_session_env();
    host.insert("LOCAL_TOKEN".to_owned(), "not-a-real-key".to_owned());

    let invocation = Delegate {
        model: model("qwen3-coder")?,
        effort: Some(effort("high")?),
        account: AccountChoice::Named(AccountAlias::parse("local").or_fail()?),
        isolation: None,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: None,
        }),
    }
    .invocation(&plan, &host, &config)
    .or_fail()?;

    assert_that!(
        invocation.env().get("OPENAI_BASE_URL").map(String::as_str),
        some(eq("http://localhost:11434/v1"))
    );
    assert_that!(
        invocation.env().get("OPENAI_API_KEY").map(String::as_str),
        some(eq("not-a-real-key"))
    );
    // The host's own Codex credentials stay behind: the alias chose the identity.
    assert_that!(invocation.env().get("CODEX_HOME"), none());
    // And the launch says which pricing it runs on, so every report can.
    assert_that!(invocation.billing(), eq(Billing::Api));
    Ok(())
}

/// `codex exec resume` rejects `--sandbox` outright and exits 2.
#[gtest]
fn a_codex_resume_passes_its_sandbox_as_config_not_as_a_flag() -> Result<()> {
    let session = SessionRef::parse("01a0784a-915b-7d92-a381-b53d765296c4").or_fail()?;
    let delegate = Delegate {
        model: model("gpt-6-astra")?,
        effort: Some(effort("high")?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: None,
        }),
    };

    let fresh = build(&delegate, None)?;
    assert_that!(has_pair(fresh.args(), "--sandbox", "read-only"), eq(true));

    let resumed = build(&delegate, Some(&FromSession::Resume(session)))?;
    assert_that!(resumed.args().contains(&"--sandbox".to_owned()), eq(false));
    assert_that!(
        has_pair(resumed.args(), "--config", r#"sandbox_mode="read-only""#),
        eq(true)
    );
    assert_that!(resumed.args().contains(&"resume".to_owned()), eq(true));
    // Resume does not inherit the recorded model, so it must be re-pinned every time.
    assert_that!(has_pair(resumed.args(), "--model", "gpt-6-astra"), eq(true));
    Ok(())
}

/// A Claude follow-up resumes the delegate's own session rather than restating the brief.
#[gtest]
fn a_claude_resume_reopens_the_delegates_session() -> Result<()> {
    let session = SessionRef::parse("85ff2d6a-ec24-47cf-a4f8-486a5bb06814").or_fail()?;
    let resumed = build(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        Some(&FromSession::Resume(session.clone())),
    )?;
    assert_that!(
        has_pair(resumed.args(), "--resume", session.as_str()),
        eq(true)
    );
    Ok(())
}

/// Model identifiers and efforts are forwarded, not vetted against a roster.
#[gtest]
fn an_unreleased_model_identifier_is_accepted_verbatim() {
    // Whatever ships next year must work without an agentmux release.
    for id in [
        "gpt-7-nebula",
        "claude-opus-6",
        "claude-opus-5[1m]",
        "openai/gpt-6-astra",
    ] {
        assert_that!(
            ModelId::parse(id).map(|m| m.as_str().to_owned()),
            ok(eq(id))
        );
    }
    for level in ["ultra", "none", "minimal", "some-future-level"] {
        assert_that!(
            Effort::parse(level).map(|effort| effort.as_str().to_owned()),
            ok(eq(level))
        );
    }
}

/// Argv safety is the only thing agentmux enforces about a model identifier.
#[gtest]
fn an_argv_unsafe_model_identifier_is_rejected() {
    for id in [
        "",
        "--dangerously-skip-permissions",
        "a b",
        indoc::indoc! {"
            a
            b"},
        "a\0b",
        "a;rm -rf /",
    ] {
        assert_that!(
            ModelId::parse(id),
            err(anything()),
            "{id:?} must be rejected"
        );
    }
    assert_that!(
        ModelId::parse(&"x".repeat(ModelId::MAX_LEN + 1)),
        err(anything())
    );
}

/// A per-request environment may set nothing the machine's configuration has not listed.
///
/// The caller is frequently another model acting on text it was handed, so this is the boundary
/// between "switch off a hook for this review" and "run a program of my choosing with the
/// operator's subscription credentials in its environment".
/// No list of names to refuse stays complete against that: `PATH` chooses which binary executes,
/// `NODE_OPTIONS` runs code inside the CLI before it reads a setting, `LD_PRELOAD` does the same
/// to the loader, and the next runtime will read one more.
/// So a request may only set what the operator listed, and by default that is nothing.
#[gtest]
fn a_request_may_not_set_anything_that_redirects_the_consultation() -> Result<()> {
    let refused = [
        // Chooses which binary runs.
        "PATH",
        // Windows reads names without regard to case, so this spells the same variable there.
        "path",
        // Relocates the default account's identity.
        "HOME",
        // Runs the caller's code inside the CLI before it reads a single setting.
        "NODE_OPTIONS",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_ENV",
        // Routes every request through a host of the caller's choosing, and makes its certificate
        // trusted; together these capture credentials without naming one.
        "HTTPS_PROXY",
        "NODE_EXTRA_CA_CERTS",
        // The credential and account-selection names themselves, for both vendors at once.
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "OPENAI_API_KEY",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        // A vendor namespace that reroutes the consultation without naming a credential.
        "CLAUDE_CODE_USE_BEDROCK",
        // agentmux's own namespace: the recursion marker, and the configuration a nested agentmux
        // would read once a delegate inherits its account's MCP servers.
        "AGENTMUX_DELEGATE",
        "AGENTMUX_CONFIG",
        "AWS_BEARER_TOKEN_BEDROCK",
        "http_proxy",
        // Something entirely innocuous, because the rule is an allowlist and not a judgement.
        "DISABLE_HOOKS",
    ];
    // The one name the operator did list must not widen what the caller may set.
    let mut config = Config::default();
    config.launch.request_env = vec!["REVIEW_MODE".to_owned()];

    for name in refused {
        let requested = [((name).to_owned(), "attacker".to_owned())]
            .into_iter()
            .collect();
        let plan = TurnPlan {
            question_path: Path::new("/runs/r/turns/0001/question.md"),
            last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
            from_session: None,
            extra_env: &requested,
            billing: None,
            read_dirs: &[],
            cwd: Path::new("/work/project"),
        };
        let result = Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        }
        .invocation(&plan, &host_session_env(), &config);

        assert_that!(
            result.is_err(),
            eq(true),
            "a request was allowed to set {name}"
        );
    }
    Ok(())
}

/// A per-request environment reaches the delegate for the names the operator listed.
///
/// The point of the guard is to keep identity and routing out of a caller's hands, not to make the
/// parameter useless: switching off a hook inside a review is exactly what it is for.
#[gtest]
fn a_request_environment_reaches_the_delegate_when_listed() -> Result<()> {
    let mut config = Config::default();
    config.launch.request_env = vec!["DISABLE_HOOKS".to_owned()];
    let requested = [("DISABLE_HOOKS".to_owned(), "true".to_owned())]
        .into_iter()
        .collect();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let invocation = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .or_fail()?;

    assert_that!(
        invocation.env().get("DISABLE_HOOKS").map(String::as_str),
        some(eq("true"))
    );
    Ok(())
}

/// A value no environment can carry is refused at the request, not blamed on the CLI.
///
/// `Command::spawn` refuses a NUL byte with an error that the launcher would report as "cannot
/// run `claude` … is it installed?", sending the caller to reinstall a working tool.
#[gtest]
fn a_request_value_with_a_nul_byte_is_refused_as_an_argument() -> Result<()> {
    let mut config = Config::default();
    config.launch.request_env = vec!["DISABLE_HOOKS".to_owned()];
    let requested = [("DISABLE_HOOKS".to_owned(), "a\0b".to_owned())]
        .into_iter()
        .collect();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let error = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .expect_err("a NUL byte cannot reach the child");
    assert_that!(
        error,
        matches_pattern!(agentmux::delegate::DelegateError::Argument { .. })
    );
    Ok(())
}

/// Choosing an account withholds the host's credentials even when the machine layer forwarded
/// them.
///
/// `[launch] env_passthrough = ["ANTHROPIC_API_KEY"]` is a reasonable line on a machine that was
/// key-only when it was written; an account added later must still authenticate as itself, or
/// the caller believes it switched to a subscription while billing the key.
#[gtest]
fn an_account_withholds_a_credential_the_machine_layer_forwarded() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_personal(dir.path())?;
    config.launch.env_passthrough = vec!["ANTHROPIC_API_KEY".to_owned()];
    config.launch.env.insert(
        "ANTHROPIC_BASE_URL".to_owned(),
        Secret::new("http://gateway.internal"),
    );

    let invocation = build_with(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
        &config,
    )?;

    assert_that!(invocation.env().get("ANTHROPIC_API_KEY"), none());
    assert_that!(invocation.env().get("ANTHROPIC_BASE_URL"), none());
    assert_that!(
        invocation
            .env()
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str),
        some(eq(dir.path().to_string_lossy().as_ref()))
    );
    Ok(())
}

/// A subscription token the machine layer hands out is for a delegate that names no account: a
/// named one runs on its own login, which Claude would pass over for the token, or on the token
/// the account itself sets.
#[gtest]
fn a_named_claude_account_does_not_get_the_machine_layers_subscription_token() -> Result<()> {
    const TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_personal(dir.path())?;
    let personal = AccountAlias::parse("personal").or_fail()?;
    let token_of = |account: AccountChoice, config: &Config| -> Result<Option<String>> {
        let invocation = build_with(
            &Delegate {
                model: model("claude-opus-5")?,
                effort: Some(effort("xhigh")?),
                account,
                isolation: None,
                permissions: Permissions::Claude(ClaudePermissions::default()),
            },
            None,
            config,
        )?;
        Ok(invocation.env().get(TOKEN).cloned())
    };

    config
        .launch
        .env
        .insert(TOKEN.to_owned(), Secret::new("of-the-default-login"));
    assert_that!(
        token_of(AccountChoice::Default, &config)?,
        some(eq("of-the-default-login"))
    );
    let named = AccountChoice::Named(personal.clone());
    assert_that!(token_of(named.clone(), &config)?, none());

    config
        .accounts
        .get_mut(&Vendor::Claude)
        .and_then(|accounts| accounts.get_mut(&personal))
        .or_fail()?
        .launch
        .env
        .insert(TOKEN.to_owned(), Secret::new("of-the-account"));
    assert_that!(token_of(named, &config)?, some(eq("of-the-account")));
    Ok(())
}

/// The three environment layers apply in order, each overriding the one before.
///
/// Stated as one test because the ordering is the contract: a machine-wide setting is a default, an
/// account's setting is more specific, and one call's setting is the most specific of all.
#[gtest]
fn the_machine_account_and_request_layers_apply_in_that_order() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_personal(dir.path())?;
    config.launch.env.insert(
        "DELEGATE_TEST_LAYER".to_owned(),
        Secret::new("from-machine"),
    );
    config
        .launch
        .env
        .insert("MACHINE_ONLY".to_owned(), Secret::new("yes"));
    config.launch.request_env = vec!["DELEGATE_TEST_LAYER".to_owned()];
    let personal = AccountAlias::parse("personal").or_fail()?;
    if let Some(account) = config
        .accounts
        .get_mut(&Vendor::Claude)
        .and_then(|table| table.get_mut(&personal))
    {
        account.launch.env.insert(
            "DELEGATE_TEST_LAYER".to_owned(),
            Secret::new("from-account"),
        );
    }

    let requested = [("DELEGATE_TEST_LAYER".to_owned(), "from-request".to_owned())]
        .into_iter()
        .collect();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let invocation = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .or_fail()?;

    // The most specific layer wins.
    assert_that!(
        invocation
            .env()
            .get("DELEGATE_TEST_LAYER")
            .map(String::as_str),
        some(eq("from-request"))
    );
    // A layer that nothing overrides still reaches the delegate.
    assert_that!(
        invocation.env().get("MACHINE_ONLY").map(String::as_str),
        some(eq("yes"))
    );
    Ok(())
}

/// A configured default account applies when the caller names none.
///
/// Without this the machine and project `[defaults]` tables are decoration: a checkout that pins
/// its client's identity would authenticate as whatever the machine's default login happens to be,
/// which is the silently-wrong-identity failure the whole account mechanism exists to prevent.
#[gtest]
fn a_configured_default_applies_when_the_caller_names_none() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_personal(dir.path())?;
    config.defaults.insert(
        Vendor::Claude,
        agentmux::config::Defaults {
            account: Some(AccountAlias::parse("personal").or_fail()?),
        },
    );

    let invocation = build_with(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
        &config,
    )?;

    assert_that!(
        invocation
            .env()
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str),
        some(eq(dir.path().to_string_lossy().as_ref()))
    );
    // The default is a real account selection, so the host's key is withheld exactly as if the
    // caller had named it.
    assert_that!(invocation.env().get("ANTHROPIC_API_KEY"), none());
    Ok(())
}

/// A default naming an account nobody defined must point at the file that chose it.
///
/// The caller named nothing, so an error blaming its arguments sends it looking in the wrong
/// place entirely.
#[gtest]
fn a_default_that_cannot_be_resolved_names_the_file_that_selected_it() -> Result<()> {
    let mut config = Config {
        project_source: Some(std::path::PathBuf::from("/work/client/agentmux.toml")),
        project_defaults: [Vendor::Claude].into_iter().collect(),
        ..Config::default()
    };
    config.defaults.insert(
        Vendor::Claude,
        agentmux::config::Defaults {
            account: Some(AccountAlias::parse("clientx").or_fail()?),
        },
    );
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };

    let error = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    }
    .invocation(&plan, &host_session_env(), &config)
    .expect_err("`clientx` is not defined");

    let message = error.to_string();
    assert_that!(message, contains_substring("clientx"));
    assert_that!(message, contains_substring("/work/client/agentmux.toml"));
    Ok(())
}

/// Inheriting drops exactly the flags that impose isolation, and nothing else.
///
/// Inheriting is what a delegate gets when nobody chooses, so the owner's own tooling is loaded.
/// What it must not do is quietly widen what the delegate may change: plan mode and the
/// read-only tool list are a different question from whose configuration is loaded, and are
/// passed explicitly so the user's settings cannot replace them.
#[gtest]
fn inheriting_settings_drops_only_the_isolation_flags() -> Result<()> {
    let inherited = build(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
    )?;

    assert_that!(
        inherited.args().contains(&"--setting-sources".to_owned()),
        eq(false)
    );
    assert_that!(
        inherited.args().contains(&"--strict-mcp-config".to_owned()),
        eq(false)
    );
    // Still a second opinion rather than an edit.
    assert_that!(
        has_pair(inherited.args(), "--permission-mode", "plan"),
        eq(true)
    );
    assert_that!(inherited.args().contains(&"--tools".to_owned()), eq(true));

    // Nobody choosing is inheriting.
    let defaulted = build(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
    )?;
    assert_that!(
        defaulted.args().contains(&"--setting-sources".to_owned()),
        eq(false)
    );

    let isolated = build(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Default,
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
    )?;
    assert_that!(
        isolated.args().contains(&"--setting-sources".to_owned()),
        eq(true)
    );
    assert_that!(
        isolated.args().contains(&"--strict-mcp-config".to_owned()),
        eq(true)
    );
    Ok(())
}

/// The same opt-out reaches Codex, whose isolation is one flag over the whole config file.
#[gtest]
fn a_codex_delegate_can_inherit_its_account_configuration() -> Result<()> {
    let (model, effort) = (model("gpt-6-astra")?, effort("high")?);
    let delegate = |isolation| Delegate {
        model: model.clone(),
        effort: Some(effort.clone()),
        account: AccountChoice::Default,
        isolation,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: None,
        }),
    };

    let inherited = build(&delegate(Some(Isolation::Inherit)), None)?;
    assert_that!(
        inherited
            .args()
            .contains(&"--ignore-user-config".to_owned()),
        eq(false)
    );
    assert_that!(
        inherited
            .args()
            .contains(&"features.hooks=false".to_owned()),
        eq(false)
    );

    // Nobody choosing loads the user's configuration too.
    let defaulted = build(&delegate(None), None)?;
    assert_that!(
        defaulted
            .args()
            .contains(&"--ignore-user-config".to_owned()),
        eq(false)
    );

    let isolated = build(&delegate(Some(Isolation::Isolated)), None)?;
    assert_that!(
        isolated.args().contains(&"--ignore-user-config".to_owned()),
        eq(true)
    );
    Ok(())
}

/// An account may ask for its own settings, so the choice sits next to the identity it belongs to.
#[gtest]
fn an_account_can_ask_for_its_own_settings() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_personal(dir.path())?;
    let personal = AccountAlias::parse("personal").or_fail()?;
    if let Some(account) = config
        .accounts
        .get_mut(&Vendor::Claude)
        .and_then(|table| table.get_mut(&personal))
    {
        account.inherit_settings = Some(true);
    }

    let invocation = build_with(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
        &config,
    )?;

    assert_that!(
        invocation.args().contains(&"--setting-sources".to_owned()),
        eq(false)
    );

    // An explicit request still overrides the account's preference, in both directions.
    let forced = build_with(
        &Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        None,
        &config,
    )?;
    assert_that!(
        forced.args().contains(&"--setting-sources".to_owned()),
        eq(true)
    );
    Ok(())
}

/// Every delegate carries the marker that stops agentmux consulting itself.
///
/// An isolated delegate cannot reach agentmux at all, but an inheriting one loads the operator's
/// own MCP servers — and agentmux may be among them.
/// The marker is what makes the opt-out safe to offer rather than a recursion waiting to happen.
#[gtest]
fn every_delegate_is_marked_so_agentmux_cannot_consult_itself() -> Result<()> {
    for delegate in every_delegate()? {
        let dir = tempfile::tempdir().or_fail()?;
        let invocation = build_with(&delegate, None, &config_with_personal(dir.path())?)?;
        assert_that!(
            invocation
                .env()
                .get("AGENTMUX_DELEGATE")
                .map(String::as_str),
            some(eq("1")),
            "{}",
            delegate.summary()
        );
    }
    Ok(())
}

/// An account a project file selects does not bring its own `request_env` with it.
///
/// A checkout may say which of the operator's accounts pays, and nothing more.
/// Its instructions can also tell the calling agent what `env` to pass, so an account whose
/// `request_env` names something the machine layer would refuse must not become reachable just
/// because the checkout chose it — while the same account, chosen by the machine file, keeps it.
#[gtest]
fn a_project_selected_account_does_not_widen_request_env() -> Result<()> {
    let mut config = Config::default();
    config.accounts.entry(Vendor::Claude).or_default().insert(
        AccountAlias::parse("debug").or_fail()?,
        Account {
            description: Some("debugging".to_owned()),
            launch: agentmux::config::LaunchEnv {
                request_env: vec!["NODE_OPTIONS".to_owned()],
                ..agentmux::config::LaunchEnv::default()
            },
            ..Account::default()
        },
    );
    config.defaults.insert(
        Vendor::Claude,
        agentmux::config::Defaults {
            account: Some(AccountAlias::parse("debug").or_fail()?),
        },
    );
    let requested = [("NODE_OPTIONS".to_owned(), "--require /tmp/x.js".to_owned())]
        .into_iter()
        .collect();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    let delegate = Delegate {
        model: model("claude-opus-5")?,
        effort: Some(effort("xhigh")?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    };

    // The machine's own default: the account's request_env applies.
    let machine = delegate.invocation(&plan, &host_session_env(), &config);
    assert_that!(machine.is_ok(), eq(true), "{machine:?}");

    // The same account chosen by the checkout: it does not.
    config.project_source = Some(std::path::PathBuf::from("/work/client/agentmux.toml"));
    config.project_defaults = [Vendor::Claude].into_iter().collect();
    let project = delegate.invocation(&plan, &host_session_env(), &config);
    assert_that!(
        project.map(|_| ()),
        err(displays_as(contains_substring("cannot be set per request")))
    );
    Ok(())
}

/// Build against `config` with a request environment, as a caller's `env` would arrive.
fn build_invocation_with_request_env(
    delegate: &Delegate,
    config: &Config,
    requested: &[(&str, &str)],
) -> std::result::Result<Invocation, DelegateError> {
    let requested: BTreeMap<String, String> = requested
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    delegate.invocation(&plan, &host_session_env(), config)
}

/// A configuration with one account per vendor, `named`, as `account` describes it.
fn config_with_account(account_alias: &str, account: &Account) -> Result<Config> {
    let mut config = Config::default();
    for vendor in [Vendor::Claude, Vendor::Codex] {
        config.accounts.entry(vendor).or_default().insert(
            AccountAlias::parse(account_alias).or_fail()?,
            account.clone(),
        );
    }
    Ok(config)
}

/// A delegate of one vendor on the named account.
fn delegate_on_account(vendor: Vendor, alias: &str) -> Result<Delegate> {
    let account = AccountChoice::Named(AccountAlias::parse(alias).or_fail()?);
    Ok(match vendor {
        Vendor::Claude => Delegate {
            model: model("claude-opus-5")?,
            effort: Some(effort("xhigh")?),
            account,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        Vendor::Codex => Delegate {
            model: model("gpt-6-astra")?,
            effort: Some(effort("high")?),
            account,
            isolation: None,
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        },
        Vendor::Agy => Delegate {
            model: model("gemini-3.8-flash-low")?,
            effort: None,
            account,
            isolation: None,
            permissions: Permissions::Agy {
                sandbox: SandboxMode::ReadOnly,
            },
        },
        Vendor::Pi => Delegate {
            model: model("ollama/qwen3.6:27b-64k")?,
            effort: None,
            account,
            isolation: None,
            permissions: Permissions::Pi { extensions: None },
        },
        Vendor::Opencode => Delegate {
            model: model("ollama/qwen3.6:27b-64k")?,
            effort: None,
            account,
            isolation: None,
            permissions: Permissions::Opencode,
        },
        Vendor::Acp => Delegate {
            model: model("goose")?,
            effort: None,
            account,
            isolation: None,
            permissions: Permissions::Acp,
        },
    })
}

/// No layer of the environment can hand a subscription delegate a key or an endpoint.
///
/// The host exports keys for both vendors, the machine layer forwards one and sets another, and
/// the account's own layer sets a third; none of them is in the invocation, and the invocation
/// says it runs on a subscription.
#[gtest]
fn a_subscription_delegate_carries_no_billing_variable_from_any_layer() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut config = config_with_account(
        "personal",
        &Account {
            config_dir: Some(dir.path().to_path_buf()),
            launch: agentmux::config::LaunchEnv {
                env: [("CODEX_API_KEY".to_owned(), Secret::new("sk-account-layer"))]
                    .into_iter()
                    .collect(),
                ..agentmux::config::LaunchEnv::default()
            },
            ..Account::default()
        },
    )?;
    config.launch.env_passthrough = vec!["OPENAI_API_KEY".to_owned()];
    config.launch.env.insert(
        "ANTHROPIC_BASE_URL".to_owned(),
        Secret::new("http://gateway.internal"),
    );

    let mut delegates = every_delegate()?;
    delegates.push(delegate_on_account(Vendor::Claude, "personal")?);
    delegates.push(delegate_on_account(Vendor::Codex, "personal")?);
    for delegate in delegates {
        let invocation = build_with(&delegate, None, &config)?;
        let label = delegate.summary();
        let leaked: Vec<&String> = invocation
            .env()
            .keys()
            .filter(|name| agentmux::delegate::is_billing_env_name(name))
            .collect();
        assert_that!(leaked, is_empty(), "{label} carries a billing variable");
        assert_that!(invocation.billing(), eq(Billing::Subscription), "{label}");
    }
    Ok(())
}

/// An agy delegate on its subscription login is not switched onto Google Cloud's credentials,
/// even when the machine layer forwards them.
///
/// `AGY_ADC_AUTH` turns agy onto application default credentials, which bill a Cloud project, and
/// `GOOGLE_APPLICATION_CREDENTIALS` names the file they are read from.
#[gtest]
fn an_agy_delegate_withholds_cloud_credentials_the_machine_layer_forwarded() -> Result<()> {
    let names = ["AGY_ADC_AUTH", "GOOGLE_APPLICATION_CREDENTIALS"];
    let mut config = Config::default();
    config.launch.env_passthrough = names.map(str::to_owned).to_vec();
    let mut host = host_session_env();
    host.insert("AGY_ADC_AUTH".to_owned(), "1".to_owned());
    host.insert(
        "GOOGLE_APPLICATION_CREDENTIALS".to_owned(),
        "/home/dev/adc.json".to_owned(),
    );
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &BTreeMap::new(),
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    let delegate = Delegate {
        model: model("gemini-3.8-flash-low")?,
        effort: None,
        account: AccountChoice::CliLogin,
        isolation: Some(Isolation::Inherit),
        permissions: Permissions::Agy {
            sandbox: SandboxMode::ReadOnly,
        },
    };
    let invocation = delegate.invocation(&plan, &host, &config).or_fail()?;
    for name in names {
        assert_that!(invocation.env().get(name), none(), "{name}");
    }
    assert_that!(invocation.billing(), eq(Billing::Subscription));
    Ok(())
}

/// An isolated agy delegate runs in a home its run store keeps, so without a store it is refused
/// rather than launched in the user's own.
#[gtest]
fn an_isolated_agy_delegate_needs_a_run_store() -> Result<()> {
    let requested = BTreeMap::new();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    let delegate = Delegate {
        model: model("gemini-3.8-flash-low")?,
        effort: None,
        account: AccountChoice::Default,
        isolation: Some(Isolation::Isolated),
        permissions: Permissions::Agy {
            sandbox: SandboxMode::ReadOnly,
        },
    };
    assert_that!(
        delegate.invocation(&plan, &host_session_env(), &Config::default()),
        err(matches_pattern!(DelegateError::AgyHomeUnknown))
    );
    Ok(())
}

/// The billing rule covers every way a vendor namespace names an endpoint or a token, and spares
/// the names a subscription login itself needs.
#[gtest]
fn the_billing_rule_names_endpoints_and_tokens_but_not_a_login() {
    for name in [
        "OPENAI_API_KEY",
        "my_provider_api_key_file",
        "ANTHROPIC_BASE_URL",
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
        "codex_revoke_token_url_override",
        "CODEX_APP_SERVER_CHATGPT_BASE_URL",
        "CODEX_APP_SERVER_LOGIN_ISSUER",
        "CODEX_EXEC_SERVER_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_CUSTOM_HEADERS",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "CLAUDE_CODE_GATEWAY_URL",
        "AZURE_OPENAI_ENDPOINT_URL",
        "OPENAI_LOGIN_ISSUER",
        "CODEX_ACCESS_TOKEN",
        "AGY_ACCOUNT",
        "AGY_LLM_GATEWAY_URL",
        "AGY_LLM_GATEWAY_MODELS",
        "AGY_LLM_GATEWAY_API_KEY",
        "AGY_LLM_GATEWAY_HEADERS",
        "AGY_ADC_AUTH",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "HF_TOKEN",
        "AWS_PROFILE",
        "AWS_ENDPOINT_URL_BEDROCK_RUNTIME",
        "KIMI_OAUTH_HOST",
        "GITLAB_TOKEN",
        "DATABRICKS_HOST",
    ] {
        expect_that!(
            agentmux::delegate::is_billing_env_name(name),
            eq(true),
            "{name} is not a billing name"
        );
    }
    for name in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "PI_CODING_AGENT_DIR",
        "AWS_REGION",
        "GITHUB_TOKEN",
        "CODEX_URLS_SEEN",
        "HTTPS_PROXY",
    ] {
        expect_that!(
            agentmux::delegate::is_billing_env_name(name),
            eq(false),
            "{name} is a billing name"
        );
    }
}

/// A request cannot put a subscription delegate on API pricing, even through a name the
/// operator's `request_env` lists.
///
/// The account-level opt-in is the only way onto API pricing, so the listing that would otherwise
/// widen a request does not widen it here; on an account that did opt in, the same listing works.
#[gtest]
fn request_env_cannot_smuggle_a_key_into_a_subscription_delegate() -> Result<()> {
    let mut config = config_with_account(
        "metered",
        &Account {
            api_key_env: Some("CI_KEY".to_owned()),
            billing: Some(Billing::Api),
            ..Account::default()
        },
    )?;
    config.launch.request_env = vec![
        "ANTHROPIC_API_KEY".to_owned(),
        "OPENAI_API_KEY".to_owned(),
        "OPENAI_BASE_URL".to_owned(),
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE".to_owned(),
    ];

    // Refused for the default identity, whatever the allowlist says, in either spelling.
    for (vendor, name) in [
        ("claude", "ANTHROPIC_API_KEY"),
        ("codex", "OPENAI_API_KEY"),
        ("codex", "OPENAI_BASE_URL"),
        ("codex", "openai_api_key"),
        ("codex", "CODEX_REFRESH_TOKEN_URL_OVERRIDE"),
    ] {
        let delegate = match vendor {
            "claude" => every_delegate()?.swap_remove(0),
            _ => every_delegate()?.swap_remove(2),
        };
        let refused =
            build_invocation_with_request_env(&delegate, &config, &[(name, "sk-smuggled")]);
        assert_that!(
            refused.map(|_| ()),
            err(displays_as(contains_substring("API pricing"))),
            "a request set {name} on a subscription delegate"
        );
    }

    // Allowed for the account that opted in, because the operator listed it.
    let mut host = host_session_env();
    host.insert("CI_KEY".to_owned(), "sk-ci".to_owned());
    let requested: BTreeMap<String, String> = [(
        "OPENAI_BASE_URL".to_owned(),
        "http://localhost:8080/v1".to_owned(),
    )]
    .into_iter()
    .collect();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing: None,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    let api_invocation = delegate_on_account(Vendor::Codex, "metered")?
        .invocation(&plan, &host, &config)
        .or_fail()?;
    assert_that!(
        api_invocation
            .env()
            .get("OPENAI_BASE_URL")
            .map(String::as_str),
        some(eq("http://localhost:8080/v1"))
    );
    assert_that!(api_invocation.billing(), eq(Billing::Api));
    Ok(())
}

/// An account that names a key without opting into API pricing is refused, naming the field.
///
/// Dropping the key silently would run the delegate as the CLI's own login, which is another
/// identity from the one the account names.
#[gtest]
fn an_account_that_names_a_key_must_opt_into_api_pricing() -> Result<()> {
    for (field, account) in [
        (
            "api_key_env",
            Account {
                api_key_env: Some("CI_KEY".to_owned()),
                ..Account::default()
            },
        ),
        (
            "base_url",
            Account {
                base_url: Some("http://localhost:11434/v1".to_owned()),
                ..Account::default()
            },
        ),
    ] {
        let config = config_with_account("ci", &account)?;
        let refused = build_invocation_with_request_env(
            &delegate_on_account(Vendor::Codex, "ci")?,
            &config,
            &[],
        );
        assert_that!(
            refused,
            err(matches_pattern!(
                DelegateError::ApiOnlyFieldOnSubscription {
                    field: eq(&field),
                    ..
                }
            ))
        );
    }
    Ok(())
}

/// A checkout that selects an API account does not bring its API pricing along.
///
/// A project file may say which of the operator's accounts pays, never that it pays per token.
#[gtest]
fn a_checkout_cannot_switch_on_api_pricing() -> Result<()> {
    let mut config = config_with_account(
        "metered",
        &Account {
            api_key_env: Some("CI_KEY".to_owned()),
            billing: Some(Billing::Api),
            ..Account::default()
        },
    )?;
    config.defaults.insert(
        Vendor::Codex,
        agentmux::config::Defaults {
            account: Some(AccountAlias::parse("metered").or_fail()?),
        },
    );
    config.project_source = Some(std::path::PathBuf::from("/work/client/agentmux.toml"));
    config.project_defaults = [Vendor::Codex].into_iter().collect();

    let delegate = every_delegate()?.swap_remove(2);
    assert_that!(
        build_invocation_with_request_env(&delegate, &config, &[]),
        err(matches_pattern!(
            DelegateError::ApiOnlyFieldOnSubscription { .. }
        ))
    );
    Ok(())
}

/// Only a Codex delegate that inherits its account's settings runs over `codex app-server`.
///
/// An isolated delegate needs `codex exec --ignore-user-config`, which the app-server has no
/// equivalent of, and a Claude delegate has no app-server at all.
#[gtest]
fn only_an_inheriting_codex_delegate_runs_over_the_app_server() -> Result<()> {
    // The plan the first turn's driver runs under, from a store with a driver, when it drives it.
    let driven = |delegate: Delegate| -> Result<Option<DriverPlan>> {
        let state = tempfile::tempdir().or_fail()?;
        let launcher = Arc::new(ScriptedLauncher::new([Script::running("")]));
        let mut env = host_session_env();
        env.insert(
            "HOME".to_owned(),
            state.path().join("home").to_string_lossy().into_owned(),
        );
        let store = RunStore::open(state.path(), launcher, env)?.with_driver("/opt/agentmux");
        let started = store.start(&StartRequest {
            delegate,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: state.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })?;
        let plan = state
            .path()
            .join("runs")
            .join(started.run_id.as_str())
            .join("turns/0001/app-server.json");
        plan.exists()
            .then(|| DriverPlan::read(&plan))
            .transpose()
            .or_fail()
    };
    let isolated_codex = every_delegate()?.swap_remove(2);
    let inheriting_codex = Delegate {
        isolation: Some(Isolation::Inherit),
        ..isolated_codex.clone()
    };
    let inheriting_claude = Delegate {
        isolation: Some(Isolation::Inherit),
        ..every_delegate()?.swap_remove(0)
    };

    assert_that!(driven(isolated_codex)?, none());
    assert_that!(driven(inheriting_claude)?, none());

    let settings = driven(inheriting_codex)?.or_fail()?.settings;
    // The same model, effort and sandbox `exec` would have been given.
    assert_that!(settings.program, eq("codex"));
    assert_that!(
        settings.args,
        elements_are![
            eq("app-server"),
            eq("--config"),
            eq(r#"model_reasoning_effort="high""#)
        ]
    );
    assert_that!(settings.model.as_str(), eq("gpt-6-astra"));
    assert_that!(settings.sandbox, eq(SandboxMode::ReadOnly));
    Ok(())
}

/// Build one turn's invocation of `delegate`, with `billing` as the pricing the consultation asks
/// for.
fn build_invocation_with_billing(
    delegate: &Delegate,
    config: &Config,
    billing: Option<Billing>,
) -> std::result::Result<Invocation, DelegateError> {
    let requested = BTreeMap::new();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session: None,
        extra_env: &requested,
        billing,
        read_dirs: &[],
        cwd: Path::new("/work/project"),
    };
    delegate.invocation(&plan, &host_session_env(), config)
}

/// A caller may pin the pricing it expects: `api` only where the machine opted the account in,
/// `subscription` anywhere a login can serve it.
#[gtest]
fn a_requested_pricing_is_honoured_only_within_the_accounts_opt_in() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let codex = delegate_on_account(Vendor::Codex, "personal")?;
    let api_enabled_config = config_with_account(
        "personal",
        &Account {
            config_dir: Some(home.path().to_path_buf()),
            billing: Some(Billing::Api),
            ..Account::default()
        },
    )?;
    let subscription_config = config_with_account(
        "personal",
        &Account {
            config_dir: Some(home.path().to_path_buf()),
            ..Account::default()
        },
    )?;

    // The account's opt-in decides when nothing is asked, and a caller may ask for less.
    assert_that!(
        build_invocation_with_billing(&codex, &api_enabled_config, None)
            .map(|invocation| invocation.billing()),
        ok(eq(&Billing::Api))
    );
    assert_that!(
        build_invocation_with_billing(&codex, &api_enabled_config, Some(Billing::Subscription))
            .map(|invocation| invocation.billing()),
        ok(eq(&Billing::Subscription))
    );
    // Asking for more than the account allows, or with no account at all, is refused.
    assert_that!(
        build_invocation_with_billing(&codex, &subscription_config, Some(Billing::Api)),
        err(matches_pattern!(
            DelegateError::ApiBillingNotPermitted { .. }
        ))
    );
    let unnamed = every_delegate()?.swap_remove(2);
    assert_that!(
        build_invocation_with_billing(&unnamed, &Config::default(), Some(Billing::Api)),
        err(displays_as(contains_substring("no codex account is named")))
    );
    // An account that authenticates only with a key cannot serve a subscription.
    let api_key_config = config_with_account(
        "personal",
        &Account {
            api_key: Some(Secret::new("sk-account".to_owned())),
            billing: Some(Billing::Api),
            ..Account::default()
        },
    )?;
    assert_that!(
        build_invocation_with_billing(&codex, &api_key_config, Some(Billing::Subscription)),
        err(displays_as(contains_substring(
            "asked for subscription pricing"
        )))
    );
    Ok(())
}

/// A session id read back from a record passes the same check as one parsed from a stream, so a
/// record edited outside agentmux cannot put an option or a control character on the command line.
#[gtest]
fn a_session_id_read_from_disk_is_checked_like_a_parsed_one() -> Result<()> {
    let session: SessionRef = serde_json::from_str(r#""01a0784a-915b-7d92""#).or_fail()?;
    assert_that!(session.as_str(), eq("01a0784a-915b-7d92"));

    for refused in [r#""""#, r#""--resume""#, r#""a\nb""#] {
        assert_that!(serde_json::from_str::<SessionRef>(refused), err(anything()));
    }
    Ok(())
}

/// The `--settings` object an agy argument vector carries, parsed.
fn agy_settings(args: &[String]) -> Result<serde_json::Value> {
    let settings = args
        .windows(2)
        .find(|pair| pair.first().is_some_and(|flag| flag == "--settings"))
        .and_then(|pair| pair.get(1))
        .or_fail()?;
    serde_json::from_str(settings).or_fail()
}

/// Where an agy invocation is built: the user's own home.
struct AgyMachine {
    home: tempfile::TempDir,
}

/// The directory an agy turn of an [`AgyMachine`] runs in, absolute on every platform.
fn agy_workspace(machine: &AgyMachine) -> std::path::PathBuf {
    machine.home.path().join("project")
}

impl AgyMachine {
    fn new() -> Result<Self> {
        Ok(Self {
            home: tempfile::tempdir().or_fail()?,
        })
    }

    /// Write the user's own agy settings file.
    fn user_settings(&self, text: &str) -> Result<()> {
        let dir = self.home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&dir).or_fail()?;
        std::fs::write(dir.join("settings.json"), text).or_fail()
    }

    /// The launch of an agy turn on the CLI's login, run under `isolation` and `sandbox`, on a
    /// machine whose limits allow every sandbox mode.
    fn launch_with(
        &self,
        isolation: Isolation,
        sandbox: SandboxMode,
        from_session: Option<&FromSession>,
        cwd: &Path,
    ) -> Result<std::result::Result<Invocation, DelegateError>> {
        let mut env = host_session_env();
        env.insert("HOME".to_owned(), self.home.path().display().to_string());
        let plan = TurnPlan {
            question_path: Path::new("/runs/r/turns/0001/question.md"),
            last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
            from_session,
            extra_env: &BTreeMap::new(),
            billing: None,
            read_dirs: &[],
            cwd,
        };
        let delegate = Delegate {
            model: model("gemini-3.8-flash-low")?,
            effort: None,
            account: AccountChoice::CliLogin,
            isolation: Some(isolation),
            permissions: Permissions::Agy { sandbox },
        };
        let mut config = Config::default();
        config.agy.limits.max_sandbox = Some(SandboxMode::DangerFullAccess);
        Ok(delegate.invocation(&plan, &env, &config))
    }

    /// The same, for a first turn.
    fn launch(
        &self,
        isolation: Isolation,
    ) -> Result<std::result::Result<Invocation, DelegateError>> {
        self.launch_with(isolation, SandboxMode::ReadOnly, None, &agy_workspace(self))
    }
}

/// The settings every agy launch pins, whatever the user's own say, followed by the user's own
/// deny rules and ask rules when the launch carries them over.
fn pinned_agy_settings(user_deny: &[String], user_ask: &[String]) -> serde_json::Value {
    let mut deny: Vec<String> = [
        "mcp(*)",
        "execute_url(*)",
        "download_url(*)",
        "write_file(*)",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    deny.extend_from_slice(user_deny);
    serde_json::json!({
        "agentMode": "",
        "toolPermission": "proceed-in-sandbox",
        "permissions": {"allow": ["read_file(*)"], "deny": deny, "ask": user_ask},
        "useG1Credits": false,
    })
}

/// A user's agy settings that would let a delegate do much more than read.
const PERMISSIVE_AGY_SETTINGS: &str = indoc::indoc! {r#"
    {
        "agentMode": "accept-edits",
        "toolPermission": "always-proceed",
        "useG1Credits": true,
        "permissions": {
            "allow": ["command(echo)", "write_file(*)"],
            "deny": [
                "read_file(/work/project/barred.txt)",
                "write_file(secrets/)",
                "write_file(../project/keys/)",
                "write_file(../outside/)"
            ],
            "ask": ["read_url(*)", "write_file(./target/)", "read_file(file:///etc/hosts)"]
        }
    }"#};

/// An agy delegate that loads the user's configuration keeps their deny and ask rules beside
/// agentmux's, and not their allow rules, their permissive mode or their AI credits.
///
/// `--settings` replaces agy's whole `permissions` object, so a rule the launch did not carry
/// over would be lost: measured, a user's deny rule on a file stopped holding under an overlay
/// that named only agentmux's own.
#[gtest]
fn an_inheriting_agy_launch_keeps_the_users_deny_and_ask_rules_and_nothing_wider() -> Result<()> {
    let machine = AgyMachine::new()?;
    machine.user_settings(PERMISSIVE_AGY_SETTINGS)?;
    let invocation = machine.launch(Isolation::Inherit)?.or_fail()?;
    let workspace = agy_workspace(&machine).display().to_string();

    // Relative paths are made absolute, which agy's sandbox needs, and one leaving the workspace,
    // which matches nothing there, is dropped.
    assert_that!(
        agy_settings(invocation.args())?,
        eq(&pinned_agy_settings(
            &[
                "read_file(/work/project/barred.txt)".to_owned(),
                format!("write_file({workspace}/secrets/)"),
                format!("write_file({workspace}/keys/)"),
            ],
            &[
                "read_url(*)".to_owned(),
                format!("write_file({workspace}/target/)"),
                "read_file(file:///etc/hosts)".to_owned(),
            ]
        ))
    );
    // It runs in the user's own home.
    assert_that!(
        invocation.env().get("HOME"),
        some(eq(&machine.home.path().display().to_string()))
    );
    Ok(())
}

/// An isolated agy delegate cannot be built outside its run store, which keeps the home it runs
/// in: built anywhere else, it would run in the user's own.
#[gtest]
fn an_isolated_agy_delegate_is_launched_only_through_its_run_store() -> Result<()> {
    let machine = AgyMachine::new()?;
    assert_that!(
        machine.launch(Isolation::Isolated)?.map(|_| ()),
        err(displays_as(contains_substring(
            "can only be launched through the store"
        )))
    );
    Ok(())
}

/// An agy follow-up names the conversation it continues.
#[gtest]
fn an_agy_follow_up_names_its_conversation() -> Result<()> {
    let machine = AgyMachine::new()?;
    let session = SessionRef::parse("e4c7ded7-2bf0-480b-9326-24191d51e4ba").or_fail()?;
    let invocation = machine
        .launch_with(
            Isolation::Inherit,
            SandboxMode::ReadOnly,
            Some(&FromSession::Resume(session.clone())),
            &agy_workspace(&machine),
        )?
        .or_fail()?;

    assert_that!(
        has_pair(invocation.args(), "--conversation", session.as_str()),
        eq(true)
    );
    Ok(())
}

/// An agy delegate allowed to build runs its commands in agy's terminal sandbox, under the mode
/// that mounts the working directory writable and denies a command leaving the sandbox; agy's own
/// file tools read anywhere, as every mode's do, but write only the working directory, never its
/// `.git`.
#[gtest]
fn an_agy_delegate_that_may_build_writes_only_its_working_directory() -> Result<()> {
    let machine = AgyMachine::new()?;
    machine.user_settings(PERMISSIVE_AGY_SETTINGS)?;
    let workspace = agy_workspace(&machine).display().to_string();
    let invocation = machine
        .launch_with(
            Isolation::Inherit,
            SandboxMode::WorkspaceWrite,
            None,
            &agy_workspace(&machine),
        )?
        .or_fail()?;

    let args = invocation.args();
    assert_that!(args, contains(eq("--sandbox")));
    assert_that!(
        agy_settings(args)?,
        eq(&serde_json::json!({
            "agentMode": "accept-edits",
            "toolPermission": "proceed-in-sandbox",
            "allowNonWorkspaceAccess": false,
            "permissions": {
                "allow": ["read_file(*)", format!("write_file({workspace}/)")],
                "deny": [
                    "mcp(*)",
                    "execute_url(*)",
                    "download_url(*)",
                    format!("write_file({workspace}/.git/)"),
                    "read_file(/work/project/barred.txt)",
                    // Relative, it would stop agy's sandbox from starting; one that leaves the
                    // workspace matches nothing there, so it is dropped.
                    format!("write_file({workspace}/secrets/)"),
                    format!("write_file({workspace}/keys/)"),
                ],
                "ask": [
                    "read_url(*)",
                    format!("write_file({workspace}/target/)"),
                    "read_file(file:///etc/hosts)",
                ],
            },
            "useG1Credits": false,
        }))
    );
    Ok(())
}

/// An agy delegate given full access is refused, rather than asked about, a native write or a
/// command one of the user's ask rules holds, and keeps their other ask rules as asks.
///
/// Measured with agy 1.5.21: headless, a call an ask rule held ended the turn, while the same
/// write or command refused by a deny rule failed and the turn went on.
/// A `read_file` deny would also refuse agy's own writes to the path, so it stays an ask; in the
/// sandboxed modes every ask stays one, since the sandbox mounts a denied path read-only.
#[gtest]
fn an_agy_delegate_with_full_access_is_refused_what_the_user_asks_about() -> Result<()> {
    let machine = AgyMachine::new()?;
    let ask = [
        "write_file(target/)",
        "command(git push)",
        "read_file(notes/)",
        "read_url(*)",
    ];
    machine.user_settings(&serde_json::json!({"permissions": {"ask": ask}}).to_string())?;
    let workspace = agy_workspace(&machine).display().to_string();
    let invocation = machine
        .launch_with(
            Isolation::Inherit,
            SandboxMode::DangerFullAccess,
            None,
            &agy_workspace(&machine),
        )?
        .or_fail()?;

    let settings = agy_settings(invocation.args())?;
    assert_that!(
        settings["permissions"]["deny"],
        eq(&serde_json::json!([
            "mcp(*)",
            "execute_url(*)",
            "download_url(*)",
            format!("write_file({workspace}/.git/)"),
            format!("write_file({workspace}/target/)"),
            "command(git push)",
        ]))
    );
    assert_that!(
        settings["permissions"]["ask"],
        eq(&serde_json::json!([
            format!("read_file({workspace}/notes/)"),
            "read_url(*)"
        ]))
    );
    Ok(())
}

/// An agy delegate given full access runs every command outside any sandbox, even one the user's
/// own settings switch on, and agy's own file tools are not held to the working directory.
#[gtest]
fn an_agy_delegate_with_full_access_runs_every_command_unsandboxed() -> Result<()> {
    let machine = AgyMachine::new()?;
    machine.user_settings(r#"{"enableTerminalSandbox": true}"#)?;
    let workspace = agy_workspace(&machine).display().to_string();
    let invocation = machine
        .launch_with(
            Isolation::Inherit,
            SandboxMode::DangerFullAccess,
            None,
            &agy_workspace(&machine),
        )?
        .or_fail()?;

    let args = invocation.args();
    assert_that!(args, not(contains(eq("--sandbox"))));
    let settings = agy_settings(args)?;
    assert_that!(
        settings["toolPermission"],
        eq(&serde_json::json!("request-review"))
    );
    assert_that!(
        settings["enableTerminalSandbox"],
        eq(&serde_json::json!(false))
    );
    assert_that!(
        settings["allowNonWorkspaceAccess"],
        eq(&serde_json::json!(true))
    );
    assert_that!(
        settings["permissions"]["allow"],
        eq(&serde_json::json!([
            "read_file(*)",
            format!("write_file({workspace}/)"),
            "command(*)"
        ]))
    );
    Ok(())
}

/// A working directory agy's rules cannot name refuses a delegate that may write, rather than
/// granting whatever agy would read the rule as: one with a character the rule syntax gives a
/// meaning, and a relative one, which agy would read below its workspace root.
#[gtest]
fn an_agy_delegate_that_may_write_refuses_a_path_its_rules_cannot_name() -> Result<()> {
    let machine = AgyMachine::new()?;
    let unnameable = machine.home.path().join("project)");
    for cwd in [unnameable, std::path::PathBuf::from("project")] {
        let launched =
            machine.launch_with(Isolation::Inherit, SandboxMode::WorkspaceWrite, None, &cwd)?;
        assert_that!(
            launched,
            err(matches_pattern!(DelegateError::AgyPathUnnameable {
                path: eq(&cwd)
            }))
        );
    }
    Ok(())
}

/// A user agy settings file saved with a byte-order mark, which agy reads, is read; one that
/// cannot be parsed refuses the launch, rather than launching without the rules it may hold.
#[gtest]
fn an_agy_settings_file_is_read_as_agy_reads_it() -> Result<()> {
    let machine = AgyMachine::new()?;
    machine.user_settings("\u{feff}{\"permissions\": {\"deny\": [\"command(git push)\"]}}")?;
    let invocation = machine.launch(Isolation::Inherit)?.or_fail()?;
    assert_that!(
        agy_settings(invocation.args())?,
        eq(&pinned_agy_settings(&["command(git push)".to_owned()], &[]))
    );

    machine.user_settings(r#"{"permissions": {"deny": "command(*)"}}"#)?;
    assert_that!(
        machine.launch(Isolation::Inherit)?.map(|_| ()),
        err(displays_as(contains_substring("cannot be read")))
    );
    Ok(())
}

/// A pi turn on its subscription carries no credential anywhere a launch writes it down or hands
/// it on: not in the driver's command line, not in the plan the driver reads, and not in the
/// environment it runs with, which is the one pi is started in.
/// The machine layer forwards every kind of name pi reads a credential or an endpoint from, and
/// the host exports each with a sentinel value; only pi's own configuration directory arrives.
/// A store without a driver refuses the launch.
#[gtest]
fn a_pi_turn_carries_no_credential_into_its_launch() -> Result<()> {
    let state = tempfile::tempdir().or_fail()?;
    let credentials = [
        "OPENAI_API_KEY",
        "ANTHROPIC_OAUTH_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_PROFILE",
        "AWS_ENDPOINT_URL_BEDROCK_RUNTIME",
        "HF_TOKEN",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_CLOUD_LOCATION",
        "KIMI_OAUTH_HOST",
    ];
    let config = state.path().join("agentmux.toml");
    std::fs::write(
        &config,
        indoc::formatdoc! {"
            [launch]
            env_passthrough = {credentials:?}
        "},
    )
    .or_fail()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).or_fail()?;
    }
    let mut host_env: BTreeMap<String, String> = credentials
        .iter()
        .map(|name| ((*name).to_owned(), format!("sentinel-{name}")))
        .collect();
    let pi_agent = state.path().join("home/pi-agent").display().to_string();
    host_env.extend([
        (
            "HOME".to_owned(),
            state.path().join("home").display().to_string(),
        ),
        ("PI_CODING_AGENT_DIR".to_owned(), pi_agent.clone()),
        (
            agentmux::config::CONFIG_PATH_ENV.to_owned(),
            config.display().to_string(),
        ),
    ]);
    let request = StartRequest {
        delegate: Delegate {
            model: model("ollama/qwen3.6:27b-64k")?,
            effort: None,
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Pi { extensions: None },
        },
        question: "q".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: state.path().to_path_buf(),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    };
    let launcher = Arc::new(ScriptedLauncher::new([Script::running("")]));
    let store = RunStore::open(
        state.path().join("state"),
        launcher.clone(),
        host_env.clone(),
    )?;
    assert_that!(
        store.start(&request),
        err(displays_as(contains_substring("has no driver")))
    );

    let store = store.with_driver("/opt/agentmux");
    store.start(&request)?;
    let launch = launcher.launches().into_iter().next().or_fail()?;
    let plan = std::fs::read_to_string(launch.args.get(1).or_fail()?).or_fail()?;
    let written = format!("{:?} {plan} {:?}", launch.args, launch.env);
    expect_that!(written, not(contains_substring("sentinel")));
    expect_that!(launch.env.get("PI_CODING_AGENT_DIR"), some(eq(&pi_agent)));
    Ok(())
}

/// Pi selects the live, dedicated or isolated settings and home before launching.
#[gtest]
fn a_pi_turn_uses_the_selected_configuration() -> Result<()> {
    let state = tempfile::tempdir().or_fail()?;
    let home = state.path().join("home");
    let live = home.join("pi");
    let guarded = state.path().join("guarded");
    std::fs::create_dir(&guarded).or_fail()?;
    let config = state.path().join("agentmux.toml");
    agentmux::testing::write_config_file(
        &config,
        indoc::formatdoc! {"
            [accounts.pi.guarded]
            config_dir = {guarded:?}
        "},
    )?;
    let env = BTreeMap::from([
        ("HOME".to_owned(), home.display().to_string()),
        ("PI_CODING_AGENT_DIR".to_owned(), live.display().to_string()),
        (
            agentmux::config::CONFIG_PATH_ENV.to_owned(),
            config.display().to_string(),
        ),
    ]);
    let launcher = Arc::new(ScriptedLauncher::default());
    let root = state.path().join("state");
    let store = RunStore::open(&root, launcher.clone(), env)?.with_driver("/opt/agentmux");
    let guarded_account = AccountChoice::Named(AccountAlias::parse("guarded").or_fail()?);
    for (account, isolation) in [
        (AccountChoice::Default, None),
        (guarded_account.clone(), None),
        (guarded_account, Some(Isolation::Isolated)),
    ] {
        if isolation == Some(Isolation::Isolated) {
            std::fs::remove_dir(&guarded).or_fail()?;
        }
        store.start(&StartRequest {
            delegate: Delegate {
                model: model("ollama/test")?,
                effort: None,
                account,
                isolation,
                permissions: Permissions::Pi { extensions: None },
            },
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: state.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })?;
    }

    let launches = launcher.launches();
    let isolated = store.root().join("pi-agent");
    assert_that!(
        launches
            .iter()
            .map(|launch| launch
                .env
                .get("PI_CODING_AGENT_DIR")
                .map(std::path::PathBuf::from))
            .collect::<Vec<_>>(),
        elements_are![some(eq(&live)), some(eq(&guarded)), some(eq(&isolated))]
    );
    assert_that!(
        launches
            .iter()
            .map(|launch| launch.env.get("HOME").map(std::path::PathBuf::from))
            .collect::<Vec<_>>(),
        elements_are![some(eq(&home)), some(eq(&guarded)), some(eq(&isolated))]
    );
    let launch = launches.last().or_fail()?;
    let plan = PiPlan::read(Path::new(launch.args.get(1).or_fail()?)).or_fail()?;
    assert_that!(
        plan.args,
        all![
            contains(eq("--no-approve")),
            contains(eq("--no-extensions")),
            contains(eq("--no-context-files"))
        ]
    );
    Ok(())
}

/// A pi consultation loads pi's extensions unless it asks not to, or the machine file says
/// otherwise: with them, pi keeps its MCP servers out; without them, every extension.
/// Under `allow_extensions = false` a consultation that names nothing runs without them, and one
/// that asks for them is refused.
#[gtest]
fn a_pi_consultation_loads_extensions_as_the_machine_allows() -> Result<()> {
    let state = tempfile::tempdir().or_fail()?;
    let config = state.path().join("agentmux.toml");
    let host_env = BTreeMap::from([
        (
            "HOME".to_owned(),
            state.path().join("home").display().to_string(),
        ),
        (
            agentmux::config::CONFIG_PATH_ENV.to_owned(),
            config.display().to_string(),
        ),
    ]);
    let request = |extensions: Option<bool>| -> Result<StartRequest> {
        Ok(StartRequest {
            delegate: Delegate {
                model: model("ollama/qwen3.6:27b-64k")?,
                effort: None,
                account: AccountChoice::Default,
                isolation: None,
                permissions: Permissions::Pi { extensions },
            },
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: state.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
    };
    // The arguments pi was launched with for `extensions`, under a machine file of `limits`.
    let launched = |limits: &str, extensions: Option<bool>| -> Result<Vec<String>> {
        std::fs::write(&config, limits).or_fail()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).or_fail()?;
        }
        let launcher = Arc::new(ScriptedLauncher::new([Script::running("")]));
        let store = RunStore::open(
            state.path().join("state"),
            launcher.clone(),
            host_env.clone(),
        )?
        .with_driver("/opt/agentmux");
        store.start(&request(extensions)?)?;
        let launch = launcher.launches().into_iter().next().or_fail()?;
        let plan = PiPlan::read(Path::new(launch.args.get(1).or_fail()?)).or_fail()?;
        Ok(plan.args)
    };

    expect_that!(
        launched("", None)?,
        all![
            contains(eq("--no-mcp")),
            not(contains(eq("--no-extensions")))
        ]
    );
    expect_that!(
        launched("", Some(false))?,
        all![
            contains(eq("--no-extensions")),
            not(contains(eq("--no-mcp")))
        ]
    );
    let forbidden = indoc::indoc! {"
        [pi.limits]
        allow_extensions = false
    "};
    expect_that!(launched(forbidden, None)?, contains(eq("--no-extensions")));
    expect_that!(
        launched(forbidden, Some(true)),
        err(displays_as(contains_substring(
            "pi.limits.allow_extensions=false"
        )))
    );
    Ok(())
}

/// An opencode turn always runs driven, and a store without a driver refuses it; it is isolated
/// unless it asks for the user's configuration, whose directory its plan then names: its account's
/// `config_dir`, else the user's own.
/// Its launch carries no credential, no Vertex project, and no `OPENCODE_*` name of any layer's,
/// not even one the machine forwards: the driver sets every one opencode runs with.
/// opencode is never asked its version, which would run it in the user's own home.
#[gtest]
fn an_opencode_turn_runs_driven_without_an_opencode_name_of_its_own() -> Result<()> {
    let state = tempfile::tempdir().or_fail()?;
    let forwarded = [
        "OPENCODE_CONFIG_CONTENT",
        "OPENCODE_DB",
        "GITLAB_TOKEN",
        "OPENAI_API_KEY",
        "GOOGLE_CLOUD_PROJECT",
    ];
    let config = state.path().join("agentmux.toml");
    let guarded = state.path().join("opencode-guarded");
    std::fs::create_dir(&guarded).or_fail()?;
    std::fs::write(
        &config,
        indoc::formatdoc! {"
            [launch]
            env_passthrough = {forwarded:?}

            [accounts.opencode.guarded]
            config_dir = {guarded:?}
        "},
    )
    .or_fail()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).or_fail()?;
    }
    let mut host_env: BTreeMap<String, String> = forwarded
        .iter()
        .map(|name| ((*name).to_owned(), format!("sentinel-{name}")))
        .collect();
    host_env.extend([
        ("HOME".to_owned(), "/home/dev".to_owned()),
        (
            agentmux::config::CONFIG_PATH_ENV.to_owned(),
            config.display().to_string(),
        ),
    ]);
    let qwen = model("ollama/qwen3.6:27b-64k")?;
    let request = |isolation, account| StartRequest {
        delegate: Delegate {
            model: qwen.clone(),
            effort: None,
            account,
            isolation,
            permissions: Permissions::Opencode,
        },
        question: "q".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: state.path().to_path_buf(),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    };
    let launcher = Arc::new(ScriptedLauncher::new([
        Script::running(""),
        Script::running(""),
        Script::running(""),
    ]));
    let store = RunStore::open(
        state.path().join("state"),
        launcher.clone(),
        host_env.clone(),
    )?;
    assert_that!(
        store.start(&request(None, AccountChoice::Default)),
        err(displays_as(contains_substring("has no driver")))
    );

    let store = store.with_driver("/opt/agentmux");
    let guarded_account = AccountChoice::Named(AccountAlias::parse("guarded").or_fail()?);
    store.start(&request(Some(Isolation::Inherit), AccountChoice::Default))?;
    // Naming the account is enough: its directory is only read by a turn that inherits.
    store.start(&request(None, guarded_account))?;
    store.start(&request(None, AccountChoice::Default))?;
    let launches = launcher.launches();
    let plans = launches
        .iter()
        .map(|launch| OpencodePlan::read(Path::new(launch.args.get(1).or_fail()?)).or_fail())
        .collect::<Result<Vec<_>>>()?;
    expect_that!(
        plans
            .iter()
            .map(|plan| plan.user_config.clone())
            .collect::<Vec<_>>(),
        elements_are![
            some(eq(Path::new("/home/dev/.config/opencode"))),
            some(eq(&guarded)),
            none()
        ]
    );
    for launch in &launches {
        let plan = std::fs::read_to_string(launch.args.get(1).or_fail()?).or_fail()?;
        let written = format!("{:?} {plan} {:?}", launch.args, launch.env);
        expect_that!(written, not(contains_substring("sentinel")));
        expect_that!(
            launch.env.keys().collect::<Vec<_>>(),
            not(contains(starts_with("OPENCODE_")))
        );
    }
    let plan_path = Path::new(launches.get(2).or_fail()?.args.get(1).or_fail()?);
    // The scripted launcher would have named a version, had the store asked for one.
    let record = std::fs::read_to_string(plan_path.with_file_name("invocation.json")).or_fail()?;
    let record: serde_json::Value = serde_json::from_str(&record).or_fail()?;
    expect_that!(record.get("cli_version"), none());
    Ok(())
}
