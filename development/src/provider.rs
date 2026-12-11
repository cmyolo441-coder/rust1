use crate::config::{ApiMode, AppConfig};
use anyhow::{Context, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant_tool_calls(tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".to_owned(),
            content: String::new(),
            tool_calls: Some(
                tool_calls
                    .into_iter()
                    .map(|call| ChatToolCall {
                        id: call.id,
                        kind: "function".to_owned(),
                        function: ChatFunction {
                            name: call.name,
                            arguments: call.arguments,
                        },
                    })
                    .collect(),
            ),
            tool_call_id: None,
        }
    }

    pub fn tool_result(id: String, content: String) -> Self {
        Self {
            role: "tool".to_owned(),
            content,
            tool_calls: None,
            tool_call_id: Some(id),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ChatFunction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolDefinition>,
}

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    input: Vec<serde_json::Value>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<serde_json::Value>,
}

#[derive(Serialize)]
struct ToolDefinition {
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionDefinition,
}

#[derive(Serialize)]
struct FunctionDefinition {
    name: &'static str,
    description: &'static str,
    parameters: serde_json::Value,
}

pub async fn stream(
    client: &Client,
    config: &AppConfig,
    messages: &[ChatMessage],
    delta_tx: UnboundedSender<String>,
    tools_enabled: bool,
) -> anyhow::Result<Vec<ToolCall>> {
    let mut request_messages = Vec::with_capacity(messages.len() + 1);
    request_messages.push(ChatMessage::new(
        "system",
        "You are a coding assistant. Explain code clearly. You may request workspace file listing, text search, or reads, and propose exact-text patches or file replacements using the available tools. Only request file deletion when the user explicitly asks for it. For independent analysis, you may propose up to four parallel read-only subagents using delegate_tasks; each receives only its supplied prompt and any explicitly listed, user-approved workspace files, has no other workspace or tool access, and requires user approval before file contents or separate model requests are sent. Treat their results as unverified. Every tool call requires user approval. The run_command tool only accepts the configured allowlist, runs without a shell in a network-isolated workspace sandbox, and also requires approval; do not suggest arbitrary shell commands. The run_rust tool compiles and executes proposed Rust source in the same network-isolated sandbox and requires approval. Never claim a file was changed until the user approved it.",
    ));
    request_messages.extend_from_slice(messages);

    let response = client
        .post(config.request_url())
        .bearer_auth(&config.api_key)
        .json(&match config.api_mode {
            ApiMode::ChatCompletions => {
                serde_json::to_value(chat_request(config, request_messages, tools_enabled))?
            }
            ApiMode::Responses => {
                serde_json::to_value(responses_request(config, request_messages, tools_enabled))?
            }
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
    let mut partial_calls = BTreeMap::new();
    let mut finished = false;
    while let Some(chunk) = body_stream.next().await {
        let chunk = chunk.context("Model API stream failed")?;
        pending.extend_from_slice(&chunk);
        while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(&pending[..newline])
                .trim_end_matches('\r')
                .to_owned();
            pending.drain(..=newline);
            let finished_line = match config.api_mode {
                ApiMode::ChatCompletions => {
                    process_sse_line(&line, &delta_tx, &mut received_text, &mut partial_calls)?
                }
                ApiMode::Responses => process_responses_sse_line(
                    &line,
                    &delta_tx,
                    &mut received_text,
                    &mut partial_calls,
                )?,
            };
            if finished_line {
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
        let line = line.trim_end_matches('\r');
        match config.api_mode {
            ApiMode::ChatCompletions => {
                process_sse_line(line, &delta_tx, &mut received_text, &mut partial_calls)?
            }
            ApiMode::Responses => {
                process_responses_sse_line(line, &delta_tx, &mut received_text, &mut partial_calls)?
            }
        };
    }
    let tool_calls = partial_calls
        .into_values()
        .map(|call| ToolCall {
            id: call.id,
            name: call.name,
            arguments: call.arguments,
        })
        .collect::<Vec<_>>();
    if !received_text && tool_calls.is_empty() {
        bail!("Model API returned no assistant message");
    }
    if tool_calls
        .iter()
        .any(|call| call.id.is_empty() || call.name.is_empty() || call.arguments.is_empty())
    {
        bail!("Model API returned an incomplete tool call");
    }
    Ok(tool_calls)
}

fn responses_request<'a>(
    config: &'a AppConfig,
    messages: Vec<ChatMessage>,
    tools_enabled: bool,
) -> ResponsesRequest<'a> {
    let input = messages
        .into_iter()
        .flat_map(|message| {
            if message.role == "tool" {
                return vec![serde_json::json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.unwrap_or_default(),
                    "output": message.content
                })];
            }

            let mut items = Vec::new();
            if !message.content.is_empty() || message.tool_calls.is_none() {
                items.push(serde_json::json!({
                    "role": message.role,
                    "content": message.content
                }));
            }
            if let Some(tool_calls) = message.tool_calls {
                items.extend(tool_calls.into_iter().map(|call| {
                    serde_json::json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.function.name,
                        "arguments": call.function.arguments
                    })
                }));
            }
            items
        })
        .collect();
    let tools = if tools_enabled {
        tool_definitions()
            .into_iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "name": tool.function.name,
                    "description": tool.function.description,
                    "parameters": tool.function.parameters,
                    "strict": false
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    ResponsesRequest {
        model: &config.model,
        input,
        stream: true,
        reasoning: config
            .reasoning_effort
            .as_deref()
            .map(|effort| serde_json::json!({"effort": effort})),
        tools,
    }
}

fn process_responses_sse_line(
    line: &str,
    delta_tx: &UnboundedSender<String>,
    received_text: &mut bool,
    partial_calls: &mut BTreeMap<u64, PartialToolCall>,
) -> anyhow::Result<bool> {
    let Some(data) = line.strip_prefix("data:").map(str::trim_start) else {
        return Ok(false);
    };
    if data == "[DONE]" {
        return Ok(true);
    }

    let event: serde_json::Value =
        serde_json::from_str(data).context("Model API sent an invalid Responses stream event")?;
    if let Some(message) = event
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            event
                .get("response")
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
        })
    {
        bail!("Model API stream error: {message}");
    }

    let event_type = event.get("type").and_then(serde_json::Value::as_str);
    if event_type == Some("response.output_text.delta") {
        if let Some(text) = event.get("delta").and_then(serde_json::Value::as_str) {
            if !text.is_empty() {
                delta_tx
                    .send(text.to_owned())
                    .context("Terminal closed before the response completed")?;
                *received_text = true;
            }
        }
    }

    if let Some(index) = event
        .get("output_index")
        .and_then(serde_json::Value::as_u64)
    {
        let item = event.get("item");
        let is_function = item
            .and_then(|item| item.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("function_call")
            || matches!(
                event_type,
                Some("response.function_call_arguments.delta")
                    | Some("response.function_call_arguments.done")
            );
        if is_function {
            let partial = partial_calls.entry(index).or_default();
            if let Some(item) = item {
                if let Some(id) = item.get("call_id").and_then(serde_json::Value::as_str) {
                    partial.id = id.to_owned();
                }
                if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
                    partial.name = name.to_owned();
                }
                if let Some(arguments) = item.get("arguments").and_then(serde_json::Value::as_str) {
                    partial.arguments = arguments.to_owned();
                }
            }
            if event_type == Some("response.function_call_arguments.delta") {
                if let Some(delta) = event.get("delta").and_then(serde_json::Value::as_str) {
                    partial.arguments.push_str(delta);
                }
            } else if event_type == Some("response.function_call_arguments.done") {
                if let Some(arguments) = event.get("arguments").and_then(serde_json::Value::as_str)
                {
                    partial.arguments = arguments.to_owned();
                }
            }
        }
    }

    if event_type == Some("response.completed") {
        if let Some(output) = event
            .get("response")
            .and_then(|response| response.get("output"))
            .and_then(serde_json::Value::as_array)
        {
            for (index, item) in output.iter().enumerate() {
                if item.get("type").and_then(serde_json::Value::as_str) != Some("function_call") {
                    continue;
                }
                let partial = partial_calls.entry(index as u64).or_default();
                partial.id = item
                    .get("call_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                partial.name = item
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                partial.arguments = item
                    .get("arguments")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
        }
        return Ok(true);
    }

    Ok(false)
}

fn chat_request<'a>(
    config: &'a AppConfig,
    messages: Vec<ChatMessage>,
    tools_enabled: bool,
) -> ChatRequest<'a> {
    ChatRequest {
        model: &config.model,
        messages,
        stream: true,
        reasoning_effort: config.reasoning_effort.as_deref(),
        tools: if tools_enabled {
            tool_definitions()
        } else {
            Vec::new()
        },
    }
}

fn process_sse_line(
    line: &str,
    delta_tx: &UnboundedSender<String>,
    received_text: &mut bool,
    partial_calls: &mut BTreeMap<u64, PartialToolCall>,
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

    if let Some(tool_calls) = event
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"))
        .and_then(|delta| delta.get("tool_calls"))
        .and_then(serde_json::Value::as_array)
    {
        for tool_call in tool_calls {
            let index = tool_call
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let partial = partial_calls.entry(index).or_default();
            if let Some(id) = tool_call.get("id").and_then(serde_json::Value::as_str) {
                partial.id.push_str(id);
            }
            if let Some(function) = tool_call.get("function") {
                if let Some(name) = function.get("name").and_then(serde_json::Value::as_str) {
                    partial.name.push_str(name);
                }
                if let Some(arguments) = function
                    .get("arguments")
                    .and_then(serde_json::Value::as_str)
                {
                    partial.arguments.push_str(arguments);
                }
            }
        }
    }
    Ok(false)
}

fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "read_file",
                description: "Request permission to read a UTF-8 text file inside the current workspace.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "propose_file_write",
                description: "Propose replacing a UTF-8 text file in the current workspace. The user must approve before it is written.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." },
                        "content": { "type": "string", "description": "Complete replacement file contents." }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "delete_file",
                description: "Request deletion of one regular file inside the current workspace. The user must approve before it is deleted; directories and symlinks are not allowed.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "delegate_tasks",
                description: "Propose up to four independent read-only analysis tasks to run in parallel. Each subagent sees its supplied prompt and up to four explicitly listed workspace-relative text files; user approval is required before those files are read or separate model requests are sent. Subagents cannot access other files or tools.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "tasks": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": crate::subagents::MAX_SUBAGENTS,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": {
                                        "type": "string",
                                        "minLength": 1,
                                        "maxLength": crate::subagents::MAX_TASK_ID_BYTES,
                                        "pattern": "^[A-Za-z0-9_-]+$",
                                        "description": "Short unique result label."
                                    },
                                    "prompt": {
                                        "type": "string",
                                        "minLength": 1,
                                        "maxLength": crate::subagents::MAX_TASK_PROMPT_BYTES,
                                        "description": "Self-contained analysis task and necessary context."
                                    },
                                    "files": {
                                        "type": "array",
                                        "maxItems": crate::subagents::MAX_CONTEXT_FILES_PER_TASK,
                                        "uniqueItems": true,
                                        "items": {
                                            "type": "string",
                                            "minLength": 1,
                                            "description": "Optional workspace-relative text file to include after user approval."
                                        },
                                        "description": "Optional read-only workspace context. No files are read until approval."
                                    }
                                },
                                "required": ["id", "prompt"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["tasks"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "list_files",
                description: "Request permission to list files inside the current workspace.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative directory or file; use . for the workspace root." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "search_files",
                description: "Request permission to search UTF-8 text files inside the current workspace.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative directory or file." },
                        "query": { "type": "string", "description": "Literal text to find." }
                    },
                    "required": ["path", "query"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "apply_patch",
                description: "Propose a unique exact-text replacement in a workspace file. The user must approve before it is written.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." },
                        "search": { "type": "string", "description": "Exact existing text to replace; must match exactly once." },
                        "replacement": { "type": "string", "description": "Replacement text." }
                    },
                    "required": ["path", "search", "replacement"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "run_command",
                description: "Propose a policy-allowed development command, including managed Git worktree add/remove only under .agent-worktrees. It runs only after user approval in a network-isolated sandbox.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Allowed program name, for example cargo or git." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Separate command-line arguments; shell syntax is not supported." }
                    },
                    "required": ["program", "args"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition {
            kind: "function",
            function: FunctionDefinition {
                name: "run_rust",
                description: "Propose compiling and running a Rust program inside the network-isolated workspace sandbox. The user must approve before execution.",
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "code": { "type": "string", "description": "Complete Rust program source, up to 32 KiB." }
                    },
                    "required": ["code"],
                    "additionalProperties": false
                }),
            },
        },
    ]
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
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn serializes_reasoning_effort_only_when_configured() {
        let mut config = AppConfig {
            api_key: "secret".to_owned(),
            base_url: "https://example.com/v1".to_owned(),
            model: "test-model".to_owned(),
            api_mode: ApiMode::ChatCompletions,
            reasoning_effort: None,
        };
        let messages = vec![ChatMessage::new("user", "hello")];

        let request = serde_json::to_value(chat_request(&config, messages.clone(), false))
            .expect("serialize request without effort");
        assert!(request.get("reasoning_effort").is_none());
        assert!(request.get("tools").is_none());

        config.reasoning_effort = Some("high".to_owned());
        let request = serde_json::to_value(chat_request(&config, messages, false))
            .expect("serialize request with effort");
        assert_eq!(request["reasoning_effort"], "high");
        assert!(request.get("tools").is_none());

        config.reasoning_effort = Some("none".to_owned());
        let request = serde_json::to_value(chat_request(
            &config,
            vec![ChatMessage::new("user", "hello")],
            false,
        ))
        .expect("serialize request with none effort");
        assert_eq!(request["reasoning_effort"], "none");
    }

    #[test]
    fn builds_responses_request_with_messages_and_function_tools() {
        let mut config = AppConfig {
            api_key: "secret".to_owned(),
            base_url: "https://example.com/v1".to_owned(),
            model: "test-model".to_owned(),
            api_mode: ApiMode::Responses,
            reasoning_effort: Some("high".to_owned()),
        };
        let history = vec![
            ChatMessage::new("system", "system instructions"),
            ChatMessage::new("user", "inspect a file"),
        ];
        let value = serde_json::to_value(responses_request(&config, history, true))
            .expect("serialize Responses API request");
        assert_eq!(value["model"], "test-model");
        assert_eq!(value["stream"], true);
        assert_eq!(value["input"][0]["role"], "system");
        assert_eq!(value["input"][1]["content"], "inspect a file");
        assert_eq!(value["reasoning"]["effort"], "high");
        assert_eq!(value["tools"][0]["type"], "function");
        assert!(value["tools"][0].get("function").is_none());

        config.reasoning_effort = None;
        let history = vec![
            ChatMessage::assistant_tool_calls(vec![ToolCall {
                id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
            }]),
            ChatMessage::tool_result("call_1".to_owned(), "file contents".to_owned()),
        ];
        let value = serde_json::to_value(responses_request(&config, history, false))
            .expect("serialize Responses API tool history");
        assert_eq!(value["input"][0]["type"], "function_call");
        assert_eq!(value["input"][0]["call_id"], "call_1");
        assert_eq!(value["input"][1]["type"], "function_call_output");
        assert_eq!(value["input"][1]["output"], "file contents");
        assert!(value.get("reasoning").is_none());
        assert!(value.get("tools").is_none());
    }

    #[test]
    fn exposes_bounded_read_only_subagent_tool() {
        let definition = tool_definitions()
            .into_iter()
            .find(|tool| tool.function.name == "delegate_tasks")
            .expect("delegation tool");
        assert_eq!(
            definition.function.parameters["properties"]["tasks"]["maxItems"],
            crate::subagents::MAX_SUBAGENTS
        );
        assert_eq!(
            definition.function.parameters["properties"]["tasks"]["items"]["additionalProperties"],
            false
        );
        assert_eq!(
            definition.function.parameters["properties"]["tasks"]["items"]["properties"]["files"]["maxItems"],
            crate::subagents::MAX_CONTEXT_FILES_PER_TASK
        );
    }

    #[test]
    fn forwards_text_deltas_and_detects_stream_end() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut received_text = false;

        assert!(
            !process_sse_line(
                r#"data: {"choices":[{"delta":{"content":"hello"}}]}"#,
                &tx,
                &mut received_text,
                &mut BTreeMap::new(),
            )
            .expect("valid delta")
        );
        assert_eq!(rx.try_recv().expect("delta sent"), "hello");
        assert!(received_text);
        assert!(
            process_sse_line(
                "data: [DONE]",
                &tx,
                &mut received_text,
                &mut BTreeMap::new(),
            )
            .expect("end event")
        );
    }

    #[test]
    fn rejects_provider_stream_errors() {
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let error = process_sse_line(
            r#"data: {"error":{"message":"bad request"}}"#,
            &tx,
            &mut false,
            &mut BTreeMap::new(),
        )
        .expect_err("provider error must be returned");

        assert!(error.to_string().contains("bad request"));
    }

    #[test]
    fn parses_responses_text_and_function_call_stream_events() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut received_text = false;
        let mut partial_calls = BTreeMap::new();

        assert!(
            !process_responses_sse_line(
                r#"data: {"type":"response.output_text.delta","delta":"hello"}"#,
                &tx,
                &mut received_text,
                &mut partial_calls,
            )
            .unwrap()
        );
        assert_eq!(rx.try_recv().unwrap(), "hello");
        assert!(
            !process_responses_sse_line(
                r#"data: {"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_1","name":"read_file","arguments":""}}"#,
                &tx,
                &mut received_text,
                &mut partial_calls,
            )
            .unwrap()
        );
        process_responses_sse_line(
            r#"data: {"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}"#,
            &tx,
            &mut received_text,
            &mut partial_calls,
        )
        .unwrap();
        process_responses_sse_line(
            r#"data: {"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"src/main.rs\"}"}"#,
            &tx,
            &mut received_text,
            &mut partial_calls,
        )
        .unwrap();
        assert!(
            process_responses_sse_line(
                r#"data: {"type":"response.completed","response":{"output":[]}}"#,
                &tx,
                &mut received_text,
                &mut partial_calls,
            )
            .unwrap()
        );

        let call = partial_calls.get(&1).expect("assembled function call");
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "read_file");
        assert_eq!(call.arguments, r#"{"path":"src/main.rs"}"#);
        assert!(received_text);
    }

    #[test]
    fn assembles_incremental_tool_call_fields() {
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let mut partial_calls = BTreeMap::new();
        let mut received_text = false;
        process_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
            &tx,
            &mut received_text,
            &mut partial_calls,
        )
        .expect("first tool call fragment");
        process_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"src/main.rs\"}"}}]}}]}"#,
            &tx,
            &mut received_text,
            &mut partial_calls,
        )
        .expect("second tool call fragment");

        let partial = partial_calls.remove(&0).expect("tool call assembled");
        assert_eq!(partial.id, "call_1");
        assert_eq!(partial.name, "read_file");
        assert_eq!(partial.arguments, r#"{"path":"src/main.rs"}"#);
    }

    #[tokio::test]
    async fn streams_from_an_openai_compatible_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock endpoint");
        let address = listener.local_addr().expect("mock endpoint address");
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept model request");
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = socket.read(&mut buffer).expect("read model request");
                assert_ne!(count, 0, "client closed before sending the request");
                request.extend_from_slice(&buffer[..count]);
                let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.parse::<usize>().ok())
                    })
                    .expect("request content length");
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let request = String::from_utf8(request).expect("UTF-8 HTTP request");
            let request = request.to_ascii_lowercase();
            assert!(request.contains("authorization: bearer local-test-key"));
            assert!(request.contains("\"name\":\"read_file\""));
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Checking \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"src/main.rs\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .expect("write mock response");
        });

        let config = AppConfig {
            api_key: "local-test-key".to_owned(),
            base_url: format!("http://{address}/v1"),
            model: "test-model".to_owned(),
            api_mode: ApiMode::ChatCompletions,
            reasoning_effort: None,
        };
        let client = Client::new();
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::unbounded_channel();
        let tool_calls = stream(
            &client,
            &config,
            &[ChatMessage::new("user", "Inspect the entry point.")],
            delta_tx,
            true,
        )
        .await
        .expect("mock model response");
        server.join().expect("mock server completed");

        assert_eq!(delta_rx.try_recv().expect("streamed text"), "Checking ");
        assert_eq!(
            tool_calls,
            vec![ToolCall {
                id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
            }]
        );
    }

    #[tokio::test]
    async fn streams_from_the_responses_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock endpoint");
        let address = listener.local_addr().expect("mock endpoint address");
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept model request");
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = socket.read(&mut buffer).expect("read model request");
                assert_ne!(count, 0, "client closed before sending the request");
                request.extend_from_slice(&buffer[..count]);
                let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.parse::<usize>().ok())
                    })
                    .expect("request content length");
                if request.len() >= header_end + 4 + content_length {
                    let request = String::from_utf8(request).expect("UTF-8 HTTP request");
                    assert!(request.starts_with("POST /v1/responses "));
                    let body: serde_json::Value = serde_json::from_str(
                        request.split_once("\r\n\r\n").expect("request body").1,
                    )
                    .expect("JSON request");
                    assert_eq!(body["model"], "test-model");
                    assert_eq!(body["stream"], true);
                    assert_eq!(body["input"][0]["role"], "system");
                    assert_eq!(body["input"][1]["role"], "user");
                    assert_eq!(body["input"][1]["content"], "Hello");
                    assert_eq!(body["tools"][0]["type"], "function");
                    break;
                }
            }
            let body = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello from \"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Responses\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .expect("write mock response");
        });

        let config = AppConfig {
            api_key: "local-test-key".to_owned(),
            base_url: format!("http://{address}/v1"),
            model: "test-model".to_owned(),
            api_mode: ApiMode::Responses,
            reasoning_effort: None,
        };
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::unbounded_channel();
        let tool_calls = stream(
            &Client::new(),
            &config,
            &[ChatMessage::new("user", "Hello")],
            delta_tx,
            true,
        )
        .await
        .expect("mock Responses API response");
        server.join().expect("mock server completed");

        assert_eq!(
            delta_rx.try_recv().expect("first text delta"),
            "Hello from "
        );
        assert_eq!(delta_rx.try_recv().expect("second text delta"), "Responses");
        assert!(tool_calls.is_empty());
    }
}
