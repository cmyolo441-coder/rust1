use crate::provider::ChatMessage;
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

const SESSION_DIRECTORY: &str = ".agent-sessions";
const MAX_SESSION_BYTES: u64 = 2 * 1024 * 1024;
const SESSION_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct SavedSession {
    version: u32,
    messages: Vec<ChatMessage>,
}

pub fn save(workspace: &Path, name: &str, messages: &[ChatMessage]) -> anyhow::Result<PathBuf> {
    validate_name(name)?;
    let directory = session_directory(workspace, true)?;
    let path = directory.join(format!("{name}.json"));
    validate_session_file(&path, true)?;
    let contents = serde_json::to_vec(&SavedSession {
        version: SESSION_VERSION,
        messages: messages.to_vec(),
    })
    .context("Could not serialize conversation session")?;
    if contents.len() as u64 > MAX_SESSION_BYTES {
        bail!("conversation session exceeds the 2 MiB limit");
    }

    let mut temporary =
        tempfile::NamedTempFile::new_in(&directory).context("Could not create session file")?;
    temporary
        .write_all(&contents)
        .context("Could not write conversation session")?;
    temporary
        .as_file()
        .sync_all()
        .context("Could not flush conversation session")?;
    temporary
        .persist(&path)
        .map_err(|error| error.error)
        .context("Could not save conversation session")?;
    Ok(path)
}

pub fn load(workspace: &Path, name: &str) -> anyhow::Result<Vec<ChatMessage>> {
    validate_name(name)?;
    let directory = session_directory(workspace, false)?;
    let path = directory.join(format!("{name}.json"));
    validate_session_file(&path, false)?;
    let mut contents = Vec::new();
    fs::File::open(&path)
        .context("Could not open conversation session")?
        .take(MAX_SESSION_BYTES + 1)
        .read_to_end(&mut contents)
        .context("Could not read conversation session")?;
    if contents.len() as u64 > MAX_SESSION_BYTES {
        bail!("conversation session exceeds the 2 MiB limit");
    }
    let saved: SavedSession =
        serde_json::from_slice(&contents).context("Conversation session is not valid JSON")?;
    if saved.version != SESSION_VERSION {
        bail!("unsupported conversation session version {}", saved.version);
    }
    Ok(saved.messages)
}

pub fn list(workspace: &Path) -> anyhow::Result<Vec<String>> {
    let workspace = fs::canonicalize(workspace).context("Could not resolve workspace")?;
    let session_path = workspace.join(SESSION_DIRECTORY);
    match fs::symlink_metadata(&session_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("Could not inspect session directory"),
        Ok(_) => {}
    }
    let directory = session_directory(&workspace, false)?;
    let mut names = Vec::new();
    for entry in fs::read_dir(directory).context("Could not list conversation sessions")? {
        let entry = entry.context("Could not inspect conversation session entry")?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Some(name) = file_name.strip_suffix(".json") else {
            continue;
        };
        if validate_name(name).is_err() || !entry.file_type()?.is_file() {
            continue;
        }
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}

fn session_directory(workspace: &Path, create: bool) -> anyhow::Result<PathBuf> {
    let workspace = fs::canonicalize(workspace).context("Could not resolve workspace")?;
    let directory = workspace.join(SESSION_DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            bail!("session directory must be a real directory inside the workspace");
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            fs::create_dir(&directory).context("Could not create session directory")?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("no saved conversation sessions");
        }
        Err(error) => return Err(error).context("Could not inspect session directory"),
    }
    let canonical = fs::canonicalize(&directory).context("Could not resolve session directory")?;
    if !canonical.starts_with(&workspace) {
        bail!("session directory resolves outside the workspace");
    }
    Ok(canonical)
}

fn validate_session_file(path: &Path, allow_missing: bool) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            bail!("session path must be a regular file, not a symlink");
        }
        Ok(metadata) if metadata.len() > MAX_SESSION_BYTES => {
            bail!("conversation session exceeds the 2 MiB limit");
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && allow_missing => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(error).context("Conversation session does not exist")
        }
        Err(error) => Err(error).context("Could not inspect conversation session"),
    }
}

fn validate_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || name.len() > 48
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        || matches!(
            name.to_ascii_uppercase().as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
    {
        bail!("session name must be 1-48 ASCII letters, numbers, hyphens, or underscores");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{list, load, save};
    use crate::provider::{ChatMessage, ToolCall};
    use std::fs;

    #[test]
    fn saves_and_loads_messages_without_configuration_secrets() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let messages = vec![
            ChatMessage::new("user", "question"),
            ChatMessage::assistant_tool_calls(vec![ToolCall {
                id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
            }]),
            ChatMessage::tool_result("call-1".to_owned(), "file contents".to_owned()),
        ];

        assert!(
            list(workspace.path())
                .expect("empty session list")
                .is_empty()
        );
        save(workspace.path(), "topic-1", &messages).expect("save session");

        let loaded = load(workspace.path(), "topic-1").expect("load session");
        assert_eq!(
            serde_json::to_value(loaded).expect("serialize loaded session"),
            serde_json::to_value(messages).expect("serialize expected session")
        );
        assert_eq!(list(workspace.path()).expect("list sessions"), ["topic-1"]);
        let serialized = fs::read_to_string(workspace.path().join(".agent-sessions/topic-1.json"))
            .expect("read saved session");
        assert!(!serialized.contains("api_key"));
    }

    #[test]
    fn rejects_unsafe_names_and_symlinked_session_files() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        #[cfg(unix)]
        let outside = tempfile::NamedTempFile::new().expect("outside file");
        fs::create_dir(workspace.path().join(".agent-sessions")).expect("session directory");

        assert!(save(workspace.path(), "../escape", &[]).is_err());
        assert!(save(workspace.path(), "CON", &[]).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path(),
                workspace.path().join(".agent-sessions/linked.json"),
            )
            .expect("create symlink");
            assert!(load(workspace.path(), "linked").is_err());
        }
    }
}
