//! A program run in a terminal of its own: a private tmux server, whose screen the test reads and
//! into which it types, as a person at the terminal would.

use std::path::Path;
use std::time::{Duration, Instant};

use googletest::prelude::*;

use super::cli::Agentmux;

/// How long the screen is given to show what a test waits for.
const SCREEN_WAIT: Duration = Duration::from_secs(30);

/// A tmux server of the test's own running one program, which is killed when this is dropped.
pub struct Terminal {
    socket: String,
}

impl Terminal {
    /// Run `agentmux` with `args` in `cwd`, in the test's environment, in a new terminal.
    pub fn agentmux(agentmux: &Agentmux, cwd: &Path, args: &[&str]) -> Result<Self> {
        let socket = format!("agentmux-test-{}", uuid_like());
        let terminal = Self { socket };
        let program = std::iter::once(env!("CARGO_BIN_EXE_agentmux"))
            .chain(args.iter().copied())
            .map(super::shell_quoted)
            .collect::<Vec<_>>()
            .join(" ");
        // The server, which this starts, runs the program in the test's environment alone, and
        // keeps its pane once it exits, so how it exited can be read.
        let started = terminal
            .tmux(cwd)
            .env_clear()
            .envs(agentmux.env())
            .env("TERM", "xterm-256color")
            .args([
                "new-session",
                "-d",
                "-s",
                "test",
                "-x",
                "200",
                "-y",
                "50",
                &program,
                ";",
                "set-option",
                "-t",
                "test",
                "remain-on-exit",
                "on",
            ])
            .output()
            .or_fail()?;
        verify_that!(started.status.success(), eq(true)).with_failure_message(|| {
            format!(
                "tmux could not start the program: {}",
                String::from_utf8_lossy(&started.stderr)
            )
        })?;
        Ok(terminal)
    }

    /// `tmux` on this terminal's server, run in `cwd`.
    ///
    /// Each call finds the server's socket where the one that started it did, whatever
    /// `TMUX_TMPDIR` the caller has.
    fn tmux(&self, cwd: &Path) -> std::process::Command {
        let mut command = std::process::Command::new("tmux");
        command
            .args(["-L", &self.socket, "-f", "/dev/null"])
            .current_dir(cwd)
            .env_remove("TMUX_TMPDIR")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }

    /// What the terminal shows.
    pub fn screen(&self) -> Result<String> {
        let output = self
            .tmux(Path::new("/"))
            .args(["capture-pane", "-p", "-t", "test"])
            .output()
            .or_fail()?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Wait up to [`SCREEN_WAIT`] for the terminal to show `text`.
    pub async fn shows(&self, text: &str) -> Result<()> {
        let deadline = Instant::now() + SCREEN_WAIT;
        loop {
            let screen = self.screen()?;
            if screen.contains(text) {
                return Ok(());
            }
            verify_that!(Instant::now() < deadline, eq(true)).with_failure_message(|| {
                indoc::formatdoc!(
                    "
                    never showed {text:?}:
                    {screen}"
                )
            })?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Type `text` and press Enter.
    pub fn enter(&self, text: &str) -> Result<()> {
        self.keys(&["-l", text])?;
        self.keys(&["Enter"])
    }

    /// Press the keys `keys` name, in tmux's notation, such as `C-c`.
    pub fn keys(&self, keys: &[&str]) -> Result<()> {
        let sent = self
            .tmux(Path::new("/"))
            .args(["send-keys", "-t", "test"])
            .args(keys)
            .status()
            .or_fail()?;
        verify_that!(sent.success(), eq(true))
            .with_failure_message(|| format!("tmux could not send {keys:?}"))
    }

    /// How the program stands: running, or exited with a code or by a signal, as its kept pane
    /// reports.
    pub fn program(&self) -> Result<Program> {
        let output = self
            .tmux(Path::new("/"))
            .args([
                "display-message",
                "-p",
                "-t",
                "test",
                "#{pane_dead}|#{pane_dead_status}|#{pane_dead_signal}",
            ])
            .output()
            .or_fail()?;
        verify_that!(output.status.success(), eq(true)).with_failure_message(|| {
            format!(
                "tmux could not report the pane: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
        let shown = String::from_utf8_lossy(&output.stdout).into_owned();
        // Each field is empty where it does not apply.
        Ok(
            match shown.trim().split('|').collect::<Vec<_>>().as_slice() {
                ["0", ..] => Program::Running,
                // tmux 3.4 can report a pane dead before, or without, the status of its process.
                ["1", "", ""] => Program::Ended,
                ["1", code, ""] => Program::Exited(code.parse().or_fail()?),
                ["1", "", signal] => Program::Signalled((*signal).to_owned()),
                _ => Program::Unreadable(shown),
            },
        )
    }

    /// Have the server reap its children, which tmux 3.4 can fail to do on its own: a child it
    /// runs makes a fresh `SIGCHLD`, whose handler collects every exited child, the pane's too.
    pub fn reap(&self) -> Result<()> {
        let ran = self
            .tmux(Path::new("/"))
            .args(["run-shell", "true"])
            .output()
            .or_fail()?;
        verify_that!(ran.status.success(), eq(true)).with_failure_message(|| {
            format!(
                "tmux could not run a shell command: {}",
                String::from_utf8_lossy(&ran.stderr)
            )
        })
    }

    /// The processes on the terminal, which keep it open, as `ps` lists them, and how its pane's
    /// own process stands, for a failure to show.
    pub fn processes(&self) -> String {
        let pane = self
            .tmux(Path::new("/"))
            .args([
                "display-message",
                "-p",
                "-t",
                "test",
                "#{pane_tty} #{pane_pid} #{pane_dead}",
            ])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default();
        let tty = pane
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned();
        let listed = std::process::Command::new("ps")
            .args(["-o", "pid,ppid,stat,args", "-t", &tty])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        indoc::formatdoc!(
            "
            pane (tty pid dead): {pane}
            {listed}"
        )
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.tmux(Path::new("/")).arg("kill-server").status();
    }
}

/// A name no other test's terminal has, from the time and the process.
fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{}-{nanos}", std::process::id())
}

/// How a terminal's program stands.
#[derive(Debug, PartialEq, Eq)]
pub enum Program {
    Running,
    /// Gone, with no exit status or signal reported for it.
    Ended,
    Exited(i32),
    /// Killed by the signal tmux names.
    Signalled(String),
    /// What tmux reported, which said neither.
    Unreadable(String),
}
