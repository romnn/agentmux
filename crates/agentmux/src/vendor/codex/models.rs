//! The models Codex offers an account, which its app-server lists.
//!
//! A turn that ignores the user's configuration runs over `codex exec`, and the app-server cannot
//! ignore it.
//! Naming Codex's own provider keeps out the one that configuration may name, which leaves only a
//! catalog of its own (`model_catalog_json`, or `model_providers.openai.model_catalog_url`) to
//! tell the two apart.

use codex_app_server_protocol::envelope::{EncodeError, Message, RequestId};
use codex_app_server_protocol::{methods, types as wire};

use crate::models::{NativeModel, OWN_ENDPOINT, Query};

/// The id of the `model/list` request, whose answer ends the exchange.
const LIST_ID: RequestId = RequestId::Integer(2);

pub(crate) fn list(query: &Query<'_>) -> Result<Vec<NativeModel>, String> {
    let env = &query.admitted.env;
    if env.contains_key(super::CREDENTIAL_VARS.base_url) {
        return Err(OWN_ENDPOINT.to_owned());
    }
    let mut args = vec!["app-server".to_owned()];
    let provider = super::provider_args(env);
    if provider.is_empty() && !query.admitted.isolation.inherits() {
        args.extend(super::config_args(vec![
            r#"model_provider="openai""#.to_owned(),
        ]));
    }
    args.extend(provider);
    let input = requests().map_err(|err| format!("{err}: {}", err.source))?;
    let line = query.answer(
        &args,
        env,
        &input,
        |line| matches!(Message::parse(line), Ok(Message::Response { id, .. }) if id == LIST_ID),
    )?;
    match Message::parse(&line) {
        Ok(Message::Response {
            outcome: Ok(models),
            ..
        }) => read(models),
        Ok(Message::Response {
            outcome: Err(error),
            ..
        }) => Err(format!("codex app-server refused: {}", error.message)),
        _ => Err("codex app-server answered with something else".to_owned()),
    }
}

/// The handshake and the request, one message a line.
fn requests() -> Result<String, EncodeError> {
    let messages = [
        Message::request::<methods::Initialize>(
            RequestId::Integer(1),
            &crate::appserver::initialize_params(),
        )?,
        Message::notification::<methods::Initialized>(&())?,
        Message::request::<methods::ModelList>(LIST_ID, &wire::ModelListParams::default())?,
    ];
    Ok(messages
        .iter()
        .map(|message| message.to_line() + "\n")
        .collect())
}

fn read(models: serde_json::Value) -> Result<Vec<NativeModel>, String> {
    let models: wire::ModelListResponse = serde_json::from_value(models)
        .map_err(|error| format!("cannot read the models codex lists: {error}"))?;
    Ok(models
        .data
        .into_iter()
        .map(|model| NativeModel {
            id: model.model,
            resolved: None,
            name: Some(model.display_name),
            efforts: model
                .supported_reasoning_efforts
                .into_iter()
                .map(|effort| effort.reasoning_effort)
                .collect(),
            takes_follow_ups: true,
        })
        .collect())
}
