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
            terminal.draw(|frame| ui::draw(frame, &ui, request_in_flight, &config.model))?;

            if let Some(action) = ui::poll_action(&mut ui)? {
                match action {
                    UiAction::Quit => break,
                    UiAction::Submit(text) => {
                        let prompt = text.trim().to_owned();
                        if prompt.is_empty() {
                            continue;
                        }
                        match prompt.as_str() {
                            "/quit" | "/exit" => break,
                            "/clear" => {
                                messages.clear();
                                ui.status = "Conversation cleared.".to_owned();
                            }
                            "/help" => {
                                ui.status =
                                    "Type a message; /read <path>; /model [name]; /clear; /quit"
                                        .to_owned();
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
