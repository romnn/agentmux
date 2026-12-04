//! The commands a consultation goes through, run through the `agentmux` binary against a real CLI
//! that a scripted endpoint answers, the same way for every harness.

use std::path::Path;

use googletest::prelude::*;
use serde_json::Value;

use super::Endpoint;
use super::cli::Agentmux;
use super::conversation::{FIRST, FIRST_ANSWER, Heard, SECOND, SECOND_ANSWER};

/// Run one consultation through the commands of its life, with `delegate` as its delegate
/// arguments, and check each against what the endpoint heard and what the run store kept:
///
/// - `start` and `wait` for the first turn, `follow-up` and `wait` for the second, whose request
///   must show the model its first answer, then `wait --turn 1` again, which must report the
///   first turn and not the newest; each turn must run as `mode`, the launch its
///   `invocation.json` records;
/// - `status`, `tail`, `result` and `list` of the finished consultation;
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
            eq(&Heard::Second { remembered: true }),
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
