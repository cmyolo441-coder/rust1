use crate::provider::ChatMessage;
use anyhow::Context;
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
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
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub struct UiState {
    pub messages: Vec<ChatMessage>,
    pub input: String,
    pub cursor: usize,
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
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)
        .context("Could not enter the alternate terminal screen")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
        .context("Could not initialize terminal UI")?;
    run(&mut terminal)
}

pub fn draw(frame: &mut ratatui::Frame<'_>, state: &UiState, request_in_flight: bool, model: &str) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(5),
            Constraint::Length(5),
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
        Span::raw(format!("  Rust terminal coding assistant  ·  {model}")),
    ]));
    frame.render_widget(header, chunks[0]);

    let mut lines = Vec::new();
    for message in &state.messages {
        let (label, color) = match message.role.as_str() {
            "user" => ("YOU", Color::Green),
            "approval" => ("APPROVAL REQUIRED", Color::Yellow),
            "tool" => ("TOOL RESULT", Color::Yellow),
            "workspace" => ("WORKSPACE", Color::Blue),
            _ => ("ASSISTANT", Color::Cyan),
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
    let transcript_text = Text::from(lines);
    let transcript_height = chunks[1].height.saturating_sub(2) as usize;
    let transcript_width = chunks[1].width.saturating_sub(2);
    let total_lines = wrapped_line_count(&transcript_text, transcript_width);
    let max_scroll = total_lines.saturating_sub(transcript_height);
    let scroll = max_scroll.saturating_sub(state.scroll as usize) as u16;
    let transcript = Paragraph::new(transcript_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Conversation "),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    frame.render_widget(transcript, chunks[1]);

    let cursor_before = &state.input[..state.cursor.min(state.input.len())];
    let cursor_row = cursor_before.matches('\n').count();
    let cursor_column = cursor_before
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .chars()
        .count();
    let input_height = chunks[2].height.saturating_sub(2) as usize;
    let input_scroll = cursor_row.saturating_sub(input_height.saturating_sub(1));
    let composer = Paragraph::new(state.input.as_str())
        .block(Block::default().borders(Borders::ALL).title(" Message "))
        .wrap(Wrap { trim: false })
        .scroll((input_scroll as u16, 0));
    frame.render_widget(composer, chunks[2]);
    let cursor_x = (cursor_column as u16 + 1).min(chunks[2].width.saturating_sub(2));
    let cursor_y = (cursor_row.saturating_sub(input_scroll) as u16)
        .min(chunks[2].height.saturating_sub(2))
        + chunks[2].y
        + 1;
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
    let event = event::read().context("Could not read terminal input")?;
    let key = match event {
        Event::Paste(text) => {
            insert_text(state, &text);
            return Ok(None);
        }
        Event::Key(key) => key,
        _ => return Ok(None),
    };
    if key.kind != KeyEventKind::Press {
        return Ok(None);
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Ok(Some(UiAction::Quit));
    }
    if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
        insert_text(state, "\n");
        return Ok(None);
    }
    match key.code {
        KeyCode::Enter => {
            let input = std::mem::take(&mut state.input);
            state.cursor = 0;
            Ok(Some(UiAction::Submit(input)))
        }
        KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_text(state, &character.to_string());
            Ok(None)
        }
        KeyCode::Backspace => {
            if state.cursor > 0 {
                let previous = state.input[..state.cursor]
                    .char_indices()
                    .next_back()
                    .map(|(index, _)| index)
                    .unwrap_or(0);
                state.input.drain(previous..state.cursor);
                state.cursor = previous;
            }
            Ok(None)
        }
        KeyCode::Delete => {
            if let Some(character) = state.input[state.cursor..].chars().next() {
                state
                    .input
                    .drain(state.cursor..state.cursor + character.len_utf8());
            }
            Ok(None)
        }
        KeyCode::Left => {
            state.cursor = state.input[..state.cursor]
                .char_indices()
                .next_back()
                .map(|(index, _)| index)
                .unwrap_or(0);
            Ok(None)
        }
        KeyCode::Right => {
            state.cursor = state.input[state.cursor..]
                .chars()
                .next()
                .map(|character| state.cursor + character.len_utf8())
                .unwrap_or(state.cursor);
            Ok(None)
        }
        KeyCode::Home => {
            state.cursor = state.input[..state.cursor]
                .rfind('\n')
                .map(|index| index + 1)
                .unwrap_or(0);
            Ok(None)
        }
        KeyCode::End => {
            state.cursor = state.input[state.cursor..]
                .find('\n')
                .map(|index| state.cursor + index)
                .unwrap_or(state.input.len());
            Ok(None)
        }
        KeyCode::Esc => {
            state.input.clear();
            state.cursor = 0;
            Ok(None)
        }
        KeyCode::PageUp => {
            state.scroll = state.scroll.saturating_add(5);
            Ok(None)
        }
        KeyCode::PageDown => {
            state.scroll = state.scroll.saturating_sub(5);
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn insert_text(state: &mut UiState, text: &str) {
    state.input.insert_str(state.cursor, text);
    state.cursor += text.len();
}

fn wrapped_line_count(text: &Text<'_>, width: u16) -> usize {
    let width = usize::from(width.max(1));
    text.lines
        .iter()
        .map(|line| {
            let line_width = line
                .spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum::<usize>();
            line_width.max(1).div_ceil(width)
        })
        .sum()
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_inserts_unicode_at_cursor() {
        let mut state = UiState::default();
        insert_text(&mut state, "ab");
        state.cursor = 1;
        insert_text(&mut state, "界");

        assert_eq!(state.input, "a界b");
        assert_eq!(&state.input[..state.cursor], "a界");
    }

    #[test]
    fn transcript_wrap_counts_wide_characters() {
        let text = Text::from("a界b");
        assert_eq!(wrapped_line_count(&text, 2), 2);
    }
}
