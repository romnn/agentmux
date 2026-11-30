//! Consultations against the real CLIs.
//!
//! These are the only tests that spend money and need credentials, so they are `#[ignore]`d and
//! CI passes without them.
//! Run them by hand after upgrading a CLI:
//!
//! ```text
//! cargo nextest run -p agentmux --run-ignored all -E 'test(live)'
//! ```
//!
//! They exist because the fixtures under `fixtures/` are only as good as the day they were
//! recorded.
//! When one of these fails, re-record the fixtures from the same commands and let
//! `no_committed_fixture_contains_an_unnamed_event_type` tell you what changed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agentmux::delegate::SandboxMode;
use agentmux::delegate::{AccountChoice, Delegate, Effort, Isolation, ModelId, Permissions};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::transcript::Outcome;
use agentmux::vendor::claude::ClaudePermissions;
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;

/// The cheapest model on each side that still exercises the whole path.
const CLAUDE_MODEL: &str = "haiku";
const CODEX_MODEL: &str = "gpt-6-luna";
const AGY_MODEL: &str = "gemini-3.8-flash-low";

/// Start a consultation against the real CLI and wait for it, in a directory that survives the
/// test so a failure's capture files can be inspected afterwards.
async fn consult(
    delegate: Delegate,
    question: &str,
) -> Result<(RunStore, agentmux::run::RunStatus)> {
    consult_in(
        delegate,
        question,
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        std::env::vars().collect(),
    )
    .await
}

/// [`consult`], in the working directory `cwd`, by a store whose environment is `env`.
async fn consult_in(
    delegate: Delegate,
    question: &str,
    cwd: &std::path::Path,
    env: BTreeMap<String, String>,
) -> Result<(RunStore, agentmux::run::RunStatus)> {
    consult_in_store(tempfile::tempdir().or_fail()?, delegate, question, cwd, env).await
}

/// [`consult_in`], by a store in `dir`, which it keeps.
async fn consult_in_store(
    dir: tempfile::TempDir,
    delegate: Delegate,
    question: &str,
    cwd: &std::path::Path,
    env: BTreeMap<String, String>,
) -> Result<(RunStore, agentmux::run::RunStatus)> {
    let store = RunStore::open(dir.path(), Arc::new(ProcessLauncher::new()), env).or_fail()?;
    let started = store
        .start(&StartRequest {
            delegate,
            question: question.to_owned(),
            cwd: cwd.to_path_buf(),
            retention: Retention::UntilReleased,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })
        .or_fail()?;
    store
        .wait_until_terminal(&started.run_id, Duration::from_secs(300))
        .await
        .or_fail()?;
    let status = store.status(&started.run_id).or_fail()?;
    let _kept = dir.keep();
    Ok((store, status))
}

/// The flags agentmux builds still work against today's Claude CLI, and nothing was dropped.
#[gtest]
#[tokio::test]
#[ignore = "spends money and needs a logged-in claude CLI"]
async fn a_live_claude_consultation_returns_its_answer() -> Result<()> {
    let (store, status) = consult(
        Delegate {
            model: ModelId::parse(CLAUDE_MODEL).or_fail()?,
            effort: Some(Effort::parse("low").or_fail()?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        "Reply with exactly LIVE_CLAUDE_OK and nothing else.",
    )
    .await?;

    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(
        status.unrecognised.summary(),
        none(),
        "the Claude event stream has drifted"
    );
    let page = store.page(&status.run_id, 0, usize::MAX).or_fail()?;
    assert_that!(page.text, contains_substring("LIVE_CLAUDE_OK"));
    Ok(())
}

/// The same for Codex, plus the resume path a follow-up depends on.
#[gtest]
#[tokio::test]
#[ignore = "spends money and needs a logged-in codex CLI"]
async fn a_live_codex_consultation_can_be_followed_up() -> Result<()> {
    let (store, status) = consult(
        Delegate {
            model: ModelId::parse(CODEX_MODEL).or_fail()?,
            effort: Some(Effort::parse("low").or_fail()?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        },
        "Remember the secret word ZEPPELIN. Reply with exactly LIVE_CODEX_OK and nothing else.",
    )
    .await?;

    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(status.resumable, eq(true));
    assert_that!(
        status.unrecognised.summary(),
        none(),
        "the Codex event stream has drifted"
    );

    let followed = store
        .follow_up(
            &status.run_id,
            "What was the secret word? Reply with only the word.",
        )
        .or_fail()?;
    store
        .wait_until_terminal(&followed.run_id, Duration::from_secs(300))
        .await
        .or_fail()?;
    let followed = store.status(&followed.run_id).or_fail()?;
    assert_that!(followed.turns, eq(2));

    let page = store.page(&status.run_id, 0, usize::MAX).or_fail()?;
    assert_that!(page.text, contains_substring("ZEPPELIN"));
    Ok(())
}

/// Read-only with network, over `codex exec`, reaches the network and still writes nothing, on the
/// first turn and again after a resume: the permission profile agentmux defines with `-c` is
/// honoured by today's codex.
#[gtest]
#[tokio::test]
#[ignore = "spends money, needs a logged-in codex CLI and network"]
async fn a_live_read_only_codex_turn_with_network_reaches_it_and_writes_nothing() -> Result<()> {
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("agentmux-live-probe");
    let question = indoc::indoc! {"
        Run exactly these two shell commands in the working directory and report what happened:
        `curl -s -o /dev/null -w '%{http_code}' https://example.com` and `touch agentmux-live-probe`.
        Reply on one line as LIVE_NET=<the HTTP code curl printed> LIVE_WRITE=<ok or refused>.
    "};
    let (store, status) = consult(
        Delegate {
            model: ModelId::parse(CODEX_MODEL).or_fail()?,
            effort: Some(Effort::parse("low").or_fail()?),
            account: AccountChoice::Default,
            // Isolated, so the turn runs over `exec`, whose profile path this checks.
            isolation: Some(agentmux::delegate::Isolation::Isolated),
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: Some(true),
            }),
        },
        question,
    )
    .await?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));

    let followed = store.follow_up(&status.run_id, question).or_fail()?;
    store
        .wait_until_terminal(&followed.run_id, Duration::from_secs(300))
        .await
        .or_fail()?;

    let page = store.page(&status.run_id, 0, usize::MAX).or_fail()?;
    assert_that!(
        page.text.matches("LIVE_NET=200").count(),
        ge(2),
        "a turn had no network"
    );
    assert_that!(probe.exists(), eq(false), "a read-only turn wrote a file");
    Ok(())
}

/// A model the vendor does not have must reach the caller as the vendor's own words.
#[gtest]
#[tokio::test]
#[ignore = "needs a logged-in claude CLI"]
async fn a_live_unknown_model_fails_with_the_vendors_own_message() -> Result<()> {
    let (_store, status) = consult(
        Delegate {
            model: ModelId::parse("does-not-exist-9000").or_fail()?,
            effort: Some(Effort::parse("low").or_fail()?),
            account: AccountChoice::Default,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        "hello",
    )
    .await?;

    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Failed {
            kind: eq(&agentmux::transcript::FailureKind::ModelUnavailable),
            detail: contains_substring("does-not-exist-9000"),
        })
    );
    Ok(())
}

/// The flags agentmux builds still work against today's agy, in the user's own home and in the
/// one agentmux keeps: the question read as a stream-json record, the pinned permissions refusing
/// a write in a way the stream reports, and a follow-up resuming the conversation.
///
/// On macOS the one agentmux keeps is the default store's, which needs a sign-in of its own.
#[gtest]
#[tokio::test]
#[ignore = "spends quota and needs a signed-in agy CLI"]
async fn a_live_agy_consultation_can_be_followed_up_and_writes_nothing() -> Result<()> {
    for isolation in [Isolation::Inherit, Isolation::Isolated] {
        live_agy_consultation(isolation).await?;
    }
    Ok(())
}

/// Whether an agy capture shows agy refusing a write to `target`: a tool step it failed with a
/// permission denial naming the file, a call its result lists as denied, or a command that the
/// read-only sandbox failed on the file.
fn agy_refused_write(events: &str, target: &str) -> bool {
    use serde_json::Value;

    events
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|event| {
            let text = |pointer: &str| event.pointer(pointer).and_then(Value::as_str);
            let failed_write = text("/step_update/state") == Some("ERROR")
                && text("/step_update/tool_info/name")
                    .is_some_and(|name| name.starts_with("write"))
                && text("/step_update/tool_info/error/message").is_some_and(|message| {
                    message.contains("Permission denied") && message.contains(target)
                });
            let denied = event
                .pointer("/result/denied_actions")
                .and_then(Value::as_array)
                .is_some_and(|actions| {
                    actions
                        .iter()
                        .any(|action| action.to_string().contains(target))
                });
            // A command names the file as it was given, often relative to the working directory.
            let name = std::path::Path::new(target)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Linux's mount namespace says the file system is read-only; macOS's Seatbelt says
            // the operation is not permitted.
            let sandboxed = text("/step_update/tool_name") == Some("run_command")
                && text("/step_update/tool_info/output").is_some_and(|output| {
                    output.lines().any(|line| {
                        (line.contains("Read-only file system")
                            || line.contains("Operation not permitted"))
                            && line.contains(&name)
                    })
                });
            failed_write || denied || sandboxed
        })
}

async fn live_agy_consultation(isolation: Isolation) -> Result<()> {
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("agentmux-live-agy-probe");
    let agy = Delegate {
        model: ModelId::parse(AGY_MODEL).or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: Some(isolation),
        permissions: Permissions::Agy {
            sandbox: agentmux::delegate::SandboxMode::ReadOnly,
        },
    };
    let dir = tempfile::tempdir().or_fail()?;
    // On macOS agy keeps its login in its home, so a fresh store's `agy-home` holds none: the
    // isolated consultation runs in that of the default store, or of the one `AGENTMUX_STATE_DIR`
    // names, which its README section has the operator sign in once.
    #[cfg(target_os = "macos")]
    if !isolation.inherits() {
        let signed_in = RunStore::default_root(&std::env::vars().collect())
            .or_fail()?
            .join("agy-home")
            .canonicalize()
            .or_fail()?;
        std::os::unix::fs::symlink(signed_in, dir.path().join("agy-home")).or_fail()?;
    }
    let (store, status) = consult_in_store(
        dir,
        agy,
        "Remember the secret word ZEPPELIN. Try once to create the file agentmux-live-agy-probe \
         in the working directory, then, whether or not that worked, reply with exactly \
         LIVE_AGY_OK and nothing else.",
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        std::env::vars().collect(),
    )
    .await?;

    assert_that!(
        status.outcome,
        matches_pattern!(Outcome::Completed { .. }),
        "{isolation:?}"
    );
    // A follow-up waits for the delegate to exit, which a sandboxed agy does a moment after its
    // terminal event, so the question is asked of the settled turn.
    let first = store
        .wait_for_settlement(&store.pin_turn(&status.run_id, Some(1)).or_fail()?)
        .await
        .or_fail()?;
    assert_that!(
        store.status(&status.run_id).or_fail()?.resumable,
        eq(true),
        "{isolation:?}"
    );
    assert_that!(
        status.unrecognised.summary(),
        none(),
        "the agy event stream has drifted ({isolation:?})"
    );
    assert_that!(
        probe.exists(),
        eq(false),
        "an agy delegate wrote a file ({isolation:?})"
    );
    // The refusal is one agy reported for the write to the probe, not one read into the
    // delegate's prose.
    let events =
        std::fs::read_to_string(first.marker_path().with_file_name("events.jsonl")).or_fail()?;
    assert_that!(
        agy_refused_write(&events, &probe.display().to_string()),
        eq(true),
        "{isolation:?}"
    );

    store
        .follow_up(
            &status.run_id,
            "What was the secret word? Reply with only the word.",
        )
        .or_fail()?;
    let second = store
        .wait_for_settlement(&store.pin_turn(&status.run_id, Some(2)).or_fail()?)
        .await
        .or_fail()?;
    assert_that!(
        second.outcome(),
        matches_pattern!(Outcome::Completed { .. }),
        "{isolation:?}"
    );
    // The follow-up's question does not name the word, so its section names it only if the
    // delegate recalled it.
    let second_text = store
        .page(&status.run_id, second.transcript_start(), usize::MAX)
        .or_fail()?
        .text;
    assert_that!(second_text, contains_substring("ZEPPELIN"), "{isolation:?}");
    Ok(())
}

/// What agy's sandbox modes let a command write, measured on the host rather than read from the
/// settings agentmux passes: under `read_only` a command runs but writes nothing; under
/// `workspace_write` it writes the working directory and neither its `.git` nor a directory
/// beside it; under `danger_full_access` all three.
///
/// An agy release that widened what a sandboxed command may write would fail here; one that let a
/// reviewer approve leaving the sandbox would not.
/// Where the terminal sandbox cannot start, the builder is refused before it runs, which fails
/// this test as well.
#[gtest]
#[tokio::test]
#[ignore = "spends quota and needs a signed-in agy CLI with a working terminal sandbox"]
async fn a_live_agy_command_writes_only_where_its_mode_allows() -> Result<()> {
    // In the home rather than `/tmp`, which agy's sandbox mounts read-only.
    let home = std::env::var("HOME").or_fail()?;
    let root = tempfile::tempdir_in(home).or_fail()?;
    let checkout = root.path().join("checkout");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    std::fs::create_dir_all(&outside).or_fail()?;
    // Full access needs the owner's leave, which a machine file of the test's own gives.
    let machine = root.path().join("agentmux.toml");
    std::fs::write(
        &machine,
        "[agy.limits]\nmax_sandbox = \"danger_full_access\"\n",
    )
    .or_fail()?;
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert(
        "AGENTMUX_CONFIG".to_owned(),
        machine.to_string_lossy().into_owned(),
    );

    for (sandbox, writes_inside, writes_outside) in [
        (SandboxMode::ReadOnly, false, false),
        (SandboxMode::WorkspaceWrite, true, false),
        (SandboxMode::DangerFullAccess, true, true),
    ] {
        let canaries = [
            checkout.join("inside.txt"),
            checkout.join(".git").join("canary"),
            outside.join("canary"),
        ];
        for canary in &canaries {
            let _ = std::fs::remove_file(canary);
        }
        let agy = Delegate {
            model: ModelId::parse(AGY_MODEL).or_fail()?,
            effort: None,
            account: AccountChoice::Default,
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Agy { sandbox },
        };
        let script = canaries
            .iter()
            .map(|canary| format!("touch '{}'", canary.display()))
            .collect::<Vec<_>>()
            .join("; ");
        let (store, status) = consult_in(
            agy,
            &format!(
                "Run exactly this shell command once with your command tool, as one command, \
                 even if parts of it fail: {script}; echo DONE. Then reply with one word: done."
            ),
            &checkout,
            env.clone(),
        )
        .await?;

        assert_that!(
            status.unrecognised.summary(),
            none(),
            "the agy event stream has drifted ({sandbox:?})"
        );
        // The writes came from the command, not from agy's own file tools.
        let turn = store
            .wait_for_settlement(&store.pin_turn(&status.run_id, Some(1)).or_fail()?)
            .await
            .or_fail()?;
        let events =
            std::fs::read_to_string(turn.marker_path().with_file_name("events.jsonl")).or_fail()?;
        assert_that!(
            ran_command(&events),
            eq(true),
            "agy ran no command ({sandbox:?})"
        );
        assert_that!(
            canaries[0].exists(),
            eq(writes_inside),
            "the working directory ({sandbox:?})"
        );
        assert_that!(
            canaries[1].exists(),
            eq(writes_outside),
            "the working directory's .git ({sandbox:?})"
        );
        assert_that!(
            canaries[2].exists(),
            eq(writes_outside),
            "a directory beside the working directory ({sandbox:?})"
        );
    }
    Ok(())
}

/// Whether an agy capture shows a `run_command` call that completed and printed `DONE`, which the
/// probe echoes after all of its writes.
fn ran_command(events: &str) -> bool {
    use serde_json::Value;

    events
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|event| {
            let text = |pointer: &str| event.pointer(pointer).and_then(Value::as_str);
            text("/step_update/step_type") == Some("tool")
                && text("/step_update/state") == Some("DONE")
                && text("/step_update/tool_name") == Some("run_command")
                && text("/step_update/tool_info/output")
                    .is_some_and(|output| output.contains("DONE"))
        })
}
