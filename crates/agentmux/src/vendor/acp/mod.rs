//! An agent that speaks the Agent Client Protocol (ACP), one the machine file defines under
//! `[acp_agents]`.
//!
//! agentmux knows nothing of such an agent but what it says over the protocol, so a consultation
//! with one is a question and an answer: no steer, no images, no fork.
//! It runs as the user with its own configuration and tools, and agentmux cannot hold it to
//! reading: ADR 0075 records why, and what an agent is refused when it asks.

pub mod driver;
pub mod fold;
pub(crate) mod models;

use agent_client_protocol::v1::schema::{AgentCapabilities, SessionConfigId};
use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOptions,
};

use crate::accounting::{ReadSpend, Scope, Tokens};
use crate::delegate::{
    Delegate, DelegateError, DriverPlan, FromSession, Invocation, LaunchRequest, ModelId,
    PreparedLaunch, Vendor,
};
use crate::run::LaunchMode;
use crate::transcript::Usage;
use driver::AcpPlan;

/// The agent `model` names, and the model it is to run, when it names one: `goose` or
/// `goose/gpt-5`.
pub(crate) fn agent_and_model(model: &ModelId) -> (&str, Option<&str>) {
    match model.as_str().split_once('/') {
        Some((agent, model)) => (agent, Some(model)),
        None => (model.as_str(), None),
    }
}

/// How a run store launches one turn of `delegate`: always through the driver, which starts the
/// agent the consultation is pinned to.
///
/// # Errors
///
/// Returns [`DelegateError::AcpUndriven`] for a store without a driver or a consultation without an
/// agent, and [`DelegateError::NoFork`] for a turn that is to fork a session.
pub(crate) fn prepare(
    delegate: &Delegate,
    mut invocation: Invocation,
    request: &LaunchRequest<'_>,
) -> Result<PreparedLaunch, DelegateError> {
    let (Some(driver), Some(agent)) = (request.driver, request.acp_agent) else {
        return Err(DelegateError::AcpUndriven);
    };
    let resume = match request.from_session {
        Some(FromSession::Fork(_)) => return Err(DelegateError::NoFork(Vendor::Acp)),
        Some(FromSession::Resume(session)) => Some(session.clone()),
        None => None,
    };
    let plan = AcpPlan {
        agent: agent.clone(),
        model: delegate.model.clone(),
        effort: delegate.effort.clone(),
        resume,
        cwd: request.cwd.to_path_buf(),
        billing: invocation.billing(),
        turn_dir: request.turn.root.clone(),
    };
    invocation.set_driver_command(driver, driver::SUBCOMMAND, &request.turn.acp_plan_path());
    Ok(PreparedLaunch {
        invocation,
        mode: LaunchMode::Driven,
        driver_plan: Some(DriverPlan::Acp(plan)),
        text_only: Some("agentmux gives an ACP agent text alone"),
    })
}

/// Whether an agent with `capabilities` can go on with a session in another process.
fn continues_sessions(capabilities: &AgentCapabilities) -> bool {
    capabilities.session_capabilities.resume.is_some() || capabilities.load_session
}

/// One choice an agent offers for a session: its model, or how hard it thinks.
struct Selector<'a> {
    id: &'a SessionConfigId,
    current: &'a str,
    offered: Vec<&'a str>,
}

/// What `options` offers for `category`, which an agent that names no category is taken to mean by
/// `id`.
fn selector<'a>(
    options: &'a [SessionConfigOption],
    category: &SessionConfigOptionCategory,
    id: &str,
) -> Option<Selector<'a>> {
    options.iter().find_map(|option| {
        let meant = match &option.category {
            Some(named) => named == category,
            None => option.id.0.as_ref() == id,
        };
        let SessionConfigKind::Select(select) = &option.kind else {
            return None;
        };
        let offered = match &select.options {
            SessionConfigSelectOptions::Ungrouped(options) => options.iter().collect::<Vec<_>>(),
            SessionConfigSelectOptions::Grouped(groups) => {
                groups.iter().flat_map(|group| &group.options).collect()
            }
            _ => return None,
        };
        meant.then(|| Selector {
            id: &option.id,
            current: select.current_value.0.as_ref(),
            offered: offered
                .iter()
                .map(|option| option.value.0.as_ref())
                .collect(),
        })
    })
}

fn model_selector(options: &[SessionConfigOption]) -> Option<Selector<'_>> {
    selector(options, &SessionConfigOptionCategory::Model, "model")
}

fn effort_selector(options: &[SessionConfigOption]) -> Option<Selector<'_>> {
    selector(
        options,
        &SessionConfigOptionCategory::ThoughtLevel,
        "thought_level",
    )
}

/// What an ACP turn's report says it spent: the tokens of its one prompt, with cache reads and
/// writes beside `input`.
///
/// Agents need not report any, and none reports a price agentmux could vouch for.
pub(crate) fn read_spend(usage: &Usage) -> ReadSpend {
    ReadSpend {
        tokens: Tokens::cache_beside_input(usage),
        tokens_cover: Scope::Turn,
        price_covers: None,
    }
}
