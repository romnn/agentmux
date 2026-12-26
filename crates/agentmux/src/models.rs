//! Which models a delegate can run, as its own CLI lists them.
//!
//! agentmux keeps no roster of models, so the CLI is asked, which costs no model turn.
//! It is asked in the environment a consultation would launch it in, with the same account and the
//! same share of the user's configuration, because that is what decides the answer: the CLI run
//! from a shell lists models a delegate cannot start, and misses providers the machine file
//! defines.
//!
//! Whether a name can run is not decided here: the run store puts each one to `start`'s own
//! checks, so the list and a launch cannot disagree about it.
//!
//! What a CLI lists is what it advertises.
//! The provider can still refuse a turn.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Config;
use crate::delegate::{AccountAlias, Admitted, ModelId, Vendor};
use crate::vendor::{acp, agy, claude, codex, opencode, pi};

/// How long a CLI may take to list its models.
///
/// opencode starts a server of its own to answer, which takes many seconds on a loaded machine.
pub(crate) const LISTING_TIMEOUT: Duration = Duration::from_secs(45);

/// What a consultation with one delegate on one account can name as its `model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelCatalog {
    /// Whose CLI was asked.
    pub vendor: Vendor,
    /// The account it was asked for, or `None` for the CLI's own login.
    pub account: Option<AccountAlias>,
    /// The machine file's aliases, the models it declares, and then what the CLI listed, in its
    /// order.
    pub models: Vec<ListedModel>,
    /// Why the CLI's own models, or some of them, may not be among them: it could not be asked, or
    /// it does not say whether it listed all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
}

/// One identifier a consultation can name as its `model`, and what `start` makes of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedModel {
    /// The identifier.
    pub model: String,
    /// What runs in its place, for one the machine file rewrites.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs: Option<String>,
    /// The CLI's own name for the model that runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether a consultation naming it takes no follow-up, as with an ACP agent that cannot go on
    /// with a session.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_follow_ups: bool,
    /// The efforts the model that runs takes; empty when the CLI does not say.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// What `start` would answer a consultation naming it, for one it refuses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

impl ModelCatalog {
    /// Leave only the models whose identifier, target or name contains `text`, in any case.
    pub fn retain_matching(&mut self, text: &str) {
        let text = text.to_lowercase();
        self.models.retain(|listed| {
            [
                Some(&listed.model),
                listed.runs.as_ref(),
                listed.name.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|field| field.to_lowercase().contains(&text))
        });
    }
}

impl ListedModel {
    /// What a consultation naming `asked` gets: the model `start` launches for it, described as
    /// `known` describes that model, or the refusal `start` answers with.
    pub(crate) fn new(
        asked: String,
        launched: Result<String, String>,
        known: &[NativeModel],
    ) -> Self {
        let (launched, refused) = match launched {
            Ok(launched) => (Some(launched), None),
            Err(refusal) => (None, Some(refusal)),
        };
        let described = launched.as_ref().and_then(|launched| {
            known
                .iter()
                .find(|model| [Some(&model.id), model.resolved.as_ref()].contains(&Some(launched)))
        });
        Self {
            name: described.and_then(|model| model.name.clone()),
            efforts: described.map_or_else(Vec::new, |model| model.efforts.clone()),
            no_follow_ups: described.is_some_and(|model| !model.takes_follow_ups),
            runs: launched.filter(|launched| *launched != asked),
            model: asked,
            refused,
        }
    }
}

/// A model as a vendor's CLI lists it, or as the machine file declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeModel {
    /// What the CLI takes as the model.
    pub(crate) id: String,
    /// The full identifier `id` stands for, where the CLI says so.
    pub(crate) resolved: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) efforts: Vec<String>,
    /// Whether a consultation with it takes a follow-up.
    pub(crate) takes_follow_ups: bool,
}

/// What an exchange with a program does once it has read a line.
pub(crate) enum Next {
    /// Reads on.
    Read,
    /// Sends the program this, and reads on.
    Send(String),
    /// Ends, with all that was asked for.
    Stop,
}

/// How an exchange with a program ended.
#[derive(PartialEq, Eq)]
enum Ended {
    Answered,
    /// The program closed its output first.
    Closed,
    /// The time was up first.
    Late,
}

/// Where a vendor's CLI is asked for its models: as a consultation in `cwd` would launch it.
pub(crate) struct Query<'a> {
    pub(crate) admitted: Admitted,
    pub(crate) config: &'a Config,
    pub(crate) cwd: &'a Path,
    /// The run store's directory, which holds the isolated homes.
    pub(crate) store_root: &'a Path,
}

impl Query<'_> {
    /// The models the vendor's module finds, and why any may be missing.
    pub(crate) fn known(self) -> (Vec<NativeModel>, Option<String>) {
        let listed = match self.admitted.delegate.vendor() {
            Vendor::Claude => claude::models::list(&self),
            Vendor::Codex => codex::models::list(&self),
            Vendor::Agy => agy::models::list(self),
            Vendor::Pi => pi::models::list(self),
            Vendor::Opencode => return opencode::models::known(self),
            Vendor::Acp => return acp::models::known(&self),
        };
        match listed {
            Ok(models) => (models, None),
            Err(reason) => (Vec::new(), Some(reason)),
        }
    }

    /// The full identifier of the model the CLI runs for each of `names`, where that is another
    /// than the name.
    ///
    /// Only Claude takes names besides a model's identifier, such as `opus`.
    /// A name it does not know is left out, and so is every name when it cannot be asked.
    pub(crate) fn runs(&self, names: &[&ModelId]) -> BTreeMap<ModelId, ModelId> {
        match self.admitted.delegate.vendor() {
            Vendor::Claude => claude::models::runs(self, names).unwrap_or_else(|reason| {
                tracing::warn!(
                    reason,
                    "cannot tell which models Claude's own names stand for"
                );
                BTreeMap::new()
            }),
            Vendor::Codex | Vendor::Agy | Vendor::Pi | Vendor::Opencode | Vendor::Acp => {
                BTreeMap::new()
            }
        }
    }

    /// The lines the CLI prints for `args` in `env`, once it has exited without a failure.
    pub(crate) fn output(
        &self,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, String> {
        self.exchange(self.program(), args, env, "", LISTING_TIMEOUT, |_| {
            Next::Read
        })
    }

    /// The first line `answers` accepts from the CLI, which gets `input` and serves requests until
    /// its input ends.
    pub(crate) fn answer(
        &self,
        args: &[String],
        env: &BTreeMap<String, String>,
        input: &str,
        answers: fn(&str) -> bool,
    ) -> Result<String, String> {
        let program = self.program();
        let next = |line: &str| {
            if answers(line) {
                Next::Stop
            } else {
                Next::Read
            }
        };
        self.exchange(program, args, env, input, LISTING_TIMEOUT, next)?
            .pop()
            .filter(|line| answers(line))
            .ok_or_else(|| format!("`{program}` ended without listing its models"))
    }

    fn program(&self) -> &'static str {
        self.admitted.delegate.vendor().program()
    }

    /// Start `program`, send it `input`, and do what `next` says of each line it prints, until that
    /// ends the exchange or the program does, for `limit` at most; returns what it printed.
    pub(crate) fn exchange(
        &self,
        program: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        input: &str,
        limit: Duration,
        mut next: impl FnMut(&str) -> Next,
    ) -> Result<Vec<String>, String> {
        let cannot_run = |error: std::io::Error| format!("cannot run `{program}`: {error}");
        let mut errors = tempfile::tempfile().map_err(cannot_run)?;
        let stderr = errors.try_clone().map_err(cannot_run)?;
        let deadline = Instant::now() + limit;
        let mut child = crate::launch::spawn_cli(program, |program| {
            Command::new(program)
                .args(args)
                .env_clear()
                .envs(env)
                .current_dir(self.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(stderr.try_clone()?)
                .spawn()
        })
        .map_err(cannot_run)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(format!("`{program}` did not offer its input and output"));
        };
        // On a thread of its own, so a CLI that never answers cannot hang the caller.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // A caller that has what it asked for listens no more.
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        let mut lines = Vec::new();
        // Its input stays open until it has answered: a CLI that serves requests ends with it.
        let ended = {
            let mut stdin = stdin;
            let mut send = |text: &str| {
                // One that has already gone says why on its error output, which is read below.
                let _ = stdin
                    .write_all(text.as_bytes())
                    .and_then(|()| stdin.flush());
            };
            send(input);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let line = match receiver.recv_timeout(left) {
                    Ok(line) => line,
                    Err(RecvTimeoutError::Disconnected) => break Ended::Closed,
                    Err(RecvTimeoutError::Timeout) => break Ended::Late,
                };
                let step = next(&line);
                lines.push(line);
                match step {
                    Next::Read => {}
                    Next::Send(text) => send(&text),
                    Next::Stop => break Ended::Answered,
                }
            }
        };
        // One that closed its output without answering is about to exit, and its status says
        // whether it failed.
        let mut exited = None;
        if ended == Ended::Closed {
            while exited.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                exited = child.try_wait().map_err(cannot_run)?;
            }
        }
        let _ = child.kill();
        let _ = child.wait();

        if ended != Ended::Answered && exited.is_none() {
            return Err(format!(
                "`{program}` did not answer within {}s",
                limit.as_secs()
            ));
        }
        if exited.is_some_and(|status| !status.success()) {
            let mut said = String::new();
            let _ = errors
                .rewind()
                .and_then(|()| errors.read_to_string(&mut said));
            let said = said.trim().lines().next().unwrap_or("it gave no reason");
            return Err(format!("`{program}` failed: {said}"));
        }
        Ok(lines)
    }
}

/// Why a CLI is not asked about an account that names its own endpoint.
pub(crate) const OWN_ENDPOINT: &str = "the account names its own endpoint, whose models the CLI \
                                       does not know; ask whoever runs it";
