//! What a turn left running when it ended, as the driver of a turn over `codex app-server`
//! found it and kept it in the turn's `left-running.json`.
//!
//! Changes when what is reported about leftover processes changes.
//!
//! A command a delegate starts in the background and does not wait for outlives the turn, and
//! agentmux stops it once the turn is over (ADR 0032,
//! `adr/0032-leftover-processes-reported.md`).
//! Its work is then incomplete, and nothing the delegate said tells the caller so.
//! This record says which processes were still running once the server had exited, outside the
//! server's process tree, and whether each still was after agentmux had signalled it, so the
//! transcript and `status` can say it.
//! It also names the commands a delegate said were still running when it ended the turn, which
//! agy does for a command it started as a daemon (ADR 0064,
//! `adr/0064-commands-a-turn-left-running-are-named.md`).
//!
//! The record names each process by pid, start time and process name, and each command by the
//! label its delegate gave it, never by arguments, which can carry secrets.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The version of the record this agentmux writes, and the only one it reads.
pub const VERSION: u32 = 1;

/// How many processes a record names; the rest are counted in [`LeftRunning::omitted`].
pub const MAX_PROCESSES: usize = 50;

/// How many characters of a process name a record keeps.
pub const MAX_NAME_CHARS: usize = 64;

/// The processes a turn left running, and what became of each once agentmux signalled it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftRunning {
    /// The record's version, [`VERSION`].
    pub version: u32,
    /// The processes, those still running first, at most [`MAX_PROCESSES`] of them.
    pub processes: Vec<LeftProcess>,
    /// How many more there were, by what became of them.
    #[serde(default)]
    pub omitted: OmittedProcesses,
    /// The commands the delegate said were still running when it ended the turn, at most
    /// [`MAX_PROCESSES`] of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<LeftCommand>,
}

/// A command the delegate said was still running when it ended the turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftCommand {
    /// What the delegate called it, as [`bounded_name`] keeps it; never its command line.
    pub label: String,
    /// The process found running it, when exactly one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// What became of that process once agentmux had signalled it; `None` without a pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fate: Option<ProcessFate>,
}

/// One process a turn left running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftProcess {
    /// Its pid.
    pub pid: u32,
    /// When it started, in seconds since the Unix epoch, which tells it apart from a later
    /// holder of its pid.
    pub start_time_secs: u64,
    /// Its process name, as [`bounded_name`] keeps it.
    pub name: String,
    /// What became of it.
    pub fate: ProcessFate,
}

/// What became of a process a turn left running, as agentmux last looked at it after
/// signalling it.
///
/// It says nothing about who stopped a process that is gone: it may have exited on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessFate {
    /// It was gone, or had exited and was waiting to be reaped.
    NoLongerRunning,
    /// It was still running.
    StillRunning,
}

/// How many processes a record counts without naming.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmittedProcesses {
    /// Those no longer running.
    pub no_longer_running: u32,
    /// Those still running.
    pub still_running: u32,
}

impl LeftRunning {
    /// The record of `processes` and `commands`, or `None` when there are neither.
    ///
    /// Those still running are named first, in the order given otherwise, and those beyond
    /// [`MAX_PROCESSES`] are only counted; commands beyond it are left out.
    #[must_use]
    pub fn of(mut processes: Vec<LeftProcess>, mut commands: Vec<LeftCommand>) -> Option<Self> {
        if processes.is_empty() && commands.is_empty() {
            return None;
        }
        commands.truncate(MAX_PROCESSES);
        // Stable, so the order given survives within each fate.
        processes.sort_by_key(|process| process.fate != ProcessFate::StillRunning);
        let unnamed = processes.split_off(processes.len().min(MAX_PROCESSES));
        let mut omitted = OmittedProcesses::default();
        for process in &unnamed {
            let count = match process.fate {
                ProcessFate::NoLongerRunning => &mut omitted.no_longer_running,
                ProcessFate::StillRunning => &mut omitted.still_running,
            };
            *count = count.saturating_add(1);
        }
        Some(Self {
            version: VERSION,
            processes,
            omitted,
            commands,
        })
    }

    /// How many processes the turn left running, named or not.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.named_count()
            .saturating_add(u64::from(self.omitted.no_longer_running))
            .saturating_add(u64::from(self.omitted.still_running))
    }

    /// How many of them were still running once agentmux had signalled them.
    #[must_use]
    pub fn still_running(&self) -> u64 {
        let named = self
            .processes
            .iter()
            .filter(|process| process.fate == ProcessFate::StillRunning)
            .count();
        u64::try_from(named)
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(self.omitted.still_running))
    }

    fn named_count(&self) -> u64 {
        u64::try_from(self.processes.len()).unwrap_or(u64::MAX)
    }

    /// Read the record a driver kept at `path`, or `None` when there is none.
    ///
    /// A record that is not one, or has another version, is treated as absent: it would only add
    /// a note to the transcript, is no reason to fail reading the consultation, and reads the
    /// same every time.
    /// A record that cannot be read is an error instead, because a failure that passes would
    /// render the turn without the note it published before.
    /// What it says is held to the bounds this agentmux writes, whoever wrote it.
    ///
    /// # Errors
    ///
    /// Returns the error of reading the file when it is there but cannot be read.
    pub(crate) fn read(path: &Path) -> std::io::Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let record = match serde_json::from_str::<Self>(&text) {
            Ok(record) if record.version == VERSION => record,
            Ok(record) => {
                tracing::debug!(
                    version = record.version,
                    path = %path.display(),
                    "ignoring a left-running record of another version"
                );
                return Ok(None);
            }
            Err(err) => {
                tracing::debug!(?err, path = %path.display(), "ignoring a corrupt left-running record");
                return Ok(None);
            }
        };
        let Self {
            version,
            mut processes,
            mut omitted,
            mut commands,
        } = record;
        for process in &mut processes {
            process.name = bounded_name(&process.name);
        }
        commands.truncate(MAX_PROCESSES);
        for command in &mut commands {
            command.label = bounded_name(&command.label);
        }
        for process in processes.split_off(processes.len().min(MAX_PROCESSES)) {
            let count = match process.fate {
                ProcessFate::NoLongerRunning => &mut omitted.no_longer_running,
                ProcessFate::StillRunning => &mut omitted.still_running,
            };
            *count = count.saturating_add(1);
        }
        Ok((!processes.is_empty()
            || omitted != OmittedProcesses::default()
            || !commands.is_empty())
        .then_some(Self {
            version,
            processes,
            omitted,
            commands,
        }))
    }

    /// What became of the processes, as a clause such as `2 are no longer running and 1 still
    /// is`.
    ///
    /// The one phrasing of the fates, so the transcript and every front end say the same thing.
    #[must_use]
    pub fn fates(&self) -> String {
        let count = self.count();
        let still = self.still_running();
        let gone = count.saturating_sub(still);
        match (count, still) {
            (1, 0) => "it is no longer running".to_owned(),
            (1, _) => "it is still running".to_owned(),
            (_, 0) => "none of them is still running".to_owned(),
            _ if gone == 0 => "all of them are still running".to_owned(),
            _ => format!(
                "{gone} {} no longer running and {still} still {}",
                is_or_are(gone),
                is_or_are(still)
            ),
        }
    }

    /// `1 process` or `3 processes`.
    #[must_use]
    pub fn processes_phrase(&self) -> String {
        let count = self.count();
        format!(
            "{count} {}",
            if count == 1 { "process" } else { "processes" }
        )
    }

    /// `it` or `them`, for the processes.
    #[must_use]
    pub fn pronoun(&self) -> &'static str {
        if self.count() == 1 { "it" } else { "them" }
    }
}

impl LeftCommand {
    /// The command as a report names it, such as `Unit test execution (pid 4242, no longer
    /// running)`.
    #[must_use]
    pub fn described(&self) -> String {
        let label = &self.label;
        match (self.pid, self.fate) {
            (Some(pid), Some(ProcessFate::StillRunning)) => {
                format!("{label} (pid {pid}, still running)")
            }
            (Some(pid), _) => format!("{label} (pid {pid}, no longer running)"),
            (None, _) => format!("{label} (its process was not identified)"),
        }
    }
}

/// The commands as a report lists them, and how many: `1 background command: …`.
#[must_use]
pub fn commands_listed(commands: &[LeftCommand]) -> String {
    let count = commands.len();
    let described: Vec<String> = commands.iter().map(LeftCommand::described).collect();
    format!(
        "{count} background {}: {}",
        if count == 1 { "command" } else { "commands" },
        described.join(", ")
    )
}

fn is_or_are(count: u64) -> &'static str {
    if count == 1 { "is" } else { "are" }
}

/// A process name as a record keeps it: at most [`MAX_NAME_CHARS`] characters, with control
/// characters and backticks escaped, so it reads as one name on one line, in a code span too.
#[must_use]
pub fn bounded_name(name: &str) -> String {
    let mut escaped = String::new();
    for character in name.chars() {
        if character == '`' {
            escaped.extend(character.escape_unicode());
        } else if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    if escaped.chars().count() <= MAX_NAME_CHARS {
        return escaped;
    }
    let mut kept: String = escaped
        .chars()
        .take(MAX_NAME_CHARS.saturating_sub(1))
        .collect();
    kept.push('…');
    kept
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{
        LeftProcess, LeftRunning, MAX_NAME_CHARS, MAX_PROCESSES, OmittedProcesses, ProcessFate,
        bounded_name,
    };

    fn process(pid: u32, fate: ProcessFate) -> LeftProcess {
        LeftProcess {
            pid,
            start_time_secs: 1_700_000_000,
            name: format!("p{pid}"),
            fate,
        }
    }

    /// No process is no record; still-running processes are named first, and those past the cap
    /// are counted by fate.
    #[gtest]
    fn a_record_names_the_still_running_first_and_counts_the_rest() -> Result<()> {
        assert_that!(LeftRunning::of(Vec::new(), Vec::new()), none());

        let mut processes: Vec<LeftProcess> = (0..60)
            .map(|pid| process(pid, ProcessFate::NoLongerRunning))
            .collect();
        processes.push(process(100, ProcessFate::StillRunning));
        let record = LeftRunning::of(processes, Vec::new()).or_fail()?;

        assert_that!(record.processes, len(eq(MAX_PROCESSES)));
        assert_that!(
            record.omitted,
            eq(OmittedProcesses {
                no_longer_running: 11,
                still_running: 0,
            })
        );
        // The one still running leads, and the rest keep their order.
        assert_that!(
            record.processes.first().map(|process| process.pid),
            some(eq(100))
        );
        assert_that!(
            record.processes.get(1).map(|process| process.pid),
            some(eq(0))
        );
        assert_that!(record.count(), eq(61));
        assert_that!(record.still_running(), eq(1));
        assert_that!(
            record.fates(),
            eq("60 are no longer running and 1 still is")
        );
        Ok(())
    }

    /// Each fate reads correctly for one process and for several.
    #[gtest]
    fn fates_agree_in_number() -> Result<()> {
        use ProcessFate::{NoLongerRunning as Gone, StillRunning as Still};

        /// How a record of some processes counts them and says what became of them.
        #[derive(Debug, PartialEq, Eq)]
        struct Phrases {
            processes: String,
            fates: String,
        }
        let phrases = |fates: &[ProcessFate]| -> Result<Phrases> {
            let processes = fates
                .iter()
                .zip(1..)
                .map(|(fate, pid)| process(pid, *fate))
                .collect();
            let record = LeftRunning::of(processes, Vec::new()).or_fail()?;
            Ok(Phrases {
                processes: record.processes_phrase(),
                fates: record.fates(),
            })
        };
        let expect = |processes: &str, fates: &str| Phrases {
            processes: processes.to_owned(),
            fates: fates.to_owned(),
        };

        assert_that!(
            phrases(&[Gone])?,
            eq(&expect("1 process", "it is no longer running"))
        );
        assert_that!(
            phrases(&[Still])?,
            eq(&expect("1 process", "it is still running"))
        );
        assert_that!(
            phrases(&[Gone, Gone])?,
            eq(&expect("2 processes", "none of them is still running"))
        );
        assert_that!(
            phrases(&[Still, Still])?,
            eq(&expect("2 processes", "all of them are still running"))
        );
        assert_that!(
            phrases(&[Gone, Gone, Still])?,
            eq(&expect(
                "3 processes",
                "2 are no longer running and 1 still is"
            ))
        );
        assert_that!(
            phrases(&[Gone, Still, Still])?,
            eq(&expect(
                "3 processes",
                "1 is no longer running and 2 still are"
            ))
        );
        Ok(())
    }

    /// A name keeps to one line and one code span, and to its bound.
    #[gtest]
    fn a_name_is_escaped_and_bounded() {
        assert_that!(bounded_name("python3"), eq("python3"));
        assert_that!(
            bounded_name(indoc::indoc! {"
            a
            b`c"}),
            eq(r"a\nb\u{60}c")
        );
        let long = "x".repeat(200);
        let bounded = bounded_name(&long);
        assert_that!(bounded.chars().count(), eq(MAX_NAME_CHARS));
        assert_that!(bounded, ends_with("…"));
    }

    /// A record read back is held to the bounds whoever wrote it, one of another version or that
    /// does not parse is no record at all, and one that cannot be read is an error.
    #[gtest]
    fn a_record_read_back_is_bounded_and_versioned() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let path = dir.path().join("left-running.json");
        assert_that!(LeftRunning::read(&path).or_fail()?, none());

        // A directory where the record belongs reads as an error, never as no record.
        std::fs::create_dir(&path).or_fail()?;
        assert_that!(LeftRunning::read(&path), err(anything()));
        std::fs::remove_dir(&path).or_fail()?;

        std::fs::write(&path, "{").or_fail()?;
        assert_that!(LeftRunning::read(&path).or_fail()?, none());

        let mut record =
            LeftRunning::of(vec![process(1, ProcessFate::StillRunning)], Vec::new()).or_fail()?;
        record.version = 2;
        std::fs::write(&path, serde_json::to_string(&record).or_fail()?).or_fail()?;
        assert_that!(LeftRunning::read(&path).or_fail()?, none());

        record.version = super::VERSION;
        record.processes = (0..70)
            .map(|pid| LeftProcess {
                name: indoc::formatdoc!(
                    "
                    a
                    {}",
                    "y".repeat(100)
                ),
                ..process(pid, ProcessFate::StillRunning)
            })
            .collect();
        std::fs::write(&path, serde_json::to_string(&record).or_fail()?).or_fail()?;
        let read = LeftRunning::read(&path).or_fail()?.or_fail()?;
        assert_that!(read.processes, len(eq(MAX_PROCESSES)));
        assert_that!(read.omitted.still_running, eq(20));
        assert_that!(
            read.processes,
            each(field!(LeftProcess.name, starts_with(r"a\n")))
        );
        assert_that!(read.still_running(), eq(70));
        Ok(())
    }
}
