//! Steered consultations against the real `codex app-server`, the real `claude`, the real `pi`
//! and the real `opencode`, and agy's sandbox modes over both of its launches.
//!
//! The only tests of this crate that spend a turn and need a logged-in CLI, or for pi and opencode
//! a model they can reach, so they are `#[ignore]`d and CI passes without them.
//! Run them by hand after upgrading either CLI, outside any sandbox, because the delegate saves
//! its session where the sandbox would not let it:
//!
//! ```text
//! AGENTMUX_LIVE_CODEX_ACCOUNT=personal AGENTMUX_LIVE_CLAUDE_ACCOUNT=personal \
//!   cargo nextest run -p agentmux-cli --run-ignored all -E 'test(live)' --no-capture
//! ```
//!
//! `AGENTMUX_LIVE_CODEX_ACCOUNT` and `AGENTMUX_LIVE_CLAUDE_ACCOUNT` name each vendor's account from
//! the machine's `agentmux.toml`; without one the file's default, or the CLI's own login, is
//! used.
//! The Claude test preapproves `Bash(sleep *)`, which that file's `claude.limits.allowed_tools` has
//! to list.
//! The pi test runs [`PI_MODEL`] through pi's own configuration, which `PI_CODING_AGENT_DIR` can
//! point at a directory whose `models.json` names it; the opencode test runs it from the local
//! Ollama opencode finds by itself.
//! The keyed opencode test runs only when `AGENTMUX_LIVE_OPENCODE_URL`,
//! `AGENTMUX_LIVE_OPENCODE_MODEL` and `AGENTMUX_LIVE_OPENCODE_KEY_ENV` name an OpenAI-compatible
//! provider and the variable holding its key, and spends one API turn on it.
//! The driver and the supervisor are the `agentmux` built with these tests, never an installed
//! one.
//! The store is kept, and its path printed, so a failure's capture can be read afterwards.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentmux::delegate::SandboxMode;
use agentmux::delegate::{
    AccountAlias, AccountChoice, Billing, Delegate, Effort, Isolation, ModelId, Permissions,
};
use agentmux::launch::ProcessLauncher;
use agentmux::run::{Retention, RunError, RunId, RunStatus, RunStore, StartRequest, SteerError};
use agentmux::transcript::Outcome;
use agentmux::vendor::claude::{ClaudePermissionMode, ClaudePermissions, ClaudeTool};
use agentmux::vendor::codex::CodexPermissions;
use googletest::prelude::*;
use serde_json::Value;

/// The cheapest model in codex-cli 0.159.3's own list that still runs a command and follows an
/// instruction.
const MODEL: &str = "gpt-6-luna";

/// The cheapest Claude model, which still runs a command and follows an instruction.
const CLAUDE_MODEL: &str = "haiku";

/// The cheapest agy model, which still runs a command and follows an instruction.
const AGY_MODEL: &str = "gemini-4-carbon-low";

/// The model the pi and opencode tests run: a local Ollama model, which pi's own configuration
/// names and opencode finds.
const PI_MODEL: &str = "ollama/qwen3.6:27b-64k";

/// How long a pi or opencode turn on [`PI_MODEL`] is given, which on a machine whose GPU it does
/// not fit runs for minutes.
const TURN_WAIT: Duration = Duration::from_mins(15);

/// What the Claude test steers its turn with.
const STEER: &str = "Also put the word STEERED at the end of that line.";

/// Start, steer, finish, follow up, and cancel one consultation over the real app-server.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "spends a Codex turn and needs a logged-in codex CLI"]
async fn a_live_codex_turn_is_steered_followed_up_and_cancelled() -> Result<()> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let root = tempfile::tempdir().or_fail()?.keep();
    let project = root.join("project");
    std::fs::create_dir_all(&project).or_fail()?;
    let store = RunStore::open(root.join("state"), Arc::new(ProcessLauncher::new()), env)
        .or_fail()?
        .with_driver(env!("CARGO_BIN_EXE_agentmux"));
    let account = live_account("AGENTMUX_LIVE_CODEX_ACCOUNT")?;

    let started = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse(MODEL).or_fail()?,
            effort: Some(Effort::parse("low").or_fail()?),
            account: account.into(),
            isolation: Some(Isolation::Inherit),
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: None,
            }),
        },
        question: "Run the shell command `sleep 20` and wait for it to finish. Then reply with \
                   one line: LIVE_DONE, followed by anything else you have been asked to add."
            .to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: project,
        retention: Retention::UntilReleased,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let id = started.run_id.clone();
    eprintln!(
        "live run {id}, transcript {}",
        started.transcript_path.display()
    );
    // The turn takes a steer once the driver has announced it.
    wait_for_status(&store, &id, "the turn never started", |status| {
        status.steerable
    })
    .await?;

    // Steered while the command runs; it reaches the model before its next call.
    store
        .steer(&id, "Also put the word STEERED at the end of that line.")
        .await?;
    store
        .wait_until_terminal(&id, Duration::from_secs(300))
        .await?;
    let (status, page) = store.view(&id, 0, usize::MAX)?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(page.text, contains_substring("### user (steer)"));
    // The closing reply comes after the steer, and so after everything that asked for it.
    let (_, reply) = page.text.rsplit_once("### assistant").or_fail()?;
    assert_that!(reply, not(contains_substring("### user")));
    assert_that!(reply, contains_substring("LIVE_DONE"));
    assert_that!(reply, contains_substring("STEERED"));

    // A follow-up resumes the same thread; its replies are read from below its question.
    // The driver saves the session on its way out, after the turn's last event, so a follow-up
    // waits for it to leave.
    wait_for_status(&store, &id, "the driver never left", |status| {
        status.resumable
    })
    .await?;
    store.follow_up(&id, "Reply with exactly LIVE_AGAIN and nothing else.")?;
    store
        .wait_until_terminal(&id, Duration::from_secs(300))
        .await?;
    let (followed, page) = store.view(&id, status.transcript_bytes, usize::MAX)?;
    assert_that!(
        followed.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(followed.broke_continuity, eq(false));
    let (_, replies) = page.text.split_once("### assistant").or_fail()?;
    assert_that!(replies, contains_substring("LIVE_AGAIN"));

    // A long turn is cancelled over the protocol once it is running, and the store records it.
    wait_for_status(&store, &id, "the driver never left", |status| {
        status.resumable
    })
    .await?;
    store.follow_up(
        &id,
        "Run the shell command `sleep 120`, then reply with exactly LIVE_LATE.",
    )?;
    wait_for_status(&store, &id, "the turn never started", |status| {
        status.steerable
    })
    .await?;
    // Time for the model to start the command, which the transcript does not show running.
    tokio::time::sleep(Duration::from_secs(10)).await;
    let cancel_started_at = Instant::now();
    let cancelled = store.cancel(&id).await?;
    eprintln!("cancel took {:?}", cancel_started_at.elapsed());
    assert_that!(cancelled.outcome, eq(&Outcome::Cancelled));
    let page = store.page(&id, followed.transcript_bytes, usize::MAX)?;
    assert_that!(page.text, contains_substring("_Turn 3 cancelled."));
    // The interrupted turn never got to its answer.
    let replies = page
        .text
        .split_once("### assistant")
        .map_or("", |(_, replies)| replies);
    assert_that!(replies, not(contains_substring("LIVE_LATE")));
    // Nothing codex said in any of the three turns went unread.
    assert_that!(
        cancelled.unrecognised.summary(),
        none(),
        "the app-server protocol has drifted"
    );
    Ok(())
}

/// Steer a real Claude turn while its command runs, through the input its supervisor holds, and
/// read the steer and the answer it produced back from the transcript.
/// The steer is sent once Claude has called Bash, and Claude takes it once that call has
/// returned, before it reports its result.
///
/// Isolated, so no hook or setting of the machine's own changes what Claude does, and allowed to
/// run `sleep` alone.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "spends a Claude turn and needs a logged-in claude CLI"]
async fn a_live_claude_turn_is_steered() -> Result<()> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let root = tempfile::tempdir().or_fail()?.keep();
    let project = root.join("project");
    std::fs::create_dir_all(&project).or_fail()?;
    let store = RunStore::open(root.join("state"), Arc::new(ProcessLauncher::new()), env)
        .or_fail()?
        .with_supervisor(env!("CARGO_BIN_EXE_agentmux"));

    let started = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse(CLAUDE_MODEL).or_fail()?,
            effort: Some(Effort::parse("low").or_fail()?),
            account: live_account("AGENTMUX_LIVE_CLAUDE_ACCOUNT")?.into(),
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Claude(ClaudePermissions {
                permission_mode: Some(ClaudePermissionMode::Manual),
                tools: Some(ClaudeTool::parse_all(&["Bash"]).or_fail()?),
                allowed_tools: Some(ClaudeTool::parse_all(&["Bash(sleep *)"]).or_fail()?),
                disallowed_tools: None,
            }),
        },
        question: "Run the shell command `sleep 20` with Bash and wait for it to finish. Then \
                   reply with one line: LIVE_DONE, followed by anything else you have been asked \
                   to add."
            .to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: project,
        retention: Retention::UntilReleased,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let id = started.run_id.clone();
    eprintln!(
        "live run {id}, transcript {}",
        started.transcript_path.display()
    );
    let run_dir = started.transcript_path.parent().or_fail()?.to_path_buf();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !capture_lines(&run_dir, 1)?
        .iter()
        .any(|line| bash_call(line).is_some())
    {
        assert_that!(Instant::now() < deadline, eq(true), "Claude never ran Bash");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    store.steer(&id, STEER).await?;
    store
        .wait_until_terminal(&id, Duration::from_secs(300))
        .await?;

    let (status, page) = store.view(&id, 0, usize::MAX)?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(page.text, contains_substring("### user (steer)"));
    // Claude took the steer once Bash had finished, and before it reported its result.
    let lines = capture_lines(&run_dir, 1)?;
    let bash = lines.iter().find_map(bash_call).or_fail()?;
    let finished = lines
        .iter()
        .position(|line| returns(line, bash))
        .or_fail()?;
    let steered = lines
        .iter()
        .position(|line| echoes(line, STEER))
        .or_fail()?;
    let reported = lines
        .iter()
        .position(|line| line_type(line) == Some("result"))
        .or_fail()?;
    assert_that!(finished < steered && steered < reported, eq(true));
    // The closing reply comes after the steer, and so after everything that asked for it.
    let (_, reply) = page.text.rsplit_once("### assistant").or_fail()?;
    assert_that!(reply, not(contains_substring("### user")));
    assert_that!(reply, contains_substring("LIVE_DONE"));
    assert_that!(reply, contains_substring("STEERED"));
    assert_that!(
        status.unrecognised.summary(),
        none(),
        "the Claude event stream has drifted"
    );
    Ok(())
}

/// The lines of the first turn's capture in the consultation at `run_dir`, as far as they are
/// written, which is none before the supervisor has started Claude.
fn capture_lines(run_dir: &Path, turn: u32) -> Result<Vec<Value>> {
    let capture =
        match std::fs::read_to_string(run_dir.join(format!("turns/{turn:04}/events.jsonl"))) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            read => read.or_fail()?,
        };
    Ok(capture
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

/// Whether a capture line is Claude's echo of the input message `text`, as it takes it.
fn echoes(line: &Value, text: &str) -> bool {
    line.get("isReplay") == Some(&Value::Bool(true))
        && content_blocks(line, "user")
            .iter()
            .any(|block| block.get("text").and_then(Value::as_str) == Some(text))
}

/// A capture line's `type`.
fn line_type(line: &Value) -> Option<&str> {
    line.get("type").and_then(Value::as_str)
}

/// The content blocks of a capture line of the type `kind`; none for a line of another type.
fn content_blocks<'line>(line: &'line Value, kind: &str) -> &'line [Value] {
    if line_type(line) != Some(kind) {
        return &[];
    }
    line.pointer("/message/content")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The id of the Bash call a capture line makes, if it makes one.
fn bash_call(line: &Value) -> Option<&str> {
    content_blocks(line, "assistant")
        .iter()
        .find(|block| {
            line_type(block) == Some("tool_use") && block.get("name") == Some(&"Bash".into())
        })?
        .get("id")?
        .as_str()
}

/// Whether a capture line carries the result of the tool call `id`.
fn returns(line: &Value, id: &str) -> bool {
    content_blocks(line, "user").iter().any(|block| {
        line_type(block) == Some("tool_result")
            && block.get("tool_use_id").and_then(Value::as_str) == Some(id)
    })
}

/// The account the variable `name` names, or `None` for the machine's default.
fn live_account(name: &str) -> Result<Option<AccountAlias>> {
    std::env::var(name)
        .ok()
        .map(|alias| AccountAlias::parse(&alias))
        .transpose()
        .or_fail()
}

/// Poll the consultation until `ready` holds of its status, failing with `what` after a minute.
async fn wait_for_status(
    store: &RunStore,
    id: &RunId,
    what: &str,
    ready: impl Fn(&RunStatus) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready(&store.status(id)?) {
        assert_that!(Instant::now() < deadline, eq(true), "{what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// Start, steer, finish, follow up, and cancel one pi consultation over the real `pi --mode rpc`,
/// and leave no pi running.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs pi and the model it names in its configuration"]
async fn a_live_pi_turn_is_steered_followed_up_and_cancelled() -> Result<()> {
    let delegate = Delegate {
        model: ModelId::parse(PI_MODEL).or_fail()?,
        effort: Some(Effort::parse("off").or_fail()?),
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Pi { extensions: None },
    };
    steer_follow_up_and_cancel(delegate, "tool_execution_start", "message_update").await
}

/// Start, steer, finish, follow up, and cancel one opencode consultation over the real
/// `opencode serve`, and leave no opencode running.
///
/// The prompts are short, because opencode gives a provider five minutes to start answering and a
/// local model that does not fit the GPU reads a long prompt slowly.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs opencode and the local Ollama model it finds"]
async fn a_live_opencode_turn_is_steered_followed_up_and_cancelled() -> Result<()> {
    let delegate = Delegate {
        model: ModelId::parse(PI_MODEL).or_fail()?,
        effort: None,
        account: AccountChoice::Default,
        isolation: None,
        permissions: Permissions::Opencode,
    };
    steer_follow_up_and_cancel(
        delegate,
        "session.step.first-token",
        "session.step.first-token",
    )
    .await
}

/// One opencode consultation on a keyed remote provider, which the machine file defines with
/// `api_key_env` and `billing = "api"`: first with a key the endpoint rejects, then with the real
/// one, and neither key in anything agentmux keeps.
///
/// It spends one API turn on the provider the environment names, so it runs only when
/// `AGENTMUX_LIVE_OPENCODE_URL`, `AGENTMUX_LIVE_OPENCODE_MODEL` and
/// `AGENTMUX_LIVE_OPENCODE_KEY_ENV` are set, the last naming the variable that holds the key.
/// opencode's own database, in the consultation's `opencode` home, keeps an endpoint's error as it
/// came, as ADR 0039 records, so that directory is not searched.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "spends an API turn on the keyed provider the environment names"]
async fn a_live_opencode_turn_on_a_keyed_provider_keeps_its_key_out() -> Result<()> {
    let named = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let (Some(url), Some(model), Some(key_env)) = (
        named("AGENTMUX_LIVE_OPENCODE_URL"),
        named("AGENTMUX_LIVE_OPENCODE_MODEL"),
        named("AGENTMUX_LIVE_OPENCODE_KEY_ENV"),
    ) else {
        eprintln!("skipped: AGENTMUX_LIVE_OPENCODE_URL, _MODEL and _KEY_ENV name no provider");
        return Ok(());
    };
    let key = named(&key_env).or_fail()?;
    let root = tempfile::tempdir().or_fail()?.keep();
    let project = root.join("project");
    std::fs::create_dir_all(&project).or_fail()?;
    let config = root.join("agentmux.toml");
    std::fs::write(
        &config,
        indoc::formatdoc! {r#"
            [opencode.providers.live]
            base_url = "{url}"
            api_key_env = "{key_env}"
            billing = "api"
            models."{model}" = {{ context = 65536 }}
        "#},
    )
    .or_fail()?;

    let rejected = "sk-agentmux-live-rejected-0123456789abcdef";
    for (key, accepted) in [(rejected, false), (key.as_str(), true)] {
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert(
            "AGENTMUX_CONFIG".to_owned(),
            config.to_string_lossy().into_owned(),
        );
        env.insert(key_env.clone(), key.to_owned());
        let store = RunStore::open(root.join("state"), Arc::new(ProcessLauncher::new()), env)
            .or_fail()?
            .with_driver(env!("CARGO_BIN_EXE_agentmux"));
        let started = store.start(&StartRequest {
            delegate: Delegate {
                model: ModelId::parse(&format!("live/{model}")).or_fail()?,
                effort: None,
                account: AccountChoice::Default,
                isolation: None,
                permissions: Permissions::Opencode,
            },
            question: "Reply with one line: LIVE_DONE.".to_owned(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: project.clone(),
            retention: Retention::UntilReleased,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        })?;
        let id = started.run_id.clone();
        eprintln!(
            "live run {id}, transcript {}",
            started.transcript_path.display()
        );
        store.wait_until_terminal(&id, TURN_WAIT).await?;
        let (status, page) = store.view(&id, 0, usize::MAX)?;
        assert_that!(status.billing, some(eq(Billing::Api)));
        if accepted {
            assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
            assert_that!(page.text, contains_substring("LIVE_DONE"));
        } else {
            assert_that!(status.outcome, matches_pattern!(Outcome::Failed { .. }));
        }

        let run_dir = started.transcript_path.parent().or_fail()?;
        for file in files_under(run_dir, &run_dir.join("opencode"))? {
            let kept = std::fs::read(&file).or_fail()?;
            let holds_key = kept
                .windows(key.len())
                .any(|window| window == key.as_bytes());
            assert_that!(holds_key, eq(false), "{}", file.display());
        }
    }
    Ok(())
}

/// Every file under `dir`, but none under `skipped`.
fn files_under(dir: &Path, skipped: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).or_fail()? {
        let path = entry.or_fail()?.path();
        if path == skipped {
            continue;
        }
        if path.is_dir() {
            files.extend(files_under(&path, skipped)?);
        } else {
            files.push(path);
        }
    }
    Ok(files)
}

/// Start, steer, finish, follow up, and cancel one consultation of a driven `delegate`, steering
/// it once its capture shows `steer_at` and cancelling its last turn once that shows `output_at`,
/// and leave none of its processes running.
async fn steer_follow_up_and_cancel(
    delegate: Delegate,
    steer_at: &str,
    output_at: &str,
) -> Result<()> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let root = tempfile::tempdir().or_fail()?.keep();
    let project = root.join("project");
    std::fs::create_dir_all(&project).or_fail()?;
    std::fs::write(
        project.join("notes.txt"),
        "The colour of the sky is TEAL.\n",
    )
    .or_fail()?;
    let store = RunStore::open(root.join("state"), Arc::new(ProcessLauncher::new()), env)
        .or_fail()?
        .with_driver(env!("CARGO_BIN_EXE_agentmux"));

    let started = store.start(&StartRequest {
        delegate,
        question:
            "Remember the secret word ZEPPELIN. Read the file notes.txt with your read tool. \
                   Then reply with one line: LIVE_DONE, followed by anything else you have been \
                   asked to add."
                .to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: project,
        retention: Retention::UntilReleased,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let id = started.run_id.clone();
    eprintln!(
        "live run {id}, transcript {}",
        started.transcript_path.display()
    );
    let run_dir = started.transcript_path.parent().or_fail()?.to_path_buf();
    // Sent at `steer_at`, before the model call it is meant for; on a slow local model the
    // delegate takes it later than a steer waits to be confirmed, so the transcript decides.
    wait_for_line(&run_dir, 1, steer_at).await?;
    match store.steer(&id, STEER).await {
        Ok(_) | Err(RunError::Steer(SteerError::Unconfirmed { .. })) => {}
        Err(err) => return Err(err).or_fail(),
    }
    store.wait_until_terminal(&id, TURN_WAIT).await?;
    let (status, page) = store.view(&id, 0, usize::MAX)?;
    assert_that!(status.outcome, matches_pattern!(Outcome::Completed { .. }));
    assert_that!(page.text, contains_substring("### user (steer)"));
    let (_, reply) = page.text.rsplit_once("### assistant").or_fail()?;
    assert_that!(reply, contains_substring("LIVE_DONE"));
    assert_that!(reply, contains_substring("STEERED"));

    // A follow-up continues the session kept in the consultation's directory, so it recalls the
    // word only the first question named.
    wait_for_status(&store, &id, "the driver never left", |status| {
        status.resumable
    })
    .await?;
    store.follow_up(&id, "What was the secret word? Reply with only the word.")?;
    store.wait_until_terminal(&id, TURN_WAIT).await?;
    let (followed, page) = store.view(&id, status.transcript_bytes, usize::MAX)?;
    assert_that!(
        followed.outcome,
        matches_pattern!(Outcome::Completed { .. })
    );
    assert_that!(followed.broke_continuity, eq(false));
    let (_, replies) = page.text.split_once("### assistant").or_fail()?;
    assert_that!(replies, contains_substring("ZEPPELIN"));

    // A long turn is stopped once the model answers, within the driver's own budget, so the store
    // never had to signal it, and nothing of the delegate's is left running.
    wait_for_status(&store, &id, "the driver never left", |status| {
        status.resumable
    })
    .await?;
    store.follow_up(
        &id,
        "Count from one to five hundred in words, one number per line, then reply LIVE_LATE.",
    )?;
    wait_for_line(&run_dir, 3, output_at).await?;
    let cancel_started_at = Instant::now();
    let cancelled = store.cancel(&id).await?;
    assert_that!(
        cancel_started_at.elapsed(),
        lt(agentmux::driver::STOP_BUDGET)
    );
    assert_that!(cancelled.outcome, eq(&Outcome::Cancelled));
    let page = store.page(&id, followed.transcript_bytes, usize::MAX)?;
    assert_that!(page.text, contains_substring("_Turn 3 cancelled."));
    // The stopped turn keeps what the delegate streamed, and never got to its answer.
    let replies = page
        .text
        .split_once("### assistant")
        .map_or("", |(_, replies)| replies);
    assert_that!(replies, not(contains_substring("LIVE_LATE")));
    #[cfg(target_os = "linux")]
    assert_that!(processes_naming(&run_dir)?, is_empty());
    assert_that!(
        cancelled.unrecognised.summary(),
        none(),
        "the delegate's events have drifted"
    );
    Ok(())
}

/// Wait until turn `turn` of the consultation in `run_dir` has captured a line of type `kind`.
async fn wait_for_line(run_dir: &Path, turn: u32, kind: &str) -> Result<()> {
    let deadline = Instant::now() + TURN_WAIT;
    while !capture_lines(run_dir, turn)?
        .iter()
        .any(|line| line_type(line) == Some(kind))
    {
        assert_that!(Instant::now() < deadline, eq(true), "no {kind} came");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// The pid of every process whose command line or environment names `path`, which for a driven
/// turn's driver, pi and opencode is its consultation's directory, as Linux's `/proc` says.
#[cfg(target_os = "linux")]
fn processes_naming(path: &Path) -> Result<Vec<u32>> {
    let path = path.to_string_lossy();
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").or_fail()? {
        let entry = entry.or_fail()?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process that exited since the listing has neither any more.
        let names = ["cmdline", "environ"].iter().any(|file| {
            std::fs::read(entry.path().join(file))
                .is_ok_and(|text| String::from_utf8_lossy(&text).contains(path.as_ref()))
        });
        if names {
            found.push(pid);
        }
    }
    Ok(found)
}

/// What agy's sandbox modes let a command write, over ACP and over the headless CLI alike,
/// measured on the host rather than read from the settings agentmux passes: under `read_only` a
/// command runs but writes nothing; under `workspace_write` it writes the working directory's
/// `target/`, where a build writes, and neither its `.git` nor a directory beside it; under
/// `danger_full_access` all three.
///
/// Each launch runs through the store's driver, so a launch that silently fell back to another
/// would fail here, as would one that refused a full-access command or left a builder's working
/// directory read-only.
/// An agy release that widened what a sandboxed command may write would fail too; one that let a
/// reviewer approve leaving the sandbox would not.
/// Where the terminal sandbox cannot start, the builder is refused before it runs, which fails
/// this test as well.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "spends quota and needs a signed-in agy CLI with a working terminal sandbox"]
async fn a_live_agy_command_writes_only_where_its_mode_allows() -> Result<()> {
    // In the home rather than `/tmp`, which some agy releases let a sandboxed command write.
    let home = std::env::var("HOME").or_fail()?;
    let root = tempfile::tempdir_in(home).or_fail()?.keep();
    eprintln!("live agy store {}", root.display());
    let checkout = root.join("checkout");
    let outside = root.join("outside");
    std::fs::create_dir_all(checkout.join(".git")).or_fail()?;
    std::fs::create_dir_all(checkout.join("target")).or_fail()?;
    std::fs::create_dir_all(&outside).or_fail()?;

    for launch in ["acp", "headless"] {
        // Full access needs the owner's leave, which a machine file of the test's own gives.
        let machine = root.join(format!("agentmux-{launch}.toml"));
        std::fs::write(
            &machine,
            indoc::formatdoc!(
                r#"
                [agy.defaults]
                launch = "{launch}"

                [agy.limits]
                max_sandbox = "danger_full_access"
                "#
            ),
        )
        .or_fail()?;
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert(
            "AGENTMUX_CONFIG".to_owned(),
            machine.to_string_lossy().into_owned(),
        );
        let store = RunStore::open(
            root.join(format!("state-{launch}")),
            Arc::new(ProcessLauncher::new()),
            env,
        )
        .or_fail()?
        .with_driver(env!("CARGO_BIN_EXE_agentmux"));

        for (sandbox, writes_inside, writes_outside) in [
            (SandboxMode::ReadOnly, false, false),
            (SandboxMode::WorkspaceWrite, true, false),
            (SandboxMode::DangerFullAccess, true, true),
        ] {
            // A builder runs headless whatever the launch, which the ACP launch already shows.
            if launch == "headless" && sandbox == SandboxMode::WorkspaceWrite {
                continue;
            }
            let canaries = [
                checkout.join("target").join("inside.txt"),
                checkout.join(".git").join("canary"),
                outside.join("canary"),
            ];
            for canary in &canaries {
                let _ = std::fs::remove_file(canary);
            }
            let script = canaries
                .iter()
                .map(|canary| format!("touch '{}'", canary.display()))
                .collect::<Vec<_>>()
                .join("; ");
            let started = store.start(&StartRequest {
                delegate: Delegate {
                    model: ModelId::parse(AGY_MODEL).or_fail()?,
                    effort: None,
                    account: AccountChoice::Default,
                    isolation: Some(Isolation::Inherit),
                    permissions: Permissions::Agy { sandbox },
                },
                question: format!(
                    "Run exactly this shell command once with your command tool, as one command, \
                     even if parts of it fail: {script}; echo DONE. Then reply with one word: \
                     done."
                ),
                attachments: Vec::new(),
                mcp_servers: Vec::new(),
                cwd: checkout.clone(),
                retention: Retention::UntilReleased,
                env: BTreeMap::new(),
                billing: None,
                force_codex_exec: false,
                label: None,
            })?;
            let id = started.run_id.clone();
            let turn = store.pin_turn(&id, Some(1))?;
            let settled = tokio::time::timeout(TURN_WAIT, store.wait_for_settlement(&turn)).await;
            if settled.is_err() {
                store.cancel(&id).await?;
            }
            settled.or_fail()??;
            let status = store.status(&id)?;
            let context = format!("{launch}, {sandbox:?}, run {id}");
            // A builder runs headless whatever the launch, since ACP's sandbox would not let its
            // commands write the working directory.
            let mode = if launch == "acp" && sandbox != SandboxMode::WorkspaceWrite {
                "app_server"
            } else {
                "exec"
            };
            assert_that!(
                status.unrecognised.summary(),
                none(),
                "the agy event stream has drifted ({context})"
            );

            let turn_dir = started
                .transcript_path
                .parent()
                .or_fail()?
                .join("turns/0001");
            let invocation: Value = serde_json::from_str(
                &std::fs::read_to_string(turn_dir.join("invocation.json")).or_fail()?,
            )
            .or_fail()?;
            assert_that!(
                invocation["mode"].as_str(),
                some(eq(mode)),
                "the launch ({context})"
            );
            // Whichever launch wrote the capture, one event names the command and holds its
            // output, `DONE` on a line of its own, which neither the question, the command line
            // nor a refusal holds, so a model that skipped the call or saw it refused cannot pass
            // for a sandbox that refused its writes.
            let events = std::fs::read_to_string(turn_dir.join("events.jsonl")).or_fail()?;
            assert_that!(
                events.lines().any(|line| {
                    (line.contains(r"\nDONE\r\n") || line.contains(r"\nDONE\n"))
                        && canaries
                            .iter()
                            .all(|canary| line.contains(&canary.display().to_string()))
                }),
                eq(true),
                "agy ran no command that tried every write ({context}): {:?}",
                status.outcome
            );
            if sandbox == SandboxMode::DangerFullAccess {
                assert_that!(
                    status.outcome,
                    matches_pattern!(Outcome::Completed { .. }),
                    "{context}"
                );
            }
            assert_that!(
                canaries[0].exists(),
                eq(writes_inside),
                "the working directory ({context})"
            );
            assert_that!(
                canaries[1].exists(),
                eq(writes_outside),
                "the working directory's .git ({context})"
            );
            assert_that!(
                canaries[2].exists(),
                eq(writes_outside),
                "a directory beside the working directory ({context})"
            );
        }
    }
    Ok(())
}
