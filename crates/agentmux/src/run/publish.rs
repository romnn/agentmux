//! Rendering a consultation and publishing the render.

use super::layout;
use crate::transcript::render_turn;

use super::error::RunError;
use super::lock::LockedRun;
use super::records::{ForkOrigin, ForkedFrom, Meta, SettledRecord, write_json};
use super::settle::Finality;
use super::status::describe_delegate;
use super::{RunState, RunStore};

impl RunStore {
    /// Render the whole consultation as Markdown, and where each turn's section lies in it.
    ///
    /// The result is **append-only for the life of the consultation**, which is the contract
    /// [`RunStore::view`] pages by byte offset and `tail` hands back as a cursor.
    /// Two things make that true, and both are easy to break:
    ///
    /// - this header is built only from values fixed when the consultation was created, so
    ///   nothing here may ever carry state, elapsed time or a message count;
    /// - each turn's body grows only at its end, which
    ///   [`crate::transcript::render_turn`] documents and enforces, and the fold behind it never
    ///   reads past a turn's settlement, which [`super::settle`] documents and enforces.
    ///
    /// Adding a mutable field to the header would silently invalidate every outstanding cursor.
    ///
    /// `kept`, the published transcript through the newest committed turn, is taken as it is and
    /// only the turns after that one are rendered: a later release may render a committed turn
    /// differently, and its bytes are read by the offsets its marker holds.
    pub(super) fn render(meta: &Meta, state: &RunState, kept: Option<KeptPrefix>) -> Rendered {
        let (mut text, through) = match kept {
            Some(KeptPrefix { through, text }) => (text, Some(through)),
            None => (header(meta), None),
        };
        let offset = |text: &str| u64::try_from(text.len()).unwrap_or(u64::MAX);
        let mut spans = Vec::with_capacity(state.transcript.turns.len());
        for turn in state
            .transcript
            .turns
            .iter()
            .filter(|turn| through.is_none_or(|through| turn.index > through))
        {
            let start = offset(&text);
            text.push_str(&render_turn(turn));
            spans.push(TurnSpan {
                index: turn.index,
                start,
                end: offset(&text),
            });
        }
        Rendered { text, spans }
    }
}

/// The transcript's header, built only from values fixed when the consultation was created.
fn header(meta: &Meta) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    let _ = indoc::writedoc!(
        text,
        "
        # Consultation {}

        - delegate: {}
        - working directory: `{}`
        - started: {}
        ",
        meta.run_id,
        describe_delegate(&meta.delegate, meta.rewritten_from.as_ref()),
        meta.cwd.display(),
        meta.created_at.to_rfc3339(),
    );
    // Each is written only when there is one, so a transcript rendered before it existed renders
    // byte for byte as it did.
    if meta.acp_agent.is_some() {
        text.push_str(
            "- ACP agent: acts with its own access and configuration, outside any sandbox of \
             agentmux's\n",
        );
    }
    if !meta.mcp_servers.is_empty() {
        let names: Vec<&str> = meta.mcp_servers.keys().map(String::as_str).collect();
        let _ = writeln!(
            text,
            "- MCP servers: {}, which act with their own access, whatever the sandbox",
            names.join(", ")
        );
    }
    if let Some(continues) = &meta.continues {
        let _ = writeln!(text, "- continues: {continues}");
    }
    if let Some(ForkedFrom { origin, .. }) = &meta.forked_from {
        let _ = write!(text, "- forked from: {origin}");
        let _ = match origin {
            ForkOrigin::Turn(_) => writeln!(
                text,
                ", whose transcript until then is in `{}`",
                layout::FORKED_FROM
            ),
            ForkOrigin::Session { .. } => {
                writeln!(
                    text,
                    "; this transcript does not hold its history, and the usage under each turn \
                 includes what it had used"
                )
            }
        };
    }
    text
}

/// A rendered consultation, with where each turn's section lies in it.
#[derive(Debug)]
pub(super) struct Rendered {
    pub(super) text: String,
    pub(super) spans: Vec<TurnSpan>,
}

/// The published transcript through the end of the newest committed turn, which every later
/// render starts from.
#[derive(Debug)]
pub(super) struct KeptPrefix {
    /// The newest committed turn's index.
    pub(super) through: u32,
    pub(super) text: String,
}

/// Where one turn's section lies in a rendered consultation, in bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct TurnSpan {
    pub(super) index: u32,
    pub(super) start: u64,
    /// Exclusive.
    pub(super) end: u64,
}

impl LockedRun<'_> {
    /// Publish the rendered transcript, replacing it atomically.
    ///
    /// A reader outside agentmux — a human with an editor, another agent with `cat` — must
    /// never see a half-written file.
    /// Publication is ordered by the lock: a caller folds and publishes while holding it, so a
    /// render it publishes is never older than one published before it.
    /// A published file the render is a prefix of is still left alone: it was published by
    /// something that folded more, such as an older agentmux that does not fold under the lock
    /// and is still serving while a newer one runs, and the render is append-only, so the
    /// prefix is simply older.
    pub(super) fn publish_transcript(&self, text: &str) -> Result<(), RunError> {
        let path = self.store.transcript_path(&self.run_id);
        // The published length is checked before the published text is read: a render that has
        // grown — every poll of a live consultation — never needs the old file read at all, and
        // one that has not changed — every read of a finished one — is not rewritten.
        let published_len = std::fs::metadata(&path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if published_len >= u64::try_from(text.len()).unwrap_or(u64::MAX)
            && std::fs::read_to_string(&path).is_ok_and(|published| published.starts_with(text))
        {
            return Ok(());
        }
        crate::atomic_file::write_whole(&path, text.as_bytes())
            .map_err(RunError::io("replacing the rendered transcript"))
    }

    /// Fold the consultation, publish its render, and then commit the settlement of every turn
    /// that is ready, all under the one hold of the lock.
    ///
    /// The order is the commitment: a turn's `settled.json` is written only after the transcript
    /// holding its final section is in place, so a reader that finds the marker finds the bytes
    /// it vouches for.
    /// A crash between the two leaves the transcript published and no marker, and the next fold
    /// renders the same frozen input and writes it.
    /// A marker is never rewritten.
    /// The newest turn's `auto-resume.json`, when it gets one, is written just before its
    /// marker.
    pub(super) fn fold_and_publish(&self, meta: &Meta) -> Result<Published, RunError> {
        let state = self.fold_run(meta)?;
        let kept = self.kept_prefix(&state)?;
        let rendered = RunStore::render(meta, &state, kept);
        self.publish_transcript(&rendered.text)?;
        for span in &rendered.spans {
            let (Some(Finality::Ready(frozen)), Some(turn)) = (
                state.finality.get(&span.index),
                state
                    .transcript
                    .turns
                    .iter()
                    .find(|turn| turn.index == span.index),
            ) else {
                continue;
            };
            let marker = self.store.turn_dir(&self.run_id, span.index).settled();
            // Every writer holds the lock, so nothing can create the marker between this check
            // and the write.
            if marker.exists() {
                continue;
            }
            // Decided before the marker is written, so a reader that finds the settlement finds
            // whether agentmux resumes the consultation after it too.
            if state
                .newest
                .is_some_and(|newest| newest.index == span.index)
            {
                self.schedule_auto_resume(meta, &state, turn)?;
            }
            let record = SettledRecord {
                version: SettledRecord::VERSION,
                turn_index: span.index,
                outcome: turn.outcome.clone(),
                settled_by: frozen.settled_by,
                events_len: frozen.events_len,
                recovered_bytes: frozen.recovered_bytes,
                transcript_start: span.start,
                transcript_end: span.end,
            };
            write_json(&marker, &record)?;
            tracing::debug!(run_id = %self.run_id, turn = span.index, "turn settled");
        }
        Ok(Published { state, rendered })
    }
}

impl LockedRun<'_> {
    /// The published transcript through the newest committed turn's end, or `None` when no turn
    /// is committed or the transcript no longer holds those bytes whole, deleted or cut short by
    /// hand, and is rendered again from the start.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Io`] when a transcript that exists cannot be read, rather than
    /// replacing bytes it could not check.
    fn kept_prefix(&self, state: &RunState) -> Result<Option<KeptPrefix>, RunError> {
        let Some((through, end)) =
            state
                .finality
                .iter()
                .rev()
                .find_map(|(index, finality)| match finality {
                    Finality::Committed { transcript_end } => Some((*index, *transcript_end)),
                    Finality::Ready(_) | Finality::Open | Finality::UncertainStart => None,
                })
        else {
            return Ok(None);
        };
        let path = self.store.transcript_path(&self.run_id);
        let mut published = match std::fs::read(&path) {
            Ok(published) => published,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(RunError::io("reading the published transcript")(error)),
        };
        let Ok(end) = usize::try_from(end) else {
            return Ok(None);
        };
        if published.len() < end {
            return Ok(None);
        }
        published.truncate(end);
        Ok(String::from_utf8(published)
            .ok()
            .map(|text| KeptPrefix { through, text }))
    }
}

/// What [`LockedRun::fold_and_publish`] folded and published.
#[derive(Debug)]
pub(super) struct Published {
    pub(super) state: RunState,
    pub(super) rendered: Rendered,
}
