//! What can go wrong with a consultation, as callers see it.

use std::path::PathBuf;

use crate::config::BlockedModel;
use crate::delegate::{DelegateError, ModelId, Vendor};
use crate::launch::LaunchError;
use crate::transcript::{TurnState, describe_unsaved_session_store};

use super::id::{RunId, RunIdError};

/// Anything that can go wrong while running a consultation.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// No consultation with that id.
    #[error("no consultation with id {0}; call `list` to see recent ids")]
    NotFound(RunId),
    /// A run id was not of the accepted shape.
    #[error("{0}")]
    BadRunId(#[from] RunIdError),
    /// A delegate argument was rejected.
    #[error(transparent)]
    Delegate(#[from] DelegateError),
    /// A file could not be attached to the question.
    #[error(transparent)]
    Attachment(#[from] crate::attachment::AttachmentError),
    /// The machine's account configuration could not be loaded.
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    /// agentmux is already running as somebody's delegate.
    ///
    /// Reachable only when a delegate inherited its account's MCP servers and agentmux is among
    /// them, which is exactly the case isolation would otherwise have prevented.
    #[error(
        "this agentmux is itself running inside a delegate, so it will not launch another one. A \
         delegate that inherits its account's settings also inherits its MCP servers; answer the \
         question you were asked instead."
    )]
    Recursive,
    /// The operator forbade this vendor on this server.
    ///
    /// A same-vendor delegate is a subagent the calling harness already spawns natively and
    /// supervises itself, so an operator registering agentmux inside one harness denies that
    /// harness's own vendor here.
    #[error(
        "this agentmux server does not launch `{vendor}` delegates: it was started with `--deny \
         {vendor}` because the harness it serves is itself `{vendor}` and spawns same-vendor \
         subagents natively. Consult another vendor here, and use your own harness's subagents \
         for `{vendor}`."
    )]
    VendorDenied {
        /// The vendor that was asked for.
        vendor: Vendor,
    },
    /// The machine's configuration blocks the model a new consultation would launch.
    ///
    /// Refused rather than exchanged for the recommendation: which model answers decides what the
    /// caller pays and what it is told, so the caller makes that choice knowingly and asks again.
    #[error(
        "{vendor} model {} blocked by this machine's agentmux configuration; {blocked}. No \
         delegate was launched.",
        describe_blocked(model, asked)
    )]
    ModelBlocked {
        /// Whose model it is.
        vendor: Vendor,
        /// The model that would have run, as the configuration blocks it.
        model: ModelId,
        /// The name the caller asked for it by, which is another when the CLI runs `model` for it.
        asked: ModelId,
        /// What the configuration says instead: the recommendation, and why.
        blocked: BlockedModel,
    },
    /// A delegate that may write its working directory was asked to run in one that holds
    /// agentmux's own policy or state, which it could then change.
    #[error(
        "cannot launch {vendor}: it may write {}, which overlaps {}, {what}, so it could change \
         it. Choose a working directory apart from it, or ask for a mode that only reads: \
         sandbox=\"read_only\", or permission_mode=\"plan\" for claude.",
        cwd.display(),
        held.display()
    )]
    WorkingDirectoryHoldsPolicy {
        /// The delegate's vendor.
        vendor: Vendor,
        /// The directory it may write, resolved.
        cwd: PathBuf,
        /// What it holds, resolved.
        held: PathBuf,
        /// What that is: the machine file, or the state directory.
        what: &'static str,
    },
    /// An agy delegate that may build was asked for where agy's terminal sandbox cannot start, so
    /// every command it ran would be refused.
    #[error(
        "cannot launch agy with sandbox=\"workspace_write\": its terminal sandbox cannot start \
         here, so every command it ran would be refused. agy says: {reason}. Fix that, or ask for \
         sandbox=\"read_only\", or for \"danger_full_access\" where the machine file allows it."
    )]
    AgySandboxUnavailable {
        /// Why, in agy's own words, with the fix it suggests.
        reason: String,
    },
    /// A child could not be launched.
    #[error(transparent)]
    Launch(#[from] LaunchError),
    /// A run directory could not be read or written.
    #[error("{context}: {source}")]
    Io {
        /// What agentmux was doing.
        context: String,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },
    /// A run's own metadata could not be parsed, so the run is unusable.
    #[error("consultation {run_id} has unreadable metadata: {source}")]
    Corrupt {
        /// Which run.
        run_id: RunId,
        /// The parse failure.
        #[source]
        source: serde_json::Error,
    },
    /// A record agentmux wrote itself cannot be parsed.
    ///
    /// Records are written whole, so this is a file that was edited by hand or damaged, and
    /// reading it as absent would make the turn it belongs to change shape.
    #[error("the record at {path} cannot be parsed: {source}")]
    CorruptRecord {
        /// The file.
        path: PathBuf,
        /// The parse failure.
        #[source]
        source: serde_json::Error,
    },
    /// The agentmux executable this store launches supervisors and drivers from was replaced
    /// after the store was given it, most likely by an upgrade this process outlived.
    ///
    /// A turn launched now would be run by a build that may not read what this one writes, and
    /// would fail only once started, so nothing is launched.
    #[error(
        "{path} changed after this agentmux started, most likely by an upgrade; nothing is \
         launched until this agentmux process is restarted"
    )]
    ExecutableReplaced {
        /// The executable.
        path: PathBuf,
    },
    /// A turn's `settled.json` does not hold for the files it vouches for.
    ///
    /// The marker is the commitment every waiter returns on, so one that names a running turn or
    /// bytes that are not on disk is refused loudly rather than handed out.
    #[error("the settlement record at {path} is invalid: {reason}")]
    InvalidSettlement {
        /// The marker.
        path: PathBuf,
        /// What does not hold.
        reason: String,
    },
    /// A consultation has no turn with that number.
    #[error(
        "consultation {run_id} has no turn {turn}; it has {turns} turn(s), numbered from 1 as \
         the transcript's headings show them."
    )]
    NoSuchTurn {
        /// Which consultation.
        run_id: RunId,
        /// The one-based turn number asked for.
        turn: u32,
        /// How many turns it has.
        turns: u32,
    },
    /// A turn's supervisor left while starting its delegate, without recording one.
    ///
    /// A delegate may be running that nothing recorded, so the turn is neither settled, nor
    /// followed up, nor removed.
    #[error(
        "turn {turn} of consultation {run_id} cannot settle: its agentmux supervisor exited while \
         starting the delegate and recorded none, so whether a delegate is running is unknown. \
         Its files are in {dir}; check for a delegate process there before starting another \
         consultation."
    )]
    UncertainStart {
        /// Which consultation.
        run_id: RunId,
        /// The one-based turn number.
        turn: u32,
        /// The turn's directory.
        dir: PathBuf,
    },
    /// A follow-up was asked of a consultation that cannot take one.
    #[error("{0}")]
    NotResumable(#[from] NotResumable),
    /// A steer was refused, or could not be confirmed.
    #[error("{0}")]
    Steer(#[from] SteerError),
    /// A queued follow-up request was refused.
    #[error(transparent)]
    FollowUpQueue(#[from] super::FollowUpQueueError),
    /// Another caller claimed this turn first.
    #[error(
        "consultation {run_id} already has a turn {turn}, started by another caller. Only one \
         follow-up can be outstanding at a time; read the consultation again with `result`."
    )]
    TurnAlreadyClaimed {
        /// Which consultation.
        run_id: RunId,
        /// The one-based number of the turn that was already claimed.
        turn: u32,
    },
    /// The operation needs the consultation finished, and it is not.
    #[error(
        "consultation {run_id} is still running. Wait for it to settle with `wait`, or `cancel` it \
         first."
    )]
    StillRunning {
        /// Which consultation.
        run_id: RunId,
    },

    /// The state directory could not be located.
    #[error("cannot locate a state directory; set AGENTMUX_STATE_DIR")]
    NoStateDir,
}

/// How a refusal names the model it refuses: `"claude-opus-5-6" is`, or for a caller that asked
/// for it by another name, `"opus" runs "claude-opus-5-6", which is`.
fn describe_blocked(model: &ModelId, asked: &ModelId) -> String {
    if model == asked {
        format!(r#""{model}" is"#)
    } else {
        format!(r#""{asked}" runs "{model}", which is"#)
    }
}

impl RunError {
    pub(super) fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io {
            context: context.into(),
            source,
        }
    }
}

/// Why a consultation cannot take a follow-up.
///
/// Kept apart as variants because the caller does something different about each: wait, fix the
/// delegate arguments, or start over.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NotResumable {
    /// The newest turn has not finished, so there is nothing to continue yet.
    #[error(
        "consultation {run_id} is still running, so it has nothing to continue yet. Wait for it \
         to settle with `wait`, then ask the follow-up."
    )]
    StillRunning {
        /// Which consultation.
        run_id: RunId,
    },

    /// The delegate never announced a session, so there is nothing to reopen.
    #[error(
        "consultation {run_id} has no session to reopen: the delegate never announced one, which \
         usually means it failed before it started. Read its transcript for why, then start a new \
         consultation."
    )]
    NoSession {
        /// Which consultation.
        run_id: RunId,
    },

    /// The consultation ended without the delegate ever saying anything or calling a tool.
    #[error(
        "consultation {run_id} ended ({state}) without the delegate saying or doing anything, so \
         there is no conversation to continue. Read its transcript for why, then start a fresh \
         consultation."
    )]
    NothingSaid {
        /// Which consultation.
        run_id: RunId,
        /// How it ended.
        state: TurnState,
    },

    /// The newest turn is over, but its delegate has not left yet, and both CLIs save the session
    /// a follow-up resumes on their way out.
    #[error(
        "consultation {run_id} has answered, but its delegate is still saving the session a \
         follow-up would resume. Ask the follow-up again in a few seconds."
    )]
    AwaitingDelegateExit {
        /// Which consultation.
        run_id: RunId,
    },

    /// A follow-up asked an agy consultation to change whether it loads the user's configuration,
    /// which would run it in another home than the one its conversation is kept in.
    #[error(
        "consultation {run_id} cannot change ignore_user_config: agy keeps its conversation in the \
         home it ran in, agentmux's own for ignore_user_config=true and yours for false, so a \
         follow-up in the other one could not resume it. Ask the follow-up without \
         ignore_user_config, or start a new consultation."
    )]
    AgyIsolationChange {
        /// Which consultation.
        run_id: RunId,
    },

    /// A follow-up would resolve agy's home to a different directory.
    #[error(
        "consultation {run_id} cannot resume because agy's home changed. Restore the previous home +         or start a fresh consultation."
    )]
    AgyHomeChanged {
        /// Which consultation.
        run_id: RunId,
    },

    /// The machine file no longer lets an opencode consultation reach the provider its first turn
    /// ran on.
    #[error(
        "consultation {run_id} ran on the opencode provider `{provider}`, which the machine's \
         agentmux.toml no longer defines with the same `base_url` and `api_key_env`, so a \
         follow-up would send the conversation to another endpoint or bill another key. Restore \
         the provider, or start a new consultation."
    )]
    OpencodeProviderChanged {
        /// Which consultation.
        run_id: RunId,
        /// The provider's id.
        provider: String,
    },

    /// The machine file no longer defines an MCP server the consultation was given as it did.
    #[error(
        "consultation {run_id} was given the MCP server `{server}`, which the machine's \
         agentmux.toml no longer defines as it did then. Restore it, use `continue_fresh` if it is \
         still defined, which takes the definition as it is now, or go on without it with `start` \
         and `continues`."
    )]
    McpServerChanged {
        /// Which consultation.
        run_id: RunId,
        /// The server's name in the machine file.
        server: String,
    },

    /// The machine file no longer defines the ACP agent the consultation is held with as it did.
    #[error(
        "consultation {run_id} is held with the ACP agent `{agent}`, which the machine's \
         agentmux.toml no longer defines as it did then. Restore it, use `continue_fresh` if it is \
         still defined, which takes the definition as it is now, or go on with another delegate \
         with `start` and `continues`."
    )]
    AcpAgentChanged {
        /// Which consultation.
        run_id: RunId,
        /// The agent's name in the machine file.
        agent: String,
    },

    /// The consultation was cancelled, so the delegate was stopped part-way through a turn.
    #[error(
        "consultation {run_id} was cancelled, so its delegate was stopped part-way through a \
         turn. Everything collected before the cancellation is still readable with `result`, but \
         continuing that turn would resume a delegate mid-thought. Start a new consultation."
    )]
    Cancelled {
        /// Which consultation.
        run_id: RunId,
    },

    /// The delegate could not save its session when the newest turn was launched.
    #[error(
        "consultation {run_id} cannot be continued: {}. Launching from an agent's sandboxed shell \
         does that, because the delegate inherits the sandbox; start a new consultation through \
         the agentmux MCP server, which runs outside the sandbox.",
        describe_unsaved_session_store(.store)
    )]
    SessionNotSaved {
        /// Which consultation.
        run_id: RunId,
        /// Where the session would have been saved.
        store: PathBuf,
    },

    /// The session store a resume would read no longer holds the session: it was deleted, pruned
    /// or archived.
    #[error(
        "consultation {run_id} cannot be continued: its delegate's session is no longer in {}, so \
         the vendor no longer offers it for resume (deleted, pruned or archived). Use \
         `continue_fresh`, which starts a new session that reads this consultation's transcript.",
        .store.display()
    )]
    SessionUnavailable {
        /// Which consultation.
        run_id: RunId,
        /// Where the session was looked for.
        store: PathBuf,
    },
}

/// Why a message could not be steered into a consultation's running turn.
///
/// Kept apart as variants because each leaves the caller something different to do: ask a
/// follow-up instead, start the consultation differently, or read the transcript to see whether a
/// message whose delivery could not be confirmed arrived after all.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SteerError {
    /// The caller targeted a turn that is no longer current.
    #[error("turn {turn} of consultation {run_id} has been superseded")]
    Superseded {
        /// The consultation the caller addressed.
        run_id: RunId,
        /// The one-based turn the caller addressed.
        turn: u32,
    },
    /// This transport can take a late steer as another native prompt.
    #[error(
        "{vendor} cannot require that a steer joins the active turn; use queue_follow_up for a separate turn"
    )]
    StrictUnsupported {
        /// The delegate whose transport offers only best-effort steering.
        vendor: Vendor,
    },
    /// The message has no content.
    #[error("the steer message is empty. Say what the delegate should do differently.")]
    Empty,

    /// The addressed question is absent from the current turn or has already resolved.
    #[error("no question in the running turn is waiting for reply `{reply_to}`. Check status.")]
    NoQuestion {
        /// The target supplied by the caller.
        reply_to: String,
    },

    /// No turn is running.
    #[error(
        "consultation {run_id} is not running ({state}), so there is no turn to steer. {}",
        .state.next_step()
    )]
    NotRunning {
        /// Which consultation.
        run_id: RunId,
        /// How it stands.
        state: NotRunningReason,
    },

    /// The running turn was launched in a way that takes no input once it has started.
    #[error("consultation {run_id} cannot be steered: {reason}")]
    NotSteerable {
        /// Which consultation.
        run_id: RunId,
        /// Why its delegate offers no channel into a running turn.
        reason: UnsteerableReason,
    },

    /// The delegate CLI refused the message; it was not delivered.
    #[error(
        "the delegate refused the steer for consultation {run_id}: {detail}. The message was not \
         delivered and is not in the transcript."
    )]
    Rejected {
        /// Which consultation.
        run_id: RunId,
        /// The refusal, in the CLI's own words where it gave any.
        detail: String,
    },

    /// The turn ended, or its driver did not answer, before the message was picked up; it was
    /// withdrawn unsent.
    #[error(
        "the steer for consultation {run_id} was withdrawn and never sent: {why}. Read the result, \
         and ask it with `follow_up` if it still matters."
    )]
    Withdrawn {
        /// Which consultation.
        run_id: RunId,
        /// What happened instead.
        why: String,
    },

    /// The turn's driver is still opening its thread or starting the turn, and takes no message
    /// until the turn is running.
    #[error(
        "consultation {run_id} is still starting its turn, which takes no steer until it is \
         running. Steer it again in a few seconds."
    )]
    Starting {
        /// Which consultation.
        run_id: RunId,
    },

    /// The message was handed to the delegate CLI, which never said whether it took it.
    #[error(
        "the steer for consultation {run_id} was handed to the delegate, but whether it arrived \
         is unknown: {why}. Read the transcript: a delivered steer appears there as \
         `### user (steer)`. Do not send it again blindly."
    )]
    Unconfirmed {
        /// Which consultation.
        run_id: RunId,
        /// What happened instead of an answer.
        why: String,
    },
}

/// Why a consultation has no turn running to steer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotRunningReason {
    /// No turn has been launched yet.
    NotLaunched,
    /// A cancellation is stopping the turn.
    Cancelling,
    /// The delegate takes nothing more while it finishes: Claude has reported its result, or
    /// has exited.
    Finishing,
    /// The turn is over.
    Ended(TurnState),
}

impl NotRunningReason {
    /// What the caller does instead of steering: a cancelled turn cannot be followed up.
    fn next_step(self) -> &'static str {
        match self {
            Self::Cancelling | Self::Ended(TurnState::Cancelled) => {
                "A cancelled consultation cannot be followed up: go on with `continue_fresh`, which \
                 starts a new session that reads this consultation's transcript."
            }
            Self::NotLaunched | Self::Finishing | Self::Ended(_) => {
                "Ask the next thing with `follow_up`, which continues the delegate's own session."
            }
        }
    }
}

impl std::fmt::Display for NotRunningReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotLaunched => f.write_str("not yet launched"),
            Self::Cancelling => f.write_str("cancelling"),
            Self::Finishing => f.write_str("finishing"),
            Self::Ended(state) => state.fmt(f),
        }
    }
}

/// Why a running turn takes no message: its delegate reads its question once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsteerableReason {
    /// A Claude delegate launched with its question as its only input: by a store with no
    /// supervisor, through a Windows `.cmd` shim, or by an agentmux older than steering Claude.
    ClaudePrint,
    /// A Claude turn whose supervisor, which holds Claude's input, has gone or cannot be checked
    /// on.
    ClaudeInputLost,
    /// An inheriting Codex delegate this agentmux launched with `codex exec`.
    CodexExec,
    /// An isolated Codex delegate, which only `codex exec` can run.
    CodexIsolated,
    /// An Antigravity delegate using headless stream-json.
    AgyQueuesInput,
    /// An ACP agent, which is given its question alone.
    AcpAgent,
}

impl std::fmt::Display for UnsteerableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ClaudePrint => {
                "its turn was launched as `claude --print` reading its question once, which offers \
                 no channel into a turn that has started; a Claude turn the agentmux command \
                 launches reads its input as stream-json and takes a steer, unless it starts \
                 through a Windows `.cmd` shim other than the one npm writes"
            }
            Self::ClaudeInputLost => {
                "the agentmux supervisor that holds Claude's input has exited, or cannot be checked \
                 on, so nothing can reach the turn, which finishes unsteered"
            }
            Self::CodexExec => {
                "this agentmux launched it with `codex exec`, which reads its question once; Codex \
                 turns are driven over `codex app-server` only when agentmux runs with \
                 AGENTMUX_CODEX_LAUNCH=app-server, which is the default"
            }
            Self::CodexIsolated => {
                "it runs isolated, which takes `codex exec --ignore-user-config`, and `codex exec` \
                 reads its question once. `codex app-server`, the only Codex launch that can be \
                 steered, has no way to skip the account's own configuration, so only a \
                 consultation that loads it runs over it: one with `ignore_user_config: false`, \
                 which is the default unless this machine's agentmux.toml says otherwise, and \
                 which a follow-up may also ask for"
            }
            Self::AcpAgent => {
                "an ACP agent is given its question and nothing after it. Wait for the turn and \
                 ask with `follow_up`, or `cancel` it"
            }
            Self::AgyQueuesInput => {
                "headless agy runs a message written to it while a turn runs only as a new turn \
                 once that one has finished. Wait for it and ask with `follow_up`, or `cancel` it \
                 and go on with `continue_fresh`. A new Antigravity consultation over ACP can \
                 be steered, unless it runs under `workspace_write`, which runs headless"
            }
        })
    }
}
