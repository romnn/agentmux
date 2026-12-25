//! What the ACP agents of a machine file offer, which each says as a session begins.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as wire;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{continues_sessions, driver::describe, effort_selector, model_selector};
use crate::config::Program;
use crate::models::{NativeModel, Query};

/// The ids of the two requests an agent is asked, the second of which ends the exchange.
const INITIALIZE: u64 = 1;
const NEW_SESSION: u64 = 2;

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
    let requests = [
        request(
            INITIALIZE,
            "initialize",
            &wire::InitializeRequest::new(ProtocolVersion::V1),
        ),
        request(
            NEW_SESSION,
            "session/new",
            &wire::NewSessionRequest::new(query.cwd),
        ),
    ];
    let lines = query.exchange(
        &agent.command,
        &agent.args,
        &query.admitted.env,
        &requests.concat(),
        |line| response(line).is_some_and(|response| response.id == NEW_SESSION),
    )?;
    let responses: Vec<Response> = lines.iter().filter_map(|line| response(line)).collect();
    let initialized: wire::InitializeResponse = answer(&responses, INITIALIZE)?;
    let session: wire::NewSessionResponse = answer(&responses, NEW_SESSION)?;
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

/// An agent's answer to a request.
#[derive(Deserialize)]
struct Response {
    id: u64,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

/// The answer `line` holds, when it is one rather than a request or a notification.
fn response(line: &str) -> Option<Response> {
    let response: Response = serde_json::from_str(line).ok()?;
    (response.result.is_some() || response.error.is_some()).then_some(response)
}

fn answer<T: DeserializeOwned>(responses: &[Response], id: u64) -> Result<T, String> {
    let Some(response) = responses.iter().find(|response| response.id == id) else {
        return Err("it ended without answering".to_owned());
    };
    if let Some(error) = &response.error {
        let message = error.get("message").and_then(Value::as_str);
        return Err(format!(
            "it refused: {}",
            message.unwrap_or("it gave no reason")
        ));
    }
    T::deserialize(response.result.clone().unwrap_or_default())
        .map_err(|error| format!("cannot read what it answered: {error}"))
}
