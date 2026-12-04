//! `agentmux mcp`, the MCP server, driven over its stdio as an MCP host drives it.

use std::path::Path;
use std::time::Duration;

use googletest::prelude::*;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};

use super::cli::Agentmux;

/// How long one exchange with the server is given; a `wait` is bounded by the turn well inside it.
const EXCHANGE_WAIT: Duration = Duration::from_secs(60);

/// A running `agentmux mcp`, initialized, to which tool calls are made one at a time.
pub struct Mcp {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Mcp {
    /// Start `agentmux mcp` in `cwd` and initialize the session.
    pub async fn start(agentmux: &Agentmux, cwd: &Path) -> Result<Self> {
        let mut command = agentmux.command(cwd, &["mcp"]);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = command.spawn().or_fail()?;
        let input = child.stdin.take().or_fail()?;
        let output = BufReader::new(child.stdout.take().or_fail()?).lines();
        let mut mcp = Self {
            child,
            input,
            output,
            next_id: 1,
        };
        mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "agentmux-tests", "version": "0"},
            }),
        )
        .await?;
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;
        Ok(mcp)
    }

    /// The names of the tools the server offers.
    pub async fn tools(&mut self) -> Result<Vec<String>> {
        let listed = self.request("tools/list", json!({})).await?;
        Ok(listed
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect())
    }

    /// Call tool `name` with `arguments`, which must succeed, and return the text it answered.
    pub async fn call(&mut self, name: &str, arguments: Value) -> Result<String> {
        let called = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await?;
        let text: String = called
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect();
        verify_that!(
            called.get("isError").and_then(Value::as_bool),
            not(some(eq(true)))
        )
        .with_failure_message(|| format!("{name}: {text}"))?;
        Ok(text)
    }

    /// Send one request and return its result, passing over the notifications before it.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let line = tokio::time::timeout(EXCHANGE_WAIT, self.output.next_line())
                .await
                .or_fail()?
                .or_fail()?
                .or_fail()?;
            let message: Value = serde_json::from_str(&line).or_fail()?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            verify_that!(message.get("error"), none())
                .with_failure_message(|| format!("{method}: {message}"))?;
            return message.get("result").cloned().or_fail();
        }
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let mut line = message.to_string();
        line.push('\n');
        self.input.write_all(line.as_bytes()).await.or_fail()?;
        self.input.flush().await.or_fail()
    }

    /// Close the server's input, so it exits as a host's closing session ends it.
    pub async fn close(mut self) -> Result<()> {
        self.input.shutdown().await.or_fail()?;
        drop(self.input);
        tokio::time::timeout(EXCHANGE_WAIT, self.child.wait())
            .await
            .or_fail()?
            .or_fail()?;
        Ok(())
    }
}

/// The `start` tool's arguments for the command-line delegate arguments `delegate`: each flag as
/// the parameter of the same name, its value a string, or a boolean where the flag takes one.
pub fn start_arguments(delegate: &[&str]) -> Result<Map<String, Value>> {
    let mut arguments = Map::new();
    let mut args = delegate.iter();
    while let Some(arg) = args.next() {
        let flag = arg.strip_prefix("--").or_fail()?;
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name, Value::Bool(value == "true")),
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
