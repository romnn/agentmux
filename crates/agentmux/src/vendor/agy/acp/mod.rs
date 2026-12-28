//! One Antigravity turn over ACP v1, with the run store's steer mailbox.

mod capture;
mod native;
mod profile;
mod prompts;
mod questions;

use std::io::Write;
use std::path::{Path, PathBuf};

use agent_client_protocol::v1::{ConnectionTo, Responder, schema as wire};
use agent_client_protocol::{Agent, ByteStreams, Client, ErrorCode, schema::ProtocolVersion};
use blocking::Unblock;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::delegate::{
    Billing, Delegate, DelegateError, DriverPlan, Effort, FromSession, Invocation, LaunchRequest,
    ModelId, PreparedLaunch, SandboxMode,
};
use crate::driver::mailbox::Mailbox;
use crate::driver::{
    DescendantMonitor, DriverOutcome, DriverTimeouts, LAUNCH_RECORD_WAIT, POLL_INTERVAL,
    RunningCommand, Server, adopt_orphans, confirm_launch, contain_descendants, keep_left_running,
    spawn_server, stop_server,
};
use crate::run::{LaunchMode, layout::TurnDir};
use crate::vendor::agy::fold::SIGN_IN;

pub(super) use capture::fold;

pub(crate) const SUBCOMMAND: &str = "agy-acp";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Plan {
    turn_dir: PathBuf,
    /// The consultation's directory, which holds the turn's.
    run_dir: PathBuf,
    cwd: PathBuf,
    profile: PathBuf,
    settings: String,
    sandbox: SandboxMode,
    model: ModelId,
    effort: Option<Effort>,
    /// Written as `resume` for the reason [`crate::appserver::DriverPlan::from_session`] is.
    #[serde(rename = "resume")]
    from_session: Option<FromSession>,
    billing: Billing,
}

impl Plan {
    fn turn(&self) -> TurnDir {
        TurnDir {
            root: self.turn_dir.clone(),
        }
    }

    fn mailbox(&self) -> Mailbox {
        Mailbox::new(self.turn().steer_dir())
    }
}

pub(crate) fn prepare(
    delegate: &Delegate,
    mut invocation: Invocation,
    request: &LaunchRequest<'_>,
    sandbox: SandboxMode,
) -> Result<PreparedLaunch, DelegateError> {
    let Some(driver) = request.driver else {
        return super::headless::prepare(invocation, request);
    };
    let Some(profile) = super::config_dir(invocation.env()) else {
        return super::headless::prepare(invocation, request);
    };
    let settings = invocation
        .args()
        .last()
        .ok_or_else(|| DelegateError::Environment("the agy invocation has no settings".into()))?;
    let plan = Plan {
        turn_dir: request.turn.root.clone(),
        run_dir: request.run_dir.to_path_buf(),
        cwd: request.cwd.to_path_buf(),
        profile: request.cwd.join(profile),
        settings: settings.clone(),
        sandbox,
        model: delegate.model.clone(),
        effort: delegate.effort.clone(),
        from_session: request.from_session.cloned(),
        billing: invocation.billing(),
    };
    invocation.set_driver_command(driver, SUBCOMMAND, &request.turn.agy_plan_path());
    Ok(PreparedLaunch {
        invocation,
        mode: LaunchMode::Driven,
        driver_plan: Some(DriverPlan::Agy(plan)),
        text_only: None,
    })
}

/// What `turn` asks: the images kept with its question, and then its text.
fn question_content(turn: &TurnDir) -> std::io::Result<Vec<wire::ContentBlock>> {
    let mut content = crate::attachment::kept(turn)?
        .iter()
        .map(|image| {
            let media_type = image.media_type.media_type();
            Ok(wire::ContentBlock::Image(wire::ImageContent::new(
                image.base64()?,
                media_type,
            )))
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    content.push(std::fs::read_to_string(turn.question())?.into());
    Ok(content)
}

/// Run the AGY ACP driver for the turn named in its plan.
#[must_use]
pub async fn drive(plan_path: &Path) -> i32 {
    let result = async {
        let plan: Plan = serde_json::from_reader(std::fs::File::open(plan_path)?)?;
        confirm_launch(&plan.turn(), LAUNCH_RECORD_WAIT)?;
        let question = question_content(&plan.turn())?;
        let profile = profile::Profile::open(&plan)?;
        let adopting = adopt_orphans();
        contain_descendants();
        let Server {
            mut child,
            to_server,
        } = spawn_server(
            "agy",
            &profile.args(plan.sandbox),
            &plan.cwd,
            plan.billing,
            &profile.environment(),
            false,
        )?;
        let descendants = (!cfg!(windows)).then(|| DescendantMonitor::start(child.id(), adopting));
        let result = match (child.stdout.take(), to_server.try_clone()) {
            (Some(output), Ok(input)) => {
                let io = ByteStreams::new(Unblock::new(input), Unblock::new(output));
                connect(io, &plan, question).await
            }
            _ => Err(wire_error("agy did not provide stdio")),
        };
        let still_running = result
            .as_ref()
            .map(|(_, commands)| commands.as_slice())
            .unwrap_or_default();
        let left_running = stop_server(
            &mut child,
            to_server,
            descendants.map(DescendantMonitor::stop).unwrap_or_default(),
            still_running,
        );
        keep_left_running(&plan.turn(), left_running);
        Ok::<DriverOutcome, Box<dyn std::error::Error>>(result?.0)
    }
    .await;
    let outcome = result.unwrap_or_else(|error| DriverOutcome::Failed(error.to_string()));
    if let DriverOutcome::Failed(reason) = &outcome {
        eprintln!("agentmux: agy ACP: {reason}");
    }
    outcome.exit_code()
}

async fn connect(
    transport: impl agent_client_protocol::ConnectTo<Client>,
    plan: &Plan,
    question: Vec<wire::ContentBlock>,
) -> agent_client_protocol::Result<(DriverOutcome, Vec<RunningCommand>)> {
    let (traffic, receiver) = unbounded_channel();
    let notifications = traffic.clone();
    let questions = traffic.clone();
    let mut outcome = (
        DriverOutcome::Failed("agy closed its ACP connection".into()),
        Vec::new(),
    );
    Client
        .v1()
        .on_receive_notification(
            async move |update: wire::SessionNotification, _| {
                let _ = notifications.send(Traffic::Update(Box::new(update)));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async |request: wire::RequestPermissionRequest, responder, _| {
                // Once the turn is being cancelled, ACP has a client answer every request so.
                let outcome = if plan.turn().cancelling().exists() {
                    wire::RequestPermissionOutcome::Cancelled
                } else {
                    permission_answer(plan.sandbox, request)
                };
                responder.respond(wire::RequestPermissionResponse::new(outcome))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: wire::CreateElicitationRequest, responder, _| {
                // One dropped unanswered, as before the prompt or after it, gets an error.
                let _ = questions.send(Traffic::Question(Box::new(request), responder));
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

/// The answer to agy's request to run a tool call, which agentmux decides by `sandbox` and the
/// call's kind.
///
/// agy 1.5.23 applies none of the permission rules in its settings over ACP: it asks about every
/// command and native write it does not run on its own, and every read outside the working
/// directory, those the rules allow or deny included.
/// Every mode allows a read or a search, as the headless launch's `read_file(*)` rule does, so a
/// delegate reads the whole disk, a continuation's brief included.
/// [`SandboxMode::DangerFullAccess`] allows every other request too, which lifts every limit, the
/// user's deny rules included, and [`SandboxMode::ReadOnly`] refuses them, which keeps a command
/// from leaving the terminal sandbox and agy's own file tools from writing.
/// A [`SandboxMode::WorkspaceWrite`] turn runs headless instead, since ACP's sandbox would not
/// let its commands write the working directory.
fn permission_answer(
    sandbox: SandboxMode,
    request: wire::RequestPermissionRequest,
) -> wire::RequestPermissionOutcome {
    let reads = matches!(
        request.tool_call.fields.kind,
        Some(wire::ToolKind::Read | wire::ToolKind::Search)
    );
    let kind = if reads || sandbox == SandboxMode::DangerFullAccess {
        wire::PermissionOptionKind::AllowOnce
    } else {
        wire::PermissionOptionKind::RejectOnce
    };
    request
        .options
        .into_iter()
        .find(|option| option.kind == kind)
        .map_or(wire::RequestPermissionOutcome::Cancelled, |option| {
            wire::RequestPermissionOutcome::Selected(wire::SelectedPermissionOutcome::new(
                option.option_id,
            ))
        })
}

/// Agree on ACP v1 with agy, and refuse a turn that needs what this agy cannot do.
async fn negotiate(
    connection: &ConnectionTo<Agent>,
    plan: &Plan,
) -> agent_client_protocol::Result<()> {
    let response = connection
        .send_request(
            wire::InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
                wire::ClientCapabilities::new().elicitation(
                    wire::ElicitationCapabilities::new()
                        .form(wire::ElicitationFormCapabilities::new()),
                ),
            ),
        )
        .block_task()
        .await?;
    if response.protocol_version != ProtocolVersion::V1 {
        return Err(wire_error("agy did not negotiate ACP v1"));
    }
    let agy = response.agent_capabilities;
    if !agy.prompt_capabilities.image
        && !crate::attachment::kept(&plan.turn())
            .map_err(agent_client_protocol::Error::into_internal_error)?
            .is_empty()
    {
        return Err(wire_error(
            "this agy takes no images; ask without the attached ones",
        ));
    }
    if matches!(plan.from_session, Some(FromSession::Fork(_)))
        && agy.session_capabilities.fork.is_none()
    {
        return Err(wire_error("this agy cannot fork a session; update it"));
    }
    Ok(())
}

async fn setup(
    connection: &ConnectionTo<Agent>,
    plan: &Plan,
) -> agent_client_protocol::Result<(wire::SessionId, String)> {
    negotiate(connection, plan).await?;
    let (session, options) = match &plan.from_session {
        Some(FromSession::Resume(session)) => {
            let session = wire::SessionId::new(session.as_str());
            let response = connection
                .send_request(wire::ResumeSessionRequest::new(
                    session.clone(),
                    plan.cwd.clone(),
                ))
                .block_task()
                .await?;
            (session, response.config_options)
        }
        Some(FromSession::Fork(session)) => {
            let response = connection
                .send_request(wire::ForkSessionRequest::new(
                    session.as_str().to_owned(),
                    plan.cwd.clone(),
                ))
                .block_task()
                .await?;
            (response.session_id, response.config_options)
        }
        None => {
            let response = connection
                .send_request(wire::NewSessionRequest::new(plan.cwd.clone()))
                .block_task()
                .await?;
            (response.session_id, response.config_options)
        }
    };
    let requested = plan.model.as_str();
    let (model, bundled_effort) = super::models::split_effort(requested);
    let effort = plan.effort.as_ref().map(Effort::as_str).or(bundled_effort);
    let options = options.unwrap_or_default();
    if options.iter().any(|option| option.id.0.as_ref() == "model") {
        connection
            .send_request(wire::SetSessionConfigOptionRequest::new(
                session.clone(),
                "model",
                model,
            ))
            .block_task()
            .await
            .map_err(|error| {
                if error.code == ErrorCode::INVALID_PARAMS {
                    wire_error(format!("invalid model selection {requested}: {error}"))
                } else {
                    error
                }
            })?;
    } else {
        return Err(wire_error("agy did not advertise its model selector"));
    }
    if let Some(effort) = effort {
        connection
            .send_request(wire::SetSessionConfigOptionRequest::new(
                session.clone(),
                "thought_level",
                effort,
            ))
            .block_task()
            .await?;
    }
    Ok((session, model.to_owned()))
}

enum Traffic {
    Update(Box<wire::SessionNotification>),
    Question(
        Box<wire::CreateElicitationRequest>,
        Responder<wire::CreateElicitationResponse>,
    ),
    Finished {
        prompt: u64,
        result: prompts::PromptResult,
    },
}

fn send_prompt(
    connection: &ConnectionTo<Agent>,
    session: &wire::SessionId,
    content: Vec<wire::ContentBlock>,
    prompt: u64,
    traffic: &UnboundedSender<Traffic>,
) -> agent_client_protocol::Result<()> {
    let traffic = traffic.clone();
    connection
        .prepare_request(wire::PromptRequest::new(session.clone(), content))
        .on_receiving_result(async move |result| {
            let _ = traffic.send(Traffic::Finished {
                prompt,
                result: result.map(Box::new),
            });
            Ok(())
        })
}

async fn start_session(
    connection: &ConnectionTo<Agent>,
    plan: &Plan,
) -> agent_client_protocol::Result<Option<(wire::SessionId, String)>> {
    let turn = plan.turn();
    let timeouts = DriverTimeouts::default();
    let mut poll = tokio::time::interval(POLL_INTERVAL);
    let setup = tokio::time::timeout(timeouts.setup_response, setup(connection, plan));
    tokio::pin!(setup);
    loop {
        tokio::select! {
            result = &mut setup => {
                return result.map_err(|_| wire_error("agy ACP setup timed out"))?.map(Some);
            }
            _ = poll.tick() => {
                if turn.cancelling().exists() {
                    return Ok(None);
                }
            }
        }
    }
}

/// Cancel the turn's prompts, and keep recording what agy sends for them until they have all
/// finished, for the cancellation's grace period at most.
async fn cancel_prompt(
    connection: &ConnectionTo<Agent>,
    prompting: &mut Prompting,
) -> agent_client_protocol::Result<()> {
    prompting.questions.stop()?;
    connection.send_notification(wire::CancelNotification::new(prompting.session.clone()))?;
    let drain = async {
        while let Some(message) = prompting.receiver.recv().await {
            if prompting.take(message)?.is_some() {
                break;
            }
        }
        Ok(())
    };
    tokio::time::timeout(DriverTimeouts::default().interrupt_completion, drain)
        .await
        .unwrap_or(Ok(()))
}

struct Prompting {
    session: wire::SessionId,
    receiver: UnboundedReceiver<Traffic>,
    mailbox: Mailbox,
    prompts: prompts::Prompts,
    questions: questions::Questions,
    progress: prompts::Progress,
    capture: std::io::BufWriter<std::io::Stdout>,
}

impl Prompting {
    /// Serve the caller's oldest request, and return the prompt a steer calls for.
    ///
    /// An answer is served while a steer is in flight, too, since agy may be waiting for it.
    fn serve_mailbox(&mut self) -> agent_client_protocol::Result<Option<(u64, String)>> {
        let claim = if self.prompts.steering() {
            self.mailbox.claim_answer()
        } else {
            self.mailbox.claim_next()
        };
        let Some(claim) = claim else {
            return Ok(None);
        };
        self.progress.update();
        if let Some(text) = claim.request.message().map(str::to_owned) {
            return Ok(Some((self.prompts.replace(claim), text)));
        }
        self.questions.answer(&claim, &mut self.capture)?;
        Ok(None)
    }

    /// Apply one ACP message, and return the turn's result once its last prompt has answered.
    fn take(&mut self, message: Traffic) -> agent_client_protocol::Result<Option<prompts::Ended>> {
        match message {
            Traffic::Update(update) if update.session_id == self.session => {
                self.progress.observe(&update.update);
                self.prompts.observe(&update.update, &mut self.capture)?;
                record(&mut self.capture, &capture::Event::Update { update })?;
            }
            Traffic::Finished { prompt, result } => {
                return self.prompts.finish(prompt, result, &mut self.capture);
            }
            Traffic::Question(question, responder) => {
                self.progress.update();
                self.questions
                    .ask(question, responder, &self.session, &mut self.capture)?;
            }
            Traffic::Update(_) => {}
        }
        Ok(None)
    }
}

async fn run_turn(
    connection: &ConnectionTo<Agent>,
    plan: &Plan,
    question: Vec<wire::ContentBlock>,
    traffic: UnboundedSender<Traffic>,
    mut receiver: UnboundedReceiver<Traffic>,
) -> agent_client_protocol::Result<(DriverOutcome, Vec<RunningCommand>)> {
    let turn = plan.turn();
    let mut poll = tokio::time::interval(POLL_INTERVAL);
    let mut capture = std::io::BufWriter::new(std::io::stdout());
    let (session, model) = match start_session(connection, plan).await {
        Ok(Some(started)) => started,
        Ok(None) => return Ok((DriverOutcome::Cancelled, Vec::new())),
        Err(error) => return Ok((fail(&mut capture, explain(&error))?, Vec::new())),
    };
    while receiver.try_recv().is_ok() {}
    record(
        &mut capture,
        &capture::Event::Started {
            session: session.0.to_string(),
            model,
        },
    )?;
    let native = native::Transcript::before_prompt(&plan.profile, &session.0);
    send_prompt(connection, &session, question, 0, &traffic)?;
    let mut prompting = Prompting {
        session,
        receiver,
        mailbox: plan.mailbox(),
        prompts: prompts::Prompts::new(plan.mailbox()),
        questions: questions::Questions::new(plan.mailbox()),
        progress: prompts::Progress::new(),
        capture,
    };
    let ended = loop {
        tokio::select! {
            biased;
            message = prompting.receiver.recv() => {
                let Some(message) = message else {
                    return Err(wire_error("agy closed the ACP connection"));
                };
                if let Some(result) = prompting.take(message)? {
                    break result;
                }
            }
            _ = poll.tick() => {
                if turn.cancelling().exists() {
                    cancel_prompt(connection, &mut prompting).await?;
                    return Ok((DriverOutcome::Cancelled, Vec::new()));
                }
                if let Some(stalled) = prompting.progress.stalled() {
                    let failed = native
                        .as_ref()
                        .and_then(native::Transcript::terminal_error)
                        .map_or(stalled, failed);
                    if let Err(error) = cancel_prompt(connection, &mut prompting).await {
                        tracing::warn!(%error, "cannot cancel the stalled agy prompt");
                    }
                    record(&mut prompting.capture, &failed)?;
                    return Ok((DriverOutcome::TurnEnded, prompting.progress.still_running()));
                }
                prompting.questions.expire()?;
                if let Some((prompt, text)) = prompting.serve_mailbox()? {
                    send_prompt(connection, &prompting.session, vec![text.into()], prompt, &traffic)?;
                }
            }
        }
    };
    // What agy left running as it ended the turn, such as a command it started as a daemon,
    // which it does not wait for.
    let still_running = prompting.progress.still_running();
    let mut capture = prompting.capture;
    let native_error = native.as_ref().and_then(native::Transcript::terminal_error);
    let terminal = match ended.result {
        Ok(response) => capture::Event::Finished {
            response,
            native_error,
            warning: ended.warning,
        },
        // agy's process has gone without ending the turn, which its exit then settles.
        Err(error)
            if native_error.is_none()
                && agent_client_protocol::is_incoming_transport_closed(&error) =>
        {
            let reason = "agy exited while the turn was still running";
            return Ok((DriverOutcome::Failed(reason.to_owned()), still_running));
        }
        Err(error) => {
            let detail = native_error.unwrap_or_else(|| explain(&error));
            return Ok((fail(&mut capture, detail)?, still_running));
        }
    };
    record(&mut capture, &terminal)?;
    Ok((DriverOutcome::TurnEnded, still_running))
}

/// What agy's `error` says, after what the user has to do about it when agy wants a login.
fn explain(error: &agent_client_protocol::Error) -> String {
    if error.code == ErrorCode::AUTH_REQUIRED {
        format!("{SIGN_IN} — {error}")
    } else {
        error.to_string()
    }
}

fn fail(capture: &mut impl Write, detail: String) -> agent_client_protocol::Result<DriverOutcome> {
    record(capture, &failed(detail))?;
    Ok(DriverOutcome::TurnEnded)
}

fn failed(detail: String) -> capture::Event {
    capture::Event::Failed {
        detail,
        open_call: None,
    }
}

fn record(output: &mut impl Write, event: &capture::Event) -> agent_client_protocol::Result<()> {
    serde_json::to_writer(&mut *output, event).map_err(wire_error)?;
    writeln!(output)
        .and_then(|()| output.flush())
        .map_err(wire_error)
}

fn wire_error(error: impl std::fmt::Display) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error()
        .data(serde_json::Value::String(error.to_string()))
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::*;

    /// The option agentmux picks for a request about a tool call of `kind`, among the two agy
    /// 1.5.23 offers with every request.
    fn chosen(sandbox: SandboxMode, kind: wire::ToolKind) -> Option<String> {
        let request = wire::RequestPermissionRequest::new(
            "session",
            wire::ToolCallUpdate::new("call", wire::ToolCallUpdateFields::new().kind(kind)),
            vec![
                wire::PermissionOption::new(
                    "allow",
                    "Allow",
                    wire::PermissionOptionKind::AllowOnce,
                ),
                wire::PermissionOption::new("deny", "Deny", wire::PermissionOptionKind::RejectOnce),
            ],
        );
        match permission_answer(sandbox, request) {
            wire::RequestPermissionOutcome::Selected(selected) => {
                Some(selected.option_id.0.to_string())
            }
            _ => None,
        }
    }

    /// Only a delegate with full access has agy's requests to run a command or write allowed:
    /// over ACP agy asks about every command it runs outside its sandbox, which is every command
    /// there.
    #[gtest]
    fn only_full_access_allows_what_agy_asks_about() {
        for kind in [wire::ToolKind::Execute, wire::ToolKind::Edit] {
            assert_that!(
                chosen(SandboxMode::DangerFullAccess, kind),
                some(eq("allow"))
            );
            assert_that!(chosen(SandboxMode::ReadOnly, kind), some(eq("deny")));
        }
    }

    /// Every delegate may read any file, as a headless one may, so a read agy asks about outside
    /// the working directory, such as a continuation's brief, is allowed.
    #[gtest]
    fn every_delegate_may_read_anywhere() {
        for kind in [wire::ToolKind::Read, wire::ToolKind::Search] {
            assert_that!(chosen(SandboxMode::ReadOnly, kind), some(eq("allow")));
        }
    }
}
