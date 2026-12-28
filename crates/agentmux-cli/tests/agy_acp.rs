//! Antigravity's overlapping prompts through the real driver and steer mailbox.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use agentmux::delegate::{AccountChoice, Delegate, ModelId, Permissions, SandboxMode};
use agentmux::driver::mailbox::{QuestionAnswer, QuestionReply};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunId, RunStore, StartRequest};
use agentmux::transcript::{FailureKind, Outcome};
use googletest::prelude::*;
use indoc::indoc;

const AGY: &str = indoc! {r#"
    #!/bin/sh
    case "$1" in --version) echo 1.5.22; exit 0;; esac
    [ "$1" = acp ] || exit 2
    [ "$2" = --gemini-dir ] || exit 2
    grep -q '"write_file(\*)"' "$3/antigravity-cli/settings.json" || exit 2

    id_from() {
      printf '%s\n' "$1" | sed -n 's/.*"id":\([^,}]*\).*/\1/p'
    }

    reply() {
      printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$(id_from "$1")" "$2"
    }

    update() {
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"2f1c6e0a-7d4b-4e1a-9c3f-5b8a0d2e6f71","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$1"
    }

    result='{"stopReason":"end_turn"}'
    options='[{"id":"model","name":"Model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Neon"}]}]'
    logdir="$3/antigravity-cli/brain/2f1c6e0a-7d4b-4e1a-9c3f-5b8a0d2e6f71/.system_generated/logs"
    mkdir -p "$logdir"
    printf '%s\n' '{"type":"ERROR_MESSAGE","step_index":1,"error":"An earlier turn failed."}' > "$logdir/transcript.jsonl"
    IFS= read -r line && reply "$line" '{"protocolVersion":1,"agentCapabilities":{}}'
    IFS= read -r line && reply "$line" "{\"sessionId\":\"2f1c6e0a-7d4b-4e1a-9c3f-5b8a0d2e6f71\",\"configOptions\":$options}"
    IFS= read -r line && reply "$line" "{\"configOptions\":$options}"
    IFS= read -r original
    case "$original" in
      *"trial with native evidence and RPC error"*)
        printf '%s\n' '{"type":"ERROR_MESSAGE","step_index":2,"error":"Individual quota reached. Resets in 1h2m3s."}' >> "$logdir/transcript.jsonl"
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"internal error"}}\n' "$(id_from "$original")"
        exit 0
        ;;
      *"trial with native evidence"*)
        printf '%s\n' '{"type":"ERROR_MESSAGE","step_index":2,"error":"Individual quota reached. Resets in 1h2m3s."}' >> "$logdir/transcript.jsonl"
        reply "$original" "$result"
        exit 0
        ;;
      *"trial with wire warning"*)
        update '⚠ RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h2m3s.'
        reply "$original" "$result"
        exit 0
        ;;
      *"trial with output after cancel"*)
        update 'Working'
        IFS= read -r steer
        : > "$HOME/steer-received"
        IFS= read -r cancel
        reply "$original" '{"stopReason":"cancelled","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}'
        update 'Late words'
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"2f1c6e0a-7d4b-4e1a-9c3f-5b8a0d2e6f71","update":{"sessionUpdate":"tool_call_update","toolCallId":"late","status":"failed","title":"Late tool"}}}\n'
        reply "$steer" '{"stopReason":"end_turn","usage":{"inputTokens":7,"outputTokens":1,"totalTokens":8}}'
        while IFS= read -r line; do :; done
        exit 0
        ;;
      *"trial with a cancelled replacement"*)
        update 'Working'
        IFS= read -r steer
        : > "$HOME/steer-received"
        IFS= read -r cancel
        reply "$original" '{"stopReason":"cancelled","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}'
        reply "$steer" '{"stopReason":"cancelled","usage":{"inputTokens":7,"outputTokens":1,"totalTokens":8}}'
        while IFS= read -r line; do :; done
        exit 0
        ;;
      *"trial with a warned original"*)
        update 'Working'
        IFS= read -r steer
        update '\n⚠ Verification Required\n'
        reply "$original" "$result"
        update 'Changed direction'
        reply "$steer" "$result"
        exit 0
        ;;
      *"trial with a warned replacement"*)
        update 'Working'
        IFS= read -r steer
        reply "$original" "$result"
        update '\n⚠ Verification Required\n'
        reply "$steer" "$result"
        exit 0
        ;;
      *"trial with a question"*)
        session='"sessionId":"2f1c6e0a-7d4b-4e1a-9c3f-5b8a0d2e6f71"'
        tool() {
          printf '{"jsonrpc":"2.0","method":"session/update","params":{%s,"update":{"sessionUpdate":"%s","toolCallId":"ask","title":"Run ask_question","status":"%s"}}}\n' "$session" "$1" "$2"
        }
        tool tool_call in_progress
        printf '{"jsonrpc":"2.0","id":77,"method":"elicitation/create","params":{%s,"toolCallId":"ask","mode":"form","message":"The agent has a question.","requestedSchema":{"type":"object","properties":{"q1":{"type":"string","title":"Which direction?","oneOf":[{"const":"1","title":"Left"},{"const":"2","title":"Right"}]},"q1_other":{"type":"string","title":"Other"}}}}}\n' "$session"
        IFS= read -r answer
        printf '%s\n' "$answer" > "$HOME/answer"
        case "$original" in *"whose tool goes on"*) while IFS= read -r line; do case "$line" in *session/cancel*) break;; esac; done;; esac
        tool tool_call_update completed
        update 'Thanks'
        reply "$original" "$result"
        exit 0
        ;;
      *"trial with reversed responses"*)
        update 'Working'
        IFS= read -r steer
        update '\n⚠ Verification Required\n'
        reply "$steer" '{"stopReason":"end_turn","usage":{"inputTokens":7,"outputTokens":1,"totalTokens":8}}'
        reply "$original" '{"stopReason":"cancelled","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}'
        exit 0
        ;;
    esac
    update 'Working'
    IFS= read -r refused
    reply "$refused" '{"stopReason":"refusal","usage":{"inputTokens":1,"outputTokens":0,"totalTokens":1}}'
    IFS= read -r rejected
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"waiting for an answer"}}\n' "$(id_from "$rejected")"
    IFS= read -r steer
    reply "$original" '{"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"cachedReadTokens":11,"totalTokens":16}}'
    update 'Changed direction'
    reply "$steer" '{"stopReason":"end_turn","usage":{"inputTokens":7,"outputTokens":1,"cachedReadTokens":13,"totalTokens":21}}'
    while IFS= read -r line; do :; done
    "#};

/// An agy that finds no login: agy 1.6.4 then refuses to open a session.
const AGY_WITHOUT_A_LOGIN: &str = indoc! {r#"
    #!/bin/sh
    case "$1" in --version) echo 1.6.4; exit 0;; esac
    answer() {
      IFS= read -r line
      printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')" "$1"
    }
    answer '"result":{"protocolVersion":1,"agentCapabilities":{}}'
    answer '"error":{"code":-32000,"message":"Authentication required"}'
    while IFS= read -r line; do :; done
    "#};

struct TestRun {
    root: tempfile::TempDir,
    store: RunStore,
    id: RunId,
}

fn start(question: &str) -> Result<TestRun> {
    start_on(AGY, question)
}

/// Ask `question` of the `agy` that `script` is.
fn start_on(script: &str, question: &str) -> Result<TestRun> {
    let root = tempfile::tempdir().or_fail()?;
    let home = root.path().join("home");
    let project = root.path().join("project");
    std::fs::create_dir(&home).or_fail()?;
    std::fs::create_dir(&project).or_fail()?;
    let agy = root.path().join("agy");
    std::fs::write(&agy, script).or_fail()?;
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    let env = BTreeMap::from([
        (
            "PATH".to_owned(),
            format!("{}:/usr/bin:/bin", root.path().display()),
        ),
        ("HOME".to_owned(), home.display().to_string()),
    ]);
    let store = RunStore::open(
        root.path().join("store"),
        Arc::new(ProcessLauncher::new()),
        env,
    )
    .or_fail()?
    .with_driver(env!("CARGO_BIN_EXE_agentmux"));
    let run = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse("gemini-4-neon").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Agy {
                sandbox: SandboxMode::ReadOnly,
            },
        },
        question: question.to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: project,
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    Ok(TestRun {
        root,
        store,
        id: run.run_id,
    })
}

#[gtest]
#[tokio::test]
async fn rejected_steer_leaves_the_original_open_and_accepted_steer_keeps_it_open() -> Result<()> {
    let run = start("Start the review")?;
    let TestRun { store, id, .. } = &run;
    let exercise = async {
        while !store.status(id)?.steerable {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let refused = store.steer(id, "Refused instruction").await;
        assert_that!(
            refused.map_err(|error| error.to_string()),
            err(contains_substring("agy refused the replacement prompt"))
        );
        let rejected = store.steer(id, "Rejected instruction").await;
        assert_that!(
            rejected.map_err(|error| error.to_string()),
            err(contains_substring("waiting for an answer"))
        );
        assert_that!(store.status(id)?.steerable, eq(true));
        store.steer(id, "Change direction").await?;
        let settled = store
            .wait_for_settlement(&store.pin_turn(id, Some(1))?)
            .await?;
        assert_that!(
            settled.outcome(),
            matches_pattern!(Outcome::Completed {
                usage: matches_pattern!(agentmux::transcript::Usage {
                    input_tokens: eq(&Some(11)),
                    output_tokens: eq(&Some(3)),
                    cached_input_tokens: eq(&Some(24)),
                    ..
                }),
                ..
            })
        );
        assert_that!(store.status(id)?.usage.input_tokens, some(eq(35)));
        let transcript = store.page(id, 0, usize::MAX)?.text;
        assert_that!(transcript, contains_substring("### user (steer)"));
        assert_that!(transcript, contains_substring("Changed direction"));
        assert_that!(transcript, not(contains_substring("Rejected instruction")));
        assert_that!(transcript, not(contains_substring("Refused instruction")));
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(12), exercise).await {
        Ok(result) => result,
        Err(error) => {
            store.cancel(id).await?;
            Err(error).or_fail()
        }
    }
}

/// The replacement's result is the turn's, whichever prompt answers first, and a warning agy gave
/// while both ran, which can be the first prompt's, does not fail it.
#[gtest]
#[tokio::test]
async fn the_replacement_sets_the_outcome_in_either_response_order() -> Result<()> {
    let run = start("trial with reversed responses")?;
    let TestRun { store, id, .. } = &run;
    let exercise = async {
        while !store.status(id)?.steerable {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        store.steer(id, "Change direction").await?;
        let settled = store
            .wait_for_settlement(&store.pin_turn(id, Some(1))?)
            .await?;
        assert_that!(
            settled.outcome(),
            matches_pattern!(Outcome::Completed {
                usage: matches_pattern!(agentmux::transcript::Usage {
                    input_tokens: eq(&Some(10)),
                    output_tokens: eq(&Some(3)),
                    ..
                }),
                ..
            })
        );
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(8), exercise).await {
        Ok(result) => result,
        Err(error) => {
            store.cancel(id).await?;
            Err(error).or_fail()
        }
    }
}

/// Start a turn whose agy asks "Which direction?", and wait for the question's reply target.
async fn start_asking(question: &str) -> Result<(TestRun, String)> {
    let run = start(question)?;
    for _ in 0..400 {
        let status = run.store.status(&run.id)?;
        let target = status
            .delegate_questions
            .first()
            .and_then(|asked| asked.question.reply_to.clone());
        if let Some(target) = target {
            return Ok((run, target));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    run.store.cancel(&run.id).await?;
    Err("agy's question never showed a reply target").or_fail()
}

/// What agy was sent as the answer to its question.
fn answer_agy_got(run: &TestRun) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(run.root.path().join("home/answer")).or_fail()?;
    let response: serde_json::Value = serde_json::from_str(&text).or_fail()?;
    response.get("result").cloned().or_fail()
}

fn text(answer: &str) -> Vec<QuestionAnswer> {
    vec![QuestionAnswer::Text(answer.to_owned())]
}

/// A caller answers agy's question, or declines it, while the turn runs: agy gets the option's id
/// or the caller's own words where it takes them, the transcript shows the question and the
/// answer, and the turn goes on.
#[gtest]
#[tokio::test]
async fn a_question_is_answered_while_the_turn_runs() -> Result<()> {
    for (answers, sent, shown) in [
        (
            Some(text("Right")),
            serde_json::json!({"action": "accept", "content": {"q1": "2"}}),
            r#"["Right"]"#,
        ),
        (
            Some(text("Straight on")),
            serde_json::json!({"action": "accept", "content": {"q1_other": "Straight on"}}),
            r#"["Straight on"]"#,
        ),
        (None, serde_json::json!({"action": "decline"}), "declined"),
    ] {
        let (run, reply_to) = start_asking("trial with a question").await?;
        let TestRun { store, id, .. } = &run;

        // One that does not fit the question is refused, and leaves it waiting.
        let unfit = QuestionReply {
            reply_to: reply_to.clone(),
            answers: Some(Vec::new()),
        };
        assert_that!(
            store.answer_question(id, unfit).await,
            err(displays_as(contains_substring(
                "one answer of the requested type"
            )))
        );

        let reply = QuestionReply { reply_to, answers };
        store.answer_question(id, reply.clone()).await?;
        let settled = tokio::time::timeout(
            Duration::from_secs(8),
            store.wait_for_settlement(&store.pin_turn(id, Some(1))?),
        )
        .await
        .or_fail()??;
        assert_that!(
            settled.outcome(),
            matches_pattern!(Outcome::Completed { .. })
        );
        assert_that!(answer_agy_got(&run)?, eq(&sent));

        let transcript = store.page(id, 0, usize::MAX)?.text;
        assert_that!(
            transcript,
            all!(
                contains_substring("Which direction?"),
                contains_substring("Left")
            )
        );
        assert_that!(
            transcript,
            contains_substring(format!("Answer to delegate question: {shown}"))
        );
        // Answered once, the question takes no more.
        assert_that!(store.answer_question(id, reply).await, err(anything()));
    }
    Ok(())
}

/// Once answered or declined, a question's target is gone, though agy's tool call goes on, and a
/// turn cancelled with a question open cancels the question, so agy is not left waiting on it.
#[gtest]
#[tokio::test]
async fn a_question_closes_with_its_answer_or_its_turn() -> Result<()> {
    for answers in [Some(text("Left")), None] {
        let (run, reply_to) = start_asking("trial with a question whose tool goes on").await?;
        let reply = QuestionReply { reply_to, answers };
        let status = run.store.answer_question(&run.id, reply.clone()).await?;
        assert_that!(
            status
                .delegate_questions
                .first()
                .or_fail()?
                .question
                .reply_to,
            none()
        );
        assert_that!(
            run.store.answer_question(&run.id, reply).await,
            err(displays_as(contains_substring("1:77")))
        );
        run.store.cancel(&run.id).await?;
    }

    let (run, _) = start_asking("trial with a question").await?;
    run.store.cancel(&run.id).await?;
    assert_that!(
        answer_agy_got(&run)?,
        eq(&serde_json::json!({"action": "cancel"}))
    );
    Ok(())
}

/// agy's own error, sent as a message, fails a steered turn when it answers the steer, though the
/// steer is recorded after it, and not when it ended the prompt the steer replaced.
#[gtest]
#[tokio::test]
async fn a_warning_fails_a_steered_turn_only_as_the_steers_answer() -> Result<()> {
    for (question, failed) in [
        ("trial with a warned original", false),
        ("trial with a warned replacement", true),
    ] {
        let run = start(question)?;
        let TestRun { store, id, .. } = &run;
        let exercise = async {
            while !store.status(id)?.steerable {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            store.steer(id, "Change direction").await?;
            store
                .wait_for_settlement(&store.pin_turn(id, Some(1))?)
                .await
        };
        let settled = match tokio::time::timeout(Duration::from_secs(8), exercise).await {
            Ok(settled) => settled?,
            Err(error) => {
                store.cancel(id).await?;
                return Err(error).or_fail();
            }
        };
        if failed {
            expect_that!(
                settled.outcome(),
                matches_pattern!(Outcome::Failed {
                    detail: contains_substring("Verification Required"),
                    ..
                })
            );
        } else {
            expect_that!(
                settled.outcome(),
                matches_pattern!(Outcome::Completed { .. })
            );
        }
    }
    Ok(())
}

/// A turn cancelled with a steer in flight keeps what agy sends while it stops: the replacement's
/// output and tool activity after the original prompt has answered, the steer it took, and both
/// prompts' usage; and it ends cancelled even though the replacement answers that it completed.
#[gtest]
#[tokio::test]
async fn a_cancelled_turn_keeps_what_agy_sends_while_it_stops() -> Result<()> {
    let run = start("trial with output after cancel")?;
    let TestRun { root, store, id } = &run;
    let received = root.path().join("home/steer-received");
    let exercise = async {
        while !store.status(id)?.steerable {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cancel = async {
            while !received.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            store.cancel(id).await
        };
        let (steered, cancelled) = tokio::join!(store.steer(id, "Change direction"), cancel);
        steered?;
        cancelled?;
        let settled = store
            .wait_for_settlement(&store.pin_turn(id, Some(1))?)
            .await?;
        assert_that!(settled.outcome(), matches_pattern!(Outcome::Cancelled));
        let transcript = store.page(id, 0, usize::MAX)?.text;
        assert_that!(transcript, contains_substring("### user (steer)"));
        assert_that!(transcript, contains_substring("Late words"));
        assert_that!(
            transcript,
            contains_substring("agy reported a failed tool call: Late tool")
        );
        assert_that!(store.status(id)?.usage.input_tokens, some(eq(10)));
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(12), exercise).await {
        Ok(result) => result,
        Err(error) => {
            store.cancel(id).await?;
            Err(error).or_fail()
        }
    }
}

/// A steer whose replacement prompt agy cancels with the turn, before it shows any work, is
/// unconfirmed rather than refused: agy may have taken it. Both prompts' usage is kept.
#[gtest]
#[tokio::test]
async fn a_steer_cancelled_with_its_turn_is_unconfirmed() -> Result<()> {
    let run = start("trial with a cancelled replacement")?;
    let TestRun { root, store, id } = &run;
    let received = root.path().join("home/steer-received");
    let exercise = async {
        while !store.status(id)?.steerable {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cancel = async {
            while !received.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            store.cancel(id).await
        };
        let (steered, cancelled) = tokio::join!(store.steer(id, "Change direction"), cancel);
        cancelled?;
        assert_that!(
            steered.map_err(|error| error.to_string()),
            err(all!(
                contains_substring("agy cancelled the replacement prompt"),
                contains_substring("Do not send it again blindly")
            ))
        );
        assert_that!(
            store.status(id)?.outcome,
            matches_pattern!(Outcome::Cancelled)
        );
        assert_that!(store.status(id)?.usage.input_tokens, some(eq(10)));
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(12), exercise).await {
        Ok(result) => result,
        Err(error) => {
            store.cancel(id).await?;
            Err(error).or_fail()
        }
    }
}

/// Only a native error recorded during this turn can schedule recovery from a quota stop.
#[gtest]
#[tokio::test]
async fn quota_errors_fail_the_turn_and_only_native_evidence_sets_the_reset() -> Result<()> {
    for (question, kind, reset_known) in [
        ("trial with wire warning", FailureKind::Unclassified, false),
        ("trial with native evidence", FailureKind::RateLimited, true),
        (
            "trial with native evidence and RPC error",
            FailureKind::RateLimited,
            true,
        ),
    ] {
        let run = start(question)?;
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            run.store
                .wait_for_settlement(&run.store.pin_turn(&run.id, Some(1))?),
        )
        .await;
        let settled = match result {
            Ok(settled) => settled?,
            Err(error) => {
                run.store.cancel(&run.id).await?;
                return Err(error).or_fail();
            }
        };
        assert_that!(
            settled.outcome(),
            matches_pattern!(Outcome::Failed {
                kind: eq(&kind),
                detail: contains_substring("Individual quota reached"),
            }),
            "{question}"
        );
        assert_that!(
            run.store.status(&run.id)?.usage_window.is_some(),
            eq(reset_known)
        );
    }
    Ok(())
}

/// An agy that finds no login fails the turn with how to sign in, before its own words.
#[gtest]
#[tokio::test]
async fn an_agy_without_a_login_says_how_to_sign_in() -> Result<()> {
    let run = start_on(AGY_WITHOUT_A_LOGIN, "a trial")?;
    let turn = run.store.pin_turn(&run.id, Some(1))?;
    let settled =
        tokio::time::timeout(Duration::from_secs(8), run.store.wait_for_settlement(&turn)).await;
    if settled.is_err() {
        run.store.cancel(&run.id).await?;
    }
    assert_that!(
        settled.or_fail()??.outcome(),
        matches_pattern!(Outcome::Failed {
            detail: all![
                contains_substring("run `agy` once in a terminal to sign in"),
                ends_with("— Authentication required")
            ],
            ..
        })
    );
    Ok(())
}
