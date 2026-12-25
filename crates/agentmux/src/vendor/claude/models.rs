//! The models Claude offers an account, which its control channel answers `initialize` with.

use serde::Deserialize;

use crate::models::{NativeModel, OWN_ENDPOINT, Query};

const INITIALIZE: &str = indoc::indoc! {r#"
    {"type":"control_request","request_id":"models","request":{"subtype":"initialize"}}
"#};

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
    let mut args: Vec<String> = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ]
    .map(str::to_owned)
    .into();
    args.extend(super::isolation_args(query.admitted.isolation));
    read(&query.answer(&args, env, INITIALIZE, |line| {
        line.contains(r#""control_response""#)
    })?)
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
