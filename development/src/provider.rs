use crate::config::AppConfig;
use anyhow::{Context, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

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
    stream: bool,
}

pub async fn stream(
    client: &Client,
    config: &AppConfig,
    messages: &[ChatMessage],
    delta_tx: UnboundedSender<String>,
) -> anyhow::Result<()> {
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
            stream: true,
        })
        .send()
        .await
        .context("Could not reach the model API")?;

    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .await
            .context("Could not read the model API error response")?;
        bail!("Model API returned {status}: {}", response_message(&body));
    }

    let mut body_stream = response.bytes_stream();
    let mut pending = Vec::new();
    let mut received_text = false;
    let mut finished = false;
    while let Some(chunk) = body_stream.next().await {
        let chunk = chunk.context("Model API stream failed")?;
        pending.extend_from_slice(&chunk);
        while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(&pending[..newline])
                .trim_end_matches('\r')
                .to_owned();
            pending.drain(..=newline);
            if process_sse_line(&line, &delta_tx, &mut received_text)? {
                finished = true;
                break;
            }
        }
        if finished {
            break;
        }
    }
    if !finished && !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending);
        process_sse_line(line.trim_end_matches('\r'), &delta_tx, &mut received_text)?;
    }
    if !received_text {
        bail!("Model API returned no assistant message");
    }
    Ok(())
}

fn process_sse_line(
    line: &str,
    delta_tx: &UnboundedSender<String>,
    received_text: &mut bool,
) -> anyhow::Result<bool> {
    let Some(data) = line.strip_prefix("data:").map(str::trim_start) else {
        return Ok(false);
    };
    if data == "[DONE]" {
        return Ok(true);
    }

    let event: serde_json::Value =
        serde_json::from_str(data).context("Model API sent an invalid stream event")?;
    if let Some(message) = event
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
    {
        bail!("Model API stream error: {message}");
    }

    if let Some(content) = event
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"))
        .and_then(|delta| delta.get("content"))
        .and_then(serde_json::Value::as_str)
    {
        if !content.is_empty() {
            delta_tx
                .send(content.to_owned())
                .context("Terminal closed before the response completed")?;
            *received_text = true;
        }
    }
    Ok(false)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_text_deltas_and_detects_stream_end() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut received_text = false;

        assert!(
            !process_sse_line(
                r#"data: {"choices":[{"delta":{"content":"hello"}}]}"#,
                &tx,
                &mut received_text,
            )
            .expect("valid delta")
        );
        assert_eq!(rx.try_recv().expect("delta sent"), "hello");
        assert!(received_text);
        assert!(process_sse_line("data: [DONE]", &tx, &mut received_text).expect("end event"));
    }

    #[test]
    fn rejects_provider_stream_errors() {
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let error = process_sse_line(
            r#"data: {"error":{"message":"bad request"}}"#,
            &tx,
            &mut false,
        )
        .expect_err("provider error must be returned");

        assert!(error.to_string().contains("bad request"));
    }
}
