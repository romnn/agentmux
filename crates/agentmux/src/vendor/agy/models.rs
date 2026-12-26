//! The models agy offers its login, which `agy models` prints, and the effort in their names.

use std::collections::BTreeMap;

use crate::config::RunningModel;
use crate::delegate::ModelId;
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

/// The model and the effort in a name that agy lists, such as `gemini-4-carbon-high`.
///
/// agy lists every model once for each effort, and also takes the model alone.
pub(super) fn split_effort(name: &str) -> (&str, Option<&str>) {
    match name.rsplit_once('-') {
        Some((model, effort @ ("low" | "medium" | "high" | "xhigh" | "max"))) => {
            (model, Some(effort))
        }
        _ => (name, None),
    }
}

/// What agy runs for each of `names` that carries an effort.
pub(crate) fn runs(names: &[&ModelId]) -> BTreeMap<ModelId, RunningModel> {
    names
        .iter()
        .filter_map(|name| {
            let (model, effort) = split_effort(name.as_str());
            effort?;
            let running = RunningModel {
                model: ModelId::parse(model).ok()?,
                names_effort: true,
            };
            Some(((*name).clone(), running))
        })
        .collect()
}
