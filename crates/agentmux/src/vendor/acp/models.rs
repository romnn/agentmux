//! What the ACP agents of a machine file offer, which each says as a session begins.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as wire;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{continues_sessions, driver::describe, effort_selector, model_selector};
use crate::config::Program;
use crate::models::{LISTING_TIMEOUT, NativeModel, Next, Query};

/// The ids of the two requests an agent is asked, one after the other.
const INITIALIZE: u64 = 1;
const NEW_SESSION: u64 = 2;

const UNANSWERED: &str = "it ended without answering";

/// Every agent under its name, the models each lets a caller choose under `<name>/<model>`, and
/// which agents could not be asked.
pub(crate) fn known(query: &Query<'_>) -> (Vec<NativeModel>, Option<String>) {
    let mut models = Vec::new();
    let mut unasked = Vec::new();
    for (name, agent) in &query.config.acp_agents {
        match list(query, name, agent) {
            Ok(listed) => models.extend(listed),
            Err(reason) => {
                models.push(NativeModel {
                    id: name.clone(),
                    resolved: None,
                    name: None,
                    efforts: Vec::new(),
                    takes_follow_ups: true,
                });
                unasked.push(format!("{name}: {reason}"));
            }
        }
    }
    let incomplete = if query.config.acp_agents.is_empty() {
        Some("the machine's agentmux.toml defines no agent under [acp_agents]".to_owned())
    } else {
        (!unasked.is_empty()).then(|| unasked.join("; "))
    };
    (models, incomplete)
}

/// What `agent` says of itself as it begins a session, which nothing is then asked in.
fn list(query: &Query<'_>, name: &str, agent: &Program) -> Result<Vec<NativeModel>, String> {
    let initialize = wire::InitializeRequest::new(ProtocolVersion::V1);
    let begin = wire::NewSessionRequest::new(query.cwd);
    let mut initialized: Result<wire::InitializeResponse, String> = Err(UNANSWERED.to_owned());
    let mut session: Result<wire::NewSessionResponse, String> = Err(UNANSWERED.to_owned());
    query.exchange(
        &agent.command,
        &agent.args,
        &query.admitted.env,
        &request(INITIALIZE, "initialize", &initialize),
        LISTING_TIMEOUT,
        |line| {
            if let Some(answer) = answer(line, INITIALIZE) {
                initialized = answer.and_then(speaks_version_1);
                if initialized.is_ok() {
                    return Next::Send(request(NEW_SESSION, "session/new", &begin));
                }
                return Next::Stop;
            }
            match answer(line, NEW_SESSION) {
                Some(answer) => {
                    session = answer;
                    Next::Stop
                }
                None => Next::Read,
            }
        },
    )?;
    let (initialized, session) = (initialized?, session?);
    let options = session.config_options.unwrap_or_default();
    // Those of the model the session began with, since another may take others.
    let efforts = effort_selector(&options).map_or_else(Vec::new, |selector| {
        selector.offered.into_iter().map(str::to_owned).collect()
    });
    let takes_follow_ups = continues_sessions(&initialized.agent_capabilities);
    let itself = NativeModel {
        id: name.to_owned(),
        resolved: None,
        name: initialized.agent_info.as_ref().map(describe),
        efforts,
        takes_follow_ups,
    };
    let chosen = model_selector(&options).map_or_else(Vec::new, |selector| selector.offered);
    let chosen = chosen.into_iter().map(|model| NativeModel {
        id: format!("{name}/{model}"),
        resolved: None,
        name: None,
        efforts: Vec::new(),
        takes_follow_ups,
    });
    Ok(std::iter::once(itself).chain(chosen).collect())
}

/// One request, as the line the agent reads.
fn request(id: u64, method: &str, params: &impl serde::Serialize) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string() + "\n"
}

/// `agent`, unless it speaks another version, which the driver's library refuses by itself.
fn speaks_version_1(agent: wire::InitializeResponse) -> Result<wire::InitializeResponse, String> {
    if agent.protocol_version == ProtocolVersion::V1 {
        Ok(agent)
    } else {
        Err("the agent does not speak version 1 of ACP".to_owned())
    }
}

/// An agent's answer to a request.
#[derive(Deserialize)]
struct Response {
    id: u64,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

/// What `line` answers the request `id` with, when it does.
fn answer<T: DeserializeOwned>(line: &str, id: u64) -> Option<Result<T, String>> {
    let response: Response = serde_json::from_str(line).ok()?;
    if response.id != id {
        return None;
    }
    if let Some(error) = &response.error {
        let message = error.get("message").and_then(Value::as_str);
        let message = message.unwrap_or("it gave no reason");
        return Some(Err(format!("it refused: {message}")));
    }
    let answer = T::deserialize(response.result?);
    Some(answer.map_err(|error| format!("cannot read what it answered: {error}")))
}
