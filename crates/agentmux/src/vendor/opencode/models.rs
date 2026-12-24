//! The models opencode finds for itself, which `opencode models` prints, in a home of its own as
//! a consultation has.
//!
//! The providers the machine file defines are not asked: the file declares their models.

use crate::models::{NativeModel, Query};

pub(crate) fn list(mut query: Query<'_>) -> Result<Vec<NativeModel>, String> {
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
