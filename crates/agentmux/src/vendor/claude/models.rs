//! What Claude's control channel says of models, without a model turn: those it offers an account,
//! which it answers `initialize` with, and the one it runs for a name, which is among the settings
//! it applies.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::RunningModel;
use crate::delegate::{Isolation, ModelId};
use crate::models::{NativeModel, Next, OWN_ENDPOINT, Query};

/// How long Claude may take to say what its names stand for, which it does in well under a second.
///
/// A launch waits for it, and goes on without an answer.
const NAMES_TIMEOUT: Duration = Duration::from_secs(10);

/// What a name ends in to ask for the model with the wider context.
const WIDE_CONTEXT: &str = "[1m]";

#[derive(Deserialize)]
struct ControlResponse {
    response: Answer,
}

#[derive(Deserialize)]
struct Answer {
    response: Initialized,
}

#[derive(Deserialize)]
struct Initialized {
    models: Vec<Model>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    /// What `--model` takes, such as `opus`.
    value: String,
    /// The full identifier it stands for.
    #[serde(rename = "resolvedModel")]
    resolved: Option<String>,
    display_name: Option<String>,
    #[serde(default)]
    supported_effort_levels: Vec<String>,
}

pub(crate) fn list(query: &Query<'_>) -> Result<Vec<NativeModel>, String> {
    let env = &query.admitted.env;
    if env.contains_key(super::CREDENTIAL_VARS.base_url) {
        return Err(OWN_ENDPOINT.to_owned());
    }
    let args = asking_args(query.admitted.isolation);
    let initialize = request("models", &json!({"subtype": "initialize"}));
    read(&query.answer(&args, env, &initialize, |line| {
        line.contains(r#""control_response""#)
    })?)
}

/// The arguments of a Claude that is only asked something.
///
/// It reads the settings a delegate would, which decide what a name stands for, but runs no hook
/// and starts no MCP server of the user's.
fn asking_args(isolation: Isolation) -> Vec<String> {
    let mut args = vec![
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--settings",
        r#"{"disableAllHooks":true}"#,
        "--strict-mcp-config",
        "--mcp-config",
        super::EMPTY_MCP_CONFIG,
    ];
    if !isolation.inherits() {
        args.extend(["--setting-sources", ""]);
    }
    args.into_iter().map(str::to_owned).collect()
}

/// The full identifier of the model Claude runs for each of `names`.
///
/// Each name is applied as a setting of the process and the setting Claude applies for it is read
/// back, which Claude answers by itself.
/// Its request to switch models would say the same, but asks Anthropic about each name first.
///
/// # Errors
///
/// Returns why Claude did not answer for all of them.
pub(crate) fn runs(
    query: &Query<'_>,
    names: &[&ModelId],
) -> Result<BTreeMap<ModelId, RunningModel>, String> {
    let apply = |name: &ModelId| {
        let settings = json!({"model": name});
        request(
            APPLY,
            &json!({"subtype": "apply_flag_settings", "settings": settings}),
        )
    };
    let mut waiting = names.iter().copied();
    let Some(mut name) = waiting.next() else {
        return Ok(BTreeMap::new());
    };
    let mut runs = BTreeMap::new();
    let args = asking_args(query.admitted.isolation);
    let env = &query.admitted.env;
    let first = apply(name);
    // One request at a time, since Claude does not say that it takes them in order.
    let next = |line: &str| {
        let answer: Value = serde_json::from_str(line).unwrap_or_default();
        let text = |pointer| answer.pointer(pointer).and_then(Value::as_str);
        match text("/response/request_id") {
            Some(APPLY) if text("/response/subtype") == Some("success") => {
                return Next::Send(request(READ, &json!({"subtype": "get_settings"})));
            }
            // Its settings would say what another name runs.
            Some(APPLY) => return Next::Stop,
            Some(READ) => {}
            _ => return Next::Read,
        }
        let model = text("/response/response/applied/model")
            // Claude keeps the ending for a model that can also run without it, which is no other
            // model.
            .map(|model| model.strip_suffix(WIDE_CONTEXT).unwrap_or(model))
            .and_then(|model| ModelId::parse(model).ok());
        let Some(model) = model else {
            return Next::Stop;
        };
        let running = RunningModel {
            model,
            names_effort: false,
        };
        runs.insert(name.clone(), running);
        match waiting.next() {
            Some(next) => {
                name = next;
                Next::Send(apply(name))
            }
            None => Next::Stop,
        }
    };
    query.exchange("claude", &args, env, &first, NAMES_TIMEOUT, next)?;
    match names.iter().find(|name| !runs.contains_key(**name)) {
        None => Ok(runs),
        Some(name) => Err(format!("`claude` does not say which model `{name}` runs")),
    }
}

/// The ids of the two requests a name takes, one after the other.
const APPLY: &str = "apply";
const READ: &str = "read";

/// One request on Claude's control channel, as the line it reads.
fn request(id: &str, request: &Value) -> String {
    let line = json!({"type": "control_request", "request_id": id, "request": request});
    format!("{line}\n")
}

fn read(line: &str) -> Result<Vec<NativeModel>, String> {
    let answer: ControlResponse = serde_json::from_str(line)
        .map_err(|error| format!("cannot read the models Claude lists: {error}"))?;
    Ok(answer
        .response
        .response
        .models
        .into_iter()
        .map(|model| NativeModel {
            id: model.value,
            resolved: model.resolved,
            name: model.display_name,
            efforts: model.supported_effort_levels,
            takes_follow_ups: true,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::*;

    /// Claude Code 2.1's answer, cut to two models: the efforts are the model's own, and one that
    /// takes none lists none.
    #[gtest]
    fn the_models_claude_answers_initialize_with_are_read() -> Result<()> {
        let models = read(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"models","response":{"commands":[],"models":[{"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus 5.6","description":"For complex work","supportsEffort":true,"supportedEffortLevels":["low","high"]},{"value":"haiku","displayName":"Haiku 5.5"}]}}}"#,
        )
        .or_fail()?;
        let shown: Vec<String> = models.iter().map(|model| format!("{model:?}")).collect();
        assert_that!(
            shown,
            elements_are![
                eq(
                    r#"NativeModel { id: "opus", resolved: Some("claude-opus-5-6"), name: Some("Opus 5.6"), efforts: ["low", "high"], takes_follow_ups: true }"#
                ),
                eq(
                    r#"NativeModel { id: "haiku", resolved: None, name: Some("Haiku 5.5"), efforts: [], takes_follow_ups: true }"#
                ),
            ]
        );
        Ok(())
    }
}
