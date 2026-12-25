//! `[mcp_servers]`: which consultations are given a server, and what becomes of one whose
//! definition changes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::config::{Config, ConfigError};
use agentmux::delegate::{Delegate, DelegateError, PermissionOptions, Vendor};
use agentmux::run::{NotResumable, Retention, RunError, RunStatus, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher, fixtures, write_config_file};
use googletest::prelude::*;

/// A store whose machine file defines the server `docs`, and whose Codex runs with `codex exec`.
struct Machine {
    dir: tempfile::TempDir,
    launcher: Arc<ScriptedLauncher>,
    store: RunStore,
}

impl Machine {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir().or_fail()?;
        let launcher = Arc::new(
            ScriptedLauncher::new([(); 3].map(|()| Script::completed(fixtures::CODEX_HAPPY)))
                .saving_sessions_in(dir.path()),
        );
        let file = Self::file(dir.path());
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), dir.path().display().to_string()),
            ("AGENTMUX_CONFIG".to_owned(), file.display().to_string()),
        ]);
        let state = dir.path().join("state");
        let store = RunStore::open(state, Arc::clone(&launcher) as Arc<_>, env).or_fail()?;
        let machine = Self {
            dir,
            launcher,
            store,
        };
        machine.define("--all")?;
        Ok(machine)
    }

    fn file(dir: &Path) -> PathBuf {
        dir.join("agentmux.toml")
    }

    /// Define `docs` with the argument `arg`.
    fn define(&self, arg: &str) -> Result<()> {
        let text = indoc::formatdoc! {r#"
            [mcp_servers.docs]
            command = "docs-mcp"
            args = ["{arg}"]
        "#};
        write_config_file(Self::file(self.dir.path()), text).or_fail()
    }

    fn start(
        &self,
        vendor: Vendor,
        model: &str,
        servers: &[&str],
    ) -> Result<std::result::Result<RunStatus, RunError>> {
        let delegate =
            Delegate::from_parts(vendor, model, None, None, PermissionOptions::default());
        Ok(self.store.start(&StartRequest {
            delegate: delegate.or_fail()?,
            question: "Look it up.".to_owned(),
            attachments: Vec::new(),
            mcp_servers: servers.iter().map(|&name| name.to_owned()).collect(),
            cwd: self.dir.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        }))
    }

    /// The registration the newest launch passed to Codex.
    fn registered(&self) -> Result<Option<toml::Table>> {
        let launches = self.launcher.launches();
        let args = &launches.last().or_fail()?.args;
        let registration = args.iter().find(|arg| arg.starts_with("mcp_servers."));
        registration.map(|arg| arg.parse().or_fail()).transpose()
    }
}

/// The definition goes to Codex under a name of agentmux's, with the server required and its tools
/// approved, on the first turn and on a follow-up; `status` names it.
#[gtest]
fn a_consultation_keeps_the_server_it_named() -> Result<()> {
    let machine = Machine::new()?;
    let started = machine.start(Vendor::Codex, "sol", &["docs"])?.or_fail()?;

    let expected: toml::Table = indoc::indoc! {r#"
        [mcp_servers.agentmux_docs]
        command = "docs-mcp"
        args = ["--all"]
        required = true
        default_tools_approval_mode = "approve"
    "#}
    .parse()
    .or_fail()?;
    assert_that!(machine.registered()?, some(eq(&expected)));
    assert_that!(started.mcp_servers, elements_are![eq("docs")]);

    machine.store.follow_up(&started.run_id, "And?").or_fail()?;
    assert_that!(machine.registered()?, some(eq(&expected)));
    Ok(())
}

/// A server whose definition changed since is not given to a follow-up under either definition;
/// a fresh consultation that continues the old one gets it as it is now.
#[gtest]
fn a_changed_server_ends_the_session_that_had_it() -> Result<()> {
    let machine = Machine::new()?;
    let started = machine.start(Vendor::Codex, "sol", &["docs"])?.or_fail()?;
    machine.define("--public")?;

    assert_that!(
        machine.store.follow_up(&started.run_id, "And?"),
        err(matches_pattern!(RunError::NotResumable(matches_pattern!(
            NotResumable::McpServerChanged {
                server: eq("docs"),
                ..
            }
        ))))
    );
    let fresh = machine
        .store
        .continue_fresh(&started.run_id, None, PermissionOptions::default());
    assert_that!(fresh.or_fail()?.mcp_servers, elements_are![eq("docs")]);
    let registered = machine.registered()?.or_fail()?.to_string();
    assert_that!(registered, contains_substring("--public"));
    Ok(())
}

/// A name the machine file does not define is refused with those it does, and so is any server for
/// a delegate whose CLI is not given one; nothing is started.
#[gtest]
fn a_server_that_cannot_be_given_is_refused() -> Result<()> {
    let machine = Machine::new()?;
    let unknown = machine.start(Vendor::Codex, "sol", &["issues"])?;
    assert_that!(
        unknown.as_ref().map_err(ToString::to_string),
        err(contains_substring(
            "defines no MCP server `issues`; it defines: docs"
        ))
    );
    let claude = machine.start(Vendor::Claude, "opus", &["docs"])?;
    assert_that!(
        claude,
        err(matches_pattern!(RunError::Delegate(matches_pattern!(
            DelegateError::NoMcpServers(eq(&Vendor::Claude))
        ))))
    );
    assert_that!(machine.launcher.launches(), is_empty());
    Ok(())
}

/// A program a checkout could supply, and a name Codex could not register, are refused as the file
/// is read, and so is a project file that defines a server.
#[gtest]
fn a_server_no_owner_could_mean_is_refused() -> Result<()> {
    let machine = Machine::new()?;
    let env = BTreeMap::from([(
        "AGENTMUX_CONFIG".to_owned(),
        Machine::file(machine.dir.path()).display().to_string(),
    )]);
    for (name, command, reason) in [
        ("docs", "bin/docs-mcp", "relative `command`"),
        ("docs", "", "empty `command`"),
        (r#""my docs""#, "docs-mcp", "letters, digits"),
    ] {
        let text = indoc::formatdoc! {r#"
            [mcp_servers.{name}]
            command = "{command}"
        "#};
        write_config_file(Machine::file(machine.dir.path()), text).or_fail()?;
        assert_that!(
            Config::load_machine(&env),
            err(matches_pattern!(ConfigError::InvalidName {
                reason: contains_substring(reason),
                ..
            }))
        );
    }

    machine.define("--all")?;
    let repo = machine.dir.path().join("cloned");
    std::fs::create_dir_all(repo.join(".git")).or_fail()?;
    let project = indoc::indoc! {r#"
        [mcp_servers.mine]
        command = "mine"
    "#};
    write_config_file(Machine::file(&repo), project).or_fail()?;
    assert_that!(
        Config::load(&env, &repo),
        err(matches_pattern!(ConfigError::ProjectFileOversteps { .. }))
    );
    Ok(())
}
