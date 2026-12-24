//! Which models a delegate can run, as its own CLI lists them.
//!
//! agentmux keeps no roster of models, so the CLI is asked, which costs no model turn.
//! It is asked in the environment a consultation would launch it in, with the same account and the
//! same share of the user's configuration, because that is what decides the answer: the CLI run
//! from a shell lists models a delegate cannot start, and misses providers the machine file
//! defines.
//!
//! What a CLI lists is what it advertises. The provider can still refuse a turn.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::{Config, ModelRules};
use crate::delegate::{AccountAlias, Admitted, ModelId, Vendor};
use crate::vendor::{agy, claude, codex, opencode, pi};

/// How long a CLI may take to list its models.
///
/// opencode starts a server of its own to answer, which takes many seconds on a loaded machine.
const LISTING_TIMEOUT: Duration = Duration::from_secs(45);

/// What one delegate can run on one account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelCatalog {
    /// Whose CLI was asked.
    pub vendor: Vendor,
    /// The account it was asked for, or `None` for the CLI's own login.
    pub account: Option<AccountAlias>,
    /// What it said.
    #[serde(flatten)]
    pub listing: Listing,
}

/// What asking a CLI for its models came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Listing {
    /// It answered, perhaps with none.
    Listed {
        /// What a consultation can name as its `model`: the machine file's aliases, then what the
        /// CLI listed, in its order.
        models: Vec<ListedModel>,
        /// Why some models are missing from the list, for each part that could not be had.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        missing: Vec<String>,
    },
    /// It could not be asked, which says nothing about what it can run.
    Unavailable {
        /// Why.
        reason: String,
    },
}

/// One identifier a consultation can name as its `model`.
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
    /// The efforts the model that runs takes; empty when the CLI does not say.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// What to do instead, for a model the machine file blocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

impl ModelCatalog {
    /// Leave only the models whose identifier, target or name contains `text`, in any case.
    pub fn retain_matching(&mut self, text: &str) {
        let text = text.to_lowercase();
        if let Listing::Listed { models, .. } = &mut self.listing {
            models.retain(|listed| {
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
}

/// A model as a vendor's CLI lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeModel {
    /// What the CLI takes as the model.
    pub(crate) id: String,
    /// The full identifier `id` stands for, where the CLI says so.
    pub(crate) resolved: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) efforts: Vec<String>,
}

/// The models a vendor's module found, and why any others are missing.
pub(crate) struct Found {
    pub(crate) models: Vec<NativeModel>,
    pub(crate) missing: Vec<String>,
}

impl From<Result<Vec<NativeModel>, String>> for Found {
    fn from(asked: Result<Vec<NativeModel>, String>) -> Self {
        let (models, missing) = match asked {
            Ok(models) => (models, Vec::new()),
            Err(reason) => (Vec::new(), vec![reason]),
        };
        Self { models, missing }
    }
}

/// Where a vendor's CLI is asked for its models: as a consultation in `cwd` would launch it.
pub(crate) struct Query<'a> {
    pub(crate) admitted: Admitted,
    pub(crate) config: &'a Config,
    pub(crate) host_env: &'a BTreeMap<String, String>,
    pub(crate) cwd: &'a Path,
    /// The run store's directory, which holds the isolated homes.
    pub(crate) store_root: &'a Path,
}

impl Query<'_> {
    /// What a consultation could name, or why the CLI could not be asked.
    pub(crate) fn listing(self) -> Listing {
        let rules = self.config.model_rules(self.admitted.delegate.vendor());
        let Found { models, missing } = match self.admitted.delegate.vendor() {
            Vendor::Claude => claude::models::list(&self).into(),
            Vendor::Codex => codex::models::list(&self).into(),
            Vendor::Agy => agy::models::list(self).into(),
            Vendor::Pi => pi::models::list(self).into(),
            Vendor::Opencode => opencode::models::find(self),
        };
        if models.is_empty() && !missing.is_empty() {
            return Listing::Unavailable {
                reason: missing.join("; "),
            };
        }
        Listing::Listed {
            models: listed(&models, rules),
            missing,
        }
    }

    /// The lines the CLI prints for `args` in `env`, once it has exited without a failure.
    pub(crate) fn output(
        &self,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, String> {
        self.run(args, env, "", |_| false)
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
        self.run(args, env, input, answers)?
            .pop()
            .filter(|line| answers(line))
            .ok_or_else(|| {
                let program = self.admitted.delegate.vendor().program();
                format!("`{program}` ended without listing its models")
            })
    }

    /// Run the CLI until it prints a line `answers` accepts or exits, and return what it printed.
    fn run(
        &self,
        args: &[String],
        env: &BTreeMap<String, String>,
        input: &str,
        answers: fn(&str) -> bool,
    ) -> Result<Vec<String>, String> {
        let program = self.admitted.delegate.vendor().program();
        let cannot_run = |error: std::io::Error| format!("cannot run `{program}`: {error}");
        let mut errors = tempfile::tempfile().map_err(cannot_run)?;
        let stderr = errors.try_clone().map_err(cannot_run)?;
        crate::launch::keep_std_handles_from_children();
        let deadline = Instant::now() + LISTING_TIMEOUT;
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
            let mut lines = Vec::new();
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let answered = answers(&line);
                lines.push(line);
                if answered {
                    let _ = sender.send((lines, true));
                    return;
                }
            }
            // A caller that stopped waiting has already reported the timeout.
            let _ = sender.send((lines, false));
        });
        // Its input stays open until it has answered: a CLI that serves requests ends with it.
        let printed = {
            let mut stdin = stdin;
            // One that has already gone says why on its error output, which is read below.
            let _ = stdin
                .write_all(input.as_bytes())
                .and_then(|()| stdin.flush());
            receiver.recv_timeout(LISTING_TIMEOUT)
        };
        // One that closed its output without answering is about to exit, and its status says
        // whether it failed.
        let mut exited = None;
        if matches!(printed, Ok((_, false))) {
            while exited.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                exited = child.try_wait().map_err(cannot_run)?;
            }
        }
        let _ = child.kill();
        let _ = child.wait();

        let (lines, answered) = printed.unwrap_or_default();
        if !answered && exited.is_none() {
            return Err(format!(
                "`{program}` did not list its models within {}s",
                LISTING_TIMEOUT.as_secs()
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

/// What a consultation can name, given what the CLI lists and what the machine's `rules` make of
/// each name: a rewritten one is described by the model that runs in its place.
pub(crate) fn listed(native: &[NativeModel], rules: ModelRules<'_>) -> Vec<ListedModel> {
    let aliases: Vec<ModelId> = rules.aliases().map(|(alias, _)| alias.clone()).collect();
    let named = native
        .iter()
        .filter_map(|model| ModelId::parse(&model.id).ok())
        .filter(|id| !aliases.contains(id));
    aliases
        .iter()
        .cloned()
        .chain(named)
        .map(|asked| {
            let (launched, blocked) = match rules.resolve(&asked) {
                Ok(resolved) => (resolved.launched, None),
                Err(refused) => (refused.model, Some(refused.blocked.to_string())),
            };
            let known = native.iter().find(|model| {
                [Some(&model.id), model.resolved.as_ref()].contains(&Some(&launched.to_string()))
            });
            ListedModel {
                runs: (launched != asked).then(|| launched.to_string()),
                model: asked.to_string(),
                name: known.and_then(|model| model.name.clone()),
                efforts: known.map_or_else(Vec::new, |model| model.efforts.clone()),
                blocked,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::*;
    use crate::config::Config;

    fn native(id: &str, resolved: Option<&str>, name: &str) -> NativeModel {
        NativeModel {
            id: id.to_owned(),
            resolved: resolved.map(ToOwned::to_owned),
            name: Some(name.to_owned()),
            efforts: vec!["high".to_owned()],
        }
    }

    /// A name the machine file rewrites is described by the model that runs, not by what the CLI
    /// lists under that name, and a blocked model says what to use instead.
    #[gtest]
    fn a_listed_model_is_what_a_consultation_naming_it_would_run() -> Result<()> {
        let config: Config = toml::from_str(indoc::indoc! {r#"
            [models.claude]
            opus = "claude-opus-5"
            new = "claude-unlisted"

            [blocked.claude]
            haiku = "opus"
        "#})
        .or_fail()?;
        let models = listed(
            &[
                native("opus", Some("claude-opus-5-6"), "Opus 5.6"),
                native("fable", Some("claude-opus-5"), "Opus 5"),
                native("haiku", None, "Haiku"),
            ],
            config.model_rules(Vendor::Claude),
        );

        let shown = serde_json::to_value(&models).or_fail()?;
        assert_that!(
            shown,
            eq(&serde_json::json!([
                {"model": "new", "runs": "claude-unlisted"},
                {"model": "opus", "runs": "claude-opus-5", "name": "Opus 5", "efforts": ["high"]},
                {"model": "fable", "name": "Opus 5", "efforts": ["high"]},
                {"model": "haiku", "name": "Haiku", "efforts": ["high"],
                    "blocked": r#"use model "opus" instead"#},
            ]))
        );
        Ok(())
    }
}
