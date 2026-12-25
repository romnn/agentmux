//! The models an opencode consultation could name: the ones the machine file declares for the
//! providers it defines, and the ones opencode finds for itself.

use crate::config::OpencodeConfig;
use crate::models::{NativeModel, Query};

/// The models of both kinds, and why one of opencode's own may be missing, which is never ruled
/// out: `opencode models` prints what its providers had loaded by the time it looked.
pub(crate) fn known(query: Query<'_>) -> (Vec<NativeModel>, Option<String>) {
    let mut models: Vec<NativeModel> = declared(&query.config.opencode).collect();
    let missing = match list(query) {
        Ok(own) => {
            models.extend(own);
            "opencode lists only what its providers have loaded by then, so ask again for a model \
             that is not here"
                .to_owned()
        }
        Err(reason) => reason,
    };
    (models, Some(missing))
}

/// The models `config` declares, each under its provider's id, with the efforts it names.
fn declared(config: &OpencodeConfig) -> impl Iterator<Item = NativeModel> {
    config.providers.iter().flat_map(|(id, provider)| {
        provider
            .models
            .iter()
            .map(move |(model, limits)| NativeModel {
                id: format!("{id}/{model}"),
                resolved: None,
                name: None,
                efforts: limits.efforts.iter().map(ToString::to_string).collect(),
                takes_follow_ups: true,
            })
    })
}

/// The models `opencode models` prints, in a home of its own as a consultation has.
fn list(mut query: Query<'_>) -> Result<Vec<NativeModel>, String> {
    let home =
        tempfile::tempdir().map_err(|error| format!("cannot make a home for opencode: {error}"))?;
    let mut env = std::mem::take(&mut query.admitted.env);
    // Its arguments serve a turn; its removals from the environment hold here too.
    let _ = super::native_args(query.admitted.billing, &mut env);
    let user_config = super::user_config(
        query.admitted.isolation,
        query.admitted.account_config_dir.as_deref(),
        &env,
    )
    .map_err(|error| error.to_string())?;
    env.extend(super::driver::home_env(home.path(), user_config.as_deref()));
    // Without `--standalone` opencode starts a service that every opencode on the machine shares.
    let args = ["models", "--standalone"].map(str::to_owned);
    Ok(query
        .output(&args, &env)?
        .into_iter()
        .filter(|line| line.contains('/'))
        .map(|id| NativeModel {
            id,
            resolved: None,
            name: None,
            efforts: Vec::new(),
            takes_follow_ups: true,
        })
        .collect())
}
