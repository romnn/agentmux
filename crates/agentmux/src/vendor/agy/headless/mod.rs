//! One Antigravity turn over the CLI's headless stream-json interface.

pub mod fold;
pub(crate) mod questions;

use std::collections::BTreeMap;

use super::{AgyPermissionRules, agy_settings, agy_user_rules};
use crate::delegate::{
    DelegateError, Effort, FromSession, Invocation, LaunchRequest, ModelId, PreparedLaunch,
    SandboxMode, TurnPlan, Vendor,
};
use crate::run::LaunchMode;

/// agy's own arguments for one turn under `isolation` and `sandbox`, with `env` pointed at the
/// home an isolated delegate runs in, the one the run store at `store_root` keeps for it.
///
/// # Errors
///
/// Returns [`DelegateError::AgySettingsUnreadable`] when agy's settings file in the home the delegate
/// runs in cannot be read, and [`DelegateError::AgyPathUnnameable`] when a delegate that may write
/// would be granted a path agy's rules cannot name.
pub(crate) fn native_args(
    model: &ModelId,
    effort: Option<&Effort>,
    plan: &TurnPlan<'_>,
    sandbox: SandboxMode,
    env: &BTreeMap<String, String>,
) -> Result<Vec<String>, DelegateError> {
    agy_args(model, effort, plan, sandbox, &agy_user_rules(env)?)
}

/// How a run store launches `invocation`, agy's own CLI for one turn: directly, reading its
/// question as the one stream-json record [`agy_input`] writes.
///
/// # Errors
///
/// Returns [`DelegateError::NoFork`] for a turn that forks a session, which agy does over ACP alone.
pub(crate) fn prepare(
    invocation: Invocation,
    request: &LaunchRequest<'_>,
) -> Result<PreparedLaunch, DelegateError> {
    if let Some(FromSession::Fork(_)) = request.from_session {
        return Err(DelegateError::NoFork(Vendor::Agy));
    }
    Ok(PreparedLaunch {
        invocation,
        mode: LaunchMode::DirectCli,
        driver_plan: None,
        text_only: Some(
            "agy takes them over ACP alone, which this turn runs without: it is a \
             `workspace_write` one, the machine file asks for `headless`, or agy is too old for ACP \
             or did not say its version in time",
        ),
    })
}

/// Argument vector for the agy CLI.
///
/// - `--print=` with `--input-format stream-json` and `--output-format stream-json`: the question
///   arrives on stdin as the one record [`agy_input`] writes, so it never enters the argument
///   vector, and the events stream as they happen.
///   `--print` takes the prompt as its value, which stream-json input leaves empty.
/// - `--conversation` on a resume.
/// - `--model` on every turn, and `--effort` only when one was named, as for the other CLIs.
/// - `--sandbox` under [`SandboxMode::WorkspaceWrite`], which runs commands in agy's terminal
///   sandbox.
/// - `--settings`, always: the permission policy [`agy_settings`] builds, which lets every mode
///   read the whole disk, so a directory the turn must read needs no `--add-dir`.
///
/// agy has no argument that skips the user's settings, hooks or MCP servers, so the run store
/// runs an isolated delegate with `HOME` set to a home it keeps for agy instead, which holds none
/// of them and no rules of the user's to carry over.
/// The project's own hooks, MCP servers and plugins load in either mode: agy finds them in any
/// directory it can read, and nothing turns them off.
/// ADR 0035 records why.
fn agy_args(
    model: &ModelId,
    effort: Option<&Effort>,
    plan: &TurnPlan<'_>,
    sandbox: SandboxMode,
    user_rules: &AgyPermissionRules,
) -> Result<Vec<String>, DelegateError> {
    let mut args: Vec<String> = [
        "--print=",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
    .map(str::to_owned)
    .into();
    if let Some(session) = plan.from_session.map(FromSession::session) {
        args.push("--conversation".to_owned());
        args.push(session.as_str().to_owned());
    }
    args.push("--model".to_owned());
    args.push(model.as_str().to_owned());
    if let Some(effort) = effort {
        args.push("--effort".to_owned());
        args.push(effort.as_str().to_owned());
    }
    if sandbox != SandboxMode::DangerFullAccess {
        args.push("--sandbox".to_owned());
    }
    args.push("--settings".to_owned());
    args.push(agy_settings(sandbox, plan, user_rules)?);
    Ok(args)
}

/// What an agy turn reads on stdin: its question as the one stream-json record agy takes.
///
/// Its end of input then ends the session once the turn is over.
pub(crate) fn agy_input(question: &str) -> String {
    let mut line =
        serde_json::json!({"event": "user", "message": {"content": question}}).to_string();
    line.push('\n');
    line
}
