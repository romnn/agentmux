//! The commands a consultation goes through, run through the `agentmux` binary against a real CLI
//! that a scripted endpoint answers, the same way for every harness.

use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use googletest::prelude::*;
use serde_json::Value;
use sysinfo::{Pid, Signal, System};

use super::cli::Agentmux;
use super::conversation::{
    CONTINUE, CONTINUED_ANSWER, FAIL, FIRST, FIRST_ANSWER, Gate, HELD_ANSWER, HOLD, Heard,
    RESUMED_ANSWER, SECOND, SECOND_ANSWER, STEER, STEERED_ANSWER, WORK,
};
use super::mcp::{Mcp, start_arguments};
use super::{Endpoint, TURN_WAIT};

/// What a launch does with a steer while its turn runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steering {
    /// It delivers the steer within the turn.
    Takes,
    /// It refuses it, saying the turn cannot be steered.
    Refuses,
}

/// How long the processes of a cancelled turn are given to be gone once it has settled.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// How long a CLI is given to save its session once it waits for the model, before it is killed.
///
/// A real model takes seconds over an answer.
/// Claude saves what a request shows the model up to 60 ms after sending it.
const SAVED_WITHIN: Duration = Duration::from_secs(1);

/// Run one consultation through the commands of its life, with `delegate` as its delegate
/// arguments, and check each against what the endpoint heard and what the run store kept:
///
/// - `start` and `wait` for the first turn, `follow-up` and `wait` for the second, whose request
///   must show the model its first answer, then `wait --turn 1` again, which must report the
///   first turn and not the newest; each turn must run as `mode`, the launch its
///   `invocation.json` records;
/// - `status`, `tail`, `result` and `list` of the finished consultation;
/// - `accounts`, which reads the harness's machine file, and `quota` of the delegate's vendor,
///   which says what each of its identities has left, an API-key account nothing;
/// - `ask` for another one, which must complete on the same launch;
/// - `prune` of the first, which leaves nothing of it behind and the other one in place.
pub async fn run_through_the_commands(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
) -> Result<()> {
    let id = agentmux
        .start(checkout, &[delegate, &[FIRST]].concat())
        .await?;
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    let followed = agentmux
        .json(checkout, &["follow-up", &id, SECOND, "--wait", "20"])
        .await?;
    verify_that!(answered(&followed), some(contains_substring(SECOND_ANSWER)))
        .with_failure_message(|| format!("follow-up: {followed}"))?;
    settled(agentmux, checkout, &id, 2, SECOND_ANSWER).await?;
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    for turn in ["0001", "0002"] {
        verify_that!(launched(agentmux, &id, turn)?, some(eq(mode)))
            .with_failure_message(|| format!("turn {turn}"))?;
    }

    let status = agentmux.json(checkout, &["status", &id]).await?;
    verify_that!(state(&status), some(eq("completed")))
        .with_failure_message(|| format!("status: {status}"))?;
    verify_that!(status.get("turns").and_then(Value::as_u64), some(eq(2)))
        .with_failure_message(|| format!("status: {status}"))?;
    let tail = agentmux.json(checkout, &["tail", &id]).await?;
    verify_that!(
        answered(&tail),
        some(all!(
            contains_substring(FIRST_ANSWER),
            contains_substring(SECOND_ANSWER)
        ))
    )
    .with_failure_message(|| format!("tail: {tail}"))?;
    let result = agentmux.json(checkout, &["result", &id]).await?;
    verify_that!(
        answered(&result),
        some(all!(
            contains_substring(FIRST_ANSWER),
            contains_substring(SECOND_ANSWER)
        ))
    )
    .with_failure_message(|| format!("result: {result}"))?;
    let listed = agentmux.json(checkout, &["list"]).await?;
    let ids: Vec<&str> = listed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|run| run.get("run_id").and_then(Value::as_str))
        .collect();
    verify_that!(ids, contains(eq(&id.as_str())))
        .with_failure_message(|| format!("list: {listed}"))?;

    accounts_and_quota(agentmux, checkout, delegate).await?;

    let asked = agentmux
        .json(
            checkout,
            &[&["ask"], delegate, &[FIRST, "--wait", "20"]].concat(),
        )
        .await?;
    let asked_id = asked
        .get("run_id")
        .and_then(Value::as_str)
        .or_fail()?
        .to_owned();
    verify_that!(asked_id, not(eq(&id)))?;
    verify_that!(state(&asked), some(eq("completed")))
        .with_failure_message(|| format!("ask: {asked}"))?;
    verify_that!(answered(&asked), some(contains_substring(FIRST_ANSWER)))
        .with_failure_message(|| format!("ask: {asked}"))?;
    settled(agentmux, checkout, &asked_id, 1, FIRST_ANSWER).await?;
    verify_that!(launched(agentmux, &asked_id, "0001")?, some(eq(mode)))
        .with_failure_message(|| "ask".to_owned())?;

    verify_that!(
        endpoint.seen(),
        elements_are![
            eq(&Heard::First),
            eq(&Heard::Second {
                remembered: true,
                worked: false
            }),
            eq(&Heard::First)
        ]
    )?;

    let pruned = agentmux.run(checkout, &["prune", &id]).await?;
    verify_that!(pruned.code, some(eq(0))).with_failure_message(|| format!("prune: {pruned:?}"))?;
    verify_that!(agentmux.run_dir(&id).exists(), eq(false))
        .with_failure_message(|| "prune left the run".to_owned())?;
    verify_that!(agentmux.run_dir(&asked_id).exists(), eq(true))
        .with_failure_message(|| "prune removed another run".to_owned())?;
    Ok(())
}

/// `accounts` must read the harness's machine file, and `quota` of the vendor `delegate` names must
/// report on that vendor's identities alone, among them the account `delegate` names, if any,
/// which as the scripted API-key account has no window.
async fn accounts_and_quota(agentmux: &Agentmux, checkout: &Path, delegate: &[&str]) -> Result<()> {
    let accounts = agentmux.json(checkout, &["accounts"]).await?;
    verify_that!(
        accounts.get("source").and_then(Value::as_str),
        eq(agentmux.config_path())
    )
    .with_failure_message(|| format!("accounts: {accounts}"))?;
    let flag = |name: &str| {
        delegate
            .iter()
            .skip_while(|arg| **arg != name)
            .nth(1)
            .copied()
    };
    let vendor = flag("--delegate").or_fail()?;
    let quota = agentmux
        .json(checkout, &["quota", "--delegate", vendor])
        .await?;
    let identities = quota.as_array().or_fail()?;
    verify_that!(identities, not(is_empty())).with_failure_message(|| format!("quota: {quota}"))?;
    for identity in identities {
        verify_that!(
            identity.get("vendor").and_then(Value::as_str),
            some(eq(vendor))
        )
        .with_failure_message(|| format!("quota: {quota}"))?;
        verify_that!(
            identity
                .pointer("/observation/state")
                .and_then(Value::as_str),
            some(anything())
        )
        .with_failure_message(|| format!("quota: {quota}"))?;
    }
    if let Some(account) = flag("--account") {
        let named = identities
            .iter()
            .find(|identity| identity.get("account").and_then(Value::as_str) == Some(account));
        verify_that!(
            named
                .and_then(|identity| identity.pointer("/observation/state"))
                .and_then(Value::as_str),
            some(eq("unavailable"))
        )
        .with_failure_message(|| format!("quota: {quota}"))?;
    }
    Ok(())
}

/// `wait` for turn `turn` of consultation `id`, which must report that turn as completed with
/// `answer` in its text.
async fn settled(
    agentmux: &Agentmux,
    checkout: &Path,
    id: &str,
    turn: u64,
    answer: &str,
) -> Result<()> {
    let waited = agentmux
        .json(
            checkout,
            &["wait", id, "--turn", &turn.to_string(), "--timeout", "20s"],
        )
        .await?;
    let report = waited.pointer("/settled/0").or_fail()?;
    verify_that!(report.get("run_id").and_then(Value::as_str), some(eq(id)))
        .with_failure_message(|| format!("wait: {waited}"))?;
    verify_that!(report.get("turn").and_then(Value::as_u64), some(eq(turn)))
        .with_failure_message(|| format!("wait: {waited}"))?;
    verify_that!(state(report), some(eq("completed")))
        .with_failure_message(|| format!("wait: {waited}"))?;
    verify_that!(answered(report), some(contains_substring(answer)))
        .with_failure_message(|| format!("wait: {waited}"))
}

/// The state of the outcome `report` carries.
fn state(report: &Value) -> Option<&str> {
    report.pointer("/outcome/state").and_then(Value::as_str)
}

/// The transcript text `report` carries.
fn answered(report: &Value) -> Option<&str> {
    report.get("text").and_then(Value::as_str)
}

/// The launch turn `turn` of consultation `id` ran as, which its `invocation.json` records.
fn launched(agentmux: &Agentmux, id: &str, turn: &str) -> Result<Option<String>> {
    let invocation: Value = serde_json::from_str(
        &std::fs::read_to_string(
            agentmux
                .run_dir(id)
                .join("turns")
                .join(turn)
                .join("invocation.json"),
        )
        .or_fail()?,
    )
    .or_fail()?;
    Ok(invocation
        .get("mode")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned))
}

/// Steer a running turn and cancel another, with `delegate` as their delegate arguments, on a
/// launch that runs as `mode` and does `steering` with a steer:
///
/// - one that takes it is steered while it works, a tool call at a time: `steer` succeeds, the
///   model sees the steer and answers, and the same turn completes with the steer in its
///   transcript;
/// - one that refuses it is held at its first model call: `steer` fails, saying the turn cannot be
///   steered, and the turn completes once let go;
/// - a turn held at its first model call is cancelled: `cancel` succeeds, `wait` exits 11, and
///   every process the turn recorded has exited.
pub async fn steer_and_cancel(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    gate: &Gate,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
    steering: Steering,
) -> Result<()> {
    match steering {
        Steering::Takes => {
            let id = agentmux
                .start(checkout, &[delegate, &[WORK]].concat())
                .await?;
            // Steered once the model is at work and the turn says it takes a steer.
            let deadline = Instant::now() + TURN_WAIT;
            loop {
                let status = agentmux.json(checkout, &["status", &id]).await?;
                let steerable = status.get("steerable").and_then(Value::as_bool);
                if endpoint.seen().contains(&Heard::Working) && steerable == Some(true) {
                    break;
                }
                verify_that!(Instant::now() < deadline, eq(true)).with_failure_message(|| {
                    format!("never steerable: {status} {:?}", endpoint.seen())
                })?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let steered = agentmux.run(checkout, &["steer", &id, STEER]).await?;
            verify_that!(steered.code, some(eq(0)))
                .with_failure_message(|| format!("steer: {steered:?}"))?;
            settled(agentmux, checkout, &id, 1, STEERED_ANSWER).await?;
            let status = agentmux.json(checkout, &["status", &id]).await?;
            verify_that!(status.get("turns").and_then(Value::as_u64), some(eq(1)))
                .with_failure_message(|| format!("status: {status}"))?;
            let seen = endpoint.seen();
            verify_that!(seen.last(), some(eq(&Heard::Steered)))
                .with_failure_message(|| format!("seen: {seen:?}"))?;
            verify_that!(
                seen.split_last().map(|(_, working)| working.to_vec()),
                some(each(eq(&Heard::Working)))
            )
            .with_failure_message(|| format!("seen: {seen:?}"))?;
            let result = agentmux.json(checkout, &["result", &id]).await?;
            verify_that!(answered(&result), some(contains_substring(STEER)))
                .with_failure_message(|| format!("result: {result}"))?;
            verify_that!(launched(agentmux, &id, "0001")?, some(eq(mode)))?;
        }
        Steering::Refuses => {
            let id = agentmux
                .start(checkout, &[delegate, &[HOLD]].concat())
                .await?;
            verify_that!(held(gate).await?, eq(true))
                .with_failure_message(|| format!("never held: {:?}", endpoint.seen()))?;
            let steered = agentmux.run(checkout, &["steer", &id, STEER]).await?;
            gate.release();
            verify_that!(steered.code, not(some(eq(0))))
                .with_failure_message(|| format!("steer: {steered:?}"))?;
            verify_that!(steered.stderr, contains_substring("cannot be steered"))
                .with_failure_message(|| format!("steer: {steered:?}"))?;
            settled(agentmux, checkout, &id, 1, HELD_ANSWER).await?;
            verify_that!(launched(agentmux, &id, "0001")?, some(eq(mode)))?;
        }
    }

    let id = agentmux
        .start(checkout, &[delegate, &[HOLD]].concat())
        .await?;
    let result = cancel_held(agentmux, gate, checkout, &id).await;
    gate.release();
    result?;
    verify_that!(launched(agentmux, &id, "0001")?, some(eq(mode)))
}

/// Continue a finished consultation, with `delegate` as its delegate arguments, in a fresh one on a
/// launch that runs as `mode`: `continue-fresh` starts a successor whose brief names a copy of the
/// old transcript, the model reads that copy with the CLI's own tool, which must give it the old
/// first answer, and answers; and each consultation's `status` names the other.
pub async fn continue_fresh(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
) -> Result<()> {
    let id = agentmux
        .start(checkout, &[delegate, &[FIRST]].concat())
        .await?;
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    let continued = agentmux
        .json(checkout, &["continue-fresh", &id, CONTINUE])
        .await?;
    let successor = continued
        .get("run_id")
        .and_then(Value::as_str)
        .or_fail()?
        .to_owned();
    verify_that!(successor, not(eq(&id)))?;
    settled(agentmux, checkout, &successor, 1, CONTINUED_ANSWER).await?;
    verify_that!(launched(agentmux, &successor, "0001")?, some(eq(mode)))?;
    // A fresh session, shown nothing of the old one, reads its own copy of the old transcript.
    let copies = std::fs::canonicalize(agentmux.run_dir(&successor)).or_fail()?;
    verify_that!(
        endpoint.seen(),
        elements_are![
            eq(&Heard::First),
            matches_pattern!(Heard::Reading {
                path: predicate(|path: &String| Path::new(path).starts_with(&copies)),
                remembered: eq(&false),
            }),
            eq(&Heard::Continued { read: true })
        ]
    )?;
    let old = agentmux.json(checkout, &["status", &id]).await?;
    verify_that!(
        old.get("continued_by").and_then(Value::as_str),
        some(eq(successor.as_str()))
    )
    .with_failure_message(|| format!("status: {old}"))?;
    let new = agentmux.json(checkout, &["status", &successor]).await?;
    verify_that!(
        new.get("continues").and_then(Value::as_str),
        some(eq(id.as_str()))
    )
    .with_failure_message(|| format!("status: {new}"))
}

/// Fork a finished consultation, with `delegate` as its delegate arguments, on a launch that runs
/// as `mode`, and ask the consultation something else at once: the fork's model is shown the first
/// answer, its spend is its own alone, and a follow-up of each consultation shows the model
/// nothing the other was asked since.
pub async fn fork(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
) -> Result<()> {
    let id = agentmux
        .start(checkout, &[delegate, &[FIRST]].concat())
        .await?;
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    let source = agentmux.json(checkout, &["status", &id]).await?;

    let fork = agentmux.json(checkout, &["fork", &id, SECOND]).await?;
    let fork = fork
        .get("run_id")
        .and_then(Value::as_str)
        .or_fail()?
        .to_owned();
    verify_that!(fork, not(eq(&id)))?;
    // Asked while the fork's CLI may still be reading the session this turn goes on with.
    let source_alone = "Asked of the source alone.";
    let question = format!("{SECOND} {source_alone}");
    agentmux
        .json(checkout, &["follow-up", &id, &question])
        .await?;
    settled(agentmux, checkout, &id, 2, SECOND_ANSWER).await?;
    settled(agentmux, checkout, &fork, 1, SECOND_ANSWER).await?;
    verify_that!(launched(agentmux, &fork, "0001")?, some(eq(mode)))?;
    let forked = agentmux.json(checkout, &["status", &fork]).await?;
    verify_that!(
        forked.pointer("/forked_from/run_id"),
        some(eq(&Value::from(id.as_str())))
    )
    .with_failure_message(|| format!("status: {forked}"))?;
    // The scripted model reports the same for every answer.
    verify_that!(forked.get("usage"), eq(source.get("usage")))
        .with_failure_message(|| format!("status: {forked}"))?;

    // Only a request in a session that has taken a second turn would hold the answer to one.
    verify_that!(endpoint.requests_with(SECOND_ANSWER), eq(0))?;
    // And only one in the source's would hold what that was asked since.
    let of_source = endpoint.requests_with(source_alone);
    verify_that!(of_source, gt(0))?;
    agentmux
        .json(checkout, &["follow-up", &fork, SECOND])
        .await?;
    settled(agentmux, checkout, &fork, 2, SECOND_ANSWER).await?;
    verify_that!(endpoint.requests_with(SECOND_ANSWER), gt(0))?;
    verify_that!(endpoint.requests_with(source_alone), eq(of_source))?;
    let remembered = matches_pattern!(Heard::Second {
        remembered: eq(&true),
        ..
    });
    verify_that!(
        endpoint.seen(),
        elements_are![eq(&Heard::First), &remembered, &remembered, &remembered]
    )
}

/// Begin a consultation with a session by its id, with `delegate` as the delegate arguments, while
/// that session's own CLI runs a turn: the model is shown the turn completed there and nothing of
/// the running one, which ends as it would have.
pub async fn fork_a_session_in_use(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    gate: &Gate,
    checkout: &Path,
    delegate: &[&str],
) -> Result<()> {
    // agentmux takes this session by its id alone, so whose it is makes no difference.
    let id = agentmux
        .start(checkout, &[delegate, &[FIRST]].concat())
        .await?;
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    let events = agentmux.run_dir(&id).join("turns/0001/events.jsonl");
    let events = std::fs::read_to_string(events).or_fail()?;
    let session = events
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|event| Some(event.get("thread_id")?.as_str()?.to_owned()))
        .or_fail()?;
    agentmux
        .run(checkout, &["follow-up", &id, "--wait", "0", HOLD])
        .await?;
    verify_that!(gate.arrived(Duration::from_secs(60)), eq(true))?;

    let from = ["--fork-session", &session, SECOND];
    let forked = agentmux
        .start(checkout, &[delegate, &from].concat())
        .await?;
    settled(agentmux, checkout, &forked, 1, SECOND_ANSWER).await?;
    let status = agentmux.json(checkout, &["status", &forked]).await?;
    verify_that!(
        status.pointer("/forked_from/session"),
        some(eq(&Value::from(session)))
    )
    .with_failure_message(|| format!("status: {status}"))?;
    verify_that!(
        endpoint.seen().last(),
        some(matches_pattern!(Heard::Second {
            remembered: eq(&true),
            ..
        }))
    )?;
    // The one request that holds the running turn's question is that turn's own.
    verify_that!(endpoint.requests_with(HOLD), eq(1))?;

    gate.release();
    settled(agentmux, checkout, &id, 2, HELD_ANSWER).await
}

/// A PNG, as the vendors' requests carry one.
const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEUlEQVR42mP4z8CAFTEMLQkAKP8/wc53yE8AAAAASUVORK5CYII=";

/// Ask with an image from outside the checkout, with `delegate` as the delegate arguments: the
/// model gets the image itself although the file is gone once `start` returns, the question names
/// it, and a follow-up with the arguments `then` still shows the model the first turn's.
pub async fn attach_an_image(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    checkout: &Path,
    delegate: &[&str],
    then: &[&str],
) -> Result<()> {
    let image = checkout.with_file_name("shot.png");
    std::fs::write(&image, STANDARD.decode(IMAGE).or_fail()?).or_fail()?;
    let attach = ["--attach", image.to_str().or_fail()?, FIRST];
    let id = agentmux
        .start(checkout, &[delegate, &attach].concat())
        .await?;
    std::fs::remove_file(&image).or_fail()?;
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    let shown = endpoint.requests_with(IMAGE);
    verify_that!(shown, gt(0))?;
    let transcript =
        std::fs::read_to_string(agentmux.run_dir(&id).join("transcript.md")).or_fail()?;
    verify_that!(
        transcript,
        contains_substring("Attached: `shot.png` (image/png, 74 bytes)")
    )?;

    let follow_up = ["follow-up", &id, SECOND];
    agentmux
        .json(checkout, &[&follow_up, then].concat())
        .await?;
    settled(agentmux, checkout, &id, 2, SECOND_ANSWER).await?;
    verify_that!(endpoint.requests_with(IMAGE), gt(shown))
}

/// What the parent of [`have_a_child_agent_work`] is asked, which its child's requests never hold.
pub const PARENT_QUESTION: &str = "PARENT QUESTION: have a child agent check the parser.";

/// What the parent asks its child agent.
pub const CHILD_TASK: &str = "CHILD TASK: check the parser.";

/// What the child agent hands back.
pub const CHILD_REPORT: &str = "CHILD REPORT: the parser drops no line.";

/// What the parent answers once it has the report.
pub const PARENT_ANSWER: &str = "PARENT ANSWER: the parser is fine.";

/// Ask [`PARENT_QUESTION`] with `delegate` as the delegate arguments, on a launch that runs as
/// `mode`, of a model that starts one child agent and waits for its report: the transcript must
/// show the child's task and its report, and the parent's answer as the only one.
pub async fn have_a_child_agent_work(
    agentmux: &Agentmux,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
) -> Result<()> {
    let id = agentmux
        .start(checkout, &[delegate, &[PARENT_QUESTION]].concat())
        .await?;
    settled(agentmux, checkout, &id, 1, PARENT_ANSWER).await?;
    verify_that!(launched(agentmux, &id, "0001")?, some(eq(mode)))?;
    let transcript =
        std::fs::read_to_string(agentmux.run_dir(&id).join("transcript.md")).or_fail()?;
    for note in [
        format!("> child agent 1 started: {CHILD_TASK}"),
        format!("> child agent 1 completed: {CHILD_REPORT}"),
    ] {
        verify_that!(transcript.matches(&note).count(), eq(1))
            .with_failure_message(|| format!("{note} in {transcript}"))?;
    }
    verify_that!(transcript.matches("### assistant").count(), eq(1))
        .with_failure_message(|| transcript.clone())
}

/// What a question queued and then withdrawn asks, which the model is never to see.
const WITHDRAWN: &str = "WITHDRAWN QUESTION: this must never reach the model.";

/// Queue follow-ups on turns held at the model, with `delegate` as their delegate arguments, on a
/// launch that runs as `mode`:
///
/// - one queued and one queued and withdrawn while the first turn runs: once the turn completes,
///   the first is the next turn and the withdrawn one never reaches the model;
/// - one queued while a turn runs that then fails: the queue holds it, and `resume-follow-up-queue`
///   makes it the next turn, in the failed turn's session.
pub async fn queue_follow_ups(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    gate: &Gate,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
) -> Result<()> {
    let id = agentmux
        .start(checkout, &[delegate, &[HOLD]].concat())
        .await?;
    let queued = queue_while_held(agentmux, gate, checkout, &id).await;
    gate.release();
    queued?;
    settled(agentmux, checkout, &id, 1, HELD_ANSWER).await?;
    dispatched(agentmux, checkout, &id, 2).await?;
    settled(agentmux, checkout, &id, 2, SECOND_ANSWER).await?;
    verify_that!(launched(agentmux, &id, "0002")?, some(eq(mode)))?;
    let status = agentmux.json(checkout, &["status", &id]).await?;
    verify_that!(status.get("turns").and_then(Value::as_u64), some(eq(2)))
        .with_failure_message(|| format!("status: {status}"))?;
    // An empty queue is left out of the status.
    verify_that!(
        status
            .pointer("/follow_up_queue/pending")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        eq(0)
    )
    .with_failure_message(|| format!("status: {status}"))?;
    verify_that!(
        endpoint.seen(),
        elements_are![
            eq(&Heard::Held),
            eq(&Heard::Second {
                remembered: true,
                worked: false
            })
        ]
    )?;

    let id = agentmux
        .start(checkout, &[delegate, &[FAIL]].concat())
        .await?;
    verify_that!(held(gate).await?, eq(true))
        .with_failure_message(|| format!("never held: {:?}", endpoint.seen()))?;
    let queued = agentmux
        .json(checkout, &["queue-follow-up", &id, SECOND])
        .await;
    gate.release();
    queued?;
    let failed = agentmux
        .run(checkout, &["wait", &id, "--turn", "1", "--timeout", "20s"])
        .await?;
    verify_that!(failed.code, some(eq(10))).with_failure_message(|| format!("wait: {failed:?}"))?;
    // The queue holds the follow-up for the failure, rather than dispatching it.
    let deadline = Instant::now() + TURN_WAIT;
    loop {
        let status = agentmux.json(checkout, &["status", &id]).await?;
        verify_that!(status.get("turns").and_then(Value::as_u64), some(eq(1)))
            .with_failure_message(|| format!("status: {status}"))?;
        if let Some(held) = status.pointer("/follow_up_queue/held") {
            verify_that!(held.as_str(), some(eq("turn 1 failed")))
                .with_failure_message(|| format!("status: {status}"))?;
            verify_that!(pending(&status), elements_are![eq(&SECOND)])
                .with_failure_message(|| format!("status: {status}"))?;
            break;
        }
        verify_that!(Instant::now() < deadline, eq(true))
            .with_failure_message(|| format!("the queue never held: {status}"))?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    agentmux
        .json(checkout, &["resume-follow-up-queue", &id])
        .await?;
    dispatched(agentmux, checkout, &id, 2).await?;
    settled(agentmux, checkout, &id, 2, SECOND_ANSWER).await?;
    verify_that!(launched(agentmux, &id, "0002")?, some(eq(mode)))?;
    let status = agentmux.json(checkout, &["status", &id]).await?;
    verify_that!(status.get("turns").and_then(Value::as_u64), some(eq(2)))
        .with_failure_message(|| format!("status: {status}"))?;
    verify_that!(pending(&status), is_empty())
        .with_failure_message(|| format!("status: {status}"))?;
    // The resumed turn ran in the failed one's session, shown its tool call; a CLI may retry the
    // failure before giving up.
    let seen = endpoint.seen();
    let failing = seen.get(2..).unwrap_or_default();
    verify_that!(failing.first(), some(eq(&Heard::Started)))
        .with_failure_message(|| format!("seen: {seen:?}"))?;
    verify_that!(
        failing.last(),
        some(matches_pattern!(Heard::Second {
            worked: eq(&true),
            ..
        }))
    )
    .with_failure_message(|| format!("seen: {seen:?}"))?;
    verify_that!(
        failing
            .get(1..failing.len().saturating_sub(1))
            .unwrap_or_default()
            .to_vec(),
        all!(not(is_empty()), each(eq(&Heard::Failed)))
    )
    .with_failure_message(|| format!("seen: {seen:?}"))
}

/// Kill the CLI in the middle of a turn, with `delegate` as its delegate arguments, after a tool
/// call and while it waits for the model: agentmux says the turn was interrupted and resumes it in
/// the same session, which still holds the question and the tool call.
pub async fn die_mid_turn(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    gate: &Gate,
    checkout: &Path,
    delegate: &[&str],
) -> Result<()> {
    let start = ["--auto-resume-delay", "200ms", "start"];
    let started = agentmux
        .json(checkout, &[&start, delegate, &[FAIL]].concat())
        .await?;
    let id = started.get("run_id").and_then(Value::as_str).or_fail()?;
    verify_that!(held(gate).await?, eq(true))
        .with_failure_message(|| format!("never held: {:?}", endpoint.seen()))?;
    tokio::time::sleep(SAVED_WITHIN).await;
    let killed = kill_cli(agentmux, id);
    gate.release();
    verify_that!(killed?, gt(0))?;

    dispatched(agentmux, checkout, id, 2).await?;
    settled(agentmux, checkout, id, 2, RESUMED_ANSWER).await?;
    let seen = endpoint.seen();
    verify_that!(seen.last(), some(eq(&Heard::Resumed { whole: true })))
        .with_failure_message(|| format!("seen: {seen:?}"))?;
    let status = agentmux.json(checkout, &["status", id]).await?;
    verify_that!(
        status.pointer("/earlier_failures/0/kind"),
        some(eq(&Value::from("interrupted")))
    )
    .with_failure_message(|| format!("status: {status}"))
}

/// Kill every process of the CLI that runs consultation `id`'s first turn, as the system would for
/// memory, but not the agentmux that drives it, and say how many.
fn kill_cli(agentmux: &Agentmux, id: &str) -> Result<usize> {
    let record = agentmux.run_dir(id).join("turns/0001/launch.json");
    let record: Value = serde_json::from_slice(&std::fs::read(record).or_fail()?).or_fail()?;
    let delegate = record
        .pointer("/launched/pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .map(Pid::from_u32)
        .or_fail()?;
    let system = System::new_all().or_fail()?;
    let of_the_turn = |mut pid: Pid| {
        while pid != delegate {
            pid = system.process(pid)?.parent()?;
        }
        Some(())
    };
    let killed = system
        .processes()
        .iter()
        .filter(|(pid, process)| {
            of_the_turn(**pid).is_some()
                && process.exe() != Some(Path::new(env!("CARGO_BIN_EXE_agentmux")))
        })
        .filter(|(_, process)| process.kill_with(Signal::Kill) == Some(true))
        .count();
    Ok(killed)
}

/// The questions the queue `status` reports holds pending; an empty queue is left out of it.
fn pending(status: &Value) -> Vec<&str> {
    status
        .pointer("/follow_up_queue/pending")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("question").and_then(Value::as_str))
        .collect()
}

/// Wait up to [`TURN_WAIT`] for consultation `id` to have `turns` turns, as the follow-up queue's
/// worker starts the next one once the last has settled.
async fn dispatched(agentmux: &Agentmux, checkout: &Path, id: &str, turns: u64) -> Result<()> {
    let deadline = Instant::now() + TURN_WAIT;
    loop {
        let status = agentmux.json(checkout, &["status", id]).await?;
        if status.get("turns").and_then(Value::as_u64) >= Some(turns) {
            return Ok(());
        }
        verify_that!(Instant::now() < deadline, eq(true))
            .with_failure_message(|| format!("turn {turns} never started: {status}"))?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Once consultation `id`'s turn is held at the model, queue [`SECOND`], and queue and withdraw
/// [`WITHDRAWN`].
async fn queue_while_held(
    agentmux: &Agentmux,
    gate: &Gate,
    checkout: &Path,
    id: &str,
) -> Result<()> {
    verify_that!(held(gate).await?, eq(true))
        .with_failure_message(|| "the turn to queue after never reached the model".to_owned())?;
    agentmux
        .json(checkout, &["queue-follow-up", id, SECOND])
        .await?;
    let withdrawn = agentmux
        .json(checkout, &["queue-follow-up", id, WITHDRAWN])
        .await?;
    let entry = withdrawn.get("id").and_then(Value::as_str).or_fail()?;
    agentmux
        .json(checkout, &["withdraw-follow-up", id, entry])
        .await?;
    let status = agentmux.json(checkout, &["status", id]).await?;
    let pending: Vec<&str> = status
        .pointer("/follow_up_queue/pending")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("question").and_then(Value::as_str))
        .collect();
    verify_that!(pending, elements_are![eq(&SECOND)])
        .with_failure_message(|| format!("status: {status}"))
}

/// The tools `agentmux mcp` offers, one for each command a consultation goes through.
const TOOLS: [&str; 17] = [
    "ask",
    "start",
    "status",
    "tail",
    "result",
    "wait",
    "follow_up",
    "fork",
    "continue_fresh",
    "steer",
    "queue_follow_up",
    "withdraw_follow_up",
    "resume_follow_up_queue",
    "cancel",
    "list",
    "models",
    "quota",
];

/// Run a consultation through `agentmux mcp` as an MCP host does, with `delegate`'s arguments as
/// its `start` parameters, on a launch that runs as `mode`: the server offers every tool, and
/// `start`, `wait`, `follow_up`, `wait` again and `result` carry the consultation through two turns,
/// the second shown the first's answer.
pub async fn over_mcp(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    checkout: &Path,
    delegate: &[&str],
    mode: &str,
) -> Result<()> {
    let mcp = Mcp::start(agentmux, checkout).await?;
    let tools = mcp.tools().await?;
    for tool in TOOLS {
        verify_that!(tools, contains(eq(tool)))?;
    }
    let mut arguments = start_arguments(delegate)?;
    arguments.insert("question".to_owned(), FIRST.into());
    arguments.insert("cwd".to_owned(), checkout.to_string_lossy().as_ref().into());
    let started = mcp.call("start", Value::Object(arguments)).await?;
    let id = started
        .lines()
        .find_map(|line| line.strip_prefix("run_id:"))
        .map(str::trim)
        .or_fail()?
        .to_owned();
    let waited = mcp
        .call("wait", serde_json::json!({"run_id": id, "turn": 1}))
        .await?;
    verify_that!(waited, contains_substring(FIRST_ANSWER))?;
    mcp.call(
        "follow_up",
        serde_json::json!({"run_id": id, "question": SECOND, "wait_seconds": 0}),
    )
    .await?;
    let waited = mcp
        .call("wait", serde_json::json!({"run_id": id, "turn": 2}))
        .await?;
    verify_that!(waited, contains_substring(SECOND_ANSWER))?;
    let result = mcp
        .call("result", serde_json::json!({"run_id": id}))
        .await?;
    verify_that!(
        result,
        all!(
            contains_substring(FIRST_ANSWER),
            contains_substring(SECOND_ANSWER)
        )
    )?;
    mcp.close().await?;
    for turn in ["0001", "0002"] {
        verify_that!(launched(agentmux, &id, turn)?, some(eq(mode)))
            .with_failure_message(|| format!("turn {turn}"))?;
    }
    verify_that!(
        endpoint.seen(),
        elements_are![
            eq(&Heard::First),
            eq(&Heard::Second {
                remembered: true,
                worked: false
            })
        ]
    )
}

/// Chat with a delegate in `agentmux chat`, run with `args` in a terminal of its own, on a launch
/// that runs as `mode`: the question and a follow-up typed into it are answered on its screen, as
/// turns of one consultation whose second is shown the first's answer, and Ctrl-C leaves it.
#[cfg(feature = "chat")]
pub async fn chat(
    agentmux: &Agentmux,
    endpoint: &Endpoint<Heard>,
    checkout: &Path,
    args: &[&str],
    mode: &str,
) -> Result<()> {
    use super::terminal::{Program, Terminal};

    let terminal = Terminal::agentmux(agentmux, checkout, args)?;
    terminal.shows("Ready").await?;
    terminal.enter(FIRST)?;
    terminal.shows(FIRST_ANSWER).await?;
    let listed = agentmux.json(checkout, &["list"]).await?;
    let id = listed
        .pointer("/0/run_id")
        .and_then(Value::as_str)
        .or_fail()?
        .to_owned();
    settled(agentmux, checkout, &id, 1, FIRST_ANSWER).await?;
    terminal.enter(SECOND)?;
    terminal.shows(SECOND_ANSWER).await?;
    settled(agentmux, checkout, &id, 2, SECOND_ANSWER).await?;
    terminal.keys(&["C-c"])?;
    let deadline = Instant::now() + TURN_WAIT;
    // tmux 3.4 can report the pane dead before it has collected its process's status, and
    // only reaps it on a later `SIGCHLD`, which `reap` makes.
    let program = loop {
        let program = terminal.program()?;
        if !matches!(program, Program::Running | Program::Ended) {
            break program;
        }
        verify_that!(Instant::now() < deadline, eq(true)).with_failure_message(|| {
            indoc::formatdoc!(
                "
                    chat did not leave on Ctrl-C ({program:?}):
                    {}
                    {}",
                terminal.screen().unwrap_or_default(),
                terminal.processes()
            )
        })?;
        if program == Program::Ended {
            terminal.reap()?;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    verify_that!(program, eq(&Program::Exited(0))).with_failure_message(|| {
        indoc::formatdoc!(
            "
                chat left on Ctrl-C by exiting as it should not:
                {}",
            terminal.screen().unwrap_or_default()
        )
    })?;
    for turn in ["0001", "0002"] {
        verify_that!(launched(agentmux, &id, turn)?, some(eq(mode)))
            .with_failure_message(|| format!("turn {turn}"))?;
    }
    verify_that!(
        endpoint.seen(),
        elements_are![
            eq(&Heard::First),
            eq(&Heard::Second {
                remembered: true,
                worked: false
            })
        ]
    )
}

/// Cancel consultation `id` once its turn is held at the model, and check how it ended.
async fn cancel_held(agentmux: &Agentmux, gate: &Gate, checkout: &Path, id: &str) -> Result<()> {
    verify_that!(held(gate).await?, eq(true))
        .with_failure_message(|| "the turn to cancel never reached the model".to_owned())?;
    // Everything the turn runs, the vendor CLI under a driver or supervisor included, while it
    // waits on the model.
    let turn = agentmux.run_dir(id).join("turns").join("0001");
    let roots = recorded_processes(&turn)?;
    verify_that!(roots, not(is_empty()))
        .with_failure_message(|| format!("no process recorded in {}", turn.display()))?;
    let running = process_tree(&roots);

    let cancelled = agentmux.run(checkout, &["cancel", id]).await?;
    verify_that!(cancelled.code, some(eq(0)))
        .with_failure_message(|| format!("cancel: {cancelled:?}"))?;
    let waited = agentmux
        .run(checkout, &["wait", id, "--turn", "1", "--timeout", "20s"])
        .await?;
    verify_that!(waited.code, some(eq(11))).with_failure_message(|| format!("wait: {waited:?}"))?;
    let status = agentmux.json(checkout, &["status", id]).await?;
    verify_that!(state(&status), some(eq("cancelled")))
        .with_failure_message(|| format!("status: {status}"))?;
    let deadline = Instant::now() + EXIT_GRACE;
    loop {
        let alive: Vec<_> = running
            .iter()
            .filter(|&&(pid, started)| is_running(pid, started))
            .collect();
        if alive.is_empty() {
            return Ok(());
        }
        verify_that!(Instant::now() < deadline, eq(true))
            .with_failure_message(|| format!("still running after cancel: {alive:?}"))?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait up to [`TURN_WAIT`] for a request `gate` holds, and say whether one arrived.
async fn held(gate: &Gate) -> Result<bool> {
    let gate = gate.clone();
    tokio::task::spawn_blocking(move || gate.arrived(TURN_WAIT))
        .await
        .or_fail()
}

/// Every process a turn's records in `turn` name, as its pid and start time, wherever they name
/// one: the delegate, its supervisor or driver, and what a driver launched.
fn recorded_processes(turn: &Path) -> Result<Vec<(u32, u64)>> {
    fn collect(value: &Value, found: &mut Vec<(u32, u64)>) {
        match value {
            Value::Object(fields) => {
                let pid = fields.get("pid").and_then(Value::as_u64);
                let started = fields.get("started").and_then(Value::as_u64);
                if let (Some(pid), Some(started)) = (pid, started)
                    && let Ok(pid) = u32::try_from(pid)
                {
                    found.push((pid, started));
                }
                fields.values().for_each(|value| collect(value, found));
            }
            Value::Array(values) => values.iter().for_each(|value| collect(value, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(turn).or_fail()?.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
            && let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
        {
            collect(&value, &mut found);
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// The processes `roots` name, by pid and start time, and every process running under them.
fn process_tree(roots: &[(u32, u64)]) -> Vec<(u32, u64)> {
    let Ok(mut system) = sysinfo::System::new() else {
        return roots.to_vec();
    };
    system.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let mut tree: Vec<(u32, u64)> = roots
        .iter()
        .copied()
        .filter(|&(pid, started)| {
            system
                .process(sysinfo::Pid::from_u32(pid))
                .is_some_and(|process| process.start_time() == started)
        })
        .collect();
    let mut next = 0;
    while let Some(&(parent, _)) = tree.get(next) {
        let parent = sysinfo::Pid::from_u32(parent);
        let children: Vec<(u32, u64)> = system
            .processes()
            .iter()
            // Threads are listed as tasks of their process, and are not processes of their own.
            .filter(|(_, process)| {
                process.parent() == Some(parent) && process.thread_kind().is_none()
            })
            .map(|(pid, process)| (pid.as_u32(), process.start_time()))
            .collect();
        tree.extend(children);
        next += 1;
    }
    tree
}

/// Whether the process `pid` that started at `started` is still running, rather than gone, exited
/// and not yet waited for, or another process that took its pid.
fn is_running(pid: u32, started: u64) -> bool {
    let pid = sysinfo::Pid::from_u32(pid);
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some_and(|process| {
        process.start_time() == started
            && !matches!(
                process.status(),
                sysinfo::ProcessStatus::Zombie | sysinfo::ProcessStatus::Dead
            )
    })
}
