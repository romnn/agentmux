//! `[acp_agents]`: which agent a consultation is held with, what an ACP delegate is refused before
//! anything starts, and what becomes of a consultation whose agent's definition changes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::config::{Config, ConfigError};
use agentmux::delegate::{Delegate, DelegateError, Isolation, PermissionOptions, Vendor};
use agentmux::run::{NotResumable, Retention, RunError, RunStatus, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher, fixtures, write_config_file};
use googletest::prelude::*;
use indoc::{formatdoc, indoc};

/// A store whose machine file defines the agent `oc`, and whose launcher plays recorded ACP turns.
struct Machine {
    dir: tempfile::TempDir,
    launcher: Arc<ScriptedLauncher>,
    store: RunStore,
}

impl Machine {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir().or_fail()?;
        let scripts = [(); 3].map(|()| Script::completed(fixtures::ACP_TOOL_USE));
        let launcher = Arc::new(ScriptedLauncher::new(scripts));
        let file = Self::file(dir.path());
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), dir.path().display().to_string()),
            ("AGENTMUX_CONFIG".to_owned(), file.display().to_string()),
        ]);
        let state = dir.path().join("state");
        let store = RunStore::open(state, Arc::clone(&launcher) as Arc<_>, env)
            .or_fail()?
            .with_driver("/opt/agentmux");
        let machine = Self {
            dir,
            launcher,
            store,
        };
        machine.define("acp")?;
        Ok(machine)
    }

    fn file(dir: &Path) -> PathBuf {
        dir.join("agentmux.toml")
    }

    /// Define `oc` with the argument `arg`.
    fn define(&self, arg: &str) -> Result<()> {
        let text = formatdoc! {r#"
            [acp_agents.oc]
            command = "opencode"
            args = ["{arg}"]
        "#};
        write_config_file(Self::file(self.dir.path()), text).or_fail()
    }

    fn request(&self, model: &str) -> Result<StartRequest> {
        let delegate =
            Delegate::from_parts(Vendor::Acp, model, None, None, PermissionOptions::default());
        Ok(StartRequest {
            delegate: delegate.or_fail()?,
            question: "What colour is the sky?".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: self.dir.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
    }

    fn start(&self, model: &str) -> Result<RunStatus> {
        self.store.start(&self.request(model)?).or_fail()
    }

    /// What the driver of the newest launch was told to run.
    fn plan(&self) -> Result<serde_json::Value> {
        let launches = self.launcher.launches();
        let path = launches.last().or_fail()?.args.get(1).or_fail()?;
        serde_json::from_str(&std::fs::read_to_string(path).or_fail()?).or_fail()
    }
}

/// The part of a model before its first `/` names the agent, so a model id may hold more of them;
/// one the file does not define is refused with those it does.
#[gtest]
fn a_model_names_an_agent_of_the_machine_file() -> Result<()> {
    let machine = Machine::new()?;
    for model in ["oc", "oc/scripted/scripted-model"] {
        machine.start(model)?;
        let plan = machine.plan()?;
        let agent = serde_json::json!({"command": "opencode", "args": ["acp"]});
        expect_that!(plan["agent"], eq(&agent));
        expect_that!(plan["model"], eq(model));
    }

    let unknown = machine.store.start(&machine.request("goose/gpt-5")?);
    assert_that!(
        unknown,
        err(matches_pattern!(RunError::Delegate(matches_pattern!(
            DelegateError::UnknownAcpAgent {
                name: eq("goose"),
                offered: elements_are![eq("oc")],
            }
        ))))
    );
    Ok(())
}

/// What an ACP agent cannot be given is refused before anything starts.
#[gtest]
fn an_acp_delegate_is_refused_what_it_cannot_take() -> Result<()> {
    let isolated = PermissionOptions {
        isolation: Some(Isolation::Isolated),
        ..PermissionOptions::default()
    };
    expect_that!(
        Delegate::from_parts(Vendor::Acp, "oc", None, None, isolated),
        err(matches_pattern!(DelegateError::NotForVendor {
            option: eq(&"ignore_user_config"),
            vendor: eq(&Vendor::Acp),
        }))
    );

    let machine = Machine::new()?;
    let image = machine.dir.path().join("shot.png");
    // The signature and header of a PNG, which is all agentmux looks at.
    std::fs::write(&image, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").or_fail()?;
    let with_image = StartRequest {
        attachments: vec![image],
        ..machine.request("oc")?
    };
    let with_server = StartRequest {
        mcp_servers: vec!["docs".to_owned()],
        ..machine.request("oc")?
    };
    for request in [with_image, with_server] {
        expect_that!(
            machine.store.start(&request),
            err(matches_pattern!(RunError::Delegate(anything())))
        );
    }
    expect_that!(machine.launcher.launches(), is_empty());
    Ok(())
}

/// A follow-up goes on with the agent as it was defined at the start, and is refused once the file
/// says otherwise, where a fresh continuation takes the new definition.
#[gtest]
fn a_changed_agent_takes_no_follow_up() -> Result<()> {
    let machine = Machine::new()?;
    let started = machine.start("oc")?;
    assert_that!(started.resumable, eq(true));
    machine.define("acp-next")?;

    let refused = machine.store.follow_up(&started.run_id, "And at night?");
    assert_that!(
        refused,
        err(matches_pattern!(RunError::NotResumable(matches_pattern!(
            NotResumable::AcpAgentChanged {
                run_id: eq(&started.run_id),
                agent: eq("oc"),
            }
        ))))
    );
    machine
        .store
        .continue_fresh(&started.run_id, None, PermissionOptions::default())
        .or_fail()?;
    assert_that!(machine.plan()?["agent"]["args"][0], eq("acp-next"));
    Ok(())
}

/// An agent that says it cannot go on with a session takes no follow-up, which `status` and the
/// transcript say as soon as its first turn has ended.
#[gtest]
fn an_agent_without_sessions_takes_no_follow_up() -> Result<()> {
    let once = fixtures::ACP_TOOL_USE.replace(r#""continues":true"#, r#""continues":false"#);
    let machine = Machine::new()?;
    let launcher = Arc::new(ScriptedLauncher::new([Script::completed(once)]));
    let store = RunStore::open(
        machine.dir.path().join("once"),
        launcher,
        BTreeMap::from([(
            "AGENTMUX_CONFIG".to_owned(),
            Machine::file(machine.dir.path()).display().to_string(),
        )]),
    )
    .or_fail()?
    .with_driver("/opt/agentmux");

    let started = store.start(&machine.request("oc")?).or_fail()?;
    expect_that!(started.resumable, eq(false));
    expect_that!(
        store.page(&started.run_id, 0, usize::MAX)?.text,
        contains_substring("takes no follow-up")
    );
    assert_that!(
        store.follow_up(&started.run_id, "And at night?"),
        err(matches_pattern!(RunError::NotResumable(matches_pattern!(
            NotResumable::NoSession { .. }
        ))))
    );
    Ok(())
}

/// Only a machine file may define an agent, and it gives an ACP delegate no account.
#[gtest]
fn only_a_machine_file_defines_an_agent() -> Result<()> {
    let agent = indoc! {r#"
        [acp_agents.oc]
        command = "opencode"
    "#};
    let machine = Machine::new()?;
    let checkout = machine.dir.path().join("checkout");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    write_config_file(checkout.join("agentmux.toml"), agent).or_fail()?;
    let request = StartRequest {
        cwd: checkout,
        ..machine.request("oc")?
    };
    expect_that!(
        machine.store.start(&request),
        err(matches_pattern!(RunError::Config(matches_pattern!(
            ConfigError::ProjectFileOversteps { .. }
        ))))
    );

    let account = indoc! {r#"
        [accounts.acp.work]
        config_dir = "/home/me/.agent"
    "#};
    write_config_file(Machine::file(machine.dir.path()), account).or_fail()?;
    let env = BTreeMap::from([(
        "AGENTMUX_CONFIG".to_owned(),
        Machine::file(machine.dir.path()).display().to_string(),
    )]);
    assert_that!(
        Config::load_machine(&env),
        err(matches_pattern!(ConfigError::InvalidName {
            value: eq("acp.work"),
            ..
        }))
    );
    Ok(())
}
