//! Continuing a consultation whose session cannot go on in a fresh one, through the scripted
//! launcher.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountChoice, Delegate, Effort, ModelId, PermissionOptions, Permissions, Vendor,
};
use agentmux::run::{Retention, RunError, RunLabel, RunStore, StartRequest, TURN_END_NOTICE};
use agentmux::testing::{Script, ScriptedLauncher, fixtures};
use agentmux::vendor::claude::{ClaudePermissionMode, ClaudePermissions};
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;

/// The directory of a successor's copy of the transcript it continues, by the path its brief and
/// its grant name: resolved, and on Windows without the `\\?\` prefix resolving adds.
fn copy_dir_of(transcript_path: &Path) -> Result<PathBuf> {
    let dir = std::fs::canonicalize(transcript_path.with_file_name("continuation")).or_fail()?;
    let plain = dir
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|_| cfg!(windows))
        .map(PathBuf::from);
    Ok(plain.unwrap_or(dir))
}

/// A Codex turn the content filter refused after the delegate had said something.
const FLAGGED: &str = indoc::indoc! {r#"
    {"type":"thread.started","thread_id":"01a0784a-915b-7d92-a381-b53d765296c4"}
    {"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"partial"}}
    {"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk"}}
"#};

struct Harness {
    store: RunStore,
    launcher: Arc<ScriptedLauncher>,
    dir: tempfile::TempDir,
}

fn harness(scripts: impl IntoIterator<Item = Script>) -> Result<Harness> {
    let dir = tempfile::tempdir().or_fail()?;
    let launcher = Arc::new(ScriptedLauncher::new(scripts).saving_sessions_in(dir.path()));
    // A home beside the store that the scripted CLIs can save their sessions in.
    let env = BTreeMap::from([
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            "HOME".to_owned(),
            dir.path().join("home").to_string_lossy().into_owned(),
        ),
    ]);
    let store = RunStore::open(dir.path(), launcher.clone(), env).or_fail()?;
    Ok(Harness {
        store,
        launcher,
        dir,
    })
}

fn request(delegate: Delegate) -> Result<StartRequest> {
    Ok(StartRequest {
        delegate,
        question: "Rework the YAML parser's alias-expansion limits.".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: PathBuf::from("/work/project"),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: Some(RunLabel::parse("BUILD yaml limits").or_fail()?),
    })
}

fn codex() -> Result<Delegate> {
    Ok(Delegate {
        model: ModelId::parse("gpt-6-astra").or_fail()?,
        effort: Some(Effort::parse("high").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::WorkspaceWrite),
            network_access: None,
        }),
    })
}

/// Two refused turns in a row point at a fresh session, which takes over everything the old
/// consultation ran with, briefs the delegate on where it left off, and links both ways.
#[gtest]
fn a_session_the_filter_keeps_refusing_continues_afresh() -> Result<()> {
    let harness = harness([
        Script::completed(FLAGGED),
        Script::completed(FLAGGED),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let old = harness.store.start(&request(codex()?)?)?;
    // One refusal is the wording's, which a rephrased follow-up gets round.
    assert_that!(old.content_flagged_in_a_row, eq(1));
    assert_that!(old.suggests_continue_fresh(), eq(false));
    let refused = harness
        .store
        .follow_up(&old.run_id, "Carefully: only the limit check.")?;
    // A second in a row is the session's own context.
    assert_that!(refused.content_flagged_in_a_row, eq(2));
    assert_that!(refused.suggests_continue_fresh(), eq(true));

    let fresh = harness.store.continue_fresh(
        &old.run_id,
        Some("Finish the limit check."),
        PermissionOptions::default(),
    )?;
    assert_that!(fresh.run_id, not(eq(&old.run_id)));
    assert_that!(fresh.continues, some(eq(&old.run_id)));
    assert_that!(
        fresh.label.as_ref().map(RunLabel::as_str),
        some(eq("BUILD yaml limits"))
    );
    assert_that!(fresh.cwd, eq(&old.cwd));
    assert_that!(fresh.delegate.summary(), eq(&refused.delegate.summary()));

    // The brief names the old consultation, its transcript and the working tree, then asks, and
    // as the first question of a consultation it carries agentmux's notice about what a turn
    // leaves running.
    // The transcript it names is a copy of the old one's, in a directory of its own.
    let launches = harness.launcher.launches();
    let brief = launches.last().or_fail()?;
    let copy = copy_dir_of(&fresh.transcript_path)?.join("transcript.md");
    assert_that!(
        std::fs::read_to_string(&copy).or_fail()?,
        eq(&std::fs::read_to_string(&old.transcript_path).or_fail()?)
    );
    assert_that!(brief.has_flag("resume"), eq(false));
    assert_that!(
        brief.question,
        all![
            contains_substring(old.run_id.as_str()),
            contains_substring(copy.to_string_lossy().as_ref()),
            contains_substring("uncommitted work"),
            contains_substring("which a content filter kept refusing"),
            ends_with(
                indoc::formatdoc! {"
                    Finish the limit check.

                    ---

                    {TURN_END_NOTICE}"
                }
                .as_str()
            ),
        ]
    );
    let header = harness.store.page(&fresh.run_id, 0, 2_000)?.text;
    assert_that!(
        header,
        contains_substring(
            indoc::formatdoc! {"
                - continues: {}
            ", old.run_id}
            .as_str()
        )
    );

    // The old consultation points forward, and stops suggesting what has been done.
    let old_now = harness.store.status(&old.run_id)?;
    assert_that!(old_now.continued_by, some(eq(&fresh.run_id)));
    assert_that!(old_now.suggests_continue_fresh(), eq(false));
    Ok(())
}

/// A consultation is handed to another delegate by starting that one: it runs as the request says,
/// with the machine file's defaults and nothing the old one was given, and it reads the old
/// transcript, which names who ran before.
///
/// Claude may edit what `--add-dir` grants, which is its own copy of that transcript, so one that
/// edits its working directory is admitted as any started one is.
#[gtest]
fn another_delegate_takes_a_consultation_over() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CODEX_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
    ])?;
    let config = harness.dir.path().join("home/.config/agentmux");
    std::fs::create_dir_all(&config).or_fail()?;
    agentmux::testing::write_config_file(
        config.join("agentmux.toml"),
        indoc::indoc! {r#"
            [launch]
            request_env = ["PROBE"]

            [models.claude]
            opus = "claude-opus-5"

            [efforts.claude]
            "claude-opus-5" = "xhigh"
        "#},
    )
    .or_fail()?;
    let mut first = request(codex()?)?;
    first.env = BTreeMap::from([("PROBE".to_owned(), "old".to_owned())]);
    let old = harness.store.start(&first)?;

    let mut second = request(Delegate {
        model: ModelId::parse("opus").or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions {
            permission_mode: Some(ClaudePermissionMode::AcceptEdits),
            ..ClaudePermissions::default()
        }),
    })?;
    second.question = "Check that finding.".to_owned();
    second.label = Some(RunLabel::parse("CHECK yaml limits").or_fail()?);
    let new = harness.store.start_continuing(&old.run_id, &second)?;

    // As the request and the machine file say
    assert_that!(new.delegate.vendor(), eq(Vendor::Claude));
    assert_that!(new.delegate.model.as_str(), eq("claude-opus-5"));
    assert_that!(
        new.delegate.effort.as_ref().map(Effort::as_str),
        some(eq("xhigh"))
    );
    assert_that!(new.label, eq(&second.label));
    let launches = harness.launcher.launches();
    let [before, after] = launches.as_slice() else {
        return fail!("each consultation should have launched once");
    };
    assert_that!(before.env.get("PROBE"), some(eq("old")));
    assert_that!(after.env.get("PROBE"), none());

    // The handover: the brief, the transcript's copy, and the links both ways
    let copy = copy_dir_of(&new.transcript_path)?.join("transcript.md");
    assert_that!(
        after.question,
        all![
            contains_substring(format!("{}, whose last turn completed.", old.run_id)),
            contains_substring(copy.to_string_lossy().as_ref()),
            contains_substring("Check that finding."),
        ]
    );
    assert_that!(
        std::fs::read_to_string(&copy).or_fail()?,
        contains_substring("- delegate: codex gpt-6-astra effort=high")
    );
    assert_that!(new.continues, some(eq(&old.run_id)));
    assert_that!(
        harness.store.status(&old.run_id)?.continued_by,
        some(eq(&new.run_id))
    );

    // Its follow-ups are its own, in the mode it was started in.
    harness.store.follow_up(&new.run_id, "And the fix?")?;
    Ok(())
}

/// With no question, the new session is told to carry on with what the old one was doing.
#[gtest]
fn a_fresh_session_with_no_question_carries_on() -> Result<()> {
    let harness = harness([
        Script::completed(FLAGGED),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let old = harness.store.start(&request(codex()?)?)?;
    harness
        .store
        .continue_fresh(&old.run_id, None, PermissionOptions::default())?;
    let launches = harness.launcher.launches();
    let brief = launches.last().or_fail()?;
    assert_that!(
        brief.question,
        contains_substring("Carry on with the work that consultation was doing")
    );
    Ok(())
}

/// A Claude delegate reads only its working directory unless granted more, so every turn of its
/// consultation is granted the directory of the transcript's copy its brief names, which is the
/// successor's own: nothing else of the old consultation, and a copy the old one's later turns do
/// not change.
#[gtest]
fn a_claude_delegate_may_read_the_old_transcript() -> Result<()> {
    let harness = harness([
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
        Script::completed(fixtures::CLAUDE_HAPPY),
    ])?;
    let claude = Delegate {
        model: ModelId::parse("claude-opus-5").or_fail()?,
        effort: Some(Effort::parse("xhigh").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Claude(ClaudePermissions::default()),
    };
    let old = harness.store.start(&request(claude)?)?;
    let fresh =
        harness
            .store
            .continue_fresh(&old.run_id, Some("go on"), PermissionOptions::default())?;
    let copy_dir = copy_dir_of(&fresh.transcript_path)?;
    let copy = std::fs::read_to_string(copy_dir.join("transcript.md")).or_fail()?;

    harness.store.follow_up(&old.run_id, "and more?")?;
    harness.store.follow_up(&fresh.run_id, "and now?")?;

    let launches = harness.launcher.launches();
    assert_that!(launches.first().or_fail()?.has_flag("--add-dir"), eq(false));
    for successor_turn in [1, 3] {
        assert_that!(
            launches
                .get(successor_turn)
                .or_fail()?
                .has_flag_with("--add-dir", copy_dir.to_string_lossy().as_ref()),
            eq(true)
        );
    }
    assert_that!(
        std::fs::read_to_string(copy_dir.join("transcript.md")).or_fail()?,
        eq(&copy)
    );

    // A copy gone missing is not made up for with the old consultation's directory.
    std::fs::remove_dir_all(&copy_dir).or_fail()?;
    harness.store.follow_up(&fresh.run_id, "still there?")?;
    let old_dir = old.transcript_path.parent().or_fail()?;
    assert_that!(
        harness
            .launcher
            .launches()
            .last()
            .or_fail()?
            .has_flag_with("--add-dir", old_dir.to_string_lossy().as_ref()),
        eq(false)
    );
    Ok(())
}

/// A consultation still running has nothing settled to hand over, and nothing is launched.
#[gtest]
fn a_running_consultation_is_not_continued_afresh() -> Result<()> {
    let harness = harness([Script::running("")])?;
    let old = harness.store.start(&request(codex()?)?)?;
    assert_that!(
        harness
            .store
            .continue_fresh(&old.run_id, None, PermissionOptions::default()),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    assert_that!(harness.launcher.launches(), len(eq(1)));
    Ok(())
}

/// A delegate that survived its cancellation is settled but still writing in the working tree, so
/// no successor is started beside it.
#[gtest]
#[tokio::test]
async fn a_delegate_that_survived_its_cancellation_is_not_continued_beside() -> Result<()> {
    let harness = harness([Script::survives_stop("")])?;
    let old = harness.store.start(&request(codex()?)?)?;
    harness.store.cancel(&old.run_id).await?;
    assert_that!(
        harness
            .store
            .continue_fresh(&old.run_id, None, PermissionOptions::default()),
        err(matches_pattern!(RunError::StillRunning { .. }))
    );
    assert_that!(harness.launcher.launches(), len(eq(1)));
    Ok(())
}

/// A fresh session runs with the permission changes it is asked for, as a follow-up would, held
/// to the machine file's limits, rather than silently keeping the old consultation's.
#[gtest]
fn a_fresh_session_takes_the_permissions_it_is_asked_for() -> Result<()> {
    let harness = harness([
        Script::completed(FLAGGED),
        Script::completed(fixtures::CODEX_HAPPY),
    ])?;
    let read_only = Delegate {
        permissions: Permissions::Codex(CodexPermissions {
            sandbox: Some(SandboxMode::ReadOnly),
            network_access: None,
        }),
        ..codex()?
    };
    let old = harness.store.start(&request(read_only)?)?;
    let sandbox = |sandbox| PermissionOptions {
        sandbox: Some(sandbox),
        ..PermissionOptions::default()
    };

    // Past the built-in limit, refused before anything starts.
    assert_that!(
        harness
            .store
            .continue_fresh(&old.run_id, None, sandbox(SandboxMode::DangerFullAccess)),
        err(displays_as(contains_substring("exceeds")))
    );
    let fresh =
        harness
            .store
            .continue_fresh(&old.run_id, None, sandbox(SandboxMode::WorkspaceWrite))?;
    assert_that!(
        fresh.delegate.permissions,
        matches_pattern!(Permissions::Codex(matches_pattern!(CodexPermissions {
            sandbox: some(eq(&SandboxMode::WorkspaceWrite)),
            ..
        })))
    );
    Ok(())
}
