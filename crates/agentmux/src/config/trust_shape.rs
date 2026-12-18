//! Whether a configuration file is one only its owner could have written, where the platform
//! has no Unix ownership and permission bits to tell.

use std::path::Path;

use super::ConfigError;

/// Refuse a configuration file that is not a regular file.
///
/// Permission bits and ownership do not carry the same meaning on Windows, so only the shape is
/// checked there.
pub(super) fn refuse_if_untrusted(path: &Path, file: &std::fs::File) -> Result<(), ConfigError> {
    if file.metadata().is_ok_and(|metadata| !metadata.is_file()) {
        return Err(ConfigError::Untrusted {
            path: path.to_path_buf(),
            problem: "is not a regular file",
        });
    }
    Ok(())
}
