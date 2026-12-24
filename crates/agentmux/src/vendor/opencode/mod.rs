//! The opencode CLI, `opencode`: the isolated, read-only server it runs as, driven over
//! `opencode serve --stdio`, and the variables that decide who it bills.
//!
//! Every opencode turn is driven by agentmux (see [`driver`]), so a running turn takes a steer.
//! It always runs isolated, in a home of the consultation's own that holds its configuration,
//! database and cache: ADR 0038 records why, and what still loads.

pub mod driver;
pub mod fold;
pub(crate) mod models;
mod questions;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::accounting::{ReadSpend, Scope, Tokens};
use crate::delegate::{
    Billing, Delegate, DelegateError, DriverPlan, FromSession, Invocation, Isolation,
    LaunchRequest, PreparedLaunch, SessionRef, Vendor,
};
use crate::run::LaunchMode;
use crate::transcript::Usage;
use driver::{OpencodePlan, OpencodeSession};

/// opencode's own arguments for one turn under `isolation`, with every `OPENCODE_*` name removed
/// from `env`: the driver sets the ones the server runs with over every other layer.
///
/// Under [`Billing::Subscription`], `GOOGLE_CLOUD_PROJECT` is removed too, because opencode's
/// Vertex plugin bills that project.
/// agy reads it as well, so it is not among the billing names every vendor shares.
///
/// `serve --stdio` announces a loopback port of the system's choosing on stdout and lives as long
/// as its stdin is open.
///
/// The isolation decides only which configuration directory the driver points opencode at
/// ([`prepare`]): its database, state and cache are the consultation's own either way, since the
/// database holds the user's logins beside their sessions.
pub(crate) fn native_args(billing: Billing, env: &mut BTreeMap<String, String>) -> Vec<String> {
    env.retain(|name, _| {
        let upper = name.to_ascii_uppercase();
        let vertex_project = billing == Billing::Subscription && upper == "GOOGLE_CLOUD_PROJECT";
        !(upper.starts_with("OPENCODE_") || vertex_project)
    });
    ["serve", "--stdio", "--hostname", "127.0.0.1", "--port", "0"]
        .map(str::to_owned)
        .into()
}

/// The user's opencode configuration directory, as opencode resolves it from `env`:
/// `$XDG_CONFIG_HOME/opencode`, or `.config/opencode` in the home, which opencode finds as
/// `os.homedir()` does: `USERPROFILE` first on Windows, `HOME` elsewhere.
fn user_config_dir(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let profile = env
        .get("USERPROFILE")
        .filter(|dir| cfg!(windows) && !dir.is_empty())
        .map(PathBuf::from);
    let config = env
        .get("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            Some(
                profile
                    .or_else(|| crate::config::home_dir(env))?
                    .join(".config"),
            )
        })?;
    Some(config.join("opencode"))
}

/// The configuration directory opencode reads under `isolation`: none when isolated, and otherwise
/// `account_dir`, its account's, else the user's own.
///
/// # Errors
///
/// Returns [`DelegateError::Environment`] when that is the user's and `env` names no home.
fn user_config(
    isolation: Isolation,
    account_dir: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, DelegateError> {
    if !isolation.inherits() {
        return Ok(None);
    }
    let dir = account_dir
        .map(Path::to_path_buf)
        .or_else(|| user_config_dir(env));
    dir.map(Some).ok_or_else(|| {
        DelegateError::Environment(
            "opencode cannot find the user's configuration: neither XDG_CONFIG_HOME nor a home is \
             set"
            .to_owned(),
        )
    })
}

/// Where the consultation's directory holds opencode's sessions: the data directory of its home.
pub(crate) const SESSION_DIR: &str = "opencode/data";

/// How a run store launches `invocation`, opencode's own command for one turn of `delegate`:
/// always through the driver, with the home in `opencode/` of the consultation's directory, the
/// session a first turn names, the provider the consultation is pinned to, and the user's
/// configuration directory when the turn loads it.
///
/// # Errors
///
/// Returns [`DelegateError::OpencodeUndriven`] for a store without a driver, and
/// [`DelegateError::Environment`] for a turn that loads the user's configuration from an
/// environment that names no home.
pub(crate) fn prepare(
    delegate: &Delegate,
    mut invocation: Invocation,
    request: &LaunchRequest<'_>,
) -> Result<PreparedLaunch, DelegateError> {
    let driver = request.driver.ok_or(DelegateError::OpencodeUndriven)?;
    let session = match request.from_session.map(FromSession::session) {
        Some(id) => OpencodeSession {
            id: id.clone(),
            continues: true,
        },
        None => OpencodeSession {
            id: SessionRef::parse(&format!("ses_agentmux_{}", uuid::Uuid::new_v4().simple()))?,
            continues: false,
        },
    };
    let user_config = user_config(
        request.isolation,
        request.opencode_config_dir,
        invocation.env(),
    )?;
    let plan = OpencodePlan {
        program: Vendor::Opencode.program().to_owned(),
        args: invocation.args().to_vec(),
        model: delegate.model.clone(),
        effort: delegate.effort.clone(),
        session,
        home: request.run_dir.join("opencode"),
        user_config,
        cwd: request.cwd.to_path_buf(),
        read_dirs: request.read_dirs.to_vec(),
        turn_dir: request.turn.root.clone(),
        provider: request.opencode_provider.cloned(),
    };
    invocation.set_driver_command(
        driver,
        driver::SUBCOMMAND,
        &request.turn.opencode_plan_path(),
    );
    Ok(PreparedLaunch {
        invocation,
        mode: LaunchMode::Driven,
        driver_plan: Some(DriverPlan::Opencode(Box::new(plan))),
        text_only: Some("agentmux does not hand images to opencode"),
    })
}

/// What an opencode turn's report says it spent.
///
/// The fold adds up every step and compaction of the turn, each once, so the tokens cover the
/// turn; they count cache reads and writes beside `input`.
/// opencode's own price is an estimate from its model catalog, so none is kept.
pub(crate) fn read_spend(usage: &Usage) -> ReadSpend {
    ReadSpend {
        tokens: Tokens::cache_beside_input(usage),
        tokens_cover: Scope::Turn,
        price_covers: None,
    }
}

/// Whether `upper`, a name in upper case, puts opencode on a provider's API, another endpoint or
/// another account, beyond what [`crate::delegate::is_billing_env_name`] catches for every vendor.
///
/// Read from opencode 2.4.1: the variables its running server registers as a provider's login,
/// with the catalog refresh off, and the credential and endpoint selectors its provider plugins
/// read, as ADR 0038 records.
pub(crate) fn is_billing_env_name(upper: &str) -> bool {
    [
        "ABLIT_KEY",
        "AICORE_SERVICE_KEY",
        "AICORE_DEPLOYMENT_ID",
        "AICORE_RESOURCE_GROUP",
        "AZURE_RESOURCE_NAME",
        "AZURE_COGNITIVE_SERVICES_RESOURCE_NAME",
        "BAILING_API_TOKEN",
        "CLARIFAI_PAT",
        "CLOUDFLARE_API_TOKEN",
        "CLOUDFLARE_WORKERS_AI_TOKEN",
        "DATABRICKS_HOST",
        "DATABRICKS_TOKEN",
        "DIGITALOCEAN_ACCESS_TOKEN",
        "FRIENDLI_TOKEN",
        "GITLAB_TOKEN",
        "GITLAB_INSTANCE_URL",
        "GITLAB_OAUTH_CLIENT_ID",
        "GOOGLE_VERTEX_PROJECT",
        "GOOGLE_VERTEX_LOCATION",
        "VERTEX_LOCATION",
        "GCP_PROJECT",
        "GCLOUD_PROJECT",
        "INFOMANIAK_PRODUCT_ID",
        "MODAL_PROXY_TOKEN",
        "NEON_AI_GATEWAY_TOKEN",
        "RUNINFRA_GATEWAY_KEY",
        "SNOWFLAKE_ACCOUNT",
        "SNOWFLAKE_CORTEX_PAT",
        "SNOWFLAKE_CORTEX_TOKEN",
        "SUBMODEL_INSTAGEN_ACCESS_KEY",
        "TURION_API_TOKEN",
        "WATSONX_AI_APIKEY",
        "WATSONX_AI_PROJECT_ID",
        "ZENIFRA_AI_KEY",
    ]
    .contains(&upper)
}
