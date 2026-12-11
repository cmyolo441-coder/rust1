use crate::{
    config::AppConfig,
    provider::{self, ChatMessage, ToolCall},
    ui::{self, UiAction},
};
use anyhow::Context;
use reqwest::Client;
use serde::Deserialize;
use std::{collections::VecDeque, path::Path};
use tokio::sync::mpsc;

enum ModelEvent {
    Delta(String),
    Finished(Result<Vec<ToolCall>, String>),
}

enum ApprovedOperation {
    ReadFile,
    WriteFile(String),
}

struct PendingApproval {
    tool_call_id: Option<String>,
    path: String,
    operation: ApprovedOperation,
}

struct AgentContext<'a> {
    client: &'a Client,
    config: &'a AppConfig,
    event_tx: &'a mpsc::UnboundedSender<ModelEvent>,
}

struct TurnState<'a> {
    pending_approval: &'a mut Option<PendingApproval>,
    queued_tool_calls: &'a mut VecDeque<ToolCall>,
    messages: &'a mut Vec<ChatMessage>,
    ui: &'a mut ui::UiState,
    request_in_flight: &'a mut bool,
}

impl PendingApproval {
    fn preview(&self) -> String {
        match &self.operation {
            ApprovedOperation::ReadFile => {
                format!("Model requests permission to read:\n{}", self.path)
            }
            ApprovedOperation::WriteFile(content) => {
                format!("Proposed replacement for {}\n\n{}", self.path, content)
            }
        }
    }
}

#[derive(Deserialize)]
struct ReadFileArguments {
    path: String,
}

#[derive(Deserialize)]
struct WriteFileArguments {
    path: String,
    content: String,
}

pub async fn run(config: AppConfig) -> anyhow::Result<()> {
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .context("Could not initialize the HTTP client")?;
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut messages = Vec::<ChatMessage>::new();
    let mut ui = ui::UiState::default();
    let mut request_in_flight = false;
    let mut config = config;
    let mut write_target: Option<String> = None;
    let mut pending_approval: Option<PendingApproval> = None;
    let mut queued_tool_calls = VecDeque::new();

    ui::with_terminal(|terminal| {
        loop {
            while let Ok(event) = event_rx.try_recv() {
                match event {
                    ModelEvent::Delta(delta) => {
                        if let Some(last) = messages.last_mut() {
                            if last.role == "assistant" {
                                last.content.push_str(&delta);
                            }
                        }
                    }
                    ModelEvent::Finished(result) => {
                        request_in_flight = false;
                        match result {
                            Ok(tool_calls) if !tool_calls.is_empty() => {
                                messages
                                    .push(ChatMessage::assistant_tool_calls(tool_calls.clone()));
                                queued_tool_calls.extend(tool_calls);
                                let workspace = std::env::current_dir()?;
                                if prepare_next_approval(
                                    &mut queued_tool_calls,
                                    &mut pending_approval,
                                    &mut messages,
                                    &mut ui,
                                    &workspace,
                                )? {
                                    start_followup_turn(
                                        &client,
                                        &config,
                                        &mut messages,
                                        &event_tx,
                                        &mut request_in_flight,
                                        &mut ui,
                                    );
                                }
                            }
                            Ok(_) => ui.status.clear(),
                            Err(error) => {
                                if messages.last().is_some_and(|last| {
                                    last.role == "assistant" && last.content.is_empty()
                                }) {
                                    messages.pop();
                                }
                                ui.status = format!("Request failed: {error}");
                            }
                        }
                    }
                }
            }

            ui.messages.clone_from(&messages);
            if let Some(approval) = &pending_approval {
                ui.messages
                    .push(ChatMessage::new("tool", approval.preview()));
            }
            terminal.draw(|frame| ui::draw(frame, &ui, request_in_flight, &config.model))?;

            if let Some(action) = ui::poll_action(&mut ui)? {
                match action {
                    UiAction::Quit => break,
                    UiAction::Submit(text) => {
                        let raw_text = text;
                        let prompt = raw_text.trim().to_owned();
                        if prompt.is_empty() && write_target.is_none() {
                            continue;
                        }
                        if prompt == "/cancel" && write_target.take().is_some() {
                            ui.status = "Pending file content entry cancelled.".to_owned();
                            continue;
                        }
                        if let Some(path) = write_target.take() {
                            match crate::tools::validate_write_content(&raw_text) {
                                Ok(()) => {
                                    pending_approval = Some(PendingApproval {
                                        tool_call_id: None,
                                        path: path.clone(),
                                        operation: ApprovedOperation::WriteFile(raw_text),
                                    });
                                    ui.status = format!(
                                        "Pending replacement for {path}. Review it above, then type /approve or /deny."
                                    );
                                }
                                Err(error) => {
                                    ui.status = format!("Invalid file content: {error:#}");
                                }
                            }
                            continue;
                        }

                        if request_in_flight && !matches!(prompt.as_str(), "/quit" | "/exit") {
                            ui.status = "Wait for the current model response to finish.".to_owned();
                            continue;
                        }
                        if pending_approval.is_some()
                            && !matches!(
                                prompt.as_str(),
                                "/approve" | "/deny" | "/cancel" | "/clear" | "/quit" | "/exit"
                            )
                        {
                            ui.status =
                                "Approve or deny the proposed tool action first.".to_owned();
                            continue;
                        }

                        match prompt.as_str() {
                            "/quit" | "/exit" => break,
                            "/clear" => {
                                messages.clear();
                                write_target = None;
                                pending_approval = None;
                                queued_tool_calls.clear();
                                ui.status = "Conversation cleared.".to_owned();
                            }
                            "/help" => {
                                ui.status = "Type a message; /read <path>; /write <path>; /approve; /deny; /cancel; /model; /clear; /quit".to_owned();
                            }
                            _ if prompt.starts_with("/read ") => {
                                let path = prompt["/read ".len()..].trim();
                                if path.is_empty() {
                                    ui.status =
                                        "Usage: /read <path-relative-to-working-dir>".to_owned();
                                } else {
                                    match crate::tools::read_text_file(
                                        &std::env::current_dir()?,
                                        path,
                                    ) {
                                        Ok(contents) => {
                                            messages.push(ChatMessage::new(
                                                "user",
                                                format!(
                                                    "File context explicitly requested by the user: {path}\n```\n{contents}\n```"
                                                ),
                                            ));
                                            ui.status = format!(
                                                "Added {path} to conversation context; ask about it next."
                                            );
                                        }
                                        Err(error) => {
                                            ui.status = format!("Could not read file: {error:#}");
                                        }
                                    }
                                }
                            }
                            "/model" => {
                                ui.status = format!("Current model: {}", config.model);
                            }
                            _ if prompt.starts_with("/model ") => {
                                let model = prompt["/model ".len()..].trim();
                                if model.is_empty() {
                                    ui.status = "Usage: /model <model-name>".to_owned();
                                } else {
                                    config.model = model.to_owned();
                                    ui.status = format!("Model set to {}.", config.model);
                                }
                            }
                            "/status" => {
                                ui.status = format!("Model: {}", config.model);
                            }
                            "/deny" | "/cancel" => {
                                let mut state = TurnState {
                                    pending_approval: &mut pending_approval,
                                    queued_tool_calls: &mut queued_tool_calls,
                                    messages: &mut messages,
                                    ui: &mut ui,
                                    request_in_flight: &mut request_in_flight,
                                };
                                let context = AgentContext {
                                    client: &client,
                                    config: &config,
                                    event_tx: &event_tx,
                                };
                                deny_pending_action(&mut state, &context)?;
                            }
                            "/approve" => {
                                let mut state = TurnState {
                                    pending_approval: &mut pending_approval,
                                    queued_tool_calls: &mut queued_tool_calls,
                                    messages: &mut messages,
                                    ui: &mut ui,
                                    request_in_flight: &mut request_in_flight,
                                };
                                let context = AgentContext {
                                    client: &client,
                                    config: &config,
                                    event_tx: &event_tx,
                                };
                                approve_pending_action(&mut state, &context)?;
                            }
                            _ if prompt.starts_with("/write ") => {
                                let path = prompt["/write ".len()..].trim();
                                match crate::tools::validate_write_target(
                                    &std::env::current_dir()?,
                                    path,
                                ) {
                                    Ok(_) => {
                                        write_target = Some(path.to_owned());
                                        ui.status = format!(
                                            "Type the complete replacement for {path}, then submit; /approve is required to save."
                                        );
                                    }
                                    Err(error) => {
                                        ui.status = format!("Invalid write target: {error:#}");
                                    }
                                }
                            }
                            _ => {
                                messages.push(ChatMessage::new("user", prompt));
                                start_followup_turn(
                                    &client,
                                    &config,
                                    &mut messages,
                                    &event_tx,
                                    &mut request_in_flight,
                                    &mut ui,
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    })
}

fn prepare_next_approval(
    queued_tool_calls: &mut VecDeque<ToolCall>,
    pending_approval: &mut Option<PendingApproval>,
    messages: &mut Vec<ChatMessage>,
    ui: &mut ui::UiState,
    workspace: &Path,
) -> anyhow::Result<bool> {
    while let Some(call) = queued_tool_calls.pop_front() {
        match call.name.as_str() {
            "read_file" => {
                let arguments: ReadFileArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid read_file arguments: {error}"),
                        ));
                        continue;
                    }
                };
                match crate::tools::validate_read_target(workspace, &arguments.path) {
                    Ok(_) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: arguments.path,
                            operation: ApprovedOperation::ReadFile,
                        });
                        ui.status = "Model requests reading a workspace file. Review the path, then /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("File read request rejected: {error:#}"),
                    )),
                }
            }
            "propose_file_write" => {
                let arguments: WriteFileArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid propose_file_write arguments: {error}"),
                        ));
                        continue;
                    }
                };
                if let Err(error) = crate::tools::validate_write_content(&arguments.content) {
                    messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("File write proposal rejected: {error:#}"),
                    ));
                    continue;
                }
                match crate::tools::validate_write_target(workspace, &arguments.path) {
                    Ok(_) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: arguments.path,
                            operation: ApprovedOperation::WriteFile(arguments.content),
                        });
                        ui.status = "Model proposed a file replacement. Review it above, then /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("File write proposal rejected: {error:#}"),
                    )),
                }
            }
            _ => messages.push(ChatMessage::tool_result(
                call.id,
                format!("Tool `{}` is not available.", call.name),
            )),
        }
    }
    Ok(true)
}

fn approve_pending_action(
    state: &mut TurnState<'_>,
    context: &AgentContext<'_>,
) -> anyhow::Result<()> {
    let Some(approval) = state.pending_approval.take() else {
        state.ui.status = "No pending action to approve.".to_owned();
        return Ok(());
    };
    let tool_call_id = approval.tool_call_id;
    let is_model_action = tool_call_id.is_some();
    let workspace = std::env::current_dir()?;
    let result = match approval.operation {
        ApprovedOperation::ReadFile => crate::tools::read_text_file(&workspace, &approval.path),
        ApprovedOperation::WriteFile(content) => {
            crate::tools::write_text_file(&workspace, &approval.path, &content)
                .map(|path| format!("File saved: {}", path.display()))
        }
    };
    match result {
        Ok(output) => {
            if let Some(call_id) = tool_call_id {
                state
                    .messages
                    .push(ChatMessage::tool_result(call_id, output));
            }
            state.ui.status = format!("Approved action completed for {}.", approval.path);
        }
        Err(error) => {
            if let Some(call_id) = tool_call_id {
                state.messages.push(ChatMessage::tool_result(
                    call_id,
                    format!("Approved action failed: {error:#}"),
                ));
            }
            state.ui.status = format!("Approved action failed: {error:#}");
        }
    }
    if is_model_action {
        continue_after_tool_actions(state, context)?;
    }
    Ok(())
}

fn deny_pending_action(
    state: &mut TurnState<'_>,
    context: &AgentContext<'_>,
) -> anyhow::Result<()> {
    let Some(approval) = state.pending_approval.take() else {
        state.ui.status = "No pending action to deny.".to_owned();
        return Ok(());
    };
    let Some(call_id) = approval.tool_call_id else {
        state.ui.status = format!("Denied action for {}.", approval.path);
        return Ok(());
    };
    state.messages.push(ChatMessage::tool_result(
        call_id,
        "The user denied this action.".to_owned(),
    ));
    state.ui.status = format!("Denied action for {}.", approval.path);
    continue_after_tool_actions(state, context)
}

fn continue_after_tool_actions(
    state: &mut TurnState<'_>,
    context: &AgentContext<'_>,
) -> anyhow::Result<()> {
    let workspace = std::env::current_dir()?;
    if prepare_next_approval(
        state.queued_tool_calls,
        state.pending_approval,
        state.messages,
        state.ui,
        &workspace,
    )? {
        start_followup_turn(
            context.client,
            context.config,
            state.messages,
            context.event_tx,
            state.request_in_flight,
            state.ui,
        );
    }
    Ok(())
}

fn start_followup_turn(
    client: &Client,
    config: &AppConfig,
    messages: &mut Vec<ChatMessage>,
    event_tx: &mpsc::UnboundedSender<ModelEvent>,
    request_in_flight: &mut bool,
    ui: &mut ui::UiState,
) {
    let history = messages.clone();
    messages.push(ChatMessage::new("assistant", ""));
    *request_in_flight = true;
    ui.status.clear();
    let client = client.clone();
    let config = config.clone();
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
        let stream_tx = event_tx.clone();
        let stream_task = tokio::spawn(async move {
            provider::stream(&client, &config, &history, delta_tx, true)
                .await
                .map_err(|error| format!("{error:#}"))
        });
        while let Some(delta) = delta_rx.recv().await {
            if event_tx.send(ModelEvent::Delta(delta)).is_err() {
                return;
            }
        }
        let result = stream_task
            .await
            .map_err(|error| format!("Model task failed: {error}"))
            .and_then(|result| result);
        let _ = stream_tx.send(ModelEvent::Finished(result));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn model_file_write_waits_for_explicit_approval() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let target = workspace.path().join("sample.rs");
        fs::write(&target, "original").expect("write fixture");
        let call = ToolCall {
            id: "call_1".to_owned(),
            name: "propose_file_write".to_owned(),
            arguments: r#"{"path":"sample.rs","content":"replacement"}"#.to_owned(),
        };
        let mut queued = VecDeque::from([call]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        let should_resume = prepare_next_approval(
            &mut queued,
            &mut pending,
            &mut messages,
            &mut ui,
            workspace.path(),
        )
        .expect("valid proposal");

        assert!(!should_resume);
        assert_eq!(
            fs::read_to_string(target).expect("unchanged file"),
            "original"
        );
        assert!(pending.is_some());
        assert!(ui.status.contains("/approve or /deny"));
    }

    #[test]
    fn model_file_write_rejects_paths_outside_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let call = ToolCall {
            id: "call_2".to_owned(),
            name: "propose_file_write".to_owned(),
            arguments: r#"{"path":"../outside.rs","content":"no"}"#.to_owned(),
        };
        let mut queued = VecDeque::from([call]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        assert!(
            prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("unsafe path becomes a tool result")
        );
        assert!(pending.is_none());
        assert_eq!(messages[0].role, "tool");
        assert!(messages[0].content.contains("outside"));
    }
}
