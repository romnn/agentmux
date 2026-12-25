//! Resuming a consultation after the model was overloaded, or once the usage window that refused
//! it has reopened, through the scripted launcher.
//!
//! The supervisor that waits and sends "continue" is a real process, exercised in
//! `agentmux-cli`'s tests.
//! Here the scripted launcher stands in for it: a store opened with a supervisor launches a
//! scripted one, and each test plays its admission by starting the delegate's script and
//! recording it, so what is decided as the turn settles, and what every reader says about it
//! afterwards, is checked without a process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountChoice, Billing, Delegate, Effort, Invocation, ModelId, PermissionOptions, Permissions,
    Vendor,
};
use agentmux::launch::{LaunchInput, LaunchSpec, Launcher as _};
use agentmux::run::{AutoResume, Retention, RunId, RunStatus, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher};
use agentmux::transcript::{FailureKind, Outcome, ResumeAttempt, ResumeReason, Turn, render_turn};
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;

/// A Codex turn that said something in a session it announced, then failed because the model
/// was at capacity, in the vendor's own words.
const OVERLOADED: &str = indoc::indoc! {r#"
    {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
    {"type":"turn.started"}
    {"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Halfway through."}}
    {"type":"turn.failed","error":{"message":"Selected model is at capacity. Please try a different model."}}
"#};

/// A Codex turn that said something in a session it announced, then was refused because its usage
/// window was used up, in the vendor's own words, with the server's report that the window reopens
/// at `resets_at` when there is one.
fn rate_limited(resets_at: Option<chrono::DateTime<chrono::Utc>>) -> String {
    let window = resets_at.map_or_else(String::new, |resets_at| {
        indoc::formatdoc! {r#"
            {{"type":"agentmux.rate_limits","limit_id":"codex","primary":{{"used_percent":100.0,"window_minutes":300,"resets_at":{}}},"secondary":null}}
        "#, resets_at.timestamp()}
    });
    indoc::formatdoc! {r#"
        {{"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}}
        {{"type":"turn.started"}}
        {{"type":"item.completed","item":{{"id":"item_0","type":"agent_message","text":"Halfway through."}}}}
        {window}{{"type":"turn.failed","error":{{"message":"You’ve hit your usage limit. Try again later."}}}}
    "#}
}

/// A Codex turn whose process was killed after it had said something.
fn killed() -> Script {
    let said: String = OVERLOADED.split_inclusive('\n').take(3).collect();
    Script::exited(said, "", 137)
}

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

fn request() -> Result<StartRequest> {
    Ok(StartRequest {
        delegate: Delegate {
            model: ModelId::parse("gpt-6-astra").or_fail()?,
            effort: Some(Effort::parse("high").or_fail()?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        },
        question: "review this".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: PathBuf::from("/work/project"),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })
}

struct Harness {
    store: RunStore,
    launcher: Arc<ScriptedLauncher>,
    dir: tempfile::TempDir,
}

/// A store whose every turn is launched under a supervisor that the launcher plays as a process
/// that stays, followed by the delegate scripts in `delegates`, one per turn.
fn supervised(delegates: impl IntoIterator<Item = Script>) -> Result<Harness> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut scripts = vec![Script::running("")];
    scripts.extend(delegates);
    let launcher = Arc::new(ScriptedLauncher::new(scripts).saving_sessions_in(dir.path()));
    let store = RunStore::open(dir.path(), launcher.clone(), env(dir.path()))
        .or_fail()?
        .with_supervisor("/opt/agentmux/bin/agentmux");
    Ok(Harness {
        store,
        launcher,
        dir,
    })
}

impl Harness {
    fn turn_dir(&self, run_id: &RunId, number: u32) -> PathBuf {
        self.store
            .root()
            .join("runs")
            .join(run_id.as_str())
            .join(format!("turns/{number:04}"))
    }

    /// Start the delegate of turn `number` as its supervisor would, from the launcher's script
    /// at `launch`, and record it.
    fn admit(&self, run_id: &RunId, number: u32, launch: usize) -> Result<()> {
        let dir = self.turn_dir(run_id, number);
        // In the delegate's environment, so the scripted CLI saves its session where it would.
        let invocation = Invocation::for_launcher_test(
            "codex",
            Vec::new(),
            env(self.dir.path()),
            Billing::Subscription,
        );
        let launched = self
            .launcher
            .launch(&LaunchSpec {
                invocation: &invocation,
                cwd: &PathBuf::from("/work/project"),
                input: LaunchInput::Question(&dir.join("question.md")),
                events: &dir.join("events.jsonl"),
                stderr: &dir.join("stderr.log"),
            })
            .or_fail()?;
        assert_that!(launched, eq(self.launcher.launch_handle(launch)));
        let record = serde_json::json!({
            "launched": launched,
            "started_at": chrono::Utc::now(),
        });
        std::fs::write(dir.join("launch.json"), record.to_string()).or_fail()
    }

    /// Start a consultation whose first turn is recorded as the last of `resumes` automatic resumes
    /// in a row, and whose delegate is killed, as its supervisor records it, once it has written
    /// what its script says.
    fn killed_consultation(&self, resumes: u32) -> Result<(RunId, RunStatus)> {
        let run_id = self.store.start(&request()?).or_fail()?.run_id;
        self.record_resumes(&run_id, resumes)?;
        self.admit(&run_id, 1, 1)?;
        let dir = self.turn_dir(&run_id, 1);
        let written = std::fs::metadata(dir.join("events.jsonl")).or_fail()?.len();
        let record = serde_json::json!({
            "kind": "exited",
            "status": { "signal": 9 },
            "events_len": written,
            "stderr_tail": "",
        });
        std::fs::write(dir.join("exit.json"), record.to_string()).or_fail()?;
        let status = self.store.status(&run_id).or_fail()?;
        Ok((run_id, status))
    }

    /// Record the first turn as the last of `resumes` automatic resumes in a row, as its supervisor
    /// would have launched it.
    fn record_resumes(&self, run_id: &RunId, resumes: u32) -> Result<()> {
        let path = self.turn_dir(run_id, 1).join("invocation.json");
        let mut invocation: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).or_fail()?).or_fail()?;
        if resumes > 0 {
            invocation.as_object_mut().or_fail()?.insert(
                "auto_resume".to_owned(),
                serde_json::json!({ "attempt": resumes, "attempts": 12 }),
            );
        }
        std::fs::write(&path, invocation.to_string()).or_fail()
    }

    /// Start a consultation whose first turn fails as its script says, overloaded unless it says
    /// otherwise, and read its status once the turn has settled.
    fn failed_consultation(&self) -> Result<(RunId, RunStatus)> {
        self.failed_consultation_of(&request()?)
    }

    /// As [`Harness::failed_consultation`], for a consultation started by `request`.
    fn failed_consultation_of(&self, request: &StartRequest) -> Result<(RunId, RunStatus)> {
        let run_id = self.store.start(request).or_fail()?.run_id;
        self.admit(&run_id, 1, 1)?;
        let status = self.store.status(&run_id).or_fail()?;
        Ok((run_id, status))
    }
}

/// The turn that failed overloaded settles with a resume scheduled for its supervisor: the next
/// turn, the first of twelve attempts, due thirty seconds after the settlement.
/// The consultation stays failed and continuable, and the decision is on disk beside the
/// settlement.
#[gtest]
fn an_overloaded_turn_is_scheduled_for_an_automatic_resume() -> Result<()> {
    let harness = supervised([Script::completed(OVERLOADED)])?;
    let before = chrono::Utc::now();
    let (run_id, status) = harness.failed_consultation()?;

    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Overloaded),
            detail: contains_substring("at capacity"),
        })
    );
    assert_that!(status.settled, eq(true));
    assert_that!(status.resumable, eq(true));
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Scheduled {
            turn: eq(&2),
            attempt: eq(&1),
            attempts: eq(&12),
            due_at: ge(&(before + chrono::TimeDelta::seconds(30))),
            reason: eq(&ResumeReason::Overloaded),
        }))
    );
    assert_that!(
        harness
            .turn_dir(&run_id, 1)
            .join("auto-resume.json")
            .exists(),
        eq(true)
    );
    Ok(())
}

/// pi gives up on an overloaded provider within seconds of its own retries, so a pi turn that said
/// something, then found its provider still overloaded after them, is resumed as a Codex one is.
#[gtest]
fn an_overloaded_pi_turn_is_scheduled_for_an_automatic_resume() -> Result<()> {
    let overloaded = indoc::indoc! {r#"
        {"type":"agent_start"}
        {"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Reading the diff."}],"stopReason":"toolUse"}}
        {"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"}}
        {"type":"session","id":"0198f0a0-0000-7000-8000-000000000001"}
        {"type":"agent_settled","aborted":false}
    "#};
    let mut harness = supervised([Script::completed(overloaded)])?;
    harness.store = harness.store.with_driver("/opt/agentmux/bin/agentmux");
    let pi = StartRequest {
        delegate: Delegate::from_parts(
            Vendor::Pi,
            "anthropic/claude-opus-5",
            None,
            None,
            PermissionOptions::default(),
        )
        .or_fail()?,
        ..request()?
    };

    let (_, status) = harness.failed_consultation_of(&pi)?;

    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Overloaded),
            detail: anything(),
        })
    );
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Scheduled {
            turn: eq(&2),
            reason: eq(&ResumeReason::Overloaded),
            ..
        }))
    );
    Ok(())
}

/// An agy turn that said something, then was refused because its Gemini window ran out, in agy's
/// own words, which say how long until the window reopens.
const AGY_QUOTA_REACHED: &str = indoc::indoc! {r#"
    {"event":"init","conversation_id":"e4c7ded7-2bf0-480b-9326-24191d51e4bb","init":{"model":"gemini-3.8-flash-low"}}
    {"event":"step_update","step_update":{"conversation_id":"e4c7ded7-2bf0-480b-9326-24191d51e4bb","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"Halfway through."}}
    {"event":"result","result":{"conversation_id":"e4c7ded7-2bf0-480b-9326-24191d51e4bb","status":"ERROR","response":"","error":"Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h0m0s."}}
"#};

/// A turn refused because its usage window ran out, by a vendor that says when the window
/// reopens, is scheduled to resume a minute after it does, counted on the same twelve attempts as
/// an overload, and says why.
#[gtest]
fn a_rate_limited_turn_is_resumed_once_its_window_reopens() -> Result<()> {
    let harness = supervised([Script::completed(AGY_QUOTA_REACHED)])?;
    let mut request = request()?;
    request.delegate = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Agy {
            sandbox: SandboxMode::ReadOnly,
        },
    };
    let before = chrono::Utc::now();
    let (_, status) = harness.failed_consultation_of(&request)?;
    let after = chrono::Utc::now();

    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::RateLimited),
            detail: anything(),
        })
    );
    // Two hours from when agy said so, and a minute more.
    let wait = chrono::TimeDelta::hours(2) + chrono::TimeDelta::minutes(1);
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Scheduled {
            turn: eq(&2),
            attempt: eq(&1),
            attempts: eq(&12),
            due_at: all![
                ge(&(before + wait - chrono::TimeDelta::seconds(1))),
                le(&(after + wait))
            ],
            reason: eq(&ResumeReason::WindowReopened),
        }))
    );
    Ok(())
}

/// A rate-limited Codex turn is left to the caller, even when the server reported a window that
/// reopens later: Codex's reports roll in apart from its refusals, so none can time a resume.
#[gtest]
fn a_rate_limited_codex_turn_is_not_resumed() -> Result<()> {
    let later = chrono::Utc::now() + chrono::TimeDelta::hours(3);
    for events in [rate_limited(Some(later)), rate_limited(None)] {
        let harness = supervised([Script::completed(events.as_str())])?;
        let (_, status) = harness.failed_consultation()?;

        assert_that!(
            status.outcome,
            matches_pattern!(Outcome::Failed {
                kind: eq(&FailureKind::RateLimited),
                detail: anything(),
            }),
            "{events}"
        );
        assert_that!(status.auto_resume, none(), "{events}");
    }
    Ok(())
}

/// The turn agentmux sent once a window reopened says so under its question, while the note on
/// one sent after an overload keeps its words.
#[gtest]
fn the_resumed_turn_says_why_agentmux_sent_it() {
    let note = |reason| {
        let mut turn = Turn::new(1, "continue");
        turn.auto_resume = Some(ResumeAttempt {
            attempt: 2,
            attempts: 12,
            reason,
        });
        render_turn(&turn)
    };

    assert_that!(
        note(ResumeReason::WindowReopened),
        contains_substring(
            "> **agentmux sent this question itself** once the usage window that refused the turn \
             reopened, not the caller: automatic resume 2 of 12.\n"
        )
    );
    assert_that!(
        note(ResumeReason::Overloaded),
        contains_substring(
            "> **agentmux sent this question itself** after the model was overloaded, not the \
             caller: automatic resume 2 of 12.\n"
        )
    );
}

/// Once the supervisor that was to resume has gone without resuming, every reader says the
/// resume did not happen, rather than promising it.
#[gtest]
fn a_resume_whose_supervisor_has_gone_is_abandoned() -> Result<()> {
    let harness = supervised([Script::completed(OVERLOADED)])?;
    let (run_id, _) = harness.failed_consultation()?;

    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let status = harness.store.status(&run_id).or_fail()?;
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Abandoned {
            due_at: anything(),
            supervisor_log: anything(),
        }))
    );
    Ok(())
}

/// `cancel` on a consultation whose resume is pending stops the resume and leaves the turn as it
/// failed; a stopped resume is never started.
#[gtest]
#[tokio::test]
async fn cancel_stops_a_pending_resume() -> Result<()> {
    let harness = supervised([Script::completed(OVERLOADED)])?;
    let (run_id, _) = harness.failed_consultation()?;

    let status = harness.store.cancel(&run_id).await.or_fail()?;
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Cancelled {
            attempt: eq(&1),
            attempts: eq(&12),
        }))
    );
    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Overloaded),
            detail: anything(),
        })
    );
    // Nothing was signalled: the delegate had already gone, and the supervisor is left to see
    // the marker and leave.
    assert_that!(harness.launcher.terminated(), is_empty());
    Ok(())
}

/// A turn whose delegate died in the middle of it is resumed too, but no more than three times in a
/// row, whatever the resumes before it were for, and `cancel` stops that resume like any other.
#[gtest]
#[tokio::test]
async fn an_interrupted_turn_is_resumed_up_to_three_times() -> Result<()> {
    let harness = supervised([killed()])?;
    let (run_id, status) = harness.killed_consultation(0)?;
    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Interrupted),
            detail: anything(),
        })
    );
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Scheduled {
            attempt: eq(&1),
            attempts: eq(&3),
            reason: eq(&ResumeReason::Interrupted),
            ..
        }))
    );
    let cancelled = harness.store.cancel(&run_id).await.or_fail()?;
    assert_that!(
        cancelled.auto_resume,
        some(matches_pattern!(AutoResume::Cancelled { .. }))
    );

    let harness = supervised([killed()])?;
    let (_, status) = harness.killed_consultation(3)?;
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Exhausted { attempts: eq(&3) }))
    );
    Ok(())
}

/// A delegate that died before it said anything may never have been asked, so the turn is a launch
/// that failed and nothing is sent in its place.
#[gtest]
fn a_turn_that_died_in_silence_is_not_resumed() -> Result<()> {
    let session = OVERLOADED.split_inclusive('\n').next().or_fail()?;
    let harness = supervised([Script::exited(session, "", 137)])?;
    let (_, status) = harness.killed_consultation(0)?;
    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::LaunchFailed),
            detail: anything(),
        })
    );
    assert_that!(status.auto_resume, none());
    Ok(())
}

/// A follow-up the caller sends before the resume is due takes its place, and the resume has
/// nothing more to say about the turn.
#[gtest]
fn a_follow_up_takes_the_place_of_a_pending_resume() -> Result<()> {
    // The second script is the follow-up's own supervisor, which stays.
    let harness = supervised([Script::completed(OVERLOADED), Script::running("")])?;
    let (run_id, _) = harness.failed_consultation()?;

    let followed = harness.store.follow_up(&run_id, "go on").or_fail()?;
    assert_that!(followed.turns, eq(2));
    assert_that!(harness.store.auto_resume(&run_id, 1).or_fail()?, none());
    // The follow-up is the caller's, and nothing about it is automatic.
    let invocation: serde_json::Value = serde_json::from_slice(
        &std::fs::read(harness.turn_dir(&run_id, 2).join("invocation.json")).or_fail()?,
    )
    .or_fail()?;
    assert_that!(invocation.get("auto_resume"), none());
    Ok(())
}

/// A turn that was itself the last automatic resume a run allows, and failed overloaded too, is
/// not resumed again, and says that agentmux has stopped.
#[gtest]
fn the_last_allowed_resume_failing_overloaded_ends_the_run() -> Result<()> {
    let harness = supervised([Script::completed(OVERLOADED)])?;
    let run_id = harness.store.start(&request()?).or_fail()?.run_id;
    harness.record_resumes(&run_id, 12)?;
    harness.admit(&run_id, 1, 1)?;
    let status = harness.store.status(&run_id).or_fail()?;
    assert_that!(
        status.auto_resume,
        some(matches_pattern!(AutoResume::Exhausted {
            attempts: eq(&12)
        }))
    );
    Ok(())
}

/// A store with no supervisor has nothing to resume a turn with, so an overloaded turn is a
/// failure the caller continues by hand, and nothing is recorded about a resume.
#[gtest]
fn an_unsupervised_store_never_schedules_a_resume() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(
        ScriptedLauncher::new([Script::completed(OVERLOADED)]).saving_sessions_in(dir.path()),
    );
    let store = RunStore::open(dir.path(), launcher, env(dir.path())).or_fail()?;
    let status = store.start(&request()?).or_fail()?;

    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Overloaded),
            detail: anything(),
        })
    );
    assert_that!(status.resumable, eq(true));
    assert_that!(status.auto_resume, none());
    Ok(())
}

/// A turn's supervisor plan names the driver to resume with only when the store drives Codex
/// turns, so a store that runs Codex with `exec` resumes over `exec` too, whatever agentmux reads
/// the plan.
#[gtest]
fn the_supervisor_plan_names_the_driver_only_when_codex_turns_are_driven() -> Result<()> {
    for (codex_exec, expected) in [(false, Some("/opt/agentmux/bin/agentmux")), (true, None)] {
        let dir = tempfile::tempdir().or_fail()?;
        let launcher = Arc::new(ScriptedLauncher::new([Script::running("")]));
        let store = RunStore::open(dir.path(), launcher, env(dir.path()))
            .or_fail()?
            .with_supervisor("/opt/agentmux/bin/agentmux")
            .with_driver("/opt/agentmux/bin/agentmux");
        let store = if codex_exec {
            store.with_codex_exec()
        } else {
            store
        };
        let run_id = store.start(&request()?).or_fail()?.run_id;

        let plan_path = dir
            .path()
            .join("runs")
            .join(run_id.as_str())
            .join("turns/0001/supervisor-plan.json");
        let plan: serde_json::Value =
            serde_json::from_slice(&std::fs::read(plan_path).or_fail()?).or_fail()?;
        let driver = plan
            .get("auto_resume")
            .and_then(|resume| resume.get("codex_driver"))
            .and_then(serde_json::Value::as_str);
        assert_that!(driver, eq(expected), "codex_exec: {codex_exec}");
    }
    Ok(())
}
