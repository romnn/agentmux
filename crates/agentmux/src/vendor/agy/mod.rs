//! Google's Antigravity CLI, `agy`: the permission policy each sandbox mode pins, the home an
//! isolated one runs in, and the arguments and input it runs with.

pub mod acp;
mod headless;
#[doc(hidden)]
pub(crate) mod models;
pub mod quota;

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::accounting::{ReadSpend, Scope, Tokens};
use crate::delegate::{DelegateError, Isolation, SandboxMode, TurnPlan};
use crate::transcript::Usage;

pub use headless::fold;
pub(crate) use headless::{agy_input, native_args, prepare, questions};

pub(crate) fn fold_turn(index: u32, question: &str, events: &str) -> crate::stream::Fold {
    if crate::stream::complete_lines(events)
        .next()
        .is_some_and(|line| line.starts_with(r#"{"agy_acp":"#))
    {
        acp::fold(index, question, events)
    } else {
        fold::fold(index, question, events)
    }
}

/// The home every isolated agy delegate of a run store runs in, under the store's root, which
/// keeps their conversations for as long as the store is kept.
///
/// One for the store, because agy has one login.
/// The store owns it: nothing but agy writes there, and nothing else should.
const HOME_IN_STORE: &str = "agy-home";

pub(crate) fn supports_acp(version: Option<&str>) -> bool {
    let parse = |version: &str| {
        let (major, rest) = version.trim().split_once('.')?;
        let (minor, patch) = rest.split_once('.')?;
        Some((
            major.parse::<u32>().ok()?,
            minor.parse::<u32>().ok()?,
            patch.parse::<u32>().ok()?,
        ))
    };
    // 1.5.15 keeps a prompt open while its non-daemon background work can still wake it.
    version
        .and_then(parse)
        .is_some_and(|version| version >= (1, 5, 15))
}

/// Translate a quota deadline Antigravity recorded for an exhausted turn.
pub(crate) fn quota_reset_at(
    detail: &str,
    reported_at: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let field = |key| {
        detail
            .split_once(key)?
            .1
            .trim_start_matches(['"', ':', ' ', '\t'])
            .split(['"', ',', '}', ']', ' ', '\n'])
            .next()
    };
    if let Some(reset) = field("quotaResetTimeStamp")
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
    {
        return Some(reset.to_utc());
    }
    let duration = ["quotaResetDelay", "retryDelay"]
        .into_iter()
        .find_map(|key| humantime::parse_duration(field(key)?).ok())
        .or_else(|| {
            let sentence = detail.rsplit_once("Resets in ")?.1.split('.').next()?;
            fold::resets_in(&format!("Resets in {sentence}"))
        })?;
    reported_at.checked_add_signed(chrono::TimeDelta::from_std(duration).ok()?)
}

/// Prepare the chosen agy home with the machine's login.
///
/// # Errors
///
/// Returns [`DelegateError::AgyHomeUnknown`] without a store for an isolated delegate, or
/// [`DelegateError::Environment`] when the home cannot be made or the login cannot be copied.
pub(crate) fn configure_home(
    env: &mut BTreeMap<String, String>,
    isolation: Isolation,
    store_root: Option<&Path>,
    account_home: Option<&Path>,
) -> Result<(), DelegateError> {
    if let Some(home) = profile_home(isolation, store_root, account_home)? {
        let own_config = config_dir(env);
        std::fs::create_dir_all(&home).map_err(|err| {
            DelegateError::Environment(format!(
                "cannot create the agy delegate's home {}: {err}",
                home.display()
            ))
        })?;
        // Without a home of the user's there is no login to follow, so the copy is left alone.
        let target_config = config_dir_in(&home);
        if let Some(own_config) = own_config.filter(|own| *own != target_config) {
            carry_login(&own_config, &target_config)?;
        }
        for name in ["HOME", "USERPROFILE"] {
            env.insert(
                crate::config::canonical_env_name(name),
                home.to_string_lossy().into_owned(),
            );
        }
    }
    Ok(())
}

/// The file in agy's configuration directory that holds its login where agy keeps it in the home,
/// as on macOS; on Linux the login is in the keyring and there is no such file.
const LOGIN_FILE: &str = "antigravity-oauth-token";

/// Make the isolated home's login the user's own: copy the login file from agy's configuration
/// directory in the user's home, `own_config`, to the isolated one, `isolated_config`, or remove
/// the isolated copy when the user's home holds none.
///
/// The user's home owns the login, so an isolated delegate needs no sign-in of its own and runs on
/// the account an inheriting one would; see ADR 0048.
/// The copy is written whole and then renamed into place, on Unix readable by the user alone.
///
/// # Errors
///
/// Returns [`DelegateError::Environment`] when the login cannot be read, copied or removed.
fn carry_login(own_config: &Path, isolated_config: &Path) -> Result<(), DelegateError> {
    let failed = |what: &str, path: &Path, err: std::io::Error| {
        DelegateError::Environment(format!(
            "cannot {what} agy's login for an isolated delegate, {}: {err}",
            path.display()
        ))
    };
    let source = own_config.join(LOGIN_FILE);
    let target = isolated_config.join(LOGIN_FILE);
    let login = match std::fs::read(&source) {
        Ok(login) => login,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return match std::fs::remove_file(&target) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    Err(failed("remove", &target, err))
                }
                _ => Ok(()),
            };
        }
        Err(err) => return Err(failed("read", &source, err)),
    };
    std::fs::create_dir_all(isolated_config).map_err(|err| failed("copy", isolated_config, err))?;
    let mut copy = tempfile::NamedTempFile::new_in(isolated_config)
        .map_err(|err| failed("copy", isolated_config, err))?;
    std::io::Write::write_all(&mut copy, &login).map_err(|err| failed("copy", &target, err))?;
    copy.persist(&target)
        .map_err(|err| failed("copy", &target, err.error))?;
    Ok(())
}

/// What an agy turn's report says it spent, whichever release wrote it.
///
/// Its tokens are its conversation's running total, which `--conversation` carries on from, and
/// count the cached prompt tokens beside its `input_tokens`.
/// It reports no price, so a price it did report would be in a scope nothing documents.
pub(crate) fn read_spend(usage: &Usage) -> ReadSpend {
    ReadSpend {
        tokens: Tokens::cache_beside_input(usage),
        tokens_cover: Scope::Session,
        price_covers: None,
    }
}

/// Credential variables agy reads, of which there are none: its login is in the operating
/// system's keyring, or on macOS in its home, and every variable it authenticates with otherwise is a
/// [billing name](crate::delegate::is_billing_env_name).
pub(crate) const CREDENTIAL_KEYS: &[&str] = &[];

/// Whether `upper`, a name in upper case, puts agy on another pricing or backend, beyond what
/// [`crate::delegate::is_billing_env_name`] catches for every vendor.
///
/// These are agy's gateway, which routes it to another backend with headers and a key of its own,
/// the switch onto another of its logins, and the switch onto Google Cloud's application default
/// credentials with the file they are read from; named by its binary and its documentation.
pub(crate) fn is_billing_env_name(upper: &str) -> bool {
    [
        "AGY_ACCOUNT",
        "AGY_ADC_AUTH",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "AGY_LLM_GATEWAY_URL",
        "AGY_LLM_GATEWAY_MODELS",
        "AGY_LLM_GATEWAY_API_KEY",
        "AGY_LLM_GATEWAY_HEADERS",
    ]
    .contains(&upper)
}

/// agy's configuration directory, which it always keeps at `~/.gemini/antigravity-cli`: it has no
/// variable that moves it.
pub(crate) fn config_dir(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    Some(config_dir_in(&crate::config::home_dir(env)?))
}

/// agy's configuration directory in `home`.
fn config_dir_in(home: &Path) -> PathBuf {
    home.join(".gemini").join("antigravity-cli")
}

/// What an agy delegate may never do, as rules of agy's own: call an MCP tool, drive a browser or
/// download a file.
const AGY_ALWAYS_DENIED: [&str; 3] = ["mcp(*)", "execute_url(*)", "download_url(*)"];

/// The rule that lets a delegate read any file, in every mode; see [`agy_settings`].
const READ_ANYWHERE: &str = "read_file(*)";

/// The actions whose `ask` rules a delegate with full access is given as `deny` rules, which
/// refuse just what the `ask` rule asked about there; see [`agy_settings`].
const REFUSED_RATHER_THAN_ASKED: [&str; 2] = ["write_file(", "command("];

/// The settings every agy launch overrides under `sandbox`, as the one JSON object `--settings`
/// takes.
///
/// Every mode sets `useG1Credits: false`, which keeps a model whose quota is used up from going on
/// at the price of the account's AI credits, which a subscription consultation must not spend,
/// and denies [`AGY_ALWAYS_DENIED`].
/// A deny rule wins over any rule allowing the same call.
///
/// - [`SandboxMode::ReadOnly`]: `agentMode: ""`, agy's default execution mode, under which agy's
///   terminal sandbox on Linux mounts the working directory and the home read-only, while on
///   macOS, Seatbelt, it still lets a command write `/tmp` and `$TMPDIR`; and
///   `toolPermission: "proceed-in-sandbox"`, which runs every command in that sandbox and asks, so
///   denies, before one leaves it; native file writes are denied. A command whose write the
///   sandbox blocks fails there rather than being denied, so the turn goes on, as a Codex
///   reviewer's does.
/// - [`SandboxMode::WorkspaceWrite`]: `agentMode: "accept-edits"`, under which the sandbox mounts
///   the working directory writable, also with `proceed-in-sandbox`.
///   `auto` mounts it writable too, but lets a reviewing model approve leaving the sandbox.
/// - [`SandboxMode::DangerFullAccess`]: `agentMode: ""` and `toolPermission: "request-review"`
///   with every command allowed, and `enableTerminalSandbox: false`, without which a user's
///   saved setting would still run commands in a sandbox that mounts the working directory
///   read-only.
///
/// Neither sandboxed mode allows `command(*)`: where the sandbox cannot start,
/// `proceed-in-sandbox` falls back to a review that headless agy denies, and an allow rule would
/// approve the command outside the sandbox instead. So there every command is refused, as a
/// read-only delegate's commands were once denied; a builder is refused before it starts
/// (`RunError::AgySandboxUnavailable`).
/// Both write modes allow native file writes inside the working directory and deny them in its
/// `.git`. `allowNonWorkspaceAccess` is `false` but under `danger_full_access`, which lifts every
/// limit, so the user's settings cannot let agy's own file tools write outside it.
///
/// `--settings` replaces the user's whole `permissions` object rather than merging its lists, so
/// the user's own `deny` and `ask` rules are carried over beside these, their relative file paths
/// made absolute ([`absolute_rule`]), which the sandbox needs; a read-only delegate whose working
/// directory a rule cannot name keeps them as written.
/// Their `allow` rules are not, since those only widen what a delegate may do.
/// Under [`SandboxMode::DangerFullAccess`], their `ask` rules for native writes and commands
/// ([`REFUSED_RATHER_THAN_ASKED`]) are carried as `deny` rules: headless agy cannot ask, so it
/// ends the turn on a call an `ask` rule holds, while a call a `deny` rule refuses comes back to
/// the model as a failed tool call and the turn goes on.
/// Elsewhere `ask` rules stay `ask` rules, because there a `deny` rule can refuse more than its
/// `ask` rule asked about: agy's terminal sandbox mounts a path a `deny` file rule names read-only, which
/// would keep a sandboxed `cargo build` from writing `target/`, and a `read_file` deny also
/// refuses agy's own writes to the path.
/// Every mode allows reading any file (`read_file(*)`), as a Codex delegate reads the whole disk:
/// headless agy ends its turn on a call it would have to ask about, so a read outside the working
/// directory, which agy asks about by default, would end the consultation's work there.
/// A fetch asks, at agy's own default, which headless agy denies.
fn agy_settings(
    sandbox: SandboxMode,
    plan: &TurnPlan<'_>,
    user_rules: &AgyPermissionRules,
) -> Result<String, DelegateError> {
    // A read-only delegate names its working directory only to make a user's relative rule
    // absolute, so one a rule cannot name keeps that rule as written rather than refusing it.
    let named = rule_path(plan.cwd).ok();
    let (agent_mode, tool_permission, allow, denied) = match sandbox {
        SandboxMode::ReadOnly => (
            "",
            "proceed-in-sandbox",
            vec![READ_ANYWHERE.to_owned()],
            "write_file(*)".to_owned(),
        ),
        SandboxMode::WorkspaceWrite => {
            let cwd = rule_path(plan.cwd)?;
            (
                "accept-edits",
                "proceed-in-sandbox",
                vec![READ_ANYWHERE.to_owned(), format!("write_file({cwd}/)")],
                format!("write_file({cwd}/.git/)"),
            )
        }
        SandboxMode::DangerFullAccess => {
            let cwd = rule_path(plan.cwd)?;
            (
                "",
                "request-review",
                vec![
                    READ_ANYWHERE.to_owned(),
                    format!("write_file({cwd}/)"),
                    "command(*)".to_owned(),
                ],
                format!("write_file({cwd}/.git/)"),
            )
        }
    };
    let resolve = |rule: &String| match named {
        Some(cwd) => absolute_rule(rule, cwd),
        None => Some(rule.clone()),
    };
    let (refused, ask): (Vec<String>, Vec<String>) =
        user_rules.ask.iter().filter_map(resolve).partition(|rule| {
            sandbox == SandboxMode::DangerFullAccess
                && REFUSED_RATHER_THAN_ASKED
                    .iter()
                    .any(|action| rule.starts_with(action))
        });
    let deny: Vec<String> = AGY_ALWAYS_DENIED
        .into_iter()
        .map(str::to_owned)
        .chain([denied])
        .chain(user_rules.deny.iter().filter_map(resolve))
        .chain(refused)
        .collect();
    let mut settings = serde_json::json!({
        "agentMode": agent_mode,
        "toolPermission": tool_permission,
        "permissions": {"allow": allow, "deny": deny, "ask": ask},
        "useG1Credits": false,
    });
    if let Some(settings) = settings.as_object_mut()
        && sandbox != SandboxMode::ReadOnly
    {
        settings.insert(
            "allowNonWorkspaceAccess".to_owned(),
            (sandbox == SandboxMode::DangerFullAccess).into(),
        );
        if sandbox == SandboxMode::DangerFullAccess {
            settings.insert("enableTerminalSandbox".to_owned(), false.into());
        }
    }
    Ok(settings.to_string())
}

/// `rule` with a relative `read_file` or `write_file` path made absolute below `cwd`, or `None`
/// for one that resolves outside `cwd`.
///
/// agy's terminal sandbox refuses to build its profile from a path that is not absolute ("non-absolute
/// file path"), which leaves every command unable to run; elsewhere agy resolves a relative one
/// against a workspace root, and a delegate that may write has `cwd` as its only one, so the
/// meaning is kept. One that resolves outside the root matches nothing there, so dropping it keeps
/// that meaning too.
/// An absolute path, a `file://` URI, which agy decodes by rules of its own, and `*` are kept as
/// written; agy's rules spell paths with `/`, so one starting with it is absolute on Windows too.
fn absolute_rule(rule: &str, cwd: &str) -> Option<String> {
    let target = ["read_file(", "write_file("]
        .into_iter()
        .find_map(|action| Some((action, rule.strip_prefix(action)?.strip_suffix(')')?)));
    let Some((action, path)) = target.filter(|&(_, path)| {
        path != "*"
            && !path.starts_with("file://")
            && !path.starts_with('/')
            && !Path::new(path).is_absolute()
    }) else {
        return Some(rule.to_owned());
    };
    let mut resolved = PathBuf::new();
    for component in Path::new(cwd).join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    let rest: Vec<_> = resolved
        .strip_prefix(cwd)
        .ok()?
        .iter()
        .map(|part| part.to_string_lossy())
        .collect();
    let directory = if path.ends_with('/') && !rest.is_empty() {
        "/"
    } else {
        ""
    };
    Some(format!("{action}{cwd}/{}{directory})", rest.join("/")))
}

/// `path` as an agy permission rule names it, without a trailing `/`.
///
/// # Errors
///
/// Returns [`DelegateError::AgyPathUnnameable`] for a path that is relative, which agy would read
/// below its workspace root rather than below the directory it was launched in, that holds a
/// character agy's rule syntax gives a meaning, or that is not UTF-8.
fn rule_path(path: &Path) -> Result<&str, DelegateError> {
    path.to_str()
        .filter(|text| path.is_absolute() && !text.contains(['(', ')', '*']))
        .map(|text| text.trim_end_matches('/'))
        .ok_or_else(|| DelegateError::AgyPathUnnameable {
            path: path.to_path_buf(),
        })
}

/// The part of agy's own `settings.json` that `--settings` would otherwise drop.
#[derive(Debug, Default, Deserialize)]
struct AgySettingsFile {
    #[serde(default)]
    permissions: AgyPermissionRules,
}

/// The user's own `deny` and `ask` rules, verbatim.
#[derive(Debug, Default, Deserialize)]
struct AgyPermissionRules {
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
}

/// Read the user's own agy rules from the settings file agy reads in `env`, which holds none when
/// it is missing.
fn agy_user_rules(env: &BTreeMap<String, String>) -> Result<AgyPermissionRules, DelegateError> {
    let Some(path) = config_dir(env).map(|dir| dir.join("settings.json")) else {
        return Ok(AgyPermissionRules::default());
    };
    let unreadable = |reason: String| DelegateError::AgySettingsUnreadable {
        path: path.clone(),
        reason,
    };
    let settings = read_settings(&path).map_err(|err| unreadable(err.to_string()))?;
    serde_json::from_value::<AgySettingsFile>(serde_json::Value::Object(settings))
        .map(|settings| settings.permissions)
        .map_err(|err| unreadable(err.to_string()))
}

fn read_settings(path: &Path) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::Map::new()),
        Err(err) => return Err(err),
    };
    // agy reads a file saved with a byte-order mark, which JSON itself does not allow.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).map_err(std::io::Error::other)
}

/// Where agy would look for its settings and conversations, without preparing the home.
///
/// # Errors
///
/// Returns [`DelegateError::AgyHomeUnknown`] for an isolated delegate without a store.
pub(crate) fn planned_config_dir(
    env: &BTreeMap<String, String>,
    isolation: Isolation,
    store_root: Option<&Path>,
    account_home: Option<&Path>,
) -> Result<Option<PathBuf>, DelegateError> {
    Ok(profile_home(isolation, store_root, account_home)?
        .as_deref()
        .map(config_dir_in)
        .or_else(|| config_dir(env)))
}

/// The home chosen by agentmux, if a dedicated or isolated profile applies.
fn profile_home(
    isolation: Isolation,
    store_root: Option<&Path>,
    account_home: Option<&Path>,
) -> Result<Option<PathBuf>, DelegateError> {
    if isolation.inherits() {
        return Ok(account_home.map(Path::to_path_buf));
    }
    let root = store_root.ok_or(DelegateError::AgyHomeUnknown)?;
    Ok(Some(root.join(HOME_IN_STORE)))
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{quota_reset_at, supports_acp};

    #[gtest]
    fn acp_requires_prompt_settlement_with_background_work() {
        assert_that!(supports_acp(Some("1.5.14")), eq(false));
        assert_that!(supports_acp(Some("1.5.15")), eq(true));
        assert_that!(supports_acp(Some("1.6.0")), eq(true));
        assert_that!(supports_acp(None), eq(false));
    }

    #[gtest]
    fn an_explicit_quota_reset_wins_over_the_relative_delay() -> Result<()> {
        let reported_at = "2026-12-03T08:00:00Z".parse().or_fail()?;
        let reset_at = "2026-12-03T10:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .or_fail()?;
        assert_that!(
            quota_reset_at(
                r#"metadata:{"quotaResetTimeStamp":"2026-12-03T10:00:00Z","quotaResetDelay":"3h"}"#,
                reported_at,
            ),
            some(eq(reset_at))
        );
        assert_that!(
            quota_reset_at(
                "Error 429, Message: Resets in 2h., Status: RESOURCE_EXHAUSTED",
                reported_at
            ),
            none()
        );
        assert_that!(
            quota_reset_at(
                "Error 429, Message: Resets in 2h0m1s., Status: RESOURCE_EXHAUSTED",
                reported_at
            ),
            some(eq(reset_at + chrono::TimeDelta::seconds(1)))
        );
        Ok(())
    }
}
