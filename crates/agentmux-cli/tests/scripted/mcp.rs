//! `agentmux mcp`, the MCP server, driven over its stdio by rmcp's client, as an MCP host drives
//! it.

use std::path::Path;
use std::time::Duration;

use googletest::prelude::*;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt as _};
use serde_json::{Map, Value};
use tokio::process::Child;

use super::cli::Agentmux;

/// How long one exchange with the server is given; a `wait` is bounded by the turn well inside it.
const EXCHANGE_WAIT: Duration = Duration::from_secs(60);

/// A running `agentmux mcp` with an initialized client session.
pub struct Mcp {
    client: RunningService<RoleClient, ()>,
    child: Child,
}

impl Mcp {
    /// Start `agentmux mcp` in `cwd` and initialize a session with it.
    pub async fn start(agentmux: &Agentmux, cwd: &Path) -> Result<Self> {
        let mut command = agentmux.command(cwd, &["mcp"]);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = command.spawn().or_fail()?;
        let output = child.stdout.take().or_fail()?;
        let input = child.stdin.take().or_fail()?;
        let client = tokio::time::timeout(EXCHANGE_WAIT, ().serve((output, input)))
            .await
            .or_fail()?
            .or_fail()?;
        Ok(Self { client, child })
    }

    /// The names of the tools the server offers.
    pub async fn tools(&self) -> Result<Vec<String>> {
        let tools = tokio::time::timeout(EXCHANGE_WAIT, self.client.list_all_tools())
            .await
            .or_fail()?
            .or_fail()?;
        Ok(tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect())
    }

    /// Call tool `name` with `arguments`, a JSON object, which must succeed, and return the text it
    /// answered.
    pub async fn call(&self, name: &str, arguments: Value) -> Result<String> {
        let arguments = arguments.as_object().cloned().or_fail()?;
        let called = tokio::time::timeout(
            EXCHANGE_WAIT,
            self.client
                .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(arguments)),
        )
        .await
        .or_fail()?
        .or_fail()?;
        let text: String = called
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .map(|content| content.text.as_str())
            .collect();
        verify_that!(called.is_error, not(some(eq(true))))
            .with_failure_message(|| format!("{name}: {text}"))?;
        Ok(text)
    }

    /// End the session, as a host closing it does, after which the server must exit cleanly.
    pub async fn close(mut self) -> Result<()> {
        tokio::time::timeout(EXCHANGE_WAIT, self.client.cancel())
            .await
            .or_fail()?
            .or_fail()?;
        let exited = tokio::time::timeout(EXCHANGE_WAIT, self.child.wait())
            .await
            .or_fail()?
            .or_fail()?;
        verify_that!(exited.success(), eq(true))
            .with_failure_message(|| format!("agentmux mcp exited with {exited}"))
    }
}

/// The `start` tool's arguments for the command-line delegate arguments `delegate`: each flag as
/// the parameter of the same name, `--flag`, `--flag=true` and `--flag=false` as booleans, and
/// `--flag value` as a string.
pub fn start_arguments(delegate: &[&str]) -> Result<Map<String, Value>> {
    let mut arguments = Map::new();
    let mut args = delegate.iter();
    while let Some(arg) = args.next() {
        let flag = arg.strip_prefix("--").or_fail()?;
        let (name, value) = match flag.split_once('=') {
            Some((name, "true")) => (name, Value::Bool(true)),
            Some((name, "false")) => (name, Value::Bool(false)),
            Some(_) => return Err(format!("no tool argument for {arg}")).or_fail(),
            None if matches!(flag, "ignore-user-config" | "enable-extensions") => {
                (flag, Value::Bool(true))
            }
            // The command line spells a sandbox with hyphens where the tools use underscores.
            None if flag == "sandbox" => (
                flag,
                Value::String(args.next().or_fail()?.replace('-', "_")),
            ),
            None => (flag, Value::String((*args.next().or_fail()?).to_owned())),
        };
        arguments.insert(name.replace('-', "_"), value);
    }
    Ok(arguments)
}
