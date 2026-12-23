//! A stand-in for a delegate CLI, for the tests that run the real `agentmux` against it.
//!
//! A test copies it into a directory of its own under the name of the CLI it plays, `claude`,
//! `codex` or `agy`, puts that directory on the delegate's `PATH`, and writes beside it the
//! [`FAKE_DELEGATE_CONFIG`] that says what to do.
//! It reads its configuration from beside its own executable rather than from its environment or
//! its arguments, because agentmux decides both: the environment is an allowlist and the
//! arguments are the vendor's.
//!
//! Asked for `--version` it says so and exits.
//! Otherwise it reads its question from stdin: to its end, or as its first line when its
//! arguments say `--input-format stream-json`, as a Claude turn's do once its supervisor holds its
//! input open.
//! Started as agy is, with `--print=`, it reads to the end of its input and refuses anything but
//! the one stream-json record agy takes, as agy itself would.
//! It then writes the configured stream and stderr, saves the session that stream announces
//! where the CLI it plays keeps its sessions when the configuration names a directory it may save
//! in, waits until the configured release file exists, its directory has gone or [`LONGEST_WAIT`]
//! has passed, writes what it was told to write last, and exits with the configured status.
//! A configuration can give later runs, such as a resumed turn, something else to do.
//! It is portable, so the same scenario runs on every platform agentmux supports.

use std::io::{BufRead as _, Read as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::Deserialize;

/// The configuration's file name, beside the executable.
const FAKE_DELEGATE_CONFIG: &str = "fake-delegate.json";

/// Where each run appends the arguments it was started with, as one JSON array per line, beside
/// the executable, so a test can check what the delegate actually received.
const FAKE_DELEGATE_ARGV: &str = "fake-delegate-argv.jsonl";

/// How long the fake waits for its release before it goes on regardless.
///
/// A test that is killed while its fake waits, as nextest kills one that outlives its timeout,
/// runs none of its destructors and removes nothing, and on Unix the kill reaches only the
/// test's own process group, which neither the supervisor nor the fake is in.
/// Leaving on its own after a while is then what keeps the fake, and the supervisor waiting on
/// it, from running on forever.
/// It is longer than nextest lets any of these tests run.
const LONGEST_WAIT: Duration = Duration::from_secs(300);

/// What the fake does: on its first run, and on each later one.
#[derive(Debug, Deserialize)]
struct Config {
    /// The first run.
    #[serde(flatten)]
    first: Run,
    /// The second run, the third and so on; a run past the end of these repeats the last.
    #[serde(default)]
    later: Vec<Run>,
    /// The directory, owned by the test, that the fake may save the session it announces in, as
    /// the CLI it plays does; without one it saves nothing.
    #[serde(default)]
    sessions_in: Option<PathBuf>,
}

impl Config {
    /// What run `number`, counted from 1, does.
    fn run(&self, number: usize) -> &Run {
        number
            .checked_sub(2)
            .and_then(|index| self.later.get(index).or(self.later.last()))
            .unwrap_or(&self.first)
    }
}

/// What one run of the fake does.
#[derive(Debug, Deserialize)]
struct Run {
    /// Written to stdout as soon as the question has been read.
    #[serde(default)]
    stdout: String,
    /// Whether every input line, the question first, is written back to stdout marked as a replay,
    /// as Claude writes back each message it takes.
    #[serde(default)]
    replays_input: bool,
    /// Written to stderr straight after.
    #[serde(default)]
    stderr: String,
    /// A file whose appearance lets the fake go on; without one it goes on at once.
    #[serde(default)]
    release_path: Option<PathBuf>,
    /// Written to stdout once released, as a CLI flushes its closing event on its way out.
    #[serde(default)]
    stdout_on_release: String,
    /// The exit status.
    #[serde(default)]
    exit_code: u8,
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("fake-delegate 1.0.0");
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(reason) => {
            eprintln!("fake-delegate: {reason}");
            ExitCode::from(70)
        }
    }
}

/// Append this run's arguments, less the program name, to `path`, and say which run this is,
/// counted from 1.
fn record_argv(path: &std::path::Path) -> Result<usize, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let line = serde_json::to_string(&argv).map_err(|err| format!("cannot encode argv: {err}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    writeln!(file, "{line}").map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    let recorded = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    Ok(recorded.lines().count())
}

/// Refuse an agy question that is not exactly one `{"event":"user","message":{"content":…}}`
/// record.
fn check_agy_record(question: &str) -> Result<(), String> {
    let mut lines = question.lines();
    let record = lines
        .next()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| {
            record.get("event").and_then(serde_json::Value::as_str) == Some("user")
                && record
                    .pointer("/message/content")
                    .is_some_and(serde_json::Value::is_string)
        });
    match (record, lines.next()) {
        (Some(_), None) => Ok(()),
        _ => Err(format!(
            "agy takes one stream-json user record, not {question:?}"
        )),
    }
}

/// Write the input `line` back to stdout as Claude replays a user message.
fn replay(line: &str) {
    if let Ok(mut message) = serde_json::from_str::<serde_json::Value>(line)
        && let Some(fields) = message.as_object_mut()
    {
        fields.insert("isReplay".to_owned(), true.into());
        println!("{message}");
    }
}

fn run() -> Result<u8, String> {
    let config_path = std::env::current_exe()
        .map_err(|err| format!("cannot locate itself: {err}"))?
        .with_file_name(FAKE_DELEGATE_CONFIG);
    let text = std::fs::read_to_string(&config_path)
        .map_err(|err| format!("cannot read {}: {err}", config_path.display()))?;
    let config: Config = serde_json::from_str(&text)
        .map_err(|err| format!("cannot parse {}: {err}", config_path.display()))?;
    let number = record_argv(&config_path.with_file_name(FAKE_DELEGATE_ARGV))?;
    let sessions_in = config.sessions_in.clone();
    let config = config.run(number);

    // agy also takes `--input-format stream-json`, but reads its input to the end, where Claude
    // reads one line and keeps its input open.
    let agy = std::env::args().any(|arg| arg == "--print=");
    let streamed = std::env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| pair == ["--input-format", "stream-json"]);
    let mut question = String::new();
    let read = if streamed && !agy {
        std::io::stdin().lock().read_line(&mut question)
    } else {
        std::io::stdin().read_to_string(&mut question)
    };
    read.map_err(|err| format!("cannot read the question: {err}"))?;
    if agy {
        check_agy_record(&question)?;
    }
    let mut stdout = std::io::stdout();
    write!(stdout, "{}", config.stdout).map_err(|err| format!("cannot write stdout: {err}"))?;
    stdout
        .flush()
        .map_err(|err| format!("cannot flush stdout: {err}"))?;
    eprint!("{}", config.stderr);
    // Saved where the CLI it plays keeps its sessions, as that CLI does, so a follow-up finds it.
    if let Some(sessions_in) = &sessions_in {
        let env = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let cwd =
            std::env::current_dir().map_err(|err| format!("cannot read its directory: {err}"))?;
        agentmux::testing::save_announced_session(&env, &cwd, &config.stdout, sessions_in);
    }

    if config.replays_input {
        replay(&question);
        std::thread::spawn(|| {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                replay(&line);
            }
        });
    }

    // A release file whose directory has gone belongs to a test that has finished, which is
    // released too, so a fake never outlives the test that started it.
    if let Some(release) = &config.release_path {
        let deadline = Instant::now() + LONGEST_WAIT;
        while !release.exists()
            && release.parent().is_some_and(std::path::Path::exists)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    write!(stdout, "{}", config.stdout_on_release)
        .map_err(|err| format!("cannot write stdout: {err}"))?;
    stdout
        .flush()
        .map_err(|err| format!("cannot flush stdout: {err}"))?;
    Ok(config.exit_code)
}
