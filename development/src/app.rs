use crate::{
    config::AppConfig,
    provider::{self, ChatMessage, ToolCall},
    ui::{self, UiAction},
};
use anyhow::{Context, bail};
use reqwest::Client;
use serde::Deserialize;
use std::{
    collections::{HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc;

enum ModelEvent {
    Delta(String),
    Finished(Result<Vec<ToolCall>, String>),
    SubagentsFinished {
        tool_call_id: String,
        result: Result<String, String>,
    },
    CommandFinished {
        tool_call_id: Option<String>,
        result: Result<String, String>,
    },
}

enum ApprovedOperation {
    ReadFile,
    ListFiles(String),
    SearchFiles { path: String, query: String },
    WriteFile(String),
    DeleteFile,
    DelegateTasks(Vec<PendingSubagentTask>),
    RunCommand { program: String, args: Vec<String> },
    RunRust(String),
}

struct PendingApproval {
    tool_call_id: Option<String>,
    path: String,
    operation: ApprovedOperation,
}

#[derive(Clone)]
struct PendingSubagentTask {
    id: String,
    prompt: String,
    files: Vec<String>,
}

struct FileWatch {
    path: PathBuf,
    modified: Option<SystemTime>,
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
            ApprovedOperation::ListFiles(path) => {
                format!("Model requests permission to list files under {path}.")
            }
            ApprovedOperation::SearchFiles { path, query } => {
                format!("Model requests permission to search for {query:?} under {path}.")
            }
            ApprovedOperation::WriteFile(content) => {
                format!("Proposed replacement for {}\n\n{}", self.path, content)
            }
            ApprovedOperation::DeleteFile => {
                format!("Delete this workspace file permanently?\n{}", self.path)
            }
            ApprovedOperation::DelegateTasks(tasks) => format!(
                "Run {} read-only model subagents in parallel?\n\n{}",
                tasks.len(),
                tasks
                    .iter()
                    .map(|task| {
                        format!(
                            "{}: {}\nRead-only workspace files: {}",
                            task.id,
                            task.prompt,
                            if task.files.is_empty() {
                                "(none)".to_owned()
                            } else {
                                task.files.join(", ")
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            ),
            ApprovedOperation::RunCommand { program, args } => {
                format!(
                    "Model requests command execution:\n{} {}",
                    program,
                    args.join(" ")
                )
            }
            ApprovedOperation::RunRust(code) => {
                format!("Model requests sandboxed Rust execution:\n\n{code}")
            }
        }
    }
}

impl FileWatch {
    fn new(workspace: &Path, requested_path: &str) -> anyhow::Result<Self> {
        let path = crate::tools::validate_directory_target(workspace, requested_path)?;
        if !path.is_file() {
            bail!("watch currently supports a single file");
        }
        let modified = Some(
            fs::metadata(&path)
                .context("Could not inspect watched file")?
                .modified()
                .context("Could not read watched file modification time")?,
        );
        Ok(Self { path, modified })
    }

    fn poll(&mut self) -> anyhow::Result<Option<String>> {
        let modified = match fs::metadata(&self.path) {
            Ok(metadata) => Some(
                metadata
                    .modified()
                    .context("Could not read watched file modification time")?,
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("Could not inspect watched file"),
        };
        if modified == self.modified {
            return Ok(None);
        }
        self.modified = modified;
        if self.modified.is_some() {
            Ok(Some(format!(
                "Watched file changed: {}",
                self.path.display()
            )))
        } else {
            Ok(Some(format!(
                "Watched file was removed: {}",
                self.path.display()
            )))
        }
    }
}

fn apply_effort_command(config: &mut AppConfig, command: &str) -> Option<String> {
    let argument = if command == "/effort" {
        None
    } else {
        let suffix = command.strip_prefix("/effort")?;
        if !suffix.starts_with(char::is_whitespace) {
            return None;
        }
        Some(suffix.trim())
    };

    match argument {
        None => Some(format!(
            "Current reasoning effort: {}.",
            config.reasoning_effort.as_deref().unwrap_or("off")
        )),
        Some("") => Some("Usage: /effort <none|minimal|low|medium|high|xhigh|off>".to_owned()),
        Some(value) => match AppConfig::parse_reasoning_effort(value) {
            Ok(Some(effort)) => {
                config.reasoning_effort = Some(effort.clone());
                Some(format!("Reasoning effort set to {effort}."))
            }
            Ok(None) => {
                config.reasoning_effort = None;
                Some("Reasoning effort disabled.".to_owned())
            }
            Err(_) => Some(
                "Invalid reasoning effort. Use none, minimal, low, medium, high, xhigh, or off."
                    .to_owned(),
            ),
        },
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

#[derive(Deserialize)]
struct DeleteFileArguments {
    path: String,
}

#[derive(Deserialize)]
struct ListFilesArguments {
    path: String,
}

#[derive(Deserialize)]
struct SearchFilesArguments {
    path: String,
    query: String,
}

#[derive(Deserialize)]
struct ApplyPatchArguments {
    path: String,
    search: String,
    replacement: String,
}

#[derive(Deserialize)]
struct RunCommandArguments {
    program: String,
    args: Vec<String>,
}

#[derive(Deserialize)]
struct RunRustArguments {
    code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegateTasksArguments {
    tasks: Vec<DelegateTaskArguments>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegateTaskArguments {
    id: String,
    prompt: String,
    #[serde(default)]
    files: Vec<String>,
}

pub async fn run(config: AppConfig) -> anyhow::Result<()> {
    let base_workspace =
        fs::canonicalize(std::env::current_dir()?).context("Could not resolve base workspace")?;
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
    let mut file_watch: Option<FileWatch> = None;
    let mut last_watch_poll = Instant::now();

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
                    ModelEvent::CommandFinished {
                        tool_call_id,
                        result,
                    } => {
                        request_in_flight = false;
                        match result {
                            Ok(output) => {
                                if let Some(tool_call_id) = &tool_call_id {
                                    messages.push(ChatMessage::tool_result(
                                        tool_call_id.clone(),
                                        output,
                                    ));
                                } else {
                                    messages.push(ChatMessage::new("workspace", output));
                                }
                                ui.status = "Sandboxed action completed.".to_owned();
                            }
                            Err(error) => {
                                let message = format!("Sandboxed action failed: {error}");
                                if let Some(tool_call_id) = &tool_call_id {
                                    messages.push(ChatMessage::tool_result(
                                        tool_call_id.clone(),
                                        message.clone(),
                                    ));
                                } else {
                                    messages.push(ChatMessage::new("workspace", message.clone()));
                                }
                                ui.status = format!("Sandboxed action failed: {error}");
                            }
                        }
                        if tool_call_id.is_some() {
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
                            continue_after_tool_actions(&mut state, &context)?;
                        }
                    }
                    ModelEvent::SubagentsFinished {
                        tool_call_id,
                        result,
                    } => {
                        request_in_flight = false;
                        match result {
                            Ok(output) => {
                                messages.push(ChatMessage::tool_result(tool_call_id, output));
                                ui.status = "Read-only subagents completed.".to_owned();
                            }
                            Err(error) => {
                                messages.push(ChatMessage::tool_result(
                                    tool_call_id,
                                    format!("Subagent execution failed: {error}"),
                                ));
                                ui.status = format!("Subagent execution failed: {error}");
                            }
                        }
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
                        continue_after_tool_actions(&mut state, &context)?;
                    }
                }
            }

            if last_watch_poll.elapsed() >= Duration::from_secs(1) {
                last_watch_poll = Instant::now();
                if let Some(watch) = &mut file_watch {
                    match watch.poll() {
                        Ok(Some(status)) => ui.status = status,
                        Ok(None) => {}
                        Err(error) => {
                            ui.status = format!("Could not watch file: {error:#}");
                            file_watch = None;
                        }
                    }
                }
            }

            ui.messages.clone_from(&messages);
            if let Some(approval) = &pending_approval {
                ui.messages
                    .push(ChatMessage::new("approval", approval.preview()));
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
                                ui.status = "Type a message; /files [path]; /search <text>; /watch <file>; /unwatch; /worktrees; /worktree add|remove|switch <name>; /worktree return; /sessions; /session save|load <name>; /read <path>; /write <path>; /delete <path>; /approve; /deny; /cancel; /model; /effort <none|minimal|low|medium|high|xhigh|off>; /clear; /quit".to_owned();
                            }
                            "/sessions" => match crate::sessions::list(&std::env::current_dir()?) {
                                Ok(sessions) if sessions.is_empty() => {
                                    ui.status = "No saved conversation sessions.".to_owned();
                                }
                                Ok(sessions) => {
                                    messages.push(ChatMessage::new(
                                        "workspace",
                                        format!("Saved sessions:\n{}", sessions.join("\n")),
                                    ));
                                    ui.status = format!("Found {} saved sessions.", sessions.len());
                                }
                                Err(error) => {
                                    ui.status = format!("Could not list sessions: {error:#}");
                                }
                            },
                            _ if prompt.starts_with("/session save ") => {
                                let name = prompt["/session save ".len()..].trim();
                                match crate::sessions::save(
                                    &std::env::current_dir()?,
                                    name,
                                    &messages,
                                ) {
                                    Ok(path) => {
                                        ui.status = format!(
                                            "Saved conversation to {}.",
                                            path.strip_prefix(std::env::current_dir()?)
                                                .unwrap_or(&path)
                                                .display()
                                        );
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not save session: {error:#}");
                                    }
                                }
                            }
                            _ if prompt.starts_with("/session load ") => {
                                let name = prompt["/session load ".len()..].trim();
                                match crate::sessions::load(&std::env::current_dir()?, name) {
                                    Ok(loaded) => {
                                        messages = loaded;
                                        ui.status = format!("Loaded conversation session {name}.");
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not load session: {error:#}");
                                    }
                                }
                            }
                            "/session" => {
                                ui.status =
                                    "Usage: /sessions; /session save <name>; /session load <name>"
                                        .to_owned();
                            }
                            "/files" => {
                                match crate::tools::list_files(&std::env::current_dir()?, ".") {
                                    Ok(files) => {
                                        messages.push(ChatMessage::new(
                                            "workspace",
                                            format!("Workspace files:\n{files}"),
                                        ));
                                        ui.status = "Listed workspace files.".to_owned();
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not list files: {error:#}");
                                    }
                                }
                            }
                            _ if prompt.starts_with("/files ") => {
                                let path = prompt["/files ".len()..].trim();
                                let display_path = if path.is_empty() { "." } else { path };
                                match crate::tools::list_files(
                                    &std::env::current_dir()?,
                                    display_path,
                                ) {
                                    Ok(files) => {
                                        messages.push(ChatMessage::new(
                                            "workspace",
                                            format!("Files under {display_path}:\n{files}"),
                                        ));
                                        ui.status = format!("Listed files under {display_path}.");
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not list files: {error:#}");
                                    }
                                }
                            }
                            _ if prompt.starts_with("/search ") => {
                                let query = prompt["/search ".len()..].trim();
                                match crate::tools::search_files(
                                    &std::env::current_dir()?,
                                    ".",
                                    query,
                                ) {
                                    Ok(matches) => {
                                        messages.push(ChatMessage::new(
                                            "workspace",
                                            format!("Workspace search for {query:?}:\n{matches}"),
                                        ));
                                        ui.status = "Workspace search completed.".to_owned();
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not search files: {error:#}");
                                    }
                                }
                            }
                            "/unwatch" => {
                                file_watch = None;
                                ui.status = "File watch stopped.".to_owned();
                            }
                            "/worktrees" => {
                                match crate::tools::run_workspace_command(
                                    &base_workspace,
                                    "git",
                                    &[
                                        "worktree".to_owned(),
                                        "list".to_owned(),
                                        "--porcelain".to_owned(),
                                    ],
                                ) {
                                    Ok(worktrees) => {
                                        messages.push(ChatMessage::new("workspace", worktrees));
                                        ui.status = "Listed Git worktrees.".to_owned();
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not list worktrees: {error:#}");
                                    }
                                }
                            }
                            _ if prompt.starts_with("/worktree add ") => {
                                if fs::canonicalize(std::env::current_dir()?)? != base_workspace {
                                    ui.status =
                                        "Return to the base workspace before adding a worktree."
                                            .to_owned();
                                    continue;
                                }
                                let name = prompt["/worktree add ".len()..].trim();
                                let args = vec![
                                    "-c".to_owned(),
                                    crate::tools::git_hooks_disabled_path().to_owned(),
                                    "worktree".to_owned(),
                                    "add".to_owned(),
                                    "--detach".to_owned(),
                                    format!(".agent-worktrees/{name}"),
                                    "HEAD".to_owned(),
                                ];
                                match crate::tools::validate_workspace_command("git", &args) {
                                    Ok(()) => {
                                        pending_approval = Some(PendingApproval {
                                            tool_call_id: None,
                                            path: format!(".agent-worktrees/{name}"),
                                            operation: ApprovedOperation::RunCommand {
                                                program: "git".to_owned(),
                                                args,
                                            },
                                        });
                                        ui.status = format!(
                                            "Pending creation of detached worktree {name}; type /approve or /deny."
                                        );
                                    }
                                    Err(error) => {
                                        ui.status = format!("Invalid worktree name: {error:#}");
                                    }
                                }
                            }
                            _ if prompt.starts_with("/worktree remove ") => {
                                if fs::canonicalize(std::env::current_dir()?)? != base_workspace {
                                    ui.status =
                                        "Return to the base workspace before removing a worktree."
                                            .to_owned();
                                    continue;
                                }
                                let name = prompt["/worktree remove ".len()..].trim();
                                let args = vec![
                                    "-c".to_owned(),
                                    crate::tools::git_hooks_disabled_path().to_owned(),
                                    "worktree".to_owned(),
                                    "remove".to_owned(),
                                    format!(".agent-worktrees/{name}"),
                                ];
                                match crate::tools::validate_workspace_command("git", &args) {
                                    Ok(()) => {
                                        pending_approval = Some(PendingApproval {
                                            tool_call_id: None,
                                            path: format!(".agent-worktrees/{name}"),
                                            operation: ApprovedOperation::RunCommand {
                                                program: "git".to_owned(),
                                                args,
                                            },
                                        });
                                        ui.status = format!(
                                            "Pending removal of worktree {name}; Git refuses removal when it has uncommitted changes. Type /approve or /deny."
                                        );
                                    }
                                    Err(error) => {
                                        ui.status = format!("Invalid worktree name: {error:#}");
                                    }
                                }
                            }
                            _ if prompt.starts_with("/worktree switch ") => {
                                let name = prompt["/worktree switch ".len()..].trim();
                                match crate::tools::resolve_managed_worktree(&base_workspace, name)
                                {
                                    Ok(path) => {
                                        std::env::set_current_dir(&path).with_context(|| {
                                            format!(
                                                "Could not switch to worktree {}",
                                                path.display()
                                            )
                                        })?;
                                        file_watch = None;
                                        ui.status = format!(
                                            "Active workspace switched to {}.",
                                            path.display()
                                        );
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not switch worktree: {error:#}");
                                    }
                                }
                            }
                            "/worktree return" => {
                                std::env::set_current_dir(&base_workspace)
                                    .context("Could not return to base workspace")?;
                                file_watch = None;
                                ui.status = "Returned to the base workspace.".to_owned();
                            }
                            "/worktree" => {
                                ui.status = "Usage: /worktrees; /worktree add <name>; /worktree remove <name>; /worktree switch <name>; /worktree return".to_owned();
                            }
                            "/watch" => {
                                ui.status = "Usage: /watch <workspace-relative-file>".to_owned();
                            }
                            _ if prompt.starts_with("/watch ") => {
                                let path = prompt["/watch ".len()..].trim();
                                match FileWatch::new(&std::env::current_dir()?, path) {
                                    Ok(watch) => {
                                        file_watch = Some(watch);
                                        ui.status = format!("Watching {path} for changes.");
                                    }
                                    Err(error) => {
                                        ui.status = format!("Could not watch file: {error:#}");
                                    }
                                }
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
                            _ if prompt.starts_with("/delete ") => {
                                let path = prompt["/delete ".len()..].trim();
                                match crate::tools::validate_delete_target(
                                    &std::env::current_dir()?,
                                    path,
                                ) {
                                    Ok(_) => {
                                        pending_approval = Some(PendingApproval {
                                            tool_call_id: None,
                                            path: path.to_owned(),
                                            operation: ApprovedOperation::DeleteFile,
                                        });
                                        ui.status = format!(
                                            "Pending deletion of {path}. Type /approve or /deny."
                                        );
                                    }
                                    Err(error) => {
                                        ui.status = format!("Invalid delete target: {error:#}");
                                    }
                                }
                            }
                            "/model" => {
                                ui.status = format!("Current model: {}", config.model);
                            }
                            "/effort" => {
                                ui.status = apply_effort_command(&mut config, &prompt)
                                    .expect("effort command is recognized");
                            }
                            _ if prompt.starts_with("/effort ") => {
                                ui.status = apply_effort_command(&mut config, &prompt)
                                    .expect("effort command is recognized");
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
            "delete_file" => {
                let arguments: DeleteFileArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid delete_file arguments: {error}"),
                        ));
                        continue;
                    }
                };
                match crate::tools::validate_delete_target(workspace, &arguments.path) {
                    Ok(_) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: arguments.path,
                            operation: ApprovedOperation::DeleteFile,
                        });
                        ui.status = "Model requests deleting a workspace file. Review the path, then /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("File deletion request rejected: {error:#}"),
                    )),
                }
            }
            "delegate_tasks" => {
                let arguments: DelegateTasksArguments = match serde_json::from_str(&call.arguments)
                {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid delegate_tasks arguments: {error}"),
                        ));
                        continue;
                    }
                };
                let tasks = arguments
                    .tasks
                    .into_iter()
                    .map(|task| PendingSubagentTask {
                        id: task.id,
                        prompt: task.prompt,
                        files: task.files,
                    })
                    .collect::<Vec<_>>();
                match validate_delegate_tasks(&tasks, workspace) {
                    Ok(()) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: format!("{} parallel read-only subagents", tasks.len()),
                            operation: ApprovedOperation::DelegateTasks(tasks),
                        });
                        ui.status = "Model requests parallel read-only subagents. Review their tasks, then /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("Subagent request rejected: {error:#}"),
                    )),
                }
            }
            "list_files" => {
                let arguments: ListFilesArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid list_files arguments: {error}"),
                        ));
                        continue;
                    }
                };
                match crate::tools::validate_directory_target(workspace, &arguments.path) {
                    Ok(_) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: arguments.path.clone(),
                            operation: ApprovedOperation::ListFiles(arguments.path),
                        });
                        ui.status =
                            "Model requests workspace file listing. Review and /approve or /deny."
                                .to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("File listing request rejected: {error:#}"),
                    )),
                }
            }
            "search_files" => {
                let arguments: SearchFilesArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid search_files arguments: {error}"),
                        ));
                        continue;
                    }
                };
                if arguments.query.trim().is_empty() || arguments.query.len() > 1024 {
                    messages.push(ChatMessage::tool_result(
                        call.id,
                        "Search query must contain 1 to 1024 bytes.".to_owned(),
                    ));
                    continue;
                }
                match crate::tools::validate_directory_target(workspace, &arguments.path) {
                    Ok(_) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: arguments.path.clone(),
                            operation: ApprovedOperation::SearchFiles {
                                path: arguments.path,
                                query: arguments.query,
                            },
                        });
                        ui.status =
                            "Model requests a workspace text search. Review and /approve or /deny."
                                .to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("File search request rejected: {error:#}"),
                    )),
                }
            }
            "apply_patch" => {
                let arguments: ApplyPatchArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid apply_patch arguments: {error}"),
                        ));
                        continue;
                    }
                };
                let updated = crate::tools::apply_text_patch(
                    workspace,
                    &arguments.path,
                    &arguments.search,
                    &arguments.replacement,
                );
                match updated.and_then(|contents| {
                    crate::tools::validate_write_target(workspace, &arguments.path)?;
                    crate::tools::validate_write_content(&contents)?;
                    Ok(contents)
                }) {
                    Ok(contents) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: arguments.path,
                            operation: ApprovedOperation::WriteFile(contents),
                        });
                        ui.status = "Model proposed a unique text patch. Review it, then /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("Patch proposal rejected: {error:#}"),
                    )),
                }
            }
            "run_command" => {
                let arguments: RunCommandArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid run_command arguments: {error}"),
                        ));
                        continue;
                    }
                };
                match crate::tools::validate_workspace_command(&arguments.program, &arguments.args)
                {
                    Ok(()) => {
                        let display = format!("{} {}", arguments.program, arguments.args.join(" "));
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: display,
                            operation: ApprovedOperation::RunCommand {
                                program: arguments.program,
                                args: arguments.args,
                            },
                        });
                        ui.status = "Model requests a sandboxed development command. Review and /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("Command rejected by execution policy: {error:#}"),
                    )),
                }
            }
            "run_rust" => {
                let arguments: RunRustArguments = match serde_json::from_str(&call.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        messages.push(ChatMessage::tool_result(
                            call.id,
                            format!("Invalid run_rust arguments: {error}"),
                        ));
                        continue;
                    }
                };
                match crate::tools::validate_rust_code(&arguments.code) {
                    Ok(()) => {
                        *pending_approval = Some(PendingApproval {
                            tool_call_id: Some(call.id),
                            path: "sandboxed Rust code".to_owned(),
                            operation: ApprovedOperation::RunRust(arguments.code),
                        });
                        ui.status = "Model requests sandboxed Rust code execution. Review it, then /approve or /deny.".to_owned();
                        return Ok(false);
                    }
                    Err(error) => messages.push(ChatMessage::tool_result(
                        call.id,
                        format!("Rust code proposal rejected: {error:#}"),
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
    if let ApprovedOperation::RunCommand { program, args } = &approval.operation {
        *state.request_in_flight = true;
        state.ui.status = "Running approved command in the sandbox...".to_owned();
        let event_tx = context.event_tx.clone();
        let program = program.clone();
        let args = args.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::tools::run_workspace_command(&workspace, &program, &args)
                    .map_err(|error| format!("{error:#}"))
            })
            .await
            .map_err(|error| format!("Sandbox worker failed: {error}"))
            .and_then(|result| result);
            let _ = event_tx.send(ModelEvent::CommandFinished {
                tool_call_id,
                result,
            });
        });
        return Ok(());
    }
    if let ApprovedOperation::RunRust(code) = &approval.operation {
        let Some(tool_call_id) = tool_call_id else {
            bail!("Rust code execution must originate from a model tool request");
        };
        *state.request_in_flight = true;
        state.ui.status = "Running approved Rust code in the sandbox...".to_owned();
        let event_tx = context.event_tx.clone();
        let code = code.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::tools::run_rust_code(&workspace, &code).map_err(|error| format!("{error:#}"))
            })
            .await
            .map_err(|error| format!("Code-mode worker failed: {error}"))
            .and_then(|result| result);
            let _ = event_tx.send(ModelEvent::CommandFinished {
                tool_call_id: Some(tool_call_id),
                result,
            });
        });
        return Ok(());
    }
    if let ApprovedOperation::DelegateTasks(tasks) = &approval.operation {
        let Some(tool_call_id) = tool_call_id else {
            bail!("Subagent delegation must originate from a model tool request");
        };
        let tasks = match materialize_subagent_tasks(&workspace, tasks) {
            Ok(tasks) => tasks,
            Err(error) => {
                let message = format!("Approved subagent context could not be prepared: {error:#}");
                state
                    .messages
                    .push(ChatMessage::tool_result(tool_call_id, message.clone()));
                state.ui.status = message;
                continue_after_tool_actions(state, context)?;
                return Ok(());
            }
        };
        *state.request_in_flight = true;
        state.ui.status = format!(
            "Running {} approved read-only subagents in parallel...",
            tasks.len(),
        );
        let client = context.client.clone();
        let config = context.config.clone();
        let event_tx = context.event_tx.clone();
        tokio::spawn(async move {
            let result = crate::subagents::run_parallel(&client, &config, &tasks)
                .await
                .map(|outcomes| format_subagent_outcomes(&outcomes))
                .map_err(|error| format!("{error:#}"));
            let _ = event_tx.send(ModelEvent::SubagentsFinished {
                tool_call_id,
                result,
            });
        });
        return Ok(());
    }
    let result = match approval.operation {
        ApprovedOperation::ReadFile => crate::tools::read_text_file(&workspace, &approval.path),
        ApprovedOperation::ListFiles(path) => crate::tools::list_files(&workspace, &path),
        ApprovedOperation::SearchFiles { path, query } => {
            crate::tools::search_files(&workspace, &path, &query)
        }
        ApprovedOperation::WriteFile(content) => {
            crate::tools::write_text_file(&workspace, &approval.path, &content)
                .map(|path| format!("File saved: {}", path.display()))
        }
        ApprovedOperation::DeleteFile => crate::tools::delete_file(&workspace, &approval.path)
            .map(|path| format!("File deleted: {}", path.display())),
        ApprovedOperation::DelegateTasks(_) => {
            unreachable!("subagent requests are handled asynchronously above")
        }
        ApprovedOperation::RunCommand { .. } => {
            unreachable!("run commands are handled asynchronously above")
        }
        ApprovedOperation::RunRust(_) => {
            unreachable!("Rust code is handled asynchronously above")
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

fn format_subagent_outcomes(outcomes: &[crate::subagents::SubagentOutcome]) -> String {
    let mut result = String::from(
        "Parallel subagent results (read-only, based only on supplied tasks and approved file context; verify before acting):",
    );
    for outcome in outcomes {
        match outcome {
            crate::subagents::SubagentOutcome::Completed { id, response } => {
                result.push_str(&format!("\n\n[{id}]\n{response}"));
            }
            crate::subagents::SubagentOutcome::Failed { id, error } => {
                result.push_str(&format!("\n\n[{id}] failed: {error}"));
            }
        }
    }
    result
}

fn validate_delegate_tasks(tasks: &[PendingSubagentTask], workspace: &Path) -> anyhow::Result<()> {
    let task_prompts = tasks
        .iter()
        .map(|task| {
            if task.prompt.len() > crate::subagents::MAX_TASK_PROMPT_BYTES {
                bail!(
                    "Subagent task prompts cannot exceed {} bytes",
                    crate::subagents::MAX_TASK_PROMPT_BYTES
                );
            }
            Ok(crate::subagents::SubagentTask {
                id: task.id.clone(),
                prompt: task.prompt.clone(),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    crate::subagents::validate_tasks(&task_prompts)?;

    for task in tasks {
        if task.files.len() > crate::subagents::MAX_CONTEXT_FILES_PER_TASK {
            bail!(
                "Each subagent can receive at most {} workspace files",
                crate::subagents::MAX_CONTEXT_FILES_PER_TASK
            );
        }
        let mut unique_files = HashSet::with_capacity(task.files.len());
        for file in &task.files {
            if !unique_files.insert(file) {
                bail!("Subagent context file paths must be unique");
            }
            crate::tools::validate_read_target(workspace, file)
                .with_context(|| format!("Invalid subagent context file `{file}`"))?;
        }
    }

    Ok(())
}

fn materialize_subagent_tasks(
    workspace: &Path,
    tasks: &[PendingSubagentTask],
) -> anyhow::Result<Vec<crate::subagents::SubagentTask>> {
    validate_delegate_tasks(tasks, workspace)?;
    tasks
        .iter()
        .map(|task| {
            let mut prompt = task.prompt.clone();
            let mut context_bytes = 0usize;
            for file in &task.files {
                let contents = crate::tools::read_text_file(workspace, file)
                    .with_context(|| format!("Could not read approved subagent context file `{file}`"))?;
                context_bytes = context_bytes.saturating_add(contents.len());
                if context_bytes > crate::subagents::MAX_CONTEXT_BYTES_PER_TASK {
                    bail!(
                        "Approved context for subagent `{}` exceeds {} bytes",
                        task.id,
                        crate::subagents::MAX_CONTEXT_BYTES_PER_TASK
                    );
                }
                prompt.push_str(&format!(
                    "\n\nUser-approved read-only workspace context from `{file}`:\n```text\n{contents}\n```"
                ));
            }
            if prompt.len() > crate::subagents::MAX_PROMPT_BYTES {
                bail!(
                    "Subagent `{}` prompt and file context exceed {} bytes",
                    task.id,
                    crate::subagents::MAX_PROMPT_BYTES
                );
            }
            Ok(crate::subagents::SubagentTask {
                id: task.id.clone(),
                prompt,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn effort_command_shows_updates_and_disables_current_level() {
        let mut config = AppConfig {
            api_key: "secret".to_owned(),
            base_url: "https://example.com/v1".to_owned(),
            model: "model-a".to_owned(),
            api_mode: crate::config::ApiMode::default(),
            reasoning_effort: None,
        };

        assert_eq!(
            apply_effort_command(&mut config, "/effort").as_deref(),
            Some("Current reasoning effort: off.")
        );
        assert_eq!(
            apply_effort_command(&mut config, "/effort medium").as_deref(),
            Some("Reasoning effort set to medium.")
        );
        assert_eq!(config.reasoning_effort.as_deref(), Some("medium"));
        assert!(
            apply_effort_command(&mut config, "/effort ultra")
                .expect("invalid command status")
                .contains("Invalid")
        );
        assert_eq!(config.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(
            apply_effort_command(&mut config, "/effort none").as_deref(),
            Some("Reasoning effort set to none.")
        );
        assert_eq!(config.reasoning_effort.as_deref(), Some("none"));
        assert_eq!(
            apply_effort_command(&mut config, "/effort off").as_deref(),
            Some("Reasoning effort disabled.")
        );
        assert_eq!(config.reasoning_effort, None);
        assert!(apply_effort_command(&mut config, "/effortful").is_none());
    }

    #[test]
    fn model_subagent_requests_wait_for_user_approval() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir(workspace.path().join("src")).expect("create source directory");
        fs::write(
            workspace.path().join("src/lib.rs"),
            "pub fn answer() -> u8 { 42 }",
        )
        .expect("write source fixture");
        let call = ToolCall {
            id: "call_agents".to_owned(),
            name: "delegate_tasks".to_owned(),
            arguments: r#"{"tasks":[{"id":"api","prompt":"Analyze the provider API","files":["src/lib.rs"]},{"id":"tests","prompt":"Review test gaps"}]}"#
                .to_owned(),
        };
        let mut queued = VecDeque::from([call]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        assert!(
            !prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("valid delegation request")
        );
        assert!(matches!(
            pending.as_ref().map(|approval| &approval.operation),
            Some(ApprovedOperation::DelegateTasks(tasks)) if tasks.len() == 2
        ));
        let preview = pending.as_ref().expect("pending approval").preview();
        assert!(preview.contains("Analyze the provider API"));
        assert!(preview.contains("src/lib.rs"));
        assert!(!preview.contains("pub fn answer"));
        assert!(preview.contains("read-only"));
        assert!(ui.status.contains("Review their tasks"));
        assert!(ui.status.contains("/approve or /deny"));
        assert!(messages.is_empty());
    }

    #[test]
    fn materializes_bounded_workspace_file_context() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir(workspace.path().join("src")).expect("create source directory");
        fs::write(
            workspace.path().join("src/lib.rs"),
            "pub fn answer() -> u8 { 42 }",
        )
        .expect("write source fixture");
        let tasks = vec![PendingSubagentTask {
            id: "inspect".to_owned(),
            prompt: "Explain the public API.".to_owned(),
            files: vec!["src/lib.rs".to_owned()],
        }];

        let materialized =
            materialize_subagent_tasks(workspace.path(), &tasks).expect("read approved context");
        assert!(
            materialized[0]
                .prompt
                .contains("User-approved read-only workspace context")
        );
        assert!(
            materialized[0]
                .prompt
                .contains("pub fn answer() -> u8 { 42 }")
        );

        fs::write(
            workspace.path().join("src/lib.rs"),
            "x".repeat(crate::subagents::MAX_CONTEXT_BYTES_PER_TASK + 1),
        )
        .expect("write oversized context fixture");
        assert!(materialize_subagent_tasks(workspace.path(), &tasks).is_err());

        let invalid = vec![PendingSubagentTask {
            id: "inspect".to_owned(),
            prompt: "Read outside the workspace.".to_owned(),
            files: vec!["../outside.rs".to_owned()],
        }];
        assert!(materialize_subagent_tasks(workspace.path(), &invalid).is_err());
    }

    #[test]
    fn subagent_context_file_count_is_bounded() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let task = PendingSubagentTask {
            id: "inspect".to_owned(),
            prompt: "Inspect selected files.".to_owned(),
            files: (0..=crate::subagents::MAX_CONTEXT_FILES_PER_TASK)
                .map(|index| format!("file-{index}.rs"))
                .collect(),
        };
        assert!(validate_delegate_tasks(&[task], workspace.path()).is_err());
    }

    #[test]
    fn invalid_subagent_requests_are_rejected_without_approval() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let call = ToolCall {
            id: "call_agents_invalid".to_owned(),
            name: "delegate_tasks".to_owned(),
            arguments: r#"{"tasks":[{"id":"same","prompt":"One"},{"id":"same","prompt":"Two"}]}"#
                .to_owned(),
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
            .expect("invalid delegation becomes tool result")
        );
        assert!(pending.is_none());
        assert_eq!(messages[0].role, "tool");
        assert!(messages[0].content.contains("unique"));
    }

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

    #[test]
    fn model_file_delete_waits_for_explicit_approval() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let target = workspace.path().join("remove.txt");
        fs::write(&target, "keep until approved").expect("write fixture");
        let call = ToolCall {
            id: "call_delete".to_owned(),
            name: "delete_file".to_owned(),
            arguments: r#"{"path":"remove.txt"}"#.to_owned(),
        };
        let mut queued = VecDeque::from([call]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        assert!(
            !prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("valid deletion request")
        );
        assert!(target.exists(), "file must remain until user approval");
        assert!(matches!(
            pending.as_ref().map(|approval| &approval.operation),
            Some(ApprovedOperation::DeleteFile)
        ));
        assert!(ui.status.contains("/approve or /deny"));
    }

    #[test]
    fn model_patch_is_previewed_before_it_changes_a_file() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let target = workspace.path().join("sample.rs");
        fs::write(&target, "let value = 1;\n").expect("write fixture");
        let call = ToolCall {
            id: "call_patch".to_owned(),
            name: "apply_patch".to_owned(),
            arguments: r#"{"path":"sample.rs","search":"value = 1","replacement":"value = 2"}"#
                .to_owned(),
        };
        let mut queued = VecDeque::from([call]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        assert!(
            !prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("valid patch proposal")
        );
        assert_eq!(
            fs::read_to_string(target).expect("unchanged file"),
            "let value = 1;\n"
        );
        assert!(
            pending
                .as_ref()
                .expect("pending approval")
                .preview()
                .contains("let value = 2;")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn model_command_requires_approval_and_passes_policy_first() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let allowed = ToolCall {
            id: "call_command".to_owned(),
            name: "run_command".to_owned(),
            arguments: r#"{"program":"git","args":["status","--short"]}"#.to_owned(),
        };
        let mut queued = VecDeque::from([allowed]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        assert!(
            !prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("allowed command proposal")
        );
        assert!(
            matches!(
                pending.as_ref().map(|approval| &approval.operation),
                Some(ApprovedOperation::RunCommand { .. })
            ),
            "command must wait for /approve"
        );

        let denied = ToolCall {
            id: "call_shell".to_owned(),
            name: "run_command".to_owned(),
            arguments: r#"{"program":"sh","args":["-c","echo unsafe"]}"#.to_owned(),
        };
        let mut queued = VecDeque::from([denied]);
        let mut pending = None;
        assert!(
            prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("policy rejection continues the turn")
        );
        assert!(pending.is_none());
        assert!(
            messages
                .last()
                .expect("policy result")
                .content
                .contains("execution policy")
        );
    }

    #[test]
    fn model_rust_execution_waits_for_explicit_approval() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let call = ToolCall {
            id: "call_rust".to_owned(),
            name: "run_rust".to_owned(),
            arguments: r#"{"code":"fn main() { println!(\"hello\"); }"}"#.to_owned(),
        };
        let mut queued = VecDeque::from([call]);
        let mut pending = None;
        let mut messages = Vec::new();
        let mut ui = ui::UiState::default();

        assert!(
            !prepare_next_approval(
                &mut queued,
                &mut pending,
                &mut messages,
                &mut ui,
                workspace.path(),
            )
            .expect("valid Rust code proposal")
        );
        let approval = pending.as_ref().expect("pending approval");
        assert!(matches!(approval.operation, ApprovedOperation::RunRust(_)));
        assert!(approval.preview().contains("println!"));
        assert!(ui.status.contains("/approve or /deny"));
        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn file_watch_reports_removal_once() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let target = workspace.path().join("watched.rs");
        fs::write(&target, "fn main() {}\n").expect("write fixture");
        let mut watch = FileWatch::new(workspace.path(), "watched.rs").expect("watch file");
        assert!(watch.poll().expect("unchanged file").is_none());
        fs::remove_file(&target).expect("remove watched file");
        assert!(
            watch
                .poll()
                .expect("removed file transition")
                .expect("removal notification")
                .contains("was removed")
        );
        assert!(watch.poll().expect("still removed").is_none());
    }
}
