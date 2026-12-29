//! The real `agentmux` binary, run the way a user runs it, against a state directory and a machine
//! file of the test's own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use googletest::prelude::*;
use serde_json::Value;

/// How long one command is given; a `wait` is bounded by its own `--timeout` well inside this.
const COMMAND_WAIT: Duration = Duration::from_secs(60);

/// How long cleanup gives the `cancel` of one consultation: past the store's own budget for a
/// driver that does not stop, about 26 seconds before its last signal, with room to spare.
const CANCEL_WAIT: Duration = Duration::from_secs(45);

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
/// Every consultation in the state directory is cancelled when this is dropped, however it was
/// started, so a failed assertion leaves no delegate running.
pub struct Agentmux {
    env: BTreeMap<String, String>,
    state: PathBuf,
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
        let state = root.join("state");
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
                state.to_string_lossy().into_owned(),
            ),
        ]);
        env.extend(extra);
        Ok(Self { env, state })
    }

    /// `agentmux` with `args`, in `cwd`, in the test's environment, killed if dropped.
    pub fn command(&self, cwd: &Path, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_agentmux"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(&self.env)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// The test's environment, which a process run some other way, such as in a terminal, needs.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// Run `agentmux` with `args`, in `cwd`.
    pub async fn run(&self, cwd: &Path, args: &[&str]) -> Result<Ran> {
        let mut command = self.command(cwd, args);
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
        Ok(started
            .get("run_id")
            .and_then(Value::as_str)
            .or_fail()?
            .to_owned())
    }

    /// The machine file this environment names.
    pub fn config_path(&self) -> Option<&str> {
        self.env.get("AGENTMUX_CONFIG").map(String::as_str)
    }

    /// The directory holding consultation `id`'s files.
    pub fn run_dir(&self, id: &str) -> PathBuf {
        self.state.join("runs").join(id)
    }

    /// Print why agy sent any model request again, which it says in the log of each launch, for a
    /// test that then saw the request twice.
    fn print_agy_retries(&self) {
        let logs = self.env.get("HOME").and_then(|home| {
            std::fs::read_dir(Path::new(home).join(".gemini/antigravity-cli/log")).ok()
        });
        for log in logs.into_iter().flatten().flatten() {
            let log = std::fs::read_to_string(log.path()).unwrap_or_default();
            for line in log.lines().filter(|line| line.contains("Run: attempt")) {
                eprintln!("agy: {line}");
            }
        }
    }

    /// Print what each turn of the consultation in `run` that has not settled was doing: its files,
    /// the end of what its delegate wrote, and the agentmux and agy processes still running.
    fn print_unsettled(run: &Path) {
        let turns = std::fs::read_dir(run.join("turns")).into_iter().flatten();
        for turn in turns.flatten().map(|turn| turn.path()) {
            if turn.join("settled.json").exists() {
                continue;
            }
            eprintln!("not settled: {}", turn.display());
            for file in std::fs::read_dir(&turn).into_iter().flatten().flatten() {
                let size = file.metadata().map_or(0, |file| file.len());
                eprintln!("  {} ({size} bytes)", file.file_name().display());
            }
            for output in ["events.jsonl", "stderr.log"] {
                let text = std::fs::read_to_string(turn.join(output)).unwrap_or_default();
                let lines: Vec<_> = text.lines().collect();
                for line in lines.iter().skip(lines.len().saturating_sub(5)) {
                    eprintln!("  {output}: {line}");
                }
            }
            let listed = std::process::Command::new("ps")
                .args(["-axo", "pid,ppid,stat,etime,command"])
                .output();
            let listed = listed.map_or_else(|_| Vec::new(), |listed| listed.stdout);
            for process in String::from_utf8_lossy(&listed).lines() {
                if ["agy", "antigravity", "agentmux"]
                    .iter()
                    .any(|name| process.contains(name))
                {
                    eprintln!("  process: {process}");
                }
            }
        }
    }

    /// Cancel consultation `id`, giving up after [`CANCEL_WAIT`], and say what went wrong.
    fn cancel(&self, id: &str) -> std::result::Result<(), String> {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_agentmux"))
            .args(["cancel", id])
            .env_clear()
            .envs(&self.env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        let deadline = Instant::now() + CANCEL_WAIT;
        loop {
            match child.try_wait() {
                // A settled consultation is cancelled with nothing to stop, which succeeds too.
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(format!("cancel exited with {status}")),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("cancel did not finish in {CANCEL_WAIT:?}"));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}

impl Drop for Agentmux {
    fn drop(&mut self) {
        let Ok(runs) = std::fs::read_dir(self.state.join("runs")) else {
            return;
        };
        // Each consultation is a directory, beside the lock files the store keeps.
        for run in runs.flatten().filter(|run| run.path().is_dir()) {
            Self::print_unsettled(&run.path());
            let id = run.file_name().to_string_lossy().into_owned();
            if let Err(error) = self.cancel(&id) {
                eprintln!("could not cancel {id} in {}: {error}", self.state.display());
            }
        }
        self.print_agy_retries();
    }
}
