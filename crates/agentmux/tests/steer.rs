//! Steering a consultation through the run store, with the scripted launcher.
//!
//! The scripted launcher runs nothing, so where a test needs the driver's half of the mailbox it
//! plays that half itself, through the same public type the driver uses, and for a Claude turn it
//! plays the supervisor's half and Claude's echo.
//! The driver's protocol with a server is covered by `appserver.rs`, and the two together by the
//! CLI's own end-to-end test, which runs the real executable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentmux::appserver::{DriverPlan, ThreadSource};
use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountChoice, Billing, Delegate, Effort, Invocation, Isolation, ModelId, Permissions,
    SessionRef,
};
use agentmux::driver::STOP_BUDGET;
use agentmux::driver::mailbox::{ClaimedSteer, Mailbox, QuestionAnswer, QuestionReply, SteerReply};
use agentmux::launch::{ExitStatus, LaunchError, LaunchSpec, Launched, Launcher, Liveness};
use agentmux::run::{
    Asked, NotRunningReason, Retention, RunError, RunId, RunStatus, RunStore, StartRequest,
    SteerError, UnsteerableReason, WaitEnd, WaitFor, WaitTarget, WakeOn,
};
use agentmux::testing::{Script, ScriptedLauncher, fixtures};
use agentmux::transcript::{Outcome, TurnState};
use agentmux::vendor::claude::ClaudePermissions;
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;

/// Where a test pretends the agentmux executable lives.
const DRIVER_PATH: &str = "/opt/agentmux/bin/agentmux";

/// A running Codex turn, as a driven turn's capture begins.
const RUNNING_CAPTURE: &str = indoc::indoc! {r#"
    {"type":"thread.started","thread_id":"th-fake"}
    {"type":"turn.started"}
"#};

/// The host environment of a store kept in `dir`, with a home beside the store that the scripted
/// CLIs can save their sessions in, as a follow-up needs.
fn env(dir: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            "HOME".to_owned(),
            dir.join("home").to_string_lossy().into_owned(),
        ),
    ])
}

fn codex(isolation: Isolation) -> Result<Delegate> {
    Ok(Delegate {
        model: ModelId::parse("gpt-6-astra").or_fail()?,
        effort: Some(Effort::parse("high").or_fail()?),
        account: AccountChoice::Default,
        isolation: Some(isolation),
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::WorkspaceWrite),
            network_access: None,
        }),
    })
}

fn claude() -> Result<Delegate> {
    Ok(Delegate {
        model: ModelId::parse("claude-opus-5").or_fail()?,
        effort: Some(Effort::parse("xhigh").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    })
}

struct Harness {
    store: Arc<RunStore>,
    launcher: Arc<ScriptedLauncher>,
    dir: tempfile::TempDir,
}

/// A store that drives inheriting Codex turns through [`DRIVER_PATH`].
fn harness(scripts: impl IntoIterator<Item = Script>) -> Result<Harness> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new(scripts).saving_sessions_in(dir.path()));
    let store = RunStore::open(dir.path(), launcher.clone(), env(dir.path()))
        .or_fail()?
        .with_driver(DRIVER_PATH);
    Ok(Harness {
        store: Arc::new(store),
        launcher,
        dir,
    })
}

impl Harness {
    /// A consultation of `delegate` about a project outside the harness's store.
    fn request(delegate: Delegate) -> StartRequest {
        StartRequest {
            delegate,
            question: "Review the auth module.".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: PathBuf::from("/work/project"),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        }
    }

    /// The plan the `index`th launch's driver was pointed at, read from the launch itself.
    fn plan(&self, index: usize) -> Result<DriverPlan> {
        let launch = self.launcher.launches().into_iter().nth(index).or_fail()?;
        let path = launch.args.get(1).or_fail()?;
        DriverPlan::read(Path::new(path)).or_fail()
    }

    /// The transcript as every reader sees it, from the top.
    fn transcript(&self, run_id: &RunId) -> Result<String> {
        Ok(self.store.page(run_id, 0, usize::MAX)?.text)
    }
}

/// Wait until a steered message has been written into `mailbox`, so a test can act on the turn
/// while the message is known to be waiting.
fn until_submitted(mailbox: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let waiting = std::fs::read_dir(mailbox).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".request.json")
            })
        });
        if waiting {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Play the driver's half of a turn's mailbox: answer the first message with `reply`.
fn spawn_steer_responder(
    mailbox: PathBuf,
    reply: SteerReply,
) -> std::thread::JoinHandle<Option<String>> {
    let mailbox = Mailbox::new(mailbox);
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(claim) = mailbox.claim_all().into_iter().next() {
                let _ = mailbox.write_reply(&claim, &reply);
                return claim.request.message().map(str::to_owned);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    })
}

/// A Codex consultation that inherits its account's settings is launched through the driver,
/// with a plan that carries what `codex exec` would have been given.
#[gtest]
fn an_inheriting_codex_turn_is_launched_through_the_driver() -> Result<()> {
    let first = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"th-fake"}
        {"type":"turn.started"}
        {"type":"item.completed","item":{"id":"i","type":"agent_message","text":"OK"}}
        {"type":"turn.completed"}
    "#};
    let harness = harness([Script::completed(first), Script::running(RUNNING_CAPTURE)])?;

    let request = Harness::request(codex(Isolation::Inherit)?);
    let started = harness.store.start(&request)?;
    let launch = harness.launcher.launches().into_iter().next().or_fail()?;

    // The delegate is the driver, pointed at a plan.
    assert_that!(launch.program, eq(DRIVER_PATH));
    assert_that!(
        launch.args,
        elements_are![eq("codex-app-server"), anything()]
    );
    // The plan keeps the delegate's model, effort and sandbox, and the turn's own files.
    let plan = harness.plan(0)?;
    assert_that!(plan.settings.model.as_str(), eq("gpt-6-astra"));
    assert_that!(
        plan.settings.args,
        contains(eq(r#"model_reasoning_effort="high""#))
    );
    assert_that!(plan.settings.sandbox, eq(SandboxMode::WorkspaceWrite));
    assert_that!(plan.from_session, none());
    assert_that!(plan.billing, eq(Billing::Subscription));
    assert_that!(plan.cwd, eq(&started.cwd));
    // The status reports the pricing the turn runs on.
    assert_that!(started.billing, some(eq(Billing::Subscription)));

    // A follow-up is driven too, and resumes the thread the first turn announced.
    let followed = harness
        .store
        .follow_up(&started.run_id, "And the session code?")?;
    assert_that!(
        harness.plan(1)?.from_session,
        some(eq(&ThreadSource::Resume(
            SessionRef::parse("th-fake").or_fail()?
        )))
    );
    // The running follow-up is the one place `steer` would be offered.
    assert_that!(followed.steerable, eq(true));
    Ok(())
}

/// A consultation started by a store that drives nothing, as `--codex-launch exec` or
/// `AGENTMUX_CODEX_LAUNCH=exec` opens one, stays on `codex exec` when a store that would drive it
/// follows it up.
#[gtest]
#[tokio::test]
async fn a_consultation_started_without_a_driver_stays_on_exec() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let first = Arc::new(
        ScriptedLauncher::new([Script::completed(fixtures::CODEX_HAPPY)])
            .saving_sessions_in(dir.path()),
    );
    let exec_only = RunStore::open(dir.path(), first.clone(), env(dir.path())).or_fail()?;
    let started = exec_only.start(&StartRequest {
        delegate: codex(Isolation::Inherit)?,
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
    exec_only
        .wait_until_terminal(&started.run_id, Duration::from_secs(5))
        .await?;

    let later = Arc::new(
        ScriptedLauncher::new([Script::running(RUNNING_CAPTURE)]).saving_sessions_in(dir.path()),
    );
    let driving = RunStore::open(dir.path(), later.clone(), env(dir.path()))
        .or_fail()?
        .with_driver(DRIVER_PATH);
    driving.follow_up(&started.run_id, "And the session code?")?;

    assert_that!(
        later
            .launches()
            .first()
            .map(|launch| launch.program.clone()),
        some(eq("codex"))
    );
    Ok(())
}

/// A consultation started by a store that has a driver but runs Codex with `exec`, as
/// `--codex-launch exec` opens one, stays on `codex exec` when a store that would drive it
/// follows it up.
#[gtest]
#[tokio::test]
async fn a_consultation_started_by_an_exec_store_with_a_driver_stays_on_exec() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let first = Arc::new(
        ScriptedLauncher::new([Script::completed(fixtures::CODEX_HAPPY)])
            .saving_sessions_in(dir.path()),
    );
    let exec_store = RunStore::open(dir.path(), first.clone(), env(dir.path()))
        .or_fail()?
        .with_driver(DRIVER_PATH)
        .with_codex_exec();
    let started = exec_store.start(&StartRequest {
        delegate: codex(Isolation::Inherit)?,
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
    exec_store
        .wait_until_terminal(&started.run_id, Duration::from_secs(5))
        .await?;

    let later = Arc::new(
        ScriptedLauncher::new([Script::running(RUNNING_CAPTURE)]).saving_sessions_in(dir.path()),
    );
    let driving = RunStore::open(dir.path(), later.clone(), env(dir.path()))
        .or_fail()?
        .with_driver(DRIVER_PATH);
    driving.follow_up(&started.run_id, "And the session code?")?;

    // Both turns ran `codex` itself rather than the driver.
    let programs: Vec<String> = first
        .launches()
        .into_iter()
        .chain(later.launches())
        .map(|launch| launch.program)
        .collect();
    assert_that!(programs, elements_are![eq("codex"), eq("codex")]);
    Ok(())
}

/// A driven consultation followed up through a store that runs Codex with `exec` runs the
/// follow-up with `codex exec`, which cannot be steered.
#[gtest]
#[tokio::test]
async fn a_driven_consultation_followed_up_by_an_exec_store_runs_over_exec() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    harness
        .store
        .wait_until_terminal(&started.run_id, Duration::from_secs(5))
        .await?;

    let later = Arc::new(ScriptedLauncher::new([Script::running(RUNNING_CAPTURE)]));
    let exec_store = RunStore::open(harness.dir.path(), later.clone(), env(harness.dir.path()))
        .or_fail()?
        .with_driver(DRIVER_PATH)
        .with_codex_exec();
    let followed = exec_store.follow_up(&started.run_id, "And the session code?")?;

    // The first turn ran through the driver and the follow-up ran `codex` itself.
    assert_that!(
        harness
            .launcher
            .launches()
            .first()
            .map(|launch| launch.program.clone()),
        some(eq(DRIVER_PATH))
    );
    assert_that!(
        later
            .launches()
            .first()
            .map(|launch| launch.program.clone()),
        some(eq("codex"))
    );
    assert_that!(followed.steerable, eq(false));
    Ok(())
}

/// A consultation that asks for `codex exec` runs every turn with it, its follow-ups included,
/// even from a store that would drive it over the app-server, and is not offered `steer`.
#[gtest]
#[tokio::test]
async fn a_consultation_that_asks_for_exec_runs_over_exec_throughout() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::running(RUNNING_CAPTURE),
    ])?;
    let mut request = Harness::request(codex(Isolation::Inherit)?);
    request.force_codex_exec = true;

    let started = harness.store.start(&request)?;
    harness
        .store
        .wait_until_terminal(&started.run_id, Duration::from_secs(5))
        .await?;
    let followed = harness
        .store
        .follow_up(&started.run_id, "And the session code?")?;

    let programs: Vec<String> = harness
        .launcher
        .launches()
        .into_iter()
        .map(|launch| launch.program)
        .collect();
    assert_that!(programs, elements_are![eq("codex"), eq("codex")]);
    assert_that!(followed.steerable, eq(false));
    Ok(())
}

/// A steer travels to the driver through the mailbox and returns once the delegate accepted it.
#[gtest]
#[tokio::test]
async fn a_steer_is_delivered_through_the_turns_mailbox() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    assert_that!(started.steerable, eq(true));

    let driver = spawn_steer_responder(harness.plan(0)?.mailbox_dir(), SteerReply::Accepted);
    let steered = harness
        .store
        .steer(&started.run_id, "Only look at the auth module.")
        .await;

    assert_that!(steered.map(|status| status.run_id), ok(eq(&started.run_id)));
    assert_that!(
        driver.join().ok().flatten(),
        some(eq("Only look at the auth module."))
    );
    Ok(())
}

/// A refusal from the delegate CLI comes back in its own words.
#[gtest]
#[tokio::test]
async fn a_refused_steer_says_why() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    let driver = spawn_steer_responder(
        harness.plan(0)?.mailbox_dir(),
        SteerReply::Rejected {
            reason: "no active turn".to_owned(),
        },
    );

    let refused = harness
        .store
        .steer(&started.run_id, "REFUSED-SENTINEL")
        .await;
    let _ = driver.join();

    assert_that!(
        refused,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Rejected {
                detail: eq("no active turn"),
                ..
            }
        ))))
    );
    // A refused message is in no reader's view of the consultation.
    assert_that!(
        harness.transcript(&started.run_id)?,
        not(contains_substring("REFUSED-SENTINEL"))
    );
    Ok(())
}

/// A message the driver sent but never heard back about is reported as exactly that: neither
/// delivered nor refused, with the driver's account of why.
#[gtest]
#[tokio::test]
async fn a_steer_the_driver_could_not_confirm_says_so() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    let driver = spawn_steer_responder(
        harness.plan(0)?.mailbox_dir(),
        SteerReply::Unconfirmed {
            reason: "the turn ended before its delivery was confirmed".to_owned(),
        },
    );

    let unknown = harness.store.steer(&started.run_id, "did it land?").await;
    let _ = driver.join();

    assert_that!(
        unknown,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Unconfirmed {
                why: contains_substring("before its delivery was confirmed"),
                ..
            }
        ))))
    );
    Ok(())
}

/// A launcher whose driver answers a steer and leaves in the moment between two looks at it: the
/// first look after the message arrives finds it claimed, and the next finds the driver gone.
struct AnswersAsItLeaves {
    inner: ScriptedLauncher,
    claimed: std::sync::Mutex<Option<(Mailbox, ClaimedSteer)>>,
}

impl AnswersAsItLeaves {
    fn mailbox(&self) -> Option<Mailbox> {
        let launch = self.inner.launches().into_iter().next()?;
        let plan = DriverPlan::read(Path::new(launch.args.get(1)?)).ok()?;
        Some(Mailbox::new(plan.mailbox_dir()))
    }
}

impl Launcher for AnswersAsItLeaves {
    fn liveness(&self, launched: Launched) -> Liveness {
        if let Ok(mut claimed) = self.claimed.lock() {
            if let Some((mailbox, claim)) = claimed.take() {
                let refused = SteerReply::Rejected {
                    reason: "no active turn to steer".to_owned(),
                };
                mailbox.write_reply(&claim, &refused).ok();
                self.inner.mark_process_gone(launched);
            } else if let Some(mailbox) = self.mailbox() {
                *claimed = mailbox.claim_next().map(|claim| (mailbox, claim));
            }
        }
        self.inner.liveness(launched)
    }

    fn launch(&self, spec: &LaunchSpec<'_>) -> std::result::Result<Launched, LaunchError> {
        self.inner.launch(spec)
    }

    fn terminate(&self, launched: Launched) {
        self.inner.terminate(launched);
    }

    fn kill(&self, launched: Launched) {
        self.inner.kill(launched);
    }

    fn reap(&self, launched: Launched) -> Option<ExitStatus> {
        self.inner.reap(launched)
    }

    fn version(&self, invocation: &Invocation, cwd: &Path) -> Option<String> {
        self.inner.version(invocation, cwd)
    }

    fn agy_sandbox_unavailable(&self, invocation: &Invocation) -> Option<String> {
        self.inner.agy_sandbox_unavailable(invocation)
    }
}

/// A reply the driver wrote before it left reaches the caller, however close together the two
/// were.
#[gtest]
#[tokio::test]
async fn a_reply_written_as_the_driver_leaves_is_reported() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(AnswersAsItLeaves {
        inner: ScriptedLauncher::new([Script::running(RUNNING_CAPTURE)]),
        claimed: std::sync::Mutex::default(),
    });
    let store = RunStore::open(dir.path(), launcher, env(dir.path()))
        .or_fail()?
        .with_driver(DRIVER_PATH);
    let started = store.start(&Harness::request(codex(Isolation::Inherit)?))?;

    let steered = store.steer(&started.run_id, "too late").await;

    assert_that!(
        steered,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Rejected {
                detail: contains_substring("no active turn to steer"),
                ..
            }
        ))))
    );
    Ok(())
}

/// A message the driver claimed is never withdrawn: when no answer comes, because the driver left
/// or the delegate stayed silent, the steer is reported unconfirmed, and nothing is recorded.
///
/// A task plays the driver on the paused clock, so the silent case waits out the store's whole
/// confirmation deadline at once.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_claimed_steer_that_is_never_answered_is_unconfirmed() -> Result<()> {
    for (driver_leaves, why) in [
        (true, "left without answering"),
        (false, "did not confirm it within"),
    ] {
        let harness = harness([Script::running(RUNNING_CAPTURE)])?;
        let started = harness
            .store
            .start(&Harness::request(codex(Isolation::Inherit)?))?;
        let mailbox = Mailbox::new(harness.plan(0)?.mailbox_dir());
        let launcher = Arc::clone(&harness.launcher);
        let driver = tokio::spawn(async move {
            for _ in 0..1000 {
                if !mailbox.claim_all().is_empty() {
                    if driver_leaves {
                        launcher.kill(launcher.launch_handle(0));
                    }
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        });
        let steered = harness
            .store
            .steer(&started.run_id, "UNANSWERED-SENTINEL")
            .await;

        assert_that!(driver.await.or_fail()?, eq(true));
        assert_that!(
            steered,
            err(matches_pattern!(RunError::Steer(matches_pattern!(
                SteerError::Unconfirmed {
                    why: contains_substring(why),
                    ..
                }
            ))))
        );
        assert_that!(
            harness.transcript(&started.run_id)?,
            not(contains_substring("UNANSWERED-SENTINEL"))
        );
    }
    Ok(())
}

/// A turn being cancelled takes no steer, its status stops offering one, and the refusal points at
/// `continue_fresh`, since a cancelled consultation cannot be followed up.
#[gtest]
#[tokio::test]
async fn a_turn_being_cancelled_takes_no_steer() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    std::fs::write(harness.plan(0)?.cancel_marker_path(), "").or_fail()?;

    assert_that!(harness.store.status(&started.run_id)?.steerable, eq(false));
    assert_that!(
        harness.store.steer(&started.run_id, "x").await,
        err(all![
            matches_pattern!(RunError::Steer(matches_pattern!(SteerError::NotRunning {
                state: eq(&NotRunningReason::Cancelling),
                ..
            }))),
            displays_as(all![
                contains_substring("`continue_fresh`"),
                not(contains_substring("`follow_up`"))
            ])
        ])
    );
    assert_that!(
        std::fs::read_dir(harness.plan(0)?.mailbox_dir())
            .map(Iterator::count)
            .unwrap_or(0),
        eq(0)
    );
    Ok(())
}

/// A driven turn takes no steer until its capture says the turn began, and the refusal says to
/// retry: not while the thread is opening, and not once it is open but the turn is still being
/// started, when the driver is not yet serving its mailbox.
#[gtest]
#[tokio::test]
async fn a_turn_not_yet_running_takes_no_steer() -> Result<()> {
    for (case, capture) in [
        ("opening its thread", ""),
        (
            "starting its turn",
            indoc::indoc! {r#"
                {"type":"thread.started","thread_id":"th-fake"}
            "#},
        ),
    ] {
        let harness = harness([Script::running(capture)])?;
        let started = harness
            .store
            .start(&Harness::request(codex(Isolation::Inherit)?))?;

        assert_that!(started.steerable, eq(false), "{case}");
        assert_that!(
            harness.store.steer(&started.run_id, "x").await,
            err(all![
                matches_pattern!(RunError::Steer(matches_pattern!(
                    SteerError::Starting { .. }
                ))),
                displays_as(contains_substring("again in a few seconds"))
            ]),
            "{case}"
        );
        assert_that!(
            std::fs::read_dir(harness.plan(0)?.mailbox_dir())
                .map(Iterator::count)
                .unwrap_or(0),
            eq(0),
            "{case}"
        );
    }
    Ok(())
}

/// A message the driver never picked up is withdrawn once the turn has gone, so it cannot be
/// delivered later into a turn the caller was told it missed.
#[gtest]
#[tokio::test]
async fn a_steer_the_turn_outlives_is_withdrawn_unsent() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    let mailbox = harness.plan(0)?.mailbox_dir();

    // The turn's child goes away while the message waits, unclaimed, in the mailbox.
    let launcher = Arc::clone(&harness.launcher);
    let stopper = std::thread::spawn({
        let mailbox = mailbox.clone();
        move || {
            if until_submitted(&mailbox) {
                launcher.terminate(launcher.launch_handle(0));
            }
        }
    });
    let withdrawn = harness
        .store
        .steer(&started.run_id, "WITHDRAWN-SENTINEL")
        .await;
    let _ = stopper.join();

    assert_that!(
        withdrawn,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Withdrawn {
                why: contains_substring("ended"),
                ..
            }
        ))))
    );
    // Withdrawn means the driver can never claim it afterwards, and nobody reads it.
    assert_that!(Mailbox::new(mailbox).claim_all(), is_empty());
    assert_that!(
        harness.transcript(&started.run_id)?,
        not(contains_substring("WITHDRAWN-SENTINEL"))
    );
    Ok(())
}

/// Every turn that cannot take a steer is refused with a reason the caller can act on.
#[gtest]
#[tokio::test]
async fn a_turn_that_cannot_be_steered_says_why() -> Result<()> {
    let harness = harness([
        Script::running(RUNNING_CAPTURE),
        Script::running(String::new()),
        Script::running(String::new()),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;

    // Isolated Codex runs over `exec`, because the app-server cannot skip the account's
    // configuration.
    let isolated = harness
        .store
        .start(&Harness::request(codex(Isolation::Isolated)?))?;
    assert_that!(
        harness
            .launcher
            .launches()
            .first()
            .map(|launch| launch.args.clone()),
        some(contains(eq("exec")))
    );
    assert_that!(isolated.steerable, eq(false));
    assert_that!(
        harness.store.steer(&isolated.run_id, "x").await,
        err(displays_as(contains_substring("ignore_user_config: false")))
    );

    // Claude reads its question once.
    let claude = harness.store.start(&Harness::request(claude()?))?;
    assert_that!(
        harness.store.steer(&claude.run_id, "x").await,
        err(displays_as(contains_substring("claude --print")))
    );

    // agy runs a line written mid-turn only as a turn of its own, so the refusal says what to do
    // instead.
    let agy = harness.store.start(&Harness::request(Delegate {
        model: ModelId::parse("gemini-4-carbon-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Agy {
            sandbox: SandboxMode::ReadOnly,
        },
    }))?;
    assert_that!(agy.steerable, eq(false));
    assert_that!(
        harness.store.steer(&agy.run_id, "x").await,
        err(all![
            matches_pattern!(RunError::Steer(matches_pattern!(
                SteerError::NotSteerable {
                    reason: eq(&UnsteerableReason::AgyQueuesInput),
                    ..
                }
            ))),
            displays_as(all![
                contains_substring("only as a new turn once that one has finished"),
                contains_substring(
                    "Wait for it and ask with `follow_up`, or `cancel` it and go on with \
                     `continue_fresh`"
                )
            ])
        ])
    );

    // A finished consultation points at the follow-up instead.
    let finished = harness
        .store
        .start(&Harness::request(codex(Isolation::Isolated)?))?;
    assert_that!(
        harness.store.steer(&finished.run_id, "x").await,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::NotRunning {
                state: eq(&NotRunningReason::Ended(TurnState::Completed)),
                ..
            }
        ))))
    );

    // And an empty message says nothing to steer with.
    assert_that!(
        harness
            .store
            .steer(&isolated.run_id, indoc::indoc! {"  \n"})
            .await,
        err(matches_pattern!(RunError::Steer(eq(&SteerError::Empty))))
    );
    Ok(())
}

/// Without a driver, a Codex turn that would inherit runs over `exec`, and says it could have
/// been driven had the store been told how.
#[gtest]
#[tokio::test]
async fn a_store_without_a_driver_launches_codex_over_exec() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new([Script::running(RUNNING_CAPTURE)]));
    let store = RunStore::open(dir.path(), launcher.clone(), env(dir.path())).or_fail()?;

    let started = store.start(&StartRequest {
        delegate: codex(Isolation::Inherit)?,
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
    assert_that!(
        launcher
            .launches()
            .first()
            .map(|launch| launch.program.clone()),
        some(eq("codex"))
    );
    assert_that!(
        store.steer(&started.run_id, "x").await,
        err(displays_as(contains_substring("AGENTMUX_CODEX_LAUNCH")))
    );
    Ok(())
}

/// A cancelled driven turn is given the chance to interrupt itself before any signal is sent,
/// for as long as the driver may take to leave.
///
/// A task plays the driver on the paused clock: it sees the cancelling marker, spends its whole
/// stop budget cleaning up, and leaves; the store records the cancellation without having
/// signalled it.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_cancelled_driver_is_given_its_whole_stop_budget_before_any_signal() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    let marker = harness.plan(0)?.cancel_marker_path();

    let launcher = Arc::clone(&harness.launcher);
    let driver = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(STOP_BUDGET).await;
        // Leaving is all the store can observe of a driver that interrupted its turn.
        launcher.kill(launcher.launch_handle(0));
    });
    let cancelled = harness.store.cancel(&started.run_id).await?;
    driver.await.or_fail()?;

    assert_that!(cancelled.outcome.state(), eq(TurnState::Cancelled));
    // The store sends a termination before anything harsher, and never had to.
    assert_that!(harness.launcher.terminated(), is_empty());
    Ok(())
}

/// A cancelled driven turn whose driver never leaves is stopped by signal once its stop budget
/// has passed, and the cancellation is still recorded.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_cancelled_driver_that_never_leaves_is_signalled() -> Result<()> {
    let harness = harness([Script::running(RUNNING_CAPTURE)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;

    let cancel_started_at = tokio::time::Instant::now();
    let cancelled = harness.store.cancel(&started.run_id).await?;

    assert_that!(cancel_started_at.elapsed() > STOP_BUDGET, eq(true));
    assert_that!(harness.plan(0)?.cancel_marker_path().exists(), eq(true));
    assert_that!(
        harness.launcher.terminated(),
        elements_are![eq(&harness.launcher.launch_handle(0).pid)]
    );
    assert_that!(cancelled.outcome.state(), eq(TurnState::Cancelled));
    Ok(())
}

/// A driver whose turn has already ended may still be stopping what its server left running, so
/// `cancel` waits for it to leave, for as long as its stop budget, before any signal.
///
/// A task plays the driver on the paused clock: it spends its whole stop budget cleaning up and
/// then leaves; the store neither signals it nor turns the completed turn into a cancelled one.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_cancel_after_a_completed_turn_waits_for_driver_cleanup() -> Result<()> {
    let ended = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"th-fake"}
        {"type":"turn.completed"}
    "#};
    let harness = harness([Script::running(ended)])?;
    let started = harness
        .store
        .start(&Harness::request(codex(Isolation::Inherit)?))?;
    assert_that!(started.outcome.is_terminal(), eq(true));

    let launcher = Arc::clone(&harness.launcher);
    let driver = tokio::spawn(async move {
        tokio::time::sleep(STOP_BUDGET).await;
        launcher.kill(launcher.launch_handle(0));
    });
    let cancel_started_at = tokio::time::Instant::now();
    let cancelled = harness.store.cancel(&started.run_id).await?;
    driver.await.or_fail()?;

    assert_that!(cancel_started_at.elapsed() >= STOP_BUDGET, eq(true));
    assert_that!(harness.launcher.terminated(), is_empty());
    assert_that!(cancelled.outcome.state(), eq(TurnState::Completed));
    Ok(())
}

/// Where a test pretends the supervising agentmux executable lives.
const SUPERVISOR_PATH: &str = "/opt/agentmux/bin/agentmux";

/// What a Claude turn reading stream-json input writes first: the session it announces, which
/// opens its input.
const CLAUDE_INIT: &str = indoc::indoc! {r#"
    {"type":"system","subtype":"init","session_id":"85ff2d6a-ec24-47cf-a4f8-486a5bb06814"}
"#};

/// A Claude turn reads its input as stream-json only from a supervisor, which can hold it open for
/// a steer; a store without one runs `claude --print` on the question as asked.
#[gtest]
fn a_claude_turn_reads_stream_json_only_from_its_supervisor() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    // A `claude.exe` on the delegate's `PATH`, which on Windows is what lets Claude start as
    // itself rather than through a `.cmd` shim.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).or_fail()?;
    std::fs::write(bin.join("claude.exe"), "").or_fail()?;
    let mut env = env(dir.path());
    env.insert("PATH".to_owned(), bin.display().to_string());

    let direct = launched_claude(&RunStore::open(
        dir.path(),
        Arc::new(ScriptedLauncher::new([Script::running("")])),
        env.clone(),
    )?)?;
    assert_that!(direct["mode"], eq(&serde_json::json!("exec")));
    assert_that!(
        direct["args"].as_array().or_fail()?,
        not(contains(eq(&serde_json::json!("--input-format"))))
    );

    let supervised = launched_claude(
        &RunStore::open(
            dir.path(),
            Arc::new(ScriptedLauncher::new([Script::running("")])),
            env,
        )?
        .with_supervisor(SUPERVISOR_PATH),
    )?;
    assert_that!(
        supervised["mode"],
        eq(&serde_json::json!("claude_stream_input"))
    );
    assert_that!(
        supervised["args"].as_array().or_fail()?,
        contains(eq(&serde_json::json!("--input-format")))
    );
    Ok(())
}

/// On Windows a supervised Claude found only as npm's `.cmd` shim runs as the executable that shim
/// runs, reading stream-json input.
/// Behind any other shim, or with that executable missing, it runs in exec mode through the shim:
/// the shim's process is the command interpreter, through which a cancellation could not stop
/// Claude.
#[cfg(windows)]
#[gtest]
fn a_supervised_claude_runs_as_itself_only_behind_npms_own_shim() -> Result<()> {
    let npm_shim = fixtures::NPM_CLAUDE_SHIM;
    // Runs the same Claude, but under a login of its own.
    let edited_shim = npm_shim.replace("SETLOCAL", r"SETLOCAL & SET CLAUDE_CONFIG_DIR=C:\work");
    let cases = [
        (Some(npm_shim), true, "claude_stream_input"),
        (Some(npm_shim), false, "exec"),
        (Some(edited_shim.as_str()), true, "exec"),
        (None, true, "exec"),
    ];
    for (shim, installed, mode) in cases {
        let dir = tempfile::tempdir().or_fail()?;
        let prefix = dir.path().join("npm");
        let package = prefix.join(r"node_modules\@anthropic-ai\claude-code\bin");
        std::fs::create_dir_all(&package).or_fail()?;
        if installed {
            std::fs::write(package.join("claude.exe"), "").or_fail()?;
        }
        if let Some(shim) = shim {
            std::fs::write(prefix.join("claude.cmd"), shim).or_fail()?;
        }
        let mut env = env(dir.path());
        env.insert("PATH".to_owned(), prefix.display().to_string());
        let launcher = Arc::new(ScriptedLauncher::new([Script::running("")]));
        let store = RunStore::open(dir.path(), launcher, env)?.with_supervisor(SUPERVISOR_PATH);

        let launched = launched_claude(&store)?;

        let case = format!("shim {shim:?}, installed: {installed}");
        assert_that!(launched["mode"], eq(&serde_json::json!(mode)), "{case}");
        let program = if mode == "exec" {
            "claude".to_owned()
        } else {
            package.join("claude.exe").display().to_string()
        };
        assert_that!(
            launched["program"],
            eq(&serde_json::json!(program)),
            "{case}"
        );
    }
    Ok(())
}

/// What `store` recorded of the Claude it launched for a new consultation's first turn.
fn launched_claude(store: &RunStore) -> Result<serde_json::Value> {
    let started = store.start(&StartRequest {
        delegate: claude()?,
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
    let record = store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/invocation.json");
    serde_json::from_str(&std::fs::read_to_string(record).or_fail()?).or_fail()
}

/// A Claude turn of a store that supervises its turns, whose supervisor and Claude the test plays.
///
/// The scripted launcher starts the supervisor, as its launch 0, and runs nothing; the test
/// records Claude itself, under the handle of launch 1, and writes what Claude writes.
struct ClaudeTurn {
    harness: Harness,
    run_id: RunId,
    dir: PathBuf,
}

impl ClaudeTurn {
    /// Start a Claude consultation whose supervisor, which fares as `supervisor` says, has
    /// started a Claude that has written `events`.
    fn start(supervisor: Script, events: &str) -> Result<Self> {
        let dir = tempfile::tempdir().or_fail()?;
        // A `claude.exe` on the delegate's `PATH`, which on Windows is what lets Claude read its
        // input from its supervisor rather than run through a `.cmd` shim.
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).or_fail()?;
        std::fs::write(bin.join("claude.exe"), "").or_fail()?;
        let mut env = env(dir.path());
        env.insert("PATH".to_owned(), bin.display().to_string());
        let launcher = Arc::new(ScriptedLauncher::new([supervisor, Script::running("")]));
        let store = RunStore::open(dir.path(), launcher.clone(), env)
            .or_fail()?
            .with_supervisor(SUPERVISOR_PATH);
        let harness = Harness {
            store: Arc::new(store),
            launcher,
            dir,
        };
        let run_id = harness
            .store
            .start(&Harness::request(self::claude()?))?
            .run_id;
        let turn_dir = harness
            .dir
            .path()
            .join("runs")
            .join(run_id.to_string())
            .join("turns/0001");
        let claude = harness.launcher.launch_handle(1);
        std::fs::write(
            turn_dir.join("launch.json"),
            serde_json::json!({
                "launched": {"pid": claude.pid},
                "started_at": "2026-11-27T12:00:00Z",
            })
            .to_string(),
        )
        .or_fail()?;
        std::fs::write(turn_dir.join("events.jsonl"), events).or_fail()?;
        Ok(Self {
            harness,
            run_id,
            dir: turn_dir,
        })
    }

    fn supervisor(&self) -> Launched {
        self.harness.launcher.launch_handle(0)
    }

    fn claude(&self) -> Launched {
        self.harness.launcher.launch_handle(1)
    }

    fn mailbox(&self) -> Mailbox {
        Mailbox::new(self.dir.join("steer"))
    }

    /// Play the supervisor for the submitted answer: claim it, and mark it as the reply Claude is
    /// sent for its question, which is all the supervisor says of an answer it writes.
    fn send_answer(&self) -> Result<ClaimedSteer> {
        let claim = self.mailbox().claim_next().or_fail()?;
        self.mailbox().mark_sent(&claim).or_fail()?;
        Ok(claim)
    }

    /// Answer the question [`CLAUDE_ASKS`] asks with `answer`, or decline it.
    async fn answer(&self, answer: Option<&str>) -> std::result::Result<RunStatus, RunError> {
        let reply = QuestionReply {
            reply_to: "1:ask".to_owned(),
            answers: answer.map(|text| vec![QuestionAnswer::Text(text.to_owned())]),
        };
        self.harness
            .store
            .answer_question(&self.run_id, reply)
            .await
    }

    async fn steer(&self, message: &str) -> std::result::Result<RunStatus, RunError> {
        self.harness.store.steer(&self.run_id, message).await
    }

    /// Play the supervisor and Claude for the first steer, on a thread of their own: claim it,
    /// run `meanwhile` on the turn's directory, and append Claude's echo of it.
    fn take_first_steer(
        &self,
        meanwhile: impl FnOnce(&Path) -> Result<()> + Send + 'static,
    ) -> std::thread::JoinHandle<Result<()>> {
        let dir = self.dir.clone();
        std::thread::spawn(move || {
            verify_that!(until_submitted(&dir.join("steer")), eq(true))?;
            let claim = Mailbox::new(dir.join("steer")).claim_next().or_fail()?;
            meanwhile(&dir)?;
            echo(&dir, &claim)
        })
    }
}

/// Append Claude's echo of the steer `claim` to the capture in the turn directory `dir`.
fn echo(dir: &Path, claim: &ClaimedSteer) -> Result<()> {
    append(
        dir,
        &format!(
            "{}\n",
            serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": claim.request.message()}],
                },
                "parent_tool_use_id": null,
                "uuid": claim.uuid().or_fail()?.hyphenated().to_string(),
                "isReplay": true,
            })
        ),
    )
}

/// Append `events` to the capture in the turn directory `dir`, as Claude writes them.
fn append(dir: &Path, events: &str) -> Result<()> {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("events.jsonl"))
        .or_fail()?
        .write_all(events.as_bytes())
        .or_fail()
}

/// A Claude turn takes a steer from its `init` until its `result`, while both its supervisor,
/// which holds its input, and Claude are alive, and `status` and `steer` agree on it.
/// Each refusal says why: still starting, finishing once it has reported its result or has gone,
/// and out of reach once its supervisor has gone.
#[gtest]
#[tokio::test]
async fn a_claude_turn_takes_a_steer_only_while_its_input_is_held_open() -> Result<()> {
    // Before Claude has announced its session, the turn is still starting.
    let turn = ClaudeTurn::start(Script::running(""), "")?;
    assert_that!(
        turn.harness.store.status(&turn.run_id)?.steerable,
        eq(false)
    );
    assert_that!(
        turn.steer("x").await,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Starting { .. }
        ))))
    );

    // From its `init` it takes one, until its `result`.
    append(&turn.dir, CLAUDE_INIT)?;
    assert_that!(turn.harness.store.status(&turn.run_id)?.steerable, eq(true));
    append(
        &turn.dir,
        "{\"type\":\"result\",\"is_error\":false,\"result\":\"done\"}\n",
    )?;
    assert_that!(
        turn.harness.store.status(&turn.run_id)?.steerable,
        eq(false)
    );
    assert_that!(
        turn.steer("x").await,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::NotRunning {
                state: eq(&NotRunningReason::Finishing),
                ..
            }
        ))))
    );

    // A Claude that has gone takes nothing more, though its supervisor has yet to settle it.
    let turn = ClaudeTurn::start(Script::running(""), CLAUDE_INIT)?;
    turn.harness.launcher.mark_process_gone(turn.claude());
    assert_that!(
        turn.harness.store.status(&turn.run_id)?.steerable,
        eq(false)
    );
    assert_that!(
        turn.steer("x").await,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::NotRunning {
                state: eq(&NotRunningReason::Finishing),
                ..
            }
        ))))
    );

    // Nor does a turn whose supervisor has gone, or cannot be told apart from another process,
    // since nothing may then hold Claude's input.
    let gone = ClaudeTurn::start(Script::running(""), CLAUDE_INIT)?;
    gone.harness.launcher.mark_process_gone(gone.supervisor());
    let unidentifiable = ClaudeTurn::start(Script::unidentifiable(""), CLAUDE_INIT)?;
    for turn in [gone, unidentifiable] {
        assert_that!(
            turn.harness.store.status(&turn.run_id)?.steerable,
            eq(false)
        );
        assert_that!(
            turn.steer("x").await,
            err(matches_pattern!(RunError::Steer(matches_pattern!(
                SteerError::NotSteerable {
                    reason: eq(&UnsteerableReason::ClaudeInputLost),
                    ..
                }
            ))))
        );
    }
    Ok(())
}

/// A steer is accepted once Claude's echo of it is in the capture, which is the transcript's
/// proof that it arrived: the supervisor that wrote it need not still be there to say so, since
/// the caller reads the echo itself.
#[gtest]
#[tokio::test]
async fn a_steer_claude_echoes_is_accepted_whether_or_not_its_supervisor_is_still_there()
-> Result<()> {
    for supervisor_dies in [false, true] {
        let turn = ClaudeTurn::start(Script::running(""), CLAUDE_INIT)?;
        let supervisor = turn.supervisor();
        let launcher = Arc::clone(&turn.harness.launcher);
        // Claude echoes the steer well after its supervisor has gone, by when the caller has
        // seen it go.
        let claude = turn.take_first_steer(move |_| {
            if supervisor_dies {
                launcher.mark_process_gone(supervisor);
                // This runs on the scripted Claude's own thread, not on the test's runtime.
                // ast-grep-ignore: no-thread-sleep-in-async
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(())
        });

        let steered = turn.steer("Narrow it to auth.").await;
        claude.join().ok().or_fail()??;
        assert_that!(
            steered,
            ok(anything()),
            "supervisor dies: {supervisor_dies}"
        );
        assert_that!(
            turn.harness.transcript(&turn.run_id)?,
            contains_substring(indoc::indoc! {"
                ### user (steer)

                Narrow it to auth."})
        );
    }
    Ok(())
}

/// A steer Claude echoes only past the capture a cancellation froze is not accepted, and is in no
/// reader's view of the turn: what `steer` says and what the transcript shows stay one fact.
#[gtest]
#[tokio::test]
async fn a_steer_claude_echoes_past_a_frozen_capture_is_not_accepted() -> Result<()> {
    let turn = ClaudeTurn::start(Script::running(""), CLAUDE_INIT)?;
    // The steer is polled first, so it is submitted before Claude's side runs, and the echo is in
    // the capture before the steer looks at it again: nothing in Claude's side waits.
    // It cancels through the store, which records a cancellation under the run's lock.
    let (steered, claude) = tokio::join!(turn.steer("Narrow it to auth."), async {
        let claim = Mailbox::new(turn.dir.join("steer"))
            .claim_next()
            .or_fail()?;
        turn.harness.store.cancel(&turn.run_id).await?;
        echo(&turn.dir, &claim)
    });
    claude?;
    assert_that!(
        steered,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Unconfirmed {
                why: contains_substring("ended before Claude took it"),
                ..
            }
        ))))
    );
    assert_that!(
        turn.harness.transcript(&turn.run_id)?,
        not(contains_substring("Narrow it to auth."))
    );
    Ok(())
}

/// Claude asking one question, and then what it writes once its question tool has ended.
const CLAUDE_ASKS: &str = indoc::indoc! {r#"
    {"type":"system","subtype":"init","session_id":"85ff2d6a-ec24-47cf-a4f8-486a5bb06814"}
    {"type":"control_request","request_id":"ask","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"tool-ask","input":{"questions":[{"question":"Which direction?","options":[{"label":"Left"},{"label":"Right"}]}]}}}
"#};
const CLAUDE_TAKES_LEFT: &str = indoc::indoc! {r#"
    {"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-ask","content":"Left"}]},"tool_use_result":{"answers":{"Which direction?":"Left"}}}
"#};
const CLAUDE_FAILS_THE_QUESTION: &str = indoc::indoc! {r#"
    {"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-ask","content":"no","is_error":true}]}}
"#};

const CLAUDE_TAKES_THE_DECLINE: &str = indoc::indoc! {r#"
    {"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-ask","content":"The caller declined to answer.","is_error":true}]}}
"#};

/// What the transcript shows of an answer once Claude has taken it.
const LEFT_IN_THE_TRANSCRIPT: &str = r#"Answer to delegate question: {"Which direction?":"Left"}"#;

/// What `answer_question` says of an answer and what the transcript shows are one fact, both read
/// from the capture as far as the turn goes.
/// The supervisor only marks the answer as the one it sends, so its caller is told as soon as the
/// capture shows what Claude made of it, whether or not the supervisor knows the write is through.
/// Either way the caller has replied, so the question no longer counts as waiting for them.
///
/// The test's half runs between two looks of the waiting caller, so whatever it writes is there
/// for the next one.
#[gtest]
#[tokio::test]
async fn an_answer_is_reported_as_the_capture_shows_it() -> Result<()> {
    // Taken, and declined, which fails Claude's question tool as asked
    for (answer, written, shown) in [
        (Some("Left"), CLAUDE_TAKES_LEFT, LEFT_IN_THE_TRANSCRIPT),
        (
            None,
            CLAUDE_TAKES_THE_DECLINE,
            "Answer to delegate question: declined",
        ),
    ] {
        let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
        let (answered, claude) = tokio::join!(turn.answer(answer), async {
            turn.send_answer()?;
            append(&turn.dir, written)
        });
        claude?;
        let status = answered.or_fail()?;
        assert_that!(status.unreplied_delegate_questions, eq(0));
        assert_that!(
            turn.harness.transcript(&turn.run_id)?,
            contains_substring(shown)
        );
    }

    // An answer the tool fails on
    let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
    let (answered, claude) = tokio::join!(turn.answer(Some("Left")), async {
        turn.send_answer()?;
        append(&turn.dir, CLAUDE_FAILS_THE_QUESTION)
    });
    claude?;
    assert_that!(
        answered,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Rejected {
                detail: contains_substring("could not use that answer"),
                ..
            }
        ))))
    );

    // An answer that could not be written, which the supervisor says after marking it
    let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
    let (answered, supervisor) = tokio::join!(turn.answer(Some("Left")), async {
        let claim = turn.send_answer()?;
        let failed = SteerReply::Rejected {
            reason: "writing to Claude's input failed: broken pipe".to_owned(),
        };
        turn.mailbox().write_reply(&claim, &failed).or_fail()
    });
    supervisor?;
    assert_that!(
        answered,
        err(matches_pattern!(RunError::Steer(matches_pattern!(
            SteerError::Rejected {
                detail: contains_substring("broken pipe"),
                ..
            }
        ))))
    );
    Ok(())
}

/// An answer Claude takes only past the capture a cancellation froze is not accepted, and is in no
/// reader's view of the turn.
/// Nor is it when the supervisor of the previous release, which read the capture as it grew, says
/// that Claude took it.
#[gtest]
#[tokio::test]
async fn an_answer_claude_takes_past_a_frozen_capture_is_not_accepted() -> Result<()> {
    for earlier_supervisor in [false, true] {
        let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
        let (answered, claude) = tokio::join!(turn.answer(Some("Left")), async {
            let claim = if earlier_supervisor {
                turn.mailbox().claim_next().or_fail()?
            } else {
                turn.send_answer()?
            };
            turn.harness.store.cancel(&turn.run_id).await?;
            append(&turn.dir, CLAUDE_TAKES_LEFT)?;
            if earlier_supervisor {
                turn.mailbox()
                    .write_reply(&claim, &SteerReply::Accepted)
                    .or_fail()?;
            }
            Result::<()>::Ok(())
        });
        claude?;
        assert_that!(
            answered,
            err(matches_pattern!(RunError::Steer(matches_pattern!(
                SteerError::Unconfirmed {
                    why: contains_substring("ended before Claude took it"),
                    ..
                }
            )))),
            "an earlier supervisor: {earlier_supervisor}"
        );
        assert_that!(
            turn.harness.transcript(&turn.run_id)?,
            not(contains_substring(LEFT_IN_THE_TRANSCRIPT))
        );
    }
    Ok(())
}

/// An answer Claude takes just before it leaves is accepted, though the turn has ended and its
/// supervisor, gone right after writing the answer, never said another word of it: the transcript
/// shows the answer, and the mark says whose it was.
#[gtest]
#[tokio::test(start_paused = true)]
async fn an_answer_claude_takes_as_the_turn_ends_is_accepted() -> Result<()> {
    let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
    let (answered, claude) = tokio::join!(turn.answer(Some("Left")), async {
        turn.send_answer()?;
        turn.harness.launcher.mark_process_gone(turn.supervisor());
        // The caller looks at the turn while its supervisor has gone and Claude has yet to answer:
        // on the paused clock its shorter wait always ends first.
        tokio::time::sleep(Duration::from_millis(250)).await;
        append(&turn.dir, CLAUDE_TAKES_LEFT)?;
        turn.harness.launcher.mark_process_gone(turn.claude());
        Result::<()>::Ok(())
    });
    claude?;
    // The turn has ended, which did not hide the answer from its caller.
    assert_that!(answered?.outcome.is_terminal(), eq(true));
    assert_that!(
        turn.harness.transcript(&turn.run_id)?,
        contains_substring(LEFT_IN_THE_TRANSCRIPT)
    );
    Ok(())
}

/// Two of Claude's questions can wait at once, and an answer to one is no reply to the other, even
/// once nobody has answered that in time: a wait returns that one alone, however it is told what
/// the caller has seen.
#[gtest]
#[tokio::test]
async fn an_answer_to_one_question_is_no_reply_to_another() -> Result<()> {
    let another = indoc::indoc! {r#"
        {"type":"control_request","request_id":"ask-too","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"tool-ask-too","input":{"questions":[{"question":"How far?","options":[{"label":"Near"},{"label":"Far"}]}]}}}
    "#};
    let turn = ClaudeTurn::start(Script::running(""), &format!("{CLAUDE_ASKS}{another}"))?;
    let store = &turn.harness.store;
    let pinned = store.pin_turn(&turn.run_id, None)?;
    let returned_on = async |wake_on: WakeOn| -> Result<Asked> {
        let turn = pinned.clone();
        let target = WaitTarget { turn, wake_on };
        let waited = store.wait_for(&[target], WaitFor::All, None).await?;
        let WaitEnd::Asked(asked) = waited.ended_by else {
            return Err("the wait should have returned on a question").or_fail();
        };
        Ok(asked)
    };

    // Both wait for a reply of their own.
    let asked = returned_on(WakeOn::UnrepliedQuestions).await?;
    assert_that!(
        asked.reply_targets(),
        elements_are![eq(&"1:ask"), eq(&"1:ask-too")]
    );

    let (answered, claude) = tokio::join!(turn.answer(Some("Left")), async {
        turn.send_answer()?;
        append(&turn.dir, CLAUDE_TAKES_LEFT)
    });
    claude?;
    assert_that!(answered.or_fail()?.unreplied_delegate_questions, eq(1));
    for wake_on in [WakeOn::UnrepliedQuestions, WakeOn::QuestionsAfter(0)] {
        let asked = returned_on(wake_on).await?;
        assert_that!(asked.delegate_questions, len(eq(1)));
        assert_that!(asked.reply_targets(), elements_are![eq(&"1:ask-too")]);
    }

    // Nobody answers the other in time, so it can no longer be answered, and still had no reply.
    append(
        &turn.dir,
        &CLAUDE_FAILS_THE_QUESTION.replace("tool-ask", "tool-ask-too"),
    )?;
    let asked = returned_on(WakeOn::UnrepliedQuestions).await?;
    let numbers = asked.delegate_questions.iter();
    assert_that!(
        numbers
            .map(|asked| asked.question.number)
            .collect::<Vec<_>>(),
        elements_are![eq(&2)]
    );
    assert_that!(asked.reply_targets(), is_empty());
    Ok(())
}

/// A caller whose answer never went to Claude is told nothing of what ended the question: another
/// caller's answer, or the supervisor's own decline of a question nobody answered in time, which
/// fails Claude's question tool as this caller's decline would have.
/// The caller looks at the capture between the supervisor claiming its answer and refusing it, and
/// is told of the refusal, or that nothing is known when the turn ends without one.
#[gtest]
#[tokio::test]
async fn an_answer_that_never_went_to_claude_is_told_nothing_of_what_ended_its_question()
-> Result<()> {
    for (answer, written) in [
        (Some("Right"), CLAUDE_TAKES_LEFT),
        (None, CLAUDE_FAILS_THE_QUESTION),
    ] {
        // Refused, once the caller has seen the question end
        let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
        let (answered, supervisor) = tokio::join!(turn.answer(answer), async {
            append(&turn.dir, written)?;
            let claim = turn.mailbox().claim_next().or_fail()?;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let refused = SteerReply::Rejected {
                reason: "that question is no longer waiting".to_owned(),
            };
            turn.mailbox().write_reply(&claim, &refused).or_fail()
        });
        supervisor?;
        assert_that!(
            answered,
            err(matches_pattern!(RunError::Steer(matches_pattern!(
                SteerError::Rejected {
                    detail: contains_substring("no longer waiting"),
                    ..
                }
            ))))
        );

        // Never answered, because the supervisor went and the turn ended
        let turn = ClaudeTurn::start(Script::running(""), CLAUDE_ASKS)?;
        let (answered, supervisor) = tokio::join!(turn.answer(answer), async {
            append(&turn.dir, written)?;
            turn.mailbox().claim_next().or_fail()?;
            turn.harness.launcher.mark_process_gone(turn.supervisor());
            turn.harness.launcher.mark_process_gone(turn.claude());
            Result::<()>::Ok(())
        });
        supervisor?;
        assert_that!(
            answered,
            err(matches_pattern!(RunError::Steer(matches_pattern!(
                SteerError::Unconfirmed { .. }
            ))))
        );
    }
    Ok(())
}

/// A cancel that comes once Claude has exited, before its supervisor has recorded the exit, leaves
/// the turn to that exit: Claude had reported its result and finished, and a cancellation recorded
/// over it would read as a turn cut short.
/// An automatic resume the exit may still call for is stopped all the same.
#[gtest]
#[tokio::test]
async fn a_cancel_after_claude_has_exited_leaves_the_turn_to_its_exit() -> Result<()> {
    let turn = ClaudeTurn::start(Script::running(""), CLAUDE_INIT)?;
    append(
        &turn.dir,
        "{\"type\":\"result\",\"is_error\":false,\"result\":\"done\"}\n",
    )?;
    turn.harness.launcher.mark_process_gone(turn.claude());

    // The supervisor is still there to record the exit, so the turn still runs.
    let cancelled = turn.harness.store.cancel(&turn.run_id).await?;
    assert_that!(cancelled.outcome, eq(&Outcome::Running));
    assert_that!(turn.dir.join("cancelling").exists(), eq(false));
    assert_that!(turn.dir.join("auto-resume-cancelled").exists(), eq(true));

    // Once it has gone too, the next reader settles the turn from Claude's exit.
    turn.harness.launcher.mark_process_gone(turn.supervisor());
    assert_that!(
        turn.harness.store.status(&turn.run_id)?.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    Ok(())
}
