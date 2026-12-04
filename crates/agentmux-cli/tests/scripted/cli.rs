//! The real `agentmux` binary, run the way a user runs it, against a state directory and a machine
//! file of the test's own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use googletest::prelude::*;
use serde_json::Value;

/// How long one command is given; a `wait` is bounded by its own `--timeout` well inside this.
const COMMAND_WAIT: Duration = Duration::from_secs(60);

/// What one command printed, and how it exited.
#[derive(Debug)]
pub struct Ran {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The `agentmux` binary with an environment of the test's own: its machine file, a state
/// directory, a home, and the wrappers that stand in for the vendor CLIs first on `PATH`.
///
/// Every consultation a command started is cancelled when this is dropped, so a failed assertion
/// leaves no delegate running.
pub struct Agentmux {
    env: BTreeMap<String, String>,
    started: Mutex<Vec<String>>,
}

impl Agentmux {
    /// `machine` is written to `root/agentmux.toml`, the state lives in `root/state`, and the home
    /// is `root/home`; `wrappers` goes first on `PATH`, and `extra` is added to the environment.
    pub fn new(
        root: &Path,
        machine: &str,
        wrappers: &Path,
        extra: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self> {
        let config = root.join("agentmux.toml");
        std::fs::write(&config, machine).or_fail()?;
        let home = root.join("home");
        std::fs::create_dir_all(&home).or_fail()?;
        let path = std::env::join_paths(std::iter::once(wrappers.to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .or_fail()?;
        let mut env = BTreeMap::from([
            ("PATH".to_owned(), path.to_string_lossy().into_owned()),
            ("HOME".to_owned(), home.to_string_lossy().into_owned()),
            (
                "AGENTMUX_CONFIG".to_owned(),
                config.to_string_lossy().into_owned(),
            ),
            (
                "AGENTMUX_STATE_DIR".to_owned(),
                root.join("state").to_string_lossy().into_owned(),
            ),
        ]);
        env.extend(extra);
        Ok(Self {
            env,
            started: Mutex::new(Vec::new()),
        })
    }

    /// Run `agentmux` with `args`, in `cwd`.
    pub async fn run(&self, cwd: &Path, args: &[&str]) -> Result<Ran> {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_agentmux"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(&self.env)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(COMMAND_WAIT, command.output())
            .await
            .or_fail()?
            .or_fail()?;
        Ok(Ran {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Run `agentmux --json` with `args`, which must succeed, and read what it printed.
    pub async fn json(&self, cwd: &Path, args: &[&str]) -> Result<Value> {
        let ran = self.run(cwd, &[&["--json"], args].concat()).await?;
        verify_that!(ran.code, some(eq(0)))
            .with_failure_message(|| format!("agentmux {args:?}: {ran:?}"))?;
        serde_json::from_str(&ran.stdout).or_fail()
    }

    /// Start a consultation with `args` and return its id.
    pub async fn start(&self, cwd: &Path, args: &[&str]) -> Result<String> {
        let started = self.json(cwd, &[&["start"], args].concat()).await?;
        let id = started
            .get("run_id")
            .and_then(Value::as_str)
            .or_fail()?
            .to_owned();
        if let Ok(mut ids) = self.started.lock() {
            ids.push(id.clone());
        }
        Ok(id)
    }

    /// The directory holding consultation `id`'s files.
    pub fn run_dir(&self, id: &str) -> Result<PathBuf> {
        let state = self.env.get("AGENTMUX_STATE_DIR").or_fail()?;
        Ok(Path::new(state).join("runs").join(id))
    }
}

impl Drop for Agentmux {
    fn drop(&mut self) {
        let ids = self
            .started
            .lock()
            .map(|ids| ids.clone())
            .unwrap_or_default();
        for id in ids {
            // A settled consultation answers that there is nothing to cancel, which is fine.
            let _ = std::process::Command::new(env!("CARGO_BIN_EXE_agentmux"))
                .args(["cancel", &id])
                .env_clear()
                .envs(&self.env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}
