//! The models agy offers its login, which `agy models` prints.

use crate::models::{NativeModel, Query};

pub(crate) fn list(mut query: Query<'_>) -> Result<Vec<NativeModel>, String> {
    let mut env = std::mem::take(&mut query.admitted.env);
    super::configure_home(
        &mut env,
        query.admitted.isolation,
        Some(query.store_root),
        query.admitted.account_config_dir.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    let lines = query.output(&["models".to_owned()], &env)?;
    // An identifier and a name on each line, apart from the first, which says that agy is asking.
    // The effort is part of the identifier.
    Ok(lines
        .iter()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, name)| NativeModel {
            id: id.to_owned(),
            resolved: None,
            name: Some(name.trim().to_owned()),
            efforts: Vec::new(),
            takes_follow_ups: true,
        })
        .collect())
}
