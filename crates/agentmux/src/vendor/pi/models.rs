//! The models pi offers from the providers its configuration names, which its RPC mode lists.

use serde::Deserialize;

use crate::delegate::Permissions;
use crate::models::{NativeModel, Query};

const GET_MODELS: &str = indoc::indoc! {r#"
    {"id":"models","type":"get_available_models"}
"#};

#[derive(Deserialize)]
struct Response {
    data: Models,
}

#[derive(Deserialize)]
struct Models {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    provider: String,
    id: String,
    name: Option<String>,
}

pub(crate) fn list(mut query: Query<'_>) -> Result<Vec<NativeModel>, String> {
    let mut env = std::mem::take(&mut query.admitted.env);
    let isolation = query.admitted.isolation;
    super::configure_home(
        &mut env,
        isolation,
        Some(query.store_root),
        query.admitted.account_config_dir.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    let extensions = matches!(
        query.admitted.delegate.permissions,
        Permissions::Pi {
            extensions: Some(true)
        }
    );
    let args = super::native_args(isolation, extensions);
    let answer = query.answer(&args, &env, GET_MODELS, |line| {
        line.contains(r#""id":"models""#)
    })?;
    let answer: Response = serde_json::from_str(&answer)
        .map_err(|error| format!("cannot read the models pi lists: {error}"))?;
    Ok(answer
        .data
        .models
        .into_iter()
        .map(|model| NativeModel {
            id: format!("{}/{}", model.provider, model.id),
            resolved: None,
            name: model.name,
            // pi says only whether a model thinks, not at which levels.
            efforts: Vec::new(),
            takes_follow_ups: true,
        })
        .collect())
}
