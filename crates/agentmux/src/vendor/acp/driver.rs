//! One turn of an ACP agent, driven over ACP v1.
//!
//! Launched as `agentmux acp <plan>` in the agent's place.
//! It takes nothing from the caller once the prompt is sent, but a cancellation.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{ConnectionTo, Responder, schema as wire};
use agent_client_protocol::{Agent, ByteStreams, Client, ErrorCode};
use blocking::Unblock;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::fold::Event;
use super::{Selector, agent_and_model, continues_sessions, effort_selector, model_selector};
use crate::config::Program;
use crate::delegate::{Billing, Effort, ModelId, SessionRef};
use crate::driver::{
    DescendantMonitor, DriverOutcome, DriverTimeouts, LAUNCH_RECORD_WAIT, POLL_INTERVAL, Server,
    adopt_orphans, confirm_launch, contain_descendants, keep_left_running, spawn_server,
    stop_server,
};
use crate::run::layout::TurnDir;

/// The `agentmux` subcommand that runs [`drive`].
pub const SUBCOMMAND: &str = "acp";

/// What one turn's driver runs under.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AcpPlan {
    pub(crate) agent: Program,
    pub(crate) model: ModelId,
    pub(crate) effort: Option<Effort>,
    /// The agent's session the turn goes on with.
    pub(crate) resume: Option<SessionRef>,
    pub(crate) cwd: PathBuf,
    pub(crate) billing: Billing,
    pub(crate) turn_dir: PathBuf,
}

impl AcpPlan {
    fn turn(&self) -> TurnDir {
        TurnDir {
            root: self.turn_dir.clone(),
        }
    }

    /// The name the machine file gives the agent.
    fn name(&self) -> &str {
        let (name, _) = agent_and_model(&self.model);
        name
    }
}

/// Run the turn a plan describes, as the `acp` subcommand.
#[must_use]
pub async fn drive(plan_path: &Path) -> i32 {
    let outcome = run(plan_path)
        .await
        .unwrap_or_else(|error| DriverOutcome::Failed(error.to_string()));
    if let DriverOutcome::Failed(reason) = &outcome {
        eprintln!("agentmux: ACP: {reason}");
    }
    outcome.exit_code()
}

async fn run(plan_path: &Path) -> Result<DriverOutcome, Box<dyn std::error::Error>> {
    let plan: AcpPlan = serde_json::from_reader(std::fs::File::open(plan_path)?)?;
    confirm_launch(&plan.turn(), LAUNCH_RECORD_WAIT)?;
    let question = std::fs::read_to_string(plan.turn().question())?;
    let adopting = adopt_orphans();
    contain_descendants();
    let Program { command, args } = &plan.agent;
    let Server {
        mut child,
        to_server,
    } = spawn_server(
        command,
        args,
        &plan.cwd,
        plan.billing,
        &std::collections::BTreeMap::new(),
        false,
    )
    .map_err(|error| format!("cannot run `{command}`: {error}"))?;
    let descendants = (!cfg!(windows)).then(|| DescendantMonitor::start(child.id(), adopting));
    let outcome = match (child.stdout.take(), to_server.try_clone()) {
        (Some(output), Ok(input)) => {
            let io = ByteStreams::new(Unblock::new(input), Unblock::new(output));
            converse(io, &plan, question).await
        }
        _ => return Err("the agent did not offer its input and output".into()),
    };
    let left_running = stop_server(
        &mut child,
        to_server,
        descendants.map(DescendantMonitor::stop).unwrap_or_default(),
        &[],
    );
    keep_left_running(&plan.turn(), left_running);
    Ok(outcome?)
}

/// What reaches the turn from the agent, in the order it was sent.
enum Traffic {
    Update(Box<wire::SessionNotification>),
    Permission(
        Box<wire::RequestPermissionRequest>,
        Responder<wire::RequestPermissionResponse>,
    ),
    Finished(agent_client_protocol::Result<Box<wire::PromptResponse>>),
}

async fn converse(
    transport: impl agent_client_protocol::ConnectTo<Client>,
    plan: &AcpPlan,
    question: String,
) -> agent_client_protocol::Result<DriverOutcome> {
    let (traffic, receiver) = unbounded_channel();
    let updates = traffic.clone();
    let requests = traffic.clone();
    let mut outcome = DriverOutcome::Failed("the agent closed its connection".to_owned());
    Client
        .v1()
        .on_receive_notification(
            async move |update: wire::SessionNotification, _| {
                let _ = updates.send(Traffic::Update(Box::new(update)));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: wire::RequestPermissionRequest, responder, _| {
                // One dropped unanswered, as before the prompt or after it, gets an error.
                let _ = requests.send(Traffic::Permission(Box::new(request), responder));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async |connection: ConnectionTo<Agent>| {
            outcome = run_turn(&connection, plan, question, traffic, receiver).await?;
            Ok(())
        })
        .await?;
    Ok(outcome)
}

async fn run_turn(
    connection: &ConnectionTo<Agent>,
    plan: &AcpPlan,
    question: String,
    traffic: UnboundedSender<Traffic>,
    mut receiver: UnboundedReceiver<Traffic>,
) -> agent_client_protocol::Result<DriverOutcome> {
    let turn = plan.turn();
    let mut capture = std::io::stdout();
    let Some(started) = unless_cancelled(&turn, setup(connection, plan)).await else {
        return Ok(DriverOutcome::Cancelled);
    };
    let (session, started) = match started {
        Ok(started) => started,
        Err(failure) => return fail(&mut capture, plan, failure),
    };
    // An agent loading a session replays it first, which earlier turns have shown.
    while receiver.try_recv().is_ok() {}
    record(&mut capture, &started)?;
    connection
        .prepare_request(wire::PromptRequest::new(
            session.clone(),
            vec![question.into()],
        ))
        .on_receiving_result(async move |result| {
            let _ = traffic.send(Traffic::Finished(result.map(Box::new)));
            Ok(())
        })?;
    let mut prompt = Prompt {
        session,
        receiver,
        kinds: HashMap::new(),
        cancelling: false,
        capture,
    };
    let Some(ended) = unless_cancelled(&turn, prompt.finish()).await else {
        connection.send_notification(wire::CancelNotification::new(prompt.session.clone()))?;
        prompt.cancelling = true;
        // What the agent sends until it has stopped is recorded, and an answer it finishes.
        let grace = DriverTimeouts::default().interrupt_completion;
        if let Ok(Ok(response)) = tokio::time::timeout(grace, prompt.finish()).await {
            record(&mut prompt.capture, &Event::Finished { response })?;
        }
        return Ok(DriverOutcome::Cancelled);
    };
    match ended {
        Ok(response) => {
            record(&mut prompt.capture, &Event::Finished { response })?;
            Ok(DriverOutcome::TurnEnded)
        }
        Err(error) => fail(&mut prompt.capture, plan, error.into()),
    }
}

/// What `work` comes to, or `None` once the turn is being cancelled.
async fn unless_cancelled<T>(turn: &TurnDir, work: impl Future<Output = T>) -> Option<T> {
    let cancelled = async {
        while !turn.cancelling().exists() {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    };
    tokio::select! {
        done = work => Some(done),
        () = cancelled => None,
    }
}

/// The prompt under way.
struct Prompt {
    session: wire::SessionId,
    receiver: UnboundedReceiver<Traffic>,
    /// The kind of each tool call the agent announced, which its request about one may leave out.
    kinds: HashMap<wire::ToolCallId, wire::ToolKind>,
    cancelling: bool,
    capture: std::io::Stdout,
}

impl Prompt {
    /// Record what the agent sends, and answer what it asks, until it ends the prompt.
    async fn finish(&mut self) -> agent_client_protocol::Result<Box<wire::PromptResponse>> {
        loop {
            // The connection holds the other end for as long as this runs.
            let Some(message) = self.receiver.recv().await else {
                return Err(agent_client_protocol::Error::internal_error());
            };
            match message {
                Traffic::Update(update) if update.session_id == self.session => {
                    self.observe(&update.update);
                    record(&mut self.capture, &Event::Update { update })?;
                }
                Traffic::Update(_) => {}
                Traffic::Permission(request, responder) => {
                    let outcome = self.permission(*request);
                    responder.respond(wire::RequestPermissionResponse::new(outcome))?;
                }
                Traffic::Finished(result) => return result,
            }
        }
    }

    fn observe(&mut self, update: &wire::SessionUpdate) {
        let (id, kind) = match update {
            wire::SessionUpdate::ToolCall(call) => (&call.tool_call_id, Some(call.kind)),
            wire::SessionUpdate::ToolCallUpdate(update) => {
                (&update.tool_call_id, update.fields.kind)
            }
            _ => return,
        };
        if let Some(kind) = kind {
            self.kinds.insert(id.clone(), kind);
        }
    }

    /// The answer to the agent's request to run a tool call: a read or a search is allowed, and
    /// everything else refused, as nobody is there to ask.
    fn permission(
        &self,
        request: wire::RequestPermissionRequest,
    ) -> wire::RequestPermissionOutcome {
        use wire::PermissionOptionKind::{AllowOnce, RejectAlways, RejectOnce};
        if self.cancelling {
            return wire::RequestPermissionOutcome::Cancelled;
        }
        let call = request.tool_call;
        let kind = call
            .fields
            .kind
            .or_else(|| self.kinds.get(&call.tool_call_id).copied());
        let reads = matches!(kind, Some(wire::ToolKind::Read | wire::ToolKind::Search));
        let answers: &[_] = if reads {
            &[AllowOnce]
        } else {
            &[RejectOnce, RejectAlways]
        };
        answers
            .iter()
            .find_map(|answer| request.options.iter().find(|option| option.kind == *answer))
            .map_or(wire::RequestPermissionOutcome::Cancelled, |option| {
                let id = option.option_id.clone();
                wire::RequestPermissionOutcome::Selected(wire::SelectedPermissionOutcome::new(id))
            })
    }
}

/// Why a turn failed.
enum Failure {
    /// The agent answered with an error, or has gone.
    Agent {
        error: Box<agent_client_protocol::Error>,
        /// The caller's choice it was asked for, if it was, and what it had offered.
        asked: Option<String>,
    },
    /// agentmux cannot ask what the turn is to ask, for this reason.
    Refused(String),
}

impl From<agent_client_protocol::Error> for Failure {
    fn from(error: agent_client_protocol::Error) -> Self {
        Self::Agent {
            error: Box::new(error),
            asked: None,
        }
    }
}

/// Open the turn's session with the model and the effort it asks for.
async fn setup(
    connection: &ConnectionTo<Agent>,
    plan: &AcpPlan,
) -> Result<(wire::SessionId, Event), Failure> {
    let agent = within(
        connection
            .send_request(wire::InitializeRequest::new(ProtocolVersion::V1))
            .block_task(),
    )
    .await?;
    let capabilities = &agent.agent_capabilities;
    let (session, options) = within(open_session(connection, plan, capabilities)).await?;
    let options = match options {
        // An agent need not say what a session it goes on with is set to, which is what the
        // consultation's first turn set.
        None if plan.resume.is_some() => Vec::new(),
        options => configure(connection, plan, &session, options.unwrap_or_default()).await?,
    };
    let started = Event::Started {
        session: session.0.to_string(),
        continues: continues_sessions(capabilities),
        model: model_selector(&options)
            .map(|selector| format!("{}/{}", plan.name(), selector.current)),
        agent: agent.agent_info.as_ref().map(describe),
    };
    Ok((session, started))
}

/// Set the model and the effort the plan names, and return the session's `options` as they then
/// are.
async fn configure(
    connection: &ConnectionTo<Agent>,
    plan: &AcpPlan,
    session: &wire::SessionId,
    mut options: Vec<wire::SessionConfigOption>,
) -> Result<Vec<wire::SessionConfigOption>, Failure> {
    let (_, model) = agent_and_model(&plan.model);
    if let Some(model) = model {
        let selector = model_selector(&options);
        options = choose(connection, plan, session, "model", selector, model).await?;
    }
    if let Some(effort) = &plan.effort {
        let selector = effort_selector(&options);
        options = choose(
            connection,
            plan,
            session,
            "effort",
            selector,
            effort.as_str(),
        )
        .await?;
    }
    Ok(options)
}

/// Begin a session, or go on with the one the plan names, in whichever way the agent offers.
async fn open_session(
    connection: &ConnectionTo<Agent>,
    plan: &AcpPlan,
    capabilities: &wire::AgentCapabilities,
) -> agent_client_protocol::Result<(wire::SessionId, Option<Vec<wire::SessionConfigOption>>)> {
    let cwd = plan.cwd.clone();
    let Some(session) = &plan.resume else {
        let request = wire::NewSessionRequest::new(cwd);
        let response = connection.send_request(request).block_task().await?;
        return Ok((response.session_id, response.config_options));
    };
    let session = wire::SessionId::new(session.as_str());
    let options = if capabilities.session_capabilities.resume.is_some() {
        let request = wire::ResumeSessionRequest::new(session.clone(), cwd);
        connection
            .send_request(request)
            .block_task()
            .await?
            .config_options
    } else {
        let request = wire::LoadSessionRequest::new(session.clone(), cwd);
        connection
            .send_request(request)
            .block_task()
            .await?
            .config_options
    };
    Ok((session, options))
}

/// Set the session's `what` to `asked`, and return its options as they then are.
///
/// The agent decides whether it takes `asked`, since it may still be finding what it offers.
async fn choose(
    connection: &ConnectionTo<Agent>,
    plan: &AcpPlan,
    session: &wire::SessionId,
    what: &str,
    selector: Option<Selector<'_>>,
    asked: &str,
) -> Result<Vec<wire::SessionConfigOption>, Failure> {
    let name = plan.name();
    let Some(Selector { id, offered, .. }) = selector else {
        return Err(Failure::Refused(format!(
            "`{name}` does not let a caller choose the {what}; ask without one"
        )));
    };
    let request = wire::SetSessionConfigOptionRequest::new(session.clone(), id.clone(), asked);
    match within(connection.send_request(request).block_task()).await {
        Ok(answer) => Ok(answer.config_options),
        Err(Failure::Agent { error, .. }) => Err(Failure::Agent {
            error,
            asked: Some(format!(
                "`{name}` was asked for the {what} `{asked}` and had offered {}",
                offered.join(", ")
            )),
        }),
        Err(failure) => Err(failure),
    }
}

/// What the agent answers, if it does in time.
async fn within<T>(
    answer: impl Future<Output = agent_client_protocol::Result<T>>,
) -> Result<T, Failure> {
    let timeout = DriverTimeouts::default().setup_response;
    match tokio::time::timeout(timeout, answer).await {
        Ok(answer) => Ok(answer?),
        Err(_) => Err(Failure::Refused(format!(
            "the agent did not answer within {}s",
            timeout.as_secs()
        ))),
    }
}

/// What an agent calls itself, with its version.
pub(super) fn describe(agent: &wire::Implementation) -> String {
    let name = agent.title.as_ref().unwrap_or(&agent.name);
    format!("{name} {}", agent.version)
}

/// End the turn for `failure`, which the capture says unless the agent has gone: its exit then
/// settles the turn.
fn fail(
    capture: &mut impl Write,
    plan: &AcpPlan,
    failure: Failure,
) -> agent_client_protocol::Result<DriverOutcome> {
    let name = plan.name();
    let (detail, asked) = match failure {
        Failure::Refused(reason) => (reason, None),
        Failure::Agent { error, .. }
            if agent_client_protocol::is_incoming_transport_closed(&error) =>
        {
            return Ok(DriverOutcome::Failed(format!(
                "`{name}` exited while the turn was still running"
            )));
        }
        Failure::Agent { error, asked } if error.code == ErrorCode::AUTH_REQUIRED => {
            let detail = format!(
                "`{name}` wants a login ({error}). Log in to it yourself once, outside agentmux, \
                 which passes an agent no API key"
            );
            (detail, asked)
        }
        Failure::Agent { error, asked } => (error.to_string(), asked),
    };
    record(capture, &Event::Failed { detail, asked })?;
    Ok(DriverOutcome::TurnEnded)
}

fn record(capture: &mut impl Write, event: &Event) -> agent_client_protocol::Result<()> {
    let line = serde_json::to_string(event)?;
    writeln!(capture, "{line}")
        .and_then(|()| capture.flush())
        .map_err(agent_client_protocol::Error::into_internal_error)
}
