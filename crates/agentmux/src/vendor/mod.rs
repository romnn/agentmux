//! What is particular to each delegate CLI, one module per vendor.
//!
//! What every vendor shares — the delegate's header, its identity and environment — belongs to
//! [`crate::delegate`], and the run store's machinery to [`crate::run`].
//! A vendor's module holds what only its CLI decides: what it may do, how its launch is prepared,
//! how its stream folds, what its spend reports cover and where its quota is read.

pub mod acp;
pub mod agy;
pub mod claude;
pub mod codex;
pub mod opencode;
pub mod pi;

use std::path::Path;

/// Whether `path` is a regular file, following a symlink, and `false` when nothing is there.
///
/// # Errors
///
/// Returns any other error reading it, which leaves the answer unknown.
pub(crate) fn is_file(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}
