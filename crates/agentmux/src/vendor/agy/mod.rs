//! Google's Antigravity CLI, `agy`: the permission policy each sandbox mode pins, the home an
//! isolated one runs in, and the arguments and input it runs with.

pub mod fold;
pub mod quota;

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::accounting::{ReadSpend, Scope, Tokens};
use crate::delegate::{
    DelegateError, Effort, Invocation, Isolation, ModelId, PreparedLaunch, SandboxMode, TurnPlan,
};
use crate::run::LaunchMode;
use crate::transcript::Usage;

/// The home every isolated agy delegate of a run store runs in, under the store's root, which
/// keeps their conversations for as long as the store is kept.
///
/// One for the store, because agy has one login, which its keyring holds.
/// The store owns it: nothing but agy writes there, and nothing else should.
const HOME_IN_STORE: &str = "agy-home";

/// agy's own arguments for one turn under `isolation` and `sandbox`, with `env` pointed at the
/// home an isolated delegate runs in, the one the run store at `store_root` keeps for it.
///
/// # Errors
///
/// Returns [`DelegateError::AgyHomeUnknown`] for an isolated delegate without a run store,
/// [`DelegateError::Environment`] when its home cannot be made,
/// [`DelegateError::AgySettingsUnreadable`] when agy's own settings file in the home the delegate
/// runs in cannot be read, and [`DelegateError::AgyPathUnnameable`] when a delegate that may write
/// would be granted a path agy's rules cannot name.
pub(crate) fn native_args(
    model: &ModelId,
    effort: Option<&Effort>,
    plan: &TurnPlan<'_>,
    isolation: Isolation,
    sandbox: SandboxMode,
    env: &mut BTreeMap<String, String>,
    store_root: Option<&Path>,
) -> Result<Vec<String>, DelegateError> {
    // Set over every other layer, so no account or request can move it; see ADR 0035.
    if let Some(home) = point_at_home(env, isolation, store_root)? {
        std::fs::create_dir_all(&home).map_err(|err| {
            DelegateError::Environment(format!(
                "cannot create the home an isolated agy delegate runs in, {}: {err}",
                home.display()
            ))
        })?;
    }
    // Built from the complete environment, whose home is where agy reads its own settings.
    agy_args(model, effort, plan, sandbox, &agy_user_rules(env)?)
}

/// How a run store launches `invocation`, agy's own CLI for one turn: directly, reading its
/// question as the one stream-json record [`agy_input`] writes.
pub(crate) fn prepare(invocation: Invocation) -> PreparedLaunch {
    PreparedLaunch {
        invocation,
        mode: LaunchMode::DirectCli,
        driver_plan: None,
    }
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
/// system's keyring, and every variable it authenticates with otherwise is a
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
    Some(
        crate::config::home_dir(env)?
            .join(".gemini")
            .join("antigravity-cli"),
    )
}

/// Argument vector for the agy CLI.
///
/// - `--print=` with `--input-format stream-json` and `--output-format stream-json`: the question
///   arrives on stdin as the one record [`agy_input`] writes, so it never enters the argument
///   vector, and the events stream as they happen.
///   `--print` takes the prompt as its value, which stream-json input leaves empty.
/// - `--conversation` on a resume.
/// - `--model` on every turn, and `--effort` only when one was named, as for the other CLIs.
/// - `--sandbox` under [`SandboxMode::WorkspaceWrite`], which runs commands in agy's terminal
///   sandbox.
/// - `--settings`, always: the permission policy [`agy_settings`] builds.
/// - `--add-dir`, once for each directory the turn must read outside its working directory, for a
///   read-only delegate only: it makes the directory writable inside the terminal sandbox, so a
///   delegate that may write is granted a read rule instead.
///
/// agy has no argument that skips the user's settings, hooks or MCP servers, so the run store
/// runs an isolated delegate with `HOME` set to a home it keeps for agy instead, which holds none
/// of them and no rules of the user's to carry over.
/// The project's own hooks, MCP servers and plugins load in either mode: agy finds them in any
/// directory it can read, and nothing turns them off.
/// ADR 0035 records why.
fn agy_args(
    model: &ModelId,
    effort: Option<&Effort>,
    plan: &TurnPlan<'_>,
    sandbox: SandboxMode,
    user_rules: &AgyPermissionRules,
) -> Result<Vec<String>, DelegateError> {
    let mut args: Vec<String> = [
        "--print=",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
    .map(str::to_owned)
    .into();
    if let Some(session) = plan.resume {
        args.push("--conversation".to_owned());
        args.push(session.as_str().to_owned());
    }
    args.push("--model".to_owned());
    args.push(model.as_str().to_owned());
    if let Some(effort) = effort {
        args.push("--effort".to_owned());
        args.push(effort.as_str().to_owned());
    }
    if sandbox == SandboxMode::WorkspaceWrite {
        args.push("--sandbox".to_owned());
    }
    args.push("--settings".to_owned());
    args.push(agy_settings(sandbox, plan, user_rules)?);
    if sandbox == SandboxMode::ReadOnly {
        for dir in plan.read_dirs {
            args.push("--add-dir".to_owned());
            args.push(dir.to_string_lossy().into_owned());
        }
    }
    Ok(args)
}

/// What an agy delegate may never do, as rules of agy's own: call an MCP tool, drive a browser or
/// download a file.
const AGY_ALWAYS_DENIED: [&str; 3] = ["mcp(*)", "execute_url(*)", "download_url(*)"];

/// The settings every agy launch overrides under `sandbox`, as the one JSON object `--settings`
/// takes.
///
/// Every mode sets `useG1Credits: false`, which keeps a model whose quota is used up from going on
/// at the price of the account's AI credits, which a subscription consultation must not spend,
/// and denies [`AGY_ALWAYS_DENIED`].
/// A deny rule wins over any rule allowing the same call.
///
/// - [`SandboxMode::ReadOnly`]: `agentMode: ""`, agy's default execution mode, which headless agy
///   otherwise replaces with `auto` where its terminal sandbox is available; `toolPermission:
///   "request-review"`, which sends every call that needs approval to a review headless agy
///   denies; and deny rules for every command and file write.
/// - [`SandboxMode::WorkspaceWrite`]: `agentMode: "accept-edits"`, under which agy's terminal
///   sandbox mounts the working directory writable, and `toolPermission: "proceed-in-sandbox"`,
///   which runs commands in that sandbox and asks, so denies, before one leaves it.
///   `auto` mounts it writable too, but lets a reviewing model approve leaving the sandbox.
/// - [`SandboxMode::DangerFullAccess`]: `agentMode: ""` and `toolPermission: "request-review"`
///   with every command allowed, and `enableTerminalSandbox: false`, without which a user's
///   saved setting would still run commands in a sandbox that mounts the working directory
///   read-only.
///
/// Both write modes allow native file writes inside the working directory and deny them in its
/// `.git`, grant reads of `plan.read_dirs` by rule, and set `allowNonWorkspaceAccess: false` so the
/// user's settings cannot open the rest of the disk to agy's own file tools.
///
/// `--settings` replaces the user's whole `permissions` object rather than merging its lists, so
/// the user's own `deny` and `ask` rules are carried over beside these, their relative file paths
/// made absolute in the write modes ([`absolute_rule`]).
/// Their `allow` rules are not, since those only widen what a delegate may do.
/// A read-only delegate reads files and fetches URLs at agy's own defaults: a read is allowed, and
/// a fetch asks, which headless agy denies.
fn agy_settings(
    sandbox: SandboxMode,
    plan: &TurnPlan<'_>,
    user_rules: &AgyPermissionRules,
) -> Result<String, DelegateError> {
    let user_deny = user_rules.deny.iter().cloned();
    let settings = if sandbox == SandboxMode::ReadOnly {
        let deny: Vec<String> = ["command(*)", "write_file(*)"]
            .into_iter()
            .chain(AGY_ALWAYS_DENIED)
            .map(str::to_owned)
            .chain(user_deny)
            .collect();
        serde_json::json!({
            "agentMode": "",
            "toolPermission": "request-review",
            "permissions": {"deny": deny, "ask": user_rules.ask},
            "useG1Credits": false,
        })
    } else {
        let cwd = rule_path(plan.cwd)?;
        let mut allow = vec![format!("write_file({cwd}/)")];
        for dir in plan.read_dirs {
            allow.push(format!("read_file({}/)", rule_path(dir)?));
        }
        let (agent_mode, tool_permission) = if sandbox == SandboxMode::WorkspaceWrite {
            ("accept-edits", "proceed-in-sandbox")
        } else {
            allow.push("command(*)".to_owned());
            ("", "request-review")
        };
        let deny: Vec<String> = AGY_ALWAYS_DENIED
            .into_iter()
            .map(str::to_owned)
            .chain([format!("write_file({cwd}/.git/)")])
            .chain(
                user_rules
                    .deny
                    .iter()
                    .filter_map(|rule| absolute_rule(rule, cwd)),
            )
            .collect();
        let ask: Vec<String> = user_rules
            .ask
            .iter()
            .filter_map(|rule| absolute_rule(rule, cwd))
            .collect();
        let mut settings = serde_json::json!({
            "agentMode": agent_mode,
            "toolPermission": tool_permission,
            "allowNonWorkspaceAccess": false,
            "permissions": {"allow": allow, "deny": deny, "ask": ask},
            "useG1Credits": false,
        });
        if let (SandboxMode::DangerFullAccess, Some(settings)) = (sandbox, settings.as_object_mut())
        {
            settings.insert("enableTerminalSandbox".to_owned(), false.into());
        }
        settings
    };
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
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AgyPermissionRules::default());
        }
        Err(err) => return Err(unreadable(err.to_string())),
    };
    // agy reads a file saved with a byte-order mark, which JSON itself does not allow.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<AgySettingsFile>(text)
        .map(|settings| settings.permissions)
        .map_err(|err| unreadable(err.to_string()))
}

/// Point `env` at the home an agy delegate under `isolation` runs in, and name that home when it
/// is the one the run store at `store_root` keeps for an isolated delegate.
///
/// Only names it: the launch creates it, and a reader that only asks where the delegate's
/// conversation is kept leaves it alone.
/// Both spellings are set: `HOME`, and `USERPROFILE`, which is where agy looks on Windows.
///
/// # Errors
///
/// Returns [`DelegateError::AgyHomeUnknown`] for an isolated delegate without a store.
pub(crate) fn point_at_home(
    env: &mut BTreeMap<String, String>,
    isolation: Isolation,
    store_root: Option<&Path>,
) -> Result<Option<PathBuf>, DelegateError> {
    if isolation.inherits() {
        return Ok(None);
    }
    let home = store_root
        .ok_or(DelegateError::AgyHomeUnknown)?
        .join(HOME_IN_STORE);
    for name in ["HOME", "USERPROFILE"] {
        env.insert(
            crate::config::canonical_env_name(name),
            home.to_string_lossy().into_owned(),
        );
    }
    Ok(Some(home))
}

/// What an agy turn reads on stdin: its question as the one stream-json record agy takes.
///
/// Its end of input then ends the session once the turn is over.
pub(crate) fn agy_input(question: &str) -> String {
    let mut line =
        serde_json::json!({"event": "user", "message": {"content": question}}).to_string();
    line.push('\n');
    line
}
