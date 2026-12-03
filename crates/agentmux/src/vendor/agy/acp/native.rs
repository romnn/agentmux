//! Terminal provider errors Antigravity keeps in its own transcript.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Deserialize;

const TAIL_BYTES: u64 = 128 * 1024;

pub(super) struct Transcript {
    path: PathBuf,
    before: Option<u64>,
}

#[derive(Deserialize)]
struct Step {
    #[serde(rename = "step_index")]
    index: u64,
    #[serde(rename = "type")]
    kind: String,
    error: Option<String>,
    content: Option<String>,
}

impl Transcript {
    pub(super) fn before_prompt(profile: &Path, session: &str) -> Option<Self> {
        let session = uuid::Uuid::try_parse(session).ok()?;
        let path = profile
            .join("brain")
            .join(session.to_string())
            .join(".system_generated/logs/transcript.jsonl");
        let before = match last_step(&path) {
            Ok(step) => step.map(|step| step.index),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        Some(Self { path, before })
    }

    /// The newest step belongs to this turn and records a terminal harness failure.
    pub(super) fn terminal_error(&self) -> Option<String> {
        let step = last_step(&self.path).ok()??;
        if step.kind != "ERROR_MESSAGE" || self.before.is_some_and(|index| step.index <= index) {
            return None;
        }
        let error = step.error.or(step.content)?;
        (!error.trim().is_empty()).then_some(error)
    }
}

fn last_step(path: &Path) -> io::Result<Option<Step>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if metadata.len() == 0 {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    let start = metadata.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let complete = text.rsplit_once('\n').map_or("", |(complete, _)| complete);
    let mut lines = complete.lines();
    if start > 0 {
        lines.next();
    }
    let line = lines
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or(io::ErrorKind::InvalidData)?;
    serde_json::from_str(line)
        .map(Some)
        .map_err(io::Error::other)
}
