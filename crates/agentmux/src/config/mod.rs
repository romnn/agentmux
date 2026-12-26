//! What this machine offers a delegate: named accounts, and the environment launches run under.
//!
//! An agent asking for a second opinion knows it wants "the personal account"; it has no way to
//! know where that account's credentials live, and the answer differs on every machine.
//! This module is the indirection between the two, so a prompt that says `account: personal` works
//! unchanged on a laptop, a workstation and a CI box that each store it somewhere different.
//!
//! agentmux keeps no roster of account names, exactly as it keeps none of model ids.
//! Configuration is the only authority on which accounts exist, and one it does not define is an
//! error naming the ones it does.
//!
//! # Two files, two jobs
//!
//! A **machine** file defines accounts: paths, credentials, endpoints, environment.
//! It also holds the model rewrites — the machine's answer to "when something asks for *this*
//! model, run *that* one" — the reasoning effort to use for a model when a caller names none,
//! and the models it refuses to launch together with what to ask for instead, which are the
//! other things a caller cannot know from where it sits.
//! And it says how long a consultation is kept, because every consultation on the machine shares
//! one store.
//! Each vendor's permission defaults and limits live there too: what a delegate may do, and
//! whether it loads the user's own configuration, are the owner's to decide.
//! It is found only at fixed locations under the home directory, or at the one absolute path
//! `AGENTMUX_CONFIG` names.
//!
//! A **project** file is found by walking up from the delegate's working directory, so it can
//! arrive with a `git clone`.
//! It may *select* an account and nothing else.
//! Were it allowed to define one, a cloned repository could name an endpoint of its own and
//! forward the caller's real key to it on the first delegation.
//!
//! Both roles are read only from a file the current user owns and nobody else can write, because
//! either can change which identity a consultation runs as.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use strum::VariantArray as _;

use crate::delegate::{AccountAlias, AccountChoice, Effort, ModelId, Vendor, resolve_isolation};
use trust::refuse_if_untrusted;

mod model_rules;
mod opencode;
mod permissions;
mod programs;
cfg_select! {
    unix => {
        mod trust;
    }
    _ => {
        mod trust_shape;
        use trust_shape as trust;
    }
}

pub use model_rules::{BlockedModel, ModelRules, RefusedModel, ResolvedModel, RunningModel};
pub use opencode::{
    NamedProvider, OpencodeConfig, OpencodeDefaults, OpencodeLimits, OpencodeModel,
    OpencodeProvider,
};
pub use permissions::{
    AgyDefaults, AgyLaunch, AgyLimits, AgyPolicy, BUILT_IN_MAX_SANDBOX, ClaudeDefaults,
    ClaudeLimits, ClaudePolicy, CodexDefaults, CodexLimits, CodexPolicy, LimitSource,
    PERMISSION_PROFILE_MIN_CODEX, PermissionPolicy, PermissionRefusal, PiDefaults, PiLimits,
    PiPolicy,
};
pub use programs::Program;

/// Environment variable holding an explicit path to the configuration file.
pub const CONFIG_PATH_ENV: &str = "AGENTMUX_CONFIG";

/// The file name looked for, in both roles.
pub const FILE_NAME: &str = "agentmux.toml";

/// How long a consultation without `keep` survives after its delegate last wrote anything, when
/// the machine file sets no `retention`.
///
/// A week, because a review feeds work that runs for days, and a follow-up after the window
/// finds the consultation gone and has to pay for the review again.
pub const DEFAULT_RETENTION: Duration = Duration::from_hours(7 * 24);

/// Why a configuration file could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file exists but is not readable.
    #[error("cannot read the agentmux config at {path}: {source}")]
    Unreadable {
        /// The file that could not be read.
        path: PathBuf,
        /// The underlying I/O failure.
        source: std::io::Error,
    },
    /// The file exists but is not valid TOML, or does not match the expected shape.
    ///
    /// Carries the parser's message and position but not the parser's error, whose own rendering
    /// quotes the offending source line — and the offending line of this file is as likely as
    /// not to hold a key.
    /// Kept out of the error chain too, so no reporter can print it.
    #[error("the agentmux config at {path} is not valid{}: {message}", describe_offset(*offset))]
    Malformed {
        /// The file that could not be parsed.
        path: PathBuf,
        /// What the parser objected to.
        message: String,
        /// Where in the file, as a byte offset, when the parser knows.
        offset: Option<usize>,
    },
    /// An alias or environment name in the file is not one agentmux can use.
    #[error("the agentmux config at {path} names {what} {value:?}, which {reason}")]
    InvalidName {
        /// The file.
        path: PathBuf,
        /// What kind of name it was.
        what: &'static str,
        /// The name as written.
        value: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A project file tried to define an account, a launch environment, a model rewrite, a
    /// default effort, a blocked model, the retention window, a vendor's permission defaults or
    /// limits, or an opencode provider, rather than select an account.
    #[error(
        "{path} defines accounts, model rewrites, default efforts, blocked models, a retention, \
         [codex], [claude], [agy], [pi] or [opencode] permission defaults or limits, [opencode] \
         providers, [mcp_servers], [acp_agents], or a \
         [launch] environment, and a project agentmux.toml may only select an account with \
         [defaults.<vendor>]. Move the \
         definitions to your machine configuration: a file that travels with a repository must \
         not be able to name a credential, an endpoint, an environment variable, which model \
         answers your questions and how hard it thinks, which models you may ask for, what a \
         delegate may do, or when every consultation on this machine is deleted."
    )]
    ProjectFileOversteps {
        /// The offending file.
        path: PathBuf,
    },
    /// A permission default, or an account's `inherit_settings`, is one the same file's limits
    /// refuse, so every consultation relying on it would be refused.
    #[error(
        "the agentmux config at {path} sets {setting} that its own limits refuse, so every \
         consultation relying on it would be refused; change the default or the limit. A launch \
         would say: {refusal}"
    )]
    DefaultBeyondLimit {
        /// The file.
        path: PathBuf,
        /// Which setting the limits refuse.
        setting: String,
        /// The refusal a launch relying on it would meet.
        refusal: String,
    },
    /// A model rewrite names a model the same file rewrites again.
    #[error(
        "the agentmux config at {path} rewrites the {vendor} model \"{from}\" to \"{to}\", which it \
         rewrites again. A rewrite is one substitution, never a chain, so this rule does not do \
         what it reads as: name the identifier you want run on both lines."
    )]
    ChainedRewrite {
        /// The file.
        path: PathBuf,
        /// Whose model it is.
        vendor: Vendor,
        /// The identifier a caller would ask for.
        from: ModelId,
        /// What it is rewritten to, which is itself rewritten.
        to: ModelId,
    },
    /// A default effort is keyed by a model the same file rewrites to another.
    #[error(
        "the agentmux config at {path} sets a default effort for the {vendor} model \"{model}\", \
         but rewrites that model to \"{to}\", and a default effort is looked up by the model that \
         runs. This rule would never apply: key it by \"{to}\"."
    )]
    EffortForRewrittenModel {
        /// The file.
        path: PathBuf,
        /// Whose model it is.
        vendor: Vendor,
        /// The model the effort is keyed by.
        model: ModelId,
        /// What the same file rewrites it to.
        to: ModelId,
    },
    /// A model rewrite launches a model the same file blocks.
    #[error(
        "the agentmux config at {path} rewrites the {vendor} model \"{from}\" to \"{to}\", which it \
         blocks, so every request for \"{from}\" would be refused. Rewrite it to a model you allow, \
         or remove the block."
    )]
    RewriteToBlockedModel {
        /// The file.
        path: PathBuf,
        /// Whose model it is.
        vendor: Vendor,
        /// The identifier a caller would ask for.
        from: ModelId,
        /// What it is rewritten to, which is blocked.
        to: ModelId,
    },
    /// A blocked model is keyed by an identifier the same file rewrites to another.
    #[error(
        "the agentmux config at {path} blocks the {vendor} model \"{model}\" and also rewrites it \
         to \"{to}\", and a block is checked against the model that runs, so this block would \
         never apply. Remove the rewrite to refuse \"{model}\", or remove the block to keep sending \
         it to \"{to}\"."
    )]
    BlockForRewrittenModel {
        /// The file.
        path: PathBuf,
        /// Whose model it is.
        vendor: Vendor,
        /// The model the block is keyed by.
        model: ModelId,
        /// What the same file rewrites it to.
        to: ModelId,
    },
    /// A blocked model recommends one the same file blocks too.
    #[error(
        "the agentmux config at {path} blocks the {vendor} model \"{model}\" and recommends \
         \"{recommended}\", which it blocks as well, so the refusal would send a caller to another \
         refusal. Recommend a model this file does not block."
    )]
    BlockedRecommendation {
        /// The file.
        path: PathBuf,
        /// Whose model it is.
        vendor: Vendor,
        /// The blocked model.
        model: ModelId,
        /// What its entry recommends instead, which is blocked too.
        recommended: ModelId,
    },
    /// A configuration file another user could have written was found.
    #[error(
        "{path} {problem}, and it can name commands, endpoints and credentials. Make it owned by \
         you and writable only by you (`chmod go-w {path}`) before agentmux will read it."
    )]
    Untrusted {
        /// The offending file.
        path: PathBuf,
        /// What is wrong with it.
        problem: &'static str,
    },
    /// [`CONFIG_PATH_ENV`] named a file that does not exist.
    ///
    /// Only an explicit path is an error when missing.
    /// The searched locations are optional by design: a machine using one account per vendor needs
    /// no configuration at all.
    #[error("{CONFIG_PATH_ENV} points at {path}, which does not exist")]
    MissingExplicit {
        /// The path that was named.
        path: PathBuf,
    },
    /// [`CONFIG_PATH_ENV`] named a relative path.
    ///
    /// A relative path would resolve against whatever directory agentmux happens to run in, which
    /// under an MCP host is the project — and a project must not be able to supply the machine
    /// file.
    #[error("{CONFIG_PATH_ENV} must be an absolute path, not {path}")]
    RelativeExplicit {
        /// The path that was named.
        path: PathBuf,
    },
}

/// Report every key of `written` that `understood` does not hold, depth first.
///
/// A key whose value is an empty table or array is passed over: serialising drops an empty `env`
/// or `request_env`, so a file that spells one out would otherwise be told its own key is unknown.
/// Nothing is lost by the exception, because an empty value is what an absent key already means.
fn collect_unknown_keys(
    written: &toml::Table,
    understood: &toml::Table,
    prefix: &str,
    found: &mut Vec<String>,
) {
    for (key, value) in written {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match understood.get(key) {
            Some(toml::Value::Table(understood)) => {
                if let toml::Value::Table(written) = value {
                    collect_unknown_keys(written, understood, &path, found);
                }
            }
            Some(_) => {}
            None if is_empty_value(value) => {}
            None => found.push(path),
        }
    }
}

/// Whether a value says nothing that an absent key would not say.
fn is_empty_value(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(table) => table.is_empty(),
        toml::Value::Array(array) => array.is_empty(),
        _ => false,
    }
}

/// A parser message with every quoted value blanked.
///
/// A message about the wrong kind of value repeats the value — `invalid type: string "…"` — and
/// in this file a value is as likely as not to be a key.
fn without_quoted_values(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut quoted = false;
    for character in message.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                out.push('"');
                if quoted {
                    out.push('…');
                }
            }
            _ if quoted => {}
            _ => out.push(character),
        }
    }
    out
}

/// The byte offset of a parse failure, when the parser knows it.
fn describe_offset(offset: Option<usize>) -> String {
    offset.map_or_else(String::new, |offset| {
        format!(" (at byte {offset} of the file)")
    })
}

/// A credential value held in the configuration file.
///
/// Serialises as a placeholder rather than as itself.
/// [`Config`] is `Serialize` so it can be shown to a caller asking what this machine offers, and
/// that answer must never carry the key with it.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wrap a value that must not be shown again.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for handing to the delegate's environment and nowhere else.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("<redacted>")
    }
}

/// Environment a launch runs under, layered from three places.
///
/// The child environment is otherwise an allowlist built from empty, which is deliberate but
/// cannot anticipate every setup: a Bedrock or Vertex delegate needs variables agentmux has never
/// heard of, and a user may want to switch off their own hooks for delegate runs.
/// These fields are the extension point, so agentmux never has to learn what Bedrock is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchEnv {
    /// Variables set to a literal value.
    ///
    /// Held as secrets because the module docs recommend this very table for a Bedrock key, and
    /// `agentmux accounts` prints the configuration back.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Secret>,
    /// Host variables to forward, by name.
    ///
    /// Named rather than valued so a rotated credential is picked up without editing the file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_passthrough: Vec<String>,
    /// Names a single request may set through its own `env`.
    ///
    /// Nothing by default.
    /// A request comes from a delegating agent acting on text it was given, and there is no
    /// list of names dangerous enough to refuse that stays complete: `PATH` runs a program of the
    /// caller's choosing, `NODE_OPTIONS` runs code inside the CLI before it reads a setting, and
    /// the next runtime will read one more.
    /// So the operator names what may be set, here, in a file no request can reach.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_env: Vec<String>,
}

impl LaunchEnv {
    /// Whether this layer contributes nothing.
    ///
    /// Compared against the empty layer rather than field by field, so a field added later is
    /// counted by construction.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn canonicalise_env_names(&mut self) {
        self.env = std::mem::take(&mut self.env)
            .into_iter()
            .map(|(name, value)| (canonical_env_name(&name), value))
            .collect();
        for name in self
            .env_passthrough
            .iter_mut()
            .chain(self.request_env.iter_mut())
        {
            *name = canonical_env_name(name);
        }
    }

    /// Refuse a name that no environment could carry.
    fn validate(&self, path: &Path) -> Result<(), ConfigError> {
        let names = self
            .env
            .keys()
            .chain(&self.env_passthrough)
            .chain(&self.request_env);
        for name in names {
            check_env_name(name).map_err(|reason| ConfigError::InvalidName {
                path: path.to_path_buf(),
                what: "the environment variable",
                value: name.clone(),
                reason,
            })?;
        }
        Ok(())
    }

    /// Apply this layer over `target`.
    ///
    /// Passthrough is resolved first so an explicit `env` value in the same layer wins over a
    /// forwarded one of the same name.
    pub fn apply(
        &self,
        target: &mut BTreeMap<String, String>,
        host_env: &BTreeMap<String, String>,
    ) {
        for name in &self.env_passthrough {
            if let Some(value) = host_env.get(name) {
                target.insert(name.clone(), value.clone());
            }
        }
        for (name, value) in &self.env {
            target.insert(name.clone(), value.expose().to_owned());
        }
    }
}

/// Whether a string can name an environment variable.
///
/// The rule is the operating system's, not agentmux's: a name with `=` in it would be read by
/// the child as a different, shorter name, and a NUL byte cannot be carried at all.
///
/// # Errors
///
/// Returns the reason, phrased to follow the name in a message.
pub(crate) fn check_env_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("is empty");
    }
    if name.contains('=') {
        return Err("contains `=`, which would end the name early");
    }
    if name.chars().any(char::is_control) {
        return Err("contains a control character");
    }
    Ok(())
}

/// The spelling of an environment name the platform will read it under.
///
/// Windows reads names without regard to case; every other platform reads them exactly.
/// Every name agentmux handles — from the host environment, a configuration file or a request —
/// passes through here on the way in, so one comparison rule serves every map.
#[must_use]
pub fn canonical_env_name(name: &str) -> String {
    if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    }
}

/// One account: where its credentials live, or what they are.
///
/// Every field is optional and at least one must be set.
/// A `config_dir` account authenticates as a logged-in CLI profile; a `base_url` account points the
/// CLI at some other endpoint, which is how a locally served model is reached.
/// Any account that names a key, a token or an endpoint must also set `billing = "api"`, or no
/// delegate is launched from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The CLI's configuration directory: `CLAUDE_CONFIG_DIR`, or `CODEX_HOME` for Codex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<PathBuf>,
    /// The API key, written into the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<Secret>,
    /// Name of a host environment variable to read the API key from instead.
    ///
    /// Preferred over [`Self::api_key`]: it keeps the secret out of a file that tends to be synced
    /// between machines and committed by accident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// The OAuth token, for Claude only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<Secret>,
    /// Name of a host environment variable to read the OAuth token from instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token_env: Option<String>,
    /// An alternative API endpoint, such as a local server or a gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Which pricing a delegate on this account may run on; `subscription` when absent.
    ///
    /// `api` is the one way onto per-token pricing, and it is honoured only from a machine file
    /// and only when no checkout's file selected the account.
    /// Under `subscription` every key and endpoint variable is removed from the delegate's
    /// environment and the fields above that name one are refused; see
    /// [`crate::delegate::Billing`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<crate::delegate::Billing>,
    /// Run delegates on this account with its own settings, hooks and MCP servers.
    ///
    /// Off unless set.
    /// Turning it on gives up the three guarantees isolation buys — see
    /// [`crate::delegate::Isolation`] — and is worth it when the point of the consultation is to
    /// exercise the tooling that configuration sets up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_settings: Option<bool>,
    /// Free text shown by `agentmux accounts`, so a caller can choose without guessing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Environment applied when this account is used.
    #[serde(flatten)]
    pub launch: LaunchEnv,
}

impl Account {
    /// Whether this account says nothing at all.
    ///
    /// An empty table is rejected rather than treated as the default account: it is always a
    /// mistake, and silently running as the default identity is the wrong way to resolve it.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The first field that names a key, a token or an endpoint, which only an account on API
    /// pricing may use.
    #[must_use]
    pub fn api_only_field(&self) -> Option<&'static str> {
        [
            ("api_key", self.api_key.is_some()),
            ("api_key_env", self.api_key_env.is_some()),
            ("auth_token", self.auth_token.is_some()),
            ("auth_token_env", self.auth_token_env.is_some()),
            ("base_url", self.base_url.is_some()),
        ]
        .into_iter()
        .find_map(|(field, set)| set.then_some(field))
    }
}

/// What a file asks for when the caller asks for nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    /// The account alias to use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountAlias>,
}

/// Tables keyed by vendor, which load whatever vendors they name.
///
/// A vendor this build does not know is passed over rather than refused, because one file is
/// synced across machines that will not all be running the same agentmux.
/// Passed over, it does not serialise back, so [`Config::unknown_keys`] reports it like any other
/// key this build does not read.
mod by_vendor {
    use std::collections::BTreeMap;
    use std::marker::PhantomData;

    use serde::de::{self, IgnoredAny, IntoDeserializer as _, MapAccess};
    use serde::{Deserialize, Deserializer};

    use crate::delegate::Vendor;

    pub(super) fn deserialize<'de, D, T>(deserializer: D) -> Result<BTreeMap<Vendor, T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        struct Visitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Visitor<T> {
            type Value = BTreeMap<Vendor, T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a table keyed by vendor")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut tables = BTreeMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    // Named the way `Vendor` deserialises, so the spelling has one source.
                    let vendor: Result<Vendor, de::value::Error> =
                        Vendor::deserialize(name.as_str().into_deserializer());
                    match vendor {
                        Ok(vendor) => {
                            tables.insert(vendor, map.next_value()?);
                        }
                        Err(_) => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(tables)
            }
        }

        deserializer.deserialize_map(Visitor(PhantomData))
    }
}

/// The `retention` duration, in the units `humantime` reads: `7d`, `1w`, `36h`, `2w 3d`,
/// `1 week`.
///
/// A duration of zero is refused: it would delete every finished consultation at the next sweep,
/// which is what `agentmux prune <run_id>` is for.
mod retention_window {
    use std::time::Duration;

    use serde::{Deserialize as _, Deserializer, Serializer, de};

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Duration>, D::Error> {
        let text = String::deserialize(deserializer)?;
        let window = humantime::parse_duration(&text).map_err(|err| {
            de::Error::custom(format_args!(
                "`retention` is a duration such as `7d`, `1w` or `36h` ({err})"
            ))
        })?;
        if window.is_zero() {
            return Err(de::Error::custom(
                "a retention of zero would delete every finished consultation; give a positive \
                 duration such as `7d`",
            ));
        }
        Ok(Some(window))
    }

    #[expect(
        clippy::ref_option,
        reason = "serde's `with` hands the field to its serializer by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        window: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match window {
            Some(window) => serializer.collect_str(&humantime::format_duration(*window)),
            None => serializer.serialize_none(),
        }
    }
}

/// The machine's agentmux configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Accounts by vendor, then by alias.
    ///
    /// A vendor this build has never heard of is reported rather than refused; see `by_vendor`.
    #[serde(default, deserialize_with = "by_vendor::deserialize")]
    pub accounts: BTreeMap<Vendor, BTreeMap<AccountAlias, Account>>,
    /// Which account to use per vendor when the caller names none.
    #[serde(default, deserialize_with = "by_vendor::deserialize")]
    pub defaults: BTreeMap<Vendor, Defaults>,
    /// Model identifiers to substitute, by vendor, then by the identifier a caller asks for.
    ///
    /// Read through [`Config::model_rules`].
    #[serde(
        rename = "models",
        default,
        deserialize_with = "by_vendor::deserialize"
    )]
    pub model_rewrites: BTreeMap<Vendor, BTreeMap<ModelId, ModelId>>,
    /// Reasoning efforts to use when a caller names none, by vendor, then by the model that runs.
    ///
    /// Read through [`Config::model_rules`].
    /// Keyed by the identifier of the model that runs, after any rewrite in
    /// [`Self::model_rewrites`]: it is the one identifier every consultation of that model shares,
    /// whatever name it asked by.
    /// Both sides are opaque identifiers, as the rewrites are, so a vendor's new effort
    /// vocabulary is a line in this file and never an agentmux release.
    #[serde(
        rename = "efforts",
        default,
        deserialize_with = "by_vendor::deserialize"
    )]
    pub effort_defaults: BTreeMap<Vendor, BTreeMap<ModelId, Effort>>,
    /// Models a new consultation may not launch, by vendor, then by the model that would run.
    ///
    /// Read through [`Config::model_rules`].
    /// Keyed by the identifier of the model that would run, after any rewrite in
    /// [`Self::model_rewrites`], so an old spelling the file rewrites to an allowed model still
    /// works.
    /// A block refuses and names its recommendation; it never launches the recommendation in the
    /// caller's place, because which model answers is the caller's choice to make knowingly.
    #[serde(default, deserialize_with = "by_vendor::deserialize")]
    pub blocked: BTreeMap<Vendor, BTreeMap<ModelId, BlockedModel>>,
    /// Environment applied to every delegate launch.
    #[serde(default)]
    pub launch: LaunchEnv,
    /// What a Codex delegate gets by default and may ask for: `[codex.defaults]` and
    /// `[codex.limits]`.
    ///
    /// Only a machine file may set either: what a delegate may do is the owner's decision.
    #[serde(default)]
    pub codex: CodexPolicy,
    /// What a Claude delegate gets by default and may ask for: `[claude.defaults]` and
    /// `[claude.limits]`.
    #[serde(default)]
    pub claude: ClaudePolicy,
    /// Whether an agy delegate loads the user's configuration by default, and may:
    /// `[agy.defaults]` and `[agy.limits]`.
    #[serde(default)]
    pub agy: AgyPolicy,
    /// Whether a pi delegate loads pi's extensions by default, and may: `[pi.defaults]` and
    /// `[pi.limits]`.
    #[serde(default)]
    pub pi: PiPolicy,
    /// The endpoints an opencode consultation may reach: `[opencode.providers.<id>]`.
    ///
    /// Only a machine file may set it: an endpoint decides where the conversation goes and which
    /// key pays.
    #[serde(default)]
    pub opencode: OpencodeConfig,
    /// The MCP servers a consultation may be given: `[mcp_servers.<name>]`.
    ///
    /// Only a machine file may set it: each is a program that runs as the user, and defining one
    /// lets every caller hand it to a delegate.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_servers: BTreeMap<String, Program>,
    /// The agents an `acp` delegate's model may name: `[acp_agents.<name>]`, each a command that
    /// speaks the Agent Client Protocol over stdio.
    ///
    /// Only a machine file may set it, for the reason only one may set [`Self::mcp_servers`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acp_agents: BTreeMap<String, Program>,
    /// How long a consultation without `keep` survives after its delegate last wrote anything,
    /// written as a duration such as `"7d"`, `"1w"`, `"36h"` or `"2w 3d"`.
    ///
    /// Read through [`Config::sweep_after`], which falls back to [`DEFAULT_RETENTION`].
    /// Only a machine file may set it: the sweep removes every expired consultation in the store,
    /// whichever project started it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "retention_window"
    )]
    pub retention: Option<Duration>,
    /// Which machine file the accounts came from, or `None` when none was found.
    ///
    /// Skipped on the wire: it records where the file was, not what it said, and round-tripping it
    /// would let a copied file claim an origin it does not have.
    #[serde(skip)]
    pub source: Option<PathBuf>,
    /// Which project file selected a default, when one did.
    #[serde(skip)]
    pub project_source: Option<PathBuf>,
    /// Keys the files set that this build does not read, in the order they were found.
    ///
    /// Empty unless something is wrong: either the file was written for a newer agentmux, or a
    /// key is misspelled and doing nothing.
    /// Skipped on the wire for the same reason as [`Self::source`]: it records what a file said,
    /// not what agentmux understood of it.
    #[serde(skip)]
    pub unknown: Vec<UnknownKey>,
    /// The vendors whose default the project file changed.
    ///
    /// Read only through [`Config::default_account`], which is where the answer is typed.
    /// Public so a caller can build a `Config` in full; nothing outside this module should read
    /// it.
    #[serde(skip)]
    pub project_defaults: BTreeSet<Vendor>,
}

/// A key a configuration file set that this build does not read.
///
/// Reported rather than refused, so that a file written for a newer agentmux still loads on an
/// older one: a long-running MCP server started before the key existed keeps working, and only
/// what the key was for is missing.
/// The cost is that a misspelling is no longer fatal either — `configdir` for `config_dir` leaves
/// an account authenticating as the CLI's own login — which is why every reader of a
/// configuration says these out loud.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnknownKey {
    /// The file that set it.
    pub file: PathBuf,
    /// The dotted path to the key, as `accounts.claude.work.configdir`.
    pub key: String,
}

impl std::fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} sets {}", self.file.display(), self.key)
    }
}

/// Which file chose a default account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChosenBy<'a> {
    /// The machine file, or a configuration built without one.
    Machine(Option<&'a Path>),
    /// A project file, which arrived with the checkout.
    Project(&'a Path),
}

impl<'a> ChosenBy<'a> {
    /// The file that made the choice, when there was one.
    #[must_use]
    pub fn path(self) -> Option<&'a Path> {
        match self {
            Self::Machine(path) => path,
            Self::Project(path) => Some(path),
        }
    }
}

/// The account one vendor falls back to when the caller names none, and who said so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultAccount<'a> {
    /// The alias the file names.
    pub alias: &'a AccountAlias,
    /// Which file chose it, because a checkout's choice may switch on less than the machine's.
    pub chosen_by: ChosenBy<'a>,
}

impl Config {
    /// Machine-level locations, in the order they are tried.
    ///
    /// These are the only files allowed to *define* an account, because defining one means naming
    /// a credential, an endpoint or an environment variable.
    /// None is reachable by walking up from a working directory, so a checkout can never become
    /// one.
    ///
    /// `~/.config/agentmux/` comes before anything platform-specific on every OS, macOS included:
    /// it is the path someone syncing dotfiles between machines can symlink, and
    /// `~/Library/Application Support/` is not.
    ///
    /// Every path is derived from `host_env` rather than from the process environment, so a caller
    /// that captured the environment resolves against the same snapshot the delegate will run
    /// under — and so a test cannot accidentally read the developer's own configuration.
    ///
    /// A base directory named by the environment counts only when it lies under the home
    /// directory.
    /// One that is relative would resolve against whatever directory agentmux runs in — under an
    /// MCP host, the project — and one pointed elsewhere, as a container image may point
    /// `XDG_CONFIG_HOME` at a workspace, would let a checkout supply the machine file.
    /// [`CONFIG_PATH_ENV`] is the deliberate way to keep the file anywhere else.
    #[must_use]
    pub fn machine_paths(host_env: &BTreeMap<String, String>) -> Vec<PathBuf> {
        let home = home_dir(host_env).filter(|home| home.is_absolute());
        // A prefix test alone would accept `$HOME/../../workspace`, which is under home only
        // component by component, so a path that climbs is not under anything.
        let under_home = |name: &str| {
            host_env
                .get(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .filter(|path| {
                    !path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                })
                .filter(|path| home.as_deref().is_some_and(|home| path.starts_with(home)))
        };
        let mut paths = Vec::new();
        if let Some(xdg) = under_home("XDG_CONFIG_HOME") {
            paths.push(xdg.join("agentmux").join(FILE_NAME));
        }
        if let Some(home) = &home {
            let xdg_default = home.join(".config").join("agentmux").join(FILE_NAME);
            if !paths.contains(&xdg_default) {
                paths.push(xdg_default);
            }
            paths.push(home.join(FILE_NAME));
        }
        // Windows keeps per-user application data here rather than under a dot directory.
        if let Some(appdata) = under_home("APPDATA") {
            paths.push(appdata.join("agentmux").join(FILE_NAME));
        }
        paths
    }

    /// Project-level locations: every directory from `start` up to the root of the repository it
    /// is in, or up to but excluding the home directory when it is in none.
    ///
    /// The repository root — the nearest ancestor holding `.git` — is the boundary a checked-out
    /// file means: it is where a clone puts it, and stopping there keeps a checkout on a shared
    /// mount from inheriting whatever the directory above it happens to hold.
    /// A directory in no repository is walked only inside home, where every ancestor is the
    /// user's own; outside home there is no such assurance and nothing is read.
    /// The home directory itself is never a project location, so the file there keeps its
    /// machine-level meaning.
    ///
    /// Both paths are canonicalised first.
    /// Without that a `start` containing `..` satisfies a component-wise `starts_with` while its
    /// ancestors climb straight out of home — `/home/u/../../tmp/x` would examine `/tmp` and `/`
    /// ahead of the user's own file, and `/tmp` is world-writable.
    #[must_use]
    pub fn project_paths(start: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
        let Some(start) = start else {
            return Vec::new();
        };
        // A path that cannot be resolved is not walked at all.
        // Failing closed costs a project file in an exotic setup; failing open costs the guarantee
        // this function exists for.
        let Ok(start) = start.canonicalize() else {
            return Vec::new();
        };
        let home = home.and_then(|home| home.canonicalize().ok());

        let mut paths = Vec::new();
        for dir in start.ancestors() {
            if home.as_deref() == Some(dir) {
                break;
            }
            paths.push(dir.join(FILE_NAME));
            if dir.join(".git").exists() {
                return paths;
            }
        }
        // No repository root: only a walk that stayed inside home is trusted.
        match home {
            Some(home) if start.starts_with(&home) => paths,
            _ => Vec::new(),
        }
    }

    /// Load what the machine offers, plus any project file's choice of which account to use.
    ///
    /// `host_env` is read rather than the process environment so a caller that has already
    /// captured the environment resolves against the same snapshot the delegate will run under.
    ///
    /// Within each role the first file found is used whole; files are not merged, because a
    /// half-overridden account map is harder to reason about than one that is either in effect or
    /// not.
    /// The two roles hold disjoint keys, so using both is not a merge.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::MissingExplicit`] when [`CONFIG_PATH_ENV`] names a file that is not
    /// there and [`ConfigError::RelativeExplicit`] when it names one relatively;
    /// [`ConfigError::Unreadable`], [`ConfigError::Malformed`], [`ConfigError::Untrusted`] or
    /// [`ConfigError::InvalidName`] for a file that is there; and
    /// [`ConfigError::ProjectFileOversteps`] for a project file that describes an account, a
    /// model rewrite, a default effort, a blocked model, a retention or a vendor's permission
    /// defaults or limits rather than naming an account, [`ConfigError::ChainedRewrite`] for a rewrite whose result is itself rewritten,
    /// [`ConfigError::EffortForRewrittenModel`] for a default effort keyed by a model the same
    /// file rewrites away, and [`ConfigError::RewriteToBlockedModel`],
    /// [`ConfigError::BlockForRewrittenModel`] or [`ConfigError::BlockedRecommendation`] for a
    /// block the same file's rewrites contradict, and [`ConfigError::DefaultBeyondLimit`] for a
    /// permission default the same file's limits refuse.
    pub fn load(host_env: &BTreeMap<String, String>, start: &Path) -> Result<Self, ConfigError> {
        Self::load_machine(host_env)?.with_project(host_env, start)
    }

    /// Load the machine file alone, for a reader that needs nothing a project file could say.
    ///
    /// The retention sweep is one: it acts on the store every project shares, so a broken project
    /// file in whichever directory it runs from must not stop it.
    /// Whatever describes the machine as a whole, such as its model rules, is another.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Config::load`] documents for the machine file.
    pub fn load_machine(host_env: &BTreeMap<String, String>) -> Result<Self, ConfigError> {
        let config = Self::read_machine(host_env)?;
        warn_unknown(&config.unknown);
        Ok(config)
    }

    /// Add the choice of the project file found by walking up from `start`, when there is one, to
    /// this machine configuration.
    ///
    /// [`Config::load`] is this over [`Config::load_machine`]; a reader that keeps the machine
    /// configuration for when the project file is broken calls the two apart.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Config::load`] documents for a project file.
    pub fn with_project(
        mut self,
        host_env: &BTreeMap<String, String>,
        start: &Path,
    ) -> Result<Self, ConfigError> {
        let home = home_dir(host_env);
        // The machine file keeps its role even when the walk passes over it, which happens when
        // an explicit path points inside the checkout.
        let machine_file = self
            .source
            .as_deref()
            .and_then(|path| path.canonicalize().ok());
        for path in Self::project_paths(Some(start), home.as_deref()) {
            if !path.is_file() || path.canonicalize().ok() == machine_file {
                continue;
            }
            let project = Self::read(&path)?;
            // Compared with the only shape a project file may have, rather than table by table,
            // so a table added later is the machine file's alone until something says otherwise.
            let selects_only = Self {
                defaults: project.defaults.clone(),
                source: project.source.clone(),
                unknown: project.unknown.clone(),
                ..Self::default()
            };
            if project != selects_only {
                return Err(ConfigError::ProjectFileOversteps { path });
            }
            warn_unknown(&project.unknown);
            // Extended, not replaced: a repository pinning its Codex account must not silently
            // drop a machine-wide Claude default, which would spend a different subscription.
            // A project entry that merely restates the machine's own default changes nothing,
            // and is not counted as the project's choice.
            for (vendor, chosen) in project.defaults {
                if self.defaults.get(&vendor) != Some(&chosen) {
                    self.project_defaults.insert(vendor);
                }
                self.defaults.insert(vendor, chosen);
            }
            self.project_source = Some(path);
            self.unknown.extend(project.unknown);
            break;
        }
        Ok(self)
    }

    /// The machine file [`CONFIG_PATH_ENV`] names, which is the only one read when it is set.
    ///
    /// An exported-but-empty variable means unset, as it does for the state directory: a shell
    /// that exports it unconditionally would otherwise make every command fail on a path of "".
    fn explicit_machine_file(host_env: &BTreeMap<String, String>) -> Option<PathBuf> {
        host_env
            .get(CONFIG_PATH_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    /// Every path a machine file is read from: the one [`CONFIG_PATH_ENV`] names, or else each of
    /// [`Self::machine_paths`], since a file created at any of them would be read.
    #[must_use]
    pub(crate) fn machine_file_locations(host_env: &BTreeMap<String, String>) -> Vec<PathBuf> {
        Self::explicit_machine_file(host_env)
            .map_or_else(|| Self::machine_paths(host_env), |path| vec![path])
    }

    /// Read the machine file: the explicit one, or the first found at [`Self::machine_paths`].
    fn read_machine(host_env: &BTreeMap<String, String>) -> Result<Self, ConfigError> {
        if let Some(path) = Self::explicit_machine_file(host_env) {
            if !path.is_absolute() {
                return Err(ConfigError::RelativeExplicit { path });
            }
            if !path.exists() {
                return Err(ConfigError::MissingExplicit { path });
            }
            return Self::read_as_machine(&path);
        }
        for path in Self::machine_paths(host_env) {
            if path.is_file() {
                return Self::read_as_machine(&path);
            }
        }
        Ok(Self::default())
    }

    /// Read one file as the machine file, refusing permission defaults its own limits refuse.
    ///
    /// Only here: a project file may set neither, and is refused for setting them at all.
    fn read_as_machine(path: &Path) -> Result<Self, ConfigError> {
        let config = Self::read(path)?;
        for &vendor in Vendor::VARIANTS {
            permissions::validate(path, vendor, &config)?;
        }
        Ok(config)
    }

    /// Read and parse one file.
    ///
    /// The file is opened once and inspected through that handle, so what is checked is what is
    /// read: a link swapped between the check and the read would otherwise pass one file's
    /// permissions off as another's.
    fn read(path: &Path) -> Result<Self, ConfigError> {
        let unreadable = |source| ConfigError::Unreadable {
            path: path.to_path_buf(),
            source,
        };
        let mut file = std::fs::File::open(path).map_err(unreadable)?;
        refuse_if_untrusted(path, &file)?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(unreadable)?;
        let mut config: Self = toml::from_str(&text).map_err(|source| ConfigError::Malformed {
            path: path.to_path_buf(),
            message: without_quoted_values(source.message()),
            offset: source.span().map(|span| span.start),
        })?;
        // Before the names are canonicalised: on Windows that rewrites the keys of `env`, and a
        // comparison against rewritten keys would report the file's own spelling as unknown.
        config.unknown = config.unknown_keys(&text, path);
        config.validate(path)?;
        config.canonicalise_env_names();
        config.source = Some(path.to_path_buf());
        Ok(config)
    }

    /// Which of a file's keys this build does not read.
    ///
    /// Answered by asking what the parsed configuration serialises back to and comparing that with
    /// the file, so the answer cannot drift from the types: a field added to a struct is known
    /// here the moment it exists, and one removed stops being known, with no second list to keep
    /// in step.
    ///
    /// Re-parsing cannot fail — the same text has just parsed as a `Config` — and neither can
    /// serialising a `Config`; either way round, a build that cannot say what it does not know
    /// says nothing rather than refusing a file it has already read.
    fn unknown_keys(&self, text: &str, path: &Path) -> Vec<UnknownKey> {
        let (Ok(written), Ok(toml::Value::Table(understood))) =
            (text.parse::<toml::Table>(), toml::Value::try_from(self))
        else {
            return Vec::new();
        };
        let mut found = Vec::new();
        collect_unknown_keys(&written, &understood, "", &mut found);
        found
            .into_iter()
            .map(|key| UnknownKey {
                file: path.to_path_buf(),
                key,
            })
            .collect()
    }

    /// Spell every environment name the way the platform will read it.
    ///
    /// Windows reads names without regard to case, so `path` and `PATH` are one variable there
    /// and every table in the file is spelled in upper case once it is read; everywhere else a
    /// name is what it is.
    /// Done once here, so every later comparison — withholding a credential, matching a request
    /// against `request_env` — is a plain one.
    fn canonicalise_env_names(&mut self) {
        self.launch.canonicalise_env_names();
        self.opencode.canonicalise_env_names();
        for accounts in self.accounts.values_mut() {
            for account in accounts.values_mut() {
                account.launch.canonicalise_env_names();
                if let Some(name) = account.api_key_env.as_mut() {
                    *name = canonical_env_name(name);
                }
                if let Some(name) = account.auth_token_env.as_mut() {
                    *name = canonical_env_name(name);
                }
            }
        }
    }

    /// Refuse what the file says that could never be used.
    ///
    /// Aliases, models and efforts were parsed as they were read, so one the argument parser
    /// would refuse never got this far; an environment name the operating system would misread
    /// must not reach a child, and rules that could not do what they read as are refused.
    fn validate(&self, path: &Path) -> Result<(), ConfigError> {
        for (vendor, accounts) in &self.accounts {
            for (alias, account) in accounts {
                if account.is_empty() {
                    return Err(ConfigError::InvalidName {
                        path: path.to_path_buf(),
                        what: "the account",
                        value: format!("{vendor}.{alias}"),
                        reason: "is empty; give it a `config_dir`, an `api_key`, an \
                                 `api_key_env` or a `base_url`",
                    });
                }
                account.launch.validate(path)?;
                for name in [&account.api_key_env, &account.auth_token_env]
                    .into_iter()
                    .flatten()
                {
                    check_env_name(name).map_err(|reason| ConfigError::InvalidName {
                        path: path.to_path_buf(),
                        what: "the environment variable",
                        value: name.clone(),
                        reason,
                    })?;
                }
            }
        }
        self.validate_agy_accounts(path)?;
        // An ACP agent logs in by itself, and agentmux has no account to give it.
        if let Some(alias) = self.accounts(Vendor::Acp).keys().next() {
            return Err(ConfigError::InvalidName {
                path: path.to_path_buf(),
                what: "the account",
                value: format!("{}.{alias}", Vendor::Acp),
                reason: "is for a delegate that has no accounts: an ACP agent uses its own login",
            });
        }
        // An account of these vendors only selects a profile directory.
        let directory_account_vendors = [Vendor::Agy, Vendor::Pi, Vendor::Opencode];
        for vendor in directory_account_vendors {
            for (alias, account) in self.accounts(vendor) {
                let directory_only = Account {
                    config_dir: account.config_dir.clone(),
                    description: account.description.clone(),
                    inherit_settings: account.inherit_settings,
                    ..Account::default()
                };
                let reason = if *account != directory_only {
                    "sets more than a `config_dir`, a `description` and `inherit_settings`"
                } else if vendor == Vendor::Pi && account.config_dir.is_none() {
                    "needs a `config_dir` for the pi profile"
                } else if account
                    .config_dir
                    .as_deref()
                    .is_some_and(|dir| !(dir.is_absolute() || dir.starts_with("~")))
                {
                    "has a relative `config_dir`, which a checkout could supply"
                } else {
                    continue;
                };
                return Err(ConfigError::InvalidName {
                    path: path.to_path_buf(),
                    what: "the account",
                    value: format!("{vendor}.{alias}"),
                    reason,
                });
            }
        }
        for &vendor in Vendor::VARIANTS {
            self.model_rules(vendor).validate(path)?;
        }
        self.opencode.validate(path)?;
        self.validate_programs(path)?;
        self.launch.validate(path)
    }

    /// Validate agy's one account for the machine's login.
    ///
    /// An account with a home directory can be selected explicitly.
    /// An account that only labels the login must be the default.
    fn validate_agy_accounts(&self, path: &Path) -> Result<(), ConfigError> {
        let accounts = self.accounts(Vendor::Agy);
        let default = self
            .defaults
            .get(&Vendor::Agy)
            .and_then(|defaults| defaults.account.as_ref());
        for (index, (alias, account)) in accounts.iter().enumerate() {
            let reason = if index > 0 {
                "is a second agy account, but agy has one login per machine, which only one \
                 account may label"
            } else if account.config_dir.is_none() && default != Some(alias) {
                "is not the `[defaults.agy]` account, but agy has one login, which a \
                 consultation naming no account runs as too, so the account labelling it must be \
                 the default"
            } else {
                continue;
            };
            return Err(ConfigError::InvalidName {
                path: path.to_path_buf(),
                what: "the account",
                value: format!("{}.{alias}", Vendor::Agy),
                reason,
            });
        }
        Ok(())
    }

    /// The vendors a consultation can name on this machine: every one but `acp` while the file
    /// defines no agent for it.
    #[must_use]
    pub fn vendors(&self) -> Vec<Vendor> {
        let offered = |vendor: &Vendor| *vendor != Vendor::Acp || !self.acp_agents.is_empty();
        Vendor::VARIANTS.iter().copied().filter(offered).collect()
    }

    /// The accounts defined for one vendor, which may be none.
    #[must_use]
    pub fn accounts(&self, vendor: Vendor) -> &BTreeMap<AccountAlias, Account> {
        static NONE: BTreeMap<AccountAlias, Account> = BTreeMap::new();
        self.accounts.get(&vendor).unwrap_or(&NONE)
    }

    /// One account, by alias.
    #[must_use]
    pub fn account(&self, vendor: Vendor, alias: &AccountAlias) -> Option<&Account> {
        self.accounts.get(&vendor)?.get(alias)
    }

    /// How long a consultation without `keep` survives after its delegate last wrote anything:
    /// the machine file's `retention`, or [`DEFAULT_RETENTION`].
    #[must_use]
    pub fn sweep_after(&self) -> Duration {
        self.retention.unwrap_or(DEFAULT_RETENTION)
    }

    /// This machine's model rules for one vendor: its rewrites, default efforts and blocks.
    ///
    /// What a launch resolves through and what every report lists, so the two cannot disagree
    /// about what counts as a rewrite.
    #[must_use]
    pub fn model_rules(&self, vendor: Vendor) -> ModelRules<'_> {
        ModelRules {
            vendor,
            rewrites: self.model_rewrites.get(&vendor),
            efforts: self.effort_defaults.get(&vendor),
            blocked: self.blocked.get(&vendor),
        }
    }

    /// What one vendor's tables say about loading the user's own configuration: the default and
    /// the limit, and the machine file a refusal names.
    #[must_use]
    pub fn permissions(&self, vendor: Vendor) -> PermissionPolicy<'_> {
        let (ignore_user_config, allow_user_config) = match vendor {
            Vendor::Claude => (
                self.claude.defaults.ignore_user_config,
                self.claude.limits.allow_user_config,
            ),
            Vendor::Codex => (
                self.codex.defaults.ignore_user_config,
                self.codex.limits.allow_user_config,
            ),
            Vendor::Agy => (
                self.agy.defaults.ignore_user_config,
                self.agy.limits.allow_user_config,
            ),
            Vendor::Pi => (
                self.pi.defaults.ignore_user_config,
                self.pi.limits.allow_user_config,
            ),
            // opencode runs isolated unless the file says otherwise: loading the user's
            // configuration is the exception for it, as its database stays the consultation's own.
            Vendor::Opencode => (
                self.opencode.defaults.ignore_user_config.or(Some(true)),
                self.opencode.limits.allow_user_config,
            ),
            // agentmux knows no way to keep an agent from its own configuration.
            Vendor::Acp => (None, None),
        };
        PermissionPolicy::new(
            vendor,
            ignore_user_config,
            allow_user_config,
            self.source.as_deref(),
        )
    }

    /// One line naming what a delegate of `vendor` gets by default and may ask for: whether it
    /// loads the user's configuration, then the vendor's own permissions, each with its limit.
    ///
    /// What every listing of this machine's rules says, so a caller can choose a value that will
    /// not be refused.
    #[must_use]
    pub fn describe_permissions(&self, vendor: Vendor) -> String {
        let policy = self.permissions(vendor);
        let vendor_rules = match vendor {
            Vendor::Claude => self.claude.describe(),
            Vendor::Codex => self.codex.describe(),
            Vendor::Agy => format!(
                "sandbox=read_only max_sandbox={}",
                self.agy.max_sandbox().config_name()
            ),
            Vendor::Pi => format!(
                "tools=read,grep,find,ls {}",
                self.pi.describe(resolve_isolation(
                    None,
                    vendor,
                    &AccountChoice::Default,
                    self
                ))
            ),
            Vendor::Opencode => "tools=read,grep,glob".to_owned(),
            Vendor::Acp => {
                return "loads its own configuration; runs outside any sandbox of agentmux's; asked \
                        for permission, agentmux allows it to read and search alone"
                    .to_owned();
            }
        };
        let isolation = policy.describe();
        format!("{isolation} {vendor_rules}")
    }

    /// The account to use for one vendor when the caller names none, and which file chose it.
    ///
    /// A project file may choose which of the machine's accounts pays; it may not, through that
    /// choice, switch on anything else the account is configured with.
    /// Whoever acts on a default needs to know which file did the choosing, and this is the one
    /// place that is decided.
    #[must_use]
    pub fn default_account(&self, vendor: Vendor) -> Option<DefaultAccount<'_>> {
        let alias = self.defaults.get(&vendor)?.account.as_ref()?;
        let chosen_by = match (
            self.project_defaults.contains(&vendor),
            self.project_source.as_deref(),
        ) {
            (true, Some(path)) => ChosenBy::Project(path),
            _ => ChosenBy::Machine(self.source.as_deref()),
        };
        Some(DefaultAccount { alias, chosen_by })
    }

    /// Every alias defined for one vendor, for an error message or a tool description.
    #[must_use]
    pub fn account_aliases(&self, vendor: Vendor) -> Vec<AccountAlias> {
        self.accounts(vendor).keys().cloned().collect()
    }
}

/// Say each key this build does not read out loud.
fn warn_unknown(unknown: &[UnknownKey]) {
    for unknown in unknown {
        // Warned at every load rather than once: this is a file the operator can fix, and the
        // reader who needs to see it is whoever is looking at a delegation that behaved
        // unexpectedly, not whoever started the process.
        tracing::warn!(%unknown, "this agentmux does not read that key, and is ignoring it");
    }
}

/// The user's home directory, as the host environment reports it.
///
/// Windows sets `USERPROFILE` rather than `HOME`, and agentmux ships Windows binaries, so reading
/// only `HOME` would leave discovery finding nothing there.
#[must_use]
pub fn home_dir(host_env: &BTreeMap<String, String>) -> Option<PathBuf> {
    // An empty value names no directory; read as one, it would be the current directory.
    ["HOME", "USERPROFILE"]
        .iter()
        .find_map(|name| host_env.get(*name).filter(|home| !home.is_empty()))
        .map(PathBuf::from)
}

/// Expand a leading `~` against `home`.
///
/// A config file is written by a person, and a person writes `~/.claude-personal`.
/// Only a leading `~/` is expanded: `~other` means another user's home to a shell, and agentmux has
/// no business guessing at that.
#[must_use]
pub fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    let Ok(rest) = path.strip_prefix("~") else {
        return path.to_path_buf();
    };
    home.join(rest)
}
