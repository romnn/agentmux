//! The pi coding agent, `pi`: the read-only command it runs as, driven over `pi --mode rpc`, and
//! the variables that decide who it bills.
//!
//! Every pi turn is driven by agentmux (see [`driver`]), so a running turn takes a steer.
//! Its session is kept in the consultation's own directory, and its configuration is always the
//! user's: ADR 0037 records why.

mod dialogs;
pub mod driver;
pub mod fold;
pub(crate) mod models;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::accounting::{ReadSpend, Scope, Tokens};
use crate::delegate::{
    Delegate, DelegateError, DriverPlan, Invocation, Isolation, LaunchRequest, PreparedLaunch,
    Vendor,
};
use crate::run::LaunchMode;
use crate::transcript::Usage;
use driver::{PiPlan, PiSession};

/// pi's own arguments for one turn under `isolation`, before its driver adds where its session is
/// kept.
///
/// - `--mode rpc`: the driver sends the model, the effort and the question as commands, and steers
///   the running turn, so none of them is in the argument vector.
/// - `--no-extensions` without `extensions`, which keeps out every extension, pi's built-in ones
///   included; with them, `--no-mcp`, since `--tools` does not limit MCP tools.
///   An extension's dialogs and messages are the driver's to handle.
/// - `--offline` stops the package installs and the model catalog refresh pi starts with.
/// - `--tools read,grep,find,ls`: a consultation reads, and runs and writes nothing.
///   It limits the tools an extension registers or switches on too.
///
/// - `--no-approve` and `--no-context-files` keep project configuration and ancestor context out
///   of an isolated turn.
pub(crate) fn native_args(isolation: Isolation, extensions: bool) -> Vec<String> {
    let extensions = if extensions {
        "--no-mcp"
    } else {
        "--no-extensions"
    };
    let mut args = Vec::from(
        [
            "--mode",
            "rpc",
            extensions,
            "--offline",
            "--tools",
            "read,grep,find,ls",
        ]
        .map(str::to_owned),
    );
    if !isolation.inherits() {
        args.extend(["--no-approve", "--no-context-files"].map(str::to_owned));
    }
    args
}

/// Point pi's settings and home-level skills at the selected profile.
///
/// # Errors
///
/// Returns [`DelegateError::PiHomeUnknown`] without a store for an isolated delegate, or
/// [`DelegateError::Environment`] when that profile directory cannot be created.
pub(crate) fn configure_home(
    env: &mut BTreeMap<String, String>,
    isolation: Isolation,
    store_root: Option<&Path>,
    account_dir: Option<&Path>,
) -> Result<(), DelegateError> {
    let isolated;
    let profile = if isolation.inherits() {
        account_dir
    } else {
        isolated = store_root
            .ok_or(DelegateError::PiHomeUnknown)?
            .join("pi-agent");
        std::fs::create_dir_all(&isolated).map_err(|error| {
            DelegateError::Environment(format!(
                "cannot create pi's isolated agent directory {}: {error}",
                isolated.display()
            ))
        })?;
        Some(isolated.as_path())
    };
    if let Some(profile) = profile {
        let path = profile.to_string_lossy();
        for name in ["HOME", "USERPROFILE", "PI_CODING_AGENT_DIR"] {
            env.insert(crate::config::canonical_env_name(name), path.to_string());
        }
    }
    Ok(())
}

/// Where the consultation's directory holds pi's session.
pub(crate) const SESSION_DIR: &str = "pi";

/// How a run store launches `invocation`, pi's own command for one turn of `delegate`: always
/// through the driver, which saves the session in `pi/session.jsonl` of the consultation's
/// directory.
///
/// # Errors
///
/// Returns [`DelegateError::PiUndriven`] for a store without a driver.
pub(crate) fn prepare(
    delegate: &Delegate,
    mut invocation: Invocation,
    request: &LaunchRequest<'_>,
) -> Result<PreparedLaunch, DelegateError> {
    let driver = request.driver.ok_or(DelegateError::PiUndriven)?;
    let plan = PiPlan {
        program: Vendor::Pi.program().to_owned(),
        args: invocation.args().to_vec(),
        model: delegate.model.clone(),
        effort: delegate.effort.clone(),
        session: PiSession {
            file: request.run_dir.join(SESSION_DIR).join("session.jsonl"),
            expect_id: request.from_session.map(|from| from.session().clone()),
        },
        cwd: request.cwd.to_path_buf(),
        billing: invocation.billing(),
        turn_dir: request.turn.root.clone(),
    };
    invocation.set_driver_command(driver, driver::SUBCOMMAND, &request.turn.pi_plan_path());
    Ok(PreparedLaunch {
        invocation,
        mode: LaunchMode::Driven,
        driver_plan: Some(DriverPlan::Pi(plan)),
        text_only: None,
    })
}

/// What a pi turn's report says it spent.
///
/// The fold adds up every usage pi reported during the turn, each once, so the tokens cover the
/// turn; they count cache reads and writes beside `input`.
/// pi's own price is an estimate from its model catalog, so none is kept.
pub(crate) fn read_spend(usage: &Usage) -> ReadSpend {
    ReadSpend {
        tokens: Tokens::cache_beside_input(usage),
        tokens_cover: Scope::Turn,
        price_covers: None,
    }
}

/// Credential variables pi reads: the directory that holds its login, `auth.json`, and its
/// configuration.
///
/// Every variable it otherwise authenticates with is a
/// [billing name](crate::delegate::is_billing_env_name).
pub(crate) const CREDENTIAL_KEYS: &[&str] = &["PI_CODING_AGENT_DIR"];

/// Whether `upper`, a name in upper case, puts pi on a provider's API, another endpoint or another
/// login, beyond what [`crate::delegate::is_billing_env_name`] catches for every vendor.
///
/// Read from pi 1.6.0's own `process.env` reads and from the credential and endpoint selectors of
/// the AWS SDK it bundles; the names are in ADR 0037.
pub(crate) fn is_billing_env_name(upper: &str) -> bool {
    [
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_OAUTH_TOKEN",
        "ANTHROPIC_IDENTITY_TOKEN_FILE",
        "ANTHROPIC_FEDERATION_RULE_ID",
        "ANTHROPIC_SERVICE_ACCOUNT_ID",
        "ANTHROPIC_ORGANIZATION_ID",
        "ANTHROPIC_WORKSPACE_ID",
        "COPILOT_GITHUB_TOKEN",
        "HF_TOKEN",
        "HF_TOKEN_PATH",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_BEDROCK_SKIP_AUTH",
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_ROLE_ARN",
        "AWS_ROLE_SESSION_NAME",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_AUTHORIZATION_TOKEN",
        "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
        "AWS_LOGIN_CACHE_DIRECTORY",
        "AWS_EC2_METADATA_SERVICE_ENDPOINT",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_GENAI_USE_VERTEXAI",
        "GOOGLE_GENAI_USE_ENTERPRISE",
        "CLOUDSDK_CONFIG",
        "GOOGLE_CLOUD_LOCATION",
        "AZURE_OPENAI_BASE_URL",
        "AZURE_OPENAI_ENDPOINT",
        "AZURE_OPENAI_RESOURCE_NAME",
        "LLAMA_BASE_URL",
        "GOOGLE_GEMINI_BASE_URL",
        "GOOGLE_VERTEX_BASE_URL",
        "CLOUDFLARE_ACCOUNT_ID",
        "CLOUDFLARE_GATEWAY_ID",
        "KIMI_CODE_OAUTH_HOST",
        "KIMI_OAUTH_HOST",
        "PI_OAUTH_CALLBACK_HOST",
    ]
    .contains(&upper)
        || upper.starts_with("AWS_ENDPOINT_URL")
}

/// pi's configuration directory, as it resolves it from `env`: `PI_CODING_AGENT_DIR`, or
/// `~/.pi/agent` when that is unset or empty.
pub(crate) fn config_dir(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    env.get("PI_CODING_AGENT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(crate::config::home_dir(env)?.join(".pi").join("agent")))
}
