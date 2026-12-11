use crate::provider::ChatMessage;
use anyhow::Context;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use std::{
    io::{self, Stdout},
    time::Duration,
};

#[derive(Default)]
pub struct UiState {
    pub messages: Vec<ChatMessage>,
    pub input: String,
    pub status: String,
    pub scroll: u16,
}

pub enum UiAction {
    Submit(String),
    Quit,
}

pub fn with_terminal<T>(
    run: impl FnOnce(&mut Terminal<CrosstermBackend<Stdout>>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    enable_raw_mode().context("Could not enable raw terminal mode")?;
    let _guard = TerminalGuard;
    execute!(io::stdout(), EnterAlternateScreen)
        .context("Could not enter the alternate terminal screen")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
        .context("Could not initialize terminal UI")?;
    run(&mut terminal)
}

pub fn draw(frame: &mut ratatui::Frame<'_>, state: &UiState, request_in_flight: bool) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(frame.area());

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            " Interpreter-RS ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  Rust terminal coding assistant"),
    ]));
    frame.render_widget(header, chunks[0]);

    let mut lines = Vec::new();
    for message in &state.messages {
        let (label, color) = if message.role == "user" {
            ("YOU", Color::Green)
        } else {
            ("ASSISTANT", Color::Cyan)
        };
        lines.push(Line::from(Span::styled(
            label,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        lines.extend(message.content.lines().map(Line::from));
        lines.push(Line::from(""));
    }
    if request_in_flight {
        lines.push(Line::from(Span::styled(
            "ASSISTANT  Thinking...",
            Style::default().fg(Color::Yellow),
        )));
    }
    let transcript = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Conversation "),
        )
        .wrap(Wrap { trim: false })
        .scroll((state.scroll, 0));
    frame.render_widget(transcript, chunks[1]);

    let composer = Paragraph::new(state.input.as_str())
        .block(Block::default().borders(Borders::ALL).title(" Message "))
        .wrap(Wrap { trim: false });
    frame.render_widget(composer, chunks[2]);
    let cursor_x = state.input.lines().last().unwrap_or("").chars().count() as u16 + 1;
    let cursor_y = state.input.lines().count().saturating_sub(1) as u16 + chunks[2].y + 1;
    frame.set_cursor_position((chunks[2].x + cursor_x, cursor_y));

    let status = if state.status.is_empty() {
        " Enter send · Shift+Enter newline · /help · /quit ".to_owned()
    } else {
        format!(" {} ", state.status)
    };
    frame.render_widget(
        Paragraph::new(status).style(Style::default().fg(Color::Yellow)),
        chunks[3],
    );
}

pub fn poll_action(state: &mut UiState) -> anyhow::Result<Option<UiAction>> {
    if !event::poll(Duration::from_millis(50)).context("Could not poll terminal input")? {
        return Ok(None);
    }
    let Event::Key(key) = event::read().context("Could not read terminal input")? else {
        return Ok(None);
    };
    if key.kind != KeyEventKind::Press {
        return Ok(None);
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Ok(Some(UiAction::Quit));
    }
    if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
        state.input.push('\n');
        return Ok(None);
    }
    match key.code {
        KeyCode::Enter => Ok(Some(UiAction::Submit(std::mem::take(&mut state.input)))),
        KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.input.push(character);
            Ok(None)
        }
        KeyCode::Backspace => {
            state.input.pop();
            Ok(None)
        }
        KeyCode::PageUp => {
            state.scroll = state.scroll.saturating_sub(5);
            Ok(None)
        }
        KeyCode::PageDown => {
            state.scroll = state.scroll.saturating_add(5);
            Ok(None)
        }
        _ => Ok(None),
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}
