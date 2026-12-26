//! Starting a consultation and continuing it: claiming a turn and spawning its delegate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::accounting::SessionTotals;
use crate::attachment::{self, Image, KeptImage};
use crate::config::{NamedProvider, Program, RefusedModel, ResolvedModel, RunningModel};
use crate::delegate::{
    AccountChoice, Admitted, Billing, Delegate, DelegateError, DriverPlan, FromSession, Invocation,
    Isolation, LaunchRequest, ModelId, PermissionOptions, Permissions, PreparedLaunch, SandboxMode,
    SessionRef, TurnPlan, Vendor,
};
use crate::launch::{LaunchInput, LaunchSpec, Liveness};
use crate::transcript::{Outcome, ResumeAttempt};
use crate::vendor::{agy, codex};

use super::auto_resume::AutoResumePlan;
use super::continue_fresh::Continuation;
use super::error::{NotResumable, RunError};
use super::id::RunId;
use super::label::RunLabel;
use super::layout::{TurnDir, create_private_dir, reserve_dir};
use super::lock::LockedRun;
use super::records::{
    ExitRecord, ForkOrigin, ForkedFrom, InvocationRecord, LaunchRecord, Meta, ProducerCommand,
    SettledTurn, SupervisorPhase, SupervisorPlan, SupervisorRecord, read_json, read_undamaged,
    write_json,
};
use super::retention::Retention;
use super::status::RunStatus;
use super::{RunState, RunStore};

/// What agentmux tells every consultation's delegate with its first question: that what it
/// leaves running when its turn ends may be stopped.
///
/// A driver over the app-server stops what its server left behind, and both CLIs stop much of
/// what they leave themselves, so a job a delegate starts in the background and does not wait
/// for is cut short, and only the delegate can avoid that or say so.
/// Said once, with the first question: a follow-up continues the session that already holds it.
pub const TURN_END_NOTICE: &str = indoc::indoc! {"
    Note from agentmux: processes still running when your turn ends may be stopped. Run work \
    you need finished in the foreground, or keep polling its session until it exits, before \
    you give your final answer; do not leave it running with nohup or &, and say plainly if any \
    work is unfinished.
"};

/// `question`, followed by the [`TURN_END_NOTICE`] below a rule, as a consultation's first turn
/// delivers it.
///
/// After the question rather than before it, so the question's first line is still what
/// `list` shows.
fn with_turn_end_notice(question: &str) -> String {
    indoc::formatdoc! {"
        {question}

        ---

        {TURN_END_NOTICE}",
        question = question.trim_end(),
    }
}

/// What `start` was asked for.
#[derive(Debug, Clone)]
pub struct StartRequest {
    /// Who to consult, and on what terms.
    pub delegate: Delegate,
    /// The question, self-contained: the delegate starts with no conversation context.
    ///
    /// The delegate is asked it with [`TURN_END_NOTICE`] appended, and the transcript shows both.
    pub question: String,
    /// The images the question is asked with, in their order: PNG or JPEG files, which are read
    /// before anything is started.
    pub attachments: Vec<PathBuf>,
    /// The directory the delegate reads the project from.
    ///
    /// Made absolute before it is recorded, because the record outlives the process that made it
    /// and a later turn must read the same directory.
    pub cwd: PathBuf,
    /// How long to keep the consultation after its delegate last wrote anything.
    pub retention: Retention,
    /// Extra environment for the delegate, applied over the machine and account layers.
    pub env: BTreeMap<String, String>,
    /// The MCP servers to give the delegate, by their names in the machine file.
    ///
    /// They run as the user and act with their own access, whatever the delegate's sandbox is.
    pub mcp_servers: Vec<String>,
    /// The pricing the caller asks for, or `None` to let the account decide.
    ///
    /// [`Billing::Api`] is refused unless the machine's configuration opts the account in, and
    /// whatever the first turn runs on is pinned for the consultation's follow-ups.
    pub billing: Option<Billing>,
    /// Run every Codex turn of the consultation with `codex exec`, even where this store would
    /// drive it over `codex app-server`.
    ///
    /// For a codex whose app-server protocol no longer matches this agentmux; such a turn cannot
    /// be steered.
    pub force_codex_exec: bool,
    /// What the consultation is for, which `status`, `list` and `wait` show and `list` filters
    /// on, until a follow-up gives another.
    pub label: Option<RunLabel>,
}

/// One turn to launch: as which delegate, at which index, asking what, continuing which session.
#[derive(Debug, Clone, Copy)]
pub(super) struct NextTurn<'a> {
    /// What the turn runs as, held to the machine file's limits by whoever admitted it.
    pub(super) delegate: &'a Delegate,
    /// The index the turn claims.
    pub(super) index: u32,
    /// The question, which becomes the child's stdin.
    pub(super) question: &'a str,
    /// The images that go with the question.
    pub(super) images: &'a [Image],
    /// The delegate's own session to take up, for a follow-up or a fork.
    pub(super) from_session: Option<&'a FromSession>,
    /// The label the caller gave the turn, when it gave one.
    pub(super) label: Option<&'a RunLabel>,
}

/// How a turn's child process is built.
#[derive(Debug, Clone, Copy)]
pub(super) enum Resolution<'a> {
    /// From this store's environment and the machine's configuration as it reads now, for every
    /// turn a caller asks for.
    Configured(&'a crate::config::Config),
    /// In this process's own environment, for an automatic resume made by the supervisor of the
    /// turn it continues.
    ///
    /// That supervisor was started with the environment resolved for the turn it supervises,
    /// and holds neither the host environment nor the configuration it was resolved from, so
    /// the resumed turn runs in that environment unchanged.
    Inherited(Inherited<'a>),
}

impl Resolution<'_> {
    fn attempt(self) -> Option<ResumeAttempt> {
        match self {
            Self::Configured(_) => None,
            Self::Inherited(inherited) => Some(inherited.attempt),
        }
    }

    fn agy_launch(self) -> crate::config::AgyLaunch {
        match self {
            Self::Configured(config) => config.agy.defaults.launch.unwrap_or_default(),
            Self::Inherited(inherited) => inherited.agy_launch,
        }
    }

    /// What a launch of `delegate`, a turn of the consultation `meta` records, starts from, with
    /// `host_env` the environment the store was opened with.
    fn resolve(
        self,
        delegate: &Delegate,
        meta: &Meta,
        host_env: &BTreeMap<String, String>,
    ) -> Result<Admitted, RunError> {
        Ok(match self {
            Self::Configured(config) => delegate.admitted(
                &meta.env,
                meta.billing,
                meta.opencode_provider.as_ref(),
                host_env,
                config,
            )?,
            // Nothing is resolved again: the identity, the request's environment, the billing scrub
            // and the recursion marker are already in the environment the supervisor holds, and
            // the delegate is held to the limits the turn it continues was admitted under.
            Self::Inherited(Inherited {
                billing,
                opencode_config_dir,
                ..
            }) => Admitted {
                delegate: delegate.clone(),
                env: host_env.clone(),
                billing,
                isolation: delegate.recorded_isolation(),
                account_config_dir: opencode_config_dir.map(Path::to_path_buf),
            },
        })
    }
}

/// What an automatic resume carries over from the turn it continues.
#[derive(Debug, Clone, Copy)]
pub(super) struct Inherited<'a> {
    /// The pricing the environment was resolved for.
    pub(super) billing: Billing,
    /// Which automatic resume in a row this is.
    pub(super) attempt: ResumeAttempt,
    /// Which Antigravity interface the preceding turn used.
    pub(super) agy_launch: crate::config::AgyLaunch,
    /// The configuration the preceding opencode driver read.
    pub(super) opencode_config_dir: Option<&'a Path>,
}

/// How a consultation comes to be started.
#[derive(Debug, Clone, Copy)]
pub(super) enum Admission<'a> {
    /// By a caller's `start`, which takes the machine file's defaults for whatever it leaves out,
    /// and may continue a consultation.
    New(Option<&'a Continuation>),
    /// By a caller's `start` too, with what a session agentmux did not start knows.
    FromNative(&'a SessionRef),
    /// By [`RunStore::continue_fresh`], continuing a consultation as its newest turn ran.
    AsBefore(&'a Continuation),
}

impl<'a> Admission<'a> {
    /// What the new consultation starts from, where it continues another.
    fn continuation(self) -> Option<&'a Continuation> {
        match self {
            Self::New(continuation) => continuation,
            Self::FromNative(_) => None,
            Self::AsBefore(continuation) => Some(continuation),
        }
    }

    /// The session it begins as a fork of, when agentmux did not start that one.
    fn native_session(self) -> Option<&'a SessionRef> {
        match self {
            Self::FromNative(session) => Some(session),
            Self::New(_) | Self::AsBefore(_) => None,
        }
    }
}

/// What the machine's configuration decided about a requested delegate.
///
/// A named shape rather than a tuple: two of its fields name a model, and nothing about a position
/// would say which of the two ran.
pub(super) struct Pinned {
    /// The delegate as it will be launched and recorded.
    pub(super) delegate: Delegate,
    /// The model the caller asked for, when that is not the one in `delegate`.
    pub(super) rewritten_from: Option<ModelId>,
    /// The opencode provider the model in `delegate` selects.
    pub(super) opencode_provider: Option<NamedProvider>,
    /// The ACP agent the model in `delegate` names.
    pub(super) acp_agent: Option<Program>,
    /// The pricing the consultation runs on.
    pub(super) billing: Billing,
}

impl RunStore {
    /// Whether this process was started by a delegate agentmux launched.
    ///
    /// Two witnesses, because neither reaches everywhere.
    /// The environment marker every delegate carries is passed on by Claude Code and by both
    /// CLIs' shells, but Codex starts its MCP servers with an environment of its own choosing
    /// that does not include it.
    /// Measured, that environment holds only `HOME`, `LANG`, `LC_ALL`, `LOGNAME`, `PATH`, `PWD`,
    /// `SHELL`, `TERM`, `TMPDIR` and `USER`, in a fresh process group.
    /// The process tree is the other witness: if any ancestor of this process, within the bounded
    /// walk [`crate::launch::ancestors`] makes, is a delegate this store launched, this process is
    /// inside it, however many shells or shims sit in between.
    ///
    /// Decided once per store.
    /// The marker comes from the captured environment, and an ancestor cannot become a delegate
    /// after the fact, so the answer cannot change while the store lives.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when the store cannot be read, because a guard that read an
    /// unreadable record as "no delegate here" would be blind in exactly the case it exists for.
    pub fn running_inside_a_delegate(&self) -> Result<bool, RunError> {
        if let Some(known) = self.inside_delegate.get() {
            return Ok(*known);
        }
        // Exported-but-empty means unset, as it does for every other agentmux variable: a shell
        // profile that exports it unconditionally must not refuse every launch.
        let inside = self
            .host_env
            .get(crate::delegate::DELEGATE_MARKER)
            .is_some_and(|value| !value.is_empty())
            || self.an_ancestor_is_a_live_delegate()?;
        // A concurrent caller that decided first decided the same, from the same environment
        // and process tree.
        self.inside_delegate.set(inside).ok();
        Ok(inside)
    }

    pub(super) fn an_ancestor_is_a_live_delegate(&self) -> Result<bool, RunError> {
        let ancestors = crate::launch::ancestors();
        if ancestors.is_empty() {
            return Ok(false);
        }
        for run_id in self.run_ids()? {
            for (_, dir) in self.turn_dirs(&run_id) {
                // Every consultation of the store is asked, so nothing but the launch is read:
                // damage to one of them must not stop every other.
                let Some(record) = read_undamaged::<LaunchRecord>(&dir.launch())? else {
                    continue;
                };
                // A pid alone is not a witness, because pids are recycled: the process has to be
                // the one recorded, started when it was.
                if ancestors.contains(&record.launched.pid)
                    && self.launcher.liveness(record.launched) == Liveness::Alive
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Begin a consultation.
    ///
    /// Returns as soon as the child is running, not when it answers.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] when the configuration cannot be read, agentmux is itself running
    /// inside a delegate, the run directory cannot be created, or the delegate cannot be launched
    /// — which includes a working directory that is not there.
    /// Returns [`RunError::ModelBlocked`] when the machine's configuration blocks the model that
    /// would run, and [`RunError::Delegate`] with [`DelegateError::Permission`](crate::delegate::DelegateError::Permission) when the
    /// isolation or a permission exceeds the machine file's limits, both before anything is
    /// written or launched; a follow-up is never refused for a block added after its
    /// consultation started, but is for a limit tightened since.
    /// A start that fails before its turn is recorded leaves no run directory behind.
    /// Under a supervisor, a delegate that then cannot be started is a failed turn, kept with the
    /// reason.
    pub fn start(&self, request: &StartRequest) -> Result<RunStatus, RunError> {
        self.begin(request, Admission::New(None))
    }

    /// Begin the consultation `request` describes as [`RunStore::start`] does, with a delegate that
    /// knows what `session` does, one agentmux did not start, such as the user's own in a terminal.
    ///
    /// The delegate gets a session of its own that begins as a fork of `session`, up to the last
    /// turn completed there, and `session` is only read, so it can be in use.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`RunStore::start`], and [`RunError::Delegate`] with
    /// [`DelegateError::NoNativeFork`] for any delegate but a Codex one over its app-server.
    /// A session that is not in the account's store, that worked in another directory, or that has
    /// completed no turn fails the first turn.
    pub fn start_from_session(
        &self,
        session: &SessionRef,
        request: &StartRequest,
    ) -> Result<RunStatus, RunError> {
        self.begin(request, Admission::FromNative(session))
    }

    /// Begin a consultation as `admission` says.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`RunStore::start`].
    pub(super) fn begin(
        &self,
        request: &StartRequest,
        admission: Admission<'_>,
    ) -> Result<RunStatus, RunError> {
        // Everything that can be decided without touching the store is decided first, so a
        // refused request leaves no half-made consultation for `list` to report as running.
        self.refuse_to_spawn(request.delegate.vendor())?;
        // Recorded as the policy check resolves it, so every turn's check and launch use the one
        // place: a link re-pointed between them cannot move a writer elsewhere.
        let cwd = plain(resolved(
            &std::path::absolute(&request.cwd)
                .map_err(RunError::io("resolving the working directory"))?,
        ));
        let config = crate::config::Config::load(&self.host_env, &cwd)?;

        // Resolved now rather than at each launch, so the record names the identity that
        // actually ran and every later turn resumes as the same one.
        // A configuration edited mid-consultation must not silently move a follow-up to
        // another account, whose session it would then fail to resume.
        let Pinned {
            delegate,
            rewritten_from,
            opencode_provider,
            acp_agent,
            billing,
        } = self.pin_defaults(
            &request.delegate,
            request.billing,
            &config,
            admission,
            |name| {
                // What keeps the delegate from being asked keeps it from launching, and is
                // reported by the steps that follow.
                let StartRequest {
                    delegate,
                    env,
                    billing,
                    ..
                } = request;
                let query = self.query(delegate, env, *billing, &config, &cwd);
                query.ok()?.runs(&[name]).remove(name)
            },
        )?;
        self.refuse_writable_policy(&delegate, &cwd)?;
        let mcp_servers = config.requested_mcp_servers(delegate.vendor(), &request.mcp_servers)?;
        // Refused before anything is written: a key the request carries would be recorded.
        if let Some(NamedProvider { id, provider }) = &opencode_provider
            && let Some(name) = &provider.api_key_env
            && request
                .env
                .keys()
                .any(|key| crate::config::canonical_env_name(key) == *name)
        {
            return Err(DelegateError::Environment(format!(
                "`{name}` cannot be set per request: it holds the key of the opencode provider \
                 `{id}`, which agentmux reads from the machine's environment alone."
            ))
            .into());
        }
        let images = attachment::read(&request.attachments)?;
        let run_id = self.create_run_dir()?;
        let meta = Meta {
            env: request.env.clone(),
            run_id: run_id.clone(),
            delegate,
            rewritten_from,
            billing: Some(billing),
            opencode_provider,
            acp_agent,
            mcp_servers,
            // A store that runs Codex with `exec` says so for the follow-ups, whichever store
            // continues the consultation.
            force_codex_exec: request.force_codex_exec || self.codex_exec || self.driver.is_none(),
            cwd,
            retention: request.retention,
            created_at: Utc::now(),
            continues: admission
                .continuation()
                .map(|continuation| continuation.from.clone()),
            forked_from: admission.native_session().map(|session| ForkedFrom {
                origin: ForkOrigin::Session {
                    session: session.clone(),
                },
                // Codex does not say what the user's session has spent.
                session_totals: SessionTotals::default(),
            }),
        };
        let question = attachment::named(&request.question, &images);
        self.launch_first(&meta, &config, request.label.as_ref(), &images, |_| {
            let question = match admission.continuation() {
                None => question,
                Some(continuation) => {
                    continuation.brief_in(&self.continuation_dir(&run_id), &question)?
                }
            };
            Ok((with_turn_end_notice(&question), None))
        })?;
        self.status(&run_id)
    }

    /// Launch the first turn of the new consultation `meta` records, whose directory holds nothing
    /// yet, or remove that directory again.
    ///
    /// `prepare` writes what else the turn needs into the directory, and returns the question and
    /// the session the turn takes up.
    pub(super) fn launch_first(
        &self,
        meta: &Meta,
        config: &crate::config::Config,
        label: Option<&RunLabel>,
        images: &[Image],
        prepare: impl FnOnce(&Path) -> Result<(String, Option<FromSession>), RunError>,
    ) -> Result<(), RunError> {
        let dir = self.run_dir(&meta.run_id);
        let started = prepare(&dir).and_then(|(question, from_session)| {
            write_json(&dir.join("meta.json"), meta)?;
            let first = NextTurn {
                delegate: &meta.delegate,
                index: 0,
                question: &question,
                images,
                from_session: from_session.as_ref(),
                label,
            };
            self.lock(&meta.run_id)?
                .launch_turn(meta, &first, Resolution::Configured(config))
        });
        if started.is_err() {
            std::fs::remove_dir_all(&dir)
                .inspect_err(|err| {
                    tracing::warn!(
                        ?err,
                        path = %dir.display(),
                        "cannot remove a run that never started"
                    );
                })
                .ok();
        }
        started
    }

    /// Mint an id and claim its directory.
    ///
    /// The claim is the exclusive create: an id that already exists — eight random hex
    /// characters make that rare, not impossible — is not written over but drawn again.
    pub(super) fn create_run_dir(&self) -> Result<RunId, RunError> {
        let runs = self.runs_dir();
        create_private_dir(&runs)?;
        loop {
            let run_id = RunId::generate();
            let dir = runs.join(run_id.as_str());
            match reserve_dir(&dir) {
                Ok(()) => {
                    create_private_dir(&dir.join("turns"))?;
                    return Ok(run_id);
                }
                Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(source) => {
                    return Err(RunError::Io {
                        context: format!("creating {}", dir.display()),
                        source,
                    });
                }
            }
        }
    }

    /// Fill in whatever the configuration decides, so the record names what actually ran.
    ///
    /// The account, the isolation and the model are resolved once, here, rather than at each
    /// launch.
    /// A configuration edited mid-consultation would otherwise move a follow-up onto another
    /// identity — whose session it could not resume — silently change whether the delegate loads
    /// hooks, or answer the second half of one transcript with a different model.
    ///
    /// Isolation is pinned beside the account, because which file chose the account decides it.
    /// The account always leaves here resolved: the configured default by name, even one the
    /// configuration does not define, which the launch then refuses, or the CLI's own login when
    /// there is no default.
    ///
    /// The model is resolved through the machine's model rules: a rewrite is exchanged once, an
    /// effort the caller left unnamed is filled from the file's default for the model that runs,
    /// and stays unnamed — the CLI's own default — when the file has none.
    /// `runs` says what the CLI runs for a name it is launched with, as
    /// [`ModelRules::resolve`](crate::config::ModelRules::resolve) asks it.
    ///
    /// The permissions are filled from the machine file's defaults and held to its limits, and
    /// what the limits let run is what is recorded.
    ///
    /// The opencode provider is the one the model that runs selects, and the pricing is `billing`,
    /// what the caller asked for, as that provider or the account allows it.
    ///
    /// One that runs [as another did before](Admission::AsBefore) runs as that one's newest turn
    /// did, so neither an effort nor a permission it left to its CLI's own default is filled from
    /// the file's defaults now; only the model rules and the limits apply to it afresh.
    ///
    /// [`RunStore::models`] asks the same of every name it lists, so a refusal belongs here or in
    /// [`Delegate::admitted`], never in a check of the caller's own.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::ModelBlocked`] when the model that would run is blocked, and
    /// [`RunError::Delegate`] when the isolation or a permission exceeds the limits, a configured
    /// opencode provider does not declare the model, or the account or the provider refuses the
    /// pricing.
    pub(super) fn pin_defaults(
        &self,
        delegate: &Delegate,
        billing: Option<Billing>,
        config: &crate::config::Config,
        admission: Admission<'_>,
        runs: impl FnOnce(&ModelId) -> Option<RunningModel>,
    ) -> Result<Pinned, RunError> {
        let fill_defaults = !matches!(admission, Admission::AsBefore(_));
        let isolation = delegate.resolved_isolation(config);
        let mut pinned = delegate.clone();
        if pinned.account == AccountChoice::Default {
            // With no default, the CLI's own login, from now on, whatever default is added later.
            pinned.account = match config.default_account(pinned.vendor()) {
                None => AccountChoice::CliLogin,
                Some(default) => AccountChoice::Named(default.alias.clone()),
            };
        }
        let vendor = pinned.vendor();
        // A follow-up keeps what was pinned here, so only a new consultation can meet a block.
        let ResolvedModel {
            launched,
            rewritten_from,
            default_effort,
        } = config
            .model_rules(vendor)
            .resolve(&pinned.model, runs)
            .map_err(
                |RefusedModel {
                     model,
                     asked,
                     blocked,
                 }| RunError::ModelBlocked {
                    vendor,
                    model,
                    asked,
                    blocked,
                },
            )?;
        pinned.model = launched;
        if fill_defaults && pinned.effort.is_none() {
            pinned.effort = default_effort;
        }
        pinned.isolation = Some(isolation);
        if fill_defaults {
            pinned = pinned.with_default_permissions(config);
        }
        let delegate = pinned.held_to_limits(config)?;
        let opencode_provider = config.opencode.selected_by(&delegate)?;
        let acp_agent = config.acp_agent(&delegate)?;
        let billing = crate::delegate::resolve_identity(
            vendor,
            &delegate.account,
            config,
            &self.host_env,
            billing,
            opencode_provider.as_ref(),
        )?
        .billing;
        Ok(Pinned {
            delegate,
            rewritten_from,
            opencode_provider,
            acp_agent,
            billing,
        })
    }

    /// Continue a consultation with another question, in the delegate's own session.
    ///
    /// The run id does not change: a consultation is a conversation.
    /// Every choice recorded when it started is kept; see [`RunStore::follow_up_with`] for a
    /// follow-up that changes some.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::NotFound`] when there is no such consultation, and
    /// [`RunError::NotResumable`] when the previous turn is still running, was cancelled, never
    /// announced a session id, or ended without the delegate saying anything, and when the
    /// vendor no longer holds its session.
    pub fn follow_up(&self, run_id: &RunId, question: &str) -> Result<RunStatus, RunError> {
        self.follow_up_with(run_id, question, &[], PermissionOptions::default(), None)
    }

    /// Continue a consultation with a question and the images at `attachments`, with the isolation
    /// or permissions `overrides` names in place of the ones its newest turn ran with, and `label`
    /// in place of its newest turn's label.
    ///
    /// What `overrides` leaves out keeps what the newest turn ran with, or what `start` recorded
    /// for a turn launched before agentmux kept that; the machine file's defaults are not
    /// consulted again.
    /// Its current limits are, before every turn, so a limit tightened since the consultation
    /// began refuses this turn rather than letting it run past the owner's new ceiling.
    /// What the turn runs with is recorded with the turn, and the next follow-up starts from it;
    /// the consultation's own record, and the transcript header rendered from it, never change.
    /// So is the label, which the turns after it keep until another follow-up names one.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`RunStore::follow_up`], [`RunError::Delegate`] with
    /// [`DelegateError::NotForVendor`](crate::delegate::DelegateError::NotForVendor) for an override of another vendor, and with
    /// [`DelegateError::Permission`](crate::delegate::DelegateError::Permission) when the turn would exceed the current limits, and
    /// [`NotResumable::AgyIsolationChange`] for an agy consultation asked to change its
    /// isolation, before the turn is claimed.
    pub fn follow_up_with(
        &self,
        run_id: &RunId,
        question: &str,
        attachments: &[PathBuf],
        overrides: PermissionOptions,
        label: Option<&RunLabel>,
    ) -> Result<RunStatus, RunError> {
        let images = attachment::read(attachments)?;
        let question = attachment::named(question, &images);
        // Asked before the lock, which would otherwise leave a lock file for a run that is not
        // there.
        self.meta(run_id)?;
        {
            // Read, resolved, held and claimed under one lock, so the turn a follow-up was admitted
            // against is the one it continues and the one whose choices it starts from: nobody can
            // claim the next index, settle the newest turn differently, or launch one with other
            // permissions in between.
            // Published and settled under that same hold, so the turn being continued is committed
            // before the next one is claimed, and a waiter pinned to it can never be handed the
            // follow-up instead.
            let run = self.lock(run_id)?;
            let meta = self.meta(run_id)?;
            let state = run.fold_and_publish(&meta)?.state;
            let session = FromSession::Resume(Self::resumable_session(&meta, &state)?);
            let delegate = self.current_delegate(&meta, state.newest.map(|newest| newest.index))?;
            let (delegate, config) = self.prepare_follow_up(&meta, delegate, overrides)?;
            let index = u32::try_from(state.transcript.turns.len()).unwrap_or(u32::MAX);
            let next = NextTurn {
                delegate: &delegate,
                index,
                question: &question,
                images: &images,
                from_session: Some(&session),
                label,
            };
            run.launch_turn(&meta, &next, Resolution::Configured(&config))?;
        }
        self.status(run_id)
    }

    /// The delegate and configuration a follow-up of `meta`'s consultation launches with, from
    /// `delegate`, the one its newest turn ran as, and the caller's `overrides`.
    ///
    /// These are every refusal a follow-up has before it claims its turn, so `status` asks them
    /// too and advertises only a follow-up that would be accepted.
    pub(super) fn prepare_follow_up(
        &self,
        meta: &Meta,
        mut delegate: Delegate,
        overrides: PermissionOptions,
    ) -> Result<(Delegate, crate::config::Config), RunError> {
        delegate.isolation = Some(delegate.recorded_isolation());
        // Re-read each turn rather than cached at `start`: a follow-up hours later should see the
        // configuration as it is now, not as it was.
        let config = crate::config::Config::load(&self.host_env, &meta.cwd)?;
        if let Some(NamedProvider { id, provider }) = &meta.opencode_provider {
            let same = config.opencode.providers.get(id).is_some_and(|now| {
                now.base_url == provider.base_url && now.api_key_env == provider.api_key_env
            });
            if !same {
                return Err(NotResumable::OpencodeProviderChanged {
                    run_id: meta.run_id.clone(),
                    provider: id.clone(),
                }
                .into());
            }
        }
        let changed =
            |(name, server): &(&String, &Program)| config.mcp_servers.get(*name) != Some(*server);
        if let Some((server, _)) = meta.mcp_servers.iter().find(changed) {
            return Err(NotResumable::McpServerChanged {
                run_id: meta.run_id.clone(),
                server: server.clone(),
            }
            .into());
        }
        if let Some(agent) = &meta.acp_agent {
            let (name, _) = crate::vendor::acp::agent_and_model(&meta.delegate.model);
            if config.acp_agents.get(name) != Some(agent) {
                return Err(NotResumable::AcpAgentChanged {
                    run_id: meta.run_id.clone(),
                    agent: name.to_owned(),
                }
                .into());
            }
        }
        let ran_with = delegate.isolation;
        let delegate = delegate.with_options(overrides)?.held_to_limits(&config)?;
        self.refuse_writable_policy(&delegate, &meta.cwd)?;
        match delegate.permissions {
            // Isolation decides which home agy runs in, and so where its conversation is kept.
            Permissions::Agy { .. } if delegate.isolation != ran_with => {
                return Err(NotResumable::AgyIsolationChange {
                    run_id: meta.run_id.clone(),
                }
                .into());
            }
            Permissions::Claude(_)
            | Permissions::Codex(_)
            | Permissions::Agy { .. }
            | Permissions::Pi { .. }
            | Permissions::Opencode
            | Permissions::Acp => {}
        }
        Ok((delegate, config))
    }

    /// The delegate a consultation's next turn starts from: the consultation's own, with the
    /// isolation and permissions its turn at `newest` ran with.
    ///
    /// What `start` recorded stands for a run with no turn yet, and for a turn launched before
    /// agentmux kept that; see [`Delegate::with_settings_of`] for what a turn's record may change.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] or [`RunError::CorruptRecord`] when that turn's launch record
    /// cannot be read.
    pub(super) fn current_delegate(
        &self,
        meta: &Meta,
        newest: Option<u32>,
    ) -> Result<Delegate, RunError> {
        let Some(index) = newest else {
            return Ok(meta.delegate.clone());
        };
        let ran_as =
            read_json::<InvocationRecord>(&self.turn_dir(&meta.run_id, index).invocation())?
                .and_then(|record| record.delegate);
        Ok(match ran_as {
            Some(ran_as) => meta.delegate.clone().with_settings_of(&ran_as),
            None => meta.delegate.clone(),
        })
    }

    /// What a consultation's turn at `index` is for: the label it was given, or else the one the
    /// latest turn before it was given, or `None` when no turn up to it was given one.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] or [`RunError::CorruptRecord`] when a launch record it reads
    /// cannot be read.
    pub(super) fn label_of_turn(
        &self,
        run_id: &RunId,
        index: u32,
    ) -> Result<Option<RunLabel>, RunError> {
        for index in (0..=index).rev() {
            let record = read_json::<InvocationRecord>(&self.turn_dir(run_id, index).invocation())?;
            if let Some(label) = record.and_then(|record| record.label) {
                return Ok(Some(label));
            }
        }
        Ok(None)
    }

    /// What a settled turn is for: what `status` and `list` say of the newest turn, said of any
    /// one.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] or [`RunError::CorruptRecord`] when a launch record it reads
    /// cannot be read.
    pub fn turn_label(&self, settled: &SettledTurn) -> Result<Option<RunLabel>, RunError> {
        self.label_of_turn(settled.run_id(), settled.turn_index())
    }

    /// Who a settled turn ran as: what `status` and `list` say of the newest turn, said of any
    /// one.
    ///
    /// Read from that turn's own launch record and the consultation's, so a later turn neither
    /// changes nor fails the answer, which is what a wait pinned to an earlier turn reports.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] or [`RunError::CorruptRecord`] when that turn's launch record
    /// cannot be read.
    pub fn turn_delegate(&self, meta: &Meta, settled: &SettledTurn) -> Result<Delegate, RunError> {
        self.current_delegate(meta, Some(settled.turn_index()))
    }

    /// The session a follow-up would continue, or why there is none.
    ///
    /// The one predicate behind both `follow_up` and `status.resumable`, so what is advertised
    /// and what is accepted cannot drift apart.
    /// Every condition is evidence rather than a rule about failure categories: a session was
    /// announced, the delegate said something worth continuing, and the newest turn is finished
    /// and was not interrupted mid-thought.
    /// A consultation in which the delegate never said anything is not continued whatever its
    /// outcome; one that has, and whose newest turn was refused — a rate limit, say — is merely
    /// paused, and its session is still there to continue.
    /// A reply the CLI wrote out late is only ever recovered into the newest turn, so allowing a
    /// follow-up here cannot let one land above the turn that followed it.
    ///
    /// A session the delegate could not save is not continued either: the CLI would be asked to
    /// resume a conversation it never wrote down.
    ///
    /// Whether the vendor still holds the session is asked after this, by
    /// [`RunStore::refuse_unheld_session`], because it reads the vendor's store.
    pub(super) fn resumable_session(
        meta: &Meta,
        state: &RunState,
    ) -> Result<SessionRef, NotResumable> {
        let run_id = &meta.run_id;
        let outcome = state.transcript.outcome();
        if !outcome.is_terminal() {
            return Err(NotResumable::StillRunning {
                run_id: run_id.clone(),
            });
        }
        if outcome == Outcome::Cancelled {
            return Err(NotResumable::Cancelled {
                run_id: run_id.clone(),
            });
        }
        if let Some(store) = state.unsaved_session_store() {
            return Err(NotResumable::SessionNotSaved {
                run_id: run_id.clone(),
                store: store.to_path_buf(),
            });
        }
        // Settled, so the turn being continued is committed, with the reply its CLI wrote on the
        // way out, before another turn is claimed after it; and exited, because a turn a
        // cancellation froze is settled while a delegate that survived it may still be saving.
        if state
            .newest
            .is_some_and(|newest| !(newest.settled && newest.delegate_gone))
        {
            return Err(NotResumable::AwaitingDelegateExit {
                run_id: run_id.clone(),
            });
        }
        // A fork's session holds what the delegate said before the fork.
        if !state.transcript.has_delegate_content() && meta.forked_from.is_none() {
            return Err(NotResumable::NothingSaid {
                run_id: run_id.clone(),
                state: outcome.state(),
            });
        }
        state
            .session
            .clone()
            .ok_or_else(|| NotResumable::NoSession {
                run_id: run_id.clone(),
            })
    }

    /// Refuse to resume `session` once the session store in `config_dir`, the configuration
    /// directory its resume would run with, no longer holds it.
    ///
    /// Asked of a session [`RunStore::resumable_session`] admitted.
    /// Only a search that completed without finding the session refuses, as
    /// [`Vendor::holds_session`] decides it; one that could not be completed is no evidence either
    /// way, and neither is a directory that could not be resolved, `None`, or a vendor that keeps
    /// no store.
    pub(super) fn refuse_unheld_session(
        meta: &Meta,
        config_dir: Option<&Path>,
        session: &SessionRef,
    ) -> Result<(), NotResumable> {
        let vendor = meta.delegate.vendor();
        let store = config_dir.and_then(|dir| vendor.session_store(dir));
        match store.map(|store| (vendor.holds_session(&store, session), store)) {
            Some((Ok(false), store)) => Err(NotResumable::SessionUnavailable {
                run_id: meta.run_id.clone(),
                store,
            }),
            Some((Ok(true) | Err(_), _)) | None => Ok(()),
        }
    }

    /// Why a follow-up of `meta`'s consultation, continuing `session` as `delegate`, the
    /// delegate its newest turn ran as, would be refused, checked as the follow-up checks it but
    /// without claiming or launching anything.
    pub(super) fn refuse_follow_up(
        &self,
        meta: &Meta,
        delegate: Delegate,
        session: &SessionRef,
        previous: Option<u32>,
    ) -> Result<(), RunError> {
        let (delegate, config) =
            self.prepare_follow_up(meta, delegate, PermissionOptions::default())?;
        let Admitted {
            delegate,
            env,
            isolation,
            account_config_dir,
            ..
        } = Resolution::Configured(&config).resolve(&delegate, meta, &self.host_env)?;
        let config_dir = if delegate.vendor() == Vendor::Agy {
            self.agy_follow_up_dir(
                meta,
                previous,
                &env,
                isolation,
                account_config_dir.as_deref(),
            )?
        } else {
            child_config_dir(delegate.vendor(), &env, &meta.cwd)
        };
        Ok(Self::refuse_unheld_session(
            meta,
            config_dir.as_deref(),
            session,
        )?)
    }

    /// Resolve agy's configuration for a follow-up before preparing its home or login.
    fn agy_follow_up_dir(
        &self,
        meta: &Meta,
        previous: Option<u32>,
        env: &BTreeMap<String, String>,
        isolation: Isolation,
        account_home: Option<&Path>,
    ) -> Result<Option<PathBuf>, RunError> {
        let directory = agy::planned_config_dir(env, isolation, Some(&self.root), account_home)?
            .map(|dir| meta.cwd.join(dir));
        if let Some(index) = previous
            && let Some(previous_dir) =
                read_json::<InvocationRecord>(&self.turn_dir(&meta.run_id, index).invocation())?
                    .and_then(|record| record.config_dir)
            && directory.as_ref() != Some(&previous_dir)
        {
            return Err(NotResumable::AgyHomeChanged {
                run_id: meta.run_id.clone(),
            }
            .into());
        }
        Ok(directory)
    }

    /// Refuse a turn that begins with a session agentmux did not start, unless it runs over the
    /// Codex app-server, before any vendor's home or login is touched.
    fn refuse_native_fork(
        &self,
        meta: &Meta,
        next: &NextTurn<'_>,
        admitted: &Admitted,
    ) -> Result<(), DelegateError> {
        if meta.native_source(next.index).is_none() {
            return Ok(());
        }
        let vendor = admitted.delegate.vendor();
        let app_server = codex::app_server_driver(
            self.driver.as_ref().map(super::Executable::path),
            admitted.isolation,
            meta.force_codex_exec || self.codex_exec,
        );
        if vendor == Vendor::Codex && app_server.is_some() {
            Ok(())
        } else {
            Err(DelegateError::NoNativeFork(vendor))
        }
    }

    /// Check the agy session before any login is written to its home.
    fn check_agy_resume(
        &self,
        meta: &Meta,
        next: &NextTurn<'_>,
        admitted: &Admitted,
    ) -> Result<Option<PathBuf>, RunError> {
        let Some(from) = next
            .from_session
            .filter(|_| admitted.delegate.vendor() == Vendor::Agy)
        else {
            return Ok(None);
        };
        let directory = self.agy_follow_up_dir(
            meta,
            next.index.checked_sub(1),
            &admitted.env,
            admitted.isolation,
            admitted.account_config_dir.as_deref(),
        )?;
        Self::refuse_unheld_session(meta, directory.as_deref(), from.session())?;
        Ok(directory)
    }

    /// Refuse a `delegate` that may write its working directory `cwd` when that holds agentmux's
    /// machine file, where one would be read, or its state directory.
    ///
    /// Claude may also edit the directory `--add-dir` grants a consultation that continues
    /// another, which holds only that consultation's own copy of the other's transcript.
    /// Every symlink on the way to the machine file or the state directory counts where the link
    /// is, which a writer could replace, and where it points.
    /// Codex's own writable roots are not checked here but pinned: see [`Self::codex_temp_roots`].
    pub(super) fn refuse_writable_policy(
        &self,
        delegate: &Delegate,
        cwd: &Path,
    ) -> Result<(), RunError> {
        if !delegate.writes_working_directory() {
            return Ok(());
        }
        let dir = resolved(cwd);
        let store = resolved(&self.root);
        let (store_links, machine_files) = self.protected_locations();
        let refusal = |held: &Path, what| RunError::WorkingDirectoryHoldsPolicy {
            vendor: delegate.vendor(),
            cwd: dir.clone(),
            held: held.to_path_buf(),
            what,
        };
        // Inside the store too: there a delegate rewrites runs' records.
        if dir.starts_with(&store) {
            return Err(refusal(&store, "agentmux's state directory"));
        }
        if let Some(held) = store_links.iter().find(|path| path.starts_with(&dir)) {
            return Err(refusal(held, "agentmux's state directory"));
        }
        if let Some(held) = machine_files.iter().find(|path| path.starts_with(&dir)) {
            return Err(refusal(held, "where agentmux reads its machine file"));
        }
        Ok(())
    }

    /// Where a write would change agentmux's state directory, and where it would change a machine
    /// file it reads, each resolved and with every link on the way.
    fn protected_locations(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let machine_files = crate::config::Config::machine_file_locations(&self.host_env)
            .iter()
            .flat_map(|path| locations(path))
            .collect();
        (locations(&self.root), machine_files)
    }

    /// Which of the temporary directories Codex's `workspace_write` adds overlap any of
    /// [`Self::protected_locations`], with `TMPDIR` as the child's environment `child_env` sets it.
    ///
    /// Overlap runs both ways, as for the working directory: a temporary directory inside the
    /// state directory would make its records writable too.
    fn codex_temp_roots(
        &self,
        child_env: &BTreeMap<String, String>,
    ) -> crate::vendor::codex::CodexTempRoots {
        let (store, machine_files) = self.protected_locations();
        let overlaps = |root: &Path| {
            let root = resolved(root);
            store
                .iter()
                .chain(&machine_files)
                .any(|path| path.starts_with(&root) || root.starts_with(path))
        };
        crate::vendor::codex::CodexTempRoots {
            slash_tmp: cfg!(unix) && overlaps(Path::new("/tmp")),
            tmpdir: child_env
                .get("TMPDIR")
                .filter(|tmpdir| !tmpdir.is_empty())
                .is_some_and(|tmpdir| overlaps(Path::new(tmpdir))),
        }
    }

    /// Refuse a launch for the reasons that belong to this process rather than to any run.
    ///
    /// Both are settled before anything is written, because neither can change while the process
    /// lives: agentmux inside a delegate spawns nothing, and a narrowed store spawns nothing of a
    /// denied vendor.
    pub(super) fn refuse_to_spawn(&self, vendor: Vendor) -> Result<(), RunError> {
        if self.running_inside_a_delegate()? {
            return Err(RunError::Recursive);
        }
        if self.denied.contains(&vendor) {
            return Err(RunError::VendorDenied { vendor });
        }
        Ok(())
    }

    /// Refuse to launch anything once an agentmux executable this store launches from has been
    /// replaced, rather than launch a child that fails once started.
    pub(super) fn refuse_replaced_executables(&self) -> Result<(), RunError> {
        self.supervisor
            .iter()
            .chain(&self.driver)
            .try_for_each(super::Executable::refuse_if_replaced)
    }
}

impl LockedRun<'_> {
    /// Spawn one turn's delegate.
    ///
    /// The refusals are repeated here rather than left to `start` alone because this is the one
    /// place a child is actually spawned.
    /// `follow_up` and anything added later are then covered by construction rather than by
    /// remembering: a consultation begun from a terminal is not a way to drive a denied vendor
    /// from a server, because its follow-up spawns the same delegate again from here.
    ///
    /// An automatic resume is the one turn they do not apply to.
    /// It continues a consultation a caller's launch already admitted, and is made by that
    /// launch's own supervisor, whose environment carries the delegate marker it hands on, so the
    /// recursion guard would refuse it for the marker it set itself.
    /// Only [`super::auto_resume`] builds a [`Resolution::Inherited`], from a plan that admitted
    /// launch wrote.
    pub(super) fn launch_turn(
        &self,
        meta: &Meta,
        next: &NextTurn<'_>,
        resolution: Resolution<'_>,
    ) -> Result<(), RunError> {
        self.launch_turn_from(meta, next, resolution, None)
    }

    pub(super) fn launch_turn_from(
        &self,
        meta: &Meta,
        next: &NextTurn<'_>,
        resolution: Resolution<'_>,
        queued: Option<uuid::Uuid>,
    ) -> Result<(), RunError> {
        let NextTurn {
            delegate, index, ..
        } = *next;
        if let Resolution::Configured(_) = resolution {
            self.store.refuse_to_spawn(delegate.vendor())?;
        }
        // The run may have been swept or removed while this caller waited for the lock, and a
        // turn launched into a directory with no metadata would be a child nothing can reach.
        if !self.store.run_dir(&self.run_id).join("meta.json").is_file() {
            return Err(RunError::NotFound(self.run_id.clone()));
        }
        let turn = self.store.turn_dir(&self.run_id, index);
        claim_turn(&turn, index, &self.run_id)?;
        // A claim that does not end in a running child is given back, so a refused follow-up
        // does not leave a phantom failed turn in the transcript.
        let launched = (|| {
            if let Some(id) = queued {
                write_json(&turn.queued_follow_up(), &id)?;
            }
            self.store.launch_into(&turn, meta, next, resolution)
        })();
        if launched.is_err() {
            std::fs::remove_dir_all(&turn.root)
                .inspect_err(|err| {
                    tracing::warn!(
                        ?err,
                        path = %turn.root.display(),
                        "cannot give back a turn claim"
                    );
                })
                .ok();
        }
        launched
    }
}

/// `vendor`'s configuration directory as its child, launched in `cwd` with `env`, resolves it: a
/// relative one from the child's own working directory, not from this process's.
fn child_config_dir(vendor: Vendor, env: &BTreeMap<String, String>, cwd: &Path) -> Option<PathBuf> {
    vendor.config_dir(env).map(|dir| cwd.join(dir))
}

/// The session store of a `vendor` delegate with `config_dir` that this process cannot write to,
/// warned of for turn `index` of `meta`'s consultation.
///
/// A delegate inherits whatever confines this process, so a session store this process cannot
/// write to is one the delegate cannot save into, and a follow-up would resume a session that was
/// never kept.
fn unsaved_session_store(
    vendor: Vendor,
    config_dir: Option<&Path>,
    meta: &Meta,
    index: u32,
) -> Option<PathBuf> {
    let store = config_dir
        .and_then(|dir| vendor.session_store(dir))
        .filter(|store| !can_create_files_in(store))?;
    tracing::warn!(
        run_id = %meta.run_id,
        turn = index,
        store = %store.display(),
        "the delegate cannot save its session there, so this consultation cannot be followed up",
    );
    Some(store)
}

/// Write the plan a turn's driver runs under, if it has one, where that driver reads it.
fn write_driver_plan(turn: &TurnDir, plan: Option<&DriverPlan>) -> Result<(), RunError> {
    match plan {
        None => Ok(()),
        Some(DriverPlan::Agy(plan)) => write_json(&turn.agy_plan_path(), plan),
        Some(DriverPlan::Codex(plan)) => write_json(&turn.app_server_plan_path(), plan),
        Some(DriverPlan::Pi(plan)) => write_json(&turn.pi_plan_path(), plan),
        Some(DriverPlan::Opencode(plan)) => write_json(&turn.opencode_plan_path(), plan),
        Some(DriverPlan::Acp(plan)) => write_json(&turn.acp_plan_path(), plan),
    }
}

impl RunStore {
    /// What `invocation`, the CLI of a `vendor` delegate, says its version is.
    ///
    /// opencode is never asked: it sets up its home before it reads `--version`, so it would write
    /// into the user's own, and its driver checks the release in the consultation's home instead.
    /// An ACP agent is not either: it need not know the option, and says its version as it starts.
    fn cli_version(&self, vendor: Vendor, invocation: &Invocation, cwd: &Path) -> Option<String> {
        (!matches!(vendor, Vendor::Opencode | Vendor::Acp))
            .then(|| self.launcher.version(invocation, cwd))
            .flatten()
    }

    /// Refuse an agy builder where agy's terminal sandbox cannot start, which would refuse every
    /// command it ran.
    ///
    /// Asked before every such turn, as the version is: a profile the owner installs, or one an agy
    /// upgrade no longer matches, changes the answer without anything agentmux could watch.
    fn refuse_unstartable_agy_sandbox(
        &self,
        permissions: &Permissions,
        invocation: &Invocation,
    ) -> Result<(), RunError> {
        let builds = matches!(
            permissions,
            Permissions::Agy {
                sandbox: SandboxMode::WorkspaceWrite
            }
        );
        if !builds {
            return Ok(());
        }
        self.launcher
            .agy_sandbox_unavailable(invocation)
            .map_or(Ok(()), |reason| {
                Err(RunError::AgySandboxUnavailable { reason })
            })
    }

    /// The temporary roots a Codex delegate that writes its working directory may write, decided
    /// from `env`, the environment the child gets, which `[launch.env]`, an account or the
    /// request may have changed from this process's; none for any other delegate.
    fn codex_temp_for(
        &self,
        delegate: &Delegate,
        env: &BTreeMap<String, String>,
    ) -> crate::vendor::codex::CodexTempRoots {
        if delegate.vendor() == Vendor::Codex && delegate.writes_working_directory() {
            self.codex_temp_roots(env)
        } else {
            crate::vendor::codex::CodexTempRoots::default()
        }
    }

    /// Prepare a claimed turn and launch its delegate.
    pub(super) fn launch_into(
        &self,
        turn: &TurnDir,
        meta: &Meta,
        next: &NextTurn<'_>,
        resolution: Resolution<'_>,
    ) -> Result<(), RunError> {
        let NextTurn {
            delegate,
            index,
            question,
            images,
            from_session,
            label,
        } = *next;
        // Asked of the consultation's vendor, as its supervisor asks when it picks the file.
        let images = write_question(turn, index, meta.delegate.vendor(), question, images)?;

        let read_dirs = self.read_dirs(meta);
        let plan = TurnPlan {
            question_path: &turn.question(),
            last_message_path: &turn.last_message(),
            from_session,
            extra_env: &meta.env,
            billing: meta.billing,
            read_dirs: &read_dirs,
            cwd: &meta.cwd,
        };
        let admitted = resolution.resolve(delegate, meta, &self.host_env)?;
        self.refuse_native_fork(meta, next, &admitted)?;
        let agy_dir = self.check_agy_resume(meta, next, &admitted)?;
        let Admitted {
            delegate: admitted,
            env,
            billing,
            isolation,
            account_config_dir,
        } = admitted;

        let mut invocation = admitted.native(
            &plan,
            isolation,
            env,
            billing,
            Some(&self.root),
            account_config_dir.as_deref(),
        )?;
        // The store's own root, resolved, rather than whatever the host exported: an agentmux
        // started underneath this delegate has to open the same store to recognise the delegate
        // as its ancestor, and the platform default can differ between the two environments.
        invocation.set_state_dir_env(Self::STATE_DIR_ENV, &self.root);
        // Before anything runs or asks about the program, so all of it is about the same one.
        if admitted.vendor() == Vendor::Claude {
            crate::launch::resolve_npm_claude(&mut invocation);
        }
        // Asked of the environment the child gets, before anything is spawned.
        let config_dir =
            agy_dir.or_else(|| child_config_dir(admitted.vendor(), invocation.env(), &meta.cwd));
        // A resume of a session the vendor no longer holds is refused before it is paid for; the
        // caller gives the claimed turn back.
        if let Some(from) = from_session
            && admitted.vendor() != Vendor::Agy
        {
            Self::refuse_unheld_session(meta, config_dir.as_deref(), from.session())?;
        }
        // Asked of the delegate's own CLI before its vendor can put a driver in its place.
        let cli_version = self.cli_version(admitted.vendor(), &invocation, &meta.cwd);
        self.refuse_unstartable_agy_sandbox(&admitted.permissions, &invocation)?;
        // Asked after the version probe, which can take seconds, because an upgrade during it
        // would otherwise launch the new build with the plan this one writes; the caller gives
        // the claimed turn back.
        self.refuse_replaced_executables()?;
        let codex_temp = self.codex_temp_for(&admitted, invocation.env());
        let PreparedLaunch {
            invocation,
            mode: launch_mode,
            driver_plan,
            ..
        } = admitted.prepare(
            invocation,
            &LaunchRequest {
                turn,
                run_dir: &self.run_dir(&meta.run_id),
                cwd: &meta.cwd,
                read_dirs: &read_dirs,
                from_session,
                native_source: meta.native_source(index),
                isolation,
                cli_version: cli_version.as_deref(),
                supervisor: self.supervisor.is_some(),
                driver: self.driver.as_ref().map(super::Executable::path),
                agy_launch: resolution.agy_launch(),
                codex_exec: meta.force_codex_exec || self.codex_exec,
                opencode_provider: meta.opencode_provider.as_ref(),
                acp_agent: meta.acp_agent.as_ref(),
                mcp_servers: &meta.mcp_servers,
                opencode_config_dir: account_config_dir.as_deref(),
                codex_temp,
                images: &images,
            },
        )?;
        write_driver_plan(turn, driver_plan.as_ref())?;

        let unsaved_session_store =
            unsaved_session_store(admitted.vendor(), config_dir.as_deref(), meta, index);

        let record = InvocationRecord {
            program: invocation.program().to_owned(),
            args: invocation.args().to_vec(),
            env_keys: invocation.env().keys().cloned().collect(),
            cwd: meta.cwd.clone(),
            resumed_from: from_session.and_then(FromSession::resumed).cloned(),
            unsaved_session_store,
            launch_mode,
            billing: Some(invocation.billing()),
            config_dir,
            cli_version,
            agentmux_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            delegate: Some(delegate.clone()),
            auto_resume: resolution.attempt(),
            label: label.cloned(),
        };
        self.start_child(turn, meta, index, &invocation, &record)
    }

    /// Record the invocation and start the delegate, using a supervisor where configured.
    fn start_child(
        &self,
        turn: &TurnDir,
        meta: &Meta,
        index: u32,
        invocation: &Invocation,
        record: &InvocationRecord,
    ) -> Result<(), RunError> {
        // Even a failed launch retains the requested session and how the delegate was prepared.
        write_json(&turn.invocation(), record)?;

        // Under `agentmux mcp` this is the only visible record of what was spawned, and the
        // argument vector is the thing most worth seeing when a delegate misbehaves.
        // Environment values are deliberately absent: they carry credentials.
        tracing::info!(
            run_id = %meta.run_id,
            turn = index,
            program = invocation.program(),
            args = ?invocation.args(),
            cwd = %meta.cwd.display(),
            resumed = record.resumed_from.is_some(),
            automatic = record.auto_resume.is_some(),
            mode = ?record.launch_mode,
            billing = %invocation.billing(),
            "launching delegate",
        );
        if let Some(supervisor) = &self.supervisor {
            return self.launch_supervisor(turn, meta, index, invocation, supervisor.path());
        }
        let launched = self.launcher.launch(&LaunchSpec {
            invocation,
            cwd: &meta.cwd,
            input: LaunchInput::Question(&turn.stdin(meta.delegate.vendor())),
            events: &turn.events(),
            stderr: &turn.stderr(),
        })?;
        let recorded = write_json(
            &turn.launch(),
            &LaunchRecord {
                launched,
                started_at: Utc::now(),
            },
        );
        if let Err(error) = recorded {
            // A child nothing records is a child nothing can ever stop; better to stop it now,
            // while the handle is still warm, than to leave it billing behind a failed write.
            self.launcher.terminate(launched);
            self.launcher.kill(launched);
            return Err(error);
        }
        tracing::debug!(run_id = %meta.run_id, turn = index, pid = launched.pid, "delegate running");
        Ok(())
    }

    /// Launch the turn's supervisor, which starts `delegate` itself, and record it.
    ///
    /// The plan names what to run and the launch it belongs to; the environment travels as the
    /// supervisor's own, so nothing secret is written down and nothing is resolved twice.
    /// The supervisor waits on the run's lock, which the caller holds until the record below is
    /// written, and starts nothing unless that record names it and its launch.
    /// Everything that fails from here on is a turn that failed, kept with its evidence.
    fn launch_supervisor(
        &self,
        turn: &TurnDir,
        meta: &Meta,
        index: u32,
        delegate: &Invocation,
        supervisor: &Path,
    ) -> Result<(), RunError> {
        let launch_id = uuid::Uuid::new_v4().simple().to_string();
        let plan_path = turn.supervisor_plan_path();
        write_json(
            &plan_path,
            &SupervisorPlan {
                store_root: self.root.clone(),
                run_id: meta.run_id.clone(),
                turn_index: index,
                launch_id: launch_id.clone(),
                producer: ProducerCommand {
                    program: delegate.program().to_owned(),
                    args: delegate.args().to_vec(),
                    cwd: meta.cwd.clone(),
                    billing: delegate.billing(),
                },
                auto_resume: self.auto_resume.map(|policy| AutoResumePlan {
                    policy,
                    supervisor: supervisor.to_path_buf(),
                    // Named only when Codex turns are driven, the meaning an earlier agentmux
                    // reading this plan gives it.
                    codex_driver: self
                        .driver
                        .as_ref()
                        .filter(|_| !self.codex_exec)
                        .map(|driver| driver.path().to_path_buf()),
                    driver: self
                        .driver
                        .as_ref()
                        .map(|driver| driver.path().to_path_buf()),
                }),
            },
        )?;
        let mut invocation = delegate.clone();
        invocation.set_driver_command(supervisor, super::SUPERVISE_SUBCOMMAND, &plan_path);
        // Its stdout and stderr are its own log, never the capture.
        let log = turn.supervisor_log();
        let launched = self.launcher.launch(&LaunchSpec {
            invocation: &invocation,
            cwd: &meta.cwd,
            input: LaunchInput::Question(&turn.question()),
            events: &log,
            stderr: &log,
        })?;
        let recorded = write_json(
            &turn.supervisor(),
            &SupervisorRecord {
                launch_id,
                launched,
                started_at: Utc::now(),
                phase: SupervisorPhase::Prepared,
            },
        );
        if let Err(error) = recorded {
            // Unrecorded, it would start nothing, but it is stopped rather than left to find out.
            self.launcher.terminate(launched);
            self.launcher.kill(launched);
            return Err(error);
        }
        tracing::debug!(
            run_id = %meta.run_id,
            turn = index,
            pid = launched.pid,
            "supervisor running"
        );
        Ok(())
    }
}

/// Write turn `index`'s question, and beside it the record a `vendor` CLI reads in its place when
/// it reads one, which the transcript never shows, and the images that go with it.
fn write_question(
    turn: &TurnDir,
    index: u32,
    vendor: Vendor,
    question: &str,
    images: &[Image],
) -> Result<Vec<KeptImage>, RunError> {
    std::fs::write(turn.question(), question)
        .map_err(RunError::io(format!("writing turn {index} question")))?;
    if let Some(encode) = vendor.question_encoder() {
        std::fs::write(turn.encoded_question(), encode(question)).map_err(RunError::io(
            format!("writing turn {index} encoded question"),
        ))?;
    }
    attachment::keep(turn, images)
        .map_err(RunError::io(format!("keeping turn {index}'s attachments")))
}

/// Claim a turn index by creating its directory.
///
/// Creating the directory *is* the claim, and it has to fail if someone else already made it:
/// two callers that both fold a one-turn consultation both choose index 1, and with a
/// forgiving create they would both launch a paid child into the same capture file.
///
/// A directory that exists but holds neither a launch nor an exit record was claimed by a
/// caller that died before recording its child.
/// Under the lock nobody else can be between those two steps, so such a claim is abandoned
/// and is taken over rather than left to block every follow-up for good; its files are set
/// aside, because a child spawned in that window may still be writing to them.
pub(super) fn claim_turn(turn: &TurnDir, index: u32, run_id: &RunId) -> Result<(), RunError> {
    let claim = |source: std::io::Error| RunError::Io {
        context: format!("reserving turn {index}"),
        source,
    };
    match reserve_dir(&turn.root) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {
            let recorded = read_json::<LaunchRecord>(&turn.launch())?.is_some()
                || read_json::<ExitRecord>(&turn.exit())?.is_some()
                || read_json::<SupervisorRecord>(&turn.supervisor())?.is_some();
            if recorded {
                return Err(RunError::TurnAlreadyClaimed {
                    run_id: run_id.clone(),
                    turn: index.saturating_add(1),
                });
            }
            // Set aside rather than deleted: the caller that died may have spawned its child
            // first, and that child is still writing into these files.
            // A name no fold walks keeps them out of the consultation and keeps them for a human.
            let aside = turn
                .root
                .with_extension(format!("abandoned.{}", uuid::Uuid::new_v4().simple()));
            tracing::warn!(%run_id, turn = index, aside = %aside.display(), "taking over an abandoned turn claim");
            std::fs::rename(&turn.root, &aside).map_err(claim)?;
            reserve_dir(&turn.root).map_err(claim)
        }
        Err(source) => Err(claim(source)),
    }
}

/// Whether this process can create files where a delegate would save its session.
///
/// Asked the way the CLI will: by creating a file in the store when it is there, and the store
/// itself when the CLI has not made it yet — a sandbox that grants the store alone must pass,
/// and probing the directory above it would refuse exactly that grant. A store whose parent does
/// not exist says nothing about confinement, because the CLI is simply not set up there, and
/// neither does any failure other than a permission or read-only refusal, so only those count as
/// "no". Whatever the probe creates is removed at once, and its name says who left it should
/// that ever fail.
pub(super) fn can_create_files_in(store: &Path) -> bool {
    let attempt = if store.is_dir() {
        let probe = store.join(format!(
            ".agentmux-write-probe-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .map(|file| {
                // Closed first, since Windows cannot remove a file that is still open.
                // ast-grep-ignore: no-explicit-drop
                drop(file);
                std::fs::remove_file(&probe)
                    .inspect_err(|err| {
                        tracing::warn!(
                            ?err,
                            path = %probe.display(),
                            "cannot remove a write probe"
                        );
                    })
                    .ok();
            })
    } else {
        std::fs::create_dir(store).map(|()| {
            std::fs::remove_dir(store)
                .inspect_err(|err| {
                    tracing::warn!(?err, path = %store.display(), "cannot remove a write probe");
                })
                .ok();
        })
    };
    match attempt {
        Ok(()) => true,
        Err(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
    }
}

/// `path` resolved as the kernel resolves it, a component at a time, following every symlink it
/// crosses, those inside a link's target too.
///
/// Returns where it leads and where each link it crossed is: a link can be replaced where it is,
/// which changes where the path leads without touching where it led.
/// From the first component that does not exist, the rest is kept as written, `..` included,
/// since what it leads to is decided only once that component is created.
/// Both are canonical as far as they exist, so that two spellings of one place compare equal.
/// After 40 links, as many as Linux follows, the rest is kept as written.
fn resolve(path: &Path) -> (PathBuf, Vec<PathBuf>) {
    let mut pending: std::collections::VecDeque<PathBuf> = path
        .components()
        .map(|part| PathBuf::from(part.as_os_str()))
        .collect();
    let mut current = PathBuf::new();
    let mut links = Vec::new();
    while let Some(part) = pending.pop_front() {
        if part.has_root() || part.as_os_str() == std::path::Component::CurDir.as_os_str() {
            current.push(part);
            continue;
        }
        if part.as_os_str() == std::path::Component::ParentDir.as_os_str() {
            current.pop();
            continue;
        }
        let next = current.join(&part);
        match std::fs::read_link(&next) {
            Ok(target) if links.len() < 40 => {
                links.push(canonical(&current).join(&part));
                if target.is_absolute() {
                    current = PathBuf::new();
                }
                for part in target.components().rev() {
                    pending.push_front(PathBuf::from(part.as_os_str()));
                }
            }
            // Missing only when the filesystem says so: a component whose metadata is denied
            // still counts as there.
            Err(_)
                if std::fs::symlink_metadata(&next)
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
            {
                current = next;
                current.extend(pending.drain(..));
                break;
            }
            _ => current = next,
        }
    }
    (canonical(&current), links)
}

/// `path` canonical as far as it exists, with the rest appended as written.
fn canonical(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return rest.iter().rev().fold(real, |path, part| path.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Where `path` leads, its symlinks followed.
fn resolved(path: &Path) -> PathBuf {
    resolve(path).0
}

/// Every place a write would change what `path` leads to: where it leads, and where each link on
/// the way is.
fn locations(path: &Path) -> Vec<PathBuf> {
    let (leads_to, mut links) = resolve(path);
    links.push(leads_to);
    links
}

/// `path` without the `\\?\` prefix Windows canonicalisation puts on a disk path, which the
/// CLIs a delegate runs would be handed as is; any other path is returned unchanged.
///
/// Kept when a component ends in `.` or a space, which the ordinary spelling would drop and so
/// name another directory.
pub(crate) fn plain(path: PathBuf) -> PathBuf {
    if cfg!(windows)
        && let Some(disk) = path.to_str().and_then(|text| text.strip_prefix(r"\\?\"))
        && disk.get(1..2) == Some(":")
        && !disk
            .split('\\')
            .any(|part| part.ends_with('.') || part.ends_with(' '))
    {
        return PathBuf::from(disk);
    }
    path
}
