use crate::{
    config::AppConfig,
    provider::{self, ChatMessage},
    ui::{self, UiAction},
};
use anyhow::Context;
use reqwest::Client;
use tokio::sync::mpsc;

enum ModelEvent {
    Delta(String),
    Finished(Result<(), String>),
}

struct PendingWrite {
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
    let mut pending_write: Option<PendingWrite> = None;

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
                            Ok(()) => ui.status.clear(),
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
            if let Some(write) = &pending_write {
                ui.messages.push(ChatMessage::new(
                    "tool",
                    format!(
                        "Pending file replacement: {}\n\n{}",
                        write.path, write.content
                    ),
                ));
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
                            pending_write = Some(PendingWrite {
                                path: path.clone(),
                                content: raw_text,
                            });
                            ui.status = format!(
                                "Pending replacement for {path}. Review it above, then type /approve or /deny."
                            );
                            continue;
                        }
                        match prompt.as_str() {
                            "/quit" | "/exit" => break,
                            "/clear" => {
                                messages.clear();
                                write_target = None;
                                pending_write = None;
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
                            "/deny" => {
                                if pending_write.take().is_some() {
                                    ui.status = "Pending file write denied.".to_owned();
                                } else {
                                    ui.status = "No pending file write.".to_owned();
                                }
                            }
                            "/cancel" => {
                                if pending_write.take().is_some() {
                                    ui.status = "Pending file write denied.".to_owned();
                                } else {
                                    ui.status = "No pending file write.".to_owned();
                                }
                            }
                            "/approve" => {
                                if let Some(write) = pending_write.take() {
                                    let workspace = std::env::current_dir()?;
                                    match crate::tools::write_text_file(
                                        &workspace,
                                        &write.path,
                                        &write.content,
                                    ) {
                                        Ok(path) => {
                                            ui.status = format!(
                                                "Saved {}.",
                                                path.strip_prefix(&workspace)
                                                    .unwrap_or(&path)
                                                    .display()
                                            );
                                        }
                                        Err(error) => {
                                            ui.status = format!("File write failed: {error:#}");
                                        }
                                    }
                                } else {
                                    ui.status = "No pending file write to approve.".to_owned();
                                }
                            }
                            _ if prompt.starts_with("/write ") => {
                                if pending_write.is_some() {
                                    ui.status =
                                        "Approve or deny the pending write before starting another."
                                            .to_owned();
                                } else {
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
                            }
                            _ if request_in_flight => {
                                ui.status = "Wait for the current response to finish.".to_owned();
                            }
                            _ => {
                                messages.push(ChatMessage::new("user", prompt));
                                let history = messages.clone();
                                messages.push(ChatMessage::new("assistant", ""));
                                request_in_flight = true;
                                ui.status.clear();
                                let client = client.clone();
                                let config = config.clone();
                                let event_tx = event_tx.clone();
                                tokio::spawn(async move {
                                    let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
                                    let stream_tx = event_tx.clone();
                                    let stream_task = tokio::spawn(async move {
                                        provider::stream(&client, &config, &history, delta_tx)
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
                        }
                    }
                }
            }
        }
        Ok(())
    })
}
