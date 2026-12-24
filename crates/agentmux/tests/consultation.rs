//! A consultation end to end, through the scripted launcher: no credentials, no network.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountAlias, AccountChoice, Delegate, Effort, Isolation, ModelId, PermissionOptions,
    Permissions, Vendor,
};
use agentmux::launch::Launcher as _;
use agentmux::run::{
    HookReopening, ListFilter, NotResumable, Retention, RunError, RunId, RunLabel, RunStore,
    StartRequest, TURN_END_NOTICE,
};
use agentmux::testing::{Script, ScriptedLauncher, fixtures};
use agentmux::transcript::{FailureKind, Outcome, TurnState, UnrecognisedEvents};
use agentmux::vendor::claude::ClaudePermissions;
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;

/// The host environment every test here starts from; each gives it a home in its own temporary
/// directory.
fn env() -> BTreeMap<String, String> {
    BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())])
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
    store: RunStore,
    launcher: Arc<ScriptedLauncher>,
    dir: tempfile::TempDir,
}

fn harness(scripts: impl IntoIterator<Item = Script>) -> Result<Harness> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new(scripts).saving_sessions_in(dir.path()));
    // A home the scripted CLIs can save their sessions in, as a follow-up needs.
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        dir.path().join("home").to_string_lossy().into_owned(),
    );
    let store = RunStore::open(dir.path(), launcher.clone(), host).or_fail()?;
    Ok(Harness {
        store,
        launcher,
        dir,
    })
}

fn request(delegate: Delegate, question: &str) -> StartRequest {
    StartRequest {
        delegate,
        question: question.to_owned(),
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

#[gtest]
fn a_typed_consultation_shows_text_that_is_still_streaming() -> Result<()> {
    let stream = indoc::indoc! {r#"
        {"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Still writing"}}}
    "#};
    let harness = harness([Script::running(stream)])?;
    let started = harness.store.start(&request(claude()?, "Review this"))?;
    let snapshot = harness.store.consultation(&started.run_id)?;
    assert_that!(snapshot.status.outcome, eq(&Outcome::Running));
    assert_that!(snapshot.streaming_reply, some(eq("Still writing")));
    assert_that!(snapshot.transcript.final_message(), none());
    Ok(())
}

/// Path traversal through a tool argument is a state that cannot be constructed.
#[gtest]
fn a_run_id_cannot_escape_the_run_directory() {
    for hostile in [
        "..",
        "../..",
        "../../etc/passwd",
        "/etc/passwd",
        "runs/../../etc",
        r"..\..\windows",
        "a/b",
        "a\0b",
        indoc::indoc! {"
            a
            b"},
        "a b",
        ".",
        "",
        "run.id",
        "run~id",
    ] {
        assert_that!(
            RunId::parse(hostile),
            err(anything()),
            "{hostile:?} must be rejected"
        );
    }
    assert_that!(
        RunId::parse(&"a".repeat(RunId::MAX_LEN + 1)),
        err(anything())
    );

    // What a real id looks like, and what a caller may legitimately hand back.
    assert_that!(RunId::parse("20260906T195411-a3f9c1d2"), ok(anything()));
    assert_that!(RunId::parse(RunId::generate().as_str()), ok(anything()));
}

/// The transcript length taken before a follow-up is exactly where the new turn begins.
///
/// This is what lets `follow_up` page the new turn alone instead of re-sending every earlier one
/// to a caller that already has them.
/// The rendered transcript is append-only, so bytes measured before the turn is claimed cut
/// between turns rather than through the middle of one.
///
/// Were that to stop holding, a follow-up would answer with the tail of the previous turn glued
/// to the front of the new one.
#[gtest]
fn the_bytes_before_a_follow_up_cut_cleanly_between_turns() -> Result<()> {
    let second_turn = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"turn.started"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"BANANAPHONE"}}
        {"type":"turn.completed","usage":{"input_tokens":19000,"output_tokens":8}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(second_turn),
    ])?;

    let started = harness.store.start(&request(
        codex()?,
        "Remember BANANAPHONE. Reply FIXTURE_OK.",
    ))?;
    let before = started.transcript_bytes;

    harness
        .store
        .follow_up(&started.run_id, "What was the secret word?")?;
    let page = harness.store.page(&started.run_id, before, 1_000_000)?;

    assert_that!(page.text, contains_substring("Turn 2 — question"));
    assert_that!(page.text, contains_substring("BANANAPHONE"));
    assert_that!(page.text, not(contains_substring("Turn 1 — question")));
    assert_that!(page.text, not(contains_substring("FIXTURE_OK")));
    Ok(())
}

/// A turn whose delegate died had done something, and so was interrupted, when all it did was start
/// a command, or leave its closing message to its file.
#[gtest]
fn a_command_begun_or_a_late_reply_makes_a_dead_turn_an_interrupted_one() -> Result<()> {
    let session = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"turn.started"}
    "#};
    let command = indoc::indoc! {r#"
        {"type":"item.started","item":{"id":"i0","type":"command_execution","command":"make","aggregated_output":"","exit_code":null,"status":"in_progress"}}
    "#};
    let late_reply = Script {
        last_message_on_departure: Some("1. read 2. fix".to_owned()),
        ..Script::leaves_after(session, 1)
    };
    for (script, kind) in [
        (Script::exited(session, "", 137), FailureKind::LaunchFailed),
        (
            Script::exited(format!("{session}{command}"), "", 137),
            FailureKind::Interrupted,
        ),
        (late_reply, FailureKind::Interrupted),
    ] {
        let harness = harness([script])?;
        let started = harness.store.start(&request(codex()?, "review this"))?;
        let settled = harness.store.status(&started.run_id)?;
        expect_that!(
            settled.outcome,
            matches_pattern!(Outcome::Failed {
                kind: eq(&kind),
                detail: anything()
            })
        );
    }
    Ok(())
}

/// A follow-up must not silently start a fresh conversation.
#[gtest]
fn a_follow_up_is_refused_when_there_is_nothing_to_resume() -> Result<()> {
    let harness = harness([Script::exited("", "claude: command not found\n", 127)])?;
    let started = harness.store.start(&request(claude()?, "review this"))?;
    assert_that!(
        started.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::LaunchFailed),
            detail: anything()
        })
    );

    let refused = harness.store.follow_up(&started.run_id, "and now?");
    assert_that!(refused.map(|_| ()), err(anything()));
    // Only the original launch happened; no second child was started against a dead session.
    assert_that!(harness.launcher.launches(), len(eq(1)));
    Ok(())
}

/// A turn whose stream has ended but whose delegate is still there is not continued until the
/// delegate leaves, because both CLIs save the session a follow-up resumes on their way out.
#[gtest]
fn a_follow_up_waits_for_the_delegate_to_leave() -> Result<()> {
    // The first child answers and stays, as a CLI still saving its session does; the second is
    // the follow-up's.
    let harness = harness([
        Script::running(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request(codex()?, "review this"))?;
    assert_that!(started.outcome, matches_pattern!(Outcome::Completed { .. }));

    // Answered, and not yet resumable: a follow-up now is refused, and launches nothing.
    assert_that!(started.resumable, eq(false));
    assert_that!(
        harness
            .store
            .follow_up(&started.run_id, "and the session code?"),
        err(matches_pattern!(RunError::NotResumable(eq(
            &NotResumable::AwaitingDelegateExit {
                run_id: started.run_id.clone()
            }
        ))))
    );
    assert_that!(harness.launcher.launches(), len(eq(1)));

    // Once the delegate has gone, the same follow-up is a new turn.
    harness
        .launcher
        .terminate(harness.launcher.launch_handle(0));
    assert_that!(harness.store.status(&started.run_id)?.resumable, eq(true));
    let followed = harness
        .store
        .follow_up(&started.run_id, "and the session code?")?;
    assert_that!(followed.turns, eq(2));
    Ok(())
}

/// A delegate agentmux cannot identify may be the one still saving, so a follow-up waits until
/// nothing holds its pid.
#[gtest]
fn a_follow_up_waits_for_a_delegate_it_cannot_identify() -> Result<()> {
    let harness = harness([
        Script::unidentifiable(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request(codex()?, "review this"))?;

    // Unknown is not gone: the follow-up is refused, and launches nothing.
    assert_that!(
        harness
            .store
            .follow_up(&started.run_id, "and the session code?"),
        err(matches_pattern!(RunError::NotResumable(eq(
            &NotResumable::AwaitingDelegateExit {
                run_id: started.run_id.clone()
            }
        ))))
    );
    assert_that!(harness.launcher.launches(), len(eq(1)));

    // Once the pid is free, the same follow-up is a new turn.
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let followed = harness
        .store
        .follow_up(&started.run_id, "and the session code?")?;
    assert_that!(followed.turns, eq(2));
    Ok(())
}

/// Every turn records which release of the delegate's CLI, and of agentmux, wrote its capture,
/// so a capture that reads differently can be traced to the release that wrote it.
#[gtest]
fn a_turn_records_the_versions_that_wrote_it() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "review this"))?;

    let record = std::fs::read_to_string(
        harness
            .store
            .root()
            .join("runs")
            .join(started.run_id.as_str())
            .join("turns/0001/invocation.json"),
    )?;
    let record = serde_json::from_str::<serde_json::Value>(&record)?;

    // The scripted launcher answers for the CLI it stands in for.
    assert_that!(
        record["cli_version"],
        eq(&serde_json::json!("codex (scripted)"))
    );
    assert_that!(
        record["agentmux_version"],
        eq(&serde_json::json!(env!("CARGO_PKG_VERSION")))
    );
    Ok(())
}

/// A CLI that exits cleanly but says nothing is drift, and must not read as a silent success.
#[gtest]
fn a_clean_exit_with_no_completion_event_is_not_a_success() -> Result<()> {
    let harness = harness([Script::completed("{\"type\":\"turn.started\"}\n")])?;
    let status = harness.store.start(&request(codex()?, "review this"))?;
    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Unclassified),
            detail: anything()
        })
    );
    Ok(())
}

/// `tail` pages the same rendered bytes `result` returns, and the cursor only ever moves forward.
#[gtest]
fn a_transcript_cursor_only_moves_forward() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CLAUDE_STOP_HOOK)])?;
    let started = harness
        .store
        .start(&request(claude()?, "Reply with exactly: THE_REPORT_BODY"))?;

    let mut cursor = 0;
    let mut assembled = String::new();
    loop {
        let page = harness.store.page(&started.run_id, cursor, 512)?;
        assembled.push_str(&page.text);
        assert_that!(page.next_offset >= cursor, eq(true));
        if page.at_end {
            break;
        }
        assert_that!(
            page.next_offset > cursor,
            eq(true),
            "a cursor that does not advance loops"
        );
        cursor = page.next_offset;
    }

    let whole = harness.store.page(&started.run_id, 0, 10_000_000)?;
    assert_that!(assembled, eq(&whole.text));
    assert_that!(assembled, contains_substring("THE_REPORT_BODY"));
    Ok(())
}

/// A byte cursor must not split a multi-byte character.
#[gtest]
fn a_transcript_cursor_never_splits_a_character() -> Result<()> {
    let unicode = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"— ünïcödé — 日本語 — 🎉"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};
    let harness = harness([Script::completed(unicode)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    let mut cursor = 0;
    let mut assembled = String::new();
    loop {
        let page = harness.store.page(&started.run_id, cursor, 7)?;
        assembled.push_str(&page.text);
        if page.at_end {
            break;
        }
        cursor = page.next_offset;
    }
    assert_that!(assembled, contains_substring("— ünïcödé — 日本語 — 🎉"));
    Ok(())
}

/// A consultation can be found again without having kept its id.
#[gtest]
fn recent_consultations_are_listed_newest_first() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let first = harness.store.start(&request(
        codex()?,
        indoc::indoc! {"
            the first question
            with a second line"},
    ))?;
    let second = harness
        .store
        .start(&request(codex()?, "the second question"))?;

    let listed = harness.store.list(10, &ListFilter::default())?;
    assert_that!(listed, len(eq(2)));
    let ids: Vec<String> = listed.iter().map(|r| r.run_id.to_string()).collect();
    assert_that!(
        ids,
        elements_are![
            eq(&second.run_id.to_string()),
            eq(&first.run_id.to_string())
        ]
    );
    assert_that!(
        listed.last().map(|r| r.question.clone()),
        some(eq("the first question"))
    );

    // `since` keeps the consultations created at or after it, its own instant included.
    let since = |instant| ListFilter {
        since: Some(instant),
        ..ListFilter::default()
    };
    assert_that!(
        harness.store.list(10, &since(first.created_at))?,
        len(eq(2))
    );
    assert_that!(
        harness
            .store
            .list(10, &since(second.created_at))?
            .iter()
            .map(|r| r.run_id.to_string())
            .collect::<Vec<_>>(),
        contains(eq(&second.run_id.to_string()))
    );
    assert_that!(
        harness
            .store
            .list(10, &since(second.created_at + chrono::Duration::seconds(1)))?,
        is_empty()
    );
    Ok(())
}

/// `since` accepts an RFC 3339 instant with its offset, and refuses anything else by naming the
/// format it expects.
#[gtest]
fn since_is_an_rfc_3339_instant() -> Result<()> {
    let parsed = agentmux::run::parse_since("2026-10-31T16:00:00+01:00").or_fail()?;
    assert_that!(parsed.to_rfc3339(), eq("2026-10-31T15:00:00+00:00"));

    let refused = agentmux::run::parse_since("16:00").err().or_fail()?;
    assert_that!(
        refused.to_string(),
        all![
            contains_substring("`16:00`"),
            contains_substring("RFC 3339")
        ]
    );
    Ok(())
}

/// A Codex follow-up reports its thread's running total, so the run total is the newest total
/// rather than the sum of every turn's figure, and `status` and `list` say the same.
#[gtest]
fn a_codex_running_total_is_counted_once() -> Result<()> {
    // The happy fixture's thread, carried on: every count at least what the first turn reported.
    let resumed = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"turn.started"}
        {"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"MORE"}}
        {"type":"turn.completed","usage":{"input_tokens":19000,"cached_input_tokens":7040,"cache_write_input_tokens":0,"output_tokens":40,"reasoning_output_tokens":22}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(resumed),
    ])?;
    let started = harness.store.start(&request(codex()?, "review it"))?;
    harness.store.follow_up(&started.run_id, "and the tests")?;
    let status = harness.store.status(&started.run_id)?;

    // The second turn's 19000 is the session's total, of which the first turn spent 14003.
    assert_that!(status.usage.input_tokens, some(eq(19_000)));
    assert_that!(
        status
            .spend
            .tokens
            .iter()
            .map(|spend| spend.amount.input_tokens)
            .collect::<Vec<_>>(),
        elements_are![some(eq(&14_003)), some(eq(&4_997))]
    );
    assert_that!(status.cost_usd, none());
    assert_that!(status.spend.tokens_incomplete, eq(false));
    // The footers still quote what the vendor reported, as they were published.
    let transcript = harness.store.page(&started.run_id, 0, 1_000_000)?.text;
    assert_that!(
        transcript,
        all![
            contains_substring("_Turn 1 completed — 14003 in, 31 out, 22 reasoning_"),
            contains_substring("_Turn 2 completed — 19000 in, 40 out, 22 reasoning_")
        ]
    );
    // The machine-readable form keeps its `usage` keys, now meaning the run total.
    let json = serde_json::to_value(&status).or_fail()?;
    assert_that!(
        json["usage"]["input_tokens"],
        eq(&serde_json::json!(19_000))
    );

    let listed = harness.store.list(10, &ListFilter::default())?;
    assert_that!(
        listed.first().map(|summary| summary.totals.usage),
        some(eq(status.usage))
    );
    Ok(())
}

/// An agy turn reads its question as the one stream-json record agy takes, while the transcript
/// shows the question as asked.
#[gtest]
fn an_agy_turn_reads_its_question_as_a_record() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::AGY_TOOL_USE),
        Script::completed(fixtures::AGY_RESUME),
    ])?;
    let agy = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Agy {
            sandbox: agentmux::delegate::SandboxMode::ReadOnly,
        },
    };
    let started = harness
        .store
        .start(&request(agy, r#"Run `echo "PROBE_B"`."#))?;
    harness.store.follow_up(&started.run_id, "Again?")?;

    let launches = harness.launcher.launches();
    let [first, second] = launches.as_slice() else {
        return fail!("expected two launches, got {}", launches.len());
    };
    // Each child's stdin is its question as one record, quotes escaped, then end of input; the
    // first carries the turn-end notice agentmux adds to a new consultation's question.
    let record: serde_json::Value = serde_json::from_str(&first.question).or_fail()?;
    assert_that!(record["event"], eq(&serde_json::json!("user")));
    assert_that!(
        record["message"]["content"].as_str(),
        some(starts_with(indoc::indoc! {r#"
                Run `echo "PROBE_B"`.

                ---

                Note from agentmux"#}))
    );
    assert_that!(first.question.lines().count(), eq(1));
    assert_that!(first.question, ends_with("\n"));
    assert_that!(
        second.question,
        eq(concat!(
            r#"{"event":"user","message":{"content":"Again?"}}"#,
            "\n"
        ))
    );
    // The transcript shows what was asked, never the record it travelled in.
    let transcript = harness.store.page(&started.run_id, 0, 1_000_000)?.text;
    assert_that!(
        transcript,
        all![
            contains_substring(r#"Run `echo "PROBE_B"`."#),
            not(contains_substring(r#"{"event":"user""#)),
            contains_substring("settings=inherited")
        ]
    );
    Ok(())
}

/// An agy CLI that failed with only its stderr to say why is classified by agy's own reading of
/// its errors: an unknown model is named as such, and an overload is not guessed at from another
/// vendor's wording, which would have agentmux resume the consultation at a cost.
#[gtest]
fn an_agy_failure_told_only_on_stderr_is_classified_as_agy_classifies_it() -> Result<()> {
    for (stderr, expected) in [
        (
            "error: invalid model selection (--model \"gemini-nonexistent-xyz\" --effort \"\")\n",
            FailureKind::ModelUnavailable,
        ),
        (
            "upstream: the model is overloaded\n",
            FailureKind::LaunchFailed,
        ),
    ] {
        let harness = harness([Script::exited("", stderr, 1)])?;
        let agy = Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Agy {
                sandbox: agentmux::delegate::SandboxMode::ReadOnly,
            },
        };
        let started = harness.store.start(&request(agy, "review this"))?;
        assert_that!(
            started.outcome,
            matches_pattern!(Outcome::Failed {
                kind: eq(&expected),
                detail: anything()
            }),
            "{stderr}"
        );
    }
    Ok(())
}

/// An agy turn whose CLI exited in the middle of a reply keeps what it said, after agentmux's note
/// of how it ended.
#[gtest]
fn an_agy_turn_that_died_mid_reply_keeps_what_it_said() -> Result<()> {
    let stream = indoc::indoc! {r#"
        {"event":"init","init":{"model":"gemini-3.8-flash-low"},"conversation_id":"e4c7ded7-2bf0-480b-9326-24191d51e4ba"}
        {"event":"step_update","step_update":{"conversation_id":"e4c7ded7-2bf0-480b-9326-24191d51e4ba","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Half a reply"}}
    "#};
    let harness = harness([Script::exited(stream, "agy: killed\n", 137)])?;
    let agy = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Agy {
            sandbox: agentmux::delegate::SandboxMode::ReadOnly,
        },
    };
    let started = harness.store.start(&request(agy, "review this"))?;

    assert_that!(
        started.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::Interrupted),
            detail: anything()
        })
    );
    let transcript = harness.store.page(&started.run_id, 0, 1_000_000)?.text;
    assert_that!(transcript, contains_substring("Half a reply"));
    Ok(())
}

/// A follow-up cannot move an agy consultation between the user's home and agentmux's own, where
/// it could not resume the conversation the other keeps, and is refused before a turn is claimed.
#[gtest]
fn an_agy_follow_up_cannot_change_its_isolation() -> Result<()> {
    for (started, asked) in [
        (Isolation::Inherit, Isolation::Isolated),
        (Isolation::Isolated, Isolation::Inherit),
    ] {
        let harness = harness([Script::completed(fixtures::AGY_TOOL_USE)])?;
        let agy = Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(started),
            permissions: Permissions::Agy {
                sandbox: agentmux::delegate::SandboxMode::ReadOnly,
            },
        };
        let run = harness.store.start(&request(agy, "review this"))?;
        let refused = harness.store.follow_up_with(
            &run.run_id,
            "Again?",
            &[],
            PermissionOptions {
                isolation: Some(asked),
                ..PermissionOptions::default()
            },
            None,
        );

        assert_that!(
            refused.map(|_| ()),
            err(displays_as(contains_substring(
                "cannot change ignore_user_config"
            ))),
            "{started:?}"
        );
        assert_that!(harness.launcher.launches(), len(eq(1)), "{started:?}");
        assert_that!(
            harness.store.status(&run.run_id)?.turns,
            eq(1),
            "{started:?}"
        );
    }
    Ok(())
}

/// An isolated agy consultation runs every turn in the one home the store keeps for agy, so a
/// follow-up finds the conversation the first turn saved there.
///
/// `status` looks for it in that same home: once the conversation is deleted from it, a follow-up
/// is neither offered nor launched.
#[gtest]
fn an_isolated_agy_consultation_runs_every_turn_in_the_stores_agy_home() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::AGY_TOOL_USE),
        Script::completed(fixtures::AGY_RESUME),
    ])?;
    let agy = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: Some(Isolation::Isolated),
        permissions: Permissions::Agy {
            sandbox: agentmux::delegate::SandboxMode::ReadOnly,
        },
    };
    let started = harness.store.start(&request(agy, "review this"))?;
    harness.store.follow_up(&started.run_id, "Again?")?;

    let home = harness.dir.path().join("agy-home");
    let launches = harness.launcher.launches();
    assert_that!(
        launches
            .iter()
            .map(|launch| launch.env.get("HOME").map(PathBuf::from))
            .collect::<Vec<_>>(),
        elements_are![some(eq(&home)), some(eq(&home))]
    );
    assert_that!(home.is_dir(), eq(true));

    // The conversation is held there, so another follow-up is offered.
    let conversations = home.join(".gemini/antigravity-cli/conversations");
    assert_that!(harness.store.status(&started.run_id)?.resumable, eq(true));

    // Deleted from that home, it is neither offered nor launched.
    std::fs::remove_file(
        agentmux::testing::saved_session(
            Vendor::Agy,
            &conversations,
            "e4c7ded7-2bf0-480b-9326-24191d51e4ba",
        )
        .or_fail()?,
    )?;
    assert_that!(harness.store.status(&started.run_id)?.resumable, eq(false));
    assert_that!(
        harness.store.follow_up(&started.run_id, "And now?"),
        err(matches_pattern!(RunError::NotResumable(eq(
            &NotResumable::SessionUnavailable {
                run_id: started.run_id.clone(),
                store: conversations.clone(),
            }
        ))))
    );
    assert_that!(harness.launcher.launches(), len(eq(2)));
    Ok(())
}

/// An isolated agy turn runs on the user's own agy login: the login file agy keeps in the user's
/// home, as it does on macOS, is copied into the store's agy home before each turn, readable by the
/// user alone, and the copy goes once the user's home holds none.
#[gtest]
fn an_isolated_agy_turn_runs_on_the_users_own_login() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::AGY_TOOL_USE),
        Script::completed(fixtures::AGY_RESUME),
        Script::completed(fixtures::AGY_RESUME),
    ])?;
    let own = harness
        .dir
        .path()
        .join("home/.gemini/antigravity-cli/antigravity-oauth-token");
    std::fs::create_dir_all(own.parent().or_fail()?)?;
    std::fs::write(&own, "the user's login")?;
    let agy = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: Some(Isolation::Isolated),
        permissions: Permissions::Agy {
            sandbox: agentmux::delegate::SandboxMode::ReadOnly,
        },
    };

    let started = harness.store.start(&request(agy, "review this"))?;
    let copy = harness
        .dir
        .path()
        .join("agy-home/.gemini/antigravity-cli/antigravity-oauth-token");
    assert_that!(std::fs::read_to_string(&copy)?, eq("the user's login"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_that!(
            std::fs::metadata(&copy)?.permissions().mode() & 0o777,
            eq(0o600)
        );
    }

    // Signed in again, as another account, the next turn runs on that login.
    std::fs::write(&own, "the user's other login")?;
    harness.store.follow_up(&started.run_id, "And now?")?;
    assert_that!(
        std::fs::read_to_string(&copy)?,
        eq("the user's other login")
    );

    // Signed out of the user's home, the next turn finds no login in its own either.
    std::fs::remove_file(&own)?;
    harness.store.follow_up(&started.run_id, "Again?")?;
    assert_that!(copy.exists(), eq(false));
    Ok(())
}

/// A dedicated agy home carries the machine login and keeps the conversation.
#[gtest]
fn an_agy_follow_up_cannot_move_to_another_account_home() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::AGY_TOOL_USE),
        Script::completed(fixtures::AGY_RESUME),
    ])?;
    let root = harness.dir.path();
    let guarded = root.join("guarded");
    let other = root.join("other");
    std::fs::create_dir(&guarded)?;
    std::fs::create_dir(&other)?;
    // The launcher matches its test directory lexically, while the profile resolves symlinks
    // above it too, including the temporary directory on macOS.
    let conversations = guarded.join(".gemini/antigravity-cli/conversations");
    std::fs::create_dir_all(&conversations)?;
    std::fs::write(
        agentmux::testing::saved_session(
            Vendor::Agy,
            &conversations,
            "e4c7ded7-2bf0-480b-9326-24191d51e4ba",
        )
        .or_fail()?,
        "",
    )?;
    let login = PathBuf::from(".gemini/antigravity-cli/antigravity-oauth-token");
    let own = root.join("home").join(&login);
    std::fs::create_dir_all(own.parent().or_fail()?)?;
    std::fs::write(&own, "the user's login")?;
    let request_home = root.join("request-home");
    let wrong_login = request_home.join(&login);
    std::fs::create_dir_all(wrong_login.parent().or_fail()?)?;
    std::fs::write(&wrong_login, "another login")?;
    let configure = |home: &std::path::Path| {
        agentmux::testing::write_config_file(
            root.join("home/agentmux.toml"),
            indoc::formatdoc! {r#"
                [launch]
                request_env = ["HOME"]

                [accounts.agy.guarded]
                config_dir = {home:?}
            "#},
        )
    };
    let profile = cfg_select! {
        unix => {{
            let link = root.join("profile");
            std::os::unix::fs::symlink(&guarded, &link)?;
            link
        }}
        _ => guarded.clone(),
    };
    configure(&profile)?;
    let agy = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Named(AccountAlias::parse("guarded").or_fail()?),
        isolation: None,
        permissions: Permissions::Agy {
            sandbox: SandboxMode::ReadOnly,
        },
    };
    let mut launch = request(agy, "review this");
    launch
        .env
        .insert("HOME".to_owned(), request_home.display().to_string());
    let started = harness.store.start(&launch)?;
    assert_that!(
        std::fs::read_to_string(guarded.join(&login))?,
        eq("the user's login")
    );
    harness.store.follow_up(&started.run_id, "Again?")?;
    assert_that!(harness.store.status(&started.run_id)?.resumable, eq(true));

    cfg_select! {
        unix => {
            std::fs::remove_file(&profile)?;
            std::os::unix::fs::symlink(&other, &profile)?;
        }
        _ => {
            configure(&other)?;
        }
    }
    let status = harness.store.status(&started.run_id)?;
    assert_that!(
        status.follow_up_refused,
        some(contains_substring("agy's home changed"))
    );
    assert_that!(
        harness.store.follow_up(&started.run_id, "Again?"),
        err(matches_pattern!(RunError::NotResumable(eq(
            &NotResumable::AgyHomeChanged {
                run_id: started.run_id,
            }
        ))))
    );
    assert_that!(other.join(login).exists(), eq(false));
    assert_that!(harness.launcher.launches(), len(eq(2)));
    Ok(())
}

/// A label given at `start` names the consultation everywhere a caller looks, a follow-up's own
/// label takes over from its turn on, and a follow-up that names none keeps the current one.
#[gtest]
#[tokio::test]
async fn a_label_follows_the_consultation_until_a_follow_up_renames_it() -> Result<()> {
    let flagged = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"partial"}}
        {"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk"}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(flagged),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let label = |text: &str| RunLabel::parse(text).or_fail();

    // Started labelled, renamed by one follow-up, kept by the next.
    let mut labelled = request(codex()?, "review it");
    labelled.label = Some(label("REVIEW CRD G1")?);
    let started = harness.store.start(&labelled)?;
    assert_that!(started.label, some(eq(&label("REVIEW CRD G1")?)));
    let renamed = harness.store.follow_up_with(
        &started.run_id,
        "review the rework",
        &[],
        PermissionOptions::default(),
        Some(&label("RE-REVIEW after rework")?),
    )?;
    assert_that!(renamed.label, some(eq(&label("RE-REVIEW after rework")?)));
    let kept = harness.store.follow_up(&started.run_id, "and the tests")?;
    assert_that!(kept.label, some(eq(&label("RE-REVIEW after rework")?)));
    let unlabelled = harness.store.start(&request(codex()?, "another"))?;
    assert_that!(unlabelled.label, none());

    // Each turn's label is the one it was given or inherited, whichever turn is asked about.
    for (turn, expected) in [
        (1, "REVIEW CRD G1"),
        (2, "RE-REVIEW after rework"),
        (3, "RE-REVIEW after rework"),
    ] {
        let settled = harness
            .store
            .wait_for_settlement(&harness.store.pin_turn(&started.run_id, Some(turn))?)
            .await?;
        assert_that!(
            harness.store.turn_label(&settled)?,
            some(eq(&label(expected)?)),
            "turn {turn}"
        );
    }

    // The transcript says where the purpose changed, under the turns that were given a label.
    let transcript = harness.store.page(&started.run_id, 0, 1_000_000)?.text;
    assert_that!(transcript.matches("> **Label:** ").count(), eq(2));
    assert_that!(
        transcript,
        contains_substring("> **Label:** RE-REVIEW after rework")
    );

    // `list` finds the consultation by its current label, ignoring case, before applying its
    // limit, and by its newest turn's state.
    let listed = |limit: usize, filter: ListFilter| -> Result<Vec<String>> {
        Ok(harness
            .store
            .list(limit, &filter)?
            .into_iter()
            .map(|summary| summary.run_id.to_string())
            .collect())
    };
    let started_id = started.run_id.to_string();
    let by_label = |needle: &str| ListFilter {
        label: Some(needle.to_owned()),
        ..ListFilter::default()
    };
    assert_that!(
        listed(1, by_label("after REWORK"))?,
        elements_are![eq(&started_id)]
    );
    assert_that!(listed(10, by_label("crd g1"))?, is_empty());
    let by_state = |state: TurnState| ListFilter {
        state: Some(state),
        ..ListFilter::default()
    };
    assert_that!(
        listed(1, by_state(TurnState::Failed))?,
        elements_are![eq(&started_id)]
    );
    assert_that!(
        listed(10, by_state(TurnState::Completed))?,
        elements_are![eq(&unlabelled.run_id.to_string())]
    );

    // One listing carries what a heartbeat needs of each consultation.
    let summaries = harness.store.list(1, &by_label("review"))?;
    let summary = summaries.first().or_fail()?;
    assert_that!(summary.label, some(eq(&label("RE-REVIEW after rework")?)));
    // As `status` reports it: the working directory is recorded absolute, which on Windows
    // puts a drive in front of this one.
    assert_that!(summary.cwd, eq(&started.cwd));
    assert_that!(summary.model.as_str(), eq("gpt-6-astra"));
    assert_that!(
        summary.effort.as_ref().map(Effort::as_str),
        some(eq("high"))
    );
    assert_that!(summary.turns, eq(3));
    assert_that!(
        summary.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::ContentFlagged),
            ..
        })
    );
    assert_that!(summary.last_activity, some(anything()));
    Ok(())
}

/// Everything a caller needs to poll a long review is in `status`.
#[gtest]
fn status_surfaces_drift_and_hook_interference() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CLAUDE_STOP_HOOK),
        Script::completed(fixtures::CLAUDE_STOP_HOOK),
    ])?;
    // An isolated run loads no hook, so one that reopened it is a surprise.
    let isolated = Delegate {
        isolation: Some(Isolation::Isolated),
        ..claude()?
    };
    let started = harness.store.start(&request(isolated, "q"))?;
    let status = harness.store.status(&started.run_id)?;
    // A run that took the default loads the user's settings, and their hook is expected.
    let defaulted = harness.store.start(&request(claude()?, "q"))?;
    assert_that!(
        harness.store.status(&defaulted.run_id)?.hook_reopening,
        some(eq(HookReopening::Expected))
    );

    assert_that!(status.hook_reopening, some(eq(HookReopening::Unexpected)));
    assert_that!(status.unrecognised, eq(&UnrecognisedEvents::default()));
    assert_that!(status.message_count, gt(2));
    assert_that!(status.transcript_bytes, gt(0));
    assert_that!(status.transcript_path.is_file(), eq(true));
    assert_that!(status.events_path.is_file(), eq(true));
    Ok(())
}

/// Waiting is capped and never destroys a run.
#[gtest]
#[tokio::test]
async fn waiting_past_the_cap_leaves_the_consultation_running() -> Result<()> {
    let harness = harness([Script::running("{\"type\":\"turn.started\"}\n")])?;
    let started = harness
        .store
        .start(&request(codex()?, "a ninety minute review"))?;

    harness
        .store
        .wait_until_terminal(&started.run_id, Duration::from_millis(50))
        .await?;
    let waited = harness.store.status(&started.run_id)?;
    assert_that!(waited.outcome, matches_pattern!(Outcome::Running));
    assert_that!(waited.run_id, eq(&started.run_id));
    Ok(())
}

/// Backdates a run: its recorded creation time, and, with `captures`, its first turn's capture
/// files, which are what the sweep's clock runs from.
fn age_run(store: &RunStore, run_id: &RunId, days: u64, captures: bool) -> Result<()> {
    let run = store.root().join("runs").join(run_id.as_str());
    let path = run.join("meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).or_fail()?).or_fail()?;
    let created_at = chrono::Utc::now() - chrono::Duration::days(i64::try_from(days).or_fail()?);
    meta.as_object_mut().or_fail()?.insert(
        "created_at".to_owned(),
        serde_json::json!(created_at.to_rfc3339()),
    );
    std::fs::write(&path, serde_json::to_string(&meta).or_fail()?).or_fail()?;
    if captures {
        let long_ago = std::time::SystemTime::now() - Duration::from_hours(days * 24);
        for capture in ["events.jsonl", "stderr.log"] {
            std::fs::File::options()
                .write(true)
                .open(run.join("turns/0001").join(capture))
                .or_fail()?
                .set_modified(long_ago)
                .or_fail()?;
        }
    }
    Ok(())
}

/// A finished `ttl` run is swept once its delegate has written nothing for the window.
///
/// A kept run, a running one, one that has answered but whose child is still there, and one whose
/// delegate wrote recently are not, however long ago they started.
#[gtest]
fn the_sweep_keeps_what_must_be_kept() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
        Script::running(indoc::indoc! {r#"
            {"type":"turn.started"}
        "#}),
        Script::running(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let expiring = harness.store.start(&request(codex()?, "old"))?.run_id;
    let kept = harness
        .store
        .start(&StartRequest {
            retention: Retention::UntilReleased,
            ..request(codex()?, "kept")
        })?
        .run_id;
    let running = harness
        .store
        .start(&request(codex()?, "still going"))?
        .run_id;
    let answered_alive = harness.store.start(&request(codex()?, "answered"))?.run_id;
    let recently_written = harness.store.start(&request(codex()?, "recent"))?.run_id;
    let aged = [&expiring, &kept, &running, &answered_alive];
    let default_window = agentmux::config::Config::default().sweep_after();

    // Started long ago, but its delegate's files are fresh.
    age_run(&harness.store, &recently_written, 30, false)?;

    // Six days since the delegate last wrote: inside the default week.
    for run_id in aged {
        age_run(&harness.store, run_id, 6, true)?;
    }
    assert_that!(harness.store.sweep(default_window)?, eq(0));

    // Eight days: past the default week, but inside a longer configured window.
    for run_id in aged {
        age_run(&harness.store, run_id, 8, true)?;
    }
    assert_that!(harness.store.sweep(Duration::from_hours(9 * 24))?, eq(0));

    // Past the default week, only the finished run whose child has gone is swept.
    assert_that!(harness.store.sweep(default_window)?, eq(1));
    assert_that!(
        harness.store.status(&answered_alive).map(|_| ()),
        ok(anything())
    );

    // Once the answered run's child has gone, it is swept too.
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(3));
    assert_that!(harness.store.sweep(default_window)?, eq(1));

    for run_id in [&expiring, &answered_alive] {
        assert_that!(harness.store.status(run_id).map(|_| ()), err(anything()));
    }
    for run_id in [&kept, &running, &recently_written] {
        assert_that!(harness.store.status(run_id).map(|_| ()), ok(anything()));
    }
    Ok(())
}

/// A cancelled consultation must not offer a follow-up.
///
/// Its session id survives cancellation and resuming it would technically work — it would
/// continue a delegate that was killed part-way through a thought, which is never what a caller
/// means.
#[gtest]
#[tokio::test]
async fn a_cancelled_consultation_is_not_resumable() -> Result<()> {
    let partial = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"turn.started"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"halfway through"}}
    "#};
    let harness = harness([Script::running(partial)])?;
    let started = harness.store.start(&request(codex()?, "long review"))?;

    let cancelled = harness.store.cancel(&started.run_id).await?;
    assert_that!(cancelled.resumable, eq(false));
    assert_that!(
        harness
            .store
            .follow_up(&started.run_id, "and now?")
            .map(|_| ()),
        err(anything())
    );
    // Everything collected is still there.
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(page.text, contains_substring("halfway through"));
    Ok(())
}

/// Drift must reach `status`, not only the fold.
#[gtest]
fn status_reports_an_unrecognised_event() -> Result<()> {
    let drifted = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"a_shape_nobody_has_seen","payload":1}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"the answer"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};
    let harness = harness([Script::completed(drifted)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let status = harness.store.status(&started.run_id)?;

    assert_that!(status.unrecognised.total(), eq(1));
    assert_that!(
        status.unrecognised.summary(),
        some(contains_substring("a_shape_nobody_has_seen"))
    );
    // And the transcript tells a reader the same thing, so it survives being read from the file.
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(page.text, contains_substring("did not recognise"));
    Ok(())
}

/// A report the event stream lost is recovered from the file the CLI writes itself.
#[gtest]
fn a_report_missing_from_the_stream_is_recovered_from_the_last_message_file() -> Result<()> {
    // A turn that completed but whose reply never appeared as an event, which is what a renamed
    // `agent_message` produces.
    // The rename is also counted as drift, and the two always arrive together: recovery only
    // fires when the stream carried no reply, and the only ways that happens — a renamed item
    // type or malformed lines — are both counted.
    // A fixture without the drift note would leave the ordering this test exists to check
    // untested.
    // Still running when the file lands, as codex is: it writes the file on its way out, and a
    // turn whose delegate has gone is settled with whatever it had recovered by then.
    let harness = harness([Script::running(indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"assistant_message","text":"the findings, in full"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#})])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    // What a caller would already have seen, and paged past, before the file appeared.
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let before_recovery = page.text;

    // The codex process writes this file directly, so it survives what the stream does not.
    let last = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/last-message.md");
    std::fs::write(&last, "the findings, in full")?;

    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(page.text, contains_substring("the findings, in full"));
    assert_that!(page.text, contains_substring("recovered"));
    // The drift note is part of what was already handed out, so it must still be above.
    assert_that!(page.text, contains_substring("did not recognise"));

    // Codex writes that file about 228 ms after its terminal event reaches stdout, so a caller
    // can already hold a cursor past everything whose content was final at that event — the
    // footer and the drift note both.
    // The recovered text must therefore append, never appear above bytes already handed out.
    assert_that!(
        page.text.starts_with(&before_recovery),
        eq(true),
        "recovering a report rewrote bytes a caller may already have paged past"
    );

    // Once the delegate has gone the turn settles with the recovered reply, and reads the same.
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let status = harness.store.status(&started.run_id)?;
    assert_that!(status.settled, eq(true));
    let settled = harness.store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(settled.text, eq(&page.text));
    Ok(())
}

/// A child that flushes its terminal event as it exits must not be recorded as a failure.
///
/// agentmux reads the capture file and then observes the process, and those are two different
/// instants.
/// A child that writes its `turn.completed` in between would be settled on the older read, which
/// records `failed (launch failed)` and renders a failure footer.
/// The next call, reading the complete stream, would render `completed` with the report where
/// that footer had been.
/// Every byte offset a `tail` loop had already taken would then point into rewritten text.
#[gtest]
fn a_terminal_event_flushed_as_the_child_exits_is_not_settled_as_a_failure() -> Result<()> {
    let started_only = "{\"type\":\"thread.started\",\"thread_id\":\"01a0\"}\n";
    let flushed_at_exit = indoc::indoc! {r#"
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"the findings"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};
    let harness = harness([Script::flushes_as_it_exits(started_only, flushed_at_exit)])?;

    // The very first status is the one that races: the store folds a stream with no terminal
    // event, then asks about a child that has just finished writing one.
    let status = harness.store.start(&request(codex()?, "q"))?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));

    let page = harness.store.page(&status.run_id, 0, 1_000_000)?;
    assert_that!(page.text, contains_substring("the findings"));
    assert_that!(page.text, not(contains_substring("launch failed")));

    // And the second read agrees with the first, byte for byte.
    let again = harness.store.page(&status.run_id, 0, 1_000_000)?;
    assert_that!(again.text, eq(&page.text));
    Ok(())
}

/// The rendered transcript may only ever grow at its end, because `tail` hands out byte offsets.
#[gtest]
fn the_rendered_transcript_only_grows_at_its_end() -> Result<()> {
    let harness = harness([Script::running(indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"turn.started"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"first finding"}}
    "#})])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    let page = harness.store.page(&started.run_id, 0, usize::MAX)?;
    let mut previous = page.text;
    let events = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/events.jsonl");

    // Grow the stream the way a live child would, one event at a time.
    for extra in [
        r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"second finding"}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#,
    ] {
        let mut stream = std::fs::read_to_string(&events)?;
        stream.push_str(extra);
        stream.push('\n');
        std::fs::write(&events, &stream)?;

        let page = harness.store.page(&started.run_id, 0, usize::MAX)?;
        let now = page.text;
        assert_that!(
            now.starts_with(&previous),
            eq(true),
            "the render rewrote bytes a caller may already hold a cursor past"
        );
        previous = now;
    }
    assert_that!(previous, contains_substring("second finding"));
    Ok(())
}

/// A capture file that ends mid-character must not lose the messages before it.
///
/// A live child is appending, so the file routinely ends mid-line and sometimes mid-character.
/// Decoding the whole file as UTF-8 fails on that fragment, and treating the failure as "no
/// events" would shrink the rendered transcript and clamp an outstanding cursor backwards — the
/// messages would vanish and then reappear when the child finished the character.
#[gtest]
fn a_capture_file_ending_mid_character_keeps_everything_before_it() -> Result<()> {
    let harness = harness([Script::running(indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"the first finding"}}
    "#})])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let before = page.text;
    assert_that!(before, contains_substring("the first finding"));

    // Append a line that stops halfway through a four-byte character, as a partial write does.
    let events = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/events.jsonl");
    let mut bytes = std::fs::read(&events)?;
    bytes.extend_from_slice(br#"{"type":"item.completed","item":{"text":"celebra"#);
    bytes.extend_from_slice(&"🎉".as_bytes()[..2]);
    std::fs::write(&events, &bytes)?;

    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let after = page.text;
    assert_that!(after, contains_substring("the first finding"));
    assert_that!(
        after.starts_with(&before),
        eq(true),
        "the transcript shrank"
    );
    Ok(())
}

/// A page size smaller than one character must still advance the cursor.
///
/// Every turn heading contains an em dash, so a caller that picks a small `max_bytes` would page
/// forever on a three-byte character: an empty slice, an unchanged cursor, and a loop that never
/// reaches the report.
#[gtest]
fn a_page_smaller_than_one_character_still_makes_progress() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    let mut cursor = 0;
    let mut steps = 0;
    loop {
        let page = harness.store.page(&started.run_id, cursor, 1)?;
        assert_that!(
            page.next_offset > cursor,
            eq(true),
            "the cursor stalled at byte {cursor}"
        );
        cursor = page.next_offset;
        steps += 1;
        if page.at_end || steps > 20_000 {
            break;
        }
    }
    assert_that!(
        page_reached_end(&harness, &started.run_id, cursor)?,
        eq(true)
    );
    Ok(())
}

/// A page read from the end is the transcript's last bytes, ends at its end and never holds more
/// than was asked for.
///
/// Every turn heading contains an em dash, so most window sizes land inside a character at least
/// once; the page then starts at the next one rather than growing past `max_bytes`.
#[gtest]
fn a_page_from_the_end_is_the_newest_bytes_and_never_more() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let (_, whole) = harness.store.view(&started.run_id, 0, usize::MAX)?;

    for max_bytes in 1..=whole.text.len() + 2 {
        let (_, page) = harness.store.view_end(&started.run_id, max_bytes)?;
        // A page is measured in bytes, which no matcher of a String counts.
        // ast-grep-ignore: prefer-len-matcher
        assert_that!(page.text.len(), le(max_bytes), "max_bytes {max_bytes}");
        assert_that!(
            whole.text,
            ends_with(page.text.as_str()),
            "max_bytes {max_bytes}"
        );
        // Within one character of the window, and its cursor follows on from the end.
        assert_that!(page.text.len() + 3, ge(max_bytes.min(whole.text.len())));
        assert_that!(page.next_offset, eq(whole.total_bytes));
        assert_that!(page.at_end, eq(true));
    }
    Ok(())
}

fn page_reached_end(harness: &Harness, run_id: &RunId, cursor: u64) -> Result<bool> {
    let page = harness.store.page(run_id, cursor, 1)?;
    Ok(page.at_end)
}

/// Each turn owns its own capture files, and a claimed turn is never launched into twice.
///
/// Turn directories are how `fold_run` counts turns, so a caller that creates one is already
/// visible to the next fold.
/// What remains is the window where two callers fold before either creates anything: both compute
/// the same index, and a forgiving directory create would let both spawn a paid child into one
/// capture file — mixed replies under one question, and everything after the first terminal event
/// lost from the fold.
/// `launch_turn` uses `create_dir`, so the create is the claim and the loser gets an error
/// instead of a second bill.
///
/// That interleaving cannot be forced from outside the crate without a seam that exists only for
/// the test, so what is asserted here is the invariant it protects: separate turns, separate
/// files, never shared.
#[gtest]
fn every_turn_owns_its_own_capture_files() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness
        .store
        .start(&request(codex()?, "the original brief"))?;
    harness
        .store
        .follow_up(&started.run_id, "first follow-up")?;
    let third = harness
        .store
        .follow_up(&started.run_id, "second follow-up")?;
    assert_that!(third.turns, eq(3));

    let turns = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns");
    let questions: Vec<String> = (1..=3)
        .map(|number| std::fs::read_to_string(turns.join(format!("{number:04}/question.md"))))
        .collect::<std::result::Result<_, _>>()?;
    // Only the first question carries agentmux's notice about what a turn leaves running: the
    // follow-ups continue the session that already holds it.
    let first = indoc::formatdoc! {"
        the original brief

        ---

        {TURN_END_NOTICE}"
    };
    assert_that!(
        questions,
        elements_are![eq(&first), eq("first follow-up"), eq("second follow-up")]
    );
    // What each child read on its stdin is exactly what its turn's question file holds.
    let delivered: Vec<String> = harness
        .launcher
        .launches()
        .into_iter()
        .map(|launch| launch.question)
        .collect();
    assert_that!(delivered, eq(&questions));

    // Three children, three capture files, no sharing.
    let events: std::collections::BTreeSet<_> = harness
        .launcher
        .launches()
        .into_iter()
        .map(|launch| launch.events)
        .collect();
    assert_that!(events, len(eq(3)));
    Ok(())
}

/// A rate limit on a follow-up must not lock a caller out of a conversation that still exists.
///
/// Failure category says what went wrong, not when.
/// Turn one succeeded and its session is intact, so deciding resumability from the newest turn's
/// category alone would refuse every further follow-up permanently.
#[gtest]
fn a_rate_limited_follow_up_leaves_the_consultation_resumable() -> Result<()> {
    let rate_limited = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"turn.failed","error":{"message":"rate limit reached for this account"}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(rate_limited),
    ])?;
    let started = harness
        .store
        .start(&request(codex()?, "the original brief"))?;

    let followed = harness.store.follow_up(&started.run_id, "and now?")?;
    assert_that!(
        followed.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&FailureKind::RateLimited),
            detail: anything()
        })
    );
    // Turn one's answer is still there and its session is still open, so trying again is allowed.
    assert_that!(followed.resumable, eq(true));
    // And the earlier success is not hidden by the newer failure, nor the reverse.
    assert_that!(followed.turns, eq(2));
    Ok(())
}

/// Each rate-limited turn reports the figures probed when it failed, not those a turn before it
/// cached: a consultation refused on its 5-hour window and later on its weekly one is told about
/// the window that refused it.
#[gtest]
fn each_rate_limited_turn_is_probed_for_its_own_figures() -> Result<()> {
    use agentmux::quota::{Observation, Origin, ProbeRequest, QuotaProbe};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A probe that numbers its answers.
    #[derive(Debug, Default)]
    struct CountingProbe(AtomicU32);
    impl QuotaProbe for CountingProbe {
        fn probe(&self, _request: &ProbeRequest<'_>) -> Observation {
            Observation::Reported {
                origin: Origin::Live,
                payload: serde_json::json!({ "probe": self.0.fetch_add(1, Ordering::SeqCst) }),
            }
        }
    }
    let probed = |status: &agentmux::run::RunStatus| -> Vec<serde_json::Value> {
        status
            .quota
            .iter()
            .filter_map(|account| match &account.observation {
                Observation::Reported { payload, .. } => Some(payload.clone()),
                Observation::Unavailable { .. } => None,
            })
            .collect()
    };

    let rate_limited = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"turn.failed","error":{"message":"rate limit reached for this account"}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(rate_limited),
        Script::completed(rate_limited),
    ])?;
    let store = harness
        .store
        .with_quota_probe(Arc::new(CountingProbe::default()));
    let started = store.start(&request(codex()?, "the original brief"))?;

    let first = store.follow_up(&started.run_id, "and now?")?;
    // Read again, as a caller polling `status` does: the figures are not probed twice.
    let first_again = store.status(&started.run_id)?;
    let second = store.follow_up(&started.run_id, "and now?")?;

    assert_that!(
        probed(&first),
        elements_are![eq(&serde_json::json!({"probe": 0}))]
    );
    assert_that!(probed(&first_again), eq(&probed(&first)));
    assert_that!(
        probed(&second),
        elements_are![eq(&serde_json::json!({"probe": 1}))]
    );
    Ok(())
}

/// A child that finished in the moment before the signal landed is reported as having finished.
///
/// Cancellation records the child's departure, not the caller's wish, so whatever the child wrote
/// before it went is part of the consultation — and a delegate that had already delivered its
/// answer is not made to look interrupted.
#[gtest]
#[tokio::test]
async fn a_child_that_finishes_as_it_is_stopped_is_reported_finished() -> Result<()> {
    let harness = harness([Script::flushes_when_stopped(
        indoc::indoc! {r#"
            {"type":"thread.started","thread_id":"01a0"}
            {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"partial"}}
        "#},
        indoc::indoc! {r#"
            {"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"the rest"}}
            {"type":"turn.completed","usage":{"input_tokens":1}}
        "#},
    )])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    assert_that!(started.outcome, matches_pattern!(Outcome::Running));

    let cancelled = harness.store.cancel(&started.run_id).await?;
    assert_that!(
        cancelled.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(cancelled.resumable, eq(true));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(page.text, contains_substring("the rest"));
    assert_that!(page.text, not(contains_substring("cancelled")));
    Ok(())
}

/// A failure the CLI reports while its turn is being cancelled, as agy reports its stop as
/// `interrupted`, is not published: the turn reads as running until the cancellation decides, and
/// the cancelled transcript only extends what was read meanwhile.
#[gtest]
#[tokio::test]
async fn a_failure_reported_while_cancelling_is_not_published() -> Result<()> {
    let harness = harness([Script::running(indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"partial"}}
    "#})])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let turn = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001");

    // The moment between the CLI reporting its stop and the cancellation's record.
    std::fs::write(turn.join("cancelling"), "").or_fail()?;
    let mut events = std::fs::OpenOptions::new()
        .append(true)
        .open(turn.join("events.jsonl"))
        .or_fail()?;
    std::io::Write::write_all(
        &mut events,
        b"{\"type\":\"turn.failed\",\"error\":{\"message\":\"interrupted\"}}\n",
    )
    .or_fail()?;
    let meanwhile = harness.store.page(&started.run_id, 0, usize::MAX)?;
    assert_that!(
        harness.store.status(&started.run_id)?.outcome,
        matches_pattern!(Outcome::Running)
    );
    assert_that!(meanwhile.text, not(contains_substring("interrupted")));

    let cancelled = harness.store.cancel(&started.run_id).await?;
    assert_that!(cancelled.outcome, matches_pattern!(Outcome::Cancelled));
    let settled = harness.store.page(&started.run_id, 0, usize::MAX)?;
    assert_that!(settled.text, starts_with(meanwhile.text.as_str()));
    Ok(())
}

/// Nothing written after a cancellation was recorded is part of the consultation.
///
/// The cancelled footer is the last thing the transcript says, and a caller may already hold a
/// cursor past it.
/// A child that somehow outlives the kill and keeps writing must not be able to move that footer,
/// so the fold reads only as much of the capture as existed when the cancellation was recorded.
#[gtest]
#[tokio::test]
async fn a_cancelled_transcript_is_frozen_at_the_cancellation() -> Result<()> {
    let harness = harness([Script::running(indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"partial"}}
    "#})])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let cancelled = harness.store.cancel(&started.run_id).await?;
    assert_that!(cancelled.outcome, matches_pattern!(Outcome::Cancelled));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let published = page.text;
    // What the delegate said before the cancellation is kept.
    assert_that!(published, contains_substring("partial"));

    // Something survived the kill and kept writing.
    let events = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/events.jsonl");
    let mut stream = std::fs::read_to_string(&events)?;
    stream.push_str(indoc::indoc! {r#"
        {"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"from beyond"}}
        {"type":"turn.completed","usage":{"input_tokens":1}}
    "#});
    std::fs::write(&events, stream)?;

    let after = harness.store.status(&started.run_id)?;
    assert_that!(after.outcome, matches_pattern!(Outcome::Cancelled));
    assert_that!(after.resumable, eq(false));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let again = page.text;
    assert_that!(again, eq(&published));
    assert_that!(again, not(contains_substring("from beyond")));
    Ok(())
}

/// A start that is refused leaves nothing behind for `list` to report.
///
/// The run directory is made before the delegate is launched, and a launch can be refused for a
/// mistyped alias.
/// Left in place, that directory would fold to a consultation with no turns — which is "running"
/// as far as the sweep is concerned — and `list` would show a phantom for ever.
#[gtest]
fn a_refused_start_leaves_no_phantom_consultation() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CLAUDE_HAPPY)])?;
    let refused = harness.store.start(&request(
        Delegate {
            model: ModelId::parse("claude-opus-5").or_fail()?,
            effort: Some(Effort::parse("xhigh").or_fail()?),
            account: AccountChoice::Named(AccountAlias::parse("nobody").or_fail()?),
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        "q",
    ));
    assert_that!(refused.map(|_| ()), err(anything()));
    assert_that!(harness.launcher.launches(), is_empty());
    assert_that!(harness.store.list(10, &ListFilter::default())?, is_empty());
    assert_that!(
        harness
            .store
            .sweep(agentmux::config::Config::default().sweep_after())?,
        eq(0)
    );
    Ok(())
}

/// Only turns before the newest that failed are earlier failures.
///
/// The newest turn's own failure is the outcome, so listing it again would report it twice; a
/// completed turn between two failures is not one; and a single turn has no earlier turns at all.
#[gtest]
fn earlier_failures_are_the_failed_turns_before_the_newest() -> Result<()> {
    let flagged = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
        {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"findings"}}
        {"type":"turn.failed","error":{"message":"ERROR: This content was flagged for possible cybersecurity risk"}}
    "#};
    let harness = harness([
        Script::completed(flagged),
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(flagged),
    ])?;

    // One turn, failed: that is the outcome, and nothing came before it.
    let started = harness.store.start(&request(codex()?, "q"))?;
    assert_that!(started.outcome, matches_pattern!(Outcome::Failed { .. }));
    assert_that!(started.earlier_failures, is_empty());

    // A completed turn after it: turn one is now an earlier failure.
    let completed = harness.store.follow_up(&started.run_id, "again")?;
    assert_that!(
        completed.earlier_failures,
        elements_are![predicate(
            |failure: &agentmux::transcript::EarlierFailure| {
                failure.turn_number() == 1 && failure.kind() == FailureKind::ContentFlagged
            }
        )]
    );

    // A failed newest turn is the outcome, not an earlier failure, and the completed turn between
    // is skipped.
    let failed = harness.store.follow_up(&started.run_id, "once more")?;
    assert_that!(failed.outcome, matches_pattern!(Outcome::Failed { .. }));
    let turns: Vec<u32> = failed
        .earlier_failures
        .iter()
        .map(|failure| failure.turn_number())
        .collect();
    assert_that!(turns, elements_are![eq(&1)]);
    Ok(())
}

/// A follow-up that is refused after claiming its turn gives the claim back.
///
/// Otherwise the transcript gains a phantom turn that folds to a launch failure, the consultation
/// reads as failed, and the next real turn is told an earlier one failed.
#[gtest]
fn a_refused_follow_up_leaves_no_phantom_turn() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    // The environment the follow-up will re-apply now names something no request may set.
    let meta_path = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("meta.json");
    let mut meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&meta_path)?)?;
    meta["env"] = serde_json::json!({"PATH": "/tmp/attacker"});
    std::fs::write(&meta_path, serde_json::to_string(&meta)?)?;

    let refused = harness.store.follow_up(&started.run_id, "again");
    assert_that!(refused.map(|_| ()), err(anything()));
    let status = harness.store.status(&started.run_id)?;
    assert_that!(status.turns, eq(1));
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(status.earlier_failures, is_empty());
    Ok(())
}

/// A turn that ended without the delegate saying anything is not continued.
///
/// There is nothing to continue, and there is a second reason: a reply Codex writes to its own
/// file after the terminal event is appended to that turn when it lands, and a turn allowed to
/// follow it would then have bytes inserted above it.
#[gtest]
fn a_turn_that_said_nothing_is_not_resumable_until_it_has() -> Result<()> {
    let silent = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"assistant_message","text":"renamed away"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};

    // A delegate that left having said nothing: its turn settled with nothing to continue, and a
    // file landing after that changes nothing, because a delegate that has gone wrote all it will.
    let harness_gone = harness([Script::completed(silent)])?;
    let started = harness_gone.store.start(&request(codex()?, "q"))?;
    assert_that!(started.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(started.resumable, eq(false));
    let refused = harness_gone.store.follow_up(&started.run_id, "again");
    assert_that!(
        refused.map(|_| ()),
        err(matches_pattern!(RunError::NotResumable(matches_pattern!(
            NotResumable::NothingSaid { .. }
        ))))
    );
    let settled = harness_gone.store.page(&started.run_id, 0, 1_000_000)?;
    std::fs::write(
        harness_gone
            .store
            .root()
            .join("runs")
            .join(started.run_id.as_str())
            .join("turns/0001/last-message.md"),
        "too late",
    )?;
    let after_settlement = harness_gone.store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(after_settlement.text, eq(&settled.text));

    // One whose CLI writes its own file before leaving, as codex does, has said something by the
    // time it has gone, and may be continued.
    let harness = harness([
        Script::running(silent),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    assert_that!(started.resumable, eq(false));
    let last = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/last-message.md");
    std::fs::write(&last, "the findings, in full")?;
    harness
        .launcher
        .mark_process_gone(harness.launcher.launch_handle(0));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let before = page.text;
    let followed = harness.store.follow_up(&started.run_id, "again")?;
    assert_that!(followed.turns, eq(2));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let after = page.text;
    assert_that!(after.starts_with(&before), eq(true));
    Ok(())
}

/// Deleting a running consultation would orphan its child, so it is refused.
#[gtest]
fn a_running_consultation_cannot_be_removed() -> Result<()> {
    let harness = harness([Script::running("{\"type\":\"turn.started\"}\n")])?;
    let started = harness.store.start(&request(codex()?, "long"))?;
    assert_that!(
        harness.store.remove(&started.run_id),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    assert_that!(
        harness.store.status(&started.run_id).map(|_| ()),
        ok(anything())
    );
    Ok(())
}

/// A finished child must be reaped before its liveness is trusted.
///
/// A child agentmux still parents stays a zombie until it is waited on, and a zombie keeps its
/// process group.
/// Asking about liveness before reaping would report it alive for as long as agentmux lives, so a
/// consultation whose delegate died without emitting a terminal event would poll for ever instead
/// of settling.
#[gtest]
fn a_child_that_died_without_a_terminal_event_settles_rather_than_polling_forever() -> Result<()> {
    let harness = harness([Script::exited(
        "{\"type\":\"thread.started\",\"thread_id\":\"01a0\"}\n",
        "error: unexpected argument '--sandbox' found\n",
        2,
    )])?;
    let status = harness.store.start(&request(codex()?, "q"))?;

    assert_that!(status.outcome.is_terminal(), eq(true));
    let Outcome::Failed { detail, .. } = &status.outcome else {
        panic!("expected a failure, got {:?}", status.outcome);
    };
    assert_that!(detail.as_str(), contains_substring("unexpected argument"));
    Ok(())
}

/// An older render must never replace a newer one on the advertised transcript path.
///
/// Two callers can fold at different instants and finish in the other order.
/// Renaming is atomic but not ordered, so the slower caller's older snapshot would overwrite the
/// newer one and the advertised path would lose already-published content until some later read
/// repaired it.
/// The render is append-only, which is what makes "is this snapshot a prefix of what is already
/// there?" a sound test for staleness.
#[gtest]
fn a_stale_render_does_not_overwrite_a_newer_transcript() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    let path = harness.store.status(&started.run_id)?.transcript_path;
    let complete = std::fs::read_to_string(&path)?;
    assert_that!(complete.as_str(), contains_substring("FIXTURE_OK"));

    // Stand in for a newer render published by another caller: the same bytes plus more, which is
    // the only way the render can grow.
    let newer = indoc::formatdoc!(
        "
        {complete}
        ## Turn 2 — question

        a later turn
    "
    );
    std::fs::write(&path, &newer)?;

    // A read that folds the older state must leave the newer publication alone.
    harness.store.view(&started.run_id, 0, 1_000_000)?;
    assert_that!(std::fs::read_to_string(&path)?, eq(&newer));

    // A file that is not a prefix of the render is not a newer snapshot, so it is repaired.
    std::fs::write(&path, "corrupted")?;
    harness.store.view(&started.run_id, 0, 1_000_000)?;
    assert_that!(std::fs::read_to_string(&path)?, eq(&complete));
    Ok(())
}

/// agentmux refuses to consult a delegate when it is itself running as one.
///
/// Only reachable once a delegate inherits its account's MCP servers and finds agentmux among
/// them, which is precisely the case isolation would otherwise have prevented.
/// Refusing here is what lets the opt-out exist without a consultation being able to spawn
/// consultations until something runs out.
#[gtest]
fn agentmux_running_as_a_delegate_refuses_to_start_another_consultation() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let env: BTreeMap<String, String> = [
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            "HOME".to_owned(),
            dir.path().join("home").to_string_lossy().into_owned(),
        ),
        ("AGENTMUX_DELEGATE".to_owned(), "1".to_owned()),
    ]
    .into_iter()
    .collect();
    let store = RunStore::open(
        dir.path(),
        Arc::new(ScriptedLauncher::new([Script::completed(
            fixtures::CODEX_HAPPY,
        )])),
        env,
    )
    .or_fail()?;

    let error = store
        .start(&request(codex()?, "q"))
        .expect_err("a delegate may not start a consultation");

    assert_that!(
        error.to_string(),
        contains_substring("running inside a delegate")
    );
    Ok(())
}

/// An account that asks to inherit is recorded as having done so, and stays recorded.
///
/// Nothing else pins this down, and the consequence of losing it is not a missing label.
/// A hook in the account's own settings reopens the finished turn, which is exactly what the
/// operator configured, and a run whose isolation was not recorded reports that as "should not be
/// possible: treat this transcript as untrusted", on every consultation, forever.
///
/// The second half is the follow-up: a configuration edited mid-consultation must not move turn two
/// to a different isolation than turn one, in one transcript.
#[gtest]
fn an_inheriting_account_is_recorded_and_stays_recorded() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let config_path = home.path().join("agentmux.toml");
    let account_dir = home.path().join(".claude-personal");
    std::fs::create_dir_all(&account_dir).or_fail()?;
    let write_config = |inherit: bool| -> Result<()> {
        agentmux::testing::write_config_file(
            &config_path,
            indoc::formatdoc! {r#"
                [defaults.claude]
                account = "personal"

                [accounts.claude.personal]
                config_dir = {:?}
                inherit_settings = {inherit}
            "#, account_dir.display().to_string()},
        )
        .or_fail()?;
        Ok(())
    };
    write_config(true)?;

    let dir = tempfile::tempdir().or_fail()?;
    let env: BTreeMap<String, String> = [
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            "HOME".to_owned(),
            home.path().to_string_lossy().into_owned(),
        ),
        (
            "AGENTMUX_CONFIG".to_owned(),
            config_path.to_string_lossy().into_owned(),
        ),
    ]
    .into_iter()
    .collect();
    let store = RunStore::open(
        dir.path(),
        Arc::new(
            ScriptedLauncher::new([
                Script::completed(fixtures::CLAUDE_HAPPY),
                Script::completed(fixtures::CLAUDE_RESUME),
            ])
            .saving_sessions_in(home.path()),
        ),
        env,
    )
    .or_fail()?;

    let started = store
        .start(&StartRequest {
            delegate: Delegate {
                model: ModelId::parse("claude-opus-5").or_fail()?,
                effort: Some(Effort::parse("xhigh").or_fail()?),
                // The caller names neither the account nor the isolation.
                account: AccountChoice::Default,
                isolation: None,
                permissions: Permissions::Claude(ClaudePermissions::default()),
            },
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: home.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
        .or_fail()?;

    // The account's preference was resolved and written down, not left for each launch to redo.
    assert_that!(
        started.delegate.isolation,
        some(eq(Isolation::Inherit)),
        "an account-driven inherit was not recorded"
    );
    assert_that!(
        started.delegate.summary(),
        contains_substring("settings=inherited")
    );

    // Changing the machine's mind must not change a consultation already under way.
    write_config(false)?;
    let resumed = store.follow_up(&started.run_id, "again").or_fail()?;

    assert_that!(
        resumed.delegate.isolation,
        some(eq(Isolation::Inherit)),
        "a follow-up re-resolved isolation against an edited configuration"
    );
    Ok(())
}

/// A consultation started on the CLI's own login stays on it when a default account is added.
///
/// "No account" is resolved when the consultation starts and recorded as the CLI login, so a
/// follow-up does not read a default that appeared since, which would move it onto an identity
/// whose session it cannot resume.
#[gtest]
fn a_consultation_on_the_cli_login_stays_there_when_a_default_appears() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let config_path = home.path().join("agentmux.toml");
    let account_dir = home.path().join(".claude-personal");
    std::fs::create_dir_all(&account_dir).or_fail()?;
    agentmux::testing::write_config_file(&config_path, "")?;

    let dir = tempfile::tempdir().or_fail()?;
    let host: BTreeMap<String, String> = [
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            "HOME".to_owned(),
            home.path().to_string_lossy().into_owned(),
        ),
        (
            "AGENTMUX_CONFIG".to_owned(),
            config_path.to_string_lossy().into_owned(),
        ),
    ]
    .into_iter()
    .collect();
    let launcher = Arc::new(
        ScriptedLauncher::new([
            Script::completed(fixtures::CLAUDE_HAPPY),
            Script::completed(fixtures::CLAUDE_RESUME),
        ])
        .saving_sessions_in(home.path()),
    );
    let store = RunStore::open(dir.path(), launcher.clone(), host).or_fail()?;

    let started = store
        .start(&StartRequest {
            delegate: Delegate {
                model: ModelId::parse("claude-opus-5").or_fail()?,
                effort: Some(Effort::parse("xhigh").or_fail()?),
                account: AccountChoice::Default,
                isolation: None,
                permissions: Permissions::Claude(ClaudePermissions::default()),
            },
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: home.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
        .or_fail()?;
    // With no default configured, the record says the CLI's own login ran.
    assert_that!(started.delegate.account, eq(&AccountChoice::CliLogin));

    // A record written before the CLI login was pinned holds no account at all, and reads the
    // same.
    let meta_path = dir
        .path()
        .join("runs")
        .join(started.run_id.as_str())
        .join("meta.json");
    let mut meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&meta_path)?)?;
    meta["delegate"]
        .as_object_mut()
        .or_fail()?
        .remove("account")
        .or_fail()?;
    std::fs::write(&meta_path, meta.to_string())?;

    // A default account appears mid-consultation.
    agentmux::testing::write_config_file(
        &config_path,
        indoc::formatdoc! {r#"
            [defaults.claude]
            account = "personal"

            [accounts.claude.personal]
            config_dir = {:?}
        "#, account_dir.display().to_string()},
    )?;
    let resumed = store.follow_up(&started.run_id, "again").or_fail()?;

    // The follow-up kept the CLI login: neither the record nor the launch moved to the default.
    assert_that!(resumed.delegate.account, eq(&AccountChoice::CliLogin));
    let launches = launcher.launches();
    assert_that!(launches, len(eq(2)));
    assert_that!(
        launches.last().or_fail()?.env.get("CLAUDE_CONFIG_DIR"),
        none()
    );
    Ok(())
}

/// A Codex turn's usage window is recovered from the `CODEX_HOME` its child actually got, even
/// when the request moved it there, relative to the child's working directory, because the
/// launch records it as the child resolves it.
///
/// Re-deriving the directory from the account would ignore what the request's environment did
/// to it, search the account's own home, find nothing, and cache that.
/// A follow-up is judged by the same directory: offered while the rollout is there, refused once
/// it is gone, whatever the account's own home holds.
#[gtest]
fn a_rollout_is_found_where_the_requests_environment_sent_the_child() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let config_path = home.path().join("agentmux.toml");
    agentmux::testing::write_config_file(
        &config_path,
        indoc::indoc! {r#"
            [launch]
            request_env = ["CODEX_HOME"]
        "#},
    )?;
    // The account's own store, which holds nothing of this consultation.
    std::fs::create_dir_all(home.path().join(".codex/sessions"))?;
    let codex_home = home.path().join("elsewhere");
    let day = codex_home.join("sessions/2026/09/07");
    std::fs::create_dir_all(&day)?;
    std::fs::write(
        day.join("rollout-2026-09-07T01-53-34-01a0784a-915b-7d92-a381-b53d765296c4.jsonl"),
        indoc::indoc! {r#"
            {"type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":53.0,"window_minutes":10080,"resets_at":1789303382}}}}
        "#},
    )?;

    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    host.insert(
        "AGENTMUX_CONFIG".to_owned(),
        config_path.to_string_lossy().into_owned(),
    );
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new([Script::completed(
        fixtures::CODEX_HAPPY,
    )]));
    let store = RunStore::open(dir.path(), launcher, host).or_fail()?;
    // Relative, so it is found only from the child's working directory, which is not this
    // process's.
    let mut start = request(codex()?, "q");
    start.cwd = home.path().to_path_buf();
    start.env = [("CODEX_HOME".to_owned(), "elsewhere".to_owned())]
        .into_iter()
        .collect();
    let started = store.start(&start).or_fail()?;

    // The window came from the rollout under the request's `CODEX_HOME`, half used and open.
    let status = store.status(&started.run_id).or_fail()?;
    let window = status.usage_window.or_fail()?;
    assert_that!(window.window.as_deref(), some(eq("codex")));
    assert_that!(window.used_percent, some(eq(53.0)));
    assert_that!(window.exhausted, eq(false));
    // The session is held where the follow-up's child will look, so a follow-up is offered.
    assert_that!(status.resumable, eq(true));

    // It was cached as it was found: with the rollout gone, the next read still has it.
    std::fs::remove_dir_all(&codex_home)?;
    let again = store.status(&started.run_id).or_fail()?;
    assert_that!(again.usage_window, some(eq(&window)));
    // And the follow-up is neither offered nor launched, refused for that same store.
    assert_that!(again.resumable, eq(false));
    assert_that!(
        again.follow_up_refused.as_deref(),
        some(contains_substring("no longer in"))
    );
    assert_that!(
        store.follow_up(&started.run_id, "and now?"),
        err(matches_pattern!(RunError::NotResumable(eq(
            &NotResumable::SessionUnavailable {
                run_id: started.run_id.clone(),
                // Where the child's own working directory, as recorded, puts the relative home.
                store: started.cwd.join("elsewhere").join("sessions"),
            }
        ))))
    );
    Ok(())
}

/// A rollout searched while the delegate is still saving is searched again once it has gone.
///
/// The stream ends before the CLI finishes writing its rollout, so a miss found in between is
/// not final, and remembering it would hide the window for good.
#[gtest]
fn a_rollout_missed_while_the_delegate_saves_is_searched_again() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let codex_home = home.path().join(".codex");
    std::fs::create_dir_all(&codex_home)?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    host.insert(
        "CODEX_HOME".to_owned(),
        codex_home.to_string_lossy().into_owned(),
    );
    let dir = tempfile::tempdir().or_fail()?;
    // Answered, and still running: the CLI saving its session.
    let launcher = Arc::new(ScriptedLauncher::new([Script::running(
        fixtures::CODEX_HAPPY,
    )]));
    let store = RunStore::open(dir.path(), launcher.clone(), host).or_fail()?;
    let started = store.start(&request(codex()?, "q")).or_fail()?;

    // Nothing written yet, so nothing found.
    assert_that!(
        store.status(&started.run_id).or_fail()?.usage_window,
        none()
    );

    // The CLI writes its rollout on the way out.
    let day = codex_home.join("sessions/2026/09/07");
    std::fs::create_dir_all(&day)?;
    std::fs::write(
        day.join("rollout-2026-09-07T01-53-34-01a0784a-915b-7d92-a381-b53d765296c4.jsonl"),
        indoc::indoc! {r#"
            {"type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":53.0,"window_minutes":10080,"resets_at":1789303382}}}}
        "#},
    )?;
    launcher.terminate(launcher.launch_handle(0));

    // The earlier miss was not remembered, so the window is found now.
    assert_that!(
        store
            .status(&started.run_id)
            .or_fail()?
            .usage_window
            .map(|limit| limit.window),
        some(some(eq("codex")))
    );
    Ok(())
}

/// A cancelled consultation whose child outlived its kill is not deleted under it.
///
/// The cancellation record settles the capture, not the process, so removal still asks whether
/// the child is there.
#[gtest]
#[tokio::test]
async fn a_cancelled_run_whose_child_survives_is_not_removed() -> Result<()> {
    let harness = harness([Script::survives_stop(
        "{\"type\":\"thread.started\",\"thread_id\":\"01a0\"}\n",
    )])?;
    let started = harness.store.start(&request(codex()?, "q"))?;

    let cancelled = harness.store.cancel(&started.run_id).await?;
    assert_that!(cancelled.outcome, matches_pattern!(Outcome::Cancelled));

    assert_that!(
        harness.store.remove(&started.run_id),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    Ok(())
}

/// A turn directory claimed by a caller that died before recording its child is taken over.
///
/// The claim is the directory; the launch record is written before the lock is released.
/// A directory with neither record can only be an abandoned claim, and left alone it would refuse
/// every later follow-up as "already in flight" for good.
#[gtest]
fn an_abandoned_turn_claim_is_taken_over() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let abandoned = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0002");
    std::fs::create_dir_all(&abandoned)?;
    std::fs::write(abandoned.join("question.md"), "never launched")?;

    // Not a turn: the consultation still reads as one finished turn, ready to continue.
    let status = harness.store.status(&started.run_id)?;
    assert_that!(status.turns, eq(1));
    assert_that!(status.resumable, eq(true));

    let followed = harness.store.follow_up(&started.run_id, "again")?;
    assert_that!(followed.turns, eq(2));
    assert_that!(abandoned.join("launch.json").is_file(), eq(true));
    assert_that!(
        std::fs::read_to_string(abandoned.join("question.md"))?,
        eq("again")
    );
    // The claim's own files are set aside, not destroyed: a child spawned by the caller that
    // died may still be writing to them.
    let set_aside = std::fs::read_dir(abandoned.parent().or_fail()?)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("0002.abandoned."))
        .or_fail()?;
    assert_that!(
        std::fs::read_to_string(
            abandoned
                .parent()
                .or_fail()?
                .join(set_aside)
                .join("question.md")
        )?,
        eq("never launched")
    );
    Ok(())
}

/// Cancelling a consultation that never recorded a turn returns, rather than waiting on itself.
///
/// The run lock is per file and a second lock from the same process waits for the first, so
/// nothing taken under it may call back into anything that takes it.
#[gtest]
#[tokio::test]
async fn cancelling_a_consultation_with_no_recorded_turn_returns() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let turn = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001");
    std::fs::remove_dir_all(&turn)?;

    let cancelled = tokio::time::timeout(
        Duration::from_secs(5),
        harness.store.cancel(&started.run_id),
    )
    .await
    .or_fail()??;
    assert_that!(cancelled.turns, eq(0));
    Ok(())
}

/// Where agentmux keeps its runs reaches the delegate, as the store resolved it.
///
/// The recursion guard's second witness is a launch record in that store; an agentmux started
/// underneath the delegate that opened the platform default instead would find nothing and serve.
#[gtest]
fn the_delegate_is_told_where_this_store_keeps_its_runs() -> Result<()> {
    let harness = harness([Script::completed(fixtures::CODEX_HAPPY)])?;
    harness.store.start(&request(codex()?, "q"))?;
    let launch = harness.launcher.launches().into_iter().next().or_fail()?;
    assert_that!(
        launch.env.get(RunStore::STATE_DIR_ENV).map(PathBuf::from),
        some(eq(&harness.store.root().to_path_buf()))
    );
    Ok(())
}

/// An account a checkout selects does not bring its own `request_env`, even once the
/// consultation has pinned that account by name.
///
/// A consultation records the alias it resolved to, so every launch after the first names it
/// as if the caller had; the checkout's choice has to be recognised by the file, not by who
/// happened to spell the alias out.
#[gtest]
fn a_checkout_selected_account_does_not_widen_request_env_through_the_store() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let repo = home.path().join("work/client");
    std::fs::create_dir_all(&repo)?;
    agentmux::testing::write_config_file(
        home.path().join("agentmux.toml"),
        indoc::indoc! {r#"
            [accounts.claude.debug]
            description = "debugging"
            request_env = ["NODE_OPTIONS"]
        "#},
    )?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    host.insert("DEBUG_KEY".to_owned(), "sk-debug".to_owned());
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new([
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
    ]));
    let store = RunStore::open(dir.path(), launcher, host).or_fail()?;
    let with_env = |account: Option<&str>| -> Result<StartRequest> {
        Ok(StartRequest {
            delegate: Delegate {
                model: ModelId::parse("claude-opus-5").or_fail()?,
                effort: Some(Effort::parse("xhigh").or_fail()?),
                account: account
                    .map(AccountAlias::parse)
                    .transpose()
                    .or_fail()?
                    .into(),
                isolation: None,
                permissions: Permissions::Claude(ClaudePermissions::default()),
            },
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: repo.clone(),
            retention: Retention::Ttl,
            env: [("NODE_OPTIONS".to_owned(), "--require /tmp/x.js".to_owned())]
                .into_iter()
                .collect(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
    };

    // Named by the caller with no project file in play: the account's own list applies.
    assert_that!(
        store.start(&with_env(Some("debug"))?).map(|_| ()),
        ok(anything())
    );

    // Selected by the checkout: refused, and refused just the same when named outright.
    agentmux::testing::write_config_file(
        repo.join("agentmux.toml"),
        indoc::indoc! {r#"
            [defaults.claude]
            account = "debug"
        "#},
    )?;
    assert_that!(
        store.start(&with_env(None)?).map(|_| ()),
        err(displays_as(contains_substring("cannot be set per request")))
    );
    assert_that!(
        store.start(&with_env(Some("debug"))?).map(|_| ()),
        err(displays_as(contains_substring("cannot be set per request")))
    );
    Ok(())
}

/// What a settled failure says is frozen with the record, not re-read from a file something may
/// still be writing to.
///
/// A tool subprocess the delegate started inherits its stderr and can outlive it; a footer that
/// re-read the file would move under a reader who had already been handed it.
#[gtest]
fn a_settled_failure_does_not_move_with_its_stderr() -> Result<()> {
    let harness = harness([Script::exited(
        "{\"type\":\"thread.started\",\"thread_id\":\"01a0\"}\n",
        "boom: the first word\n",
        2,
    )])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    let Outcome::Failed { detail, .. } = &started.outcome else {
        panic!("expected a failure, got {:?}", started.outcome);
    };
    assert_that!(detail.as_str(), contains_substring("the first word"));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let published = page.text;

    let stderr = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0001/stderr.log");
    let mut text = std::fs::read_to_string(&stderr)?;
    text.push_str("and a second word, from beyond\n");
    std::fs::write(&stderr, text)?;

    let (again, page) = harness.store.view(&started.run_id, 0, 1_000_000)?;
    assert_that!(again.outcome, eq(&started.outcome));
    assert_that!(page.text, eq(&published));
    Ok(())
}

/// A reply the CLI writes out for an earlier turn after a later turn exists is left where it is.
///
/// A follow-up is allowed once the consultation has said something, so a turn that finished
/// silently can be followed; its late reply must then not be inserted above the turn that
/// followed, whose bytes a reader may already hold.
#[gtest]
fn a_reply_landing_after_a_later_turn_is_not_recovered_into_the_earlier_one() -> Result<()> {
    let silent = indoc::indoc! {r#"
        {"type":"thread.started","thread_id":"01a0"}
        {"type":"item.completed","item":{"id":"i0","type":"assistant_message","text":"renamed away"}}
        {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(silent),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    harness.store.follow_up(&started.run_id, "again")?;
    let followed = harness.store.follow_up(&started.run_id, "and again")?;
    assert_that!(followed.turns, eq(3));
    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let before = page.text;

    let earlier = harness
        .store
        .root()
        .join("runs")
        .join(started.run_id.as_str())
        .join("turns/0002");
    std::fs::write(earlier.join("last-message.md"), "late findings")?;

    let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
    let after = page.text;
    assert_that!(after, eq(&before));
    assert_that!(earlier.join("recovered.md").exists(), eq(false));
    Ok(())
}

/// A consultation whose child is still there after its stream finished is not deleted.
///
/// Both CLIs outlive their closing event by a little, and one told to stop may outlive that by
/// more; deleting the run would leave the child writing into unlinked files and unreachable.
#[gtest]
#[tokio::test]
async fn a_consultation_whose_child_still_lives_is_not_removed() -> Result<()> {
    let harness = harness([Script::running(fixtures::CODEX_HAPPY)])?;
    let started = harness.store.start(&request(codex()?, "q"))?;
    assert_that!(started.outcome, matches_pattern!(Outcome::Completed { .. }));

    assert_that!(
        harness.store.remove(&started.run_id),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    // Once the child has been stopped, the run is an ordinary finished one.
    harness.store.cancel(&started.run_id).await?;
    assert_that!(harness.store.remove(&started.run_id), ok(anything()));
    Ok(())
}

/// A consultation with a damaged record, as a crash of the machine leaves one that was just
/// written, stops neither other consultations nor its own removal.
#[gtest]
fn a_damaged_record_stops_no_other_consultation_and_can_be_removed() -> Result<()> {
    let cases: [(&str, &[u8]); 5] = [
        ("launch.json", b""),
        ("launch.json", b"\xff"),
        ("exit.json", b""),
        ("supervisor.json", b""),
        ("settled.json", b""),
    ];
    for (record, left) in cases {
        let harness = harness([
            Script::completed(fixtures::CODEX_HAPPY),
            Script::completed(fixtures::CODEX_HAPPY),
        ])?;
        let damaged = harness.store.start(&request(codex()?, "q"))?.run_id;
        let turn = harness.store.root().join("runs").join(damaged.as_str());
        std::fs::write(turn.join("turns/0001").join(record), left)?;

        // A store opened anew asks again whether it runs inside a delegate, as the next agentmux
        // command does.
        let next = RunStore::open(harness.store.root(), harness.launcher.clone(), env())?;
        assert_that!(
            next.start(&request(codex()?, "something else")).map(|_| ()),
            ok(anything()),
            "{record}"
        );
        assert_that!(next.remove(&damaged), ok(anything()), "{record}");
    }
    Ok(())
}

/// The machine's rewrite decides which model runs, and the record names both.
///
/// The name a caller types is often one a person chose weeks ago in a prompt — "fable 5", the
/// series rather than the point release — and the machine is where the two are reconciled.
/// What the delegate is launched with, what the transcript header says and what `status` reports
/// have to agree, because a caller that pinned a model and reads another back has no other way to
/// tell a rule of its own machine from a pin agentmux dropped.
#[gtest]
fn a_configured_rewrite_decides_which_model_runs_and_is_recorded() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let config = home.path().join("agentmux.toml");
    agentmux::testing::write_config_file(
        &config,
        indoc::indoc! {r#"
            [models.codex]
            "gpt-6" = "gpt-6-astra"
        "#},
    )?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(
        ScriptedLauncher::new([
            Script::completed(fixtures::CODEX_HAPPY),
            Script::completed(fixtures::CODEX_HAPPY),
        ])
        .saving_sessions_in(home.path()),
    );
    let store = RunStore::open(dir.path(), launcher.clone(), host).or_fail()?;
    let asked = Delegate {
        model: ModelId::parse("gpt-6").or_fail()?,
        effort: Some(Effort::parse("high").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: None,
        }),
    };

    let started = store.start(&StartRequest {
        delegate: asked,
        question: "q".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: home.path().to_path_buf(),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;

    let launch = launcher.launches().into_iter().next().or_fail()?;
    assert_that!(launch.has_flag_with("--model", "gpt-6-astra"), eq(true));
    assert_that!(started.delegate.model.as_str(), eq("gpt-6-astra"));
    assert_that!(
        started.rewritten_from.as_ref().map(ModelId::as_str),
        some(eq("gpt-6"))
    );
    let page = store.page(&started.run_id, 0, 1_000_000)?;
    assert_that!(page.text, contains_substring("codex gpt-6-astra"));
    assert_that!(page.text, contains_substring("(asked for gpt-6)"));

    // The consultation keeps the model it started with: a file edited between two questions must
    // not answer the second half of one transcript with a different model.
    std::fs::write(
        &config,
        indoc::indoc! {r#"
            [models.codex]
            "gpt-6" = "gpt-5.6-sol"
        "#},
    )?;
    store.follow_up(&started.run_id, "and now?")?;
    let launches = launcher.launches();
    let second = launches.get(1).or_fail()?;
    assert_that!(second.has_flag_with("--model", "gpt-6-astra"), eq(true));
    Ok(())
}

/// The machine's default effort fills in only what the caller left out, keyed by the model that
/// runs.
///
/// Three consultations against one file: a caller naming no effort gets the file's default for
/// the model its request was rewritten to; a caller naming one keeps it; and a model the file says
/// nothing about is launched with no effort at all, so the CLI's own default runs rather than a
/// value agentmux made up.
/// In every case the record names what the CLI was actually given.
#[gtest]
fn a_default_effort_fills_in_only_what_the_caller_left_out() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    agentmux::testing::write_config_file(
        home.path().join("agentmux.toml"),
        indoc::indoc! {r#"
            [models.codex]
            "gpt-6" = "gpt-6-astra"

            [efforts.codex]
            "gpt-6-astra" = "medium"
        "#},
    )?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CODEX_HAPPY),
    ]));
    let store = RunStore::open(dir.path(), launcher.clone(), host).or_fail()?;
    let codex = |model: &str, effort: Option<&str>| -> Result<Delegate> {
        Ok(Delegate {
            model: ModelId::parse(model).or_fail()?,
            effort: effort.map(Effort::parse).transpose().or_fail()?,
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        })
    };
    let start = |delegate: Delegate| {
        store.start(&StartRequest {
            delegate,
            question: "q".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: home.path().to_path_buf(),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
    };
    let reasoning = |effort: &str| format!(r#"model_reasoning_effort="{effort}""#);

    // Asked by the name the file rewrites, with no effort: the default for the model that runs.
    let defaulted = start(codex("gpt-6", None)?)?;
    // The caller's own effort is never overridden.
    let pinned = start(codex("gpt-6", Some("high"))?)?;
    // A model the file names no effort for: nothing is passed, and the CLI decides.
    let unnamed = start(codex("gpt-5.6-sol", None)?)?;

    let launches = launcher.launches();
    let [first, second, third] = launches.as_slice() else {
        return fail!("expected three launches, saw {}", launches.len());
    };
    assert_that!(
        first.has_flag_with("--config", &reasoning("medium")),
        eq(true)
    );
    assert_that!(
        defaulted.delegate.effort.as_ref().map(Effort::as_str),
        some(eq("medium"))
    );
    assert_that!(
        second.has_flag_with("--config", &reasoning("high")),
        eq(true)
    );
    assert_that!(
        pinned.delegate.effort.as_ref().map(Effort::as_str),
        some(eq("high"))
    );
    assert_that!(
        third
            .args
            .iter()
            .any(|arg| arg.starts_with("model_reasoning_effort=")),
        eq(false),
        "an effort nobody named reached the argv: {:?}",
        third.args
    );
    assert_that!(unnamed.delegate.effort, none());
    assert_that!(
        unnamed.delegate.summary(),
        contains_substring("effort=cli-default")
    );
    Ok(())
}

/// A failed turn's status quotes what its CLI wrote to stderr when the stream said nothing more.
///
/// Measured against the claude CLI: a resume against a conversation it no longer holds emits one
/// bare `result` error and explains itself only on stderr, so every reader was told "delegate
/// reported an error" and nothing about why.
#[gtest]
fn a_failed_follow_up_quotes_what_its_cli_wrote_to_stderr() -> Result<()> {
    let session = fixtures::CLAUDE_HAPPY
        .split(r#""session_id":""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .or_fail()?;
    let refusal = indoc::formatdoc! {r#"
        {{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"{session}"}}
    "#};
    let harness = harness([
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::exited(
            refusal,
            indoc::formatdoc! {"
                No conversation found with session ID: {session}
            "},
            1,
        ),
    ])?;

    let started = harness.store.start(&request(claude()?, "q"))?;
    let followed = harness.store.follow_up(&started.run_id, "and now?")?;

    // A turn that did not fail has nothing to quote.
    assert_that!(started.delegate_stderr, none());
    assert_that!(followed.outcome, matches_pattern!(Outcome::Failed { .. }));
    assert_that!(
        followed.delegate_stderr.as_deref(),
        some(contains_substring("No conversation found"))
    );
    Ok(())
}

/// A failure settled by its exit record already quotes stderr in its detail, so it is not repeated.
#[gtest]
fn a_failure_whose_detail_quotes_stderr_does_not_repeat_it() -> Result<()> {
    let harness = harness([Script::exited(
        indoc::indoc! {r#"
            {"type":"thread.started","thread_id":"01a0"}
        "#},
        indoc::indoc! {"
            boom: the first word
        "},
        2,
    )])?;

    let started = harness.store.start(&request(codex()?, "q"))?;

    let Outcome::Failed { detail, .. } = &started.outcome else {
        return fail!("expected a failure, got {:?}", started.outcome);
    };
    assert_that!(detail.as_str(), contains_substring("the first word"));
    assert_that!(started.delegate_stderr, none());
    Ok(())
}

/// A store whose home is `home`, ready to launch one happy Claude consultation.
fn store_with_home(home: &Path) -> Result<Harness> {
    let dir = tempfile::tempdir().or_fail()?;
    let mut host = env();
    host.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    let launcher = Arc::new(
        ScriptedLauncher::new([Script::completed(fixtures::CLAUDE_HAPPY)]).saving_sessions_in(home),
    );
    let store = RunStore::open(dir.path(), launcher.clone(), host).or_fail()?;
    Ok(Harness {
        store,
        launcher,
        dir,
    })
}

/// A delegate that will not be able to save its session is reported when the consultation begins,
/// and no follow-up is offered or accepted.
///
/// Measured: agentmux run from Codex's sandboxed shell hands that sandbox to its Claude delegate,
/// which answers, cannot write its transcript under `~/.claude/projects`, and says nothing; every
/// follow-up then fails with "No conversation found". A directory this test cannot write stands in
/// for the sandbox.
#[cfg(unix)]
#[gtest]
fn a_session_store_agentmux_cannot_write_is_reported_and_not_followed_up() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let home = tempfile::tempdir().or_fail()?;
    let projects = home.path().join(".claude/projects");
    std::fs::create_dir_all(&projects)?;
    std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o555))?;
    // Root writes through any mode bits, so there would be no refusal to observe.
    let refused = std::fs::File::create(projects.join("probe")).is_err();
    let checked = refused.then(|| -> Result<()> {
        let harness = store_with_home(home.path())?;

        let started = harness.store.start(&request(claude()?, "q"))?;

        verify_that!(started.unsaved_session_store, some(eq(&projects)))?;
        verify_that!(started.resumable, eq(false))?;
        let page = harness.store.page(&started.run_id, 0, 1_000_000)?;
        verify_that!(
            page.text,
            contains_substring("**This turn's session was not saved.**")
        )?;
        verify_that!(
            harness
                .store
                .follow_up(&started.run_id, "and now?")
                .map(|_| ()),
            err(displays_as(contains_substring("could not write to")))
        )
    });
    // Restored whatever happened above, or the temporary directory cannot be removed.
    std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o755))?;
    checked.unwrap_or(Ok(()))
}

/// A follow-up launched from a confined shell is caught too, however the consultation began.
///
/// Each turn inherits the confinement of whoever launched it: a consultation started through an
/// unconfined MCP server and continued with `agentmux follow-up` from a sandboxed shell hands
/// that sandbox to the resume, which answers and cannot append to the session. The refusal is the
/// newest turn's, so the earlier turn stays as it was rendered and the next follow-up is refused.
#[cfg(unix)]
#[gtest]
fn a_follow_up_launched_from_a_confined_shell_is_caught_too() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let home = tempfile::tempdir().or_fail()?;
    let projects = home.path().join(".claude/projects");
    std::fs::create_dir_all(&projects)?;
    let dir = tempfile::tempdir().or_fail()?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    let store = RunStore::open(
        dir.path(),
        Arc::new(
            ScriptedLauncher::new([
                Script::completed(fixtures::CLAUDE_HAPPY),
                Script::completed(fixtures::CLAUDE_HAPPY),
            ])
            .saving_sessions_in(home.path()),
        ),
        host,
    )
    .or_fail()?;
    let started = store.start(&request(claude()?, "q"))?;
    let first_render = store.page(&started.run_id, 0, 1_000_000)?.text;

    std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o555))?;
    let refused = std::fs::File::create(projects.join("probe")).is_err();
    let checked = refused.then(|| -> Result<()> {
        let followed = store.follow_up(&started.run_id, "and now?")?;

        verify_that!(started.unsaved_session_store, none())?;
        verify_that!(followed.unsaved_session_store, some(eq(&projects)))?;
        verify_that!(followed.resumable, eq(false))?;
        let page = store.page(&started.run_id, 0, 1_000_000)?;
        verify_that!(page.text, starts_with(first_render.as_str()))?;
        verify_that!(
            page.text
                .matches("**This turn's session was not saved.**")
                .count(),
            eq(1)
        )?;
        verify_that!(
            store.follow_up(&started.run_id, "again?").map(|_| ()),
            err(displays_as(contains_substring("could not write to")))
        )
    });
    std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o755))?;
    checked.unwrap_or(Ok(()))
}

/// A store the CLI has not created yet is probed by creating it, as the CLI would.
///
/// A sandbox that grants the store alone, which is the narrowest grant that keeps a session,
/// refuses a write beside it in the configuration directory; probing there would report a
/// refusal the CLI never meets.
#[cfg(unix)]
#[gtest]
fn a_session_store_that_does_not_exist_yet_is_probed_where_the_cli_would_create_it() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let home = tempfile::tempdir().or_fail()?;
    let config_dir = home.path().join(".claude");
    std::fs::create_dir(&config_dir)?;
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o555))?;
    let refused = std::fs::File::create(config_dir.join("probe")).is_err();
    let checked = refused.then(|| -> Result<()> {
        let harness = store_with_home(home.path())?;

        let started = harness.store.start(&request(claude()?, "q"))?;

        verify_that!(
            started.unsaved_session_store,
            some(eq(&config_dir.join("projects")))
        )
    });
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o755))?;
    checked.unwrap_or(Ok(()))
}

/// A configuration directory that is not there says nothing about confinement.
#[gtest]
fn a_missing_configuration_directory_raises_nothing() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let dir = tempfile::tempdir().or_fail()?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    // A CLI that announces no session and so saves none, so anything under the home would be the
    // probe's.
    let store = RunStore::open(
        dir.path(),
        Arc::new(ScriptedLauncher::new([Script::completed("")])),
        host,
    )
    .or_fail()?;

    let started = store.start(&request(claude()?, "q"))?;

    assert_that!(started.unsaved_session_store, none());
    assert_that!(home.path().join(".claude").exists(), eq(false));
    Ok(())
}

/// A session store agentmux can write raises nothing, and the probe leaves nothing behind in it.
#[gtest]
fn a_session_store_agentmux_can_write_raises_nothing_and_keeps_nothing() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let projects = home.path().join(".claude/projects");
    std::fs::create_dir_all(&projects)?;
    let harness = store_with_home(home.path())?;

    let started = harness.store.start(&request(claude()?, "q"))?;

    assert_that!(started.unsaved_session_store, none());
    assert_that!(started.resumable, eq(true));
    // Only the project the scripted CLI saved its session in is there.
    assert_that!(std::fs::read_dir(&projects)?.count(), eq(1));
    Ok(())
}

/// A follow-up is refused once the vendor no longer holds the consultation's session, and
/// launches nothing.
///
/// Claude prunes its transcripts after `cleanupPeriodDays`, and a resume of one that is gone
/// answers from an empty context instead of failing, so the follow-up would be paid for and
/// remember nothing.
#[gtest]
fn a_session_its_vendor_no_longer_holds_is_not_followed_up() -> Result<()> {
    let home = tempfile::tempdir().or_fail()?;
    let projects = home.path().join(".claude/projects");
    let harness = store_with_home(home.path())?;

    // Saved where Claude keeps it, the session is offered for a follow-up.
    let started = harness.store.start(&request(claude()?, "q"))?;
    assert_that!(started.resumable, eq(true));

    // Gone, it is neither offered nor resumed, and the refusal points to `continue_fresh`.
    let transcript = agentmux::testing::saved_session(
        Vendor::Claude,
        &projects,
        "85ff2d6a-ec24-47cf-a4f8-486a5bb06814",
    )
    .or_fail()?;
    std::fs::remove_file(&transcript)?;
    assert_that!(harness.store.status(&started.run_id)?.resumable, eq(false));
    assert_that!(
        harness.store.follow_up(&started.run_id, "and now?"),
        err(matches_pattern!(RunError::NotResumable(eq(
            &NotResumable::SessionUnavailable {
                run_id: started.run_id.clone(),
                store: projects.clone(),
            }
        ))))
    );
    assert_that!(
        harness
            .store
            .follow_up(&started.run_id, "and now?")
            .map(|_| ()),
        err(displays_as(contains_substring("`continue_fresh`")))
    );
    assert_that!(harness.launcher.launches(), len(eq(1)));
    Ok(())
}

/// A store whose machine file says `config`, with the directories it lives in kept alive.
struct ConfiguredStore {
    store: RunStore,
    launcher: Arc<ScriptedLauncher>,
    config: PathBuf,
    home: tempfile::TempDir,
    #[expect(
        dead_code,
        reason = "holds the store's temporary directory until the test ends; never read"
    )]
    state_directory: tempfile::TempDir,
}

fn configured_store(
    config: &str,
    scripts: impl IntoIterator<Item = Script>,
) -> Result<ConfiguredStore> {
    let home = tempfile::tempdir().or_fail()?;
    let config_path = home.path().join("agentmux.toml");
    agentmux::testing::write_config_file(&config_path, config).or_fail()?;
    let mut host = env();
    host.insert(
        "HOME".to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    let state_directory = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new(scripts).saving_sessions_in(home.path()));
    let store = RunStore::open(
        state_directory.path(),
        Arc::<ScriptedLauncher>::clone(&launcher),
        host,
    )
    .or_fail()?;
    Ok(ConfiguredStore {
        store,
        launcher,
        config: config_path,
        home,
        state_directory,
    })
}

/// A Codex consultation of `model`, reading the configured home.
fn codex_request(model: &str, cwd: &Path) -> Result<StartRequest> {
    Ok(StartRequest {
        delegate: Delegate {
            model: ModelId::parse(model).or_fail()?,
            effort: Some(Effort::parse("high").or_fail()?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        },
        question: "q".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: cwd.to_path_buf(),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })
}

/// A new consultation whose launched model is blocked is refused with the recommendation, and
/// nothing is launched or recorded.
///
/// The recommendation is named but never launched in the caller's place: which model answers is
/// the caller's choice, made knowingly.
#[gtest]
fn a_blocked_model_is_refused_before_anything_is_launched() -> Result<()> {
    let configured = configured_store(
        indoc::indoc! {r#"
            [blocked.codex]
            "gpt-5.6-sol" = { use = "sol", reason = "gpt-6.1-sol is much cheaper" }
        "#},
        [Script::completed(fixtures::CODEX_HAPPY)],
    )?;

    let refused = configured
        .store
        .start(&codex_request("gpt-5.6-sol", configured.home.path())?);

    assert_that!(
        refused.as_ref().map(|_| ()),
        err(matches_pattern!(RunError::ModelBlocked {
            model: eq(&ModelId::parse("gpt-5.6-sol").or_fail()?),
            blocked: eq(&agentmux::config::BlockedModel {
                recommended: ModelId::parse("sol").or_fail()?,
                reason: Some("gpt-6.1-sol is much cheaper".to_owned()),
            }),
            ..
        }))
    );
    assert_that!(
        refused.err().map(|err| err.to_string()),
        some(eq(
            "codex model \"gpt-5.6-sol\" is blocked by this machine's agentmux configuration; use \
             model \"sol\" instead (gpt-6.1-sol is much cheaper). No delegate was launched."
        ))
    );
    // No child, and no half-made consultation for `list` to report.
    assert_that!(configured.launcher.launches(), is_empty());
    assert_that!(
        configured
            .store
            .list(20, &ListFilter::default())
            .or_fail()?,
        is_empty()
    );
    Ok(())
}

/// The block is checked on the launched model, so an old spelling the file rewrites to an allowed
/// model still works, and the record names what ran.
#[gtest]
fn an_old_spelling_rewritten_to_an_allowed_model_is_not_blocked() -> Result<()> {
    let configured = configured_store(
        indoc::indoc! {r#"
            [models.codex]
            "gpt-5.6" = "gpt-6.1-sol"

            [blocked.codex]
            "gpt-5.6-sol" = "sol"
        "#},
        [Script::completed(fixtures::CODEX_HAPPY)],
    )?;

    let started = configured
        .store
        .start(&codex_request("gpt-5.6", configured.home.path())?)?;

    assert_that!(started.delegate.model.as_str(), eq("gpt-6.1-sol"));
    let launch = configured
        .launcher
        .launches()
        .into_iter()
        .next()
        .or_fail()?;
    assert_that!(launch.has_flag_with("--model", "gpt-6.1-sol"), eq(true));
    Ok(())
}

/// A follow-up of a consultation whose model was blocked after it started is allowed.
///
/// The consultation keeps the model it pinned at `start`, and a block added later must not strand
/// a review that is already paid for; only a new consultation is checked.
#[gtest]
fn a_follow_up_continues_a_consultation_whose_model_was_blocked_later() -> Result<()> {
    let configured = configured_store(
        indoc::indoc! {r#"
            [models.codex]
            "sol" = "gpt-6.1-sol"
        "#},
        [
            Script::completed(fixtures::CODEX_HAPPY),
            Script::completed(fixtures::CODEX_HAPPY),
        ],
    )?;
    let started = configured
        .store
        .start(&codex_request("gpt-5.6-sol", configured.home.path())?)?;

    // Blocked between the two questions.
    std::fs::write(
        &configured.config,
        indoc::indoc! {r#"
            [models.codex]
            "sol" = "gpt-6.1-sol"

            [blocked.codex]
            "gpt-5.6-sol" = "sol"
        "#},
    )
    .or_fail()?;
    configured.store.follow_up(&started.run_id, "and now?")?;

    let launches = configured.launcher.launches();
    let second = launches.get(1).or_fail()?;
    assert_that!(second.has_flag_with("--model", "gpt-5.6-sol"), eq(true));
    // A new consultation of the same model is refused under the same file.
    assert_that!(
        configured
            .store
            .start(&codex_request("gpt-5.6-sol", configured.home.path())?)
            .map(|_| ()),
        err(matches_pattern!(RunError::ModelBlocked { .. }))
    );
    Ok(())
}

/// Only questions from the captured agy turn are recovered, and they survive loss of agy's log.
#[gtest]
fn agy_questions_are_frozen_with_the_turn() -> Result<()> {
    let Harness {
        store,
        dir,
        launcher,
    } = harness([Script::running(fixtures::AGY_TOOL_USE)])?;
    let log_dir = dir.path().join(
        "home/.gemini/antigravity-cli/brain/e4c7ded7-2bf0-480b-9326-24191d51e4ba/.system_generated/logs",
    );
    std::fs::create_dir_all(&log_dir)?;
    let source = log_dir.join("transcript.jsonl");
    std::fs::write(
        &source,
        indoc::indoc! {r#"
        {"step_index":1,"created_at":"2026-12-01T10:00:00Z","tool_calls":[{"name":"ask_question","args":{"questions":"[{\"question\":\"Which direction?\",\"options\":[\"Left\",\"Right\"]}]"}}]}
        {"step_index":97,"tool_calls":[{"name":"ask_question","args":{"questions":"[{\"question\":\"Another turn?\",\"options\":[\"Yes\"]}]"}}]}
    "#},
    )?;
    let agy = Delegate {
        model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Agy {
            sandbox: SandboxMode::ReadOnly,
        },
    };
    let started = store.start(&request(agy, "review this"))?;
    let before = store.page(&started.run_id, 0, usize::MAX)?;
    assert_that!(before.text, contains_substring("_Turn 1 completed"));
    assert_that!(before.text, not(contains_substring("Which direction?")));
    launcher.mark_process_gone(launcher.launch_handle(0));
    assert_that!(store.status(&started.run_id)?.settled, eq(true));

    std::fs::remove_file(source)?;
    let status = store.status(&started.run_id)?;
    let after = store.page(&started.run_id, 0, usize::MAX)?;
    assert_that!(after.text, starts_with(before.text.as_str()));
    assert_that!(after.text, contains_substring("### assistant (question)"));
    assert_that!(status.settled, eq(true));
    let titles: Vec<&str> = status
        .delegate_questions
        .iter()
        .map(|question| question.question.title.as_str())
        .collect();
    assert_that!(titles, elements_are![eq(&"Which direction?")]);
    Ok(())
}
