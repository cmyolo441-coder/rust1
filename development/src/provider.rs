use crate::config::AppConfig;
use anyhow::{Context, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
        }
    }
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage>,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChatMessage,
}

pub async fn complete(
    client: &Client,
    config: &AppConfig,
    messages: &[ChatMessage],
) -> anyhow::Result<String> {
    let mut request_messages = Vec::with_capacity(messages.len() + 1);
    request_messages.push(ChatMessage::new(
        "system",
        "You are a helpful coding assistant. Explain code clearly and do not claim to have executed code or changed files.",
    ));
    request_messages.extend_from_slice(messages);

    let response = client
        .post(config.chat_completions_url())
        .bearer_auth(&config.api_key)
        .json(&ChatRequest {
            model: &config.model,
            messages: request_messages,
        })
        .send()
        .await
        .context("Could not reach the model API")?;

    let status = response.status();
    let body = response
        .text()
        .await
        .context("Could not read the model API response")?;
    if !status.is_success() {
        bail!("Model API returned {status}: {}", response_message(&body));
    }

    let parsed: ChatResponse =
        serde_json::from_str(&body).context("Model API returned an unexpected response")?;
    let answer = parsed
        .choices
        .first()
        .map(|choice| choice.message.content.trim().to_owned())
        .unwrap_or_default();
    if answer.is_empty() {
        bail!("Model API returned no assistant message");
    }
    Ok(answer)
}

fn response_message(body: &str) -> String {
    #[derive(Deserialize)]
    struct ApiError {
        error: Option<ApiErrorMessage>,
    }
    #[derive(Deserialize)]
    struct ApiErrorMessage {
        message: Option<String>,
    }

    serde_json::from_str::<ApiError>(body)
        .ok()
        .and_then(|parsed| parsed.error)
        .and_then(|error| error.message)
        .unwrap_or_else(|| body.chars().take(500).collect())
}
