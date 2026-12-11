use crate::{
    config::AppConfig,
    provider::{self, ChatMessage},
    ui::{self, UiAction},
};
use anyhow::Context;
use reqwest::Client;
use tokio::sync::mpsc;

pub async fn run(config: AppConfig) -> anyhow::Result<()> {
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .context("Could not initialize the HTTP client")?;
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();
    let mut messages = Vec::<ChatMessage>::new();
    let mut ui = ui::UiState::default();
    let mut request_in_flight = false;

    ui::with_terminal(|terminal| {
        loop {
            if let Ok(result) = result_rx.try_recv() {
                request_in_flight = false;
                match result {
                    Ok(answer) => {
                        messages.push(ChatMessage::new("assistant", answer));
                        ui.status.clear();
                    }
                    Err(error) => {
                        ui.status = format!("Request failed: {error:#}");
                    }
                }
            }

            ui.messages.clone_from(&messages);
            terminal.draw(|frame| ui::draw(frame, &ui, request_in_flight))?;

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
                                ui.status = "Type a message; /clear clears the chat; /quit exits."
                                    .to_owned();
                            }
                            _ if request_in_flight => {
                                ui.status = "Wait for the current response to finish.".to_owned();
                            }
                            _ => {
                                messages.push(ChatMessage::new("user", prompt));
                                request_in_flight = true;
                                ui.status.clear();
                                let client = client.clone();
                                let config = config.clone();
                                let history = messages.clone();
                                let tx = result_tx.clone();
                                tokio::spawn(async move {
                                    let result =
                                        provider::complete(&client, &config, &history).await;
                                    let _ = tx.send(result);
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
