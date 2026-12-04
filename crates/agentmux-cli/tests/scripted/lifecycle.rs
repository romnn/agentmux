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
///   must show the model its first answer, each turn run as `mode`, the launch its
///   `invocation.json` records;
/// - `status`, `tail`, `result` and `list` of the finished consultation;
/// - `ask` for another one;
/// - `prune` of the first, which leaves nothing of it behind.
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
    agentmux
        .json(checkout, &["wait", &id, "--turn", "1", "--timeout", "20s"])
        .await?;
    let followed = agentmux
        .json(checkout, &["follow-up", &id, SECOND, "--wait", "20"])
        .await?;
    agentmux
        .json(checkout, &["wait", &id, "--turn", "2", "--timeout", "20s"])
        .await?;
    verify_that!(followed.to_string(), contains_substring(SECOND_ANSWER))
        .with_failure_message(|| "follow-up".to_owned())?;
    for turn in ["0001", "0002"] {
        verify_that!(launched(agentmux, &id, turn)?, some(eq(mode)))
            .with_failure_message(|| format!("turn {turn}"))?;
    }

    let status = agentmux.json(checkout, &["status", &id]).await?;
    verify_that!(
        status.pointer("/outcome/state").and_then(Value::as_str),
        some(eq("completed"))
    )
    .with_failure_message(|| format!("status: {status}"))?;
    verify_that!(status.get("turns").and_then(Value::as_u64), some(eq(2)))
        .with_failure_message(|| format!("status: {status}"))?;
    let tail = agentmux.json(checkout, &["tail", &id]).await?;
    let tailed = tail.get("text").and_then(Value::as_str).unwrap_or_default();
    verify_that!(tailed, contains_substring(FIRST_ANSWER))
        .with_failure_message(|| format!("tail: {tail}"))?;
    verify_that!(tailed, contains_substring(SECOND_ANSWER))
        .with_failure_message(|| format!("tail: {tail}"))?;
    let result = agentmux.json(checkout, &["result", &id]).await?;
    verify_that!(result.to_string(), contains_substring(SECOND_ANSWER))
        .with_failure_message(|| "result".to_owned())?;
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
    verify_that!(asked.to_string(), contains_substring(FIRST_ANSWER))
        .with_failure_message(|| format!("ask: {asked}"))?;
    let asked_id = asked.get("run_id").and_then(Value::as_str).or_fail()?;
    verify_that!(launched(agentmux, asked_id, "0001")?, some(eq(mode)))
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
    verify_that!(agentmux.run_dir(&id)?.exists(), eq(false))
        .with_failure_message(|| "prune left the run".to_owned())?;
    Ok(())
}

/// The launch turn `turn` of consultation `id` ran as, which its `invocation.json` records.
fn launched(agentmux: &Agentmux, id: &str, turn: &str) -> Result<Option<String>> {
    let invocation: Value = serde_json::from_str(
        &std::fs::read_to_string(
            agentmux
                .run_dir(id)?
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
