use std::borrow::Cow;

use agentmux::run::ConsultationSnapshot;
use agentmux::transcript::{Message, MessageSource, Outcome, Role};
use ratatui::backend::Backend;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize as _};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget as _, Wrap};
use ratatui::{Frame, Terminal};
use tui_textarea::TextArea;

use super::{Chat, Notice, Session, can_resume_queue};

const ACCENT: Color = Color::Cyan;
const ASSISTANT: Color = Color::Green;
const WARNING: Color = Color::Yellow;
const ERROR: Color = Color::Red;

pub(super) fn editor() -> TextArea<'static> {
    let mut editor = TextArea::default();
    editor.set_cursor_line_style(Style::new());
    editor.set_cursor_style(Style::new().add_modifier(Modifier::REVERSED));
    editor.set_placeholder_text("Write a message…");
    editor.set_placeholder_style(Style::new().dim());
    editor.set_block(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(ACCENT))
            .padding(Padding::horizontal(1))
            .title(" Message ".fg(ACCENT).bold()),
    );
    editor
}

#[derive(Default)]
pub(super) struct History {
    turn: usize,
    question_printed: bool,
    messages: usize,
}

impl History {
    pub(super) fn take(&mut self, snapshot: &ConsultationSnapshot) -> Vec<Line<'static>> {
        let turns = &snapshot.transcript.turns;
        let mut lines = Vec::new();
        while let Some(turn) = turns.get(self.turn) {
            if !self.question_printed {
                let label = format!("You  ·  turn {}", turn.index.saturating_add(1));
                push_message(&mut lines, label, turn.user_question(), ACCENT);
                self.question_printed = true;
            }

            let settled = self.turn + 1 < turns.len() || snapshot.status.settled;
            if let Some(messages) = turn.messages.get(self.messages..) {
                // Leave a trailing warning group open until its repeat count is known.
                let count = if settled {
                    messages.len()
                } else {
                    messages
                        .iter()
                        .rposition(|message| warning_text(message).is_none())
                        .map_or(0, |index| index + 1)
                };
                if let Some(ready) = messages.get(..count) {
                    push_messages(&mut lines, ready);
                    self.messages += count;
                }
            }

            if !settled {
                break;
            }
            if let Some(recovered) = turn.recovered.as_deref() {
                push_message(&mut lines, "Assistant  ·  recovered", recovered, ASSISTANT);
            }
            match &turn.outcome {
                Outcome::Failed { detail, .. } => {
                    push_message(&mut lines, "Turn failed", detail, ERROR);
                }
                Outcome::Cancelled => {
                    lines.push(Line::from("Turn cancelled").fg(WARNING));
                    lines.push(Line::default());
                }
                _ => {}
            }
            *self = Self {
                turn: self.turn + 1,
                ..Self::default()
            };
        }
        lines
    }
}

pub(super) fn insert_history<B: Backend>(
    terminal: &mut Terminal<B>,
    lines: Vec<Line<'static>>,
) -> Result<(), B::Error> {
    if lines.is_empty() {
        return Ok(());
    }

    terminal.autoresize()?;
    let width = terminal.get_frame().area().width;
    let padding = (width.saturating_sub(1) / 2).min(2);
    let mut lines = lines.into_iter();
    while let Some(first) = lines.next() {
        let chunk: Vec<_> = std::iter::once(first)
            .chain(lines.by_ref().take(127))
            .collect();
        let paragraph = Paragraph::new(chunk)
            .block(Block::new().padding(Padding::horizontal(padding)))
            .wrap(Wrap { trim: false });
        let height = u16::try_from(paragraph.line_count(width - 2 * padding)).unwrap_or(u16::MAX);
        terminal.insert_before(height, |buffer| paragraph.render(buffer.area, buffer))?;
    }
    Ok(())
}

pub(super) fn draw(frame: &mut Frame<'_>, chat: &Chat) {
    let viewport = frame.area();
    if viewport.width < 24 || viewport.height < 4 {
        frame.render_widget("Resize to chat. Ctrl+C closes.", viewport);
        return;
    }
    let area = viewport.inner(Margin::new(2, 0));
    let [identity, activity, compose, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(area);

    frame.render_widget(status_line(chat), identity);
    draw_activity(frame, chat, activity);
    frame.render_widget(&chat.draft, compose);
    frame.render_widget(
        controls(chat, footer.width).alignment(Alignment::Right),
        footer,
    );
}

fn status_line(chat: &Chat) -> Line<'_> {
    let (delegate, model, state, pending) = match (&chat.snapshot, &chat.session) {
        (Some(snapshot), _) => {
            let status = &snapshot.status;
            (
                &status.delegate,
                status.resolved_model.as_deref(),
                Some(&status.outcome),
                status.follow_up_queue.pending.len(),
            )
        }
        (None, Session::New(request)) => (&request.delegate, None, None, 0),
        (None, Session::Existing(_)) => return Line::from("Opening consultation…").dim(),
    };
    let (label, color) = match state {
        Some(Outcome::Running) => ("Running", ACCENT),
        Some(Outcome::Failed { .. }) => ("Failed", ERROR),
        Some(Outcome::Cancelled) => ("Cancelled", WARNING),
        Some(Outcome::Completed { .. }) | None => ("Ready", ASSISTANT),
    };
    let mut spans = vec![
        delegate.vendor().to_string().fg(ACCENT),
        "  /  ".dim(),
        Span::raw(clean(model.unwrap_or_else(|| delegate.model.as_str()))),
        "  ·  ".dim(),
        label.fg(color),
    ];
    if pending > 0 {
        spans.push(format!("  ·  {pending} queued").fg(WARNING));
    }
    Line::from(spans)
}

fn draw_activity(frame: &mut Frame<'_>, chat: &Chat, area: Rect) {
    let (text, color, tail) = match (&chat.notice, &chat.snapshot) {
        (Some(Notice::Hint(hint)), _) => (Cow::Borrowed(*hint), WARNING, false),
        (Some(Notice::Error(err)), _) => (Cow::Borrowed(err.as_str()), ERROR, false),
        (None, _) if chat.pending.is_some() => (Cow::Borrowed("Working…"), ACCENT, false),
        (None, Some(snapshot)) => {
            if let Some(reply) = snapshot.streaming_reply.as_deref() {
                (Cow::Borrowed(reply), ASSISTANT, true)
            } else if let Some(reason) = snapshot.status.follow_up_queue.held.as_deref() {
                (Cow::Owned(format!("Queue held: {reason}")), WARNING, false)
            } else if let Some(entry) = snapshot.status.follow_up_queue.pending.first() {
                (
                    Cow::Owned(format!(
                        "Next: {}",
                        entry.question.lines().next().unwrap_or_default()
                    )),
                    WARNING,
                    false,
                )
            } else {
                return;
            }
        }
        _ => return,
    };
    let lines: Vec<_> = text.lines().map(|line| Line::from(clean(line))).collect();
    let paragraph = Paragraph::new(lines).fg(color).wrap(Wrap { trim: false });
    let offset = if tail {
        let rows = paragraph.line_count(area.width);
        u16::try_from(rows.saturating_sub(usize::from(area.height))).unwrap_or(u16::MAX)
    } else {
        0
    };
    frame.render_widget(paragraph.scroll((offset, 0)), area);
}

fn controls(chat: &Chat, width: u16) -> Line<'static> {
    let status = chat.snapshot.as_ref().map(|snapshot| &snapshot.status);
    let active = status.is_some_and(|status| matches!(status.outcome, Outcome::Running));
    let steer = status.is_some_and(|status| status.strictly_steerable);
    let resume_queue = status.is_some_and(can_resume_queue);
    let queued = status.is_some_and(|status| !status.follow_up_queue.is_empty());
    let hints = [
        Some(("Enter", if active || queued { "queue" } else { "send" })),
        Some(("Ctrl+C", "close")),
        steer.then_some(("/steer", "message")),
        Some(("Alt+Enter", "newline")),
        resume_queue.then_some(("/resume", "queue")),
        active.then_some(("/cancel", "turn")),
    ];
    let mut available = usize::from(width);
    let mut spans = Vec::new();
    for (key, action) in hints.into_iter().flatten() {
        let separator = if spans.is_empty() { "" } else { "  " };
        let cells = separator.len() + key.len() + 1 + action.len();
        if cells <= available {
            available -= cells;
            spans.extend([
                Span::raw(separator),
                key.bold(),
                Span::raw(" "),
                Span::raw(action),
            ]);
        }
    }
    Line::from(spans)
}

fn push_messages(lines: &mut Vec<Line<'_>>, messages: &[Message]) {
    for group in messages.chunk_by(|left, right| left == right && warning_text(left).is_some()) {
        let Some((message, repeats)) = group.split_first() else {
            continue;
        };
        if let Some(text) = warning_text(message) {
            let label = if repeats.is_empty() {
                Cow::Borrowed("Delegate warning")
            } else {
                Cow::Owned(format!("Delegate warning  ·  ×{}", group.len()))
            };
            push_message(lines, label, text, WARNING);
            continue;
        }
        let (label, color) = match (message.role, message.source) {
            (_, MessageSource::Steer) => ("You  ·  steer", ACCENT),
            (_, MessageSource::Question) => ("Assistant  ·  question", ASSISTANT),
            (_, MessageSource::HookInjection | MessageSource::HookContext) => ("Hook", WARNING),
            (_, MessageSource::Synthetic) | (Role::System, _) => ("Session", WARNING),
            (Role::Assistant, _) => ("Assistant", ASSISTANT),
            (Role::User, _) => ("You", ACCENT),
        };
        push_message(lines, label, &message.text, color);
    }
}

fn warning_text(message: &Message) -> Option<&str> {
    if message.source == MessageSource::Synthetic {
        message.text.strip_prefix("delegate warning: ")
    } else {
        None
    }
}

fn push_message<'a>(
    lines: &mut Vec<Line<'a>>,
    label: impl Into<Cow<'a, str>>,
    text: &str,
    color: Color,
) {
    lines.push(Line::from(Span::raw(label)).fg(color).bold());
    lines.extend(text.trim_end().lines().map(|line| Line::from(clean(line))));
    lines.push(Line::default());
}

fn clean(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}
