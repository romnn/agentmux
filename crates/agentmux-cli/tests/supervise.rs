//! Eager settlement and `agentmux wait`, end to end: the real `agentmux` executable as the
//! command, the supervisor and the waiter, against a fake delegate CLI.
//!
//! The fake is this package's `fake-delegate` example, built for the test run on first use and
//! copied into each test's own directory as `claude`, beside the configuration that says what it
//! prints, when it may leave and with which status.
//! Every command is a separate process, as it is for a caller: `agentmux start` exits at once, so
//! nothing but the supervisor is left to settle the turn, and these tests check the files
//! themselves rather than asking agentmux.
//! Nothing here is specific to one platform.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use agentmux::run::{RunId, RunStore, WaitEnd, WaitFor, WaitTarget, WakeOn};
use agentmux::testing::{ScriptedLauncher, fixtures};
use agentmux::transcript::TurnState;
use googletest::prelude::*;

/// An example of this package, built once per test process into `built` with the profile and
/// target the tests run with.
fn example(
    built: &std::sync::OnceLock<std::result::Result<PathBuf, String>>,
    name: &str,
) -> Result<PathBuf> {
    built
        .get_or_init(|| {
            escargot::CargoBuild::new()
                .package("agentmux-cli")
                .example(name)
                .current_release()
                .current_target()
                .run()
                .map(|built| built.path().to_path_buf())
                .map_err(|err| format!("cannot build the {name} example: {err}"))
        })
        .clone()
        .or_fail()
}

/// The fake delegate.
fn fake_delegate() -> Result<PathBuf> {
    static BUILT: std::sync::OnceLock<std::result::Result<PathBuf, String>> =
        std::sync::OnceLock::new();
    example(&BUILT, "fake-delegate")
}

/// A caller that captures the command it runs, standing between a test and `agentmux`.
fn capture_wrapper() -> Result<PathBuf> {
    static BUILT: std::sync::OnceLock<std::result::Result<PathBuf, String>> =
        std::sync::OnceLock::new();
    example(&BUILT, "capture-wrapper")
}

/// What the fake delegate does, as its configuration file spells it.
struct FakeRun<'a> {
    stdout: &'a str,
    stderr: &'a str,
    exit_code: u8,
}

/// One machine: a home, a project, a state directory, and a `PATH` holding only the fake.
struct Machine {
    root: tempfile::TempDir,
    bin: PathBuf,
    /// The file whose creation lets the fake leave.
    release: PathBuf,
}

/// The environment variables a Windows process needs before it can start at all, passed through
/// where the test process has them; elsewhere none is set.
const PASSED_THROUGH: &[&str] = &["SystemRoot", "SystemDrive", "windir", "TEMP", "TMP"];

/// A machine whose `claude` is the fake, playing `run`.
fn machine(run: &FakeRun<'_>) -> Result<Machine> {
    let root = tempfile::tempdir().or_fail()?;
    let bin = root.path().join("bin");
    for dir in [
        bin.clone(),
        root.path().join("home"),
        root.path().join("project"),
    ] {
        std::fs::create_dir_all(dir).or_fail()?;
    }
    let release = root.path().join("release");
    let fake = bin.join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(fake_delegate()?, &fake).or_fail()?;
    let config = serde_json::json!({
        "stdout": run.stdout,
        "stderr": run.stderr,
        "release_path": release,
        "exit_code": run.exit_code,
        "sessions_in": root.path(),
    });
    std::fs::write(bin.join("fake-delegate.json"), config.to_string()).or_fail()?;
    Ok(Machine { root, bin, release })
}

impl Machine {
    /// `agentmux` with `args`, in the project, with this machine's environment and nothing else.
    fn agentmux(&self, args: &[&str]) -> Command {
        self.command(Path::new(env!("CARGO_BIN_EXE_agentmux")), args)
    }

    /// `program` with `args`, in the project, with this machine's environment and nothing else.
    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let home = self.root.path().join("home");
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(self.root.path().join("project"))
            .env_clear()
            .env("PATH", &self.bin)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("AGENTMUX_STATE_DIR", self.root.path().join("state"))
            .stdin(Stdio::null());
        for name in PASSED_THROUGH {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }

    /// Start a consultation, as a caller's `agentmux start` does, and return its id once that
    /// command has exited and its output has ended.
    ///
    /// Its output is a pipe, as a host capturing it has: the supervisor and the delegate it
    /// starts outlive the command, and must hold none of that pipe.
    fn start(&self) -> Result<String> {
        started_run(&run_in_background(self.agentmux(START))?.finish(COMMAND_LIMIT)?)
    }

    /// Start `agentmux wait` on the consultation, in the background.
    fn spawn_wait(&self, run_id: &str, extra: &[&str]) -> Result<Running> {
        let mut args = vec!["wait", run_id];
        args.extend_from_slice(extra);
        run_in_background(self.agentmux(&args))
    }

    /// This machine's store, opened by a process that finds none of the processes its turns run.
    fn reader_that_finds_no_process(&self) -> Result<RunStore> {
        RunStore::open(
            self.root.path().join("state"),
            Arc::new(ScriptedLauncher::default()),
            BTreeMap::new(),
        )
        .or_fail()
    }

    fn run_dir(&self, run_id: &str) -> PathBuf {
        self.root.path().join("state").join("runs").join(run_id)
    }

    fn marker(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id)
            .join("turns")
            .join("0001")
            .join("settled.json")
    }

    fn release(&self) -> Result<()> {
        std::fs::write(&self.release, "").or_fail()
    }
}

impl Drop for Machine {
    /// Lets a fake still waiting leave, so no test leaves one behind; one that misses the file
    /// leaves once the directory holding it is removed.
    fn drop(&mut self) {
        std::fs::write(&self.release, "").ok();
    }
}

/// Wait up to `limit` for `path` to exist.
fn until_exists(path: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    path.exists()
}

/// The arguments of the `agentmux start` every test begins with.
const START: &[&str] = &[
    "start",
    "--json",
    "--delegate",
    "claude",
    "--model",
    "opus",
    "Review it.",
];

/// The id of the consultation `agentmux start` reported, once it succeeded.
fn started_run(output: &Finished) -> Result<String> {
    if !output.status.success() {
        fail!("start failed: {}", output.stderr)?;
    }
    let status: serde_json::Value = serde_json::from_str(&output.stdout).or_fail()?;
    status
        .get("run_id")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .or_fail()
}

/// The longest any one `agentmux` command these tests run may take, so a test that would hang
/// fails instead.
const COMMAND_LIMIT: Duration = Duration::from_secs(60);

/// An `agentmux` command running in the background, its output read as it is written, so a full
/// pipe never stalls it.
struct Running {
    child: Child,
    stdout: Receiver<String>,
    stderr: Receiver<String>,
}

/// How a command ended, and everything it printed.
struct Finished {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// Start `command` with both outputs piped and read in the background.
///
/// This process's own standard handles are kept from it first, as agentmux keeps its own from
/// the processes it starts, so the runner capturing this test is not held open by a supervisor
/// that outlives it.
fn run_in_background(mut command: Command) -> Result<Running> {
    agentmux::testing::keep_std_handles_from_children();
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .or_fail()?;
    let stdout = read_in_background(child.stdout.take().or_fail()?);
    let stderr = read_in_background(child.stderr.take().or_fail()?);
    Ok(Running {
        child,
        stdout,
        stderr,
    })
}

/// Read `pipe` to its end on a thread of its own, and hand over what it held.
fn read_in_background(mut pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        if pipe.read_to_string(&mut text).is_ok() {
            sender.send(text).ok();
        }
    });
    receiver
}

impl Running {
    /// Whether it is still running.
    fn is_running(&mut self) -> Result<bool> {
        Ok(self.child.try_wait().or_fail()?.is_none())
    }

    /// Wait up to `limit` for it to exit and for its output to end, failing rather than hanging.
    ///
    /// Output that stays open after the command has exited is held by a process it started,
    /// which is the leak of a caller's pipes into a detached supervisor this suite guards
    /// against.
    fn finish(mut self, limit: Duration) -> Result<Finished> {
        let deadline = Instant::now() + limit;
        let status = exit_within(&mut self.child, limit)?;
        // A moment at least, for the reader threads to see the end once the command has gone.
        let remaining = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_secs(2))
        };
        // Output that stays open after the command has exited is held by a process it started.
        let stdout = self.stdout.recv_timeout(remaining()).ok();
        let stderr = self.stderr.recv_timeout(remaining()).ok();
        let (stdout, stderr) = stdout.zip(stderr).or_fail()?;
        Ok(Finished {
            status,
            stdout,
            stderr,
        })
    }
}

/// Wait up to `limit` for `child` to exit, killing it rather than hanging the test.
fn exit_within(child: &mut Child, limit: Duration) -> Result<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().or_fail()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            fail!("the process did not exit within {limit:?}")?;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A delegate that leaves with nothing asking about its consultation leaves its turn settled on
/// disk: the marker, and the final transcript it vouches for, without a single agentmux call.
#[gtest]
fn a_turn_settles_with_nothing_asking() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let run_id = machine.start()?;
    let marker = machine.marker(&run_id);

    // Its stream has ended, but it has not left, so nothing is settled yet.
    std::thread::sleep(Duration::from_millis(500));
    assert_that!(marker.exists(), eq(false));

    machine.release()?;
    assert_that!(until_exists(&marker, Duration::from_secs(10)), eq(true));

    // The marker commits the transcript as it stands on disk.
    let settled: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).or_fail()?).or_fail()?;
    let transcript =
        std::fs::read_to_string(machine.run_dir(&run_id).join("transcript.md")).or_fail()?;
    assert_that!(settled.get("version"), some(eq(&serde_json::json!(2))));
    // Numbered as its directory, `turns/0001`, is.
    assert_that!(settled.get("turn"), some(eq(&serde_json::json!(1))));
    assert_that!(
        settled.pointer("/outcome/state"),
        some(eq(&serde_json::json!("completed")))
    );
    assert_that!(
        settled.get("transcript_end"),
        some(eq(&serde_json::json!(transcript.len())))
    );
    assert_that!(transcript, contains_substring("FIXTURE_OK"));
    assert_that!(transcript, contains_substring("_Turn 1 completed"));
    Ok(())
}

#[gtest]
fn queued_follow_ups_drain_in_order_after_the_submitting_commands_exit() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let run_id = machine.start()?;
    let queued = |question| -> Result<serde_json::Value> {
        let reply =
            run_in_background(machine.agentmux(&["queue-follow-up", "--json", &run_id, question]))?
                .finish(COMMAND_LIMIT)?;
        verify_that!(reply.stderr, eq(""))?;
        verify_that!(reply.status.success(), eq(true))?;
        serde_json::from_str(&reply.stdout).or_fail()
    };
    let first = queued("First queued question")?;
    let withdrawn = queued("Withdraw this question")?;
    let last = queued("Last queued question")?;
    let id = withdrawn
        .get("id")
        .and_then(serde_json::Value::as_str)
        .or_fail()?;
    let removed = run_in_background(machine.agentmux(&["withdraw-follow-up", &run_id, id]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(removed.status.success(), eq(true));
    let run_dir = machine.run_dir(&run_id);
    let second = run_dir.join("turns/0002");
    let third = run_dir.join("turns/0003");
    assert_that!(second.exists(), eq(false));
    machine.release()?;
    assert_that!(
        until_exists(&third.join("settled.json"), Duration::from_secs(12)),
        eq(true)
    );
    let queue_id = |dir: &Path| -> Result<serde_json::Value> {
        serde_json::from_slice(&std::fs::read(dir.join("queued-follow-up.json")).or_fail()?)
            .or_fail()
    };
    assert_that!(queue_id(&second)?, eq(first.get("id").or_fail()?));
    assert_that!(queue_id(&third)?, eq(last.get("id").or_fail()?));
    let transcript = std::fs::read_to_string(run_dir.join("transcript.md")).or_fail()?;
    assert_that!(
        transcript,
        not(contains_substring("Withdraw this question"))
    );
    assert_that!(run_dir.join("turns/0004").exists(), eq(false));
    Ok(())
}

#[gtest]
fn cancellation_keeps_pending_follow_ups_held() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: "",
        stderr: "",
        exit_code: 0,
    })?;
    let run_id = machine.start()?;
    let queued =
        run_in_background(machine.agentmux(&["queue-follow-up", &run_id, "Run this later"]))?
            .finish(COMMAND_LIMIT)?;
    assert_that!(queued.status.success(), eq(true));
    let cancelled = run_in_background(machine.agentmux(&["cancel", &run_id, "--json"]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(cancelled.status.success(), eq(true));
    let status: serde_json::Value = serde_json::from_str(&cancelled.stdout).or_fail()?;
    assert_that!(
        status.pointer("/follow_up_queue/held"),
        some(eq(&serde_json::json!("the consultation was cancelled")))
    );
    assert_that!(
        status.pointer("/follow_up_queue/pending/0/question"),
        some(eq(&serde_json::json!("Run this later")))
    );
    assert_that!(
        machine.run_dir(&run_id).join("turns/0002").exists(),
        eq(false)
    );
    Ok(())
}

/// A queue held by a failed turn in which the delegate said nothing is not resumed: there is no
/// conversation to continue, so `resume-follow-up-queue` refuses with that reason, the queue
/// stays held, and no turn starts.
/// Once the consultation is continued in a fresh session, it refuses for that instead.
#[gtest]
fn a_queue_held_by_a_turn_with_nothing_to_continue_is_not_resumed() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: "",
        stderr: "boom: the model is unavailable",
        exit_code: 3,
    })?;
    let run_id = machine.start()?;
    let queued =
        run_in_background(machine.agentmux(&["queue-follow-up", &run_id, "Run this later"]))?
            .finish(COMMAND_LIMIT)?;
    assert_that!(queued.status.success(), eq(true));
    machine.release()?;
    let status = |machine: &Machine| -> Result<serde_json::Value> {
        let read = run_in_background(machine.agentmux(&["status", &run_id, "--json"]))?
            .finish(COMMAND_LIMIT)?;
        serde_json::from_str(&read.stdout).or_fail()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while status(&machine)?.pointer("/follow_up_queue/held").is_none() {
        verify_that!(Instant::now() < deadline, eq(true))
            .with_failure_message(|| "the queue never held".to_owned())?;
        std::thread::sleep(Duration::from_millis(100));
    }

    let resumed = run_in_background(machine.agentmux(&["resume-follow-up-queue", &run_id]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(resumed.status.success(), eq(false));
    assert_that!(
        resumed.stderr,
        contains_substring("without the delegate saying or doing anything")
    );
    let status = status(&machine)?;
    assert_that!(
        status.pointer("/follow_up_queue/held"),
        some(eq(&serde_json::json!("turn 1 failed")))
    );
    assert_that!(
        status.pointer("/follow_up_queue/pending/0/question"),
        some(eq(&serde_json::json!("Run this later")))
    );
    assert_that!(
        machine.run_dir(&run_id).join("turns/0002").exists(),
        eq(false)
    );

    let fresh = run_in_background(machine.agentmux(&["continue-fresh", &run_id, "Finish it."]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(fresh.status.success(), eq(true), "{}", fresh.stderr);
    let resumed = run_in_background(machine.agentmux(&["resume-follow-up-queue", &run_id]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(resumed.status.success(), eq(false));
    assert_that!(
        resumed.stderr,
        contains_substring("continued in a fresh session")
    );
    Ok(())
}

/// A caller capturing a wrapper that itself captures `agentmux start` sees the end of the
/// wrapper's output once the wrapper exits, while the turn it started still runs.
///
/// On Windows the wrapper's captured output is inheritable in it, so a wrapper that did not keep
/// its standard handles from `agentmux` would pass them on beside the pipes it gives it, and on
/// into the supervisor and the delegate, past where agentmux can tell them apart.
/// Elsewhere a child's standard descriptors replace its parent's, and nothing can leak this way.
#[gtest]
fn a_caller_of_a_wrapper_that_captures_agentmux_sees_its_output_end() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let mut args = vec![env!("CARGO_BIN_EXE_agentmux")];
    args.extend_from_slice(START);
    let wrapper = run_in_background(machine.command(&capture_wrapper()?, &args))?;

    // The wrapper's output ended with the wrapper, before the delegate it led to was let go.
    let run_id = started_run(&wrapper.finish(COMMAND_LIMIT)?)?;
    let marker = machine.marker(&run_id);
    assert_that!(marker.exists(), eq(false));

    // The turn still settles as usual once the delegate leaves.
    machine.release()?;
    assert_that!(until_exists(&marker, Duration::from_secs(10)), eq(true));
    Ok(())
}

/// `agentmux wait` blocks while the turn runs, returns within a moment of its settling, and
/// exits with a status that says how it ended: 0 completed, 10 failed, 11 cancelled.
#[gtest]
fn agentmux_wait_returns_on_settlement_with_its_outcome() -> Result<()> {
    let cases = [
        // Completed
        (
            FakeRun {
                stdout: fixtures::CLAUDE_HAPPY,
                stderr: "",
                exit_code: 0,
            },
            false,
            0,
        ),
        // Failed: it left with no terminal event, explained on stderr
        (
            FakeRun {
                stdout: "",
                stderr: "boom: the model is unavailable",
                exit_code: 3,
            },
            false,
            10,
        ),
        // Cancelled while it ran
        (
            FakeRun {
                stdout: "",
                stderr: "",
                exit_code: 0,
            },
            true,
            11,
        ),
    ];
    for (run, cancel, expected) in cases {
        let machine = machine(&run)?;
        let run_id = machine.start()?;
        let mut waiter = machine.spawn_wait(&run_id, &[])?;

        // Still running, so still waiting.
        std::thread::sleep(Duration::from_millis(500));
        assert_that!(waiter.is_running()?, eq(true), "{expected}");

        let ended = Instant::now();
        if cancel {
            let cancelled =
                run_in_background(machine.agentmux(&["cancel", &run_id]))?.finish(COMMAND_LIMIT)?;
            assert_that!(cancelled.status.success(), eq(true));
        } else {
            machine.release()?;
        }
        let waited = waiter.finish(Duration::from_secs(20))?;
        assert_that!(waited.status.code(), some(eq(expected)));
        // Settled by the supervisor within a tenth of a second, seen within half of one; the
        // rest is slack for a loaded machine.
        if !cancel {
            assert_that!(
                ended.elapsed() < Duration::from_secs(3),
                eq(true),
                "returned {:?} after the delegate was let go",
                ended.elapsed()
            );
        }
        assert_that!(
            waited.stdout,
            contains_substring("turn 1 settled"),
            "{expected}"
        );
        assert_that!(machine.marker(&run_id).exists(), eq(true));
    }
    Ok(())
}

/// `agentmux ask` and `agentmux follow-up` exit as `wait` does for the turn they started: 10
/// for a failed one, 124 when `--wait` elapsed with it still running, and 11 for a cancelled one.
#[gtest]
fn ask_and_follow_up_exit_with_how_their_turn_ended() -> Result<()> {
    let ask = |machine: &Machine, wait: &str| {
        run_in_background(machine.agentmux(&[
            "ask",
            "--json",
            "--delegate",
            "claude",
            "--model",
            "opus",
            "Review it.",
            "--wait",
            wait,
        ]))
    };

    let failing = machine(&FakeRun {
        stdout: "",
        stderr: "boom: the model is unavailable",
        exit_code: 3,
    })?;
    let asking = ask(&failing, "30")?;
    failing.release()?;
    let asked = asking.finish(COMMAND_LIMIT)?;
    assert_that!(asked.status.code(), some(eq(10)), "{}", asked.stderr);
    let asked: serde_json::Value = serde_json::from_str(&asked.stdout).or_fail()?;
    assert_that!(
        asked.pointer("/outcome/state"),
        some(eq(&serde_json::json!("failed")))
    );

    let answering = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let asked = ask(&answering, "1")?.finish(COMMAND_LIMIT)?;
    assert_that!(asked.status.code(), some(eq(124)), "{}", asked.stderr);
    assert_that!(
        asked.stderr,
        contains_substring("still running after the wait")
    );
    let asked: serde_json::Value = serde_json::from_str(&asked.stdout).or_fail()?;
    let run_id = asked
        .get("run_id")
        .and_then(serde_json::Value::as_str)
        .or_fail()?
        .to_owned();
    answering.release()?;
    let settled = answering
        .spawn_wait(&run_id, &[])?
        .finish(Duration::from_secs(20))?;
    assert_that!(settled.status.code(), some(eq(0)));

    // The follow-up's delegate is held until it is cancelled.
    std::fs::remove_file(&answering.release).or_fail()?;
    let following = run_in_background(answering.agentmux(&[
        "follow-up",
        &run_id,
        "--wait",
        "30",
        "And again.",
    ]))?;
    assert_that!(
        until_exists(
            &answering.run_dir(&run_id).join("turns/0002"),
            Duration::from_secs(10)
        ),
        eq(true)
    );
    let cancelled =
        run_in_background(answering.agentmux(&["cancel", &run_id]))?.finish(COMMAND_LIMIT)?;
    assert_that!(cancelled.status.success(), eq(true), "{}", cancelled.stderr);
    let followed = following.finish(COMMAND_LIMIT)?;
    assert_that!(followed.status.code(), some(eq(11)), "{}", followed.stderr);
    Ok(())
}

/// `agentmux wait` exits 13 for a completed turn that left work running, and names the commands
/// in the report, as `status` and the transcript do; a cancelled turn's report is the
/// cancellation's doing, so its wait still exits 11.
#[gtest]
fn a_turn_that_left_work_running_exits_13_unless_it_was_cancelled() -> Result<()> {
    let report = serde_json::json!({
        "version": 1,
        "processes": [],
        "commands": [{"label": "Unit test execution", "pid": 4242, "fate": "no_longer_running"}],
    })
    .to_string();
    for (cancel, expected) in [(false, 13), (true, 11)] {
        let machine = machine(&FakeRun {
            stdout: if cancel { "" } else { fixtures::CLAUDE_HAPPY },
            stderr: "",
            exit_code: 0,
        })?;
        let run_id = machine.start()?;
        std::fs::write(
            machine
                .run_dir(&run_id)
                .join("turns/0001/left-running.json"),
            &report,
        )
        .or_fail()?;
        if cancel {
            let cancelled =
                run_in_background(machine.agentmux(&["cancel", &run_id]))?.finish(COMMAND_LIMIT)?;
            assert_that!(cancelled.status.success(), eq(true));
        } else {
            machine.release()?;
        }
        let waited = machine
            .spawn_wait(&run_id, &["--json"])?
            .finish(Duration::from_secs(20))?;
        assert_that!(
            waited.status.code(),
            some(eq(expected)),
            "{}",
            waited.stderr
        );
        let waited: serde_json::Value = serde_json::from_str(&waited.stdout).or_fail()?;
        let named = waited.pointer("/settled/0/left_running/commands/0/label");
        let status =
            run_in_background(machine.agentmux(&["status", &run_id]))?.finish(COMMAND_LIMIT)?;
        if cancel {
            assert_that!(named, none());
            assert_that!(
                status.stdout,
                not(contains_substring("Unit test execution"))
            );
        } else {
            assert_that!(named, some(eq(&serde_json::json!("Unit test execution"))));
            assert_that!(
                status.stdout,
                contains_substring("Unit test execution (pid 4242, no longer running)")
            );
            let transcript =
                std::fs::read_to_string(machine.run_dir(&run_id).join("transcript.md"))
                    .or_fail()?;
            assert_that!(
                transcript,
                contains_substring(
                    "the delegate was still running 1 background command: Unit test execution"
                )
            );
        }
    }
    Ok(())
}

/// A label given to `agentmux start` comes back from `wait --json` and `list --json`, and
/// `list` finds the consultation by it and by its state.
#[gtest]
fn a_label_reaches_wait_and_list() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let mut labelled = START.to_vec();
    labelled.splice(2..2, ["--label", "REVIEW CRD G1"]);
    let run_id =
        started_run(&run_in_background(machine.agentmux(&labelled))?.finish(COMMAND_LIMIT)?)?;
    machine.release()?;
    let waited = machine
        .spawn_wait(&run_id, &["--json"])?
        .finish(Duration::from_secs(20))?;
    let waited: serde_json::Value = serde_json::from_str(&waited.stdout).or_fail()?;
    assert_that!(
        waited.pointer("/settled/0/label"),
        some(eq(&serde_json::json!("REVIEW CRD G1")))
    );

    let list = |filter: &[&str]| -> Result<serde_json::Value> {
        let mut args = vec!["list", "--json"];
        args.extend_from_slice(filter);
        let listed = run_in_background(machine.agentmux(&args))?.finish(COMMAND_LIMIT)?;
        serde_json::from_str(&listed.stdout).or_fail()
    };
    let found = list(&["--label", "crd", "--state", "completed"])?;
    assert_that!(
        found.pointer("/0/run_id"),
        some(eq(&serde_json::json!(run_id)))
    );
    for field in ["label", "cwd", "model", "outcome", "last_activity"] {
        assert_that!(
            found.pointer(&format!("/0/{field}")),
            some(anything()),
            "{field}"
        );
    }
    assert_that!(list(&["--state", "failed"])?, eq(&serde_json::json!([])));
    Ok(())
}

/// `agentmux continue-fresh` starts a new consultation recorded as continuing the old one, which
/// `status` then names as having continued it.
#[gtest]
fn continue_fresh_links_the_new_consultation_to_the_old() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    machine.release()?;
    let old = machine.start()?;
    machine
        .spawn_wait(&old, &[])?
        .finish(Duration::from_secs(20))?;
    let json = |args: &[&str]| -> Result<serde_json::Value> {
        let finished = run_in_background(machine.agentmux(args))?.finish(COMMAND_LIMIT)?;
        if !finished.status.success() {
            fail!("{args:?} failed: {}", finished.stderr)?;
        }
        serde_json::from_str(&finished.stdout).or_fail()
    };
    let fresh = json(&["continue-fresh", &old, "Finish it.", "--json"])?;
    assert_that!(fresh.get("continues"), some(eq(&serde_json::json!(old))));
    let fresh_id = fresh.get("run_id").or_fail()?;
    let old_status = json(&["status", &old, "--json"])?;
    assert_that!(old_status.get("continued_by"), some(eq(fresh_id)));
    Ok(())
}

/// A wait that runs out of time exits 124 and says, under `--json`, that it timed out and what
/// it was still waiting for; the consultation carries on.
#[gtest]
fn a_wait_that_times_out_exits_124() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let run_id = machine.start()?;
    let waited = machine
        .spawn_wait(&run_id, &["--timeout", "1s", "--json"])?
        .finish(Duration::from_secs(20))?;
    assert_that!(waited.status.code(), some(eq(124)));
    let report: serde_json::Value = serde_json::from_str(&waited.stdout).or_fail()?;
    assert_that!(
        report.get("result"),
        some(eq(&serde_json::json!("timed_out")))
    );
    assert_that!(
        report.pointer("/pending/0/run_id"),
        some(eq(&serde_json::json!(run_id)))
    );
    assert_that!(machine.marker(&run_id).exists(), eq(false));

    // It carries on, and settles once its delegate goes.
    machine.release()?;
    assert_that!(
        until_exists(&machine.marker(&run_id), Duration::from_secs(10)),
        eq(true)
    );
    Ok(())
}

/// A delegate the supervisor cannot start is a failed turn kept with the reason, which a wait
/// returns as a failure.
#[gtest]
fn a_delegate_that_cannot_start_is_a_failed_turn() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: "",
        stderr: "",
        exit_code: 0,
    })?;
    std::fs::remove_file(
        machine
            .bin
            .join(format!("claude{}", std::env::consts::EXE_SUFFIX)),
    )
    .or_fail()?;
    let run_id = machine.start()?;
    let waited = machine
        .spawn_wait(&run_id, &[])?
        .finish(Duration::from_secs(20))?;
    assert_that!(waited.status.code(), some(eq(10)));
    let transcript =
        std::fs::read_to_string(machine.run_dir(&run_id).join("transcript.md")).or_fail()?;
    assert_that!(transcript, contains_substring("never started"));
    Ok(())
}

/// A plan the supervisor cannot parse was written by another build, which an agentmux process
/// that outlived an upgrade launches, so the supervisor says to restart it.
#[gtest]
fn a_plan_from_another_version_says_to_restart() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: "",
        stderr: "",
        exit_code: 0,
    })?;
    // A plan as an agentmux that numbered turns from zero wrote it.
    let plan = machine.root.path().join("supervisor-plan.json");
    let written = serde_json::json!({
        "store_root": machine.root.path().join("state"),
        "run_id": "20261028T133126-417503cf",
        "turn_index": 0,
        "launch_id": "0a1b2c",
    });
    std::fs::write(&plan, written.to_string()).or_fail()?;
    let plan = plan.to_string_lossy();
    let supervised = run_in_background(machine.agentmux(&["supervise", plan.as_ref()]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(supervised.status.code(), some(eq(2)));
    assert_that!(
        supervised.stderr,
        all![
            contains_substring("cannot be parsed"),
            contains_substring(env!("CARGO_PKG_VERSION")),
            contains_substring("Restart the agentmux MCP server"),
        ]
    );
    Ok(())
}

/// The supervisor's pid, from the record its caller wrote.
fn supervisor_pid(machine: &Machine, run_id: &str) -> Result<u32> {
    recorded_pid(&machine.run_dir(run_id).join("turns/0001/supervisor.json"))
}

/// The pid of the process the launch record at `path` names.
fn recorded_pid(path: &Path) -> Result<u32> {
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).or_fail()?).or_fail()?;
    record
        .pointer("/launched/pid")
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .or_fail()
}

/// Whether `pid` is a running process, rather than gone or exited and not yet waited for.
fn is_running(pid: u32) -> bool {
    let pid = sysinfo::Pid::from_u32(pid);
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some_and(|process| {
        !matches!(
            process.status(),
            sysinfo::ProcessStatus::Zombie | sysinfo::ProcessStatus::Dead
        )
    })
}

/// Install the machine's fake as npm installs Claude on Windows, with only npm's shim on `PATH`.
#[cfg(windows)]
fn install_behind_npms_shim(machine: &Machine) -> Result<()> {
    let package = machine
        .bin
        .join(r"node_modules\@anthropic-ai\claude-code\bin");
    std::fs::create_dir_all(&package).or_fail()?;
    for file in ["claude.exe", "fake-delegate.json"] {
        std::fs::rename(machine.bin.join(file), package.join(file)).or_fail()?;
    }
    std::fs::write(machine.bin.join("claude.cmd"), fixtures::NPM_CLAUDE_SHIM).or_fail()
}

/// A Claude found on `PATH` is given its input as written, takes a steer, and is the process a
/// cancellation stops.
#[gtest]
fn a_claude_on_the_path_is_steered_and_cancelled() -> Result<()> {
    steer_and_cancel(&replaying_machine()?)
}

/// So is one that only npm's `.cmd` shim leads to, rather than the command interpreter that would
/// run the shim.
#[cfg(windows)]
#[gtest]
fn a_claude_behind_npms_shim_is_steered_and_cancelled() -> Result<()> {
    let machine = replaying_machine()?;
    install_behind_npms_shim(&machine)?;
    steer_and_cancel(&machine)
}

/// A machine whose Claude starts its turn, replays what it is sent, and runs until it is stopped.
fn replaying_machine() -> Result<Machine> {
    let machine = machine(&FakeRun {
        stdout: "",
        stderr: "",
        exit_code: 0,
    })?;
    let config = serde_json::json!({
        "stdout": indoc::indoc! {r#"
            {"type":"system","subtype":"init","session_id":"s-1","model":"opus"}
        "#},
        "replays_input": true,
        "release_path": machine.release,
    });
    std::fs::write(machine.bin.join("fake-delegate.json"), config.to_string()).or_fail()?;
    Ok(machine)
}

fn steer_and_cancel(machine: &Machine) -> Result<()> {
    // Both hold what a command interpreter would expand, split or run.
    const QUESTION: &str = r#"Is "100% & done" | %PATH% ^ < in.txt right?"#;
    const STEER: &str = r#"Say "50% & more" | not %PATH% ^ > out.txt"#;
    let mut start = START.to_vec();
    start.pop();
    start.push(QUESTION);
    let run_id = started_run(&run_in_background(machine.agentmux(&start))?.finish(COMMAND_LIMIT)?)?;
    let turn = machine.run_dir(&run_id).join("turns/0001");
    // The user messages Claude replayed, as it was given them.
    let replayed = || -> Vec<String> {
        std::fs::read_to_string(turn.join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|event| {
                let text = event.pointer("/message/content/0/text")?.as_str()?;
                Some(text.to_owned())
            })
            .collect()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while replayed().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }

    let steered =
        run_in_background(machine.agentmux(&["steer", &run_id, STEER]))?.finish(COMMAND_LIMIT)?;
    assert_that!(steered.status.success(), eq(true), "{}", steered.stderr);
    // The question is followed by agentmux's own note.
    assert_that!(replayed(), elements_are![starts_with(QUESTION), eq(STEER)]);

    // The process recorded, and so stopped, is Claude's own.
    let claude = recorded_pid(&turn.join("launch.json"))?;
    let mut system = sysinfo::System::new().or_fail()?;
    let pid = sysinfo::Pid::from_u32(claude);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    assert_that!(
        system
            .process(pid)
            .map(|process| process.name().to_string_lossy().into_owned()),
        some(eq(&format!("claude{}", std::env::consts::EXE_SUFFIX)))
    );
    let cancelled =
        run_in_background(machine.agentmux(&["cancel", &run_id]))?.finish(COMMAND_LIMIT)?;
    assert_that!(cancelled.status.success(), eq(true), "{}", cancelled.stderr);
    assert_that!(is_running(claude), eq(false));
    Ok(())
}

/// A supervisor that dies does not take its delegate with it, and does not mean the turn is
/// done: the delegate runs on, and once it leaves, the next observer — here a waiter — settles
/// the turn in the supervisor's place.
#[gtest]
fn a_dead_supervisor_leaves_its_turn_to_the_next_observer() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let run_id = machine.start()?;
    // Recorded by the supervisor once it has started the delegate.
    let launch = machine.run_dir(&run_id).join("turns/0001/launch.json");
    assert_that!(until_exists(&launch, Duration::from_secs(10)), eq(true));

    let supervisor = supervisor_pid(&machine, &run_id)?;
    let mut system = sysinfo::System::new().or_fail()?;
    let pid = sysinfo::Pid::from_u32(supervisor);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    assert_that!(
        system.process(pid).is_some_and(sysinfo::Process::kill),
        eq(true)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while is_running(supervisor) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_that!(is_running(supervisor), eq(false));

    // Nothing settles a turn whose delegate is still there.
    std::thread::sleep(Duration::from_millis(300));
    assert_that!(machine.marker(&run_id).exists(), eq(false));

    machine.release()?;
    let waited = machine
        .spawn_wait(&run_id, &[])?
        .finish(Duration::from_secs(20))?;
    assert_that!(waited.status.code(), some(eq(0)));
    assert_that!(machine.marker(&run_id).exists(), eq(true));
    Ok(())
}

/// A reader that cannot find a turn's processes, as in a shell in Codex's sandbox, which has a
/// process table of its own, leaves the turn to its supervisor: it neither settles nor removes it,
/// and reads the settlement the supervisor writes.
///
/// The scripted launcher stands in for such a table: it finds no process it did not start.
#[gtest]
#[tokio::test]
async fn a_reader_that_cannot_find_the_processes_waits_for_the_supervisor() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let id = machine.start()?;
    let launch = machine.run_dir(&id).join("turns/0001/launch.json");
    assert_that!(until_exists(&launch, Duration::from_secs(10)), eq(true));
    let run_id = RunId::parse(&id).or_fail()?;
    let reader = machine.reader_that_finds_no_process()?;
    let turn = reader.pin_turn(&run_id, Some(1))?;
    let target = WaitTarget {
        turn: turn.clone(),
        wake_on: WakeOn::UnrepliedQuestions,
    };

    // Everything that would settle or remove a turn whose delegate has gone leaves this one be.
    assert_that!(reader.status(&run_id)?.settled, eq(false));
    assert_that!(reader.remove(&run_id), err(anything()));
    let waited = reader
        .wait_for(
            &[target],
            WaitFor::All,
            Some(tokio::time::Instant::now() + Duration::from_millis(500)),
        )
        .await?;
    assert_that!(waited.ended_by, matches_pattern!(WaitEnd::TimedOut));
    assert_that!(machine.marker(&id).exists(), eq(false));

    machine.release()?;
    let settled = tokio::time::timeout(COMMAND_LIMIT, reader.wait_for_settlement(&turn))
        .await
        .or_fail()??;
    assert_that!(settled.outcome().state(), eq(TurnState::Completed));
    Ok(())
}

/// A waiter leaves a turn whose exit is recorded to its supervisor, which commits the settlement a
/// moment later: one that may not write the store, as in Codex's sandbox, could only fail to.
#[gtest]
#[tokio::test]
async fn a_recorded_exit_is_left_to_the_running_supervisor() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let id = machine.start()?;
    let turn_dir = machine.run_dir(&id).join("turns/0001");
    assert_that!(
        until_exists(&turn_dir.join("launch.json"), Duration::from_secs(10)),
        eq(true)
    );
    let exit = serde_json::json!({"kind": "exited", "events_len": 0});
    std::fs::write(turn_dir.join("exit.json"), exit.to_string()).or_fail()?;

    let reader = machine.reader_that_finds_no_process()?;
    let target = WaitTarget {
        turn: reader.pin_turn(&RunId::parse(&id).or_fail()?, Some(1))?,
        wake_on: WakeOn::UnrepliedQuestions,
    };
    let waited = reader
        .wait_for(
            &[target],
            WaitFor::All,
            Some(tokio::time::Instant::now() + Duration::from_millis(500)),
        )
        .await?;
    assert_that!(waited.ended_by, matches_pattern!(WaitEnd::TimedOut));
    assert_that!(machine.marker(&id).exists(), eq(false));
    Ok(())
}

/// A reader that cannot find the delegate can still cancel the turn: the supervisor, which finds it,
/// stops it, and the cancellation is over only once it has.
#[gtest]
#[tokio::test]
async fn a_reader_that_cannot_find_the_delegate_cancels_it_through_the_supervisor() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    let id = machine.start()?;
    let launch = machine.run_dir(&id).join("turns/0001/launch.json");
    assert_that!(until_exists(&launch, Duration::from_secs(10)), eq(true));
    let delegate = recorded_pid(&launch)?;

    let cancelled = tokio::time::timeout(
        COMMAND_LIMIT,
        machine
            .reader_that_finds_no_process()?
            .cancel(&RunId::parse(&id).or_fail()?),
    )
    .await
    .or_fail()??;
    assert_that!(is_running(delegate), eq(false));
    assert_that!(cancelled.settled, eq(true));
    Ok(())
}

/// The supervisor starts the delegate with exactly the argument vector the launch recorded, so a
/// Codex turn's permissions — its sandbox, network, unattended approval and the permission
/// profile named for that one launch — reach the CLI it runs, on the first turn and on a
/// follow-up, which names a profile of its own.
#[gtest]
fn the_supervisor_runs_the_permissions_the_launch_recorded() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CODEX_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    // The fake answers `--version` with a release past the one permission profiles need.
    std::fs::copy(
        fake_delegate()?,
        machine
            .bin
            .join(format!("codex{}", std::env::consts::EXE_SUFFIX)),
    )
    .or_fail()?;
    let started = run_in_background(machine.agentmux(&[
        "--codex-launch",
        "exec",
        "start",
        "--json",
        "--delegate",
        "codex",
        "--model",
        "sol",
        "--network-access",
        "Review it.",
    ]))?
    .finish(COMMAND_LIMIT)?;
    let run_id = started_run(&started)?;
    machine.release()?;
    assert_that!(
        until_exists(&machine.marker(&run_id), Duration::from_secs(10)),
        eq(true)
    );

    // The follow-up resumes the session, its fake released already.
    let followed = run_in_background(machine.agentmux(&[
        "--codex-launch",
        "exec",
        "follow-up",
        &run_id,
        "--json",
        "--wait",
        "30",
        "And again.",
    ]))?
    .finish(COMMAND_LIMIT)?;
    if !followed.status.success() {
        fail!("follow-up failed: {}", followed.stderr)?;
    }

    // What each run of the fake was started with, in order.
    let received: Vec<Vec<String>> =
        std::fs::read_to_string(machine.bin.join("fake-delegate-argv.jsonl"))
            .or_fail()?
            .lines()
            .map(|line| serde_json::from_str(line).or_fail())
            .collect::<Result<_>>()?;
    let mut profiles = Vec::new();
    for (index, turn) in ["0001", "0002"].into_iter().enumerate() {
        let recorded: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                machine
                    .run_dir(&run_id)
                    .join("turns")
                    .join(turn)
                    .join("invocation.json"),
            )
            .or_fail()?,
        )
        .or_fail()?;
        let recorded: Vec<String> =
            serde_json::from_value(recorded.get("args").or_fail()?.clone()).or_fail()?;
        // The delegate received exactly what the launch recorded.
        assert_that!(received.get(index), some(eq(&recorded)), "turn {turn}");
        assert_that!(
            recorded,
            contains(eq(r#"approval_policy="never""#)),
            "turn {turn}"
        );
        assert_that!(
            recorded,
            contains(eq(r#"approvals_reviewer="user""#)),
            "turn {turn}"
        );
        assert_that!(recorded, not(contains(eq("--sandbox"))), "turn {turn}");
        let profile = recorded
            .iter()
            .find(|arg| arg.starts_with(r#"default_permissions="agentmux_ro_"#))
            .cloned()
            .or_fail()?;
        profiles.push(profile);
    }
    assert_that!(received.get(1), some(contains(eq("resume"))));
    // A resume names a profile of its own rather than reusing the first turn's.
    assert_that!(profiles.first(), not(eq(profiles.get(1))));
    Ok(())
}

/// An agy turn's supervisor hands agy its question as the one stream-json record agy reads,
/// never as the question's own text, which agy would refuse.
#[gtest]
fn the_supervisor_hands_agy_its_question_as_a_record() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::AGY_TOOL_USE,
        stderr: "",
        exit_code: 0,
    })?;
    std::fs::copy(
        fake_delegate()?,
        machine
            .bin
            .join(format!("agy{}", std::env::consts::EXE_SUFFIX)),
    )
    .or_fail()?;
    let started = run_in_background(machine.agentmux(&[
        "start",
        "--json",
        "--delegate",
        "agy",
        "--model",
        "gemini-3.8-flash-low",
        "Review it.",
    ]))?
    .finish(COMMAND_LIMIT)?;
    let run_id = started_run(&started)?;
    machine.release()?;
    assert_that!(
        until_exists(&machine.marker(&run_id), Duration::from_secs(10)),
        eq(true)
    );

    // The fake answers only when its stdin was the one record agy takes, and fails otherwise.
    let transcript =
        std::fs::read_to_string(machine.run_dir(&run_id).join("transcript.md")).or_fail()?;
    assert_that!(transcript, contains_substring("PROBE_B"));
    assert_that!(transcript, contains_substring("_Turn 1 completed"));
    Ok(())
}

/// A Codex turn that fails with the vendor's "at capacity" error, after saying something in a
/// session it announced.
const CODEX_OVERLOADED: &str = indoc::indoc! {r#"
    {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
    {"type":"turn.started"}
    {"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Halfway through the review."}}
    {"type":"turn.failed","error":{"message":"Selected model is at capacity. Please try a different model."}}
"#};

/// A machine whose `codex` is the fake: its first run prints `first` and fails, every later one
/// answers in the same thread, and none waits for a release.
fn failing_codex_machine(first: &str) -> Result<Machine> {
    let machine = machine(&FakeRun {
        stdout: "",
        stderr: "",
        exit_code: 0,
    })?;
    std::fs::copy(
        fake_delegate()?,
        machine
            .bin
            .join(format!("codex{}", std::env::consts::EXE_SUFFIX)),
    )
    .or_fail()?;
    let config = serde_json::json!({
        "stdout": first,
        "exit_code": 1,
        "later": [{ "stdout": fixtures::CODEX_HAPPY, "exit_code": 0 }],
        "sessions_in": machine.root.path(),
    });
    std::fs::write(machine.bin.join("fake-delegate.json"), config.to_string()).or_fail()?;
    Ok(machine)
}

/// Start a Codex consultation over `codex exec`, whose supervisor waits `delay` before resuming
/// it automatically.
fn start_codex(machine: &Machine, delay: &str) -> Result<String> {
    let started = run_in_background(machine.agentmux(&[
        "--codex-launch",
        "exec",
        "--auto-resume-delay",
        delay,
        "start",
        "--json",
        "--delegate",
        "codex",
        "--model",
        "sol",
        "Review it.",
    ]))?
    .finish(COMMAND_LIMIT)?;
    started_run(&started)
}

/// A JSON record agentmux wrote into the turn directory `turn` of a consultation.
fn turn_record(
    machine: &Machine,
    run_id: &str,
    turn: &str,
    name: &str,
) -> Result<serde_json::Value> {
    let path = machine.run_dir(run_id).join("turns").join(turn).join(name);
    serde_json::from_slice(&std::fs::read(path).or_fail()?).or_fail()
}

/// A turn whose delegate dies in the middle of it says so, and is resumed by its own supervisor in
/// the same session.
#[gtest]
fn an_interrupted_turn_is_resumed_automatically() -> Result<()> {
    let said_something: String = CODEX_OVERLOADED.split_inclusive('\n').take(3).collect();
    let machine = failing_codex_machine(&said_something)?;
    let run_id = start_codex(&machine, "200ms")?;

    let first = machine
        .spawn_wait(&run_id, &["--turn", "1"])?
        .finish(Duration::from_secs(20))?;
    assert_that!(first.status.code(), some(eq(10)));
    assert_that!(first.stdout, contains_substring("failed (interrupted)"));
    assert_that!(
        until_exists(
            &machine.run_dir(&run_id).join("turns/0002/settled.json"),
            Duration::from_secs(20)
        ),
        eq(true)
    );
    let invocation = turn_record(&machine, &run_id, "0002", "invocation.json")?;
    assert_that!(
        invocation.get("auto_resume"),
        some(eq(
            &serde_json::json!({ "attempt": 1, "attempts": 3, "reason": "interrupted" })
        ))
    );
    let transcript =
        std::fs::read_to_string(machine.run_dir(&run_id).join("transcript.md")).or_fail()?;
    // What it had said stays, and the resumed turn completes.
    assert_that!(
        transcript,
        all![
            contains_substring("Halfway through the review."),
            contains_substring("after the delegate's process died mid-turn"),
            contains_substring("FIXTURE_OK"),
        ]
    );
    Ok(())
}

/// A turn that fails because the model is at capacity is resumed by its own supervisor, with
/// nothing asking: it waits, sends "continue" in the same session as the next turn, and that turn
/// completes.
/// A wait on the failed turn says so and names the turn to wait for next.
#[gtest]
fn an_overloaded_turn_is_resumed_automatically() -> Result<()> {
    let machine = failing_codex_machine(CODEX_OVERLOADED)?;
    let run_id = start_codex(&machine, "200ms")?;

    // The failed turn is a failure to `wait`, which names the resume and the turn it starts.
    let first = machine
        .spawn_wait(&run_id, &["--turn", "1"])?
        .finish(Duration::from_secs(20))?;
    assert_that!(first.status.code(), some(eq(10)));
    assert_that!(first.stdout, contains_substring("model overloaded"));
    assert_that!(
        first.stdout,
        contains_substring("resumes this automatically")
            .or(contains_substring("resumed this automatically"))
    );
    assert_that!(first.stdout, contains_substring("--turn 2"));
    let decided = turn_record(&machine, &run_id, "0001", "auto-resume.json")?;
    assert_that!(
        decided.get("state"),
        some(eq(&serde_json::json!("scheduled")))
    );
    assert_that!(decided.get("attempt"), some(eq(&serde_json::json!(1))));

    // The supervisor started turn 2 itself, and it settles as completed.
    assert_that!(
        until_exists(
            &machine.run_dir(&run_id).join("turns/0002/settled.json"),
            Duration::from_secs(20)
        ),
        eq(true)
    );
    let second = machine
        .spawn_wait(&run_id, &["--turn", "2"])?
        .finish(Duration::from_secs(20))?;
    assert_that!(second.status.code(), some(eq(0)));
    assert_that!(second.stdout, contains_substring("FIXTURE_OK"));

    // Turn 2 is recorded as agentmux's own, asked "continue", resuming the same thread, and
    // the transcript says so under its question.
    let invocation = turn_record(&machine, &run_id, "0002", "invocation.json")?;
    assert_that!(
        invocation.get("auto_resume"),
        some(eq(
            &serde_json::json!({ "attempt": 1, "attempts": 12, "reason": "overloaded" })
        ))
    );
    let transcript =
        std::fs::read_to_string(machine.run_dir(&run_id).join("transcript.md")).or_fail()?;
    assert_that!(
        transcript,
        contains_substring("agentmux sent this question itself")
    );
    assert_that!(transcript, contains_substring("automatic resume 1 of 12"));
    assert_that!(
        invocation.get("resumed_from"),
        some(eq(&serde_json::json!(
            "01a0784a-915b-7d92-a381-b53d765296c4"
        )))
    );
    let question = std::fs::read_to_string(machine.run_dir(&run_id).join("turns/0002/question.md"))
        .or_fail()?;
    assert_that!(question, eq("continue"));

    // The consultation reads as completed, with the overload as an earlier failure.
    let status = run_in_background(machine.agentmux(&["status", &run_id, "--json"]))?
        .finish(COMMAND_LIMIT)?;
    let status: serde_json::Value = serde_json::from_str(&status.stdout).or_fail()?;
    assert_that!(
        status.pointer("/outcome/state"),
        some(eq(&serde_json::json!("completed")))
    );
    assert_that!(
        status.pointer("/earlier_failures/0/kind"),
        some(eq(&serde_json::json!("overloaded")))
    );
    assert_that!(status.get("auto_resume"), none());

    // Damage to the later turn's records leaves a wait on the failed turn whole: it still
    // returns that turn, and says only that what followed cannot be read.
    std::fs::write(
        machine.run_dir(&run_id).join("turns/0002/invocation.json"),
        "{ not json",
    )
    .or_fail()?;
    let again = machine
        .spawn_wait(&run_id, &["--turn", "1", "--json"])?
        .finish(Duration::from_secs(20))?;
    assert_that!(again.status.code(), some(eq(10)));
    let again: serde_json::Value = serde_json::from_str(&again.stdout).or_fail()?;
    assert_that!(
        again.pointer("/settled/0/auto_resume/state"),
        some(eq(&serde_json::json!("unknown")))
    );
    assert_that!(
        again.pointer("/settled/0/auto_resume/turn"),
        some(eq(&serde_json::json!(2)))
    );
    Ok(())
}

#[gtest]
fn recovery_finishes_before_the_next_queued_follow_up() -> Result<()> {
    let machine = failing_codex_machine(CODEX_OVERLOADED)?;
    let run_id = start_codex(&machine, "3s")?;
    let queued = run_in_background(machine.agentmux(&[
        "--codex-launch",
        "exec",
        "queue-follow-up",
        &run_id,
        "Then review expiry.",
    ]))?
    .finish(COMMAND_LIMIT)?;
    assert_that!(queued.status.success(), eq(true), "{}", queued.stderr);
    let run_dir = machine.run_dir(&run_id);
    assert_that!(
        until_exists(
            &run_dir.join("turns/0003/settled.json"),
            Duration::from_secs(16)
        ),
        eq(true)
    );
    assert_that!(
        turn_record(&machine, &run_id, "0002", "invocation.json")?.get("auto_resume"),
        some(anything())
    );
    let question = std::fs::read_to_string(run_dir.join("turns/0003/question.md")).or_fail()?;
    assert_that!(question.trim(), eq("Then review expiry."));
    Ok(())
}

/// `cancel` on a consultation whose resume is still pending stops the resume: the supervisor
/// leaves without starting another turn, and the failed turn says the resume was cancelled.
#[gtest]
fn cancel_stops_a_pending_automatic_resume() -> Result<()> {
    let machine = failing_codex_machine(CODEX_OVERLOADED)?;
    let run_id = start_codex(&machine, "1h")?;
    let first = machine
        .spawn_wait(&run_id, &["--turn", "1"])?
        .finish(Duration::from_secs(20))?;
    assert_that!(first.status.code(), some(eq(10)));
    assert_that!(
        first.stdout,
        contains_substring("resumes this automatically")
    );

    // Every other reading of the consultation says so too: the status, `result` and `tail`
    // beside the transcript, and `tail --json`.
    for args in [["status", &run_id], ["result", &run_id], ["tail", &run_id]] {
        let read = run_in_background(machine.agentmux(&args))?.finish(COMMAND_LIMIT)?;
        assert_that!(
            format!("{}{}", read.stdout, read.stderr),
            contains_substring("resumes this automatically"),
            "{args:?}"
        );
    }
    let tailed =
        run_in_background(machine.agentmux(&["tail", &run_id, "--json"]))?.finish(COMMAND_LIMIT)?;
    let tailed: serde_json::Value = serde_json::from_str(&tailed.stdout).or_fail()?;
    assert_that!(
        tailed.pointer("/auto_resume/state"),
        some(eq(&serde_json::json!("scheduled")))
    );

    let cancelled = run_in_background(machine.agentmux(&["cancel", &run_id, "--json"]))?
        .finish(COMMAND_LIMIT)?;
    assert_that!(cancelled.status.success(), eq(true));
    let status: serde_json::Value = serde_json::from_str(&cancelled.stdout).or_fail()?;
    assert_that!(
        status.pointer("/auto_resume/state"),
        some(eq(&serde_json::json!("cancelled")))
    );
    assert_that!(
        status.pointer("/outcome/state"),
        some(eq(&serde_json::json!("failed")))
    );

    // The supervisor sees the cancellation within a second or so and leaves, having started
    // nothing.
    let supervisor = supervisor_pid(&machine, &run_id)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while is_running(supervisor) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_that!(is_running(supervisor), eq(false));
    assert_that!(
        machine.run_dir(&run_id).join("turns/0002").exists(),
        eq(false)
    );
    Ok(())
}

/// The session `fixtures::CLAUDE_HAPPY` announces.
const HAPPY_SESSION: &str = "85ff2d6a-ec24-47cf-a4f8-486a5bb06814";

impl Machine {
    /// Have the fake answer at once, but its second run, the fork's, as a CLI that takes its time to
    /// read the session it forks: it says nothing until it is released, and then answers in a
    /// session of its own.
    fn forked_late(&self) -> Result<()> {
        let fork = serde_json::json!({
            "release_path": self.release,
            "stdout_on_release": fixtures::CLAUDE_HAPPY
                .replace(HAPPY_SESSION, "9f1c21f8-1b3d-4a7e-9a0c-2d6f4b8e5c10"),
        });
        let answer = serde_json::json!({ "stdout": fixtures::CLAUDE_HAPPY });
        let config = serde_json::json!({
            "stdout": fixtures::CLAUDE_HAPPY,
            "sessions_in": self.root.path(),
            "later": [fork, answer],
        });
        std::fs::write(self.bin.join("fake-delegate.json"), config.to_string()).or_fail()
    }

    /// Start a consultation and wait until its first turn has settled.
    fn start_and_settle(&self) -> Result<String> {
        let run_id = self.start()?;
        verify_that!(
            until_exists(&self.marker(&run_id), Duration::from_secs(20)),
            eq(true)
        )?;
        Ok(run_id)
    }

    /// Fork the consultation, and return the fork's id once its CLI has been started.
    fn fork_and_start(&self, run_id: &str) -> Result<String> {
        let forked = run_in_background(self.agentmux(&["fork", "--json", run_id, "And fast?"]))?;
        let fork = started_run(&forked.finish(COMMAND_LIMIT)?)?;
        let launch = self.run_dir(&fork).join("turns/0001/launch.json");
        verify_that!(until_exists(&launch, Duration::from_secs(20)), eq(true))?;
        Ok(fork)
    }
}

/// Whether a fork has read the session is told by the fork's own turn, so one whose supervisor
/// died is waited for all the same.
#[gtest]
fn a_fork_whose_supervisor_died_is_still_waited_for() -> Result<()> {
    let machine = machine(&FakeRun {
        stdout: fixtures::CLAUDE_HAPPY,
        stderr: "",
        exit_code: 0,
    })?;
    machine.forked_late()?;
    let run_id = machine.start_and_settle()?;
    let fork = machine.fork_and_start(&run_id)?;

    let supervisor = supervisor_pid(&machine, &fork)?;
    let mut system = sysinfo::System::new().or_fail()?;
    let pid = sysinfo::Pid::from_u32(supervisor);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    assert_that!(
        system.process(pid).is_some_and(sysinfo::Process::kill),
        eq(true)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while is_running(supervisor) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_that!(is_running(supervisor), eq(false));

    let following =
        run_in_background(machine.agentmux(&["follow-up", &run_id, "--wait", "50", "And again."]))?;
    // The supervisor of that turn says so once it has asked, and has started no delegate.
    let turn = machine.run_dir(&run_id).join("turns/0002");
    let deadline = Instant::now() + Duration::from_secs(20);
    let waits = || {
        std::fs::read_to_string(turn.join("supervisor.log")).is_ok_and(|log| log.contains(&fork))
    };
    while !waits() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_that!(waits(), eq(true));
    assert_that!(turn.join("launch.json").exists(), eq(false));

    machine.release()?;
    let followed = following.finish(COMMAND_LIMIT)?;
    assert_that!(followed.status.code(), some(eq(0)), "{}", followed.stderr);
    // The fork's turn is left to its next reader, as any turn whose supervisor died.
    let waited = machine.spawn_wait(&fork, &[])?;
    let waited = waited.finish(Duration::from_secs(20))?;
    assert_that!(waited.status.code(), some(eq(0)));
    Ok(())
}
