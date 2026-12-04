//! A terminal chat client for the shared consultation store.

#[cfg(test)]
mod tests;
mod view;

use std::io::{self, IsTerminal as _, stdout};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentmux::run::{ConsultationSnapshot, RunError, RunId, RunStatus, RunStore, StartRequest};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::{DefaultTerminal, Terminal, TerminalOptions, Viewport};
use tokio::task::JoinHandle;
use tui_textarea::TextArea;

const REFRESH: Duration = Duration::from_millis(300);
const COMPOSER_ROWS: u16 = 8;

/// What the chat should open.
pub enum Session {
    /// Use the launch settings for the first message typed in chat.
    New(Box<StartRequest>),
    /// Read and continue a consultation already in the store.
    Existing(RunId),
}

/// A terminal or consultation error encountered while opening or running chat.
#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    /// Chat needs an interactive terminal on both input and output.
    #[error("chat needs an interactive terminal")]
    NotTerminal,
    /// The terminal failed during input, output or setup.
    #[error("chat terminal: {0}")]
    Terminal(#[from] io::Error),
    /// The requested consultation could not be opened.
    #[error(transparent)]
    Store(#[from] RunError),
}

/// Run chat until the user quits, returning the consultation ID if one was opened.
///
/// The consultation stays in the store after the chat closes.
/// Run this from the terminal's foreground process on a Tokio runtime.
///
/// # Errors
///
/// Returns an error when the terminal is unavailable or the requested consultation cannot be read.
pub async fn run(store: RunStore, session: Session) -> Result<Option<RunId>, ChatError> {
    if !io::stdin().is_terminal() || !stdout().is_terminal() {
        return Err(ChatError::NotTerminal);
    }

    let snapshot = match &session {
        Session::New(_) => None,
        Session::Existing(id) => Some(store.consultation(id)?),
    };
    let mut chat = Chat {
        session,
        snapshot,
        draft: view::editor(),
        notice: None,
        pending: None,
    };
    let mut terminal = Screen::open()?;
    drive(&mut terminal.terminal, Arc::new(store), &mut chat).await?;
    Ok(chat.run_id().cloned())
}

struct Screen {
    terminal: DefaultTerminal,
}

impl Screen {
    fn open() -> io::Result<Self> {
        enable_raw_mode()?;
        let terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(COMPOSER_ROWS),
            },
        )
        .inspect_err(|_| {
            let _ = disable_raw_mode();
        })?;
        let screen = Self { terminal };
        execute!(stdout(), EnableBracketedPaste)?;
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.terminal.clear();
        let _ = self.terminal.show_cursor();
        let _ = execute!(stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();
    }
}

struct Chat {
    session: Session,
    snapshot: Option<ConsultationSnapshot>,
    draft: TextArea<'static>,
    notice: Option<Notice>,
    pending: Option<JoinHandle<Result<Delivered, RunError>>>,
}

enum Notice {
    Hint(&'static str),
    Error(String),
}

#[derive(Clone, Copy)]
enum Action {
    Send,
    Steer,
    Cancel,
    ResumeQueue,
}

enum Delivered {
    Started(RunId),
    Queued,
    Steered,
    Cancelled,
    ResumedQueue,
}

async fn drive(
    terminal: &mut DefaultTerminal,
    store: Arc<RunStore>,
    chat: &mut Chat,
) -> io::Result<()> {
    let mut refresh: Option<JoinHandle<Result<ConsultationSnapshot, RunError>>> = None;
    let mut history = view::History::default();
    let mut next_refresh = Instant::now();
    let mut redraw = true;
    loop {
        if refresh.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(task) = refresh.take()
        {
            match task.await {
                Ok(Ok(snapshot)) => chat.snapshot = Some(snapshot),
                Ok(Err(err)) => chat.notice = Some(Notice::Error(err.to_string())),
                Err(err) => chat.notice = Some(Notice::Error(err.to_string())),
            }
            redraw = true;
        }
        if chat.pending.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(task) = chat.pending.take()
        {
            chat.delivered(task.await);
            next_refresh = Instant::now();
            redraw = true;
        }
        if refresh.is_none()
            && Instant::now() >= next_refresh
            && let Some(id) = chat.run_id().cloned()
        {
            let store = Arc::clone(&store);
            refresh = Some(tokio::task::spawn_blocking(move || store.consultation(&id)));
            next_refresh = Instant::now() + REFRESH;
        }
        if redraw {
            if let Some(snapshot) = &chat.snapshot {
                view::insert_history(terminal, history.take(snapshot))?;
            }
            terminal.draw(|frame| view::draw(frame, chat))?;
        }
        redraw = event::poll(Duration::from_millis(45))?;
        if redraw && !chat.handle(event::read()?, &store) {
            return Ok(());
        }
    }
}

impl Chat {
    fn run_id(&self) -> Option<&RunId> {
        match &self.session {
            Session::New(_) => None,
            Session::Existing(id) => Some(id),
        }
    }

    fn handle(&mut self, event: Event, store: &Arc<RunStore>) -> bool {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                return self.key(key, store);
            }
            Event::Paste(text) if self.pending.is_none() => {
                self.draft
                    .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
            }
            _ => {}
        }
        true
    }

    fn key(&mut self, key: KeyEvent, store: &Arc<RunStore>) -> bool {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return false,
            _ if self.pending.is_some() => {}
            (KeyCode::Enter, KeyModifiers::NONE) => return self.submit_draft(store),
            (KeyCode::Enter, KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                self.draft.insert_newline();
            }
            _ => {
                self.draft.input(key);
            }
        }
        true
    }

    fn submit_draft(&mut self, store: &Arc<RunStore>) -> bool {
        let draft = self.draft.lines().join("\n");
        let (command, argument) = draft
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((draft.trim(), ""));
        let (action, text) = match command {
            "/quit" if argument.is_empty() => return false,
            "/cancel" if argument.is_empty() => (Action::Cancel, String::new()),
            "/resume" if argument.is_empty() => (Action::ResumeQueue, String::new()),
            "/steer" => (Action::Steer, argument.trim_start().to_owned()),
            _ => (Action::Send, draft),
        };
        self.submit(action, text, store);
        true
    }

    fn submit(&mut self, action: Action, text: String, store: &Arc<RunStore>) {
        if matches!(action, Action::Send | Action::Steer) && text.trim().is_empty() {
            if matches!(action, Action::Steer) {
                self.notice = Some(Notice::Hint("Add a message after /steer."));
            }
            return;
        }

        match action {
            Action::Send => self.send(store, text),
            Action::Steer => self.steer(store, text),
            Action::Cancel => {
                if let Some(id) = self.run_id().cloned() {
                    let store = Arc::clone(store);
                    self.pending = Some(tokio::spawn(async move {
                        store.cancel(&id).await?;
                        Ok(Delivered::Cancelled)
                    }));
                } else {
                    self.notice = Some(Notice::Hint("There is no turn to cancel."));
                }
            }
            Action::ResumeQueue => {
                if let Some(snapshot) = &self.snapshot
                    && can_resume_queue(&snapshot.status)
                {
                    let id = snapshot.status.run_id.clone();
                    let store = Arc::clone(store);
                    self.pending = Some(tokio::task::spawn_blocking(move || {
                        store.resume_follow_up_queue(&id)?;
                        Ok(Delivered::ResumedQueue)
                    }));
                } else {
                    self.notice = Some(Notice::Hint("There is no queue to resume."));
                }
            }
        }
    }

    fn send(&mut self, store: &Arc<RunStore>, text: String) {
        let store = Arc::clone(store);
        self.pending = Some(match &self.session {
            Session::New(template) => {
                let mut request = (**template).clone();
                request.question = text;
                tokio::task::spawn_blocking(move || {
                    Ok(Delivered::Started(store.start(&request)?.run_id))
                })
            }
            Session::Existing(id) => {
                let id = id.clone();
                tokio::task::spawn_blocking(move || {
                    store.queue_follow_up(&id, &text)?;
                    Ok(Delivered::Queued)
                })
            }
        });
    }

    fn steer(&mut self, store: &Arc<RunStore>, text: String) {
        let Some(snapshot) = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.status.strictly_steerable)
        else {
            self.notice = Some(Notice::Hint("Steer unavailable. Remove /steer to queue."));
            return;
        };
        let id = snapshot.status.run_id.clone();
        let turn = snapshot.status.turns;
        let store = Arc::clone(store);
        self.pending = Some(tokio::spawn(async move {
            let target = store.pin_turn(&id, Some(turn))?;
            store.steer_turn(&target, &text).await?;
            Ok(Delivered::Steered)
        }));
    }

    fn delivered(&mut self, result: Result<Result<Delivered, RunError>, tokio::task::JoinError>) {
        let delivered = match result {
            Ok(Ok(delivered)) => delivered,
            Ok(Err(err)) => {
                self.notice = Some(Notice::Error(err.to_string()));
                return;
            }
            Err(err) => {
                self.notice = Some(Notice::Error(err.to_string()));
                return;
            }
        };
        self.draft = view::editor();
        if let Delivered::Started(id) = delivered {
            self.session = Session::Existing(id);
        }
        self.notice = None;
    }
}

fn can_resume_queue(status: &RunStatus) -> bool {
    status.resumable && status.follow_up_queue.held.is_some()
}
