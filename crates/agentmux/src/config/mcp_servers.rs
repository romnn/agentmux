//! `[mcp_servers.<name>]` in a machine file: the MCP servers a consultation may be given.
//!
//! A request names a server and never describes one, since a server is a program that runs as the
//! user (ADR 0073).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Config, ConfigError};
use crate::delegate::{DelegateError, Vendor};

/// One MCP server, which the delegate's CLI starts and speaks to over stdio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServer {
    /// The program: an absolute path, or a name to find on `PATH`.
    pub command: String,
    /// Its arguments, which are recorded with every turn and visible to other processes, and so
    /// must hold no secret.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl Config {
    /// The servers `names` that a consultation with `vendor` asks for, as this file defines them.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::NoMcpServers`] for a vendor whose CLI is not given any, and
    /// [`DelegateError::UnknownMcpServer`] for a name this file does not define.
    pub fn requested_mcp_servers(
        &self,
        vendor: Vendor,
        names: &[String],
    ) -> Result<BTreeMap<String, McpServer>, DelegateError> {
        if vendor != Vendor::Codex && !names.is_empty() {
            return Err(DelegateError::NoMcpServers(vendor));
        }
        names
            .iter()
            .map(|name| match self.mcp_servers.get(name) {
                Some(server) => Ok((name.clone(), server.clone())),
                None => Err(DelegateError::UnknownMcpServer {
                    name: name.clone(),
                    offered: self.mcp_servers.keys().cloned().collect(),
                }),
            })
            .collect()
    }

    /// Refuse a server Codex could not register under its name, or whose program a checkout could
    /// supply.
    pub(super) fn validate_mcp_servers(&self, path: &Path) -> Result<(), ConfigError> {
        for (name, McpServer { command, .. }) in &self.mcp_servers {
            let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
            let program = Path::new(command);
            let reason = if name.is_empty() || !name.bytes().all(plain) {
                "is not made of letters, digits, `_` and `-` alone"
            } else if command.is_empty() {
                "has an empty `command`"
            } else if !program.is_absolute() && program.components().count() > 1 {
                "has a relative `command`, which a checkout could supply; give its absolute path, \
                 or a name to find on PATH"
            } else {
                continue;
            };
            return Err(ConfigError::InvalidName {
                path: path.to_path_buf(),
                what: "the MCP server",
                value: name.clone(),
                reason,
            });
        }
        Ok(())
    }
}
