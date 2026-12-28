//! When a turn settles, what its `settled.json` commits, and waiting for it, through the scripted
//! launcher: no credentials, no network, no processes.
//!
//! The real supervisor is exercised against real processes in `agentmux-cli`'s tests; here the
//! store settles turns on read, as one without a supervisor does, which is also how a turn whose
//! supervisor died is repaired.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentmux::delegate::SandboxMode;
use agentmux::delegate::{AccountChoice, Delegate, Effort, ModelId, Permissions};
use agentmux::run::{
    Retention, RunError, RunId, RunStore, SettledBy, StartRequest, TurnRef, WaitEnd, WaitFor,
    WaitTarget, Waited, WakeOn,
};
use agentmux::testing::{Script, ScriptedLauncher, fixtures};
use agentmux::transcript::{Outcome, TurnState};
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;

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

fn codex() -> Result<Delegate> {
    Ok(Delegate {
        model: ModelId::parse("gpt-6-astra").or_fail()?,
        effort: Some(Effort::parse("high").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: None,
        }),
    })
}

struct Harness {
    store: Arc<RunStore>,
    launcher: Arc<ScriptedLauncher>,
    _dir: tempfile::TempDir,
}

fn harness(scripts: impl IntoIterator<Item = Script>) -> Result<Harness> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new(scripts).saving_sessions_in(dir.path()));
    let store = RunStore::open(dir.path(), launcher.clone(), env(dir.path())).or_fail()?;
    Ok(Harness {
        store: Arc::new(store),
        launcher,
        _dir: dir,
    })
}

/// A wait for each of `turns` that `wake_on` can end before it settles.
fn waking_on(wake_on: WakeOn, turns: &[TurnRef]) -> Vec<WaitTarget> {
    turns
        .iter()
        .map(|turn| WaitTarget {
            turn: turn.clone(),
            wake_on,
        })
        .collect()
}

fn request(question: &str) -> Result<StartRequest> {
    Ok(StartRequest {
        delegate: codex()?,
        question: question.to_owned(),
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

impl Harness {
    /// The directory of turn `number`, counted from 1 as the directories are named.
    fn turn_dir(&self, run_id: &RunId, number: u32) -> PathBuf {
        self.store
            .root()
            .join("runs")
            .join(run_id.as_str())
            .join(format!("turns/{number:04}"))
    }

    fn transcript(&self, run_id: &RunId) -> Result<String> {
        std::fs::read_to_string(
            self.store
                .root()
                .join("runs")
                .join(run_id.as_str())
                .join("transcript.md"),
        )
        .or_fail()
    }
}

/// A turn whose stream has ended settles only once its delegate has gone, because both CLIs save
/// the session, and Codex writes the reply a lost one is recovered from, on their way out; then
/// its marker commits exactly the transcript that was published.
#[gtest]
fn a_turn_settles_once_its_delegate_has_gone() -> Result<()> {
    let harness = harness([Script::running(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let marker = harness.turn_dir(&started.run_id, 1).join("settled.json");

    // The stream says completed, but the delegate is still there.
    assert_that!(started.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(started.settled, eq(false));
    assert_that!(harness.store.finalize_turn(&started.run_id, 1)?, none());
    assert_that!(marker.exists(), eq(false));

    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let settled = harness.store.finalize_turn(&started.run_id, 1)?.or_fail()?;

    // The marker vouches for the transcript as published: the turn's section ends where the file
    // does, and starts after the header.
    let transcript = harness.transcript(&started.run_id)?;
    assert_that!(
        settled.outcome(),
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(settled.settled_by(), eq(SettledBy::TerminalEvent));
    assert_that!(settled.turn_number(), eq(1));
    assert_that!(
        settled.transcript_end(),
        eq(u64::try_from(transcript.len()).or_fail()?)
    );
    let (header, section) = transcript
        .split_at_checked(usize::try_from(settled.transcript_start()).or_fail()?)
        .or_fail()?;
    assert_that!(header, starts_with("# Consultation"));
    assert_that!(section, starts_with("\n## Turn 1"));
    assert_that!(section, contains_substring("_Turn 1 completed"));
    assert_that!(marker.exists(), eq(true));
    assert_that!(harness.store.status(&started.run_id)?.settled, eq(true));
    Ok(())
}

/// The marker is written once and every later settlement adopts it, byte for byte.
///
/// One lost between publishing the transcript and committing the marker — the crash window
/// between the two — is written again from the same frozen input, so it commits the same bytes.
#[gtest]
fn a_settlement_is_committed_once_and_rewritten_the_same() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let marker = harness.turn_dir(&started.run_id, 1).join("settled.json");
    let first = harness.store.finalize_turn(&started.run_id, 1)?.or_fail()?;
    let committed = std::fs::read(&marker).or_fail()?;
    let transcript = harness.transcript(&started.run_id)?;

    // Adopted, not rewritten.
    let again = harness.store.finalize_turn(&started.run_id, 1)?.or_fail()?;
    harness.store.status(&started.run_id)?;
    assert_that!(again, eq(&first));
    assert_that!(std::fs::read(&marker).or_fail()?, eq(&committed));

    // Lost after the transcript was published, then repaired by the next reader.
    std::fs::remove_file(&marker).or_fail()?;
    harness.store.status(&started.run_id)?;
    assert_that!(std::fs::read(&marker).or_fail()?, eq(&committed));
    assert_that!(harness.transcript(&started.run_id)?, eq(&transcript));
    Ok(())
}

/// A settled turn keeps what its marker committed, its bytes and its outcome, when a later release
/// would fold or render it differently, and the next turn's section starts where it ended.
#[gtest]
fn a_settled_turn_keeps_what_an_earlier_release_committed() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request("first")?)?;
    harness.store.finalize_turn(&started.run_id, 1)?.or_fail()?;

    // What an earlier release published and committed for the same frozen capture.
    let earlier = harness.transcript(&started.run_id)?.replace(
        "_Turn 1 completed",
        "_Turn 1 finished, as an earlier release put it",
    );
    let transcript_path = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("transcript.md");
    std::fs::write(&transcript_path, &earlier).or_fail()?;
    let marker = harness.turn_dir(&started.run_id, 1).join("settled.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).or_fail()?).or_fail()?;
    record["transcript_end"] = serde_json::json!(earlier.len());
    record["outcome"] = serde_json::json!({
        "state": "failed", "kind": "unclassified", "detail": "as an earlier release classified it",
    });
    std::fs::write(&marker, serde_json::to_vec(&record).or_fail()?).or_fail()?;

    let status = harness.store.status(&started.run_id)?;
    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            detail: eq("as an earlier release classified it"),
            ..
        })
    );
    assert_that!(harness.transcript(&started.run_id)?, eq(&earlier));
    let (_, page) = harness.store.view(&started.run_id, 0, usize::MAX)?;
    assert_that!(page.text, eq(&earlier));

    harness.store.follow_up(&started.run_id, "second")?;
    let second = harness.store.finalize_turn(&started.run_id, 2)?.or_fail()?;
    let transcript = harness.transcript(&started.run_id)?;
    assert_that!(transcript, starts_with(earlier.as_str()));
    assert_that!(
        second.transcript_start(),
        eq(u64::try_from(earlier.len()).or_fail()?)
    );
    assert_that!(
        transcript.get(usize::try_from(second.transcript_start()).or_fail()?..),
        some(starts_with("\n## Turn 2"))
    );
    Ok(())
}

/// A delegate that left without a terminal event settles on its exit record, as an older store's
/// turn does the first time it is read.
#[gtest]
fn a_turn_its_exit_record_settles_commits_the_failure() -> Result<()> {
    let harness = harness([Script::exited(
        indoc::indoc! {r#"
            {"type":"thread.started","thread_id":"01a0"}
        "#},
        "boom",
        3,
    )])?;
    let started = harness.store.start(&request("q")?)?;

    let settled = harness.store.finalize_turn(&started.run_id, 1)?.or_fail()?;
    assert_that!(settled.settled_by(), eq(SettledBy::ExitRecord));
    assert_that!(
        settled.outcome(),
        matches_pattern!(Outcome::Failed {
            detail: contains_substring("boom"),
            ..
        })
    );
    Ok(())
}

/// A follow-up is admitted only after the turn it continues is committed, and a wait pinned to
/// that turn returns it, not the follow-up, with a transcript that ends where it did.
#[gtest]
#[tokio::test]
async fn a_pinned_wait_returns_its_own_turn_across_a_follow_up() -> Result<()> {
    let harness = harness([
        Script::running(fixtures::CODEX_HAPPY),
        Script::running(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request("first")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    assert_that!(pinned.turn_number(), eq(1));

    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let followed = harness.store.follow_up(&started.run_id, "second")?;
    assert_that!(followed.turns, eq(2));
    // Committed before the follow-up was claimed.
    assert_that!(
        harness
            .turn_dir(&started.run_id, 1)
            .join("settled.json")
            .exists(),
        eq(true)
    );

    let settled = harness.store.wait_for_settlement(&pinned).await?;
    assert_that!(settled.turn_number(), eq(1));
    let page = settled.page(0, usize::MAX)?;
    assert_that!(page.text, contains_substring("_Turn 1 completed"));
    assert_that!(page.text, not(contains_substring("## Turn 2")));
    assert_that!(page.total_bytes, eq(settled.transcript_end()));

    // The follow-up's own section starts where the first turn's settlement ended.
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(1));
    let second = harness
        .store
        .wait_for_settlement(&harness.store.pin_turn(&started.run_id, Some(2))?)
        .await?;
    assert_that!(second.transcript_start(), eq(settled.transcript_end()));
    Ok(())
}

/// A turn is chosen by its one-based number, and one there is not is refused rather than waited
/// for.
#[gtest]
fn a_turn_that_does_not_exist_is_refused() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    for turn in [0, 2] {
        assert_that!(
            harness.store.pin_turn(&started.run_id, Some(turn)),
            err(matches_pattern!(RunError::NoSuchTurn { turns: eq(&1), .. }))
        );
    }
    let missing = RunId::parse("20260101T000000-00000000").or_fail()?;
    assert_that!(
        harness.store.pin_turn(&missing, None),
        err(matches_pattern!(RunError::NotFound(_)))
    );
    Ok(())
}

/// A cancelled turn is committed as cancelled by the cancellation itself.
#[gtest]
#[tokio::test]
async fn a_cancelled_turn_settles_cancelled() -> Result<()> {
    let harness = harness([Script::running(indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"turn.started"}
    "#})])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    harness.store.cancel(&started.run_id).await?;

    let settled = harness.store.wait_for_settlement(&pinned).await?;
    assert_that!(settled.outcome(), eq(&Outcome::Cancelled));
    Ok(())
}

/// A marker that does not hold for the files it vouches for is refused loudly, never handed out.
#[gtest]
fn a_settlement_that_does_not_hold_is_refused() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let marker = harness.turn_dir(&started.run_id, 1).join("settled.json");
    let committed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).or_fail()?).or_fail()?;
    let with = |field: &str, value: serde_json::Value| {
        let mut record = committed.clone();
        if let Some(object) = record.as_object_mut() {
            object.insert(field.to_owned(), value);
        }
        record
    };

    // Unsupported version, running outcome, reversed range, bytes the transcript does not have
    for broken in [
        with("version", serde_json::json!(3)),
        with("outcome", serde_json::json!({"state": "running"})),
        with("transcript_start", serde_json::json!(1_000_000)),
    ] {
        std::fs::write(&marker, broken.to_string()).or_fail()?;
        assert_that!(
            harness.store.finalize_turn(&started.run_id, 1),
            err(matches_pattern!(RunError::InvalidSettlement { .. })),
            "{broken}"
        );
    }

    // Bytes the transcript does not have, which only reading a page of it can tell: the
    // transcript is a cache a fold may yet write again.
    std::fs::write(
        &marker,
        with("transcript_end", serde_json::json!(1_000_000)).to_string(),
    )
    .or_fail()?;
    let settled = harness.store.finalize_turn(&started.run_id, 1)?.or_fail()?;
    assert_that!(
        settled.page(0, usize::MAX),
        err(matches_pattern!(RunError::InvalidSettlement { .. }))
    );

    // Not a record at all
    std::fs::write(&marker, r#"{"version":"#).or_fail()?;
    assert_that!(
        harness.store.finalize_turn(&started.run_id, 1),
        err(matches_pattern!(RunError::CorruptRecord { .. }))
    );
    Ok(())
}

/// A deadline ends a wait with what had settled and what had not, and leaves the consultation
/// running; under `Any` the first settled one asked for is returned.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_deadline_ends_a_wait_and_says_what_is_pending() -> Result<()> {
    let harness = harness([
        Script::running(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let running = harness.store.start(&request("slow")?)?;
    let finished = harness.store.start(&request("quick")?)?;
    let targets = [
        harness.store.pin_turn(&running.run_id, None)?,
        harness.store.pin_turn(&finished.run_id, None)?,
    ];

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let all = harness
        .store
        .wait_for(
            &waking_on(WakeOn::SettlementOnly, &targets),
            WaitFor::All,
            Some(deadline),
        )
        .await?;
    assert_that!(all.ended_by, matches_pattern!(WaitEnd::TimedOut));
    assert_that!(
        all.pending
            .iter()
            .map(|target| target.run_id().clone())
            .collect::<Vec<_>>(),
        elements_are![eq(&running.run_id)]
    );
    assert_that!(all.settled, len(eq(1)));
    assert_that!(tokio::time::Instant::now() >= deadline, eq(true));

    let any = harness
        .store
        .wait_for(
            &waking_on(WakeOn::SettlementOnly, &targets),
            WaitFor::Any,
            None,
        )
        .await?;
    assert_that!(any.ended_by, matches_pattern!(WaitEnd::Settled));
    assert_that!(
        any.settled
            .iter()
            .map(|settled| settled.run_id().clone())
            .collect::<Vec<_>>(),
        elements_are![eq(&finished.run_id)]
    );
    assert_that!(
        harness.store.status(&running.run_id)?.outcome.state(),
        eq(TurnState::Completed)
    );
    Ok(())
}

/// A wait sees a settlement within half a second of it becoming possible, however long it has
/// already waited: its interval backs off to that ceiling and no further.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_wait_returns_within_its_polling_ceiling() -> Result<()> {
    let harness = harness([Script::running(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    let waiting = tokio::spawn({
        let store = Arc::clone(&harness.store);
        async move { store.wait_for_settlement(&pinned).await }
    });

    // Long enough for the interval to have backed off fully.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_that!(waiting.is_finished(), eq(false));

    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let gone_at = tokio::time::Instant::now();
    let settled = waiting.await.or_fail()??;
    assert_that!(
        gone_at.elapsed() <= Duration::from_millis(500),
        eq(true),
        "returned {:?} after the delegate left",
        gone_at.elapsed()
    );
    assert_that!(settled.turn_number(), eq(1));
    Ok(())
}

/// Write a supervisor record into a turn whose delegate it never recorded, as a supervisor that
/// died in `phase` leaves it.
///
/// The pid is one no scripted launcher hands out, which the launcher reports gone.
fn leave_a_dead_supervisor(harness: &Harness, run_id: &RunId, phase: &str) -> Result<()> {
    let turn = harness.turn_dir(run_id, 1);
    std::fs::remove_file(turn.join("launch.json")).or_fail()?;
    let record = serde_json::json!({
        "launch_id": "0123456789abcdef0123456789abcdef",
        "launched": {"pid": 4_100_000_000_u32},
        "started_at": "2026-10-20T00:00:00Z",
        "phase": phase,
    });
    std::fs::write(turn.join("supervisor.json"), record.to_string()).or_fail()
}

/// A supervisor that died before spawning anything leaves a turn that never started, which the
/// next reader records as a failure with what the supervisor printed; one that died while spawning
/// may have left a delegate nothing recorded, so its turn is neither settled, nor followed up, nor
/// cancelled, nor removed.
#[gtest]
#[tokio::test]
async fn a_dead_supervisor_leaves_a_failed_start_or_an_uncertain_one() -> Result<()> {
    let harness = harness([Script::running(""), Script::running("")])?;

    // Died before spawning
    let prepared = harness.store.start(&request("q")?)?;
    leave_a_dead_supervisor(&harness, &prepared.run_id, "prepared")?;
    std::fs::write(
        harness.turn_dir(&prepared.run_id, 1).join("supervisor.log"),
        "agentmux: out of file descriptors",
    )
    .or_fail()?;
    let status = harness.store.status(&prepared.run_id)?;
    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            detail: contains_substring("out of file descriptors"),
            ..
        })
    );
    assert_that!(status.settled, eq(true));

    // Died while spawning
    let spawning = harness.store.start(&request("q")?)?;
    leave_a_dead_supervisor(&harness, &spawning.run_id, "spawning")?;
    assert_that!(
        harness.store.finalize_turn(&spawning.run_id, 1),
        err(matches_pattern!(RunError::UncertainStart { .. }))
    );
    assert_that!(
        harness.store.status(&spawning.run_id)?.outcome,
        eq(&Outcome::Running)
    );
    assert_that!(
        harness.store.remove(&spawning.run_id),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    assert_that!(
        harness.store.follow_up(&spawning.run_id, "again"),
        err(anything())
    );

    // Nor can a cancellation end it: nothing it could stop is known, and a cancelled turn would
    // read as over while a delegate may still be billing, so its files are still kept.
    assert_that!(
        harness.store.cancel(&spawning.run_id).await,
        err(matches_pattern!(RunError::UncertainStart { .. }))
    );
    assert_that!(
        harness.store.remove(&spawning.run_id),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    harness.store.sweep(Duration::ZERO)?;
    assert_that!(
        harness
            .store
            .root()
            .join("runs")
            .join(spawning.run_id.as_str())
            .is_dir(),
        eq(true)
    );

    // A launch record that is there but damaged says that the delegate was recorded, before the
    // crash of the machine that damaged it, so nothing uncertain is left.
    std::fs::write(
        harness.turn_dir(&spawning.run_id, 1).join("launch.json"),
        "",
    )
    .or_fail()?;
    assert_that!(harness.store.remove(&spawning.run_id), ok(anything()));
    Ok(())
}

/// A follow-up is admitted only once the turn it continues is committed, with the reply its CLI
/// wrote on its way out, wherever the delegate's departure falls among the observations one
/// reading of the consultation makes.
///
/// The turn being continued said nothing on its stream, so its reply exists only in the file its
/// CLI writes as it leaves; were the follow-up claimed first, that reply could never be recovered
/// into it.
#[gtest]
fn a_follow_up_waits_for_the_turn_it_continues_to_be_committed() -> Result<()> {
    let silent = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"item.completed","item":{"id":"i0","type":"assistant_message","text":"renamed away"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};
    for observations in 0..16 {
        let harness = harness([
            Script::completed(fixtures::CODEX_HAPPY),
            Script {
                events: silent.to_owned(),
                alive_for_observations: Some(observations),
                last_message_on_departure: Some("the late findings".to_owned()),
                ..Script::default()
            },
            Script::completed(fixtures::CODEX_HAPPY),
        ])?;
        let started = harness.store.start(&request("q")?)?;
        harness.store.follow_up(&started.run_id, "the silent one")?;

        // Refused while the delegate may still be writing; each try observes it again.
        let mut admitted = false;
        for _ in 0..32 {
            match harness.store.follow_up(&started.run_id, "and then") {
                Ok(_) => {
                    admitted = true;
                    break;
                }
                Err(RunError::NotResumable(
                    agentmux::run::NotResumable::AwaitingDelegateExit { .. },
                )) => {}
                Err(err) => return Err(err.into()),
            }
        }
        assert_that!(admitted, eq(true), "after {observations} observation(s)");
        let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
        let second_turn = page
            .text
            .split_once("## Turn 2")
            .and_then(|(_, rest)| rest.split_once("## Turn 3"))
            .map(|(second, _)| second)
            .or_fail()?;
        assert_that!(
            second_turn,
            contains_substring("the late findings"),
            "after {observations} observation(s)"
        );
    }
    Ok(())
}

/// A marker that does not hold is refused by every reader, not only by a wait: nothing folds,
/// renders or continues a turn from it.
#[gtest]
fn every_reader_refuses_a_settlement_that_does_not_hold() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let turn = harness.turn_dir(&started.run_id, 1);
    let marker = turn.join("settled.json");
    let committed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).or_fail()?).or_fail()?;
    let with = |field: &str, value: serde_json::Value| {
        let mut record = committed.clone();
        if let Some(object) = record.as_object_mut() {
            object.insert(field.to_owned(), value);
        }
        record
    };

    // Unsupported version, running outcome, reversed range, a recovered reply that is not there
    for broken in [
        with("version", serde_json::json!(3)),
        with("outcome", serde_json::json!({"state": "running"})),
        with("transcript_start", serde_json::json!(1_000_000)),
        with("recovered_bytes", serde_json::json!(10)),
    ] {
        std::fs::write(&marker, broken.to_string()).or_fail()?;
        let invalid = || err(matches_pattern!(RunError::InvalidSettlement { .. }));
        assert_that!(
            harness.store.status(&started.run_id).map(|_| ()),
            invalid(),
            "{broken}"
        );
        assert_that!(
            harness.store.view(&started.run_id, 0, 1000).map(|_| ()),
            invalid(),
            "{broken}"
        );
        assert_that!(
            harness
                .store
                .follow_up(&started.run_id, "again")
                .map(|_| ()),
            invalid(),
            "{broken}"
        );
    }
    Ok(())
}

/// A wait that finds its turn settled but the transcript gone, or cut short, writes it again
/// from the frozen inputs, keeping the marker, rather than handing out a settlement whose bytes
/// are not there.
#[gtest]
#[tokio::test]
async fn a_wait_writes_a_lost_transcript_again() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    let transcript_path = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("transcript.md");
    let marker = harness.turn_dir(&started.run_id, 1).join("settled.json");
    let transcript = harness.transcript(&started.run_id)?;
    let committed = std::fs::read(&marker).or_fail()?;

    // Gone
    std::fs::remove_file(&transcript_path).or_fail()?;
    let settled = harness.store.wait_for_settlement(&pinned).await?;
    assert_that!(settled.page(0, usize::MAX)?.text, eq(&transcript));

    // Cut short
    std::fs::write(&transcript_path, "# Consultation").or_fail()?;
    let waited = harness
        .store
        .wait_for(
            &waking_on(WakeOn::SettlementOnly, std::slice::from_ref(&pinned)),
            WaitFor::All,
            None,
        )
        .await?;
    let settled = waited.settled.first().or_fail()?;
    assert_that!(settled.page(0, usize::MAX)?.text, eq(&transcript));
    assert_that!(std::fs::read(&marker).or_fail()?, eq(&committed));
    Ok(())
}

/// A wait chooses its turn without reading another turn's records, and under `Any` returns the
/// first settled consultation before looking at a later one, so damage elsewhere stops neither.
#[gtest]
#[tokio::test]
async fn damage_elsewhere_does_not_stop_a_wait() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let good = harness.store.start(&request("good")?)?;
    harness.store.follow_up(&good.run_id, "again")?;
    let bad = harness.store.start(&request("bad")?)?;
    for (run_id, number) in [(&good.run_id, 2), (&bad.run_id, 1)] {
        std::fs::write(
            harness.turn_dir(run_id, number).join("settled.json"),
            r#"{"version":"#,
        )
        .or_fail()?;
    }

    // Turn 1 is waited for although turn 2's marker is damaged.
    let first = harness.store.pin_turn(&good.run_id, Some(1))?;
    let settled = harness.store.wait_for_settlement(&first).await?;
    assert_that!(settled.turn_number(), eq(1));

    // The damaged consultation is pinned, and never looked at once the first has settled.
    let targets = [first, harness.store.pin_turn(&bad.run_id, None)?];
    let waited = harness
        .store
        .wait_for(
            &waking_on(WakeOn::SettlementOnly, &targets),
            WaitFor::Any,
            None,
        )
        .await?;
    assert_that!(
        waited
            .settled
            .iter()
            .map(|settled| settled.run_id().clone())
            .collect::<Vec<_>>(),
        elements_are![eq(&good.run_id)]
    );
    Ok(())
}

/// A wait never sits behind another process's hold of the run lock: settling the turn itself is
/// one attempt, so its deadline still ends it, and it settles the turn once the lock is free.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_held_lock_neither_blocks_a_wait_nor_its_deadline() -> Result<()> {
    let harness = harness([Script::running(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));

    // Held as another process would hold it.
    let lock_path = harness
        .store
        .root()
        .join("runs")
        .join(format!("{}.lock", started.run_id));
    let holder = std::fs::File::options()
        .write(true)
        .open(&lock_path)
        .or_fail()?;
    holder.lock().or_fail()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let held = harness
        .store
        .wait_for(
            &waking_on(WakeOn::SettlementOnly, std::slice::from_ref(&pinned)),
            WaitFor::All,
            Some(deadline),
        )
        .await?;
    assert_that!(held.ended_by, matches_pattern!(WaitEnd::TimedOut));

    holder.unlock().or_fail()?;
    let settled = harness.store.wait_for_settlement(&pinned).await?;
    assert_that!(settled.turn_number(), eq(1));
    Ok(())
}

/// A delegate that finishes its turn as it is cancelled, and then survives being stopped, leaves
/// a turn the cancellation's record still settles — so its supervisor commits it at once — but
/// one no follow-up continues until the delegate has actually gone.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_cancellation_the_delegate_survives_still_settles_the_turn() -> Result<()> {
    let harness = harness([Script {
        events: indoc::indoc! {r#"
            {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
            {"type":"turn.started"}
        "#}
        .to_owned(),
        flush_on_departure: Some(
            indoc::indoc! {r#"
                {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"done"}}
                {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
            "#}
            .to_owned(),
        ),
        survives_stop: true,
        ..Script::default()
    }])?;
    let started = harness.store.start(&request("q")?)?;

    let cancelled = harness.store.cancel(&started.run_id).await?;
    assert_that!(
        cancelled.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(cancelled.settled, eq(true));
    assert_that!(
        harness.store.finalize_turn(&started.run_id, 1)?,
        some(anything())
    );
    assert_that!(
        harness.store.follow_up(&started.run_id, "again"),
        err(matches_pattern!(RunError::NotResumable(matches_pattern!(
            agentmux::run::NotResumable::AwaitingDelegateExit { .. }
        ))))
    );
    Ok(())
}

/// A question record as the app-server driver writes it, ending its line.
fn question_line(id: &str, titles: &[&str]) -> String {
    let questions: Vec<serde_json::Value> = titles
        .iter()
        .map(|title| serde_json::json!({"title": title, "options": ["Yes (Recommended)", "No"]}))
        .collect();
    let line = serde_json::json!({
        "type": "agentmux.question",
        "id": id,
        "asked_at": "2026-11-05T03:06:13Z",
        "questions": questions,
    });
    format!("{line}\n")
}

/// Append `text` to turn 1's capture, as a delegate still running writes to it.
fn append_to_capture(harness: &Harness, run_id: &RunId, text: &str) -> Result<()> {
    use std::io::Write as _;
    let mut events = std::fs::OpenOptions::new()
        .append(true)
        .open(harness.turn_dir(run_id, 1).join("events.jsonl"))
        .or_fail()?;
    events.write_all(text.as_bytes()).or_fail()?;
    Ok(())
}

/// A running turn's capture, before it has said anything.
const STARTED: &str = indoc::indoc! {r#"
    {"type":"thread.started","thread_id":"01a0"}
    {"type":"turn.started"}
"#};

/// Wait, on a task of its own, for `targets` to settle or for one of them to ask something the
/// caller has not replied to.
fn wait_for_a_question(
    harness: &Harness,
    targets: &[TurnRef],
    until: WaitFor,
    deadline: Option<tokio::time::Instant>,
) -> tokio::task::JoinHandle<std::result::Result<Waited, RunError>> {
    let store = Arc::clone(&harness.store);
    let targets = waking_on(WakeOn::UnrepliedQuestions, targets);
    tokio::spawn(async move { store.wait_for(&targets, until, deadline).await })
}

/// The questions that ended a wait, by their number and title.
fn asked(waited: &Waited) -> Result<Vec<(u32, &str)>> {
    let WaitEnd::Asked(asked) = &waited.ended_by else {
        return fail!("the wait did not return on a question: {waited:?}").map(|()| Vec::new());
    };
    Ok(asked
        .delegate_questions
        .iter()
        .map(|asked| (asked.question.number, asked.question.title.as_str()))
        .collect())
}

/// A wait returns once the running turn asks something, with every question beyond those the
/// caller has seen, and a caller that has seen them hears only of the next.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_wait_returns_on_a_question_the_running_turn_asks() -> Result<()> {
    let harness = harness([Script::running(STARTED)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    let wait = |wake_on: WakeOn| {
        let store = Arc::clone(&harness.store);
        let targets = waking_on(wake_on, std::slice::from_ref(&pinned));
        tokio::spawn(async move { store.wait_for(&targets, WaitFor::All, None).await })
    };

    // Nothing asked yet, so nothing returns.
    let waiting = wait(WakeOn::UnrepliedQuestions);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_that!(waiting.is_finished(), eq(false));

    // One call asks two questions, and both come back, numbered.
    append_to_capture(
        &harness,
        &started.run_id,
        &question_line("call_1", &["A?", "B?"]),
    )?;
    let waited = waiting.await.or_fail()??;
    assert_that!(asked(&waited)?, eq(&vec![(1, "A?"), (2, "B?")]));

    // Begun again past both, the wait holds until the third, and returns that one alone.
    let waiting = wait(WakeOn::QuestionsAfter(2));
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_that!(waiting.is_finished(), eq(false));
    append_to_capture(&harness, &started.run_id, &question_line("call_2", &["C?"]))?;
    let waited = waiting.await.or_fail()??;
    assert_that!(asked(&waited)?, eq(&vec![(3, "C?")]));

    // A steer replies to them all, so a wait told nothing of them holds until the next question.
    append_to_capture(
        &harness,
        &started.run_id,
        &format!("{}\n", r#"{"type":"agentmux.steer","text":"yes to all"}"#),
    )?;
    let waiting = wait(WakeOn::UnrepliedQuestions);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_that!(waiting.is_finished(), eq(false));
    append_to_capture(&harness, &started.run_id, &question_line("call_3", &["D?"]))?;
    let waited = waiting.await.or_fail()??;
    assert_that!(asked(&waited)?, eq(&vec![(4, "D?")]));

    // A caller that had seen two when it steered hears of the third, which came before its steer.
    let waited = wait(WakeOn::QuestionsAfter(2)).await.or_fail()??;
    assert_that!(asked(&waited)?, eq(&vec![(3, "C?"), (4, "D?")]));

    // Settlement alone is what this one waits for, so none of the questions ends it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let waited = harness
        .store
        .wait_for(
            &waking_on(WakeOn::SettlementOnly, std::slice::from_ref(&pinned)),
            WaitFor::All,
            Some(deadline),
        )
        .await?;
    assert_that!(waited.ended_by, matches_pattern!(WaitEnd::TimedOut));
    Ok(())
}

/// A wait on several consultations returns as soon as one of them asks something, whether it waits
/// for any of them or for all, and names the one that asked.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_wait_on_several_consultations_returns_on_the_one_that_asks() -> Result<()> {
    let harness = harness([Script::running(STARTED), Script::running(STARTED)])?;
    let quiet = harness.store.start(&request("quiet")?)?;
    let asking = harness.store.start(&request("asking")?)?;
    let targets = [
        harness.store.pin_turn(&quiet.run_id, None)?,
        harness.store.pin_turn(&asking.run_id, None)?,
    ];
    let waits = [WaitFor::Any, WaitFor::All]
        .map(|until| wait_for_a_question(&harness, &targets, until, None));
    tokio::time::sleep(Duration::from_secs(30)).await;
    append_to_capture(&harness, &asking.run_id, &question_line("call_1", &["A?"]))?;

    for waiting in waits {
        let waited = waiting.await.or_fail()??;
        let WaitEnd::Asked(asked) = &waited.ended_by else {
            return fail!("the wait did not return on the question: {waited:?}");
        };
        expect_that!(asked.target, eq(targets.last().or_fail()?));
        expect_that!(waited.pending, eq(&targets));
    }
    Ok(())
}

/// A turn whose stream has ended asks nothing, however recently it asked: it can no longer be
/// steered, so the wait goes on to its settlement, which lists what it asked.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_question_in_an_ended_turn_waits_for_its_settlement() -> Result<()> {
    let capture = format!(
        "{STARTED}{}{}",
        question_line("call_1", &["A?"]),
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#,
    ) + "\n";
    let harness = harness([Script::running(capture)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    let waiting = wait_for_a_question(&harness, std::slice::from_ref(&pinned), WaitFor::All, None);

    // The delegate is still saving its session, so the turn has not settled, and asks nothing.
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_that!(waiting.is_finished(), eq(false));

    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let waited = waiting.await.or_fail()??;
    assert_that!(waited.ended_by, matches_pattern!(WaitEnd::Settled));
    let questions = harness
        .store
        .settled_questions(waited.settled.first().or_fail()?)?;
    let titles: Vec<&str> = questions
        .iter()
        .map(|question| question.question.title.as_str())
        .collect();
    assert_that!(titles, elements_are![eq(&"A?")]);
    Ok(())
}

/// A question counts as unreplied until a steer the capture recorded or a follow-up follows it,
/// while `status` keeps listing every question.
#[gtest]
fn a_steer_or_follow_up_after_a_question_leaves_it_replied() -> Result<()> {
    let capture = indoc::formatdoc!(
        "
            {STARTED}{}{}
            {}{}
        ",
        question_line("call_1", &["A?", "B?"]),
        r#"{"type":"agentmux.steer","text":"yes to both"}"#,
        question_line("call_2", &["C?"]),
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#,
    );
    let harness = harness([
        Script::running(capture),
        Script::running(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request("q")?)?;
    let counts = || -> Result<(usize, usize)> {
        let status = harness.store.status(&started.run_id)?;
        let listed = harness
            .store
            .list(10, &agentmux::run::ListFilter::default())?;
        let summary = listed.first().or_fail()?;
        assert_that!(
            summary.delegate_questions,
            eq(status.delegate_questions.len())
        );
        assert_that!(
            summary.unreplied_delegate_questions,
            eq(status.unreplied_delegate_questions)
        );
        Ok((
            status.delegate_questions.len(),
            status.unreplied_delegate_questions,
        ))
    };

    // The steer came after A and B, not after C.
    assert_that!(counts()?, eq((3, 1)));

    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    harness.store.follow_up(&started.run_id, "and C?")?;
    assert_that!(counts()?, eq((3, 0)));
    Ok(())
}

/// A turn a cancellation has begun to end asks nothing, even before the cancellation records the
/// capture length it freezes: a question written past that length is not part of the turn.
///
/// The marker is written by hand, standing for the moment between a cancellation marking the
/// turn and recording its end.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_cancelling_turn_asks_nothing() -> Result<()> {
    let harness = harness([Script::running(STARTED)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    std::fs::File::create(harness.turn_dir(&started.run_id, 1).join("cancelling")).or_fail()?;
    append_to_capture(&harness, &started.run_id, &question_line("call_1", &["A?"]))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let waited = wait_for_a_question(
        &harness,
        std::slice::from_ref(&pinned),
        WaitFor::All,
        Some(deadline),
    )
    .await
    .or_fail()??;
    assert_that!(waited.ended_by, matches_pattern!(WaitEnd::TimedOut));
    Ok(())
}

/// A question record the delegate has only half written is not read, even cut inside a
/// character, and is read once its line is complete.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_half_written_question_is_read_once_its_line_is_complete() -> Result<()> {
    let harness = harness([Script::running(STARTED)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    let line = question_line("call_1", &["Größe?"]);
    let bytes = line.as_bytes();
    // Cut inside the two bytes of `ö`.
    let cut = line.find('ö').or_fail()? + 1;
    let (head, rest) = bytes.split_at(cut);
    {
        use std::io::Write as _;
        let mut events = std::fs::OpenOptions::new()
            .append(true)
            .open(harness.turn_dir(&started.run_id, 1).join("events.jsonl"))
            .or_fail()?;
        events.write_all(head).or_fail()?;
    }
    let waiting = wait_for_a_question(&harness, std::slice::from_ref(&pinned), WaitFor::All, None);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_that!(waiting.is_finished(), eq(false));

    {
        use std::io::Write as _;
        let mut events = std::fs::OpenOptions::new()
            .append(true)
            .open(harness.turn_dir(&started.run_id, 1).join("events.jsonl"))
            .or_fail()?;
        events.write_all(rest).or_fail()?;
    }
    let waited = waiting.await.or_fail()??;
    assert_that!(asked(&waited)?, eq(&vec![(1, "Größe?")]));
    Ok(())
}

/// A turn that settles after the wait's last regular look but before its deadline is returned
/// settled, never reported as pending: the last sleep ends at the deadline, and the turn is
/// looked at once more there.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_question_wait_sees_a_settlement_just_before_its_deadline() -> Result<()> {
    let harness = harness([Script::running(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request("q")?)?;
    let pinned = harness.store.pin_turn(&started.run_id, None)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let waiting = wait_for_a_question(
        &harness,
        std::slice::from_ref(&pinned),
        WaitFor::All,
        Some(deadline),
    );

    // The looks back off to half a second, so the last regular one before the deadline is at
    // 1.7 seconds and the next would be at 2.2; the delegate leaves in between.
    tokio::time::sleep(Duration::from_millis(1900)).await;
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let waited = waiting.await.or_fail()??;
    assert_that!(waited.ended_by, matches_pattern!(WaitEnd::Settled));
    Ok(())
}
