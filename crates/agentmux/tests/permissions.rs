//! What a delegate loads and may do: the machine file's defaults and limits, how a request is held
//! to them, and what each CLI is then told.
//!
//! A limit is the owner's ceiling and a request beyond it is refused, never lowered to fit, so
//! these tests pin both halves: what a request that fits launches with, and that one that does not
//! fit launches nothing at all.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::appserver::DriverPlan;
use agentmux::config::{Config, ConfigError, PermissionRefusal};
use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountAlias, AccountChoice, Delegate, DelegateError, Effort, FromSession, Invocation,
    Isolation, ModelId, PermissionOptions, Permissions, SessionRef, TurnPlan, Vendor,
};
use agentmux::run::{ListFilter, NotResumable, Retention, RunError, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher, fixtures};
use agentmux::vendor::claude::{ClaudePermissionMode, ClaudePermissions, ClaudeTool};
use agentmux::vendor::codex::{CodexPermissions, codex_supports_permission_profiles};
use googletest::prelude::*;
use strum::VariantArray as _;

/// Where every machine file in these tests claims to live, so a refusal can be checked to name it.
const MACHINE_FILE: &str = "/home/dev/.config/agentmux/agentmux.toml";

/// The owner's own machine file, as issue #9 proposes it.
const OWNER_FILE: &str = indoc::indoc! {r#"
    [codex.defaults]
    ignore_user_config = false
    sandbox = "read_only"
    network_access = true

    [codex.limits]
    allow_user_config = true
    max_sandbox = "workspace_write"
    allow_network = true

    [claude.defaults]
    ignore_user_config = true
    permission_mode = "plan"

    [claude.limits]
    allowed_permission_modes = ["plan", "default", "acceptEdits", "dontAsk", "auto"]
"#};

/// A configuration parsed from `text`, as the machine file at [`MACHINE_FILE`].
fn machine(text: &str) -> Result<Config> {
    let mut config: Config = toml::from_str(text).or_fail()?;
    config.source = Some(PathBuf::from(MACHINE_FILE));
    Ok(config)
}

fn codex(sandbox: Option<SandboxMode>, network_access: Option<bool>) -> Result<Delegate> {
    Ok(Delegate {
        model: ModelId::parse("gpt-6.1-sol").or_fail()?,
        effort: Some(Effort::parse("high").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox,
            network_access,
        }),
    })
}

fn claude(permissions: ClaudePermissions) -> Result<Delegate> {
    Ok(Delegate {
        model: ModelId::parse("claude-opus-5").or_fail()?,
        effort: Some(Effort::parse("xhigh").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(permissions),
    })
}

fn tools(names: &[&str]) -> Result<Vec<ClaudeTool>> {
    ClaudeTool::parse_all(names).or_fail()
}

fn host_env() -> BTreeMap<String, String> {
    [("PATH", "/usr/bin"), ("HOME", "/home/dev")]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// Build one turn of `delegate` under `config`, taking up `from_session` when given.
fn build(
    delegate: &Delegate,
    config: &Config,
    from_session: Option<&FromSession>,
) -> std::result::Result<Invocation, DelegateError> {
    let extra_env = BTreeMap::new();
    let plan = TurnPlan {
        question_path: Path::new("/runs/r/turns/0001/question.md"),
        last_message_path: Path::new("/runs/r/turns/0001/last-message.md"),
        from_session,
        extra_env: &extra_env,
        billing: None,
        read_dirs: &[],
        cwd: &std::env::temp_dir(),
    };
    delegate.invocation(&plan, &host_env(), config)
}

/// Whether `args` holds `flag` followed by exactly `value`.
fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2).any(|pair| {
        pair.first().is_some_and(|f| f == flag) && pair.get(1).is_some_and(|v| v == value)
    })
}

/// The name of the permission profile `args` select, when they select one.
fn profile_of(args: &[String]) -> Option<String> {
    args.iter().find_map(|arg| {
        arg.strip_prefix(r#"default_permissions=""#)
            .and_then(|rest| rest.strip_suffix('"'))
            .map(ToOwned::to_owned)
    })
}

/// The limit a refused launch names, when a limit refused it.
fn refusal_of(error: &DelegateError) -> Option<&PermissionRefusal> {
    match error {
        DelegateError::Permission(refusal) => Some(refusal),
        _ => None,
    }
}

/// The limit a refused consultation names, when a limit refused it.
fn run_refusal_of(error: &RunError) -> Option<&PermissionRefusal> {
    match error {
        RunError::Delegate(error) => refusal_of(error),
        _ => None,
    }
}

fn has(args: &[String], arg: &str) -> bool {
    args.iter().any(|candidate| candidate == arg)
}

/// The owner's file reads as written, says nothing this build does not read, and lists what it
/// allows in the one line every report prints.
#[gtest]
fn the_owners_file_reads_as_written() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let path = home.path().join("agentmux.toml");
    agentmux::testing::write_config_file(&path, OWNER_FILE).or_fail()?;
    let env: BTreeMap<String, String> = [(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    )]
    .into_iter()
    .collect();

    let config = Config::load(&env, home.path()).or_fail()?;

    assert_that!(config.unknown, is_empty());
    assert_that!(config.codex.defaults.network_access, some(eq(true)));
    // `default` is Claude Code's older name for its manual mode.
    assert_that!(
        config.claude.limits.allowed_permission_modes,
        some(contains(eq(&ClaudePermissionMode::Manual)))
    );
    assert_that!(
        config.describe_permissions(Vendor::Codex),
        eq(
            "ignore_user_config=false allow_user_config=true sandbox=read_only \
            network_access=true max_sandbox=workspace_write allow_network=true"
        )
    );
    assert_that!(
        config.describe_permissions(Vendor::Claude),
        eq(
            "ignore_user_config=true allow_user_config=true permission_mode=plan \
            allowed_permission_modes=manual,acceptEdits,plan,dontAsk,auto limits.allowed_tools=none"
        )
    );
    Ok(())
}

/// Without a machine file, both vendors load the user's configuration, Codex runs read-only and
/// leaves its network to Codex, Claude runs in plan mode, and neither full access nor bypassing
/// Claude's permissions can be asked for.
#[gtest]
fn without_a_file_the_built_in_defaults_and_limits_apply() {
    let config = Config::default();
    assert_that!(
        config.describe_permissions(Vendor::Codex),
        eq(
            "ignore_user_config=false allow_user_config=true sandbox=read_only \
            network_access=unset max_sandbox=workspace_write allow_network=true"
        )
    );
    assert_that!(
        config.describe_permissions(Vendor::Claude),
        eq(
            "ignore_user_config=false allow_user_config=true permission_mode=plan \
            allowed_permission_modes=manual,acceptEdits,plan,dontAsk,auto limits.allowed_tools=none"
        )
    );
    // opencode skips the user's configuration unless asked to load it.
    assert_that!(
        config.describe_permissions(Vendor::Opencode),
        eq("ignore_user_config=true allow_user_config=true tools=read,grep,glob")
    );
}

/// A misspelled permission key is reported like any other, and the file still loads.
#[gtest]
fn a_misspelled_permission_key_is_reported() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    agentmux::testing::write_config_file(
        home.path().join("agentmux.toml"),
        indoc::indoc! {r#"
            [codex.limits]
            max_sandox = "read_only"
        "#},
    )
    .or_fail()?;
    let env: BTreeMap<String, String> = [(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    )]
    .into_iter()
    .collect();

    let config = Config::load(&env, home.path()).or_fail()?;

    let keys: Vec<&str> = config.unknown.iter().map(|key| key.key.as_str()).collect();
    assert_that!(keys, elements_are![eq(&"codex.limits.max_sandox")]);
    Ok(())
}

/// A checked-out file may not decide what a delegate may do, in either direction: neither its
/// defaults nor its limits.
#[gtest]
fn a_project_file_that_sets_permissions_is_refused() -> Result<()> {
    for table in [
        indoc::indoc! {r#"
            [codex.defaults]
            sandbox = "workspace_write"
        "#},
        indoc::indoc! {"
            [codex.limits]
            allow_network = true
        "},
        indoc::indoc! {r#"
            [claude.defaults]
            permission_mode = "acceptEdits"
        "#},
        indoc::indoc! {r#"
            [claude.limits]
            allowed_permission_modes = ["bypassPermissions"]
        "#},
    ] {
        let home = tempfile::tempdir().or_fail()?;
        let repo = home.path().join("work/cloned");
        std::fs::create_dir_all(repo.join(".git")).or_fail()?;
        agentmux::testing::write_config_file(repo.join("agentmux.toml"), table).or_fail()?;
        let env: BTreeMap<String, String> = [(
            "HOME".to_owned(),
            home.path().to_string_lossy().into_owned(),
        )]
        .into_iter()
        .collect();

        let error = Config::load(&env, &repo).err().or_fail()?;

        assert_that!(
            error,
            matches_pattern!(ConfigError::ProjectFileOversteps { .. }),
            "{table}"
        );
    }
    Ok(())
}

/// Defaults the same file's limits refuse are refused when the file is read, because every
/// consultation relying on them would be.
#[gtest]
fn defaults_their_own_limits_refuse_are_refused_at_load() -> Result<()> {
    let cases = [
        (
            indoc::indoc! {r#"
                [codex.defaults]
                sandbox = "danger_full_access"
            "#},
            "codex.defaults",
        ),
        (
            indoc::indoc! {"
                [codex.defaults]
                network_access = true
                [codex.limits]
                allow_network = false
            "},
            "codex.defaults",
        ),
        (
            indoc::indoc! {"
                [codex.defaults]
                ignore_user_config = false
                [codex.limits]
                allow_user_config = false
            "},
            "codex.defaults.ignore_user_config",
        ),
        // Plan mode is agentmux's own default, and this list leaves it out.
        (
            indoc::indoc! {r#"
                [claude.limits]
                allowed_permission_modes = ["acceptEdits"]
            "#},
            "claude.defaults",
        ),
        (
            indoc::indoc! {r#"
                [claude.defaults]
                allowed_tools = ["WebFetch"]
                [claude.limits]
                allowed_tools = []
            "#},
            "claude.defaults",
        ),
        (
            indoc::indoc! {r#"
                [accounts.codex.personal]
                config_dir = "/tmp"
                inherit_settings = true
                [codex.limits]
                allow_user_config = false
            "#},
            "accounts.codex.personal.inherit_settings",
        ),
        (
            indoc::indoc! {"
                [pi.defaults]
                enable_extensions = true
                [pi.limits]
                allow_extensions = false
            "},
            "pi.defaults",
        ),
    ];
    for (text, setting) in cases {
        let home = tempfile::tempdir().or_fail()?;
        agentmux::testing::write_config_file(home.path().join("agentmux.toml"), text).or_fail()?;
        let env: BTreeMap<String, String> = [(
            "HOME".to_owned(),
            home.path().to_string_lossy().into_owned(),
        )]
        .into_iter()
        .collect();

        let error = Config::load(&env, home.path()).err().or_fail()?;

        assert_that!(
            error,
            matches_pattern!(ConfigError::DefaultBeyondLimit {
                setting: contains_substring(setting),
                ..
            }),
            "{text}"
        );
    }
    // The limit that rules inheriting out makes isolation what nobody choosing means, which is
    // no contradiction.
    let config = machine(indoc::indoc! {"
        [codex.limits]
        allow_user_config = false
    "})?;
    assert_that!(
        codex(None, None)?.resolved_isolation(&config),
        eq(Isolation::Isolated)
    );
    Ok(())
}

/// `ignore_user_config` and its inverse `inherit_settings` name one choice, and a request that
/// spells it both ways must agree with itself.
#[gtest]
fn the_two_isolation_spellings_must_agree() -> Result<()> {
    assert_that!(
        Isolation::from_spellings(Some(true), None),
        ok(some(eq(&Isolation::Isolated)))
    );
    assert_that!(
        Isolation::from_spellings(None, Some(true)),
        ok(some(eq(&Isolation::Inherit)))
    );
    // Matching inverse values are one choice spelled twice.
    assert_that!(
        Isolation::from_spellings(Some(false), Some(true)),
        ok(some(eq(&Isolation::Inherit)))
    );
    assert_that!(Isolation::from_spellings(None, None), ok(none()));
    let conflict = Isolation::from_spellings(Some(true), Some(true))
        .err()
        .or_fail()?;
    assert_that!(
        conflict.to_string(),
        eq(
            "conflicting settings: ignore_user_config=true and inherit_settings=true. Supply only \
            one spelling, or matching inverse values."
        )
    );
    Ok(())
}

/// The caller decides first, then the account, then the vendor's default, and loading the user's
/// configuration is what is left.
#[gtest]
fn isolation_is_decided_by_the_caller_then_the_account_then_the_defaults() -> Result<()> {
    let personal = AccountAlias::parse("personal").or_fail()?;
    let named = |delegate: Delegate| Delegate {
        account: AccountChoice::Named(personal.clone()),
        ..delegate
    };
    let config = machine(indoc::indoc! {r#"
        [accounts.codex.personal]
        config_dir = "/tmp"
        inherit_settings = true

        [codex.defaults]
        ignore_user_config = true
    "#})?;

    // The vendor's default, for a delegate whose account says nothing.
    assert_that!(
        codex(None, None)?.resolved_isolation(&config),
        eq(Isolation::Isolated)
    );
    // The account's own preference wins over the vendor's default.
    assert_that!(
        named(codex(None, None)?).resolved_isolation(&config),
        eq(Isolation::Inherit)
    );
    // The caller wins over both.
    assert_that!(
        Delegate {
            isolation: Some(Isolation::Isolated),
            ..named(codex(None, None)?)
        }
        .resolved_isolation(&config),
        eq(Isolation::Isolated)
    );
    // With nothing configured, the user's configuration loads.
    assert_that!(
        codex(None, None)?.resolved_isolation(&Config::default()),
        eq(Isolation::Inherit)
    );
    Ok(())
}

/// An agy delegate's isolation is decided as the others' are: `[agy.defaults]` names the default,
/// its one account may prefer otherwise, and `[agy.limits]` refuses loading the user's
/// configuration.
#[gtest]
fn agy_isolation_is_configured_as_the_other_vendors_is() -> Result<()> {
    let agy = || -> Result<Delegate> {
        Ok(Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Agy {
                sandbox: agentmux::delegate::SandboxMode::ReadOnly,
            },
        })
    };
    let config = machine(indoc::indoc! {r#"
        [accounts.agy.personal]
        description = "Google AI Pro"
        inherit_settings = true
        [defaults.agy]
        account = "personal"

        [agy.defaults]
        ignore_user_config = true
    "#})?;
    assert_that!(
        Delegate {
            account: AccountChoice::CliLogin,
            ..agy()?
        }
        .resolved_isolation(&config),
        eq(Isolation::Isolated)
    );
    assert_that!(
        Delegate {
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            ..agy()?
        }
        .resolved_isolation(&config),
        eq(Isolation::Inherit)
    );

    let config = machine(indoc::indoc! {"
        [agy.limits]
        allow_user_config = false
    "})?;
    assert_that!(agy()?.resolved_isolation(&config), eq(Isolation::Isolated));
    assert_that!(
        Delegate {
            isolation: Some(Isolation::Inherit),
            ..agy()?
        }
        .held_to_limits(&config)
        .map(|_| ()),
        err(displays_as(contains_substring("allow_user_config")))
    );
    Ok(())
}

/// An opencode delegate skips the user's configuration unless the caller or `[opencode.defaults]`
/// asks for it, and `[opencode.limits]` refuses loading it.
#[gtest]
fn an_opencode_delegate_loads_the_users_configuration_only_when_asked() -> Result<()> {
    let opencode = |isolation| -> Result<Delegate> {
        Ok(Delegate {
            model: ModelId::parse("ollama/qwen3.6:27b-64k").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation,
            permissions: Permissions::Opencode,
        })
    };
    assert_that!(
        opencode(None)?.resolved_isolation(&machine("")?),
        eq(Isolation::Isolated)
    );
    let inheriting = machine(indoc::indoc! {"
        [opencode.defaults]
        ignore_user_config = false
    "})?;
    assert_that!(
        opencode(None)?.resolved_isolation(&inheriting),
        eq(Isolation::Inherit)
    );
    let forbidden = machine(indoc::indoc! {"
        [opencode.limits]
        allow_user_config = false
    "})?;
    assert_that!(
        opencode(Some(Isolation::Inherit))?
            .held_to_limits(&forbidden)
            .map(|_| ()),
        err(displays_as(contains_substring(
            "opencode.limits.allow_user_config=false"
        )))
    );

    // An opencode account names a configuration directory and nothing else: its providers, and
    // their keys, are the machine file's.
    let home = tempfile::tempdir().or_fail()?;
    agentmux::testing::write_config_file(
        home.path().join("agentmux.toml"),
        indoc::indoc! {r#"
            [accounts.opencode.keyed]
            config_dir = "/tmp"
            api_key_env = "OPENAI_API_KEY"
        "#},
    )
    .or_fail()?;
    let env = BTreeMap::from([(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    )]);
    assert_that!(
        Config::load(&env, home.path()),
        err(displays_as(contains_substring(
            "sets more than a `config_dir`"
        )))
    );
    agentmux::testing::write_config_file(
        home.path().join("agentmux.toml"),
        indoc::indoc! {r#"
            [accounts.opencode.guarded]
            config_dir = "opencode-guarded"
        "#},
    )
    .or_fail()?;
    assert_that!(
        Config::load(&env, home.path()),
        err(displays_as(contains_substring("relative `config_dir`")))
    );
    Ok(())
}

/// Each Codex sandbox and network choice reaches `codex exec` in the spelling that release takes,
/// on a new session and on a resume or a fork, which refuse `--sandbox`.
#[gtest]
fn codex_sandbox_and_network_reach_exec_on_start_and_resume() -> Result<()> {
    let config = Config::default();
    let session = SessionRef::parse("01a0784a-915b-7d92-a381-b53d765296c4").or_fail()?;

    let (resume, fork) = (
        FromSession::Resume(session.clone()),
        FromSession::Fork(session),
    );
    for (label, resume) in [
        ("start", None),
        ("resume", Some(&resume)),
        ("fork", Some(&fork)),
    ] {
        let sandbox_flag = |args: &[String], mode: &str| {
            if resume.is_some() {
                has_pair(args, "--config", &format!(r#"sandbox_mode="{mode}""#))
            } else {
                has_pair(args, "--sandbox", mode)
            }
        };

        // Read-only, network left to Codex: the legacy mode and nothing else.
        let read_only =
            build(&codex(Some(SandboxMode::ReadOnly), None)?, &config, resume).or_fail()?;
        let args = read_only.args();
        assert_that!(sandbox_flag(args, "read-only"), eq(true), "{label}");
        assert_that!(*args, each(not(contains_substring("network"))), "{label}");

        // Workspace-write with a network choice either way.
        for network in [false, true] {
            let invocation = build(
                &codex(Some(SandboxMode::WorkspaceWrite), Some(network))?,
                &config,
                resume,
            )
            .or_fail()?;
            let args = invocation.args();
            assert_that!(sandbox_flag(args, "workspace-write"), eq(true), "{label}");
            assert_that!(
                has_pair(
                    args,
                    "--config",
                    &format!("sandbox_workspace_write.network_access={network}")
                ),
                eq(true),
                "{label} {network}"
            );
        }

        // Read-only with network: a profile of this launch's own, defined and selected, and no
        // legacy sandbox flag beside it, which would drop the profile.
        let networked = build(
            &codex(Some(SandboxMode::ReadOnly), Some(true))?,
            &config,
            resume,
        )
        .or_fail()?;
        let args = networked.args();
        let profile = profile_of(args).or_fail()?;
        assert_that!(
            has_pair(
                args,
                "--config",
                &format!(
                    r#"permissions.{profile}={{extends=":read-only",network={{enabled=true}}}}"#
                )
            ),
            eq(true),
            "{label}"
        );
        assert_that!(
            has_pair(
                args,
                "--config",
                &format!(r#"default_permissions="{profile}""#)
            ),
            eq(true),
            "{label}"
        );
        assert_that!(has(args, "--sandbox"), eq(false), "{label}");
        assert_that!(*args, each(not(starts_with("sandbox_mode="))), "{label}");

        // Read-only without network is the legacy read-only mode, which has none.
        let offline = build(
            &codex(Some(SandboxMode::ReadOnly), Some(false))?,
            &config,
            resume,
        )
        .or_fail()?;
        assert_that!(
            sandbox_flag(offline.args(), "read-only"),
            eq(true),
            "{label}"
        );
        assert_that!(
            offline
                .args()
                .iter()
                .any(|arg| arg.contains("default_permissions")),
            eq(false),
            "{label}"
        );
    }
    Ok(())
}

/// The profile a read-only turn with network runs under is named afresh for every launch, so no
/// configuration file can define one of the same name in advance and have codex merge its own
/// entries, such as a filesystem write grant, into it.
#[gtest]
fn every_launch_names_its_own_permission_profile() -> Result<()> {
    let delegate = codex(Some(SandboxMode::ReadOnly), Some(true))?;
    let session =
        FromSession::Resume(SessionRef::parse("01a0784a-915b-7d92-a381-b53d765296c4").or_fail()?);
    let names = [
        profile_of(build(&delegate, &Config::default(), None).or_fail()?.args()).or_fail()?,
        profile_of(build(&delegate, &Config::default(), None).or_fail()?.args()).or_fail()?,
        profile_of(
            build(&delegate, &Config::default(), Some(&session))
                .or_fail()?
                .args(),
        )
        .or_fail()?,
    ];
    let [first, second, resumed] = &names;
    assert_that!(first, starts_with("agentmux_ro_"));
    // A name a user's `[permissions.<name>.filesystem]` could have been written for is never
    // reused: not by another start, and not by a resume of the same session.
    assert_that!(first, not(eq(second)));
    assert_that!(first, not(eq(resumed)));
    assert_that!(second, not(eq(resumed)));
    Ok(())
}

/// Every `codex exec` turn pins the approval policy and the reviewer, new or resumed, isolated or
/// not, because codex drops its own headless `never` when the loaded configuration names the
/// `auto_review` reviewer, and an approval would let a command out of the sandbox.
#[gtest]
fn every_exec_turn_pins_unattended_approval() -> Result<()> {
    let session =
        FromSession::Resume(SessionRef::parse("01a0784a-915b-7d92-a381-b53d765296c4").or_fail()?);
    for resume in [None, Some(&session)] {
        for isolation in [Isolation::Inherit, Isolation::Isolated] {
            for network in [None, Some(true)] {
                let delegate = Delegate {
                    isolation: Some(isolation),
                    ..codex(Some(SandboxMode::ReadOnly), network)?
                };
                let invocation = build(&delegate, &Config::default(), resume).or_fail()?;
                let args = invocation.args();
                let label = format!("{resume:?} {isolation:?} {network:?}");
                assert_that!(
                    has_pair(args, "--config", r#"approval_policy="never""#),
                    eq(true),
                    "{label}"
                );
                assert_that!(
                    has_pair(args, "--config", r#"approvals_reviewer="user""#),
                    eq(true),
                    "{label}"
                );
            }
        }
    }
    Ok(())
}

/// Loading the user's configuration and skipping it differ in exactly the isolation flags, and
/// the sandbox is passed either way, so the user's own `sandbox_mode` never decides it.
#[gtest]
fn a_codex_delegate_that_loads_the_user_config_still_gets_its_sandbox() -> Result<()> {
    let config = Config::default();
    let inheriting = build(&codex(None, None)?, &config, None).or_fail()?;
    let isolated = build(
        &Delegate {
            isolation: Some(Isolation::Isolated),
            ..codex(None, None)?
        },
        &config,
        None,
    )
    .or_fail()?;

    assert_that!(has(inheriting.args(), "--ignore-user-config"), eq(false));
    assert_that!(has(inheriting.args(), "features.hooks=false"), eq(false));
    assert_that!(
        has_pair(inheriting.args(), "--sandbox", "read-only"),
        eq(true)
    );
    assert_that!(has(isolated.args(), "--ignore-user-config"), eq(true));
    assert_that!(has(isolated.args(), "features.hooks=false"), eq(true));
    assert_that!(
        has_pair(isolated.args(), "--sandbox", "read-only"),
        eq(true)
    );
    Ok(())
}

/// A limit that forbids network switches off a network nobody chose, rather than leaving it to
/// the user's own configuration.
#[gtest]
fn a_network_ban_switches_off_a_network_nobody_chose() -> Result<()> {
    let config = machine(indoc::indoc! {"
        [codex.limits]
        allow_network = false
    "})?;
    let invocation = build(
        &codex(Some(SandboxMode::WorkspaceWrite), None)?,
        &config,
        None,
    )
    .or_fail()?;
    assert_that!(
        has_pair(
            invocation.args(),
            "--config",
            "sandbox_workspace_write.network_access=false"
        ),
        eq(true)
    );
    Ok(())
}

/// A request beyond a limit is refused in the words the caller retries from, naming the limit and
/// the file, and is never lowered to fit.
#[gtest]
fn a_request_beyond_a_limit_is_refused_naming_the_limit_and_the_file() -> Result<()> {
    let config = machine(indoc::indoc! {r#"
        [codex.limits]
        max_sandbox = "workspace_write"
        allow_network = false
        allow_user_config = false

        [codex.defaults]
        ignore_user_config = true
    "#})?;
    let refusal = |delegate: Delegate| -> Result<String> {
        Ok(build(&delegate, &config, None).err().or_fail()?.to_string())
    };

    assert_that!(
        refusal(codex(Some(SandboxMode::DangerFullAccess), None)?)?,
        eq(&format!(
            "cannot launch codex: sandbox=\"danger_full_access\" exceeds \
             codex.limits.max_sandbox=\"workspace_write\" in {MACHINE_FILE}. Request \
             sandbox=\"workspace_write\" or \"read_only\". Only the owner can raise this limit."
        ))
    );
    assert_that!(
        refusal(codex(None, Some(true))?)?,
        eq(&format!(
            "cannot launch codex: network_access=true is forbidden by \
             codex.limits.allow_network=false in {MACHINE_FILE}. Request network_access=false. \
             Only the owner can change this limit."
        ))
    );
    assert_that!(
        refusal(Delegate {
            isolation: Some(Isolation::Inherit),
            ..codex(None, None)?
        })?,
        eq(&format!(
            "cannot launch codex: ignore_user_config=false is forbidden by \
             codex.limits.allow_user_config=false in {MACHINE_FILE}. Request \
             ignore_user_config=true."
        ))
    );
    Ok(())
}

/// Full access and bypassing Claude's permissions are the owner's to allow: refused by default,
/// launched as asked once the machine file allows them.
#[gtest]
fn the_dangerous_modes_need_the_owner() -> Result<()> {
    let danger = codex(Some(SandboxMode::DangerFullAccess), None)?;
    let bypass = claude(ClaudePermissions {
        permission_mode: Some(ClaudePermissionMode::BypassPermissions),
        ..ClaudePermissions::default()
    })?;

    // Refused by agentmux's own limits, saying where another can be set.
    let refused = build(&danger, &Config::default(), None).err().or_fail()?;
    assert_that!(
        refusal_of(&refused),
        some(matches_pattern!(
            PermissionRefusal::SandboxBeyondLimit { .. }
        ))
    );
    assert_that!(
        refused.to_string(),
        contains_substring("agentmux's built-in limit")
    );
    let refused = build(&bypass, &Config::default(), None).err().or_fail()?;
    assert_that!(
        refused.to_string(),
        contains_substring(
            "cannot launch claude: permission_mode=\"bypassPermissions\" is not in \
             claude.limits.allowed_permission_modes"
        )
    );

    // Allowed by the owner, launched exactly as asked.
    let allowed = machine(indoc::indoc! {r#"
        [codex.limits]
        max_sandbox = "danger_full_access"

        [claude.limits]
        allowed_permission_modes = ["plan", "bypassPermissions"]
    "#})?;
    let launched = build(&danger, &allowed, None).or_fail()?;
    assert_that!(
        has_pair(launched.args(), "--sandbox", "danger-full-access"),
        eq(true)
    );
    let launched = build(&bypass, &allowed, None).or_fail()?;
    assert_that!(
        has_pair(launched.args(), "--permission-mode", "bypassPermissions"),
        eq(true)
    );
    // Full access has no network switch, so a request to switch it off is refused.
    let offline_danger = build(
        &codex(Some(SandboxMode::DangerFullAccess), Some(false))?,
        &allowed,
        None,
    )
    .err()
    .or_fail()?;
    assert_that!(
        refusal_of(&offline_danger),
        some(eq(&PermissionRefusal::FullAccessCannotDenyNetwork))
    );
    Ok(())
}

/// A Claude delegate's permission mode and tool lists reach the CLI as chosen, and only the lists
/// that were chosen are passed, so a delegate that loads the user's settings keeps the user's
/// own rules otherwise.
#[gtest]
fn claude_permissions_reach_the_cli() -> Result<()> {
    let config = machine(indoc::indoc! {r#"
        [claude.limits]
        allowed_tools = ["WebFetch", "Bash(cargo check *)"]
    "#})?;
    let chosen = claude(ClaudePermissions {
        permission_mode: Some(ClaudePermissionMode::DontAsk),
        tools: Some(tools(&["Read", "Grep", "WebFetch"])?),
        allowed_tools: Some(tools(&["WebFetch", "Bash(cargo check *)"])?),
        disallowed_tools: Some(tools(&["Bash(git push *)"])?),
    })?;
    let invocation = build(&chosen, &config, None).or_fail()?;
    let args = invocation.args();
    assert_that!(has_pair(args, "--permission-mode", "dontAsk"), eq(true));
    assert_that!(has_pair(args, "--tools", "Read,Grep,WebFetch"), eq(true));
    assert_that!(
        has_pair(args, "--allowedTools", "WebFetch,Bash(cargo check *)"),
        eq(true)
    );
    assert_that!(
        has_pair(args, "--disallowedTools", "Bash(git push *)"),
        eq(true)
    );

    // Nothing chosen: plan mode and the read-only list, and no rule lists at all.
    let defaulted = build(&claude(ClaudePermissions::default())?, &config, None).or_fail()?;
    let args = defaulted.args();
    assert_that!(has_pair(args, "--permission-mode", "plan"), eq(true));
    assert_that!(
        has_pair(
            args,
            "--tools",
            "Bash,Read,Grep,Glob,WebFetch,WebSearch,AskUserQuestion"
        ),
        eq(true)
    );
    assert_that!(has(args, "--allowedTools"), eq(false));
    assert_that!(has(args, "--disallowedTools"), eq(false));

    // An empty tool list offers none.
    let none_offered = claude(ClaudePermissions {
        tools: Some(Vec::new()),
        ..ClaudePermissions::default()
    })?;
    let invocation = build(&none_offered, &config, None).or_fail()?;
    assert_that!(has_pair(invocation.args(), "--tools", ""), eq(true));

    // A rule cannot smuggle a second entry past the comma that separates them.
    assert_that!(ClaudeTool::parse("Read,Write"), err(anything()));
    Ok(())
}

/// A caller preapproves only the Claude calls the machine file allows: the ones its limits name,
/// or the ones its defaults preapprove when no limit is set.
#[gtest]
fn a_caller_preapproves_only_the_calls_the_owner_allows() -> Result<()> {
    let preapproving = |names: &[&str]| -> Result<Delegate> {
        claude(ClaudePermissions {
            allowed_tools: Some(tools(names)?),
            ..ClaudePermissions::default()
        })
    };

    // No machine file: nothing may be preapproved, and the refusal says where to allow it.
    let refused = build(&preapproving(&["WebFetch"])?, &Config::default(), None)
        .err()
        .or_fail()?;
    assert_that!(
        refused.to_string(),
        eq(
            "cannot launch claude: allowed_tools=\"WebFetch\" is not in \
             claude.limits.allowed_tools (agentmux's built-in limit; a machine agentmux.toml can \
             set another). Request allowed_tools=[]. Only the owner can change this limit."
        )
    );
    assert_that!(
        build(&preapproving(&[])?, &Config::default(), None),
        ok(anything())
    );

    let limited = machine(indoc::indoc! {r#"
        [claude.limits]
        allowed_tools = ["WebFetch", "Bash(git *)"]
    "#})?;
    let defaulted = machine(indoc::indoc! {r#"
        [claude.defaults]
        allowed_tools = ["WebFetch", "Bash(git *)"]
    "#})?;
    for config in [&limited, &defaulted] {
        let launched = build(&preapproving(&["Bash(git *)"])?, config, None).or_fail()?;
        assert_that!(
            has_pair(launched.args(), "--allowedTools", "Bash(git *)"),
            eq(true)
        );
        // Rules are compared as written, so one that a listed rule covers is refused too.
        let refused = build(
            &preapproving(&["WebFetch", "Bash(git diff *)"])?,
            config,
            None,
        )
        .err()
        .or_fail()?;
        assert_that!(
            refused.to_string(),
            all![
                contains_substring(r#"allowed_tools="Bash(git diff *)" is not in"#),
                contains_substring(format!("claude.limits.allowed_tools in {MACHINE_FILE}")),
                contains_substring(r#"Request allowed_tools=["WebFetch", "Bash(git *)"]."#),
            ]
        );
    }
    Ok(())
}

/// An agy delegate may build within agentmux's own limit, as a Codex one may, and run unconfined
/// only once the machine file raises `agy.limits.max_sandbox`.
#[gtest]
fn an_agy_delegate_writes_only_where_the_owner_allows_it() -> Result<()> {
    let agy = |sandbox| -> Result<Delegate> {
        Ok(Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Agy { sandbox },
        })
    };

    assert_that!(
        build(&agy(SandboxMode::WorkspaceWrite)?, &Config::default(), None),
        ok(anything())
    );
    let refused = build(
        &agy(SandboxMode::DangerFullAccess)?,
        &Config::default(),
        None,
    )
    .err()
    .or_fail()?;
    assert_that!(
        refused.to_string(),
        contains_substring(
            "cannot launch agy: sandbox=\"danger_full_access\" exceeds \
             agy.limits.max_sandbox=\"workspace_write\""
        )
    );

    let config = machine(indoc::indoc! {r#"
        [agy.limits]
        max_sandbox = "danger_full_access"
    "#})?;
    assert_that!(
        build(&agy(SandboxMode::DangerFullAccess)?, &config, None),
        ok(anything())
    );
    Ok(())
}

/// An agy builder is refused where agy's terminal sandbox cannot start, which would refuse every
/// command it ran, and the refusal quotes agy's own reason; a read-only consultation still runs.
#[gtest]
fn an_agy_builder_is_refused_where_its_sandbox_cannot_start() -> Result<()> {
    let reason = "AppArmor restricts unprivileged user namespaces";
    let agy = |sandbox| -> Result<Delegate> {
        Ok(Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Agy { sandbox },
        })
    };
    let launcher = ScriptedLauncher::new([Script::completed(fixtures::AGY_TOOL_USE)])
        .with_agy_sandbox_unavailable(reason);
    let machine = Machine::new("", launcher)?;

    let refused = machine
        .store
        .start(&machine.request(agy(SandboxMode::WorkspaceWrite)?));
    assert_that!(
        refused,
        err(matches_pattern!(RunError::AgySandboxUnavailable {
            reason: eq(reason)
        }))
    );
    assert_that!(
        machine
            .store
            .start(&machine.request(agy(SandboxMode::ReadOnly)?)),
        ok(anything())
    );
    Ok(())
}

/// An agy turn that may build runs headless even where ACP is the launch, since over ACP agy
/// 1.5.23 leaves a sandboxed command's working directory read-only; reviewers and full access
/// still run over ACP, where their turns can be steered.
#[gtest]
fn an_agy_builder_runs_headless_where_others_run_over_acp() -> Result<()> {
    let agy = |sandbox| -> Result<Delegate> {
        Ok(Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Agy { sandbox },
        })
    };
    let launcher = ScriptedLauncher::new(
        std::iter::repeat_with(|| Script::completed(fixtures::AGY_TOOL_USE)).take(3),
    )
    .with_cli_version("1.5.23");
    let Machine {
        store,
        launcher,
        home,
        _state,
        ..
    } = Machine::new(
        indoc::indoc! {r#"
            [agy.limits]
            max_sandbox = "danger_full_access"
        "#},
        launcher,
    )?;
    let store = store.with_driver("/usr/bin/agentmux");

    for &sandbox in SandboxMode::VARIANTS {
        store.start(&StartRequest {
            delegate: agy(sandbox)?,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: home.path().join("project"),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })?;
    }
    // ACP turns start the driver's `agy-acp`; a headless turn is agy's own stream-json CLI.
    let launches: Vec<(bool, bool)> = launcher
        .launches()
        .iter()
        .map(|launch| {
            (
                launch.args.first().is_some_and(|arg| arg == "agy-acp"),
                launch.has_flag_with("--output-format", "stream-json"),
            )
        })
        .collect();
    assert_that!(
        launches,
        elements_are![eq(&(true, false)), eq(&(false, true)), eq(&(true, false))]
    );
    Ok(())
}

/// `sandbox` is an agy option as well as a Codex one, and an agy record written before agentmux
/// kept it reads as the read-only mode that record ran under.
#[gtest]
fn sandbox_is_an_agy_option_too() -> Result<()> {
    let sandbox = PermissionOptions {
        sandbox: Some(SandboxMode::WorkspaceWrite),
        ..PermissionOptions::default()
    };
    let started = Delegate::from_parts(
        Vendor::Agy,
        "gemini-3.8-flash-low",
        None,
        None,
        sandbox.clone(),
    )
    .or_fail()?;
    assert_that!(
        started.permissions,
        eq(&Permissions::Agy {
            sandbox: SandboxMode::WorkspaceWrite
        })
    );
    assert_that!(
        Delegate::from_parts(Vendor::Claude, "opus", None, None, sandbox),
        err(matches_pattern!(DelegateError::NotForVendor {
            option: eq(&"sandbox"),
            ..
        }))
    );

    let recorded: Permissions = serde_json::from_str(r#"{"vendor": "agy"}"#).or_fail()?;
    assert_that!(
        recorded,
        eq(&Permissions::Agy {
            sandbox: SandboxMode::ReadOnly
        })
    );
    Ok(())
}

/// An option of the other vendor is refused rather than ignored, both at the start and on a
/// follow-up.
#[gtest]
fn an_option_for_the_other_vendor_is_refused() -> Result<()> {
    let network = PermissionOptions {
        network_access: Some(true),
        ..PermissionOptions::default()
    };
    let mode = PermissionOptions {
        permission_mode: Some(ClaudePermissionMode::Plan),
        ..PermissionOptions::default()
    };

    assert_that!(
        Delegate::from_parts(Vendor::Claude, "opus", None, None, network.clone()),
        err(matches_pattern!(DelegateError::NotForVendor {
            option: eq(&"network_access"),
            ..
        }))
    );
    assert_that!(
        Delegate::from_parts(Vendor::Codex, "sol", None, None, mode.clone()),
        err(matches_pattern!(DelegateError::NotForVendor {
            option: eq(&"permission_mode"),
            ..
        }))
    );
    assert_that!(
        codex(None, None)?.with_options(mode),
        err(matches_pattern!(DelegateError::NotForVendor { .. }))
    );
    assert_that!(
        claude(ClaudePermissions::default())?.with_options(network.clone()),
        err(matches_pattern!(DelegateError::NotForVendor { .. }))
    );

    // A model that cannot be used is the first thing a start is refused for.
    assert_that!(
        Delegate::from_parts(Vendor::Claude, "-opus", None, None, network),
        err(matches_pattern!(DelegateError::Argument {
            field: eq(&"model"),
            ..
        }))
    );
    Ok(())
}

/// A follow-up on a consultation that is still running is refused for that, which tells the
/// caller to wait, before an option of the other vendor is.
#[gtest]
fn a_running_consultation_is_refused_before_a_foreign_option() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new([Script::running("")]))?;
    let started = machine
        .store
        .start(&machine.request(claude(ClaudePermissions::default())?))?;

    let refused = machine.store.follow_up_with(
        &started.run_id,
        "again",
        &[],
        PermissionOptions {
            network_access: Some(false),
            ..PermissionOptions::default()
        },
        None,
    );

    assert_that!(
        refused,
        err(matches_pattern!(RunError::NotResumable(matches_pattern!(
            NotResumable::StillRunning { .. }
        ))))
    );
    Ok(())
}

/// A delegate that may write its working directory is refused one that holds where agentmux
/// reads its machine file or its state directory, at the start and on a follow-up that would
/// start writing there; one that only reads is not.
#[gtest]
fn a_writer_is_refused_a_working_directory_holding_agentmuxs_policy() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new(codex_turns(3)))?;
    let writer = codex(Some(SandboxMode::WorkspaceWrite), None)?;
    let in_dir = |delegate: &Delegate, cwd: &Path| StartRequest {
        cwd: cwd.to_path_buf(),
        ..machine.request(delegate.clone())
    };

    // The home holds the machine file, and the state directory's parent holds the store.
    assert_that!(
        machine.store.start(&in_dir(&writer, machine.home.path())),
        err(matches_pattern!(RunError::WorkingDirectoryHoldsPolicy {
            what: eq(&"where agentmux reads its machine file"),
            ..
        }))
    );
    let store_parent = machine.store.root().parent().or_fail()?.to_path_buf();
    assert_that!(
        machine.store.start(&in_dir(&writer, &store_parent)),
        err(matches_pattern!(RunError::WorkingDirectoryHoldsPolicy {
            what: eq(&"agentmux's state directory"),
            ..
        }))
    );

    // Reading there is fine, and so is writing a project beside the machine file.
    let reader = machine
        .store
        .start(&in_dir(&codex(None, None)?, machine.home.path()))?;
    assert_that!(
        machine.store.start(&machine.request(writer)),
        ok(anything())
    );

    // A follow-up that would start writing where the reader ran is refused before it launches.
    let refused = machine.store.follow_up_with(
        &reader.run_id,
        "now write it",
        &[],
        PermissionOptions {
            sandbox: Some(SandboxMode::WorkspaceWrite),
            ..PermissionOptions::default()
        },
        None,
    );
    assert_that!(
        refused,
        err(matches_pattern!(RunError::WorkingDirectoryHoldsPolicy {
            what: eq(&"where agentmux reads its machine file"),
            ..
        }))
    );
    Ok(())
}

/// A symlink on the way to the machine file counts where the link is: a writer in the checkout
/// holding one could replace it, and with it the file the next turn reads. That holds for a link
/// in the path's directories, for one a link outside the checkout leads to, and for a link through
/// a directory the checkout could create.
#[cfg(unix)]
#[gtest]
fn a_writer_is_refused_a_checkout_holding_a_link_to_the_machine_file() -> Result<()> {
    let outside = tempfile::tempdir().or_fail()?;
    let checkout = tempfile::tempdir().or_fail()?;
    let file = outside.path().join("agentmux.toml");
    agentmux::testing::write_config_file(&file, "").or_fail()?;
    // A directory link in the checkout, and a file link outside it leading to one in it.
    std::os::unix::fs::symlink(outside.path(), checkout.path().join("policy")).or_fail()?;
    std::os::unix::fs::symlink(&file, checkout.path().join("current.toml")).or_fail()?;
    let entry = outside.path().join("entry.toml");
    std::os::unix::fs::symlink(checkout.path().join("current.toml"), &entry).or_fail()?;
    // A fallback in a home of its own, linked through a directory the checkout does not have
    // yet: creating it would activate the link, whatever its `..` would leave once it exists.
    let home = tempfile::tempdir().or_fail()?;
    let through_missing = checkout.path().join("generated").join("..").join("..");
    std::os::unix::fs::symlink(
        through_missing.join("policy.toml"),
        home.path().join("agentmux.toml"),
    )
    .or_fail()?;

    for (name, config) in [
        (
            "AGENTMUX_CONFIG",
            checkout.path().join("policy").join("agentmux.toml"),
        ),
        ("AGENTMUX_CONFIG", entry),
        ("HOME", home.path().to_path_buf()),
    ] {
        let state = tempfile::tempdir().or_fail()?;
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            (name.to_owned(), config.to_string_lossy().into_owned()),
        ]);
        let launcher = Arc::new(ScriptedLauncher::new(codex_turns(1)));
        let store = RunStore::open(state.path(), launcher, env)?;
        let started = store.start(&StartRequest {
            delegate: codex(Some(SandboxMode::WorkspaceWrite), None)?,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: checkout.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        });
        assert_that!(
            started,
            err(matches_pattern!(RunError::WorkingDirectoryHoldsPolicy {
                what: eq(&"where agentmux reads its machine file"),
                ..
            })),
            "{}",
            config.display()
        );
    }
    Ok(())
}

/// A working directory is recorded with its symlinks resolved, so the turns that check it and
/// the launches that run in it use one place, which re-pointing a link cannot move.
#[cfg(unix)]
#[gtest]
fn a_working_directory_is_recorded_where_its_links_lead() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new(codex_turns(1)))?;
    let link = machine.home.path().join("link");
    std::os::unix::fs::symlink(machine.home.path().join("project"), &link).or_fail()?;

    let started = machine.store.start(&StartRequest {
        cwd: link,
        ..machine.request(codex(None, None)?)
    })?;

    assert_that!(
        started.cwd,
        eq(&machine
            .home
            .path()
            .join("project")
            .canonicalize()
            .or_fail()?)
    );
    Ok(())
}

/// A Codex builder writes only its working directory and the temporary directories Codex adds:
/// `writable_roots` is emptied, so the user's configuration cannot add a place, and a temporary
/// directory overlapping agentmux's state directory, around it or inside it, is excluded.
#[gtest]
fn a_codex_builder_cannot_write_a_temporary_directory_overlapping_agentmuxs_state() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let state = root.path().join("state");
    let elsewhere = root.path().join("elsewhere");
    for (tmpdir, excluded) in [
        (root.path().to_path_buf(), true),
        (state.join("runs"), true),
        (elsewhere, false),
    ] {
        std::fs::create_dir_all(&tmpdir).or_fail()?;
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("TMPDIR".to_owned(), tmpdir.to_string_lossy().into_owned()),
        ]);
        let launcher = Arc::new(ScriptedLauncher::new(codex_turns(1)));
        let store = RunStore::open(&state, launcher.clone(), env)?;
        store.start(&StartRequest {
            delegate: codex(Some(SandboxMode::WorkspaceWrite), None)?,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: PathBuf::from("/work/project"),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })?;

        let args = launcher.launches().first().or_fail()?.args.clone();
        assert_that!(
            has_pair(
                &args,
                "--config",
                "sandbox_workspace_write.writable_roots=[]"
            ),
            eq(true)
        );
        assert_that!(
            has_pair(
                &args,
                "--config",
                "sandbox_workspace_write.exclude_tmpdir_env_var=true"
            ),
            eq(excluded)
        );
        // Still the prompt marker, which the exclusion goes in front of.
        assert_that!(args.last().map(String::as_str), some(eq("-")));
    }
    Ok(())
}

/// The plan the app-server driver of `delegate`'s first turn runs under, launched by a store with
/// a driver on a machine with no configuration, where a consultation loads the user's settings.
fn driver_plan(delegate: Delegate) -> Result<DriverPlan> {
    let state = tempfile::tempdir().or_fail()?;
    let host_env = BTreeMap::from([(
        "HOME".to_owned(),
        state.path().join("home").to_string_lossy().into_owned(),
    )]);
    let launcher = Arc::new(ScriptedLauncher::new([Script::running("")]));
    let store = RunStore::open(state.path(), launcher, host_env)?.with_driver("/opt/agentmux");
    let started = store.start(&StartRequest {
        delegate,
        question: "q".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: PathBuf::from("/work/project"),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let turn = state
        .path()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001");
    DriverPlan::read(&turn.join("app-server.json")).or_fail()
}

/// A driven Codex turn is given the same network as `exec`: a read-only one's as the turn's
/// sandbox policy, which the driver sends, and a workspace-write one's as a server override.
#[gtest]
fn the_app_server_gets_the_same_network_as_exec() -> Result<()> {
    let read_only = driver_plan(codex(Some(SandboxMode::ReadOnly), Some(true))?)?.settings;
    assert_that!(read_only.sandbox, eq(SandboxMode::ReadOnly));
    assert_that!(read_only.network_access, some(eq(true)));
    assert_that!(
        read_only
            .args
            .iter()
            .any(|arg| arg.contains("default_permissions")),
        eq(false)
    );

    let workspace = driver_plan(codex(Some(SandboxMode::WorkspaceWrite), Some(false))?)?.settings;
    assert_that!(
        has_pair(
            &workspace.args,
            "--config",
            "sandbox_workspace_write.network_access=false"
        ),
        eq(true)
    );
    Ok(())
}

/// Read-only with network over `exec` needs a codex whose profile support is verified.
#[gtest]
fn permission_profiles_need_a_verified_codex() {
    assert_that!(
        codex_supports_permission_profiles(Some("codex-cli 0.163.0")),
        eq(true)
    );
    assert_that!(
        codex_supports_permission_profiles(Some("codex-cli 0.162.1")),
        eq(true)
    );
    assert_that!(
        codex_supports_permission_profiles(Some("codex-cli 0.162.0")),
        eq(false)
    );
    assert_that!(
        codex_supports_permission_profiles(Some("codex-cli 1.0.0-alpha.2")),
        eq(true)
    );
    assert_that!(
        codex_supports_permission_profiles(Some("codex (scripted)")),
        eq(false)
    );
    assert_that!(codex_supports_permission_profiles(None), eq(false));
}

/// A run store over a machine file the test can rewrite between turns.
struct Machine {
    store: RunStore,
    launcher: Arc<ScriptedLauncher>,
    config_path: PathBuf,
    home: tempfile::TempDir,
    _state: tempfile::TempDir,
}

impl Machine {
    fn new(text: &str, launcher: ScriptedLauncher) -> Result<Self> {
        let home = tempfile::tempdir().or_fail()?;
        // Consultations run in a project in the home, which itself holds the machine file.
        std::fs::create_dir_all(home.path().join("project")).or_fail()?;
        let state = tempfile::tempdir().or_fail()?;
        let config_path = home.path().join("agentmux.toml");
        agentmux::testing::write_config_file(&config_path, text).or_fail()?;
        let env: BTreeMap<String, String> = [
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            (
                "HOME".to_owned(),
                home.path().to_string_lossy().into_owned(),
            ),
            (
                "AGENTMUX_CONFIG".to_owned(),
                config_path.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let launcher = Arc::new(launcher.saving_sessions_in(home.path()));
        let store = RunStore::open(state.path(), launcher.clone(), env).or_fail()?;
        Ok(Self {
            store,
            launcher,
            config_path,
            home,
            _state: state,
        })
    }

    fn rewrite(&self, text: &str) -> Result<()> {
        agentmux::testing::write_config_file(&self.config_path, text).or_fail()?;
        Ok(())
    }

    fn request(&self, delegate: Delegate) -> StartRequest {
        StartRequest {
            delegate,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: self.home.path().join("project"),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        }
    }

    /// The arguments of the `index`th launch.
    fn args(&self, index: usize) -> Result<Vec<String>> {
        Ok(self.launcher.launches().get(index).or_fail()?.args.clone())
    }
}

/// A Codex consultation on an API-key account runs on a model provider agentmux defines with
/// `--config`, which carries the account's endpoint and names the variable holding its key, since
/// Codex reads neither from `OPENAI_BASE_URL` and `OPENAI_API_KEY`; one on the CLI's own login
/// defines none.
#[gtest]
fn a_codex_api_account_runs_on_a_provider_of_its_own() -> Result<()> {
    let machine = Machine::new(
        indoc::indoc! {r#"
            [accounts.codex.local]
            base_url = "http://localhost:11434/v1"
            api_key = "ollama"
            billing = "api"
        "#},
        ScriptedLauncher::new(codex_turns(2)),
    )?;
    let local = Delegate {
        account: AccountChoice::Named(AccountAlias::parse("local").or_fail()?),
        isolation: Some(Isolation::Isolated),
        ..codex(None, None)?
    };
    machine.store.start(&machine.request(local))?;
    let login = Delegate {
        isolation: Some(Isolation::Isolated),
        ..codex(None, None)?
    };
    machine.store.start(&machine.request(login))?;

    let configured = |args: &[String]| -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair.first().is_some_and(|flag| flag == "--config"))
            .filter_map(|pair| pair.get(1).cloned())
            .filter(|value| value.starts_with("model_provider"))
            .collect()
    };
    assert_that!(
        configured(&machine.args(0)?),
        elements_are![
            all!(
                starts_with("model_providers.agentmux_account="),
                contains_substring(r#"base_url = "http://localhost:11434/v1""#),
                contains_substring(r#"env_key = "OPENAI_API_KEY""#),
                contains_substring(r#"wire_api = "responses""#)
            ),
            eq(r#"model_provider="agentmux_account""#)
        ]
    );
    assert_that!(configured(&machine.args(1)?), is_empty());
    Ok(())
}

/// A second Codex turn, resuming the session `fixtures::CODEX_HAPPY` opened.
const CODEX_SECOND_TURN: &str = indoc::indoc! {r#"
    {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
    {"type":"turn.started"}
    {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"AGAIN"}}
    {"type":"turn.completed","usage":{"input_tokens":19000,"output_tokens":8}}
"#};

fn codex_turns(count: usize) -> Vec<Script> {
    std::iter::once(Script::completed(fixtures::CODEX_HAPPY))
        .chain(std::iter::repeat_with(|| {
            Script::completed(CODEX_SECOND_TURN)
        }))
        .take(count)
        .collect()
}

/// A consultation records what the machine file's defaults gave it, says so in its summary, and
/// keeps it when the defaults change afterwards.
#[gtest]
fn a_consultation_pins_the_defaults_it_started_with() -> Result<()> {
    let machine = Machine::new(
        OWNER_FILE,
        ScriptedLauncher::new(codex_turns(2)).with_cli_version("codex-cli 0.163.0"),
    )?;

    let started = machine.store.start(&machine.request(codex(None, None)?))?;
    assert_that!(
        started.delegate.permissions,
        eq(&Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: Some(true),
        }))
    );
    assert_that!(
        started.delegate.summary(),
        contains_substring("sandbox=read-only+network")
    );
    assert_that!(started.delegate.isolation, some(eq(Isolation::Inherit)));
    assert_that!(
        machine
            .args(0)?
            .iter()
            .any(|arg| arg.starts_with("default_permissions=")),
        eq(true)
    );

    // A default edited later does not move a consultation already running.
    machine.rewrite(indoc::indoc! {"
        [codex.defaults]
        network_access = false
    "})?;
    machine.store.follow_up(&started.run_id, "again")?;
    assert_that!(
        machine
            .args(1)?
            .iter()
            .any(|arg| arg.starts_with("default_permissions=")),
        eq(true)
    );
    Ok(())
}

/// A follow-up may change the recorded choices; what it changes is what the later turns keep.
#[gtest]
fn a_follow_up_override_becomes_the_recorded_choice() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new(codex_turns(3)))?;
    let started = machine.store.start(&machine.request(codex(None, None)?))?;

    machine.store.follow_up_with(
        &started.run_id,
        "write it out",
        &[],
        PermissionOptions {
            isolation: Some(Isolation::Isolated),
            sandbox: Some(SandboxMode::WorkspaceWrite),
            network_access: Some(false),
            ..PermissionOptions::default()
        },
        None,
    )?;
    machine.store.follow_up(&started.run_id, "and again")?;

    for index in [1, 2] {
        let args = machine.args(index)?;
        assert_that!(
            has_pair(&args, "--config", r#"sandbox_mode="workspace-write""#),
            eq(true),
            "{index}"
        );
        assert_that!(
            has_pair(
                &args,
                "--config",
                "sandbox_workspace_write.network_access=false"
            ),
            eq(true),
            "{index}"
        );
        assert_that!(has(&args, "--ignore-user-config"), eq(true), "{index}");
    }
    let status = machine.store.status(&started.run_id)?;
    assert_that!(
        status.delegate.summary(),
        contains_substring("sandbox=workspace-write+no-network")
    );
    Ok(())
}

/// A limit the owner tightens after a consultation began refuses its next turn, before the turn
/// is claimed, and a follow-up that asks for less is accepted.
#[gtest]
fn a_tightened_limit_refuses_the_next_turn() -> Result<()> {
    let machine = Machine::new(
        indoc::indoc! {"
            [codex.defaults]
            network_access = true
        "},
        ScriptedLauncher::new(codex_turns(2)).with_cli_version("codex-cli 0.163.0"),
    )?;
    let started = machine.store.start(&machine.request(codex(None, None)?))?;

    machine.rewrite(indoc::indoc! {"
        [codex.limits]
        allow_network = false
    "})?;
    let refused = machine
        .store
        .follow_up(&started.run_id, "again")
        .err()
        .or_fail()?;
    assert_that!(
        run_refusal_of(&refused),
        some(matches_pattern!(PermissionRefusal::NetworkForbidden { .. }))
    );
    assert_that!(
        refused.to_string(),
        contains_substring(machine.config_path.display().to_string())
    );
    assert_that!(machine.launcher.launches(), len(eq(1)));
    assert_that!(machine.store.status(&started.run_id)?.turns, eq(1));

    // Asking for what the new limit allows continues the same consultation.
    machine.store.follow_up_with(
        &started.run_id,
        "again, offline",
        &[],
        PermissionOptions {
            network_access: Some(false),
            ..PermissionOptions::default()
        },
        None,
    )?;
    assert_that!(
        has_pair(&machine.args(1)?, "--config", r#"sandbox_mode="read-only""#),
        eq(true)
    );
    Ok(())
}

/// A request beyond a limit launches nothing and leaves no consultation behind.
#[gtest]
fn a_refused_start_leaves_no_run() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new(codex_turns(1)))?;

    let refused = machine
        .store
        .start(&machine.request(codex(Some(SandboxMode::DangerFullAccess), None)?));

    let refused = refused.err().or_fail()?;
    assert_that!(
        run_refusal_of(&refused),
        some(matches_pattern!(
            PermissionRefusal::SandboxBeyondLimit { .. }
        ))
    );
    assert_that!(machine.store.list(10, &ListFilter::default())?, is_empty());
    assert_that!(machine.launcher.launches(), is_empty());
    Ok(())
}

/// Read-only with network over `exec` is refused on a codex whose profile support is not
/// verified, a release too old or one whose version cannot be read, rather than run under
/// whatever its configuration selects.
#[gtest]
fn an_unverified_codex_cannot_run_read_only_with_network_over_exec() -> Result<()> {
    for version in ["codex-cli 0.150.0", "codex-cli nightly"] {
        let machine = Machine::new(
            "",
            ScriptedLauncher::new(codex_turns(1)).with_cli_version(version),
        )?;

        let refused = machine
            .store
            .start(&machine.request(codex(Some(SandboxMode::ReadOnly), Some(true))?))
            .err()
            .or_fail()?;

        assert_that!(
            refused.to_string(),
            contains_substring(
                "cannot launch codex exec with sandbox=\"read_only\" and network_access=true: \
                 this Codex installation lacks verified permission-profile support."
            )
        );
        assert_that!(refused.to_string(), contains_substring(version));
        assert_that!(machine.store.list(10, &ListFilter::default())?, is_empty());
        assert_that!(machine.launcher.launches(), is_empty());
    }
    Ok(())
}

/// A consultation recorded before isolation and permissions were kept follows up as it ran:
/// isolated, in plan mode, with the read-only tool list.
#[gtest]
fn a_record_without_the_new_fields_follows_up_as_it_ran() -> Result<()> {
    let machine = Machine::new(
        "",
        ScriptedLauncher::new([
            Script::completed(fixtures::CLAUDE_HAPPY),
            Script::completed(fixtures::CLAUDE_RESUME),
        ]),
    )?;
    let started = machine
        .store
        .start(&machine.request(claude(ClaudePermissions::default())?))?;

    // Strip what an older agentmux never wrote.
    let meta_path = machine
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&meta_path).or_fail()?).or_fail()?;
    let delegate = meta
        .get_mut("delegate")
        .and_then(serde_json::Value::as_object_mut)
        .or_fail()?;
    delegate.remove("isolation");
    delegate.remove("permission_mode");
    std::fs::write(&meta_path, serde_json::to_string(&meta).or_fail()?).or_fail()?;
    let invocation_path = meta_path
        .with_file_name("turns")
        .join("0001")
        .join("invocation.json");
    let mut invocation: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&invocation_path).or_fail()?).or_fail()?;
    invocation
        .as_object_mut()
        .or_fail()?
        .remove("delegate")
        .or_fail()?;
    std::fs::write(
        &invocation_path,
        serde_json::to_string(&invocation).or_fail()?,
    )
    .or_fail()?;

    machine.store.follow_up(&started.run_id, "again")?;

    let args = machine.args(1)?;
    assert_that!(has_pair(&args, "--setting-sources", ""), eq(true));
    assert_that!(has_pair(&args, "--permission-mode", "plan"), eq(true));
    assert_that!(
        has_pair(
            &args,
            "--tools",
            "Bash,Read,Grep,Glob,WebFetch,WebSearch,AskUserQuestion"
        ),
        eq(true)
    );
    Ok(())
}

/// A follow-up that changes the permissions records them with its turn and never rewrites what is
/// already rendered: the transcript before the follow-up is a prefix of the one after it, so every
/// cursor handed out stays good, and the new turn says what it ran with.
#[gtest]
fn a_permission_change_leaves_the_rendered_transcript_in_place() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new(codex_turns(2)))?;
    let started = machine
        .store
        .start(&machine.request(codex(Some(SandboxMode::WorkspaceWrite), None)?))?;
    let meta_path = machine
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("meta.json");
    let meta_before = std::fs::read_to_string(&meta_path).or_fail()?;
    let before = machine.store.page(&started.run_id, 0, usize::MAX)?;

    machine.store.follow_up_with(
        &started.run_id,
        "again, read-only",
        &[],
        PermissionOptions {
            sandbox: Some(SandboxMode::ReadOnly),
            ..PermissionOptions::default()
        },
        None,
    )?;

    let after = machine.store.page(&started.run_id, 0, usize::MAX)?;
    assert_that!(after.text, starts_with(before.text.as_str()));
    assert_that!(
        std::fs::read_to_string(&meta_path).or_fail()?,
        eq(&meta_before)
    );
    let (_, new_turn) = after.text.split_at(before.text.len());
    assert_that!(
        new_turn,
        contains_substring("ran with other settings than the header names")
    );
    assert_that!(new_turn, contains_substring("sandbox=read-only"));
    // The status, and so the next follow-up, starts from what the newest turn ran with.
    assert_that!(
        machine.store.status(&started.run_id)?.delegate.summary(),
        contains_substring("sandbox=read-only")
    );
    Ok(())
}

/// A hook that reopened a turn which loaded the user's settings stays expected after a later turn
/// runs isolated: each reopening is judged by its own turn.
#[gtest]
fn a_reopened_turn_is_judged_by_its_own_isolation() -> Result<()> {
    let machine = Machine::new(
        "",
        ScriptedLauncher::new([
            Script::completed(fixtures::CLAUDE_STOP_HOOK),
            Script::completed(fixtures::CLAUDE_RESUME),
        ]),
    )?;
    let started = machine
        .store
        .start(&machine.request(claude(ClaudePermissions::default())?))?;
    assert_that!(
        started.hook_reopening,
        some(eq(agentmux::run::HookReopening::Expected))
    );

    machine.store.follow_up_with(
        &started.run_id,
        "again, isolated",
        &[],
        PermissionOptions {
            isolation: Some(Isolation::Isolated),
            ..PermissionOptions::default()
        },
        None,
    )?;

    let status = machine.store.status(&started.run_id)?;
    assert_that!(
        status.hook_reopening,
        some(eq(agentmux::run::HookReopening::Expected))
    );
    assert_that!(status.delegate.isolation, some(eq(Isolation::Isolated)));
    assert_that!(
        has_pair(&machine.args(1)?, "--setting-sources", ""),
        eq(true)
    );
    Ok(())
}

/// `list` describes a consultation as `status` does, by what its newest turn ran with, so the two
/// agree after a follow-up changed the permissions.
#[gtest]
fn list_and_status_agree_after_an_override() -> Result<()> {
    let machine = Machine::new("", ScriptedLauncher::new(codex_turns(2)))?;
    let started = machine
        .store
        .start(&machine.request(codex(Some(SandboxMode::WorkspaceWrite), None)?))?;
    machine.store.follow_up_with(
        &started.run_id,
        "again, offline and read-only",
        &[],
        PermissionOptions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: Some(false),
            ..PermissionOptions::default()
        },
        None,
    )?;

    let status = machine.store.status(&started.run_id)?;
    let listed = machine.store.list(10, &ListFilter::default())?;
    let summary = status.delegate.summary();
    assert_that!(summary, contains_substring("sandbox=read-only+no-network"));
    assert_that!(
        listed.first().map(|entry| entry.delegate.clone()),
        some(starts_with(summary.as_str()))
    );
    Ok(())
}

/// A turn that cannot be steered says why by its own isolation, which a follow-up may have
/// changed from the one the consultation started with.
#[gtest]
#[tokio::test]
async fn a_steer_refusal_names_the_running_turns_isolation() -> Result<()> {
    let machine = Machine::new(
        "",
        ScriptedLauncher::new([
            Script::completed(fixtures::CODEX_HAPPY),
            Script::running(String::new()),
        ]),
    )?;
    // Loads the user's configuration, but this store drives no app-server, so it runs over
    // `exec`.
    let started = machine.store.start(&machine.request(codex(None, None)?))?;
    machine.store.follow_up_with(
        &started.run_id,
        "again, isolated",
        &[],
        PermissionOptions {
            isolation: Some(Isolation::Isolated),
            ..PermissionOptions::default()
        },
        None,
    )?;

    let refused = machine.store.steer(&started.run_id, "x").await;

    assert_that!(
        refused.map_err(|err| err.to_string()),
        err(contains_substring("it runs isolated"))
    );
    Ok(())
}

/// A consultation continued afresh runs with the permissions its newest turn ran with, even a
/// tool list that turn left to agentmux's read-only default, after the machine file's defaults
/// have changed.
#[gtest]
fn a_fresh_continuation_keeps_the_permissions_it_ran_with() -> Result<()> {
    let machine = Machine::new(
        OWNER_FILE,
        ScriptedLauncher::new([
            Script::completed(fixtures::CLAUDE_HAPPY),
            Script::completed(fixtures::CLAUDE_HAPPY),
        ]),
    )?;
    let started = machine
        .store
        .start(&machine.request(claude(ClaudePermissions::default())?))?;
    let read_only = machine.args(0)?;

    machine.rewrite(&OWNER_FILE.replace(
        r#"permission_mode = "plan""#,
        indoc::indoc! {r#"
            permission_mode = "plan"
            tools = ["Read", "Edit"]"#},
    ))?;
    machine
        .store
        .continue_fresh(&started.run_id, None, PermissionOptions::default())?;

    let tools = |args: &[String]| {
        args.windows(2)
            .find(|pair| pair.first().is_some_and(|flag| flag == "--tools"))
            .and_then(|pair| pair.get(1).cloned())
    };
    assert_that!(tools(&machine.args(1)?), eq(&tools(&read_only)));
    assert_that!(tools(&machine.args(1)?), not(some(eq("Read,Edit"))));
    Ok(())
}
