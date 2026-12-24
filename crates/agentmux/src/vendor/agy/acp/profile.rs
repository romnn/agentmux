use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use crate::delegate::SandboxMode;

use super::Plan;

/// Where the consultation's directory holds the [`Profile`].
const PROFILE_DIR: &str = "agy-profile";

/// The profile agy runs a turn on, removed when the turn ends.
///
/// Its path is the same for every turn of a consultation, because agy records what it keeps in
/// `brain`, an attached image included, by its path through here, and reads it back from there in
/// the turns after.
pub(super) struct Profile(tempfile::TempDir);

impl Profile {
    pub(super) fn open(plan: &Plan) -> io::Result<Self> {
        let path = plan.run_dir.join(PROFILE_DIR);
        // A driver that was killed leaves its own, which holds only links and copies.
        match std::fs::remove_dir_all(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let directory = tempfile::Builder::new()
            .prefix(PROFILE_DIR)
            .rand_bytes(0)
            .tempdir_in(&plan.run_dir)?;
        let config = directory.path().join("antigravity-cli");
        std::fs::create_dir(&config)?;
        std::fs::create_dir(directory.path().join("tmp"))?;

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
        for name in ["conversations", "brain"] {
            let directory = plan.profile.join(name);
            std::fs::create_dir_all(&directory)?;
            link_dir(&directory, &config.join(name))?;
        }
        if let Some(parent) = plan.profile.parent() {
            let shared = parent.join("config");
            if shared.is_dir() {
                link_dir(&shared, &directory.path().join("config"))?;
            }
        }
        Ok(Self(directory))
    }

    pub(super) fn environment(&self) -> BTreeMap<String, String> {
        // AGY can write directly into its temporary directory without asking.
        // Keep that directory private to the turn, away from checkouts under the host's temp root.
        let scratch = self.0.path().join("tmp");
        ["TMPDIR", "TMP", "TEMP"]
            .map(|name| (name.to_owned(), scratch.to_string_lossy().into_owned()))
            .into()
    }

    pub(super) fn args(&self, sandbox: SandboxMode) -> Vec<String> {
        let mut args = vec![
            "acp".to_owned(),
            "--gemini-dir".to_owned(),
            self.0.path().to_string_lossy().into_owned(),
        ];
        if sandbox != SandboxMode::DangerFullAccess {
            args.push("--sandbox".to_owned());
        }
        args
    }
}

fn link_dir(source: &Path, target: &Path) -> io::Result<()> {
    cfg_select! {
        unix => std::os::unix::fs::symlink(source, target),
        windows => junction::create(source, target),
        _ => Err(io::Error::new(io::ErrorKind::Unsupported, "agy ACP needs directory links")),
    }
}
