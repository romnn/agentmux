//! The programs a machine file defines for a request to name: `[mcp_servers.<name>]`, the MCP
//! servers a consultation may be given, and `[acp_agents.<name>]`, the agents it may be held with.
//!
//! A request names one and never describes it, since each runs as the user (ADR 0073, ADR 0075).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Config, ConfigError};
use crate::delegate::{Delegate, DelegateError, Vendor};

/// One program, which is spoken to over stdio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    /// What to run: an absolute path, or a name to find on `PATH`.
    pub command: String,
    /// Its arguments, which are recorded with every turn and visible to other processes, and so
    /// must hold no secret.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl Config {
    /// The MCP servers `names` that a consultation with `vendor` asks for, as this file defines
    /// them.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::NoMcpServers`] for a vendor whose CLI is not given any, and
    /// [`DelegateError::UnknownMcpServer`] for a name this file does not define.
    pub fn requested_mcp_servers(
        &self,
        vendor: Vendor,
        names: &[String],
    ) -> Result<BTreeMap<String, Program>, DelegateError> {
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

    /// The agent `delegate`'s model names, when it is an ACP delegate, as this file defines it.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::UnknownAcpAgent`] for one this file does not define.
    pub(crate) fn acp_agent(&self, delegate: &Delegate) -> Result<Option<Program>, DelegateError> {
        if delegate.vendor() != Vendor::Acp {
            return Ok(None);
        }
        let (name, _) = crate::vendor::acp::agent_and_model(&delegate.model);
        match self.acp_agents.get(name) {
            Some(agent) => Ok(Some(agent.clone())),
            None => Err(DelegateError::UnknownAcpAgent {
                name: name.to_owned(),
                offered: self.acp_agents.keys().cloned().collect(),
            }),
        }
    }

    /// Refuse a program whose name could not be asked for or registered, or that a checkout could
    /// supply.
    pub(super) fn validate_programs(&self, path: &Path) -> Result<(), ConfigError> {
        let servers = self
            .mcp_servers
            .iter()
            .map(|entry| ("the MCP server", entry));
        let agents = self.acp_agents.iter().map(|entry| ("the ACP agent", entry));
        for (what, (name, Program { command, .. })) in servers.chain(agents) {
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
                what,
                value: name.clone(),
                reason,
            });
        }
        Ok(())
    }
}
