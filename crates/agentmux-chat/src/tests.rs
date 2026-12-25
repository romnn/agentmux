use std::collections::BTreeMap;
use std::sync::Arc;

use agentmux::delegate::{AccountChoice, Delegate, ModelId, Permissions};
use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher, fixtures};
use agentmux::transcript::Message;
use agentmux::vendor::claude::ClaudePermissions;
use googletest::prelude::*;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, TerminalOptions, Viewport};

use super::{COMPOSER_ROWS, Chat, Notice, Session, view};

#[gtest]
fn renders_a_saved_consultation_and_keeps_a_refused_steer_as_a_draft() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let store = Arc::new(RunStore::open(
        dir.path(),
        Arc::new(ScriptedLauncher::new([Script::running(
            fixtures::CLAUDE_HAPPY,
        )])),
        BTreeMap::new(),
    )?);
    let start = store.start(&StartRequest {
        delegate: Delegate {
            model: ModelId::parse("claude-opus-5").or_fail()?,
            account: AccountChoice::Default,
            effort: None,
            isolation: None,
            permissions: Permissions::Claude(ClaudePermissions::default()),
        },
        question: "Review the cache expiration rules".to_owned(),
        attachments: Vec::new(),
        mcp_servers: Vec::new(),
        cwd: dir.path().to_path_buf(),
        retention: Retention::Ttl,
        env: BTreeMap::new(),
        billing: None,
        force_codex_exec: false,
        label: None,
    })?;
    let id = start.run_id;
    let mut snapshot = store.consultation(&id)?;
    snapshot.status.settled = true;
    let turn = snapshot.transcript.turns.last_mut().or_fail()?;
    let warning = Message::synthetic("delegate warning: Instruction budget exceeded");
    turn.messages.splice(0..0, [warning.clone(), warning]);
    turn.messages.extend((1..=35).map(|row| {
        Message::delegate(
            agentmux::transcript::Role::Assistant,
            format!("Cache review note {row}"),
        )
    }));
    let mut chat = Chat {
        session: Session::Existing(id),
        snapshot: Some(snapshot),
        draft: view::editor(),
        notice: None,
        pending: None,
    };
    for (width, height) in [(56, 20), (120, 32)] {
        let mut terminal = Terminal::with_options(
            TestBackend::new(width, height),
            TerminalOptions {
                viewport: Viewport::Inline(COMPOSER_ROWS),
            },
        )
        .or_fail()?;
        let mut history = view::History::default();
        let snapshot = chat.snapshot.as_ref().or_fail()?;
        view::insert_history(&mut terminal, history.take(snapshot)).or_fail()?;
        assert_that!(history.take(snapshot), is_empty());
        terminal.draw(|frame| view::draw(frame, &chat)).or_fail()?;

        let rendered = terminal.backend().to_string();
        let scrollback: String = terminal
            .backend()
            .scrollback()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert_that!(
            scrollback,
            contains_substring("Review the cache expiration rules")
        );
        assert_that!(scrollback, contains_substring("FIXTURE_OK"));
        assert_that!(scrollback, not(contains_substring("Note from agentmux")));
        assert_that!(scrollback, contains_substring("Delegate warning  ·  ×2"));
        assert_that!(
            scrollback.matches("Instruction budget exceeded").count(),
            eq(1)
        );
        assert_that!(rendered, contains_substring("Cache review note 35"));
        assert_that!(rendered, contains_substring("Enter send"));
        assert_that!(rendered, contains_substring("Ctrl+C close"));
        assert_that!(rendered, not(contains_substring("/steer")));
    }

    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    for ch in "/steer Focus on eviction".chars() {
        assert_that!(chat.key(key(KeyCode::Char(ch)), &store), eq(true));
    }
    let newline = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
    assert_that!(chat.key(newline, &store), eq(true));
    assert_that!(
        chat.draft.lines(),
        elements_are![eq("/steer Focus on eviction"), eq("")]
    );
    assert_that!(chat.key(key(KeyCode::Backspace), &store), eq(true));
    assert_that!(chat.key(key(KeyCode::Enter), &store), eq(true));
    assert_that!(
        chat.draft.lines(),
        elements_are![eq("/steer Focus on eviction")]
    );
    assert_that!(chat.pending.is_none(), eq(true));
    assert_that!(matches!(chat.notice, Some(Notice::Hint(_))), eq(true));
    let close = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_that!(chat.key(close, &store), eq(false));
    Ok(())
}
