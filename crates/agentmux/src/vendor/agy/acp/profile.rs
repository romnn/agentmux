use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::delegate::SandboxMode;

use super::Plan;

/// The profile agy runs a turn on.
///
/// Its path is the same for every turn of a consultation, because agy records what it keeps in
/// `brain`, an attached image included, by its path through here.
/// The turns after read it back from there, the ones that run without ACP and this profile too, so
/// the link to `brain` stays when the turn ends, and everything else goes.
pub(super) struct Profile {
    directory: PathBuf,
    /// The user's or the isolated home's, which holds what agy keeps.
    brain: PathBuf,
}

impl Profile {
    /// Leave the profile holding the link to `brain` alone, whatever an earlier turn left there.
    ///
    /// The link is there afterwards even when something else could not be removed.
    fn reset(&self) -> io::Result<()> {
        let removed = match std::fs::remove_dir_all(&self.directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        };
        std::fs::create_dir_all(self.config())?;
        let link = self.config().join("brain");
        if !link.exists() {
            link_dir(&self.brain, &link)?;
        }
        removed
    }

    fn config(&self) -> PathBuf {
        self.directory.join("antigravity-cli")
    }

    pub(super) fn open(plan: &Plan) -> io::Result<Self> {
        let profile = Self {
            directory: plan.run_dir.join("agy-profile"),
            brain: plan.profile.join("brain"),
        };
        std::fs::create_dir_all(&profile.brain)?;
        profile.reset()?;
        let config = profile.config();
        std::fs::create_dir(profile.directory.join("tmp"))?;

        // ACP reads settings from disk, including when a headless flag supplied an override.
        let mut settings = super::super::read_settings(&plan.profile.join("settings.json"))?;
        let enforced: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&plan.settings).map_err(io::Error::other)?;
        settings.extend(enforced);
        std::fs::write(
            config.join("settings.json"),
            serde_json::to_vec(&settings).map_err(io::Error::other)?,
        )?;
        super::super::carry_login(&plan.profile, &config).map_err(io::Error::other)?;

        // Use the same native conversations for ACP and headless resumes.
        let conversations = plan.profile.join("conversations");
        std::fs::create_dir_all(&conversations)?;
        link_dir(&conversations, &config.join("conversations"))?;
        if let Some(parent) = plan.profile.parent() {
            let shared = parent.join("config");
            if shared.is_dir() {
                link_dir(&shared, &profile.directory.join("config"))?;
            }
        }
        Ok(profile)
    }

    pub(super) fn environment(&self) -> BTreeMap<String, String> {
        // AGY can write directly into its temporary directory without asking.
        // Keep that directory private to the turn, away from checkouts under the host's temp root.
        let scratch = self.directory.join("tmp");
        ["TMPDIR", "TMP", "TEMP"]
            .map(|name| (name.to_owned(), scratch.to_string_lossy().into_owned()))
            .into()
    }

    pub(super) fn args(&self, sandbox: SandboxMode) -> Vec<String> {
        let mut args = vec![
            "acp".to_owned(),
            "--gemini-dir".to_owned(),
            self.directory.to_string_lossy().into_owned(),
        ];
        if sandbox != SandboxMode::DangerFullAccess {
            args.push("--sandbox".to_owned());
        }
        args
    }
}

impl Drop for Profile {
    /// Remove the turn's settings, its copy of the login and its scratch directory.
    fn drop(&mut self) {
        if let Err(error) = self.reset() {
            eprintln!("agentmux: cannot clear agy's profile: {error}");
        }
    }
}

fn link_dir(source: &Path, target: &Path) -> io::Result<()> {
    cfg_select! {
        unix => std::os::unix::fs::symlink(source, target),
        windows => junction::create(source, target),
        _ => Err(io::Error::new(io::ErrorKind::Unsupported, "agy ACP needs directory links")),
    }
}
