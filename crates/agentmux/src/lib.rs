//! Delegate a question to another vendor's coding agent and capture the whole transcript.
//!
//! A coding agent running in one vendor's harness can already spawn same-vendor subagents
//! natively.
//! Reaching the *other* vendor means spawning its CLI, and that spawn has half a dozen flags that
//! must all be right or the answer is silently lost — the process still exits zero and still
//! prints something plausible.
//! agentmux turns those flags into types, so a caller fills in a schema instead of composing a
//! command line, and gets back a durable, addressable transcript.
//!
//! # The shape
//!
//! - [`delegate`] — the closed set of delegates, and the exact argument vector each one needs.
//! - [`stream`] — folds each vendor's event stream into a transcript.
//!   Nothing else parses a capture.
//! - [`transcript`] — the vendor-neutral record of what a delegate said.
//! - [`accounting`] — what a consultation spent, derived from what its vendor reported.
//! - [`launch`] — turns a prepared invocation into a detached child writing to files.
//! - [`left_running`] — what a turn left running when it ended.
//! - [`driver`] — what every driver does as a process: start the CLI it runs in the CLI's place,
//!   contain what that CLI starts, and stop it.
//! - [`appserver`] — the driver that runs a Codex turn over `codex app-server`, so the turn can
//!   be steered while it runs.
//! - [`run`] — run directories, ids, lifecycle, retention and resume state.
//! - [`testing`] — a scripted launcher and the recorded vendor fixtures, so the whole pipeline
//!   runs with no credentials and no network.
//!
//! The dependency direction is one way: `transcript`, `left_running` and `delegate` import
//! nothing heavy; `stream` imports `transcript`; `accounting` imports `transcript` and
//! `delegate`; `driver` imports `delegate` and `left_running`; `appserver` imports `driver`,
//! `stream` and `delegate`; `run` imports `launch`, `stream`, `driver`, `appserver`, `accounting`
//! and `delegate`.
//! Nothing here knows about MCP, which is what makes the whole pipeline testable without a client.
//!
//! # Example
//!
//! ```no_run
//! # // Uses `no_run` because the example spawns a real delegate CLI and writes a run directory.
//! use std::sync::Arc;
//!
//! use agentmux::delegate::{AccountChoice, Delegate, Effort, ModelId, Permissions};
//! use agentmux::vendor::claude::ClaudePermissions;
//! use agentmux::launch::ProcessLauncher;
//! use agentmux::run::{Retention, RunStore, StartRequest};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let env = agentmux::host_env();
//! let store = RunStore::open(
//!     RunStore::default_root(&env)?,
//!     Arc::new(ProcessLauncher::new()),
//!     env,
//! )?;
//!
//! let status = store.start(&StartRequest {
//!     delegate: Delegate {
//!         model: ModelId::parse("opus")?,
//!         effort: Some(Effort::parse("xhigh")?),
//!         account: AccountChoice::Default,
//!         isolation: None,
//!         permissions: Permissions::Claude(ClaudePermissions::default()),
//!     },
//!     question: "Review the merge-base diff for correctness bugs.".to_owned(),
//!     attachments: Vec::new(),
//!     mcp_servers: Vec::new(),
//!     cwd: std::env::current_dir()?,
//!     retention: Retention::Ttl,
//!     env: Default::default(),
//!     billing: None,
//!     force_codex_exec: false,
//!     label: None,
//! })?;
//!
//! println!("consultation {} started", status.run_id);
//! # Ok(())
//! # }
//! ```

pub mod accounting;
pub mod appserver;
mod atomic_file;
pub mod attachment;
pub mod config;
pub mod delegate;
pub mod driver;
pub mod launch;
pub mod left_running;
pub mod models;
pub mod quota;
pub mod report;
pub mod run;
pub mod stream;
pub mod testing;
pub mod transcript;
pub mod vendor;

use std::collections::BTreeMap;

/// The environment agentmux itself was launched with.
///
/// Captured once and threaded through, rather than read from the process at each use, so a test
/// can supply a hostile environment and assert that none of it reaches a child.
/// Names are spelled the way the platform reads them, and a value that is not text is left out
/// rather than allowed to end the process.
#[must_use]
pub fn host_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| {
            Some((
                config::canonical_env_name(name.to_str()?),
                value.into_string().ok()?,
            ))
        })
        .collect()
}
