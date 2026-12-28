//! The opencode driver against a scripted opencode server: no opencode, no model.
//!
//! Each test serves opencode's HTTP routes and its event stream from a script on loopback, runs
//! the driver on the test's thread as the `opencode-serve` subcommand would, and acts on the
//! running turn from outside through the files the run store uses.
//! The happy path is the recorded capture's, which the conformance suite and the fold tests read;
//! these are the races and refusals no real run reproduces on demand.
//! Where how the run store settles the turn is the point, its capture is played through the
//! scripted launcher into a store.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use agentmux::delegate::{
    Billing, Delegate, Effort, ModelId, PermissionOptions, SessionRef, Vendor,
};
use agentmux::driver::mailbox::{Mailbox, SteerReply};
use agentmux::driver::{DriverOutcome, DriverTimeouts};
use agentmux::run::{Retention, RunId, RunStore, StartRequest};
use agentmux::stream::{self, TurnInput};
use agentmux::testing::ScriptedLauncher;
use agentmux::transcript::{FailureKind, Outcome, ReplyState};
use agentmux::vendor::opencode::driver::{KEY_ENV, OpencodePlan, OpencodeSession, drive_with};
use googletest::prelude::*;
use serde_json::{Value, json};

/// The session every scripted turn runs in.
const SESSION: &str = "ses_agentmux_test";

/// The provider key every scripted turn's driver holds, which it must never write.
const KEY: &str = "sk-scripted-0123456789abcdef";

/// One request the scripted server received.
#[derive(Debug, Clone)]
struct Request {
    method: String,
    path: String,
    authorization: String,
    body: Value,
}

impl Request {
    fn is(&self, method: &str, path: &str) -> bool {
        self.method == method && self.path == path
    }
}

/// What the script answers a request with, after pushing whatever events it wants onto the
/// stream, where a `null` ends it.
type Script = Box<dyn FnMut(&Request, &Sender<Value>) -> (u16, Value) + Send>;

/// One finished run of the driver.
struct DriverRun {
    outcome: DriverOutcome,
    capture: String,
    /// Every request opencode received, in order, the event stream's excluded.
    requests: Vec<Request>,
}

impl DriverRun {
    /// `METHOD path` of every request, in order.
    fn calls(&self) -> Vec<String> {
        self.requests
            .iter()
            .map(|request| format!("{} {}", request.method, request.path))
            .collect()
    }

    fn captured(&self, kind: &str) -> Vec<Value> {
        self.capture
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["type"] == kind)
            .collect()
    }
}

/// A first turn's plan for the model `ollama/qwen`, whose files live in `dir`.
fn plan(dir: &Path) -> Result<OpencodePlan> {
    Ok(OpencodePlan {
        program: "opencode".to_owned(),
        args: Vec::new(),
        model: ModelId::parse("ollama/qwen").or_fail()?,
        effort: None,
        session: OpencodeSession {
            id: SessionRef::parse(SESSION).or_fail()?,
            continues: false,
        },
        home: dir.join("home"),
        user_config: None,
        cwd: dir.to_path_buf(),
        read_dirs: Vec::new(),
        turn_dir: dir.to_path_buf(),
        provider: None,
    })
}

/// An event of the turn's session, with `data` besides its id.
fn event(kind: &str, data: &Value) -> Value {
    let mut data = data.as_object().cloned().unwrap_or_default();
    data.insert("sessionID".to_owned(), json!(SESSION));
    json!({"type": kind, "data": data})
}

/// The id a request names in its body.
fn id_of(request: &Request) -> Value {
    request.body.get("id").cloned().unwrap_or_default()
}

/// opencode 2.4.1 with one model, `ollama/qwen`, whose one variant is `high`, which starts the
/// question it is sent and takes it; every other request goes to `rest`.
fn set_up_then(
    mut rest: impl FnMut(&Request, &Sender<Value>) -> (u16, Value) + Send + 'static,
) -> Script {
    let session = format!("/api/session/{SESSION}");
    let prompt = format!("{session}/prompt");
    Box::new(move |request, events| {
        if request.is("GET", "/api/info") {
            (200, json!({"version": "2.4.1"}))
        } else if request.is("GET", "/api/model") {
            let model = json!({"providerID": "ollama", "id": "qwen", "variants": [{"id": "high"}]});
            (200, json!({"data": [model]}))
        } else if request.is("POST", "/api/session") || request.is("GET", &session) {
            (200, json!({"data": {"id": SESSION}}))
        } else if request.is("POST", &prompt) && request.body.get("delivery").is_none() {
            let _ = events.send(event("session.execution.started", &json!({})));
            let _ = events.send(event(
                "session.inbox.delivered",
                &json!({"inboxID": id_of(request)}),
            ));
            (200, json!({"data": {"id": id_of(request)}}))
        } else {
            rest(request, events)
        }
    })
}

/// Serve `script` on loopback and run the driver against it with short deadlines, as the
/// `opencode-serve` subcommand would.
///
/// The server stops once the driver has: it ends its event stream, takes one more connection to
/// see that it is done, and is joined with every connection it answered.
fn run(plan: &OpencodePlan, script: Script) -> Result<DriverRun> {
    run_keyed(plan, script, KEY)
}

/// [`run`], with the driver holding `key` as the provider's.
fn run_keyed(plan: &OpencodePlan, script: Script, key: &str) -> Result<DriverRun> {
    run_within(Duration::from_secs(1), plan, script, key)
}

/// [`run_keyed`], with `setup_response` as the setup's deadline.
fn run_within(
    setup_response: Duration,
    plan: &OpencodePlan,
    script: Script,
    key: &str,
) -> Result<DriverRun> {
    let listener = TcpListener::bind("127.0.0.1:0").or_fail()?;
    let port = listener.local_addr().or_fail()?.port();
    let (received, requests) = channel();
    let (events, stream) = channel();
    let server = &Server {
        script: Mutex::new(script),
        events: events.clone(),
        stream: Mutex::new(Some(stream)),
        received,
    };
    let done = &AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for connection in listener.incoming() {
                let Ok(connection) = connection else { return };
                if done.load(Ordering::SeqCst) {
                    return;
                }
                scope.spawn(move || server.answer(connection));
            }
        });
        let driven = drive(setup_response, plan, port, key);
        done.store(true, Ordering::SeqCst);
        let _ = events.send(Value::Null);
        let _ = TcpStream::connect(("127.0.0.1", port));
        driven
    })
    .map(|(outcome, capture)| DriverRun {
        outcome,
        capture,
        requests: requests.try_iter().collect(),
    })
}

/// Run the driver against the scripted server on `port`, returning how the turn ended and its
/// capture.
fn drive(
    setup_response: Duration,
    plan: &OpencodePlan,
    port: u16,
    key: &str,
) -> Result<(DriverOutcome, String)> {
    let (from_server, mut announce) = std::io::pipe().or_fail()?;
    writeln!(announce, r#"{{"url":"http://127.0.0.1:{port}"}}"#).or_fail()?;
    let mut capture = Vec::new();
    let outcome = drive_with(
        plan,
        "q",
        &mut capture,
        BufReader::new(from_server),
        "secret",
        Some(key),
        &mut || false,
        DriverTimeouts {
            setup_response,
            interrupt_completion: Duration::from_secs(2),
            steer_settlement: Duration::from_millis(300),
        },
    );
    Ok((outcome, String::from_utf8(capture).or_fail()?))
}

/// The scripted server's state, shared by the thread of each connection.
struct Server {
    script: Mutex<Script>,
    events: Sender<Value>,
    /// The event stream's events, which the one connection that subscribes takes.
    stream: Mutex<Option<Receiver<Value>>>,
    received: Sender<Request>,
}

impl Server {
    /// Answer the one request `connection` carries, and close it.
    fn answer(&self, mut connection: TcpStream) {
        let Some(request) = read_request(&connection) else {
            return;
        };
        if request.is("GET", "/api/event") {
            let Some(stream) = self.stream.lock().ok().and_then(|mut stream| stream.take()) else {
                return;
            };
            let _ = indoc::writedoc!(
                connection,
                "
                HTTP/1.1 200 OK\r
                content-type: text/event-stream\r
                connection: close\r
                \r
                : heartbeat

                data: {}

                ",
                json!({"type": "server.connected", "data": {}})
            );
            for event in stream {
                if event.is_null() || write!(connection, "data: {event}\n\n").is_err() {
                    return;
                }
            }
            return;
        }
        let Some((status, body)) = self
            .script
            .lock()
            .ok()
            .map(|mut script| script(&request, &self.events))
        else {
            return;
        };
        let _ = self.received.send(request);
        let body = if status == 204 {
            String::new()
        } else {
            body.to_string()
        };
        let _ = indoc::writedoc!(
            connection,
            "
            HTTP/1.1 {status} X\r
            content-type: application/json\r
            content-length: {}\r
            connection: close\r
            \r
            {body}",
            body.len()
        );
    }
}

/// A run store whose one opencode consultation runs a turn as `driver` plays it, and that
/// consultation.
fn running_in_a_store(
    driver: agentmux::testing::Script,
) -> Result<(RunStore, RunId, tempfile::TempDir)> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = std::sync::Arc::new(ScriptedLauncher::new([driver]));
    let store = RunStore::open(dir.path(), launcher, std::collections::BTreeMap::new())
        .or_fail()?
        .with_driver("/opt/agentmux");
    let started = store.start(&StartRequest {
        delegate: Delegate::from_parts(
            Vendor::Opencode,
            "ollama/qwen",
            None,
            None,
            PermissionOptions::default(),
        )
        .or_fail()?,
        question: "q".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: dir.path().to_path_buf(),
        retention: Retention::Ttl,
        env: std::collections::BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    Ok((store, started.run_id, dir))
}

/// The request at the start of `connection`.
fn read_request(connection: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(connection);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut length = 0;
    let mut authorization = String::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().ok()?,
            "authorization" => value.trim().clone_into(&mut authorization),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        authorization,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

/// Two steers wait when the turn starts: opencode takes the first, and ends the turn after queuing
/// the second without taking it.
/// Only the taken steer is in the capture and accepted; the other is rejected, and stays parked
/// for the next follow-up to delete.
/// Every request carries the password as opencode's Basic credentials.
#[gtest]
fn a_steer_the_turn_ends_without_is_rejected() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let taken = mailbox.submit("take this").or_fail()?;
    let lost = mailbox.submit("lose this").or_fail()?;
    let mut steers = 0;
    let script = set_up_then(move |request, events| {
        steers += 1;
        let id = id_of(request);
        let _ = events.send(if steers == 1 {
            event("session.inbox.delivered", &json!({"inboxID": id}))
        } else {
            event("session.execution.succeeded", &json!({}))
        });
        (200, json!({"data": {"id": id}}))
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(
        driven.captured("agentmux.steer"),
        elements_are![eq(&json!({"type": "agentmux.steer", "text": "take this"}))]
    );
    expect_that!(
        mailbox.reply(&taken).or_fail()?,
        some(eq(&SteerReply::Accepted))
    );
    expect_that!(
        mailbox.reply(&lost).or_fail()?,
        some(matches_pattern!(SteerReply::Rejected { .. }))
    );
    // Each steer went with an id of the driver's, and would start nothing once parked.
    let steer_bodies: Vec<&Value> = driven
        .requests
        .iter()
        .filter(|request| request.body.get("delivery").is_some())
        .map(|request| &request.body)
        .collect();
    for body in steer_bodies {
        expect_that!(body["id"].as_str(), some(starts_with("msg_agentmux_")));
        expect_that!(body["resume"], eq(&json!(false)));
    }
    expect_that!(
        driven.requests,
        each(field!(
            Request.authorization,
            eq("Basic b3BlbmNvZGU6c2VjcmV0")
        ))
    );
    Ok(())
}

/// A cancellation during the setup stops it while opencode has yet to answer: a follow-up that
/// waits for its inbox as the caller cancels deletes nothing, sends no question, and ends
/// cancelled.
#[gtest]
fn a_cancel_during_the_setup_sends_nothing_more() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut plan = plan(dir.path())?;
    plan.session.continues = true;
    let marker = dir.path().join("cancelling");
    let inbox = format!("/api/session/{SESSION}/inbox");
    let script = set_up_then({
        let inbox = inbox.clone();
        move |request, _| {
            if request.is("GET", &inbox) {
                let _ = std::fs::write(&marker, "");
                // Longer than the test's setup deadline, which would fail the turn.
                std::thread::sleep(Duration::from_millis(1500));
                return (200, json!({"data": [{"id": "msg_agentmux_old"}]}));
            }
            (204, Value::Null)
        }
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    expect_that!(
        driven.calls().last().map(String::as_str),
        some(eq(format!("GET {inbox}").as_str()))
    );
    Ok(())
}

/// A cancellation once the question runs interrupts it, and the interruption ends the turn as the
/// store records a cancellation: cancelled, said so in the transcript, and not continued.
/// The capture keeps the interruption opencode reported, and the driver ends nothing with it.
///
/// Paused time skips the wait the store gives a driver to leave on its own.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_cancel_interrupts_the_running_question() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let mut script = set_up_then(|request, events| {
        if request.path.ends_with("/interrupt") {
            let _ = events.send(event(
                "session.execution.interrupted",
                &json!({"reason": "user"}),
            ));
            return (200, json!({"interrupted": true}));
        }
        (404, Value::Null)
    });
    let script: Script = Box::new(move |request, events| {
        let answer = script(request, events);
        if request.path.ends_with("/prompt") {
            let _ = std::fs::write(&marker, "");
        }
        answer
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    expect_that!(
        driven.calls().last().map(String::as_str),
        some(eq(format!("POST /api/session/{SESSION}/interrupt").as_str()))
    );
    expect_that!(
        driven.captured("session.execution.interrupted"),
        elements_are![eq(&event(
            "session.execution.interrupted",
            &json!({"reason": "user"})
        ))]
    );
    expect_that!(driven.captured("agentmux.turn.ended"), is_empty());

    let (store, id, _dir) =
        running_in_a_store(agentmux::testing::Script::running(&driven.capture))?;
    let cancelled = store.cancel(&id).await?;
    expect_that!(cancelled.outcome, eq(&Outcome::Cancelled));
    expect_that!(cancelled.resumable, eq(false));
    expect_that!(
        store.page(&id, 0, usize::MAX)?.text,
        contains_substring("_Turn 1 cancelled.")
    );
    expect_that!(store.follow_up(&id, "and now?").map(drop), err(anything()));
    Ok(())
}

/// A question that ends on its own while the caller cancels has won the race, and completes: its
/// terminal event and the driver's end reach the capture only once the store is stopping the
/// driver.
#[gtest]
#[tokio::test(start_paused = true)]
async fn a_question_that_ends_before_the_interrupt_completes() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        let answer = set_up(request, events);
        if request.path.ends_with("/prompt") {
            let _ = std::fs::write(&marker, "");
            let _ = events.send(event("session.execution.succeeded", &json!({})));
        }
        answer
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    // Split before the terminal event's line.
    let at = driven
        .capture
        .find("session.execution.succeeded")
        .or_fail()?;
    let line_start = driven.capture[..at]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let (running, ended) = driven.capture.split_at(line_start);
    let (store, id, _dir) = running_in_a_store(agentmux::testing::Script::flushes_when_stopped(
        running, ended,
    ))?;
    let cancelled = store.cancel(&id).await?;
    expect_that!(
        cancelled.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    Ok(())
}

/// A cancellation before opencode takes the question sends nothing, because there is nothing to
/// interrupt yet; with the question not taken within the grace, the turn ends cancelled.
#[gtest]
fn no_interrupt_is_sent_before_opencode_takes_the_question() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let marker = dir.path().join("cancelling");
    let mut script = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        if request.is("POST", &format!("/api/session/{SESSION}/prompt")) {
            let _ = std::fs::write(&marker, "");
            return (200, json!({"data": {"id": id_of(request)}}));
        }
        script(request, events)
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::Cancelled));
    expect_that!(
        driven.calls().last().map(String::as_str),
        some(eq(format!("POST /api/session/{SESSION}/prompt").as_str()))
    );
    Ok(())
}

/// Images go to opencode with the question, and a model it lists as taking none is not asked,
/// since opencode would leave them out.
#[gtest]
fn images_go_only_to_a_model_that_takes_them() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let kept = dir.path().join("attachments");
    std::fs::create_dir(&kept).or_fail()?;
    std::fs::write(kept.join("1.png"), "PNG").or_fail()?;
    let run_with = |input: Value| {
        let mut set_up = set_up_then(|_, _| (404, Value::Null));
        run(
            &plan,
            Box::new(move |request, events| {
                let (status, mut answer) = set_up(request, events);
                if request.is("GET", "/api/model") {
                    answer["data"][0]["capabilities"] = json!({"input": input});
                }
                if request.path.ends_with("/prompt") {
                    let _ = events.send(event("session.execution.succeeded", &json!({})));
                }
                (status, answer)
            }),
        )
    };

    let asked = run_with(json!(["text", "image/png"]))?;
    expect_that!(asked.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(
        asked.requests.last().map(|prompt| &prompt.body["files"]),
        some(eq(&json!([{"uri": "data:image/png;base64,UE5H"}])))
    );

    let refused = run_with(json!(["text"]))?;
    expect_that!(
        refused.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring("takes no images")))
    );
    expect_that!(refused.calls(), not(contains(ends_with("/prompt"))));
    Ok(())
}

/// A run of the session that ends before opencode took the question was not the question's, so it
/// fails the turn rather than completing it.
#[gtest]
fn a_terminal_before_the_question_is_taken_does_not_complete_the_turn() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        if request.is("POST", &format!("/api/session/{SESSION}/prompt")) {
            let _ = events.send(event("session.execution.started", &json!({})));
            let _ = events.send(event("session.execution.succeeded", &json!({})));
            return (200, json!({"data": {"id": id_of(request)}}));
        }
        set_up(request, events)
    });

    let driven = run(&plan, script)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring(
            "before it took the question"
        )))
    );
    // The capture keeps the run's events, and neither opens the turn to steers nor ends it.
    let folded = stream::fold(Vendor::Opencode, 0, "q", &driven.capture);
    expect_that!(driven.captured("session.execution.succeeded"), len(eq(1)));
    expect_that!(folded.turn.outcome, eq(&Outcome::Running));
    expect_that!(folded.input, eq(TurnInput::Pending));
    Ok(())
}

/// What opencode says before it takes the question is an earlier run's, so a turn that died there
/// was never asked, and is not taken for one that was interrupted.
#[gtest]
fn a_turn_that_died_before_its_question_was_taken_was_not_interrupted() -> Result<()> {
    let said = indoc::indoc! {r#"
        {"id":"ses_1","type":"session"}
        {"type":"session.text.started","data":{"sessionID":"ses_1"}}
        {"type":"session.text.ended","data":{"sessionID":"ses_1","text":"Of the turn before."}}
    "#};
    let taken = "{\"type\":\"agentmux.question.taken\"}\n";
    for (events, kind) in [
        (said.to_owned(), FailureKind::LaunchFailed),
        (format!("{taken}{said}"), FailureKind::Interrupted),
    ] {
        let script = agentmux::testing::Script::exited(events, "", 1);
        let (store, run_id, _dir) = running_in_a_store(script)?;
        expect_that!(
            store.status(&run_id).or_fail()?.outcome,
            matches_pattern!(Outcome::Failed {
                kind: eq(&kind),
                detail: anything()
            })
        );
    }
    Ok(())
}

/// A turn of a first question in which opencode sends `extra` once it took the question, then
/// ends it.
fn run_with_event(extra: Value) -> Result<DriverRun> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        let answer = set_up(request, events);
        if request.path.ends_with("/prompt") {
            let _ = events.send(extra.clone());
            let _ = events.send(event("session.execution.succeeded", &json!({})));
        }
        answer
    });
    run(&plan, script)
}

/// A session event that names no session could have been the turn's, so it fails the turn as an
/// incomplete capture rather than being dropped.
#[gtest]
fn a_session_event_without_its_session_fails_the_turn() -> Result<()> {
    let driven = run_with_event(json!({"type": "session.text.delta", "data": {"delta": "x"}}))?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring("incomplete")))
    );
    Ok(())
}

/// A plugin's `rpc.*` event names a session in whatever form its plugin chose, so one whose
/// session is not the turn's, here a number, is dropped and the turn goes on.
#[gtest]
fn a_plugin_event_with_a_session_of_its_own_is_dropped() -> Result<()> {
    let driven = run_with_event(json!({"type": "rpc.progress", "data": {"sessionID": 7}}))?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(driven.captured("rpc.progress"), is_empty());
    Ok(())
}

/// A slow answer during the setup only uses up the setup's time: the request that creates the
/// session is waited for past the few seconds a later request gets, and is sent once.
#[gtest]
fn a_slow_answer_during_the_setup_is_waited_for() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        if request.is("POST", "/api/session") {
            std::thread::sleep(Duration::from_millis(3500));
        }
        let answer = set_up(request, events);
        if request.path.ends_with("/prompt") {
            let _ = events.send(event("session.execution.succeeded", &json!({})));
        }
        answer
    });

    let driven = run_within(Duration::from_secs(60), &plan, script, KEY)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    let created = |call: &&String| call.as_str() == "POST /api/session";
    expect_that!(driven.calls().iter().filter(created).count(), eq(1));
    Ok(())
}

/// A question whose request times out may still have reached opencode, so the driver follows the
/// event stream, which says it was taken and ran to its end.
#[gtest]
fn a_question_whose_request_times_out_is_followed() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        let answer = set_up(request, events);
        if request.path.ends_with("/prompt") {
            let _ = events.send(event("session.execution.succeeded", &json!({})));
            // Longer than the test's setup deadline, which bounds the request.
            std::thread::sleep(Duration::from_millis(1500));
        }
        answer
    });

    let driven = run(&plan, script)?;

    expect_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    expect_that!(driven.captured("session.execution.succeeded"), len(eq(1)));
    Ok(())
}

/// An event stream that ends before the turn did fails it as an incomplete capture, and the
/// capture still names the session, so a follow-up can continue it.
#[gtest]
fn a_lost_event_stream_fails_the_turn_and_keeps_its_session() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mut script = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        let answer = script(request, events);
        if request.path.ends_with("/prompt") {
            let _ = events.send(Value::Null);
        }
        answer
    });

    let driven = run(&plan, script)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring("incomplete")))
    );
    expect_that!(
        driven.captured("session"),
        elements_are![eq(&json!({"type": "session", "id": SESSION}))]
    );
    Ok(())
}

/// The model must be one opencode lists, and an effort one of its variants or `default`; either
/// mistake fails naming what opencode offers, before any session is made, and the turn settles
/// as a model that is unavailable, as the capture records it.
#[gtest]
fn a_model_or_variant_opencode_lacks_fails_the_setup() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut unknown_model = plan(dir.path())?;
    unknown_model.model = ModelId::parse("ollama/nope").or_fail()?;
    let mut unknown_variant = plan(dir.path())?;
    unknown_variant.effort = Some(Effort::parse("xhigh").or_fail()?);

    for (plan, said) in [
        (
            unknown_model,
            "`ollama/nope` is not found among those opencode offers: ollama/qwen",
        ),
        (
            unknown_variant,
            "`xhigh` is not supported by the model `ollama/qwen`, which has `default`, `high`",
        ),
    ] {
        let driven = run(&plan, set_up_then(|_, _| (404, Value::Null)))?;
        let DriverOutcome::Failed(reason) = &driven.outcome else {
            return fail!("the setup did not fail: {:?}", driven.outcome);
        };
        expect_that!(reason, contains_substring(said));
        expect_that!(driven.calls(), not(contains(eq("POST /api/session"))));

        // The capture says why, whatever the end of the driver's stderr still shows: a large
        // catalog pushes the reason's first words out of the tail the store keeps.
        let catalog = ", ollama/other".repeat(400);
        let (store, id, _dir) = running_in_a_store(agentmux::testing::Script::exited(
            &driven.capture,
            format!("agentmux: {reason}{catalog}\n"),
            1,
        ))?;
        expect_that!(
            store.status(&id)?.outcome,
            matches_pattern!(Outcome::Failed {
                kind: eq(&FailureKind::ModelUnavailable),
                detail: anything()
            })
        );
    }
    Ok(())
}

/// Only opencode 2.4.1 and later 2.x releases are driven: an earlier 2.x, a prerelease of the
/// audited one and a 3.x are all refused, naming the release.
#[gtest]
fn a_release_outside_the_audited_line_is_refused() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    for version in ["2.3.9", "2.4.1-beta.1", "3.0.0"] {
        let mut set_up = set_up_then(|_, _| (404, Value::Null));
        let script: Script = Box::new(move |request, events| {
            if request.is("GET", "/api/info") {
                return (200, json!({"version": version}));
            }
            set_up(request, events)
        });
        let driven = run(&plan(dir.path())?, script)?;
        expect_that!(
            driven.outcome,
            matches_pattern!(DriverOutcome::Failed(contains_substring(format!(
                "opencode {version} is not a release"
            ))))
        );
    }
    Ok(())
}

/// A directory outside the working directory that the turn may read, such as the transcript a
/// `continue_fresh` points at, is granted to the session as opencode grants one itself.
#[gtest]
fn a_session_may_read_the_directories_its_plan_names() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut plan = plan(dir.path())?;
    plan.read_dirs = vec![PathBuf::from("/state/runs/old")];
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        let answer = set_up(request, events);
        if request.path.ends_with("/prompt") {
            let _ = events.send(event("session.execution.succeeded", &json!({})));
        }
        answer
    });

    let driven = run(&plan, script)?;

    let create = driven
        .requests
        .iter()
        .find(|request| request.is("POST", "/api/session"))
        .or_fail()?;
    expect_that!(
        create.body["permissions"].as_array().or_fail()?,
        contains(eq(&json!({
            "action": "external_directory",
            "resource": Path::new("/state/runs/old").join("*"),
            "effect": "allow",
        })))
    );
    Ok(())
}

/// A follow-up deletes only the steers an earlier turn of the driver's left parked, keeping what a
/// plugin queued, and only then sends its question.
#[gtest]
fn a_follow_up_deletes_only_its_own_parked_steers() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut plan = plan(dir.path())?;
    plan.session.continues = true;
    let inbox = format!("/api/session/{SESSION}/inbox");
    let mut script = set_up_then({
        let inbox = inbox.clone();
        move |request, _| {
            if request.is("GET", &inbox) {
                let parked = [
                    json!({"id": "msg_agentmux_old"}),
                    json!({"id": "msg_plugin"}),
                ];
                return (200, json!({"data": parked}));
            }
            (
                if request.method == "DELETE" { 204 } else { 404 },
                Value::Null,
            )
        }
    });
    let script: Script = Box::new(move |request, events| {
        let answer = script(request, events);
        if request.path.ends_with("/prompt") {
            let _ = events.send(event("session.execution.succeeded", &json!({})));
        }
        answer
    });

    let driven = run(&plan, script)?;

    let calls = driven.calls();
    let deletes: Vec<String> = calls
        .iter()
        .filter(|call| call.starts_with("DELETE"))
        .cloned()
        .collect();
    expect_that!(
        deletes,
        elements_are![eq(&format!("DELETE {inbox}/msg_agentmux_old"))]
    );
    expect_that!(
        calls.last().map(String::as_str),
        some(eq(format!("POST /api/session/{SESSION}/prompt").as_str()))
    );
    Ok(())
}

/// A follow-up whose session opencode does not have fails before anything is sent.
#[gtest]
fn a_follow_up_into_a_missing_session_fails() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut plan = plan(dir.path())?;
    plan.session.continues = true;
    let session = format!("/api/session/{SESSION}");
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        if request.is("GET", &session) {
            return (404, json!({"_tag": "SessionNotFoundError"}));
        }
        set_up(request, events)
    });

    let driven = run(&plan, script)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring("has no session")))
    );
    expect_that!(driven.capture, eq(""));
    Ok(())
}

/// A follow-up the machine file now refuses is not offered, and `status` says why, as the
/// follow-up itself would: first a request variable the file no longer allows, then a file that no
/// longer parses.
#[gtest]
fn a_follow_up_the_machine_file_refuses_is_not_offered() -> Result<()> {
    let (store, _launcher, dir) = store_configured(
        indoc::indoc! {r#"
            [launch]
            request_env = ["REVIEW_MODE"]
        "#},
        &[],
    )?;
    let run_id = start_opencode(
        &store,
        dir.path(),
        "ollama/qwen",
        None,
        &[("REVIEW_MODE", "strict")],
    )?
    .or_fail()?;
    let offered = store.status(&run_id).or_fail()?;
    assert_that!(offered.resumable, eq(true));
    assert_that!(offered.follow_up_refused, none());

    for config in [
        indoc::indoc! {"
        [launch]
        request_env = []
    "},
        "[launch\n",
    ] {
        agentmux::testing::write_config_file(dir.path().join("agentmux.toml"), config).or_fail()?;

        let status = store.status(&run_id).or_fail()?;
        let refusal = store
            .follow_up(&run_id, "and now?")
            .err()
            .or_fail()?
            .to_string();

        expect_that!(status.resumable, eq(false), "{config}");
        expect_that!(status.follow_up_refused, some(eq(&refusal)), "{config}");
    }
    Ok(())
}

/// A store whose machine file says `config`, whose host environment holds `host` beside the path
/// to that file, and whose every turn plays opencode's recorded capture; the launcher records what
/// each turn's driver was started with.
fn store_configured(
    config: &str,
    host: &[(&str, &str)],
) -> Result<(
    RunStore,
    std::sync::Arc<ScriptedLauncher>,
    tempfile::TempDir,
)> {
    let dir = tempfile::tempdir().or_fail()?;
    let config_path = dir.path().join("agentmux.toml");
    agentmux::testing::write_config_file(&config_path, config).or_fail()?;
    let mut host_env: std::collections::BTreeMap<String, String> = host
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    host_env.insert(
        agentmux::config::CONFIG_PATH_ENV.to_owned(),
        config_path.to_string_lossy().into_owned(),
    );
    let turn =
        || agentmux::testing::Script::completed(agentmux::testing::fixtures::OPENCODE_TOOL_USE);
    let launcher = std::sync::Arc::new(ScriptedLauncher::new([turn(), turn()]));
    let store = RunStore::open(dir.path().join("store"), launcher.clone(), host_env)
        .or_fail()?
        .with_driver("/opt/agentmux");
    Ok((store, launcher, dir))
}

/// Start an opencode consultation of `model` in `dir`, asking for `billing` and setting `env`.
fn start_opencode(
    store: &RunStore,
    dir: &Path,
    model: &str,
    billing: Option<Billing>,
    env: &[(&str, &str)],
) -> Result<std::result::Result<RunId, agentmux::run::RunError>> {
    let delegate = Delegate::from_parts(
        Vendor::Opencode,
        model,
        None,
        None,
        PermissionOptions::default(),
    )
    .or_fail()?;
    Ok(store
        .start(&StartRequest {
            delegate,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: dir.to_path_buf(),
            retention: Retention::Ttl,
            env: env
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            billing,
            force_codex_exec: false,
            label: None,
        })
        .map(|status| status.run_id))
}

/// The plan the driver of `launch` runs under, which its arguments name.
fn plan_of(launch: &agentmux::testing::RecordedLaunch) -> Result<OpencodePlan> {
    OpencodePlan::read(Path::new(launch.args.get(1).or_fail()?)).or_fail()
}

/// Every file below `dir`, as text.
fn every_file(dir: &Path) -> Result<Vec<String>> {
    let mut texts = Vec::new();
    for entry in std::fs::read_dir(dir).or_fail()? {
        let path = entry.or_fail()?.path();
        if path.is_dir() {
            texts.extend(every_file(&path)?);
        } else {
            texts.push(String::from_utf8_lossy(&std::fs::read(&path).or_fail()?).into_owned());
        }
    }
    Ok(texts)
}

/// Two providers, `kimi`, remote and keyed, and `local-llm`, keyless on loopback, and a
/// `[launch]` layer that forwards another vendor's key and lets a request set `kimi`'s.
const PROVIDERS: &str = indoc::indoc! {r#"
    [launch]
    env_passthrough = ["OPENAI_API_KEY"]
    request_env = ["MOONSHOT_API_KEY"]

    [opencode.providers.kimi]
    base_url = "https://api.moonshot.ai/v1"
    api_key_env = "MOONSHOT_API_KEY"
    billing = "api"
    models.kimi-k3 = { context = 262144 }

    [opencode.providers.local-llm]
    base_url = "http://127.0.0.1:28282/v1"
    models.qwen = { context = 65536 }
"#};

/// A keyed provider runs on API pricing with the machine's key, which no record holds, and opencode
/// is handed that provider alone.
#[gtest]
fn a_keyed_provider_runs_on_api_pricing_with_the_machines_key() -> Result<()> {
    let (store, launcher, dir) = store_configured(
        PROVIDERS,
        &[
            ("MOONSHOT_API_KEY", "sk-machine-0123456789abcdef"),
            ("OPENAI_API_KEY", "sk-openai"),
        ],
    )?;

    let id = start_opencode(&store, dir.path(), "kimi/kimi-k3", None, &[])?.or_fail()?;

    let launches = launcher.launches();
    let launch = launches.first().or_fail()?;
    let plan = plan_of(launch)?;
    // The provider decides the pricing.
    expect_that!(store.status(&id).or_fail()?.billing, some(eq(Billing::Api)));
    // The key reaches the driver only under its own name, which opencode's bundled catalog binds
    // to no provider, and the other billing names stay scrubbed.
    expect_that!(
        launch.env.get(KEY_ENV),
        some(eq("sk-machine-0123456789abcdef"))
    );
    expect_that!(launch.env.get("MOONSHOT_API_KEY"), none());
    expect_that!(launch.env.get("OPENAI_API_KEY"), none());
    // Only the selected provider is in the plan, which names its key's variable.
    let provider = plan.provider.or_fail()?;
    expect_that!(provider.id, eq("kimi"));
    expect_that!(provider.provider.api_key_env, some(eq("MOONSHOT_API_KEY")));
    // No record of the store holds the key itself.
    expect_that!(
        every_file(&dir.path().join("store"))?,
        each(not(contains_substring("sk-machine-0123456789abcdef")))
    );
    Ok(())
}

/// A consultation that asks for subscription pricing is refused a provider that bills.
#[gtest]
fn a_keyed_provider_refuses_subscription_pricing() -> Result<()> {
    let (store, launcher, dir) = store_configured(
        PROVIDERS,
        &[("MOONSHOT_API_KEY", "sk-machine-0123456789abcdef")],
    )?;

    let refused = start_opencode(
        &store,
        dir.path(),
        "kimi/kimi-k3",
        Some(Billing::Subscription),
        &[],
    )?;

    expect_that!(
        refused.map_err(|error| error.to_string()),
        err(contains_substring("asked for subscription pricing"))
    );
    expect_that!(launcher.launches(), is_empty());
    Ok(())
}

/// A follow-up hands opencode the provider its first turn pinned, and is refused once the machine
/// file points that provider elsewhere or drops it.
#[gtest]
fn a_follow_up_keeps_its_provider_and_refuses_a_moved_one() -> Result<()> {
    let (store, launcher, dir) = store_configured(PROVIDERS, &[])?;
    let config = dir.path().join("agentmux.toml");
    let id = start_opencode(&store, dir.path(), "local-llm/qwen", None, &[])?.or_fail()?;

    // A new context size for the same endpoint changes nothing for this consultation.
    let resized = PROVIDERS.replace("context = 65536", "context = 8192");
    agentmux::testing::write_config_file(&config, &resized).or_fail()?;
    store.follow_up(&id, "and?").or_fail()?;
    let launches = launcher.launches();
    let first = plan_of(launches.first().or_fail()?)?.provider.or_fail()?;
    let second = plan_of(launches.get(1).or_fail()?)?.provider.or_fail()?;
    expect_that!(second, eq(&first));
    expect_that!(
        first.provider.models.get("qwen").map(|model| model.context),
        some(eq(65536))
    );

    // Another port, or no such provider at all, is another endpoint.
    for moved in [
        PROVIDERS.replace("28282", "28283"),
        PROVIDERS.replace(
            "[opencode.providers.local-llm]",
            "[opencode.providers.other]",
        ),
    ] {
        agentmux::testing::write_config_file(&config, &moved).or_fail()?;
        expect_that!(
            store.follow_up(&id, "and then?"),
            err(matches_pattern!(agentmux::run::RunError::NotResumable(
                matches_pattern!(agentmux::run::NotResumable::OpencodeProviderChanged { .. })
            )))
        );
    }
    expect_that!(launcher.launches().len(), eq(2));
    Ok(())
}

/// A request that sets the provider's key variable is refused before anything is written, even
/// when it carries the machine's own key.
#[gtest]
fn a_request_cannot_set_the_providers_key() -> Result<()> {
    let (store, launcher, dir) = store_configured(
        PROVIDERS,
        &[("MOONSHOT_API_KEY", "sk-machine-0123456789abcdef")],
    )?;

    let refused = start_opencode(
        &store,
        dir.path(),
        "kimi/kimi-k3",
        None,
        &[("MOONSHOT_API_KEY", "sk-machine-0123456789abcdef")],
    )?;

    expect_that!(
        refused.map_err(|error| error.to_string()),
        err(contains_substring("cannot be set per request"))
    );
    expect_that!(launcher.launches(), is_empty());
    // No consultation was recorded, so nothing holds the key.
    let store_dir = dir.path().join("store");
    let records = if store_dir.exists() {
        every_file(&store_dir)?
    } else {
        Vec::new()
    };
    expect_that!(
        records,
        each(not(contains_substring("sk-machine-0123456789abcdef")))
    );
    Ok(())
}

/// A model its provider does not declare is refused at `start`, naming the declared ones, rather
/// than taken from opencode's bundled catalog under the same provider id.
#[gtest]
fn a_model_its_provider_does_not_declare_is_refused() -> Result<()> {
    let (store, launcher, dir) = store_configured(PROVIDERS, &[])?;

    let refused = start_opencode(&store, dir.path(), "local-llm/other", None, &[])?;

    expect_that!(
        refused.map_err(|error| error.to_string()),
        err(all!(
            contains_substring("declares no model `other`"),
            contains_substring("qwen")
        ))
    );
    expect_that!(launcher.launches(), is_empty());
    Ok(())
}

/// A key whose variable `[launch]` forwards, under a name no scrub knows, still reaches the driver
/// only under the driver's own name.
#[gtest]
fn a_forwarded_key_reaches_the_driver_only_under_its_own_name() -> Result<()> {
    let config = indoc::indoc! {r#"
        [launch]
        env_passthrough = ["INFERENCE_TOKEN"]

        [opencode.providers.gateway]
        base_url = "https://gateway.example/v1"
        api_key_env = "INFERENCE_TOKEN"
        billing = "api"
        models.qwen = { context = 65536 }
    "#};
    let (store, launcher, dir) = store_configured(
        config,
        &[("INFERENCE_TOKEN", "tok-machine-0123456789abcdef")],
    )?;

    start_opencode(&store, dir.path(), "gateway/qwen", None, &[])?.or_fail()?;

    let launches = launcher.launches();
    let launch = launches.first().or_fail()?;
    expect_that!(
        launch.env.get(KEY_ENV),
        some(eq("tok-machine-0123456789abcdef"))
    );
    expect_that!(launch.env.get("INFERENCE_TOKEN"), none());
    Ok(())
}

/// Run a first turn whose question opencode takes, then sends `events`, the last of which should
/// end the turn, with the driver holding `key` as the provider's.
fn run_with_events(events: Vec<Value>, key: &str) -> Result<DriverRun> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, sink| {
        let answer = set_up(request, sink);
        if request.path.ends_with("/prompt") {
            for event in &events {
                let _ = sink.send(event.clone());
            }
        }
        answer
    });
    run_keyed(&plan, script, key)
}

/// A key a provider echoes in a failed step's message and in the response body serialised inside
/// it is redacted from the capture, which still parses and folds to the failure and its spend.
#[gtest]
fn an_echoed_key_is_redacted_from_the_capture() -> Result<()> {
    let body = json!({"error": {"message": format!("Incorrect API key {KEY}")}}).to_string();
    let failed_step = event(
        "session.step.failed",
        &json!({
            "error": {"message": format!("bad key {KEY}"), "response": {"status": 401, "body": body}},
            "tokens": {"input": 7, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}},
        }),
    );
    let failed = event(
        "session.execution.failed",
        &json!({"error": {"message": format!("authentication failed for {KEY}")}}),
    );

    let driven = run_with_events(vec![failed_step, failed], KEY)?;

    expect_that!(driven.capture, not(contains_substring(KEY)));
    // Every line still parses, and the failed step keeps what routes and counts it.
    let lines: Vec<Value> = driven
        .capture
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()
        .or_fail()?;
    let step = lines
        .iter()
        .find(|line| line["type"] == "session.step.failed")
        .or_fail()?;
    expect_that!(step["data"]["sessionID"], eq(&json!(SESSION)));
    expect_that!(step["data"]["tokens"]["input"], eq(&json!(7)));
    expect_that!(step["data"]["error"]["message"], eq(&json!("[redacted]")));
    expect_that!(
        step["data"]["error"]["response"]["body"],
        eq(&json!("[redacted]"))
    );
    expect_that!(step["data"]["error"]["response"]["status"], eq(&json!(401)));
    // The fold still resolves the failure and what the step spent.
    let folded = stream::fold(Vendor::Opencode, 0, "q", &driven.capture);
    expect_that!(
        folded.turn.outcome,
        matches_pattern!(Outcome::Failed { .. })
    );
    expect_that!(
        folded
            .turn
            .spend_report
            .map(|report| report.usage.input_tokens),
        some(some(eq(7)))
    );
    Ok(())
}

/// A key that an event's type holds cannot be redacted without rerouting the event, so the event is
/// not written and the turn fails as an incomplete capture.
#[gtest]
fn a_key_in_an_events_type_fails_the_capture() -> Result<()> {
    let key = "session.step.fail";
    let failed_step = event("session.step.failed", &json!({}));
    let succeeded = event("session.execution.succeeded", &json!({}));

    let driven = run_with_events(vec![failed_step, succeeded], key)?;

    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(contains_substring(
            "cannot be redacted"
        )))
    );
    expect_that!(driven.capture, not(contains_substring(key)));
    Ok(())
}

/// agentmux's own records and an opencode event without the key are written byte for byte.
#[gtest]
fn records_and_clean_events_are_written_byte_for_byte() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    mailbox.submit("steer text").or_fail()?;
    let clean = event(
        "session.step.ended",
        &json!({"finish": "stop", "tokens": {"input": 3, "output": 1}}),
    );
    let sent = clean.clone();
    let script = set_up_then(move |request, events| {
        let id = id_of(request);
        let _ = events.send(event("session.inbox.delivered", &json!({"inboxID": id})));
        let _ = events.send(sent.clone());
        let _ = events.send(event("session.execution.succeeded", &json!({})));
        (200, json!({"data": {"id": id}}))
    });

    let driven = run(&plan, script)?;

    let lines: Vec<&str> = driven.capture.lines().collect();
    let clean_line = clean.to_string();
    for expected in [
        r#"{"id":"ses_agentmux_test","type":"session"}"#,
        r#"{"type":"agentmux.question.taken"}"#,
        r#"{"text":"steer text","type":"agentmux.steer"}"#,
        r#"{"type":"agentmux.turn.ended"}"#,
        clean_line.as_str(),
    ] {
        expect_that!(lines, contains(eq(&expected)));
    }
    Ok(())
}

/// A JSON response body serialised inside a refusal is redacted before it reaches the reason a
/// failed request or a refused steer gives.
#[gtest]
fn an_echoed_key_is_redacted_from_refusals() -> Result<()> {
    let refusal = || {
        let body = json!({"error": format!("bad key {KEY}")}).to_string();
        json!({"error": {"message": "upstream refused", "body": body}})
    };

    // A failed request
    let dir = tempfile::tempdir().or_fail()?;
    let first = plan(dir.path())?;
    let mut set_up = set_up_then(|_, _| (404, Value::Null));
    let script: Script = Box::new(move |request, events| {
        if request.path.ends_with("/prompt") {
            return (400, refusal());
        }
        set_up(request, events)
    });
    let driven = run(&first, script)?;
    expect_that!(
        driven.outcome,
        matches_pattern!(DriverOutcome::Failed(all!(
            contains_substring(r#""body":"[redacted]""#),
            not(contains_substring(KEY))
        )))
    );

    // A refused steer
    let dir = tempfile::tempdir().or_fail()?;
    let second = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let steer = mailbox.submit("steer text").or_fail()?;
    let script = set_up_then(move |_, events| {
        let _ = events.send(event("session.execution.succeeded", &json!({})));
        (400, refusal())
    });
    run(&second, script)?;
    expect_that!(
        mailbox.reply(&steer).or_fail()?,
        some(matches_pattern!(SteerReply::Rejected {
            reason: all!(
                contains_substring(r#""body":"[redacted]""#),
                not(contains_substring(KEY))
            )
        }))
    );
    Ok(())
}

/// A provider key too short to find reliably, or with a character a JSON serializer may escape, is
/// refused before anything runs.
#[gtest]
fn a_key_the_driver_cannot_find_is_refused() -> Result<()> {
    for key in [
        "sk-short",
        "sk-has/a/slash-0123456789",
        "sk-base64-padded-0123456789==",
    ] {
        let (store, launcher, dir) = store_configured(PROVIDERS, &[("MOONSHOT_API_KEY", key)])?;

        let refused = start_opencode(&store, dir.path(), "kimi/kimi-k3", None, &[])?;

        expect_that!(
            refused.map_err(|error| error.to_string()),
            err(all!(
                contains_substring("at least 16 characters"),
                not(contains_substring(key))
            ))
        );
        expect_that!(launcher.launches(), is_empty());
    }
    Ok(())
}

/// The event opencode opens the question form `id` with, in `session`, holding `fields`.
fn form_created(id: &str, session: &str, fields: &Value) -> Value {
    json!({"type": "form.created", "created": 1_796_225_522_333_i64, "data": {"form": {
        "id": id, "sessionID": session, "metadata": {"kind": "question"}, "fields": fields,
    }}})
}

/// The caller's decline of a question is recorded as their reply, which opencode's own event does
/// not tell from the decline of a question nobody answered.
#[gtest]
fn an_opencode_question_the_caller_declines_has_had_its_reply() -> Result<()> {
    use agentmux::driver::mailbox::{QuestionReply, SteerRequest};

    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let reply = mailbox.submit_request(&SteerRequest::Answer {
        reply: QuestionReply {
            reply_to: "1:frm_probe".to_owned(),
            answers: None,
        },
    })?;
    let mut setup = set_up_then(|request, events| {
        if request.is("DELETE", &format!("/api/session/{SESSION}/form/frm_probe")) {
            let _ = events.send(event("form.cancelled", &json!({"id": "frm_probe"})));
            let _ = events.send(event("session.execution.succeeded", &json!({})));
            (204, Value::Null)
        } else {
            (404, Value::Null)
        }
    });
    let script = Box::new(move |request: &Request, events: &Sender<Value>| {
        let response = setup(request, events);
        if request.is("POST", &format!("/api/session/{SESSION}/prompt")) {
            let field = json!([{
                "key": "q0", "type": "string", "description": "Which direction?",
                "options": [{"label": "Left", "value": "left"}],
            }]);
            let _ = events.send(form_created("frm_probe", SESSION, &field));
        }
        response
    });
    let driven = run(&plan, script)?;

    assert_that!(mailbox.reply(&reply)?, some(eq(&SteerReply::Accepted)));
    let fold = stream::fold(Vendor::Opencode, 0, "q", &driven.capture);
    let asked = fold.turn.delegate_questions.first().or_fail()?;
    assert_that!(asked.reply, eq(ReplyState::Given));
    assert_that!(asked.reply_to, none());
    Ok(())
}

/// A native question is routed by its form's session and answered by field key.
#[gtest]
fn an_opencode_question_takes_an_addressed_reply() -> Result<()> {
    use agentmux::driver::mailbox::{QuestionAnswer, QuestionReply, SteerRequest};

    let dir = tempfile::tempdir().or_fail()?;
    let plan = plan(dir.path())?;
    let mailbox = Mailbox::new(dir.path().join("steer"));
    let reply = mailbox.submit_request(&SteerRequest::Answer {
        reply: QuestionReply {
            reply_to: "1:frm_probe".to_owned(),
            answers: Some(vec![
                QuestionAnswer::Text("Left".to_owned()),
                QuestionAnswer::Choices(vec!["Red".to_owned(), "Green".to_owned()]),
            ]),
        },
    })?;
    let mut setup = set_up_then(|request, events| {
        if request.is(
            "POST",
            &format!("/api/session/{SESSION}/form/frm_probe/reply"),
        ) {
            let _ = events.send(event(
                "form.replied",
                &json!({
                    "id": "frm_probe", "answer": request.body["answer"]
                }),
            ));
            let _ = events.send(event("session.execution.succeeded", &json!({})));
            (204, Value::Null)
        } else {
            (404, Value::Null)
        }
    });
    let script = Box::new(move |request: &Request, events: &Sender<Value>| {
        let response = setup(request, events);
        if request.is("POST", &format!("/api/session/{SESSION}/prompt")) {
            let fields = json!([{
                "key": "q0", "type": "string", "description": "Which direction?",
                "options": [{"label": "Left", "value": "left"}],
            }, {
                "key": "q1", "type": "multiselect", "description": "Which colors?",
                "options": [
                    {"label": "Red", "value": "red"},
                    {"label": "Green", "value": "green"},
                ],
            }]);
            let _ = events.send(form_created("frm_probe", "another-session", &fields));
            let _ = events.send(form_created("frm_probe", SESSION, &fields));
        }
        response
    });
    let driven = run(&plan, script)?;
    assert_that!(driven.outcome, eq(&DriverOutcome::TurnEnded));
    assert_that!(driven.captured("form.created"), len(eq(1)));
    let native = driven
        .requests
        .iter()
        .find(|request| request.path.ends_with("/reply"))
        .or_fail()?;
    assert_that!(
        native.body,
        eq(&json!({"answer": {"q0": "left", "q1": ["red", "green"]}}))
    );
    assert_that!(mailbox.reply(&reply)?, some(eq(&SteerReply::Accepted)));
    let fold = stream::fold(Vendor::Opencode, 0, "q", &driven.capture);
    let asked = fold.turn.delegate_questions.first().or_fail()?;
    assert_that!(asked.title, eq("Which direction?"));
    assert_that!(asked.reply_to, none());
    assert_that!(asked.multiple, eq(false));
    assert_that!(
        fold.turn.delegate_questions.get(1).or_fail()?.multiple,
        eq(true)
    );
    Ok(())
}
