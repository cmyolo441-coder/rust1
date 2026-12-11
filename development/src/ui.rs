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
    layout::{Alignment, Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use std::{
    io::{self, Stdout},
    time::Duration,
};
use unicode_width::UnicodeWidthStr;

const MAX_PROMPT_HISTORY: usize = 200;

#[derive(Default)]
pub struct UiState {
    pub messages: Vec<ChatMessage>,
    pub input: String,
    pub cursor: usize,
    pub status: String,
    pub scroll: u16,
    slash_selection: usize,
    slash_popup_dismissed: bool,
    prompt_history: Vec<String>,
    history_position: Option<usize>,
    history_draft: Option<(String, usize)>,
}

pub enum UiAction {
    Submit(String),
    Quit,
}

struct SlashCommand {
    name: &'static str,
    description: &'static str,
    requires_argument: bool,
}

const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "help",
        description: "Show command help",
        requires_argument: false,
    },
    SlashCommand {
        name: "files",
        description: "List workspace files",
        requires_argument: false,
    },
    SlashCommand {
        name: "search",
        description: "Search workspace text",
        requires_argument: true,
    },
    SlashCommand {
        name: "watch",
        description: "Watch a workspace file",
        requires_argument: true,
    },
    SlashCommand {
        name: "unwatch",
        description: "Stop watching a file",
        requires_argument: false,
    },
    SlashCommand {
        name: "worktrees",
        description: "List managed Git worktrees",
        requires_argument: false,
    },
    SlashCommand {
        name: "worktree",
        description: "Manage or switch worktrees",
        requires_argument: true,
    },
    SlashCommand {
        name: "worktree add",
        description: "Propose a managed worktree",
        requires_argument: true,
    },
    SlashCommand {
        name: "worktree remove",
        description: "Propose removing a managed worktree",
        requires_argument: true,
    },
    SlashCommand {
        name: "worktree switch",
        description: "Switch to a managed worktree",
        requires_argument: true,
    },
    SlashCommand {
        name: "worktree return",
        description: "Return to the original workspace",
        requires_argument: false,
    },
    SlashCommand {
        name: "sessions",
        description: "List saved sessions",
        requires_argument: false,
    },
    SlashCommand {
        name: "session",
        description: "Save or load a session",
        requires_argument: true,
    },
    SlashCommand {
        name: "session save",
        description: "Save the current conversation",
        requires_argument: true,
    },
    SlashCommand {
        name: "session load",
        description: "Load a saved conversation",
        requires_argument: true,
    },
    SlashCommand {
        name: "read",
        description: "Read a workspace file",
        requires_argument: true,
    },
    SlashCommand {
        name: "write",
        description: "Propose a file replacement",
        requires_argument: true,
    },
    SlashCommand {
        name: "delete",
        description: "Request file deletion",
        requires_argument: true,
    },
    SlashCommand {
        name: "approve",
        description: "Approve the pending action",
        requires_argument: false,
    },
    SlashCommand {
        name: "deny",
        description: "Deny the pending action",
        requires_argument: false,
    },
    SlashCommand {
        name: "cancel",
        description: "Cancel the pending action",
        requires_argument: false,
    },
    SlashCommand {
        name: "model",
        description: "Show or change the model",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort",
        description: "Show or change reasoning effort",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort none",
        description: "Use no reasoning tokens",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort minimal",
        description: "Use minimal reasoning effort",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort low",
        description: "Use low reasoning effort",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort medium",
        description: "Use medium reasoning effort",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort high",
        description: "Use high reasoning effort",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort xhigh",
        description: "Use extra-high reasoning effort",
        requires_argument: false,
    },
    SlashCommand {
        name: "effort off",
        description: "Omit reasoning_effort from API requests",
        requires_argument: false,
    },
    SlashCommand {
        name: "status",
        description: "Show agent status",
        requires_argument: false,
    },
    SlashCommand {
        name: "clear",
        description: "Clear the conversation",
        requires_argument: false,
    },
    SlashCommand {
        name: "quit",
        description: "Exit the terminal assistant",
        requires_argument: false,
    },
    SlashCommand {
        name: "exit",
        description: "Exit the terminal assistant",
        requires_argument: false,
    },
];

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
    let composer_height = (state.input.matches('\n').count() + 3).clamp(5, 8) as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(4),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(frame.area());

    let header = Paragraph::new(Text::from(vec![
        Line::from(vec![
            Span::styled("  ● ", Style::default().fg(Color::LightCyan)),
            Span::styled(
                "INTERPRETER-RS",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  ·  terminal coding assistant",
                Style::default().fg(Color::Gray),
            ),
            Span::styled(format!("  ·  {model}"), Style::default().fg(Color::Cyan)),
        ]),
        Line::from(Span::styled(
            "  Your workspace, your approvals",
            Style::default().fg(Color::DarkGray),
        )),
    ]))
    .alignment(Alignment::Left);
    frame.render_widget(header, chunks[0]);

    let mut lines = Vec::new();
    if state.messages.is_empty() {
        let inner_height = chunks[1].height.saturating_sub(2) as usize;
        let top_padding = inner_height.saturating_sub(6) / 2;
        lines.resize_with(top_padding, || Line::from(""));
        lines.push(Line::from(Span::styled(
            "A focused coding workspace",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "Ask questions, explore files, or describe a code change.",
            Style::default().fg(Color::Gray),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("Enter", Style::default().fg(Color::Cyan)),
            Span::styled(" send   ", Style::default().fg(Color::DarkGray)),
            Span::styled("Shift+Enter", Style::default().fg(Color::Cyan)),
            Span::styled(" newline   ", Style::default().fg(Color::DarkGray)),
            Span::styled("/", Style::default().fg(Color::Cyan)),
            Span::styled(" commands", Style::default().fg(Color::DarkGray)),
        ]));
        lines.push(Line::from(Span::styled(
            "File edits and commands pause for your approval.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    for message in &state.messages {
        let (label, color) = match message.role.as_str() {
            "user" => ("› YOU", Color::Green),
            "approval" => ("! APPROVAL REQUIRED", Color::Yellow),
            "tool" => ("↳ TOOL RESULT", Color::Yellow),
            "workspace" => ("# WORKSPACE", Color::Blue),
            _ => ("◆ ASSISTANT", Color::LightCyan),
        };
        lines.push(Line::from(Span::styled(
            label,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        lines.extend(
            message
                .content
                .lines()
                .map(|line| Line::from(format!("  {line}"))),
        );
        lines.push(Line::from(""));
    }
    if request_in_flight {
        lines.push(Line::from(Span::styled(
            "ASSISTANT  Thinking...",
            Style::default().fg(Color::Yellow),
        )));
    }
    let transcript_text = Text::from(lines);
    let transcript_height = chunks[1].height as usize;
    let transcript_width = chunks[1].width;
    let total_lines = wrapped_line_count(&transcript_text, transcript_width);
    let max_scroll = total_lines.saturating_sub(transcript_height);
    let scroll = max_scroll.saturating_sub(state.scroll as usize) as u16;
    let transcript = Paragraph::new(transcript_text)
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    frame.render_widget(transcript, chunks[1]);

    let cursor_before = &state.input[..state.cursor.min(state.input.len())];
    let cursor_row = cursor_before.matches('\n').count();
    let cursor_column = UnicodeWidthStr::width(cursor_before.rsplit('\n').next().unwrap_or(""));
    let input_height = chunks[2].height.saturating_sub(1) as usize;
    let input_scroll = cursor_row.saturating_sub(input_height.saturating_sub(1));
    let composer_lines = if state.input.is_empty() {
        vec![Line::from(vec![
            Span::styled("› ", Style::default().fg(Color::Cyan)),
            Span::styled(
                "Ask anything, or type / for commands...",
                Style::default().fg(Color::DarkGray),
            ),
        ])]
    } else {
        state
            .input
            .split('\n')
            .enumerate()
            .map(|(index, line)| {
                Line::from(vec![
                    Span::styled(
                        if index == 0 { "› " } else { "  " },
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::raw(line),
                ])
            })
            .collect()
    };
    let composer = Paragraph::new(Text::from(composer_lines))
        .style(Style::default().fg(Color::White))
        .wrap(Wrap { trim: false })
        .scroll((input_scroll as u16, 0));
    let separator = Line::from(Span::styled(
        "─".repeat(chunks[2].width as usize),
        Style::default().fg(Color::DarkGray),
    ));
    frame.render_widget(
        Paragraph::new(separator),
        ratatui::layout::Rect {
            x: chunks[2].x,
            y: chunks[2].y,
            width: chunks[2].width,
            height: 1,
        },
    );
    let composer_area = ratatui::layout::Rect {
        y: chunks[2].y.saturating_add(1),
        height: chunks[2].height.saturating_sub(1),
        ..chunks[2]
    };
    frame.render_widget(composer, composer_area);
    let cursor_x = (cursor_column as u16 + 2).min(composer_area.width.saturating_sub(1));
    let cursor_y = (cursor_row.saturating_sub(input_scroll) as u16)
        .min(composer_area.height.saturating_sub(1))
        + composer_area.y;
    frame.set_cursor_position((composer_area.x + cursor_x, cursor_y));

    let status = if state.status.is_empty() {
        Line::from(vec![
            Span::styled(
                if request_in_flight {
                    "  ● Working "
                } else {
                    "  ● Ready "
                },
                Style::default().fg(if request_in_flight {
                    Color::Yellow
                } else {
                    Color::Green
                }),
            ),
            Span::styled(
                "· /help for commands · /quit to exit",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else {
        Line::from(Span::styled(
            format!("  {}", state.status),
            Style::default().fg(Color::Yellow),
        ))
    };
    frame.render_widget(Paragraph::new(status), chunks[3]);

    let suggestions = slash_suggestions(state);
    if !suggestions.is_empty() {
        let available_height = chunks[2].y.saturating_sub(chunks[0].y + chunks[0].height);
        let rows = suggestions
            .len()
            .min(7)
            .min(available_height.saturating_sub(2) as usize);
        if rows > 0 {
            let popup_height = rows as u16 + 2;
            let popup_area = ratatui::layout::Rect {
                x: chunks[2].x,
                y: chunks[2].y - popup_height,
                width: chunks[2].width,
                height: popup_height,
            };
            let selected = state.slash_selection.min(suggestions.len() - 1);
            let first = selected
                .saturating_add(1)
                .saturating_sub(rows)
                .min(selected);
            let items = suggestions[first..(first + rows)]
                .iter()
                .map(|command| {
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("/{}", command.name),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(format!("  {}", command.description)),
                    ]))
                })
                .collect::<Vec<_>>();
            let mut list_state = ListState::default();
            list_state.select(Some(selected - first));
            let popup = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(Style::default().fg(Color::Cyan))
                        .title(
                            " Commands · ↑/↓ PgUp/PgDn · Enter select/run · Tab complete · Esc close ",
                        ),
                )
                .highlight_style(
                    Style::default()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("› ");
            frame.render_widget(Clear, popup_area);
            frame.render_stateful_widget(popup, popup_area, &mut list_state);
        }
    }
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
    handle_key(state, key)
}

fn handle_key(state: &mut UiState, key: event::KeyEvent) -> anyhow::Result<Option<UiAction>> {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Ok(Some(UiAction::Quit));
    }
    if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
        insert_text(state, "\n");
        return Ok(None);
    }
    match key.code {
        KeyCode::Enter => {
            if let Some(command) = selected_slash_suggestion(state) {
                return accept_slash_command(state, command);
            }
            let prompt = state.input.clone();
            add_prompt_history(state, &prompt);
            let input = std::mem::take(&mut state.input);
            state.cursor = 0;
            state.slash_selection = 0;
            reset_history_navigation(state);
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
                state.slash_selection = 0;
                state.slash_popup_dismissed = false;
                reset_history_navigation(state);
            }
            Ok(None)
        }
        KeyCode::Delete => {
            if let Some(character) = state.input[state.cursor..].chars().next() {
                state
                    .input
                    .drain(state.cursor..state.cursor + character.len_utf8());
                state.slash_selection = 0;
                state.slash_popup_dismissed = false;
                reset_history_navigation(state);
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
            if !slash_suggestions(state).is_empty() {
                state.slash_popup_dismissed = true;
            } else {
                state.input.clear();
                state.cursor = 0;
                state.slash_selection = 0;
                state.slash_popup_dismissed = false;
                reset_history_navigation(state);
            }
            Ok(None)
        }
        KeyCode::Up if !slash_suggestions(state).is_empty() => {
            let count = slash_suggestions(state).len();
            state.slash_selection = if state.slash_selection == 0 {
                count - 1
            } else {
                state.slash_selection - 1
            };
            Ok(None)
        }
        KeyCode::Up if state.input.contains('\n') && state.history_position.is_none() => Ok(None),
        KeyCode::Up => {
            show_previous_prompt(state);
            Ok(None)
        }
        KeyCode::Down if !slash_suggestions(state).is_empty() => {
            let count = slash_suggestions(state).len();
            state.slash_selection = (state.slash_selection + 1) % count;
            Ok(None)
        }
        KeyCode::Down if state.input.contains('\n') && state.history_position.is_none() => Ok(None),
        KeyCode::Down => {
            show_next_prompt(state);
            Ok(None)
        }
        KeyCode::Tab if selected_slash_suggestion(state).is_some() => {
            let command = selected_slash_suggestion(state).expect("selection checked");
            complete_slash_command(state, command);
            Ok(None)
        }
        KeyCode::PageUp => {
            if !slash_suggestions(state).is_empty() {
                state.slash_selection = state.slash_selection.saturating_sub(5);
            } else {
                state.scroll = state.scroll.saturating_add(5);
            }
            Ok(None)
        }
        KeyCode::PageDown => {
            if !slash_suggestions(state).is_empty() {
                state.slash_selection = (state.slash_selection + 5)
                    .min(slash_suggestions(state).len().saturating_sub(1));
            } else {
                state.scroll = state.scroll.saturating_sub(5);
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn insert_text(state: &mut UiState, text: &str) {
    state.input.insert_str(state.cursor, text);
    state.cursor += text.len();
    state.slash_selection = 0;
    state.slash_popup_dismissed = false;
    reset_history_navigation(state);
}

fn add_prompt_history(state: &mut UiState, prompt: &str) {
    if prompt.trim().is_empty() {
        return;
    }
    if state
        .prompt_history
        .last()
        .is_none_or(|previous| previous != prompt)
    {
        state.prompt_history.push(prompt.to_owned());
        if state.prompt_history.len() > MAX_PROMPT_HISTORY {
            state.prompt_history.remove(0);
        }
    }
    reset_history_navigation(state);
}

fn reset_history_navigation(state: &mut UiState) {
    state.history_position = None;
    state.history_draft = None;
}

fn show_previous_prompt(state: &mut UiState) {
    if state.prompt_history.is_empty() {
        return;
    }
    let position = match state.history_position {
        Some(0) => return,
        Some(position) => position - 1,
        None => {
            state.history_draft = Some((state.input.clone(), state.cursor));
            state.prompt_history.len() - 1
        }
    };
    state.history_position = Some(position);
    state.input = state.prompt_history[position].clone();
    state.cursor = state.input.len();
}

fn show_next_prompt(state: &mut UiState) {
    let Some(position) = state.history_position else {
        return;
    };
    if position + 1 < state.prompt_history.len() {
        let next = position + 1;
        state.history_position = Some(next);
        state.input = state.prompt_history[next].clone();
        state.cursor = state.input.len();
    } else {
        state.history_position = None;
        if let Some((draft, cursor)) = state.history_draft.take() {
            state.input = draft;
            state.cursor = cursor.min(state.input.len());
        }
    }
}

fn slash_suggestions(state: &UiState) -> Vec<&'static SlashCommand> {
    if state.slash_popup_dismissed
        || state.cursor == 0
        || state
            .input
            .get(..state.cursor)
            .is_none_or(|prefix| !prefix.starts_with('/'))
    {
        return Vec::new();
    }
    let Some(command_prefix) = state.input.strip_prefix('/') else {
        return Vec::new();
    };
    let command_prefix = command_prefix.to_lowercase();
    if let Some((root, subcommand_prefix)) = command_prefix.split_once(char::is_whitespace) {
        if subcommand_prefix.contains(char::is_whitespace)
            || !matches!(root, "session" | "worktree" | "effort")
        {
            return Vec::new();
        }
        let nested_prefix = format!("{root} ");
        SLASH_COMMANDS
            .iter()
            .filter(|command| {
                command
                    .name
                    .strip_prefix(&nested_prefix)
                    .is_some_and(|name| name.starts_with(subcommand_prefix))
            })
            .collect()
    } else {
        SLASH_COMMANDS
            .iter()
            .filter(|command| command.name.starts_with(&command_prefix))
            .collect()
    }
}

fn selected_slash_suggestion(state: &UiState) -> Option<&'static SlashCommand> {
    let suggestions = slash_suggestions(state);
    suggestions
        .get(
            state
                .slash_selection
                .min(suggestions.len().saturating_sub(1)),
        )
        .copied()
}

fn complete_slash_command(state: &mut UiState, command: &SlashCommand) {
    state.input = format!(
        "/{}{}",
        command.name,
        if command.requires_argument { " " } else { "" }
    );
    state.cursor = state.input.len();
    state.slash_selection = 0;
    state.slash_popup_dismissed = false;
    reset_history_navigation(state);
}

fn accept_slash_command(
    state: &mut UiState,
    command: &SlashCommand,
) -> anyhow::Result<Option<UiAction>> {
    let typed_command = state.input.trim_end();
    if command.requires_argument && typed_command == format!("/{}", command.name) {
        complete_slash_command(state, command);
        return Ok(None);
    }
    if command.requires_argument {
        complete_slash_command(state, command);
        return Ok(None);
    }
    state.input.clear();
    state.cursor = 0;
    state.slash_selection = 0;
    state.slash_popup_dismissed = false;
    add_prompt_history(state, &format!("/{}", command.name));
    Ok(Some(UiAction::Submit(format!("/{}", command.name))))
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
    fn prompt_history_browsing_restores_the_original_draft_and_cursor() {
        let mut state = UiState {
            input: "draft界".to_owned(),
            cursor: "draft".len(),
            ..UiState::default()
        };
        add_prompt_history(&mut state, "first");
        add_prompt_history(&mut state, "second");

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        )
        .expect("browse newest prompt");
        assert_eq!(state.input, "second");
        assert_eq!(state.cursor, state.input.len());

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        )
        .expect("browse older prompt");
        assert_eq!(state.input, "first");

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        )
        .expect("browse newer prompt");
        assert_eq!(state.input, "second");

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        )
        .expect("restore draft");
        assert_eq!(state.input, "draft界");
        assert_eq!(state.cursor, "draft".len());
    }

    #[test]
    fn prompt_history_omits_empty_and_adjacent_duplicate_prompts() {
        let mut state = UiState::default();
        add_prompt_history(&mut state, "");
        add_prompt_history(&mut state, "same");
        add_prompt_history(&mut state, "same");
        add_prompt_history(&mut state, "different");
        add_prompt_history(&mut state, "same");

        assert_eq!(state.prompt_history, ["same", "different", "same"]);
    }

    #[test]
    fn slash_popup_navigation_takes_priority_over_prompt_history() {
        let mut state = UiState {
            input: "/".to_owned(),
            cursor: 1,
            ..UiState::default()
        };
        add_prompt_history(&mut state, "previous prompt");

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        )
        .expect("navigate slash popup");

        assert_eq!(state.input, "/");
        assert_eq!(state.slash_selection, slash_suggestions(&state).len() - 1);
        assert_eq!(state.history_position, None);

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        )
        .expect("navigate slash popup down");
        assert_eq!(state.slash_selection, 0);
        assert_eq!(state.input, "/");
        assert_eq!(state.history_position, None);
    }

    #[test]
    fn history_keys_do_not_replace_a_multiline_draft() {
        let mut state = UiState {
            input: "first line\nsecond line".to_owned(),
            cursor: 5,
            ..UiState::default()
        };
        add_prompt_history(&mut state, "previous prompt");

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        )
        .expect("preserve multiline draft");

        assert_eq!(state.input, "first line\nsecond line");
        assert_eq!(state.cursor, 5);
        assert_eq!(state.history_position, None);
    }

    #[test]
    fn transcript_wrap_counts_wide_characters() {
        let text = Text::from("a界b");
        assert_eq!(wrapped_line_count(&text, 2), 2);
    }

    #[test]
    fn slash_popup_filters_commands_and_tracks_keyboard_selection() {
        let mut state = UiState {
            input: "/".to_owned(),
            cursor: 1,
            ..UiState::default()
        };
        let suggestions = slash_suggestions(&state);
        assert!(suggestions.len() > 7);

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        )
        .expect("move selection");
        assert_eq!(state.slash_selection, 1);

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        )
        .expect("page selection down");
        assert_eq!(state.slash_selection, 6);
        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        )
        .expect("page selection up");
        assert_eq!(state.slash_selection, 1);
    }

    #[test]
    fn slash_popup_offers_contextual_subcommands() {
        let state = UiState {
            input: "/session ".to_owned(),
            cursor: 9,
            ..UiState::default()
        };
        assert_eq!(
            slash_suggestions(&state)
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>(),
            ["session save", "session load"]
        );

        let state = UiState {
            input: "/worktree r".to_owned(),
            cursor: 11,
            ..UiState::default()
        };
        assert_eq!(
            slash_suggestions(&state)
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>(),
            ["worktree remove", "worktree return"]
        );
    }

    #[test]
    fn slash_popup_suggests_effort_command() {
        let state = UiState {
            input: "/eff".to_owned(),
            cursor: 4,
            ..UiState::default()
        };
        assert_eq!(
            slash_suggestions(&state)
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>(),
            [
                "effort",
                "effort none",
                "effort minimal",
                "effort low",
                "effort medium",
                "effort high",
                "effort xhigh",
                "effort off"
            ]
        );
    }

    #[test]
    fn slash_popup_offers_and_runs_effort_levels() {
        let state = UiState {
            input: "/effort ".to_owned(),
            cursor: 8,
            ..UiState::default()
        };
        assert_eq!(
            slash_suggestions(&state)
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>(),
            [
                "effort none",
                "effort minimal",
                "effort low",
                "effort medium",
                "effort high",
                "effort xhigh",
                "effort off"
            ]
        );

        let mut state = UiState {
            input: "/effort x".to_owned(),
            cursor: 9,
            ..UiState::default()
        };
        assert!(matches!(
            handle_key(
                &mut state,
                event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            )
            .expect("run selected effort"),
            Some(UiAction::Submit(input)) if input == "/effort xhigh"
        ));
    }

    #[test]
    fn slash_popup_tab_completes_and_enter_dispatches_selected_command() {
        let mut state = UiState {
            input: "/hel".to_owned(),
            cursor: 4,
            ..UiState::default()
        };

        assert!(
            handle_key(
                &mut state,
                event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            )
            .expect("complete command")
            .is_none()
        );
        assert_eq!(state.input, "/help");

        assert!(matches!(
            handle_key(
                &mut state,
                event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            )
            .expect("dispatch command"),
            Some(UiAction::Submit(input)) if input == "/help"
        ));
    }

    #[test]
    fn slash_popup_enter_completes_commands_that_need_arguments() {
        let mut state = UiState {
            input: "/sea".to_owned(),
            cursor: 4,
            ..UiState::default()
        };

        assert!(
            handle_key(
                &mut state,
                event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            )
            .expect("complete command")
            .is_none()
        );
        assert_eq!(state.input, "/search ");
        assert!(slash_suggestions(&state).is_empty());
    }

    #[test]
    fn escape_dismisses_slash_popup_without_losing_draft() {
        let mut state = UiState {
            input: "/he".to_owned(),
            cursor: 3,
            ..UiState::default()
        };

        handle_key(
            &mut state,
            event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )
        .expect("dismiss popup");
        assert_eq!(state.input, "/he");
        assert!(slash_suggestions(&state).is_empty());
    }

    #[test]
    fn slash_popup_renders_matching_commands() {
        let state = UiState {
            input: "/he".to_owned(),
            cursor: 3,
            ..UiState::default()
        };
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("initialize test terminal");

        terminal
            .draw(|frame| draw(frame, &state, false, "test-model"))
            .expect("render command popup");

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("/help"));
        assert!(rendered.contains("Show command help"));
        assert!(!rendered.contains("/files"));
    }

    #[test]
    fn empty_chat_shows_welcome_and_inline_prompt() {
        let state = UiState::default();
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("initialize test terminal");

        terminal
            .draw(|frame| draw(frame, &state, false, "test-model"))
            .expect("render empty chat");

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("A focused coding workspace"));
        assert!(rendered.contains("Ask anything, or type / for commands..."));
        assert!(rendered.contains("Enter"));
        assert!(!rendered.contains("Conversation"));
    }
}
