//! The closed set of delegates: the header every vendor shares, each vendor's permissions, and
//! the environment a launch starts from.
//!
//! This module is the enforcement the whole crate exists for.
//! A caller does not compose a command line; it fills in a [`Delegate`], and its vendor's module
//! under [`crate::vendor`] builds the launch from it as a total function over [`Permissions`].
//! There is no path through [`Delegate::invocation`], or through a run store's launch, that omits
//! the streaming flags, the permission flags or the recursion marker, because none of them is
//! conditional, or that skips the machine file's limits, because the delegate is held to them
//! before anything is built.
//! Only the isolation flags depend on a choice, and that choice is recorded with the
//! consultation.
//!
//! An enum of vendors' permissions, not a trait: the set is closed, and an exhaustive `match` on
//! [`Permissions`] makes the compiler enumerate every place another vendor would need handling.
//!
//! # Model identifiers are opaque
//!
//! agentmux keeps no roster of models or reasoning efforts.
//! Both are pass-through strings, validated only for argv safety, so a new model identifier never
//! requires an agentmux release.
//! The delegate CLI is the sole authority on which values it accepts, and its rejection — which
//! names the valid set — reaches the caller verbatim.
//!
//! One identifier may still be exchanged for another before it is launched, when the machine's
//! configuration says so — see [`crate::config::ModelRules::resolve`].
//! That is a substitution the operator wrote down in a file, not a roster this crate keeps: the
//! set of models agentmux knows about is still empty.
//! The same file may name a reasoning effort for a model, used only when the caller named none —
//! see [`crate::config::ModelRules::resolve`] — and when neither did, no effort is passed and
//! the CLI's own default runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::attachment::KeptImage;
use crate::config::{Account, ChosenBy, Config, NamedProvider, Program, Secret};
use crate::run::LaunchMode;
use crate::run::layout::TurnDir;
use crate::vendor::claude::{
    self, ClaudePermissionMode, ClaudePermissions, ClaudeTool, claude_args,
};
use crate::vendor::codex::{self, CodexPermissions, codex_args};
use crate::vendor::{acp, agy, opencode, pi};

/// A delegate argument that could not be used.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DelegateError {
    /// A model identifier, reasoning effort, alias or environment name was empty, over-long, or
    /// not safe to hand to a child process.
    #[error("{field} {reason}: {value:?}")]
    Argument {
        /// Which argument was rejected.
        field: &'static str,
        /// Why it was rejected.
        reason: &'static str,
        /// What was supplied, so the caller can see its own mistake.
        value: String,
    },

    /// The child environment cannot be built because the host environment lacks something.
    #[error("cannot build the delegate environment: {0}")]
    Environment(String),

    /// An option the asked-for vendor does not have was given.
    #[error("`{option}` is not an option of the {vendor} delegate; drop it")]
    NotForVendor {
        /// The option that was set.
        option: &'static str,
        /// The vendor that was asked for.
        vendor: Vendor,
    },

    /// A request spelled its isolation twice, once as `ignore_user_config` and once as its inverse
    /// `inherit_settings`, and the two disagree.
    #[error(
        "conflicting settings: ignore_user_config={ignore_user_config} and \
         inherit_settings={inherit_settings}. Supply only one spelling, or matching inverse values."
    )]
    ConflictingSettings {
        /// What `ignore_user_config` said.
        ignore_user_config: bool,
        /// What `inherit_settings` said.
        inherit_settings: bool,
    },

    /// The machine file's limits refuse what the consultation asked for.
    #[error(transparent)]
    Permission(#[from] crate::config::PermissionRefusal),

    /// The requested account alias is not defined by this machine's configuration.
    ///
    /// The message lists what *is* defined, because the caller is usually an agent that guessed a
    /// plausible name and cannot see the file.
    #[error("no {vendor} account named `{alias}` is configured{}. {}",
        describe_selection(selected_by.as_deref()),
        describe_configured(configured, config_path.as_deref()))]
    UnknownAccount {
        /// Which CLI the alias was being resolved for.
        vendor: Vendor,
        /// The alias that was asked for.
        alias: AccountAlias,
        /// Every alias that vendor does have.
        configured: Vec<AccountAlias>,
        /// Which file supplied them, when one did.
        config_path: Option<std::path::PathBuf>,
        /// The file that chose this alias, when the caller did not.
        ///
        /// A default selected by a checked-out `agentmux.toml` is the likeliest way to meet this
        /// error without having named anything, and the file is the thing to go and fix.
        selected_by: Option<std::path::PathBuf>,
    },

    /// An account names a configuration directory that is not there.
    #[error(
        "the {vendor} account `{alias}` points at {path}, which is no existing absolute \
         directory. Either that account has not been logged in on this machine, or the path is \
         wrong."
    )]
    AccountDirMissing {
        /// Which CLI the account belongs to.
        vendor: Vendor,
        /// The alias that was asked for.
        alias: AccountAlias,
        /// The directory that is missing.
        path: std::path::PathBuf,
    },

    /// An account supplies a key, a token or an endpoint, and the consultation runs on a
    /// subscription.
    ///
    /// Refused rather than stripped: dropping the field silently would run the delegate as the
    /// CLI's own login, which is a different identity from the one the account names.
    #[error(
        "the {vendor} account `{alias}` sets `{field}`, which would run the delegate on API \
         pricing or against another endpoint, but this consultation runs on a subscription: \
         {why}. Name an account that authenticates with a logged-in subscription, or, if API \
         pricing is meant, mark this account `billing = \"api\"` in the machine's \
         agentmux.toml."
    )]
    ApiOnlyFieldOnSubscription {
        /// Which CLI the account belongs to.
        vendor: Vendor,
        /// The alias that was asked for.
        alias: AccountAlias,
        /// The account field that names the credential or endpoint.
        field: &'static str,
        /// Why the consultation runs on a subscription.
        why: &'static str,
    },

    /// An isolated agy delegate was built outside the run store, which keeps the home it runs in.
    #[error(
        "an isolated agy delegate runs in the home its run store keeps, so it can only be launched \
         through the store"
    )]
    AgyHomeUnknown,

    /// agy's own settings file exists but cannot be read, and its permission rules have to be
    /// carried into the launch.
    #[error(
        "cannot launch agy: agentmux carries the deny and ask rules of {path} into every agy \
         launch, because the settings it passes replace them, and that file cannot be read: \
         {reason}. Fix the file or move it aside, then ask again."
    )]
    AgySettingsUnreadable {
        /// The settings file.
        path: PathBuf,
        /// Why it could not be read or parsed.
        reason: String,
    },

    /// An agy delegate that may write was asked to run in, or read, a path agy's permission rules
    /// cannot name.
    #[error(
        "cannot launch agy: an agy delegate that may write is granted {path} by a permission rule, \
         and agy's rules cannot name a path that is relative, holds `(`, `)` or `*`, or is not \
         UTF-8. Run it from another directory, or with sandbox=\"read_only\"."
    )]
    AgyPathUnnameable {
        /// The path.
        path: PathBuf,
    },

    /// An isolated pi delegate needs a store to hold its agent directory.
    #[error("an isolated pi delegate needs a run store for its agent directory")]
    PiHomeUnknown,

    /// A pi delegate was launched by a run store without the driver every pi turn runs under.
    #[error(
        "a pi delegate is driven over `pi --mode rpc` by the agentmux executable, and this run \
         store has no driver; run it through the agentmux command or its MCP server"
    )]
    PiUndriven,

    /// A session was to be forked by a CLI that cannot do so as the turn launches it.
    #[error(
        "{0} cannot fork a session the way this turn runs it. `start` with `continues` hands the \
         consultation over to a new session instead, which reads its transcript"
    )]
    NoFork(Vendor),

    /// A consultation was to begin with a session agentmux did not start, as a delegate that
    /// cannot say where that session worked and which turns it completed.
    #[error(
        "{0} was not asked: only a Codex delegate over its app-server, which one that loads your \
         configuration runs over, can begin with a session of your own"
    )]
    NoNativeFork(Vendor),

    /// MCP servers were asked for with a delegate that is not given any.
    #[error(
        "{0} was not asked: only a Codex delegate can be given MCP servers. Ask without them, or \
         ask Codex"
    )]
    NoMcpServers(Vendor),

    /// An MCP server was asked for that the machine file does not define.
    #[error(
        "this machine's agentmux.toml defines no MCP server `{name}`; it defines: {}",
        if offered.is_empty() { "none".to_owned() } else { offered.join(", ") }
    )]
    UnknownMcpServer {
        /// The name that was asked for.
        name: String,
        /// The names it defines.
        offered: Vec<String>,
    },

    /// An ACP delegate's model names no agent the machine file defines.
    #[error(
        "this machine's agentmux.toml defines no ACP agent `{name}`; it defines: {}. An `acp` \
         delegate's model is one of those names, or `<name>/<model>` for a model of that agent's",
        if offered.is_empty() { "none".to_owned() } else { offered.join(", ") }
    )]
    UnknownAcpAgent {
        /// The name that was asked for.
        name: String,
        /// The names it defines.
        offered: Vec<String>,
    },

    /// An ACP agent was to be launched by something other than a run store with a driver.
    #[error("an ACP agent runs only as a consultation of a run store that can drive it")]
    AcpUndriven,

    /// An image was attached to a question that is launched in a way that carries text alone.
    #[error(
        "{vendor} was not asked: images are attached to the question, and {reason}. Ask without \
         them, or another delegate"
    )]
    TextOnly {
        /// Who would have been asked.
        vendor: Vendor,
        /// Why the images would not reach it.
        reason: &'static str,
    },

    /// An opencode delegate was launched by a run store without the driver every opencode turn
    /// runs under.
    #[error(
        "an opencode delegate is driven over `opencode serve` by the agentmux executable, and \
         this run store has no driver; run it through the agentmux command or its MCP server"
    )]
    OpencodeUndriven,

    /// The caller asked for API pricing, which only an account the machine opted in may give.
    #[error(
        "this consultation asked for API pricing, but {why}. Leave `billing` unset to run on the \
         subscription, or name an account the machine's agentmux.toml marks \
         `billing = \"api\"`."
    )]
    ApiBillingNotPermitted {
        /// Which account, or the absence of one, stands in the way.
        why: String,
    },
}

/// How an account reads in a one-line summary.
///
/// Named rather than left blank when absent, because "which identity ran this" is the question a
/// reader of a surprising result asks first.
/// "The CLI's own login" and "a configured account" are spelled differently, because a listing in
/// which both read `default` cannot answer that question.
fn describe_account(account: &AccountChoice) -> &str {
    match account {
        AccountChoice::Named(alias) => alias.as_str(),
        AccountChoice::CliLogin => "cli-default",
        AccountChoice::Default => "default",
    }
}

/// Name the effort, or say that the CLI is choosing it, in the same words as for an account.
fn describe_effort(effort: Option<&Effort>) -> &str {
    effort.map_or("cli-default", Effort::as_str)
}

/// Name the file that chose an alias the caller did not ask for.
fn describe_selection(selected_by: Option<&std::path::Path>) -> String {
    selected_by.map_or_else(String::new, |path| {
        format!(", and {} selects it as the default", path.display())
    })
}

/// The isolation a consultation actually runs under.
///
/// In order, the first that has an answer decides:
///
/// 1. the caller's explicit choice;
/// 2. an account a checkout chose, which always runs isolated, because a project file switches
///    nothing on (see [`AccountPolicy`]);
/// 3. the account's own `inherit_settings`, because settings live in an account's own
///    configuration directory and "use my personal account, with its hooks" is one thought
///    rather than two;
/// 4. the vendor's `ignore_user_config` default in the machine file;
/// 5. inheriting, unless the vendor's limits rule it out.
///
/// The machine file's own preferences cannot contradict its limits — that is refused when the
/// file is read — so only an explicit choice can be refused; see
/// [`crate::config::PermissionPolicy::hold_isolation`].
pub(crate) fn resolve_isolation(
    explicit: Option<Isolation>,
    vendor: Vendor,
    account: &AccountChoice,
    config: &Config,
) -> Isolation {
    if let Some(isolation) = explicit {
        return isolation;
    }
    // An account that cannot be resolved is refused by the launch, which says why.
    if let Ok(Some(policy)) = AccountPolicy::resolve(vendor, account, config) {
        if policy.is_project_selected() {
            return Isolation::Isolated;
        }
        if let Some(inherit) = policy.account.inherit_settings {
            return Isolation::ignoring_user_config(!inherit);
        }
        if matches!(vendor, Vendor::Agy | Vendor::Pi | Vendor::Opencode)
            && policy.account.config_dir.is_some()
        {
            return Isolation::Inherit;
        }
    }
    config.permissions(vendor).default_isolation()
}

/// Name the isolation mode in a summary, but only when it loads the user's configuration.
///
/// That is what a consultation gets unless something chose otherwise, and it is still the one
/// worth naming on every line: a run that inherited is the one whose finished turn a hook can
/// reopen and whose answer depends on the machine.
fn describe_isolation(isolation: Option<Isolation>) -> &'static str {
    match isolation {
        Some(Isolation::Inherit) => " settings=inherited",
        // Written out rather than wildcarded, so a third mode has to be considered here rather
        // than silently reading as isolated.
        None | Some(Isolation::Isolated) => "",
    }
}

/// Describe which aliases exist, for an unknown-alias error.
fn describe_configured(configured: &[AccountAlias], source: Option<&std::path::Path>) -> String {
    if configured.is_empty() {
        return match source {
            Some(path) => format!("{} defines none for it.", path.display()),
            None => "No agentmux.toml was found, so no accounts are configured. Create one at \
                     ~/.config/agentmux/agentmux.toml, or omit `account` to use the CLI's own \
                     default."
                .to_owned(),
        };
    }
    let names = configured
        .iter()
        .map(AccountAlias::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match source {
        Some(path) => format!("{} defines: {names}.", path.display()),
        None => format!("Configured: {names}."),
    }
}

pub(crate) fn parse_token(
    field: &'static str,
    value: &str,
    max_len: usize,
    allowed: fn(char) -> bool,
) -> Result<String, DelegateError> {
    let reject = |reason| DelegateError::Argument {
        field,
        reason,
        value: value.to_owned(),
    };
    if value.is_empty() {
        return Err(reject("must not be empty"));
    }
    if value.chars().count() > max_len {
        return Err(reject("is too long"));
    }
    // A leading dash would land the value in flag position in the child's argv.
    if value.starts_with('-') {
        return Err(reject("must not start with '-'"));
    }
    if !value.chars().all(allowed) {
        return Err(reject("contains characters a delegate CLI will not accept"));
    }
    Ok(value.to_owned())
}

/// A model identifier, passed to the delegate CLI verbatim.
///
/// Deliberately not an enum.
/// See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ModelId(String);

impl ModelId {
    /// Longest identifier accepted.
    /// Well past anything any vendor ships.
    pub const MAX_LEN: usize = 128;

    /// Validate a model identifier for argv safety.
    ///
    /// Accepts what real identifiers contain, including the bracketed context-window suffix in
    /// `claude-opus-5[1m]`.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Argument`] when the identifier is empty, over
    /// [`ModelId::MAX_LEN`], starts with `-`, or contains a character outside
    /// `[A-Za-z0-9._:/@\[\]-]`.
    pub fn parse(value: &str) -> Result<Self, DelegateError> {
        parse_token("model", value, Self::MAX_LEN, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '@' | '[' | ']' | '-')
        })
        .map(Self)
    }

    /// The identifier as the CLI will see it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A reasoning-effort level, passed to the delegate CLI verbatim.
///
/// Deliberately not an enum, for the same reason as [`ModelId`]: the vocabularies differ between
/// vendors and grow without notice.
/// agentmux forwards the string and lets the CLI judge it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Effort(String);

impl Effort {
    /// Longest effort name accepted.
    pub const MAX_LEN: usize = 32;

    /// Validate a reasoning-effort name for argv safety.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Argument`] when the name is empty, over [`Effort::MAX_LEN`],
    /// starts with `-`, or contains a character outside `[A-Za-z0-9_-]`.
    pub fn parse(value: &str) -> Result<Self, DelegateError> {
        parse_token("effort", value, Self::MAX_LEN, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
        })
        .map(Self)
    }

    /// The name as the CLI will see it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

macro_rules! string_newtype_conversions {
    ($($ty:ident),+ $(,)?) => {$(
        impl TryFrom<String> for $ty {
            type Error = $crate::delegate::DelegateError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }
        impl From<$ty> for String {
            fn from(value: $ty) -> Self {
                value.0
            }
        }
        // Padded, so a table can align a column of them.
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(&self.0)
            }
        }
        impl PartialEq<str> for $ty {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }
    )+};
}
pub(crate) use string_newtype_conversions;
string_newtype_conversions!(ModelId, Effort);

/// An account alias, resolved through the machine's configuration.
///
/// Opaque for the same reason a model id is: agentmux keeps no roster of accounts, and the set of
/// them is a property of the machine rather than of this crate.
/// The alias is what an agent names; [`crate::config::Config`] is what turns it into a directory,
/// so one prompt works across machines that store the same account in different places.
///
/// Omitting an alias entirely runs the vendor CLI against its own default configuration, which is
/// what a machine with a single account of that vendor wants and needs no configuration for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountAlias(String);

impl AccountAlias {
    /// Longest accepted alias.
    const MAX_LEN: usize = 64;

    /// Validate an alias.
    ///
    /// Aliases name a table key in `agentmux.toml` and appear in error messages, so they are held
    /// to a plain-identifier shape rather than to argv-safety alone.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Argument`] when the alias is empty, over-long, or contains
    /// anything but letters, digits, `-`, `_` or `.`.
    pub fn parse(value: &str) -> Result<Self, DelegateError> {
        parse_token("account", value, Self::MAX_LEN, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
        })
        .map(Self)
    }

    /// The alias as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_newtype_conversions!(AccountAlias);

/// Whether a delegate runs isolated, or as the account's own CLI would.
///
/// Isolation is what makes a consultation a second opinion rather than a second copy of the
/// caller's own setup: no settings, no hooks, no MCP servers.
/// It is imposed by argument, not by environment — no variable can switch it on or off — except
/// for agy, which has no such argument and runs in a home the run store keeps for it instead; see
/// `agy_args`.
/// The public spelling is `ignore_user_config`: `true` is [`Self::Isolated`], `false` is
/// [`Self::Inherit`].
///
/// `Inherit` is what a consultation gets when nobody chose, because a delegate that runs as the
/// owner's own CLI runs with the tools, permissions and providers the owner set up for it, and
/// what it may *do* is held separately, by the permissions every launch passes explicitly.
/// It costs the three guarantees named on [`Self::Isolated`], and agentmux says so in the
/// transcript rather than letting a reopened turn look like a model changing its mind.
/// `codex.defaults.ignore_user_config` and `claude.defaults.ignore_user_config` in the machine
/// file change what nobody choosing means, and `allow_user_config = false` among a vendor's limits
/// rules inheriting out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// No user, project or local settings; no hooks; no MCP servers.
    ///
    /// Three things follow, and all three are lost by inheriting.
    /// A blocking `Stop` hook cannot reopen the finished turn and blank its result.
    /// The delegate cannot re-enter agentmux through a configured MCP server and recurse.
    /// And what the delegate saw does not depend on the caller's machine, so a consultation is
    /// reproducible somewhere else.
    Isolated,
    /// The account's own settings, hooks and MCP servers, exactly as its CLI would load them.
    Inherit,
}

impl Isolation {
    /// Whether the delegate loads the account's own configuration.
    #[must_use]
    pub fn inherits(self) -> bool {
        matches!(self, Self::Inherit)
    }

    /// The isolation one request spells, from either of its two spellings.
    ///
    /// `ignore_user_config` is the canonical spelling and `inherit_settings` its inverse, kept so
    /// existing callers keep working; a request that gives both must give matching values.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::ConflictingSettings`] when the two spellings disagree.
    pub fn from_spellings(
        ignore_user_config: Option<bool>,
        inherit_settings: Option<bool>,
    ) -> Result<Option<Self>, DelegateError> {
        match (ignore_user_config, inherit_settings) {
            (Some(ignore), Some(inherit)) if ignore == inherit => {
                Err(DelegateError::ConflictingSettings {
                    ignore_user_config: ignore,
                    inherit_settings: inherit,
                })
            }
            (Some(ignore), _) => Ok(Some(Self::ignoring_user_config(ignore))),
            (None, Some(inherit)) => Ok(Some(Self::ignoring_user_config(!inherit))),
            (None, None) => Ok(None),
        }
    }

    /// The isolation `ignore_user_config = ignore` names.
    #[must_use]
    pub fn ignoring_user_config(ignore: bool) -> Self {
        if ignore {
            Self::Isolated
        } else {
            Self::Inherit
        }
    }

    /// Whether the delegate skips the user's own configuration, as `ignore_user_config` says it.
    #[must_use]
    pub fn ignores_user_config(self) -> bool {
        !self.inherits()
    }
}

/// The permission options a front end presents flat, for every vendor.
///
/// What [`Delegate::from_parts`] builds a request from, and what [`Delegate::with_options`]
/// applies to a recorded consultation as a follow-up's overrides; an absent value takes the
/// default there, and keeps the recorded choice here.
/// Each option belongs to one vendor except the isolation, which all but acp take, and one given
/// for another vendor is refused rather than ignored.
/// agy has none of its own: its permissions are fixed, as `agy_args` describes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionOptions {
    /// Whether to skip the user's own configuration; see [`Isolation::from_spellings`].
    pub isolation: Option<Isolation>,
    /// The Codex sandbox mode.
    pub sandbox: Option<SandboxMode>,
    /// Whether a Codex delegate's commands may reach the network.
    pub network_access: Option<bool>,
    /// The Claude permission mode.
    pub permission_mode: Option<ClaudePermissionMode>,
    /// The built-in Claude tools offered.
    pub tools: Option<Vec<ClaudeTool>>,
    /// The Claude calls preapproved.
    pub allowed_tools: Option<Vec<ClaudeTool>>,
    /// The Claude calls denied.
    pub disallowed_tools: Option<Vec<ClaudeTool>>,
    /// Whether a pi delegate loads pi's extensions.
    pub enable_extensions: Option<bool>,
}

impl PermissionOptions {
    /// The first option set that `vendor` does not have, by the name a caller spells it.
    fn first_foreign(&self, vendor: Vendor) -> Option<&'static str> {
        let codex: &[Vendor] = &[Vendor::Codex];
        let claude: &[Vendor] = &[Vendor::Claude];
        [
            (
                "sandbox",
                self.sandbox.is_some(),
                &[Vendor::Codex, Vendor::Agy][..],
            ),
            ("network_access", self.network_access.is_some(), codex),
            ("permission_mode", self.permission_mode.is_some(), claude),
            ("tools", self.tools.is_some(), claude),
            ("allowed_tools", self.allowed_tools.is_some(), claude),
            ("disallowed_tools", self.disallowed_tools.is_some(), claude),
            (
                "enable_extensions",
                self.enable_extensions.is_some(),
                &[Vendor::Pi][..],
            ),
            (
                "ignore_user_config",
                self.isolation.is_some(),
                &[
                    Vendor::Claude,
                    Vendor::Codex,
                    Vendor::Agy,
                    Vendor::Pi,
                    Vendor::Opencode,
                ][..],
            ),
        ]
        .into_iter()
        .find_map(|(option, set, owners)| (set && !owners.contains(&vendor)).then_some(option))
    }

    /// Refuse an option that belongs to another vendor.
    fn refuse_foreign(&self, vendor: Vendor) -> Result<(), DelegateError> {
        match self.first_foreign(vendor) {
            Some(option) => Err(DelegateError::NotForVendor { option, vendor }),
            None => Ok(()),
        }
    }

    /// The permissions these options name for a `vendor` delegate, each one they leave out unset.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::NotForVendor`] when an option belongs to another vendor.
    fn for_vendor(self, vendor: Vendor) -> Result<Permissions, DelegateError> {
        self.refuse_foreign(vendor)?;
        Ok(match vendor {
            Vendor::Claude => Permissions::Claude(self.claude()),
            Vendor::Codex => Permissions::Codex(self.codex()),
            Vendor::Agy => Permissions::Agy {
                sandbox: self.sandbox.unwrap_or_default(),
            },
            Vendor::Pi => Permissions::Pi {
                extensions: self.enable_extensions,
            },
            Vendor::Opencode => Permissions::Opencode,
            Vendor::Acp => Permissions::Acp,
        })
    }

    /// The Claude permissions these options name.
    fn claude(self) -> ClaudePermissions {
        let Self {
            permission_mode,
            tools,
            allowed_tools,
            disallowed_tools,
            ..
        } = self;
        ClaudePermissions {
            permission_mode,
            tools,
            allowed_tools,
            disallowed_tools,
        }
    }

    /// The Codex permissions these options name.
    fn codex(self) -> CodexPermissions {
        let Self {
            sandbox,
            network_access,
            ..
        } = self;
        CodexPermissions {
            sandbox,
            network_access,
        }
    }
}

/// Whether a delegate's environment may carry billing credentials and endpoint overrides.
///
/// `Subscription` is the default and is what every launch gets unless the account it runs as opts
/// out in the machine's configuration.
/// Under it, every variable that makes a CLI bill per token or talk to another endpoint is removed
/// from the child's environment, a request may not set one, and an account that names a key, a
/// token or an endpoint is refused.
/// `Api` lifts exactly those restrictions, for an account the operator marked `billing = "api"`.
/// Neither says what the CLI's own configuration or login then does: that is the user's own
/// setup, and agentmux leaves it alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, VariantArray)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    /// The vendor's subscription, through the CLI's logged-in profile.
    #[default]
    Subscription,
    /// Per-token pricing, or an endpoint other than the vendor's own.
    Api,
}

impl Billing {
    /// The name used in configuration and in every report.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::Api => "api",
        }
    }
}

impl std::fmt::Display for Billing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much of the filesystem a delegate's commands may write, for the CLIs that sandbox them:
/// Codex, and agy.
///
/// A consultation is a second opinion, so `ReadOnly` is the default.
/// `WorkspaceWrite` exists because a delegate asked to produce a large artefact cannot deliver it
/// through a read-only sandbox — a read-only delegate whose report write its sandbox blocks
/// completes the work, fails the write, and reports the failure instead of the findings — and
/// because a delegate may be asked to build.
/// `DangerFullAccess` lifts the sandbox altogether; a launch may ask for it only when the machine
/// file raises the vendor's `max_sandbox` to it.
/// What each mode lets a vendor do is that vendor's: see `vendor::codex::codex_args` and
/// `vendor::agy`.
///
/// Ordered from least to most access, which is the order `max_sandbox` compares in.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    VariantArray,
)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Commands may read files and write none, except in the temporary directories agy's sandbox
    /// leaves writable on macOS.
    #[default]
    ReadOnly,
    /// Commands may also write inside the working directory, and for Codex the roots it adds to
    /// it, such as its temporary directories.
    WorkspaceWrite,
    /// No sandbox at all: commands may write anywhere and reach any network.
    DangerFullAccess,
}

impl SandboxMode {
    /// The value Codex uses for this mode, both as `--sandbox` and as `sandbox_mode`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    /// The name agentmux's configuration, its MCP tools and its refusals use for this mode.
    #[must_use]
    pub fn config_name(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::DangerFullAccess => "danger_full_access",
        }
    }
}

/// What a delegate may do, which is particular to its CLI: each variant is a vendor, carrying
/// that vendor's own permissions.
///
/// It is also where the roster of vendors is spelled, once: [`Vendor`] is derived from it, and
/// `Vendor::VARIANTS` is what `quota`, `accounts` and the server's roster fan out over, so a
/// vendor cannot be added here and left out there.
/// pi and opencode have no permission options: every launch runs under the fixed policy their
/// modules describe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, strum::EnumDiscriminants)]
#[serde(tag = "vendor", rename_all = "snake_case")]
#[strum_discriminants(
    name(Vendor),
    doc = "Which CLI a consultation is talking to, without the options.",
    derive(Hash, PartialOrd, Ord, Serialize, Deserialize, VariantArray),
    serde(rename_all = "snake_case"),
    cfg_attr(feature = "clap", derive(clap::ValueEnum))
)]
pub enum Permissions {
    /// Anthropic's `claude` CLI.
    ///
    /// Also spelled `claude-code` on the command line, because the CLI and the harness that runs
    /// it are named differently, and `--deny` is written while thinking of the harness.
    #[strum_discriminants(cfg_attr(feature = "clap", value(alias = "claude-code")))]
    Claude(ClaudePermissions),
    /// The `codex` CLI from `OpenAI`.
    Codex(CodexPermissions),
    /// Google's Antigravity CLI, `agy`.
    Agy {
        /// What its commands may write, which `vendor::agy` maps onto agy's own settings;
        /// read-only in a record from before it was kept.
        #[serde(default)]
        sandbox: SandboxMode,
    },
    /// The pi coding agent, `pi`, which reaches the providers its own configuration names.
    Pi {
        /// Whether it loads pi's extensions, the user's and pi's built-in ones; unset in a record
        /// from before it was kept, which ran without them, and until a start fills it in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extensions: Option<bool>,
    },
    /// The `opencode` CLI, which reaches the providers it finds without the user's
    /// configuration, such as a local Ollama, and those the machine's agentmux.toml defines.
    Opencode,
    /// An agent that speaks the Agent Client Protocol, one the machine's agentmux.toml defines
    /// under `[acp_agents]` and `model` names.
    Acp,
}

impl Vendor {
    /// The executable name, as found on `PATH`.
    #[must_use]
    pub fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Pi => "pi",
            Self::Opencode => "opencode",
            Self::Acp => "acp",
        }
    }

    /// This vendor's configuration directory, as its CLI resolves it from `env`, or `None` when
    /// the child has no home to find it under.
    #[must_use]
    pub(crate) fn config_dir(self, env: &BTreeMap<String, String>) -> Option<PathBuf> {
        match self {
            Self::Claude => claude::config_dir(env),
            Self::Codex => codex::config_dir(env),
            Self::Agy => agy::config_dir(env),
            Self::Pi => pi::config_dir(env),
            // An opencode turn's configuration is in the consultation's own directory, and only an
            // ACP agent knows where it keeps its own.
            Self::Opencode | Self::Acp => None,
        }
    }

    /// Where this vendor's CLI saves a session for a later resume, in its configuration directory
    /// `config_dir`.
    ///
    /// A resume reads the session back from there.
    /// Nothing is read from it here: the directory is only named.
    #[must_use]
    pub(crate) fn session_store(self, config_dir: &Path) -> Option<PathBuf> {
        match self {
            // Claude keeps a transcript per session, which `--resume` reads back.
            Self::Claude => Some(config_dir.join("projects")),
            // Codex keeps a rollout per session, which a resume reads back.
            Self::Codex => Some(config_dir.join("sessions")),
            // agy keeps a database per conversation, which `--conversation` reads back.
            Self::Agy => Some(config_dir.join("conversations")),
            // A pi or opencode turn saves its session in the consultation's own directory, and only
            // an ACP agent knows where it saves one.
            Self::Pi | Self::Opencode | Self::Acp => None,
        }
    }

    /// Whether the session store `store`, as [`Vendor::session_store`] names it, still holds
    /// `session`, so that a resume finds it.
    ///
    /// Only reads the store.
    /// A store that is not there holds nothing, whether it or its whole configuration directory
    /// was deleted: a login kept elsewhere, such as in the operating system's keyring, survives
    /// that, and the CLI still runs.
    ///
    /// # Errors
    ///
    /// Returns the error of any part of the search that cannot be read, which leaves the answer
    /// unknown, and [`std::io::ErrorKind::Unsupported`] for pi, opencode and acp, which name no
    /// store.
    pub(crate) fn holds_session(self, store: &Path, session: &SessionRef) -> std::io::Result<bool> {
        if !store.try_exists()? {
            return Ok(false);
        }
        let id = session.as_str();
        match self {
            Self::Claude => claude::holds_session(store, id),
            Self::Codex => codex::holds_rollout(store, id),
            Self::Agy => crate::vendor::is_file(&store.join(format!("{id}.db"))),
            Self::Pi | Self::Opencode | Self::Acp => Err(std::io::ErrorKind::Unsupported.into()),
        }
    }

    /// The directory within a consultation's own where this vendor's CLI keeps its session, for
    /// one that agentmux gives a place there.
    pub(crate) const fn sessions_in_run_dir(self) -> Option<&'static str> {
        match self {
            Self::Pi => Some(pi::SESSION_DIR),
            Self::Opencode => Some(opencode::SESSION_DIR),
            Self::Claude | Self::Codex | Self::Agy | Self::Acp => None,
        }
    }

    /// How this vendor's CLI reads its question on stdin: the encoder that turns it into the
    /// record the CLI reads in its place, or `None` for a CLI that reads the question as asked.
    ///
    /// The store writes the encoded question beside the question, and every launch, a
    /// supervisor's included, picks the file the delegate reads from this alone.
    pub(crate) fn question_encoder(self) -> Option<fn(&str) -> String> {
        match self {
            Self::Agy => Some(agy::agy_input),
            Self::Claude | Self::Codex | Self::Pi | Self::Opencode | Self::Acp => None,
        }
    }
}

impl std::fmt::Display for Vendor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.program())
    }
}

/// Which account a delegate authenticates as.
///
/// [`AccountChoice::Default`] is what a caller asks for by naming no account, and a consultation
/// resolves it once, when it starts, into one of the other two: a later configuration change
/// must not move a follow-up onto another identity, whose session it could not resume.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AccountChoice {
    /// The account the machine's or the checkout's configuration names as the default, or the
    /// CLI's own login when it names none.
    #[default]
    Default,
    /// The CLI's own login, with no configured account.
    CliLogin,
    /// This configured account.
    Named(AccountAlias),
}

impl AccountChoice {
    /// The configured account, when one is named.
    #[must_use]
    pub fn alias(&self) -> Option<&AccountAlias> {
        match self {
            Self::Named(alias) => Some(alias),
            Self::Default | Self::CliLogin => None,
        }
    }

    fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }
}

impl From<Option<AccountAlias>> for AccountChoice {
    fn from(alias: Option<AccountAlias>) -> Self {
        alias.map_or(Self::Default, Self::Named)
    }
}

/// How a record keeps an [`AccountChoice`]: absent for the default, the alias itself for a named
/// account — which is what every record written before the CLI login was pinned holds — and
/// `{"kind": "cli_login"}` for the CLI's own login, which no alias can spell.
mod stored_account {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{AccountAlias, AccountChoice};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum StoredAccountChoice {
        Named(AccountAlias),
        Tagged { kind: AccountChoiceTag },
    }

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum AccountChoiceTag {
        CliLogin,
    }

    pub(super) fn serialize<S: Serializer>(
        choice: &AccountChoice,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match choice {
            AccountChoice::Named(alias) => {
                StoredAccountChoice::Named(alias.clone()).serialize(serializer)
            }
            AccountChoice::CliLogin => StoredAccountChoice::Tagged {
                kind: AccountChoiceTag::CliLogin,
            }
            .serialize(serializer),
            AccountChoice::Default => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AccountChoice, D::Error> {
        Ok(
            match Option::<StoredAccountChoice>::deserialize(deserializer)? {
                None => AccountChoice::Default,
                Some(StoredAccountChoice::Named(alias)) => AccountChoice::Named(alias),
                Some(StoredAccountChoice::Tagged {
                    kind: AccountChoiceTag::CliLogin,
                }) => AccountChoice::CliLogin,
            },
        )
    }
}

/// Who is being consulted, and on what terms.
///
/// What every vendor shares is a field here, and what only one vendor accepts is in its
/// [`Permissions`]: a Claude consultation with a sandbox mode does not compile.
/// The flat shapes a tool schema or a command line present are turned into this by
/// [`Delegate::from_parts`], which is where a vendor-specific option given for another vendor is
/// refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegate {
    /// Model identifier, forwarded verbatim.
    ///
    /// Where the machine's configuration rewrites the identifier a caller asked for, the record
    /// names the one that ran, so every later reader of it — the launch, the transcript, the
    /// status — names the model that actually ran.
    pub model: ModelId,
    /// Reasoning effort, forwarded verbatim, or the CLI's own default when absent.
    ///
    /// Filled in when the caller named none and the machine's configuration names one for the
    /// model that runs, so the record says what the CLI was actually given; `None` once the
    /// record is pinned means neither named one, and the CLI's own default runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Which account to authenticate as.
    ///
    /// Pinned to the account a consultation actually ran as once a configured default has chosen
    /// one.
    /// Without that the record would say the caller named nothing, which is true but does not
    /// answer the question a reader of a surprising result asks: which identity paid for this.
    #[serde(
        default,
        skip_serializing_if = "AccountChoice::is_default",
        with = "stored_account"
    )]
    pub account: AccountChoice,
    /// Whether to load the account's own settings, or the configured default when absent.
    ///
    /// Pinned for the same reason the account is: whether a run loads the user's configuration
    /// decides whether it is reproducible, and a run whose provenance stops being reproducible is
    /// the one run whose provenance most needs writing down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    /// Which CLI runs, and what it may do.
    #[serde(flatten)]
    pub permissions: Permissions,
}

impl Delegate {
    /// Build a delegate from the flat shape a tool schema or a command line presents.
    ///
    /// This is the one parse step both front ends share, so they cannot come to accept
    /// different things.
    /// What `options` leaves out stays unset, for [`crate::run::RunStore::start`] to fill from the
    /// machine file's defaults once it knows which configuration applies.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Argument`] when the model, effort or alias is not argv-safe, and
    /// [`DelegateError::NotForVendor`] when `options` sets an option of another vendor.
    pub fn from_parts(
        vendor: Vendor,
        model: &str,
        effort: Option<&str>,
        account: Option<&str>,
        options: PermissionOptions,
    ) -> Result<Self, DelegateError> {
        Ok(Self {
            model: ModelId::parse(model)?,
            effort: effort.map(Effort::parse).transpose()?,
            account: AccountChoice::from(account.map(AccountAlias::parse).transpose()?),
            isolation: options.isolation,
            permissions: options.for_vendor(vendor)?,
        })
    }

    /// The same delegate, with every option `options` sets in place of the recorded one.
    ///
    /// What a follow-up's explicit overrides do: an option left out keeps the consultation's
    /// recorded choice, and the machine file's defaults are not consulted again.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::NotForVendor`] when `options` sets an option of another vendor.
    pub fn with_options(mut self, options: PermissionOptions) -> Result<Self, DelegateError> {
        options.refuse_foreign(self.vendor())?;
        self.isolation = options.isolation.or(self.isolation);
        self.permissions = match self.permissions {
            Permissions::Claude(recorded) => {
                Permissions::Claude(recorded.overridden_by(options.claude()))
            }
            Permissions::Codex(recorded) => {
                Permissions::Codex(recorded.overridden_by(options.codex()))
            }
            Permissions::Agy { sandbox } => Permissions::Agy {
                sandbox: options.sandbox.unwrap_or(sandbox),
            },
            Permissions::Pi { extensions } => Permissions::Pi {
                extensions: options.enable_extensions.or(extensions),
            },
            Permissions::Opencode => Permissions::Opencode,
            Permissions::Acp => Permissions::Acp,
        };
        Ok(self)
    }

    /// The same delegate, with the isolation and permissions a turn of it ran with.
    ///
    /// Only those are taken from `turn`: who is consulted — vendor, model, effort and account —
    /// is fixed when a consultation starts, so a turn's record cannot move a follow-up onto
    /// another.
    /// A record of another vendor's delegate carries no permissions this one has, and changes
    /// nothing.
    #[must_use]
    pub fn with_settings_of(mut self, turn: &Self) -> Self {
        if turn.vendor() == self.vendor() {
            self.isolation = turn.isolation;
            self.permissions.clone_from(&turn.permissions);
        }
        self
    }

    /// Whether this delegate may write inside its working directory: Codex and agy under
    /// `workspace_write`, and Claude in any mode but `plan` and `bypassPermissions`, since its tool
    /// lists can allow edits in each of them.
    ///
    /// The full-access modes write anywhere, by the owner's choice, so a check of what the
    /// working directory holds would only pretend to confine them.
    #[must_use]
    pub(crate) fn writes_working_directory(&self) -> bool {
        match &self.permissions {
            Permissions::Codex(permissions) => permissions.sandbox() == SandboxMode::WorkspaceWrite,
            Permissions::Agy { sandbox } => *sandbox == SandboxMode::WorkspaceWrite,
            Permissions::Claude(permissions) => !matches!(
                permissions.permission_mode(),
                ClaudePermissionMode::Plan | ClaudePermissionMode::BypassPermissions
            ),
            // An ACP agent may write anywhere too, whatever it says.
            Permissions::Pi { .. } | Permissions::Opencode | Permissions::Acp => false,
        }
    }

    /// Which CLI this delegate runs.
    #[must_use]
    pub fn vendor(&self) -> Vendor {
        Vendor::from(&self.permissions)
    }

    /// The isolation this delegate would run under, given the machine's configuration.
    #[must_use]
    pub fn resolved_isolation(&self, config: &Config) -> Isolation {
        resolve_isolation(self.isolation, self.vendor(), &self.account, config)
    }

    /// Interpret a stored isolation setting, including records that omitted it.
    pub(crate) fn recorded_isolation(&self) -> Isolation {
        self.isolation.unwrap_or(match self.vendor() {
            Vendor::Pi | Vendor::Acp => Isolation::Inherit,
            _ => Isolation::Isolated,
        })
    }

    /// The same delegate, with every permission the request left unset filled from the machine
    /// file's defaults, and from agentmux's own where the file names none.
    ///
    /// Done once, when a consultation starts, alongside the isolation: a follow-up keeps what was
    /// filled in here, so a default edited later never changes a consultation already running.
    #[must_use]
    pub fn with_default_permissions(mut self, config: &Config) -> Self {
        let isolation = self.resolved_isolation(config);
        self.permissions = match self.permissions {
            Permissions::Claude(permissions) => {
                Permissions::Claude(config.claude.fill(&permissions))
            }
            Permissions::Codex(permissions) => Permissions::Codex(config.codex.fill(permissions)),
            Permissions::Pi { extensions } => Permissions::Pi {
                extensions: Some(config.pi.fill(extensions, isolation)),
            },
            permissions @ (Permissions::Agy { .. } | Permissions::Opencode | Permissions::Acp) => {
                permissions
            }
        };
        self
    }

    /// The same delegate, held to the machine file's current limits: what the next turn actually
    /// launches with.
    ///
    /// Checked before every turn, because a limit the owner tightened after a consultation began
    /// applies to its next turn too.
    /// Nothing is clamped: a choice beyond a limit is refused, naming the limit and its file.
    /// The one value filled in is the network of a Codex delegate whose limits forbid network and
    /// that nobody chose for, which is switched off explicitly rather than left to the user's own
    /// configuration.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Permission`] when the isolation or a permission exceeds the
    /// limits.
    pub fn held_to_limits(&self, config: &Config) -> Result<Self, DelegateError> {
        config
            .permissions(self.vendor())
            .hold_isolation(self.resolved_isolation(config))?;
        let mut held = self.clone();
        match &mut held.permissions {
            Permissions::Claude(permissions) => {
                config.claude.hold(permissions, config.source.as_deref())?;
            }
            Permissions::Codex(permissions) => {
                *permissions = config.codex.hold(*permissions, config.source.as_deref())?;
            }
            Permissions::Agy { sandbox } => {
                config.agy.hold(*sandbox, config.source.as_deref())?;
            }
            Permissions::Pi { extensions } => {
                config
                    .pi
                    .hold(extensions.unwrap_or(false), config.source.as_deref())?;
            }
            Permissions::Opencode | Permissions::Acp => {}
        }
        Ok(held)
    }

    /// A one-line description, for `list` output and log lines.
    #[must_use]
    pub fn summary(&self) -> String {
        let Self {
            model,
            effort,
            account,
            isolation,
            permissions,
        } = self;
        let permissions = match permissions {
            // It has no account, and there is nothing to choose about what it loads.
            Permissions::Acp => {
                return format!(
                    "{} {model} effort={}",
                    self.vendor(),
                    describe_effort(effort.as_ref())
                );
            }
            Permissions::Claude(permissions) => permissions.describe(),
            Permissions::Codex(permissions) => format!(" sandbox={}", permissions.describe()),
            // Only a record that names the choice says it, so an older one's line stays as it was.
            Permissions::Pi {
                extensions: Some(extensions),
            } => format!(" extensions={}", if *extensions { "on" } else { "off" }),
            // agy's mode stays out: this line is in the transcript's header, which an earlier
            // patch release must render byte for byte alike.
            Permissions::Agy { .. }
            | Permissions::Pi { extensions: None }
            | Permissions::Opencode => String::new(),
        };
        format!(
            "{} {model} effort={}{permissions} account={}{}",
            self.vendor(),
            describe_effort(effort.as_ref()),
            describe_account(account),
            describe_isolation(*isolation)
        )
    }
}

/// Everything that varies between the turns of one consultation.
#[derive(Debug, Clone)]
pub struct TurnPlan<'a> {
    /// File holding the question.
    /// It becomes the child's stdin, so no pipe needs draining.
    pub question_path: &'a Path,
    /// Where Codex should drop its closing message.
    /// Ignored by the Claude delegate.
    pub last_message_path: &'a Path,
    /// The delegate's own session, when the turn takes one up.
    pub from_session: Option<&'a FromSession>,
    /// Environment the caller asked for on this consultation.
    ///
    /// Applied last, over the machine and account layers, so a one-off can override a standing
    /// setting.
    /// Only names the machine's configuration lists under `request_env` are accepted: a request
    /// arriving from a delegating agent must not be able to decide which identity pays, which
    /// program runs, or what that program loads before it reads a single setting.
    pub extra_env: &'a BTreeMap<String, String>,
    /// The pricing this consultation is pinned to, or `None` to let the account decide.
    ///
    /// [`Billing::Api`] is honoured only for an account the machine's configuration opts in;
    /// [`Billing::Subscription`] always is.
    pub billing: Option<Billing>,
    /// Directories outside the working directory the delegate must be able to read.
    ///
    /// Claude and opencode read only their working directory unless granted more, so each is
    /// passed as `--add-dir` or as an `external_directory` rule of the opencode session; agy,
    /// Codex's sandboxes and pi read the whole disk and need nothing.
    pub read_dirs: &'a [PathBuf],
    /// The directory the delegate runs in, which an agy delegate that may write is allowed to
    /// write.
    pub cwd: &'a Path,
}

/// How a turn takes up a session the delegate's CLI saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FromSession {
    /// Go on with it, as every follow-up does.
    Resume(SessionRef),
    /// Begin a session of its own with that one's history, and leave that one as it is.
    Fork(SessionRef),
}

impl FromSession {
    /// The saved session.
    #[must_use]
    pub const fn session(&self) -> &SessionRef {
        match self {
            Self::Resume(session) | Self::Fork(session) => session,
        }
    }

    /// The saved session, when the turn goes on with it, and so announces no other.
    pub(crate) const fn resumed(&self) -> Option<&SessionRef> {
        match self {
            Self::Resume(session) => Some(session),
            Self::Fork(_) => None,
        }
    }
}

/// The delegate CLI's own handle on a conversation, so a later turn can continue it.
///
/// Claude calls this a session id and Codex calls it a thread id; both are opaque to agentmux and
/// both are recovered by parsing the delegate's event stream.
///
/// Read back from disk through [`SessionRef::parse`] too, so a record edited or corrupted outside
/// agentmux cannot hand the CLI an identifier `parse` would refuse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionRef(String);

impl SessionRef {
    /// Longest identifier accepted.
    /// Every vendor uses UUIDs; this leaves room for a thread name.
    pub const MAX_LEN: usize = 200;

    /// Wrap an identifier the delegate emitted.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Argument`] when the identifier is not argv-safe, which would mean
    /// the delegate emitted something agentmux cannot hand back to it.
    pub fn parse(value: &str) -> Result<Self, DelegateError> {
        parse_token("session id", value, Self::MAX_LEN, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
        })
        .map(Self)
    }

    /// The identifier as the CLI will see it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_newtype_conversions!(SessionRef);

/// A fully prepared child process: what to run, with which arguments, in which environment.
///
/// Produced by [`Delegate::invocation`], or by a run store as each vendor prepares its launch, and
/// its fields are private, so the flags that make capture correct, the recursion marker and the
/// environment allowlist cannot be left out at a call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    program: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    billing: Billing,
}

impl Invocation {
    /// Executable name, resolved against the child's `PATH`, or a path to it.
    #[must_use]
    pub fn program(&self) -> &str {
        &self.program
    }

    /// The complete argument vector, excluding `argv[0]`.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// The child's entire environment, built as an allowlist from empty.
    #[must_use]
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// The pricing the child may run on.
    ///
    /// Under [`Billing::Subscription`] the launcher scrubs the environment once more at the
    /// spawn itself, so no layer added between here and there can reintroduce a key.
    #[must_use]
    pub fn billing(&self) -> Billing {
        self.billing
    }

    /// `vendor`'s CLI with `args`, in `env`, marked as a delegate.
    ///
    /// The recursion marker is set after every other layer, so no account or request can change
    /// even its value.
    /// It is how a nested agentmux learns that it runs inside a delegate, and refuses to launch
    /// another.
    pub(crate) fn of_delegate(
        vendor: Vendor,
        args: Vec<String>,
        mut env: BTreeMap<String, String>,
        billing: Billing,
    ) -> Self {
        env.insert(DELEGATE_MARKER.to_owned(), "1".to_owned());
        Self {
            program: vendor.program().to_owned(),
            args,
            env,
            billing,
        }
    }

    /// Tell the child where the run store is, so an agentmux it starts opens the same one.
    pub(crate) fn set_state_dir_env(&mut self, name: &str, dir: &Path) {
        self.env
            .insert(name.to_owned(), dir.to_string_lossy().into_owned());
    }

    /// Set a variable owned by the launch protocol after its environment has been admitted.
    pub(crate) fn set_env(&mut self, name: &str, value: &str) {
        self.env.insert(name.to_owned(), value.to_owned());
    }

    /// Run `program` in place of the vendor's bare command name.
    pub(crate) fn set_program(&mut self, program: &Path) {
        self.program = program.to_string_lossy().into_owned();
    }

    /// Add `args` just before the last argument, which is where a CLI's stdin marker sits.
    pub(crate) fn insert_args_before_last(&mut self, args: Vec<String>) {
        let at = self.args.len().saturating_sub(1);
        self.args.splice(at..at, args);
    }

    /// Add `args` to the end of the argument vector.
    pub(crate) fn push_args(&mut self, args: &[&str]) {
        self.args.extend(args.iter().map(|arg| (*arg).to_owned()));
    }

    /// Run this executable's hidden `subcommand` on `plan_path` in place of the vendor's CLI, with
    /// the same environment and pricing: the app-server driver that is then the delegate, or the
    /// supervisor that starts it.
    pub(crate) fn set_driver_command(&mut self, driver: &Path, subcommand: &str, plan_path: &Path) {
        self.set_program(driver);
        self.args = vec![
            subcommand.to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ];
    }

    /// The delegate a supervisor starts: what its plan names, in the environment the supervisor
    /// was started with, which is the one the initiating process built.
    ///
    /// Nothing is resolved again, so the supervisor runs exactly what was recorded in
    /// `invocation.json`, and no credential needs to be written down for it.
    pub(crate) fn prepared(
        program: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        billing: Billing,
    ) -> Self {
        Self {
            program,
            args,
            env,
            billing,
        }
    }

    /// An invocation of anything at all, for a test of the launcher itself.
    #[doc(hidden)]
    #[must_use]
    pub fn for_launcher_test(
        program: &str,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        billing: Billing,
    ) -> Self {
        Self {
            program: program.to_owned(),
            args,
            env,
            billing,
        }
    }
}

/// Environment variables every delegate needs regardless of vendor.
///
/// The child environment is built as an allowlist from empty rather than by filtering a denylist.
/// A denylist forgets the variable that was added last week; an allowlist cannot leak a variable
/// nobody thought about.
/// The host that launches agentmux is itself a coding-agent session, so its environment is full of
/// session identity — inheriting it would make the delegate a nested session wearing its parent's
/// identity.
const BASE_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    // Without proxy and CA settings a delegate cannot reach its provider from a managed network.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

cfg_select! {
    windows => {
        /// Variables a Windows process needs before it can do anything at all.
        ///
        /// Both delegates are Node programs, and a child started without `SystemRoot` cannot
        /// initialise winsock, so it fails to reach the network rather than failing to
        /// authenticate.
        /// `USERPROFILE` is Windows' `HOME`, which is how the CLIs find their own configuration.
        const PLATFORM_ALLOWLIST: &[&str] = &[
            "SystemRoot",
            "SystemDrive",
            "windir",
            "COMSPEC",
            "PATHEXT",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "PROGRAMDATA",
            "TEMP",
            "TMP",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ];
    }
    _ => {
        /// Nothing beyond [`BASE_ALLOWLIST`] is needed on a unix host.
        const PLATFORM_ALLOWLIST: &[&str] = &[];
    }
}

/// Marks a process as already running underneath agentmux.
///
/// Read before every launch to refuse a delegate spawned from inside one.
pub const DELEGATE_MARKER: &str = "AGENTMUX_DELEGATE";

/// Whether an environment name can put a delegate on API pricing or another endpoint.
///
/// Matched without regard to case, so a spelling a platform would read as the same variable
/// cannot slip through.
/// The rule is deliberately wider than either CLI's documented list: any `*_API_KEY` or
/// `*_API_KEY_FILE` name counts, because Codex reads a model provider's key from whatever name
/// its configuration gives it.
/// In every vendor namespace, any name with a `URL` segment counts, and so do `*_ISSUER` and
/// `*_AUTH_TOKEN`: an endpoint override decides where a login's own tokens are sent, which is how
/// `CODEX_REFRESH_TOKEN_URL_OVERRIDE` would hand a subscription's refresh token to another host.
/// A subscription token such as `CLAUDE_CODE_OAUTH_TOKEN` is not among them.
#[must_use]
pub fn is_billing_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_API_KEY")
        || upper.ends_with("_API_KEY_FILE")
        || Vendor::VARIANTS
            .iter()
            .any(|vendor| is_vendor_billing_env_name(*vendor, &upper))
}

/// Whether `upper`, a name in upper case, is one of `vendor`'s own billing names, beyond what the
/// suffix rules in [`is_billing_env_name`] already catch.
fn is_vendor_billing_env_name(vendor: Vendor, upper: &str) -> bool {
    match vendor {
        Vendor::Claude => claude::is_billing_env_name(upper),
        Vendor::Codex => codex::is_billing_env_name(upper),
        Vendor::Agy => agy::is_billing_env_name(upper),
        Vendor::Pi => pi::is_billing_env_name(upper),
        Vendor::Opencode => opencode::is_billing_env_name(upper),
        // An agent agentmux does not know is kept from every name another vendor bills by.
        Vendor::Acp => false,
    }
}

/// Whether `upper` is an endpoint or a token name in one of `namespaces`, the prefixes whose
/// endpoint and token names reroute a delegate or authenticate it.
pub(crate) fn reroutes_within(upper: &str, namespaces: &[&str]) -> bool {
    namespaces.iter().any(|prefix| upper.starts_with(prefix))
        && (upper.split('_').any(|segment| segment == "URL")
            || upper.ends_with("_ISSUER")
            || upper.ends_with("_AUTH_TOKEN"))
}

/// Remove every variable [`is_billing_env_name`] matches, and return the names removed.
///
/// The one scrub every spawn site applies to a child that runs under [`Billing::Subscription`]:
/// the delegate launcher, the Codex app-server driver, and both quota probes.
pub fn scrub_billing_env(env: &mut BTreeMap<String, String>) -> Vec<String> {
    let removed: Vec<String> = env
        .keys()
        .filter(|name| is_billing_env_name(name))
        .cloned()
        .collect();
    for name in &removed {
        env.remove(name);
    }
    removed
}

impl Delegate {
    /// Build the child process for one turn.
    ///
    /// `host_env` is the environment agentmux itself was launched with; only the variables named
    /// in the allowlists above are carried into the child.
    /// This is the delegate's CLI as a caller with no run store would run it; a store launches the
    /// same command, and its vendor decides how that runs.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::UnknownAccount`] for an alias the configuration does not define,
    /// [`DelegateError::AccountDirMissing`] for one whose directory is not there,
    /// [`DelegateError::ApiOnlyFieldOnSubscription`] for one that names a key, a token or an
    /// endpoint without opting into API pricing, [`DelegateError::Environment`] for an account that
    /// is empty, reads a secret from a host variable that is not set, or is otherwise unusable, and
    /// [`DelegateError::Argument`] or [`DelegateError::Environment`] for a request environment
    /// entry the configuration does not allow, [`DelegateError::AgySettingsUnreadable`] for an
    /// agy delegate whose own settings file cannot be read, [`DelegateError::AgyHomeUnknown`]
    /// for an isolated agy delegate, which only its run store can launch, and
    /// [`DelegateError::PiIsolated`] for an isolated pi delegate.
    pub fn invocation(
        &self,
        plan: &TurnPlan<'_>,
        host_env: &BTreeMap<String, String>,
        config: &Config,
    ) -> Result<Invocation, DelegateError> {
        let Admitted {
            delegate,
            env,
            billing,
            isolation,
            account_config_dir,
        } = self.admitted(plan.extra_env, plan.billing, None, host_env, config)?;
        delegate.native(
            plan,
            isolation,
            env,
            billing,
            None,
            account_config_dir.as_deref(),
        )
    }

    /// This delegate, held to the machine file's limits, with the environment, the pricing and the
    /// isolation a launch of it starts from: its identity's layers and its request's environment,
    /// `extra_env`, on the pricing `billing` the consultation is pinned to, and nothing its vendor
    /// sets but the key of `provider`, the opencode provider the consultation is pinned to.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Delegate::invocation`] for the account, the limits and the
    /// request's environment, those of [`Delegate::resolve_billing`] for `provider`, and
    /// [`DelegateError::Environment`] when the variable `provider` reads its key from is not set.
    pub(crate) fn admitted(
        &self,
        extra_env: &BTreeMap<String, String>,
        billing: Option<Billing>,
        provider: Option<&NamedProvider>,
        host_env: &BTreeMap<String, String>,
        config: &Config,
    ) -> Result<Admitted, DelegateError> {
        let Identity {
            mut env,
            policy,
            billing,
        } = resolve_identity(
            self.vendor(),
            &self.account,
            config,
            host_env,
            billing,
            provider,
        )?;
        // Held here, the one step every launch a caller asks for goes through, so no turn runs
        // past a limit the owner set, however it was reached; an automatic resume continues a
        // turn that was held here, in the environment built here.
        let delegate = self.held_to_limits(config)?;
        let isolation = delegate.resolved_isolation(config);
        let account_config_dir = match (&policy, self.vendor()) {
            (Some(policy), vendor @ (Vendor::Agy | Vendor::Pi | Vendor::Opencode))
                if isolation.inherits() || vendor == Vendor::Opencode =>
            {
                policy
                    .account
                    .config_dir
                    .as_deref()
                    .map(|dir| account_dir(vendor, policy.alias, dir, host_env))
                    .transpose()?
            }
            _ => None,
        };
        // A dedicated agy home carries the machine login, even when requests may override HOME.
        let login_home =
            (self.vendor() == Vendor::Agy && account_config_dir.is_some()).then(|| {
                ["HOME", "USERPROFILE"].map(|name| {
                    let name = crate::config::canonical_env_name(name);
                    let value = env.get(&name).cloned();
                    (name, value)
                })
            });

        let allowed: Vec<&str> = config
            .launch
            .request_env
            .iter()
            .chain(
                policy
                    .iter()
                    .flat_map(AccountPolicy::allowed_request_env_names),
            )
            .map(String::as_str)
            .collect();
        apply_request_env(&mut env, extra_env, &allowed, billing)?;
        if let Some(login_home) = login_home {
            for (name, value) in login_home {
                if let Some(value) = value {
                    env.insert(name, value);
                } else {
                    env.remove(&name);
                }
            }
        }
        // Under the driver's own name, which only the provider opencode is handed reads, and never
        // the configured one, which opencode's bundled catalog may bind to another provider: that
        // one is removed, since `[launch]` may forward it under a name no scrub knows.
        // Set after the request's names, so the key is the machine's whatever `request_env` lists.
        if let Some(NamedProvider { id, provider }) = provider
            && let Some(name) = &provider.api_key_env
        {
            let key = host_env.get(name).ok_or_else(|| {
                DelegateError::Environment(format!(
                    "the opencode provider `{id}` reads its key from ${name}, which is not set in \
                     the environment agentmux was launched with."
                ))
            })?;
            // The driver redacts the key by finding it in what opencode sends, which these
            // characters, none of which a JSON serializer escapes, and this length make reliable.
            let findable = key.len() >= 16
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._~-".contains(&byte));
            if !findable {
                return Err(DelegateError::Environment(format!(
                    "the opencode provider `{id}` reads its key from ${name}, which holds no key \
                     agentmux can keep out of its records: it needs at least 16 characters, each \
                     a letter, a digit or one of `._~-`."
                )));
            }
            env.remove(name);
            env.insert(opencode::driver::KEY_ENV.to_owned(), key.clone());
        }
        Ok(Admitted {
            delegate,
            env,
            billing,
            isolation,
            account_config_dir,
        })
    }

    /// This delegate's own CLI for `plan` under `isolation`, in `env` as its vendor completes it,
    /// marked as a delegate: the one place each vendor's command is built, for a run store's
    /// launch and for [`Delegate::invocation`] alike.
    ///
    /// `store_root` holds the isolated agy and pi homes.
    /// `account_config_dir` names a dedicated profile when an inheriting agy or pi turn chose one.
    ///
    /// # Errors
    ///
    /// Returns agy's errors: [`DelegateError::AgyHomeUnknown`] for an isolated delegate without a
    /// store, [`DelegateError::Environment`] when its home cannot be made or the user's login
    /// cannot be carried into it, and [`DelegateError::AgySettingsUnreadable`] when its own
    /// settings file cannot be read.
    /// Returns [`DelegateError::PiHomeUnknown`] for an isolated pi delegate without a store.
    pub(crate) fn native(
        &self,
        plan: &TurnPlan<'_>,
        isolation: Isolation,
        mut env: BTreeMap<String, String>,
        billing: Billing,
        store_root: Option<&Path>,
        account_config_dir: Option<&Path>,
    ) -> Result<Invocation, DelegateError> {
        let Self {
            model,
            effort,
            permissions,
            ..
        } = self;
        let effort = effort.as_ref();
        let args = match permissions {
            Permissions::Claude(permissions) => {
                claude_args(model, effort, permissions, plan, isolation)
            }
            Permissions::Codex(permissions) => {
                codex_args(model, effort, *permissions, plan, isolation)
            }
            Permissions::Agy { sandbox } => {
                agy::configure_home(&mut env, isolation, store_root, account_config_dir)?;
                agy::native_args(model, effort, plan, *sandbox, &env)?
            }
            Permissions::Pi { extensions } => {
                pi::configure_home(&mut env, isolation, store_root, account_config_dir)?;
                pi::native_args(isolation, extensions.unwrap_or(false))
            }
            Permissions::Opencode => opencode::native_args(billing, &mut env),
            // The driver starts the agent with the arguments the machine file gives it.
            Permissions::Acp => Vec::new(),
        };
        Ok(Invocation::of_delegate(self.vendor(), args, env, billing))
    }

    /// How a run store launches `invocation`, this delegate's own CLI as [`Delegate::native`]
    /// built it for one turn: its vendor decides.
    ///
    /// `self` is held to the machine file's limits by whoever admitted the turn.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Permission`] for a `codex exec` turn that needs a permission
    /// profile from a codex not verified to honour one, and [`DelegateError::PiUndriven`] or
    /// [`DelegateError::OpencodeUndriven`] for a pi or opencode turn of a store without a driver,
    /// and [`DelegateError::TextOnly`] for one asked with images its launch cannot carry.
    pub(crate) fn prepare(
        &self,
        invocation: Invocation,
        request: &LaunchRequest<'_>,
    ) -> Result<PreparedLaunch, DelegateError> {
        let prepared = match &self.permissions {
            Permissions::Claude(_) => claude::prepare(invocation, request),
            Permissions::Codex(permissions) => {
                codex::prepare(self, *permissions, invocation, request)?
            }
            Permissions::Agy { sandbox } => match request.agy_launch {
                // Over ACP agy 1.5.23 leaves a sandboxed command's working directory read-only and
                // lets its own file tools write `.git`, so a builder runs headless.
                crate::config::AgyLaunch::Acp
                    if *sandbox != SandboxMode::WorkspaceWrite
                        && agy::supports_acp(request.cli_version) =>
                {
                    agy::acp::prepare(self, invocation, request, *sandbox)?
                }
                crate::config::AgyLaunch::Acp | crate::config::AgyLaunch::Headless => {
                    agy::prepare(invocation, request)?
                }
            },
            Permissions::Pi { .. } => pi::prepare(self, invocation, request)?,
            Permissions::Opencode => opencode::prepare(self, invocation, request)?,
            Permissions::Acp => acp::prepare(self, invocation, request)?,
        };
        match prepared.text_only {
            Some(reason) if !request.images.is_empty() => Err(DelegateError::TextOnly {
                vendor: self.vendor(),
                reason,
            }),
            _ => Ok(prepared),
        }
    }
}

/// A delegate admitted for one launch, and what that launch starts from.
pub(crate) struct Admitted {
    /// The delegate, held to the machine file's limits.
    pub(crate) delegate: Delegate,
    /// The environment of its identity and its request, which its vendor completes.
    pub(crate) env: BTreeMap<String, String>,
    /// The pricing it may run on.
    pub(crate) billing: Billing,
    /// The isolation it runs under.
    pub(crate) isolation: Isolation,
    /// The dedicated directory selected by an agy, pi or opencode account.
    pub(crate) account_config_dir: Option<PathBuf>,
}

/// What a run store tells a delegate's vendor about one turn, so the vendor can decide how its
/// CLI runs.
pub(crate) struct LaunchRequest<'a> {
    /// The turn's directory, where a driver's plan is kept.
    pub(crate) turn: &'a TurnDir,
    /// The consultation's directory, which holds every turn's and keeps a pi session.
    pub(crate) run_dir: &'a Path,
    /// The directory the delegate reads the project from.
    pub(crate) cwd: &'a Path,
    /// Directories outside `cwd` the delegate must be able to read, as [`TurnPlan::read_dirs`].
    pub(crate) read_dirs: &'a [PathBuf],
    /// The delegate's own session the turn takes up, when it does.
    pub(crate) from_session: Option<&'a FromSession>,
    /// The session agentmux did not start that the turn begins as a fork of, which only a Codex
    /// turn over the app-server is asked to do.
    pub(crate) native_source: Option<&'a SessionRef>,
    /// The isolation the turn runs under.
    pub(crate) isolation: Isolation,
    /// The CLI's version, as it printed it, or `None` when it could not say.
    pub(crate) cli_version: Option<&'a str>,
    /// Whether a supervisor starts the delegate, and so can hold its input.
    pub(crate) supervisor: bool,
    /// The agentmux executable that drives a delegate's CLI in its place, when the store has one.
    pub(crate) driver: Option<&'a Path>,
    /// Which Antigravity interface to launch.
    pub(crate) agy_launch: crate::config::AgyLaunch,
    /// Whether this Codex turn runs with `codex exec` even with a driver; only Codex reads it.
    pub(crate) codex_exec: bool,
    /// The provider an opencode consultation's first turn pinned, when its model selects one;
    /// only opencode reads it.
    pub(crate) opencode_provider: Option<&'a NamedProvider>,
    /// The agent an ACP consultation is pinned to; only acp reads it.
    pub(crate) acp_agent: Option<&'a Program>,
    /// The MCP servers a Codex turn is given, by the name the machine file gives each.
    pub(crate) mcp_servers: &'a BTreeMap<String, Program>,
    /// The configuration directory an inheriting opencode turn's account names, which it reads in
    /// place of the user's own.
    pub(crate) opencode_config_dir: Option<&'a Path>,
    /// Which of the temporary directories a Codex `workspace_write` delegate would also write
    /// must stay unwritable, decided from the child's own environment.
    pub(crate) codex_temp: codex::CodexTempRoots,
    /// The images kept with the turn's question, which a CLI that takes files gets as arguments.
    pub(crate) images: &'a [KeptImage],
}

/// One turn's launch, as its vendor prepared it.
pub(crate) struct PreparedLaunch {
    /// What to run: the vendor's CLI, or the driver that stands in for it.
    pub(crate) invocation: Invocation,
    /// How the delegate runs, which the store records and every later reader goes by.
    pub(crate) mode: LaunchMode,
    /// The plan the driver that stands in for the CLI runs under, which the store writes into
    /// the turn's directory.
    pub(crate) driver_plan: Option<DriverPlan>,
    /// Why the turn cannot carry the images [kept](crate::attachment) with its question, or
    /// `None` when it hands them over with it.
    ///
    /// Every way to launch a delegate answers this, so none can lose an image without saying so.
    pub(crate) text_only: Option<&'static str>,
}

/// The plan of a driver that stands in for a vendor's CLI, by the driver that reads it.
pub(crate) enum DriverPlan {
    /// `agy-acp`'s.
    Agy(agy::acp::Plan),
    /// `codex-app-server`'s.
    Codex(crate::appserver::DriverPlan),
    /// `pi-rpc`'s.
    Pi(pi::driver::PiPlan),
    /// `opencode-serve`'s.
    Opencode(Box<opencode::driver::OpencodePlan>),
    /// `acp`'s.
    Acp(acp::driver::AcpPlan),
}

impl Delegate {
    /// The environment that decides which identity this delegate runs as.
    ///
    /// The machine's launch layer and the account's own, over the base every child starts from,
    /// and nothing a request adds.
    /// Anything that needs to know what a delegate would authenticate as — the quota probe, the
    /// search for a Codex session's own record — reads it from here, so it cannot disagree with
    /// the launch.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Delegate::invocation`] for the account.
    pub fn identity_env(
        &self,
        host_env: &BTreeMap<String, String>,
        config: &Config,
    ) -> Result<BTreeMap<String, String>, DelegateError> {
        Ok(resolve_identity(self.vendor(), &self.account, config, host_env, None, None)?.env)
    }

    /// The pricing this delegate runs on when a consultation asks for `requested`.
    ///
    /// Decided once, when a consultation starts, and pinned for its follow-ups, so a later turn
    /// cannot run on a pricing the first one was refused.
    /// A run store decides an opencode consultation's from the provider its model selects.
    ///
    /// # Errors
    ///
    /// Returns the account errors documented on [`Delegate::invocation`], and
    /// [`DelegateError::ApiBillingNotPermitted`] when `requested` is [`Billing::Api`] and no
    /// account the machine opted in is in play.
    pub fn resolve_billing(
        &self,
        requested: Option<Billing>,
        host_env: &BTreeMap<String, String>,
        config: &Config,
    ) -> Result<Billing, DelegateError> {
        let identity = resolve_identity(
            self.vendor(),
            &self.account,
            config,
            host_env,
            requested,
            None,
        )?;
        Ok(identity.billing)
    }
}

/// The layers below a request: who the delegate is, and the environment that makes it so.
pub(crate) struct Identity<'c> {
    /// The environment, complete but for the request's own names and the recursion marker.
    pub(crate) env: BTreeMap<String, String>,
    /// The account that was applied, when one was.
    pub(crate) policy: Option<AccountPolicy<'c>>,
    /// The pricing the delegate may run on.
    pub(crate) billing: Billing,
}

/// Resolve the identity a delegate of one vendor runs as, with or without a named account, and
/// on `provider` when it is an opencode delegate whose model selects a configured provider.
///
/// # Errors
///
/// Returns the account errors documented on [`Delegate::invocation`], the pricing errors of
/// [`Delegate::resolve_billing`], [`DelegateError::ApiBillingNotPermitted`] when `requested` is
/// [`Billing::Api`] and `provider` bills nothing, and [`DelegateError::Environment`] when
/// `requested` is [`Billing::Subscription`] and `provider` runs on API pricing.
pub(crate) fn resolve_identity<'c>(
    vendor: Vendor,
    account: &'c AccountChoice,
    config: &'c Config,
    host_env: &BTreeMap<String, String>,
    requested: Option<Billing>,
    provider: Option<&NamedProvider>,
) -> Result<Identity<'c>, DelegateError> {
    let mut env = base_env(host_env);
    // The machine-wide layer, before any account chooses an identity.
    config.launch.apply(&mut env, host_env);
    let policy = AccountPolicy::resolve(vendor, account, config)?;
    let billing = match provider {
        // opencode has no accounts, so the provider stands where one would.
        Some(provider) => provider_billing(provider, requested)?,
        None => apply_account(&mut env, vendor, policy, host_env, requested)?,
    };
    // Whatever the machine's or the account's launch layer forwarded or set, a subscription
    // delegate carries no key and no endpoint override, and neither does a delegate on a
    // provider, whose own key is all it may bill.
    if billing == Billing::Subscription || provider.is_some() {
        let removed = scrub_billing_env(&mut env);
        if !removed.is_empty() {
            tracing::warn!(
                %vendor,
                ?removed,
                "withholding variables that would bill per token, which only an account opted \
                 into `billing = \"api\"` may carry",
            );
        }
    }
    Ok(Identity {
        env,
        policy,
        billing,
    })
}

/// The environment every child starts from: the host's path, home, locale, proxy and CA settings,
/// plus the marks of a non-interactive terminal.
///
/// Built as an allowlist from empty rather than by filtering a denylist.
/// A denylist forgets the variable that was added last week; an allowlist cannot leak a variable
/// nobody thought about.
/// Shared with the quota probes, so a delegate and a probe that must reach the same network
/// cannot quietly diverge in what they are given to reach it with.
#[must_use]
pub(crate) fn base_env(host_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    // Looked up and carried under the platform's own spelling of each name, which is how the
    // captured host environment spells them too.
    let mut env: BTreeMap<String, String> = BASE_ALLOWLIST
        .iter()
        .chain(PLATFORM_ALLOWLIST.iter())
        .map(|key| crate::config::canonical_env_name(key))
        .filter_map(|key| host_env.get(&key).map(|value| (key, value.clone())))
        .collect();
    // A delegate is a non-interactive child with no terminal.
    // Saying so keeps CLIs from emitting cursor control sequences and colour into the file
    // that captures their event stream, and `CI` is the conventional way to ask a tool for
    // its non-interactive behaviour.
    env.insert("TERM".to_owned(), "dumb".to_owned());
    env.insert("NO_COLOR".to_owned(), "1".to_owned());
    env.insert("CI".to_owned(), "1".to_owned());
    env
}

/// The environment variables a vendor reads for its identity, in the order they are documented.
///
/// Withheld when an account alias was chosen.
/// Choosing an alias means "authenticate as this identity", and a key exported in the launching
/// agent's own shell would otherwise win over it silently — the caller would believe it had
/// switched accounts while spending the other one.
pub(crate) fn credential_keys(vendor: Vendor) -> &'static [&'static str] {
    match vendor {
        Vendor::Claude => claude::CREDENTIAL_KEYS,
        Vendor::Codex => codex::CREDENTIAL_KEYS,
        Vendor::Agy => agy::CREDENTIAL_KEYS,
        Vendor::Pi => pi::CREDENTIAL_KEYS,
        // Every `OPENCODE_*` name is removed from an opencode launch, and agentmux knows none that
        // an ACP agent reads.
        Vendor::Opencode | Vendor::Acp => &[],
    }
}

/// The variable that points a vendor's CLI at a login kept elsewhere, for the vendors whose
/// delegate follows the host's own when no account is named.
///
/// Claude's is not followed; [`claude::CREDENTIAL_KEYS`] says why.
fn relocated_login_key(vendor: Vendor) -> Option<&'static str> {
    match vendor {
        Vendor::Codex => Some("CODEX_HOME"),
        Vendor::Pi => Some("PI_CODING_AGENT_DIR"),
        Vendor::Claude | Vendor::Agy | Vendor::Opencode | Vendor::Acp => None,
    }
}

/// Whether a name is one any CLI reads a credential from, which a named account withholds.
#[must_use]
pub fn is_credential_name(name: &str) -> bool {
    Vendor::VARIANTS
        .iter()
        .any(|vendor| credential_keys(*vendor).contains(&name))
}

/// Names of the variables an account's fields map onto, per vendor.
pub(crate) struct CredentialVars {
    /// The configuration directory, and so the login: `CLAUDE_CONFIG_DIR` or `CODEX_HOME`.
    pub(crate) config_dir: &'static str,
    /// The API key.
    ///
    /// Preferred over a stored login by Claude, but not by Codex, which uses the `chatgpt` login
    /// its `auth.json` records even when this is exported.
    pub(crate) api_key: &'static str,
    /// A bearer token, which only the Claude CLI reads.
    pub(crate) auth_token: Option<&'static str>,
    /// The endpoint, whose presence means the vendor's own window is not what is being spent.
    pub(crate) base_url: &'static str,
}

/// The variables a vendor's account fields map onto, or `None` for agy, which reads neither its
/// login nor its configuration directory from a variable an account could set, and for pi,
/// opencode and acp, which have no such fields.
pub(crate) fn credential_vars(vendor: Vendor) -> Option<CredentialVars> {
    match vendor {
        Vendor::Claude => Some(claude::CREDENTIAL_VARS),
        Vendor::Codex => Some(codex::CREDENTIAL_VARS),
        Vendor::Agy | Vendor::Pi | Vendor::Opencode | Vendor::Acp => None,
    }
}

/// The account a launch runs as, and what whoever chose it lets it switch on.
///
/// A project file may say which of the operator's accounts pays, and nothing more.
/// So an account it chose runs isolated, never on API pricing, and with none of the request
/// environment names the machine file lists for it, whatever that file says: each is something
/// the same checkout's instructions could otherwise steer a caller into using.
/// An alias that is the checkout's default counts as its choice even when a caller names it,
/// because a consultation records the default it resolved by name and a follow-up asks for it
/// that way, and because a caller told by the checkout's instructions to name it is the
/// checkout's choice too.
/// This is the one place that rule is decided.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AccountPolicy<'a> {
    /// The alias.
    pub(crate) alias: &'a AccountAlias,
    /// The account the machine file defines under it.
    pub(crate) account: &'a Account,
    /// The file whose default the alias is, or `None` when only the caller named it.
    chosen_by: Option<ChosenBy<'a>>,
}

impl<'a> AccountPolicy<'a> {
    /// The account `choice` resolves to: the one named, else the configured default unless the
    /// CLI's own login was chosen, else none.
    ///
    /// A caller that names no account gets the machine's or the checkout's chosen default,
    /// which is the only thing a project file is allowed to say and therefore the only reason it
    /// exists.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::UnknownAccount`] for an alias the configuration does not define,
    /// and [`DelegateError::Environment`] for an account that is empty.
    pub(crate) fn resolve(
        vendor: Vendor,
        choice: &'a AccountChoice,
        config: &'a Config,
    ) -> Result<Option<Self>, DelegateError> {
        let default = config.default_account(vendor);
        let (alias, chosen_by) = match choice {
            AccountChoice::CliLogin => return Ok(None),
            AccountChoice::Named(alias) => (
                alias,
                default
                    .filter(|default| default.alias == alias)
                    .map(|default| default.chosen_by),
            ),
            AccountChoice::Default => match default {
                Some(default) => (default.alias, Some(default.chosen_by)),
                None => return Ok(None),
            },
        };
        let account =
            config
                .account(vendor, alias)
                .ok_or_else(|| DelegateError::UnknownAccount {
                    vendor,
                    alias: alias.clone(),
                    configured: config.account_aliases(vendor),
                    config_path: config.source.clone(),
                    // The file that made the choice, so an unresolvable default sends the reader
                    // to that file rather than to their own tool call.
                    selected_by: chosen_by
                        .and_then(ChosenBy::path)
                        .map(std::path::Path::to_path_buf),
                })?;
        if account.is_empty() {
            return Err(DelegateError::Environment(format!(
                "the {vendor} account `{alias}` is configured but empty. Give it a `config_dir`, \
                 an `api_key`, an `api_key_env` or a `base_url`."
            )));
        }
        Ok(Some(Self {
            alias,
            account,
            chosen_by,
        }))
    }

    /// Whether a checkout's file chose the account.
    fn is_project_selected(&self) -> bool {
        matches!(self.chosen_by, Some(ChosenBy::Project(_)))
    }

    /// Whether the machine file opted the account into API pricing, and nothing withdrew it.
    fn allows_api_billing(&self) -> bool {
        !self.is_project_selected() && self.account.billing == Some(Billing::Api)
    }

    /// The environment names the account lets a request set, beyond the machine's own.
    fn allowed_request_env_names(&self) -> &'a [String] {
        if self.is_project_selected() {
            &[]
        } else {
            &self.account.launch.request_env
        }
    }
}

/// Put one account's credentials into the child environment.
///
/// With no alias the CLI uses its default configuration, which is what a machine with a single
/// account of that vendor needs; only the host's pointer to a relocated Codex login is
/// forwarded, because no account has opted into API pricing and a key would outrank that login.
/// Returns the pricing the delegate runs on.
fn apply_account(
    env: &mut BTreeMap<String, String>,
    vendor: Vendor,
    policy: Option<AccountPolicy<'_>>,
    host_env: &BTreeMap<String, String>,
    requested: Option<Billing>,
) -> Result<Billing, DelegateError> {
    let Some(policy) = policy else {
        if requested == Some(Billing::Api) {
            return Err(DelegateError::ApiBillingNotPermitted {
                why: format!(
                    "no {vendor} account is named, and only an account can opt into API pricing"
                ),
            });
        }
        if let Some(key) = relocated_login_key(vendor)
            && let Some(value) = host_env.get(key)
        {
            env.insert(key.to_owned(), value.clone());
        }
        return Ok(Billing::Subscription);
    };
    let AccountPolicy { alias, account, .. } = policy;
    // Withholding is the other half of the forwarding above, not an absence.
    // The machine's `[launch]` layer runs before this and may forward the host's own key; left
    // in place it would outrank the account's login and the caller would believe it had switched
    // accounts while spending the other one.
    for key in credential_keys(vendor) {
        env.remove(*key);
    }

    // The opt-in is the machine file's, for this account, and a checkout that selected the
    // account does not carry it along: a file that arrives with a clone may say which account
    // pays, never that it pays per token.
    // A caller may ask for less than the account allows, never for more.
    let account_opts_into_api = account.billing == Some(Billing::Api);
    let billing = match (requested, policy.allows_api_billing()) {
        (Some(Billing::Api) | None, true) => Billing::Api,
        (Some(Billing::Api), false) => {
            return Err(DelegateError::ApiBillingNotPermitted {
                why: if account_opts_into_api {
                    format!(
                        "the {vendor} account `{alias}` was selected by a checkout's \
                         agentmux.toml, which never runs on API pricing"
                    )
                } else {
                    format!(
                        "the {vendor} account `{alias}` does not set `billing = \"api\"` in the \
                         machine's agentmux.toml"
                    )
                },
            });
        }
        (Some(Billing::Subscription), _) | (None, false) => Billing::Subscription,
    };
    if billing == Billing::Subscription
        && let Some(field) = account.api_only_field()
    {
        return Err(DelegateError::ApiOnlyFieldOnSubscription {
            vendor,
            alias: alias.clone(),
            field,
            why: if requested == Some(Billing::Subscription) && account_opts_into_api {
                "the consultation asked for subscription pricing"
            } else if account_opts_into_api {
                "a checkout's agentmux.toml selected the account, and that never runs on API \
                 pricing"
            } else {
                r#"the account does not set `billing = "api"` in the machine's agentmux.toml"#
            },
        });
    }

    apply_credentials(env, vendor, alias, account, host_env)?;
    account.launch.apply(env, host_env);
    Ok(billing)
}

/// The pricing an opencode consultation on `provider` runs on when it asks for `requested`.
///
/// The machine file holds every provider that reaches a host other than loopback, or reads a key,
/// to `billing = "api"`, and every other to none, so the provider decides and a caller may only
/// agree.
fn provider_billing(
    NamedProvider { id, provider }: &NamedProvider,
    requested: Option<Billing>,
) -> Result<Billing, DelegateError> {
    let billing = provider.billing.unwrap_or_default();
    match (requested, billing) {
        (Some(Billing::Api), Billing::Subscription) => Err(DelegateError::ApiBillingNotPermitted {
            why: format!(
                "the opencode provider `{id}` is keyless on loopback, which bills nothing"
            ),
        }),
        (Some(Billing::Subscription), Billing::Api) => Err(DelegateError::Environment(format!(
            "the opencode provider `{id}` runs on API pricing, because it reaches a host other \
             than loopback or reads a key, but this consultation asked for subscription pricing. \
             Leave `billing` unset, or ask for a model of a provider that bills nothing."
        ))),
        _ => Ok(billing),
    }
}

/// The configuration directory an account names, `dir` with a leading `~` expanded against the
/// host's home.
///
/// Checked here rather than left to the CLI: each happily creates a fresh configuration
/// directory, and Claude and Codex then report "Not logged in", which sends the caller looking at
/// their credentials instead of at the path that was wrong.
/// It must be absolute too, as a `~/` under a relative home is not: the CLI runs in the
/// consultation's working directory, where a relative path names another directory.
///
/// # Errors
///
/// Returns [`DelegateError::AccountDirMissing`] when it is not an absolute directory.
fn account_dir(
    vendor: Vendor,
    alias: &AccountAlias,
    dir: &Path,
    host_env: &BTreeMap<String, String>,
) -> Result<PathBuf, DelegateError> {
    let home = crate::config::home_dir(host_env);
    let resolved = crate::config::expand_tilde(dir, home.as_deref());
    if resolved.is_absolute() && resolved.is_dir() {
        if vendor == Vendor::Agy {
            return resolved
                .canonicalize()
                .map(crate::run::plain)
                .map_err(|error| {
                    DelegateError::Environment(format!(
                        "cannot resolve agy's account directory {}: {error}",
                        resolved.display()
                    ))
                });
        }
        Ok(resolved)
    } else {
        Err(DelegateError::AccountDirMissing {
            vendor,
            alias: alias.clone(),
            path: resolved,
        })
    }
}

/// Map one account's fields onto the variables its CLI reads.
fn apply_credentials(
    env: &mut BTreeMap<String, String>,
    vendor: Vendor,
    alias: &AccountAlias,
    account: &Account,
    host_env: &BTreeMap<String, String>,
) -> Result<(), DelegateError> {
    // agy, pi and opencode apply profile directories when preparing the vendor launch.
    let Some(vars) = credential_vars(vendor) else {
        return Ok(());
    };
    if let Some(dir) = &account.config_dir {
        let resolved = account_dir(vendor, alias, dir, host_env)?;
        env.insert(
            vars.config_dir.to_owned(),
            resolved.to_string_lossy().into_owned(),
        );
    }

    if let Some(key) = secret_value(
        account.api_key.as_ref(),
        account.api_key_env.as_deref(),
        host_env,
        vendor,
        alias,
        "api_key",
    )? {
        env.insert(vars.api_key.to_owned(), key);
    }

    if let Some(token) = secret_value(
        account.auth_token.as_ref(),
        account.auth_token_env.as_deref(),
        host_env,
        vendor,
        alias,
        "auth_token",
    )? {
        let Some(name) = vars.auth_token else {
            return Err(DelegateError::Environment(format!(
                "the {vendor} account `{alias}` sets an auth token, which only the claude CLI \
                 reads. Use `api_key` or `api_key_env` instead."
            )));
        };
        env.insert(name.to_owned(), token);
    }

    if let Some(base) = &account.base_url {
        env.insert(vars.base_url.to_owned(), base.clone());
    }
    Ok(())
}

/// Apply the environment the caller asked for on this one consultation.
///
/// Accepts only names the machine's configuration lists under `request_env`, and nothing by
/// default.
/// The caller here is frequently another model acting on text it was given.
/// A request that could set `ANTHROPIC_BASE_URL` could send the account's credentials somewhere
/// else; one that could set `PATH` could run a program of its choosing with them; one that could
/// set `NODE_OPTIONS` or `LD_PRELOAD` could run code inside the CLI before it reads a single
/// setting.
/// No list of names to refuse stays complete against that, so the operator lists the names to
/// accept instead, in a file no request can reach.
///
/// Under [`Billing::Subscription`] a name that would bill per token is refused whatever the
/// allowlist says, so the machine file's account-level opt-in stays the only way onto API
/// pricing.
fn apply_request_env(
    env: &mut BTreeMap<String, String>,
    requested: &BTreeMap<String, String>,
    allowed: &[&str],
    billing: Billing,
) -> Result<(), DelegateError> {
    for (name, value) in requested {
        crate::config::check_env_name(name).map_err(|reason| DelegateError::Argument {
            field: "env",
            reason,
            value: name.clone(),
        })?;
        if value.contains('\0') {
            return Err(DelegateError::Argument {
                field: "env",
                reason: "has a value containing a NUL byte, which no environment can carry",
                value: name.clone(),
            });
        }
        if billing == Billing::Subscription && is_billing_env_name(name) {
            return Err(DelegateError::Environment(format!(
                "`{name}` cannot be set per request: it would run the delegate on API pricing or \
                 against another endpoint, which agentmux does only for an account the machine's \
                 agentmux.toml marks `billing = \"api\"`."
            )));
        }
        // Spelled the way the platform reads it, like every name in the allowlist, so `path`
        // cannot slip past an allowlist that says `PATH` is not on it where the two are one
        // variable.
        let canonical = crate::config::canonical_env_name(name);
        if !allowed.contains(&canonical.as_str()) {
            return Err(DelegateError::Environment(format!(
                "`{name}` cannot be set per request: a request may only set the names \
                 agentmux.toml lists under `request_env`{}. Standing settings belong in an \
                 account or in `[launch]`, which no request can reach.",
                if allowed.is_empty() {
                    ", and this machine lists none".to_owned()
                } else {
                    format!(" ({})", allowed.join(", "))
                }
            )));
        }
        env.insert(canonical, value.clone());
    }
    Ok(())
}

/// Resolve a credential written into the file, or named as a host variable.
fn secret_value(
    literal: Option<&Secret>,
    from_env: Option<&str>,
    host_env: &BTreeMap<String, String>,
    vendor: Vendor,
    alias: &AccountAlias,
    field: &'static str,
) -> Result<Option<String>, DelegateError> {
    if let Some(name) = from_env {
        let value = host_env.get(name).ok_or_else(|| {
            DelegateError::Environment(format!(
                "the {vendor} account `{alias}` reads {field} from ${name}, which is not set in \
                 the environment agentmux was launched with."
            ))
        })?;
        return Ok(Some(value.clone()));
    }
    Ok(literal.map(|secret| secret.expose().to_owned()))
}

/// The `major.minor.patch` release a `--version` line names, as `codex-cli 0.163.0` and
/// `2.1.277 (Claude Code)` do, or a bare release such as Claude's stream reports.
pub(crate) fn release_of(version: &str) -> Option<(u64, u64, u64)> {
    let number = version
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = number.split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u64>().ok()
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;
    use serde_json::json;
    use strum::VariantArray as _;

    use super::{
        AccountAlias, AccountChoice, CodexPermissions, Delegate, Isolation, ModelId, Permissions,
        SandboxMode, Vendor,
    };

    /// The roster derived from the permissions keeps every vendor's name, in its order, as records
    /// and requests spell it.
    #[gtest]
    fn every_vendor_keeps_its_name() -> Result<()> {
        let names: Vec<serde_json::Value> = Vendor::VARIANTS
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<_, _>>()
            .or_fail()?;
        assert_that!(
            names,
            elements_are![
                eq(&json!("claude")),
                eq(&json!("codex")),
                eq(&json!("agy")),
                eq(&json!("pi")),
                eq(&json!("opencode")),
                eq(&json!("acp"))
            ]
        );
        assert_that!(
            serde_json::from_value::<Vendor>(json!("agy")).or_fail()?,
            eq(Vendor::Agy)
        );
        // `--delegate` and `--deny` take Claude by its harness's name too.
        #[cfg(feature = "clap")]
        {
            use clap::ValueEnum as _;
            assert_that!(
                Vendor::from_str("claude-code", false),
                ok(eq(&Vendor::Claude))
            );
        }
        Ok(())
    }

    /// A delegate is written with its vendor and its permissions beside the fields every vendor
    /// shares, under the keys a record has always had.
    #[gtest]
    fn a_delegate_is_written_flat() -> Result<()> {
        let codex = Delegate {
            model: ModelId::parse("sol").or_fail()?,
            effort: None,
            account: AccountChoice::CliLogin,
            isolation: Some(Isolation::Isolated),
            permissions: Permissions::Codex(CodexPermissions {
                sandbox: Some(SandboxMode::ReadOnly),
                network_access: Some(false),
            }),
        };
        assert_that!(
            serde_json::to_value(&codex).or_fail()?,
            eq(&json!({
                "vendor": "codex",
                "model": "sol",
                "sandbox": "read_only",
                "network_access": false,
                "account": {"kind": "cli_login"},
                "isolation": "isolated",
            }))
        );
        let agy = Delegate {
            model: ModelId::parse("gemini-3.8-flash-low").or_fail()?,
            effort: None,
            account: AccountChoice::Named(AccountAlias::parse("personal").or_fail()?),
            isolation: None,
            permissions: Permissions::Agy {
                sandbox: SandboxMode::ReadOnly,
            },
        };
        assert_that!(
            serde_json::to_value(&agy).or_fail()?,
            eq(&json!({
                "vendor": "agy",
                "model": "gemini-3.8-flash-low",
                "sandbox": "read_only",
                "account": "personal",
            }))
        );
        Ok(())
    }
}
