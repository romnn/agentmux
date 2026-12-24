//! The models an opencode consultation could run: the ones the machine file declares for the
//! providers it defines, and the ones opencode finds for itself.

use crate::models::{Found, NativeModel, Query};

/// The models of both kinds.
///
/// Neither hides the other: a consultation runs on one provider, whatever becomes of the rest.
pub(crate) fn find(query: Query<'_>) -> Found {
    let providers = &query.config.opencode.providers;
    let mut found = Found {
        models: Vec::new(),
        missing: Vec::new(),
    };
    for (id, provider) in providers {
        if let Err(error) = provider.key(id, query.host_env) {
            found.missing.push(error.to_string());
            continue;
        }
        let declared = provider.models.iter().map(|(model, limits)| NativeModel {
            id: format!("{id}/{model}"),
            resolved: None,
            name: None,
            efforts: limits.efforts.iter().map(ToString::to_string).collect(),
        });
        found.models.extend(declared);
    }
    match list(query) {
        // A launch refuses a model of a configured provider that the file does not declare.
        Ok(own) => found.models.extend(own.into_iter().filter(|model| {
            let provider = model.id.split_once('/').map(|(provider, _)| provider);
            provider.is_none_or(|provider| !providers.contains_key(provider))
        })),
        Err(reason) => found.missing.push(reason),
    }
    found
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
    let lines = query.output(&args, &env)?;
    if lines.is_empty() {
        return Err(
            "opencode listed none, which it can do before its providers have loaded; ask again"
                .to_owned(),
        );
    }
    Ok(lines
        .into_iter()
        .filter(|line| line.contains('/'))
        .map(|id| NativeModel {
            id,
            resolved: None,
            name: None,
            efforts: Vec::new(),
        })
        .collect())
}
