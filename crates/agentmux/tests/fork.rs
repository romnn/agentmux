//! Forking a consultation, through the scripted launcher.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use agentmux::delegate::{Delegate, PermissionOptions, SandboxMode, Vendor};
use agentmux::run::{Retention, RunLabel, RunStatus, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher};
use googletest::prelude::*;

/// A Claude turn in `session` that ends with the session's price at `cost_usd`.
fn answer(session: &str, cost_usd: f64) -> Script {
    Script::completed(indoc::formatdoc! {r#"
        {{"type":"system","subtype":"init","session_id":"{session}"}}
        {{"type":"assistant","message":{{"content":[{{"type":"text","text":"An answer."}}]}}}}
        {{"type":"result","is_error":false,"result":"An answer.","session_id":"{session}","usage":{{"input_tokens":10,"output_tokens":5}},"total_cost_usd":{cost_usd}}}
    "#})
}

const SOURCE: &str = "85ff2d6a-ec24-47cf-a4f8-486a5bb06814";
const FORK: &str = "9f1c21f8-1b3d-4a7e-9a0c-2d6f4b8e5c10";
const SECOND_FORK: &str = "4be0643f-1d98-473b-97cd-ca98a65347dd";

struct Machine {
    dir: tempfile::TempDir,
    launcher: Arc<ScriptedLauncher>,
    store: RunStore,
}

impl Machine {
    fn new(scripts: impl IntoIterator<Item = Script>) -> Result<Self> {
        let dir = tempfile::tempdir().or_fail()?;
        // A release whose price is the session's running total.
        let launcher = ScriptedLauncher::new(scripts)
            .with_cli_version("2.1.277 (Claude Code)")
            .saving_sessions_in(dir.path());
        let launcher = Arc::new(launcher);
        let home = dir.path().join("home").to_string_lossy().into_owned();
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), home),
        ]);
        let state = dir.path().join("state");
        let store = RunStore::open(state, Arc::clone(&launcher) as Arc<_>, env).or_fail()?;
        Ok(Self {
            dir,
            launcher,
            store,
        })
    }

    fn start(&self, vendor: Vendor, options: PermissionOptions) -> Result<RunStatus> {
        self.store
            .start(&StartRequest {
                delegate: Delegate::from_parts(vendor, "a-model", None, None, options).or_fail()?,
                question: "Review the parser.".to_owned(),
                attachments: Vec::new(),
                cwd: self.dir.path().join("project"),
                retention: Retention::Ttl,
                env: BTreeMap::new(),
                billing: None,
                force_codex_exec: false,
                label: Some(RunLabel::parse("REVIEW parser").or_fail()?),
            })
            .or_fail()
    }

    /// Fork `source`, changing nothing: the fork, or the refusal.
    async fn fork(
        &self,
        source: &RunStatus,
        question: &str,
    ) -> std::result::Result<RunStatus, String> {
        let same = PermissionOptions::default();
        self.store
            .fork(&source.run_id, question, &[], same, None)
            .await
            .map_err(|refusal| refusal.to_string())
    }
}

/// A fork is a consultation of its own in a fork of the native session: it holds its own turn and
/// what that spent, names what it forked, keeps that one's transcript, and can be forked too.
#[gtest]
#[tokio::test]
async fn a_fork_is_a_consultation_of_its_own() -> Result<()> {
    let machine = Machine::new([
        answer(SOURCE, 0.5),
        answer(FORK, 0.75),
        answer(SECOND_FORK, 1.0),
    ])?;
    let source = machine.start(Vendor::Claude, PermissionOptions::default())?;
    let transcript = std::fs::read_to_string(&source.transcript_path).or_fail()?;

    let fork = machine
        .fork(&source, "And without the cache?")
        .await
        .or_fail()?;
    assert_that!(fork.run_id, not(eq(&source.run_id)));
    assert_that!(fork.turns, eq(1));
    assert_that!(fork.cost_usd, some(approx_eq(0.25)));
    assert_that!(
        fork.label.as_ref().map(RunLabel::as_str),
        some(eq("REVIEW parser"))
    );
    assert_that!(fork.delegate.summary(), eq(&source.delegate.summary()));
    let launches = machine.launcher.launches();
    let launch = launches.last().or_fail()?;
    assert_that!(launch.has_flag_with("--resume", SOURCE), eq(true));
    assert_that!(launch.has_flag("--fork-session"), eq(true));

    // The record says where it began, and the source is as it was.
    let from = fork.forked_from.as_ref().or_fail()?;
    assert_that!(from.run_id(), eq(&source.run_id));
    assert_that!(from.turn_number(), eq(1));
    assert_that!(
        std::fs::read_to_string(&fork.transcript_path).or_fail()?,
        contains_substring(format!("- forked from: {} after turn 1", source.run_id))
    );
    assert_that!(
        std::fs::read_to_string(fork.transcript_path.with_file_name("forked-from.md")).or_fail()?,
        eq(&transcript)
    );
    let left = machine.store.status(&source.run_id).or_fail()?;
    assert_that!(left.turns, eq(1));
    assert_that!(
        std::fs::read_to_string(&source.transcript_path).or_fail()?,
        eq(&transcript)
    );

    let again = machine.fork(&fork, "And with both?").await.or_fail()?;
    assert_that!(again.cost_usd, some(approx_eq(0.25)));
    let launches = machine.launcher.launches();
    assert_that!(
        launches.last().or_fail()?.has_flag_with("--resume", FORK),
        eq(true)
    );
    Ok(())
}

/// A consultation that cannot be forked is refused, and nothing is left behind.
#[gtest]
#[tokio::test]
async fn a_fork_that_cannot_be_made_is_refused() -> Result<()> {
    // Its delegate is still at work
    let machine = Machine::new([Script::running(indoc::formatdoc! {r#"
        {{"type":"system","subtype":"init","session_id":"{SOURCE}"}}
    "#})])?;
    let running = machine.start(Vendor::Claude, PermissionOptions::default())?;
    assert_that!(
        machine.fork(&running, "And now?").await,
        err(contains_substring("still running"))
    );

    // An agy delegate that may write runs without ACP, which alone can fork
    let mut machine = Machine::new([Script::completed(agentmux::testing::fixtures::AGY_TOOL_USE)])?;
    machine.store = machine.store.with_driver(PathBuf::from("/opt/agentmux"));
    let writer = PermissionOptions {
        sandbox: Some(SandboxMode::WorkspaceWrite),
        ..PermissionOptions::default()
    };
    let headless = machine.start(Vendor::Agy, writer)?;
    assert_that!(
        machine.fork(&headless, "And now?").await,
        err(contains_substring("agy cannot fork a session"))
    );
    assert_that!(
        machine
            .store
            .list(10, &agentmux::run::ListFilter::default())
            .or_fail()?,
        len(eq(1))
    );
    Ok(())
}
