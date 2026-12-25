//! The pi driver against a scripted pi: no pi, no model.
//!
//! Each test answers the driver's commands with a script on a thread of its own, connected to the
//! driver by OS pipes, runs the driver on another thread as the `pi-rpc` subcommand would, and
//! acts on the running turn from outside through the files the run store uses.
//! The happy path is the recorded capture's, which the conformance suite and the fold tests read;
//! these are the races and refusals no real run reproduces on demand.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::sync::mpsc::channel;
use std::time::Duration;

use agentmux::delegate::{Billing, Effort, ModelId, SessionRef, Vendor};
use agentmux::driver::mailbox::{Mailbox, QuestionAnswer, QuestionReply, SteerReply, SteerRequest};
use agentmux::driver::{DriverOutcome, DriverTimeouts};
use agentmux::stream::{self, Fold};
use agentmux::transcript::{FailureKind, Outcome};
use agentmux::vendor::pi::driver::{PiPlan, PiSession, drive_with};
use googletest::prelude::*;
use serde_json::{Value, json};

/// The session the scripted pi runs.
const SESSION: &str = "01a222df-e34a-76d1-9e3f-380c59ae8f6d";

/// A reply that makes the scripted pi close its output, as a pi that dies does.
const HANG_UP: &str = "hang up";

/// What a script writes back for one command it received.
type Script = Box<dyn FnMut(&Value) -> Vec<Value> + Send>;

/// One finished run of the driver.
struct DriverRun {
    outcome: DriverOutcome,
    /// The capture the driver wrote.
    capture: String,
    /// Every command pi received, in order.
    commands: Vec<Value>,
}

impl DriverRun {
    /// The `type` of every command pi received, in order.
    fn command_types(&self) -> Vec<String> {
        self.commands
            .iter()
            .filter_map(|command| command["type"].as_str().map(str::to_owned))
            .collect()
    }

    /// The capture's lines of `kind`.
    fn captured(&self, kind: &str) -> Vec<Value> {
        self.capture
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["type"] == kind)
            .collect()
    }
}

/// A plan for the model `ollama/qwen`, whose files live in `dir`.
fn plan(dir: &Path) -> Result<PiPlan> {
    Ok(PiPlan {
        program: "pi".to_owned(),
        args: Vec::new(),
        model: ModelId::parse("ollama/qwen").or_fail()?,
        effort: None,
        session: PiSession {
            file: dir.join("session.jsonl"),
            expect_id: None,
        },
        cwd: dir.to_path_buf(),
        billing: Billing::Subscription,
        turn_dir: dir.to_path_buf(),
    })
}

/// pi's answer to `command`, with `data`.
fn answer(command: &Value, data: &Value) -> Value {
    json!({
        "id": command["id"],
        "type": "response",
        "command": command["type"],
        "success": true,
        "data": data,
    })
}

/// pi's refusal of `command`.
fn refuse(command: &Value, error: &str) -> Value {
    json!({
        "id": command["id"],
        "type": "response",
        "command": command["type"],
        "success": false,
        "error": error,
    })
}

/// pi answering the setup with one model, `ollama/qwen`, at the thinking level `thinking`, and
/// starting the run that `prompt` asks for, echoing the question as pi does; every other command
/// goes to `rest`.
fn set_up_then(
    thinking: &'static str,
    mut rest: impl FnMut(&Value) -> Vec<Value> + Send + 'static,
) -> Script {
    Box::new(move |command| match command["type"].as_str() {
        Some("get_state") => vec![answer(
            command,
            &json!({"sessionId": SESSION, "thinkingLevel": thinking}),
        )],
        Some("get_available_models") => vec![answer(
            command,
            &json!({"models": [{"provider": "ollama", "id": "qwen"}]}),
        )],
        Some("set_model" | "set_thinking_level") => vec![answer(command, &Value::Null)],
        Some("prompt") => vec![
            answer(command, &json!({"disposition": "started"})),
            json!({"type": "agent_start"}),
            json!({"type": "message_start", "message": {"role": "user", "content": "q"}}),
        ],
        _ => rest(command),
    })
}

/// Run the driver against `script` with short deadlines, as the `pi-rpc` subcommand would.
///
/// pi's side ends when the driver closes its input, as pi's does.
fn run(plan: &PiPlan, mut script: Script) -> Result<DriverRun> {
    let (pi_in, to_pi) = std::io::pipe().or_fail()?;
    let (from_pi, mut pi_out) = std::io::pipe().or_fail()?;
    let (received, commands) = channel();
    let pi = std::thread::spawn(move || {
        for line in BufReader::new(pi_in).lines() {
            let Ok(command) = line
                .map_err(drop)
                .and_then(|line| serde_json::from_str::<Value>(&line).map_err(drop))
            else {
                return;
            };
            for reply in script(&command) {
                if reply == HANG_UP || writeln!(pi_out, "{reply}").is_err() {
                    return;
                }
            }
            if received.send(command).is_err() {
                return;
            }
        }
    });
    let mut capture = Vec::new();
    let outcome = drive_with(
        plan,
        "q",
        &mut capture,
        to_pi,
        BufReader::new(from_pi),
        &mut || false,
        DriverTimeouts {
            setup_response: Duration::from_secs(1),
            interrupt_completion: Duration::from_secs(2),
            steer_settlement: Duration::from_millis(300),
        },
    );
    pi.join().ok().or_fail()?;
    Ok(DriverRun {
        outcome,
        capture: String::from_utf8(capture).or_fail()?,
        commands: commands.try_iter().collect(),
    })
}

/// Wait for the driver's reply to every steer in `mailbox`, in the order they were submitted.
fn replies(
    mailbox: &Mailbox,
    ids: &[agentmux::driver::mailbox::SteerId],
) -> Result<Vec<SteerReply>> {
    ids.iter()
        .map(|id| mailbox.reply(id).or_fail()?.or_fail())
        .collect()
}

/// Three steers wait when the turn starts, and pi answers each its own way: it takes the first,
/// queues the second without taking it before the turn settles, and settles before it answers the
/// third.
/// Only the taken steer is in the capture and accepted; the other two never reached the turn and
/// are rejected.
/// The effort pi did not take is a warning in the capture.
#[gtest]
fn steers_race_the_settlement() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut plan = plan(dir.path())?;
    plan.effort = Some(Effort::parse("xhigh").or_fail()?);
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let ids = ["take this", "hold this", "lose this"]
        .map(|text| mailbox.submit(text))
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .or_fail()?;
    let mut steers = 0;
    let script = set_up_then("high", move |command| {
        if command["type"] != "steer" {
            return Vec::new();
        }
        steers += 1;
        match steers {
            1 => vec![
                answer(command, &json!({"disposition": "queued"})),
                json!({
                    "type": "message_start",
                    "message": {"role": "user", "content": "take this"},
                }),
            ],
            2 => vec![answer(command, &json!({"disposition": "queued"}))],
            _ => vec![json!({"type": "agent_settled", "aborted": false})],
        }
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(
        replies(&mailbox, &ids)?,
        elements_are![
            eq(&SteerReply::Accepted),
            matches_pattern!(SteerReply::Rejected { .. }),
            matches_pattern!(SteerReply::Rejected { .. })
        ]
    );
    expect_that!(
        driven.captured("agentmux.steer"),
        elements_are![eq(&json!({"type": "agentmux.steer", "text": "take this"}))]
    );
    expect_that!(driven.captured("agent_settled").len(), eq(1));
    let warnings: Vec<String> = driven
        .captured("agentmux.warning")
        .iter()
        .map(|warning| warning["message"].to_string())
        .collect();
    expect_that!(
        warnings,
        elements_are![contains_substring("`high`, not the `xhigh`")]
    );
    Ok(())
}

/// With extensions loaded, pi's user messages are not all steers: an extension queues one of its
/// own ahead of the caller's steer, and rewrites the steer, which pi delivers as the queue named
/// it.
/// Only the user message that is the steer's queued text takes it, once pi answered it `queued`; a
/// steer an extension consumed is rejected, though a message of the extension's reached the model
/// while pi had not answered it; and an extension's dialog is answered declined.
#[gtest]
fn an_extensions_messages_are_not_taken_for_steers() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let ids = ["steer me", "consume me"]
        .map(|text| mailbox.submit(text))
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .or_fail()?;
    let user = |text: &str| {
        json!({
            "type": "message_start",
            "message": {"role": "user", "content": [{"type": "text", "text": text}]},
        })
    };
    let queue =
        |steering: &[&str]| json!({"type": "queue_update", "steering": steering, "followUp": []});
    // The turn settles once pi has both had the dialog answered and consumed the second steer.
    let mut pending = 2;
    let mut settle = move |mut replies: Vec<Value>| {
        pending -= 1;
        if pending == 0 {
            replies.push(json!({"type": "agent_settled", "aborted": false}));
        }
        replies
    };
    let script = set_up_then("high", move |command| match command["type"].as_str() {
        Some("steer") if command["message"] == "steer me" => vec![
            queue(&["note from an extension", "rewritten: steer me"]),
            answer(command, &json!({"disposition": "queued"})),
            json!({"type": "extension_ui_request", "id": "d1", "method": "confirm", "title": "Guard"}),
        ],
        // An input hook queues a message of its own, which pi delivers before it answers that
        // it consumed the steer.
        Some("steer") => settle(vec![
            queue(&["from the input hook"]),
            user("from the input hook"),
            answer(command, &json!({"disposition": "handled"})),
        ]),
        Some("extension_ui_response") => settle(vec![
            queue(&["rewritten: steer me"]),
            user("note from an extension"),
            queue(&[]),
            user("rewritten: steer me"),
        ]),
        _ => Vec::new(),
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(
        replies(&mailbox, &ids)?,
        elements_are![
            eq(&SteerReply::Accepted),
            matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("extension")
            })
        ]
    );
    expect_that!(
        driven.captured("agentmux.steer"),
        elements_are![eq(&json!({"type": "agentmux.steer", "text": "steer me"}))]
    );
    expect_that!(
        driven.commands,
        contains(eq(
            &json!({"type": "extension_ui_response", "id": "d1", "cancelled": true})
        ))
    );
    Ok(())
}

/// A dialog its extension marked as a question waits for the caller, here while pi has not answered
/// a steer because an input hook asks about it first.
/// An answer that is none of its options leaves it open, one that is goes to pi, and one nobody
/// answers before pi stops waiting is closed first; one the turn ends without is closed with it; a
/// guard's dialog with the same words is declined at once.
#[gtest]
fn a_marked_dialog_waits_for_the_callers_answer() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let steer = mailbox.submit("steer me").or_fail()?;
    let dialog = |id: &str, title: &str, more: Value| {
        let mut dialog = json!({"type": "extension_ui_request", "id": id, "title": title});
        if let (Some(dialog), Value::Object(more)) = (dialog.as_object_mut(), more) {
            dialog.extend(more);
        }
        dialog
    };
    let (submitted, answers) = channel();
    let mut steered = Value::Null;
    let mut open = 2;
    let answering = Mailbox::new(dir.path().join("steer"));
    let script = set_up_then("high", move |command| {
        let options = json!({"method": "select", "options": ["Postgres", "SQLite"]});
        match (command["type"].as_str(), command["id"].as_str()) {
            (Some("steer"), _) => {
                steered = command.clone();
                let brief = json!({"method": "input", "timeout": 1});
                vec![
                    dialog(
                        "asked",
                        "[agentmux:question] Which database?",
                        options.clone(),
                    ),
                    dialog("brief", "[agentmux:question] Which port?", brief),
                    // Its extension dismisses this one, which pi does not say.
                    dialog(
                        "dismissed",
                        "[agentmux:question] Which user?",
                        json!({"method": "editor"}),
                    ),
                    dialog("guard", "Which database?", options),
                ]
            }
            // The driver holds the other two by the time it has declined this one.
            (Some("extension_ui_response"), Some("guard")) => {
                for answer in ["postgres", "Postgres"] {
                    let reply = QuestionReply {
                        reply_to: "1:asked".to_owned(),
                        answers: Some(vec![QuestionAnswer::Text(answer.to_owned())]),
                    };
                    let sent = answering.submit_request(&SteerRequest::Answer { reply });
                    let _ = submitted.send(sent);
                }
                Vec::new()
            }
            (Some("extension_ui_response"), _) => {
                open -= 1;
                if open > 0 {
                    return Vec::new();
                }
                vec![
                    answer(&steered, &json!({"disposition": "queued"})),
                    json!({"type": "message_start", "message": {"role": "user", "content": "steer me"}}),
                    json!({"type": "agent_settled", "aborted": false}),
                ]
            }
            _ => Vec::new(),
        }
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    let mut ids = answers
        .try_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .or_fail()?;
    ids.push(steer);
    expect_that!(
        replies(&mailbox, &ids)?,
        elements_are![
            matches_pattern!(SteerReply::Rejected {
                reason: contains_substring("one of the options")
            }),
            eq(&SteerReply::Accepted),
            eq(&SteerReply::Accepted),
        ]
    );
    let response = |id: &str, field: &str, value: Value| {
        let expected = json!({"type": "extension_ui_response", "id": id, field: value});
        driven
            .commands
            .iter()
            .position(|command| *command == expected)
    };
    expect_that!(
        response("guard", "cancelled", true.into()),
        some(anything())
    );
    // The one pi stops waiting for is closed before the other gets its answer.
    let closed = response("brief", "cancelled", true.into()).or_fail()?;
    let answered = response("asked", "value", "Postgres".into()).or_fail()?;
    expect_that!(closed, lt(answered));
    let unanswered = |id: &str| json!({"type": "agentmux.question.closed", "id": id});
    expect_that!(
        driven.captured("agentmux.question.closed"),
        elements_are![eq(&unanswered("brief")), eq(&unanswered("dismissed"))]
    );

    // Every question is in the turn, and none still takes an answer.
    let Fold { turn, .. } = stream::fold(Vendor::Pi, 0, "q", &driven.capture);
    let asked = turn.delegate_questions.iter();
    let asked = asked.map(|asked| (asked.title.as_str(), asked.reply_to.as_deref()));
    expect_that!(
        asked.collect::<Vec<_>>(),
        elements_are![
            eq(&("Which database?", None)),
            eq(&("Which port?", None)),
            eq(&("Which user?", None)),
            eq(&("Which database?", None))
        ]
    );
    Ok(())
}

/// A cancellation declines the dialog that waits for the caller, since pi's own abort leaves it
/// open and the run would wait for it, and one that opens after it.
#[gtest]
fn a_cancellation_declines_the_dialogs_that_wait() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    mailbox.submit("steer me").or_fail()?;
    let marker = dir.path().join("cancelling");
    let editor = |id: &str| {
        json!({
            "type": "extension_ui_request", "id": id, "method": "editor",
            "title": "[agentmux:question] Revise the draft", "prefill": "A draft.",
        })
    };
    let guard = json!({
        "type": "extension_ui_request", "id": "guard", "method": "confirm", "title": "Allow it?",
    });
    let script = set_up_then("high", move |command| {
        match (command["type"].as_str(), command["id"].as_str()) {
            (Some("steer"), _) => vec![editor("first"), guard.clone()],
            // The driver holds the first by the time it has declined this one.
            (Some("extension_ui_response"), Some("guard")) => {
                let _ = std::fs::write(&marker, "");
                Vec::new()
            }
            (Some("extension_ui_response"), Some("first")) => vec![editor("second")],
            (Some("extension_ui_response"), Some("second")) => {
                vec![json!({"type": "agent_settled", "aborted": true})]
            }
            _ => Vec::new(),
        }
    });

    let driven = run(&plan, script)?;

    assert_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    assert_that!(driven.command_types(), contains(eq("abort")));
    let declined = |id: &str| json!({"type": "extension_ui_response", "id": id, "cancelled": true});
    assert_that!(
        driven.commands,
        contains_each![eq(&declined("first")), eq(&declined("second"))]
    );
    // Only the first was held.
    assert_that!(driven.captured("agentmux.question"), len(eq(1)));
    assert_that!(
        driven.captured("agentmux.question.closed"),
        elements_are![eq(
            &json!({"type": "agentmux.question.closed", "id": "first"})
        )]
    );
    Ok(())
}

/// A cancellation seen before the question is sent stops the setup: no prompt reaches pi, and the
/// turn ends cancelled.
#[gtest]
fn a_cancel_before_the_prompt_sends_nothing_more() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let script = set_up_then("medium", |_| Vec::new());
    let script: Script = {
        let mut script = script;
        Box::new(move |command| {
            // The caller cancels while pi lists its models.
            if command["type"] == "get_available_models" && std::fs::write(&marker, "").is_err() {
                return Vec::new();
            }
            script(command)
        })
    };

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    expect_that!(
        driven.command_types(),
        elements_are![eq("get_state"), eq("get_available_models")]
    );
    Ok(())
}

/// A cancellation seen while pi checks the question waits for its answer: the run that started is
/// aborted, and its end is left to the store, so the capture has no `agent_settled`.
#[gtest]
fn a_cancel_during_preflight_aborts_the_run_that_started() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let set_up = set_up_then("medium", |command| match command["type"].as_str() {
        Some("abort") => vec![
            json!({"type": "agent_settled", "aborted": true}),
            answer(command, &Value::Null),
        ],
        _ => Vec::new(),
    });
    let script: Script = {
        let mut set_up = set_up;
        Box::new(move |command| {
            if command["type"] == "prompt" {
                // The caller cancels before pi has said whether it started the run.
                if std::fs::write(&marker, "").is_err() {
                    return Vec::new();
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            set_up(command)
        })
    };

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    expect_that!(driven.command_types().last(), some(eq("abort")));
    expect_that!(driven.captured("agent_settled"), is_empty());
    Ok(())
}

/// A question pi refuses fails the turn with pi's reason, which the store reads from stderr.
#[gtest]
fn a_refused_prompt_fails_with_pis_reason() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let set_up = set_up_then("medium", |_| Vec::new());
    let script: Script = {
        let mut set_up = set_up;
        Box::new(move |command| match command["type"].as_str() {
            Some("prompt") => vec![refuse(command, "No API key found for ollama")],
            _ => set_up(command),
        })
    };

    let driven = run(&plan(dir.path())?, script)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring(
            "No API key found for ollama"
        )))
    );
    Ok(())
}

/// An extension's message pi took before a steer was sent leaves that steer's fate certain: one
/// pi queued and never took before the turn settled is rejected, not unconfirmed.
#[gtest]
fn an_earlier_extension_message_leaves_a_later_steer_rejected() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let mut set_up = set_up_then("medium", |command| {
        if command["type"] != "steer" {
            return Vec::new();
        }
        vec![
            json!({"type": "queue_update", "steering": [command["message"]], "followUp": []}),
            answer(command, &json!({"disposition": "queued"})),
            json!({"type": "agent_settled", "aborted": false}),
        ]
    });
    let script: Script = Box::new(move |command| {
        let mut replies = set_up(command);
        if command["type"] == "prompt" {
            replies.push(json!({
                "type": "message_start",
                "message": {"role": "user", "content": "note from an extension"},
            }));
        }
        replies
    });
    let ids = [mailbox.submit("too late").or_fail()?];

    let driven = run(&plan(dir.path())?, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(
        replies(&mailbox, &ids)?,
        elements_are![matches_pattern!(SteerReply::Rejected { .. })]
    );
    Ok(())
}

/// What an extension does before pi started the question's run fails the turn at once, saying
/// why: a dialog it opens while pi starts, which pi cannot take an answer to yet, and a run it
/// starts itself, whose end would read as the answer's and stays out of the capture.
#[gtest]
fn an_extension_acting_before_the_question_fails_the_turn() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let cases: [(Value, &str); 2] = [
        (
            json!({"type": "extension_ui_request", "id": "d1", "method": "confirm", "title": "Trust?"}),
            "dialog while pi was starting",
        ),
        (json!({"type": "agent_start"}), "a run of its own"),
    ];
    for (early, why) in cases {
        let mut set_up = set_up_then("medium", |_| Vec::new());
        let script: Script = Box::new(move |command| {
            let mut replies = set_up(command);
            if command["type"] == "get_state" {
                replies.insert(0, early.clone());
            }
            replies
        });

        let driven = run(&plan(dir.path())?, script)?;

        expect_that!(
            driven.outcome,
            matches_pattern!(DriverOutcome::Failed(contains_substring(why)))
        );
        expect_that!(driven.command_types(), not(contains(eq("prompt"))));
    }

    // A question that runs an extension's command: the command starts and settles a run of its
    // own before pi answers that it handled the question.
    let mut set_up = set_up_then("medium", |_| Vec::new());
    let script: Script = Box::new(move |command| match command["type"].as_str() {
        Some("prompt") => vec![
            json!({"type": "agent_start"}),
            json!({"type": "agent_settled", "aborted": false}),
            answer(command, &json!({"disposition": "handled"})),
        ],
        _ => set_up(command),
    });

    let driven = run(&plan(dir.path())?, script)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring(
            "a run of its own"
        )))
    );
    expect_that!(driven.captured("agent_settled"), is_empty());
    Ok(())
}

/// A follow-up whose file holds another session than the one it continues fails before it asks
/// pi anything else.
#[gtest]
fn a_follow_up_into_another_session_fails() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut plan = plan(dir.path())?;
    plan.session.expect_id =
        Some(SessionRef::parse("01a22003-2387-70c1-8ca5-f7c07cf68cb0").or_fail()?);

    let driven = run(&plan, set_up_then("medium", |_| Vec::new()))?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring(
            "not `01a22003-2387-70c1-8ca5-f7c07cf68cb0`"
        )))
    );
    expect_that!(driven.command_types(), elements_are![eq("get_state")]);
    Ok(())
}

/// The model must name exactly one of pi's models as `provider/id`: one it does not name, which the
/// capture records as unavailable, after the session a follow-up resumed, and one two of them spell
/// alike, both fail naming what pi offers, and no model is set.
#[gtest]
fn a_model_must_name_exactly_one_of_pis() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    for (model, offered, said, unavailable) in [
        (
            "ollama/llama",
            json!([{"provider": "ollama", "id": "qwen"}]),
            "the model `ollama/llama` is not found among the models pi offers, which are: ",
            1,
        ),
        (
            "my/slashed/qwen",
            json!([
                {"provider": "my", "id": "slashed/qwen"},
                {"provider": "my/slashed", "id": "qwen"},
            ]),
            "names 2 of the models pi offers, which are: ",
            0,
        ),
    ] {
        let mut plan = plan(dir.path())?;
        plan.model = ModelId::parse(model).or_fail()?;
        // A follow-up's: pi saved the session an earlier turn ran in.
        let header = json!({"type": "session", "version": 3, "id": SESSION});
        std::fs::write(&plan.session.file, format!("{header}\n")).or_fail()?;
        let set_up = set_up_then("medium", |_| Vec::new());
        let script: Script = {
            let mut set_up = set_up;
            let offered = offered.clone();
            Box::new(move |command| match command["type"].as_str() {
                Some("get_available_models") => {
                    vec![answer(command, &json!({"models": offered}))]
                }
                _ => set_up(command),
            })
        };

        let driven = run(&plan, script)?;

        expect_that!(
            driven.outcome,
            matches_pattern!(DriverOutcome::Failed(contains_substring(said))),
            "{model}"
        );
        expect_that!(
            driven.captured("agentmux.model.unavailable"),
            len(eq(unavailable)),
            "{model}"
        );
        let Fold { turn, session, .. } = stream::fold(Vendor::Pi, 0, "q", &driven.capture);
        expect_that!(
            session.map(|id| id.to_string()),
            some(eq(SESSION)),
            "{model}"
        );
        if unavailable == 1 {
            expect_that!(
                turn.outcome,
                matches_pattern!(Outcome::Failed {
                    kind: eq(&FailureKind::ModelUnavailable),
                    detail: contains_substring(said),
                }),
                "{model}"
            );
        }
        expect_that!(
            driven.command_types(),
            elements_are![eq("get_state"), eq("get_available_models")],
            "{model}"
        );
    }
    Ok(())
}

/// A cancellation that pi's own end overtakes leaves that end in place: the run settled without
/// being aborted, so the turn ended as pi says, not as a cancellation.
#[gtest]
fn a_run_that_settles_on_its_own_while_cancelled_keeps_its_end() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let set_up = set_up_then("medium", |command| match command["type"].as_str() {
        Some("abort") => vec![
            json!({"type": "agent_settled", "aborted": false}),
            answer(command, &Value::Null),
        ],
        _ => Vec::new(),
    });
    let script: Script = {
        let mut set_up = set_up;
        Box::new(move |command| {
            // The caller cancels once the run has started.
            if command["type"] == "prompt" && std::fs::write(&marker, "").is_err() {
                return Vec::new();
            }
            set_up(command)
        })
    };

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(driven.command_types().last(), some(eq("abort")));
    expect_that!(driven.captured("agent_settled").len(), eq(1));
    Ok(())
}

/// A cancellation before pi has said it started the run sends nothing, because pi takes an
/// `abort` that arrives first on an idle session and starts the run anyway; with no answer within
/// the grace, the turn ends cancelled.
#[gtest]
fn no_abort_is_sent_before_pi_starts_the_run() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let set_up = set_up_then("medium", |_| Vec::new());
    let script: Script = {
        let mut set_up = set_up;
        Box::new(move |command| match command["type"].as_str() {
            // The caller cancels, and pi never answers the question.
            Some("prompt") => {
                if std::fs::write(&marker, "").is_err() {
                    return vec![json!(HANG_UP)];
                }
                Vec::new()
            }
            _ => set_up(command),
        })
    };

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    expect_that!(driven.command_types().last(), some(eq("prompt")));
    Ok(())
}

/// A question pi never answers fails the turn once a setup answer would have.
#[gtest]
fn a_prompt_pi_never_answers_fails_at_its_deadline() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let set_up = set_up_then("medium", |_| Vec::new());
    let script: Script = {
        let mut set_up = set_up;
        Box::new(move |command| match command["type"].as_str() {
            Some("prompt") => Vec::new(),
            _ => set_up(command),
        })
    };

    let driven = run(&plan(dir.path())?, script)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring(
            "did not answer `prompt`"
        )))
    );
    Ok(())
}

/// A pi that dies mid-answer, after saving its session, fails the turn, and the capture still
/// names the session, so a follow-up can resume it.
#[gtest]
fn a_pi_that_dies_still_names_the_session_it_saved() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let file = plan.session.file.clone();
    let set_up = set_up_then("medium", |_| Vec::new());
    let script: Script = {
        let mut set_up = set_up;
        Box::new(move |command| match command["type"].as_str() {
            Some("prompt") => {
                let header = json!({"type": "session", "version": 3, "id": SESSION});
                if std::fs::write(&file, format!("{header}\n")).is_err() {
                    return vec![json!(HANG_UP)];
                }
                let mut replies = set_up(command);
                replies.extend([
                    json!({"type": "message_start", "message": {"role": "assistant"}}),
                    json!({
                        "type": "message_update",
                        "assistantMessageEvent": {"type": "text_delta", "delta": "Half"},
                    }),
                    json!(HANG_UP),
                ]);
                replies
            }
            _ => set_up(command),
        })
    };

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, matches_pattern!(DriverOutcome::Failed(_)));
    expect_that!(
        driven.captured("session"),
        elements_are![eq(&json!({"type": "session", "id": SESSION}))]
    );
    Ok(())
}
