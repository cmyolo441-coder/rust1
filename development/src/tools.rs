use anyhow::{Context, bail};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_FILE_BYTES: u64 = 32 * 1024;
const MAX_WRITE_BYTES: usize = 64 * 1024;
const MAX_RUST_CODE_BYTES: usize = 32 * 1024;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SEARCH_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SEARCH_RESULTS: usize = 100;
const MAX_SEARCH_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 10_000;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_COMMAND_RUNTIME: Duration = Duration::from_secs(30);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_COMMAND_OUTPUT_BYTES: usize = 16 * 1024;
static CODE_RUN_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub(crate) enum WorktreeAction<'a> {
    Add(&'a str),
    Remove(&'a str),
}

pub(crate) struct GitMetadata {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

pub fn read_text_file(workspace: &Path, requested_path: &str) -> anyhow::Result<String> {
    let file_path = validate_read_target(workspace, requested_path)?;
    let file = fs::File::open(&file_path).context("Could not open file")?;
    let mut contents = String::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut contents)
        .context("file is not valid UTF-8 text or could not be read")?;
    if contents.len() as u64 > MAX_FILE_BYTES {
        bail!("file is larger than 32 KiB; choose a smaller file");
    }
    Ok(contents)
}

pub fn validate_read_target(workspace: &Path, requested_path: &str) -> anyhow::Result<PathBuf> {
    let path = resolve_existing_file(workspace, requested_path)?;
    if fs::metadata(&path).context("Could not inspect file")?.len() > MAX_FILE_BYTES {
        bail!("file is larger than 32 KiB; choose a smaller file");
    }
    Ok(path)
}

pub fn validate_write_target(workspace: &Path, requested_path: &str) -> anyhow::Result<PathBuf> {
    let relative_path = validate_relative_path(requested_path)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let destination = workspace.join(relative_path);
    let parent = destination
        .parent()
        .context("write path must include a file name")?;
    let canonical_parent =
        fs::canonicalize(parent).context("write path's parent directory must already exist")?;
    if !canonical_parent.starts_with(&workspace) {
        bail!("file is outside the current working directory");
    }

    let file_name = destination
        .file_name()
        .context("write path must include a file name")?;
    let destination = canonical_parent.join(file_name);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("refusing to overwrite a symbolic link")
        }
        Ok(metadata) if !metadata.is_file() => bail!("path is not a regular file"),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect write target"),
    }
    Ok(destination)
}

pub fn validate_delete_target(workspace: &Path, requested_path: &str) -> anyhow::Result<PathBuf> {
    let target = validate_write_target(workspace, requested_path)?;
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("refusing to delete a symbolic link");
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!("only regular files can be deleted");
        }
        Ok(_) => Ok(target),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(error).context("file to delete does not exist")
        }
        Err(error) => Err(error).context("Could not inspect file to delete"),
    }
}

pub fn delete_file(workspace: &Path, requested_path: &str) -> anyhow::Result<PathBuf> {
    let target = validate_delete_target(workspace, requested_path)?;
    fs::remove_file(&target).context("Could not delete workspace file")?;
    Ok(target)
}

pub fn write_text_file(
    workspace: &Path,
    requested_path: &str,
    contents: &str,
) -> anyhow::Result<PathBuf> {
    validate_write_content(contents)?;
    let destination = validate_write_target(workspace, requested_path)?;
    let parent = destination
        .parent()
        .context("write target has no parent directory")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .context("Could not create temporary file beside the write target")?;
    temporary
        .write_all(contents.as_bytes())
        .context("Could not write temporary file")?;
    temporary
        .as_file()
        .sync_all()
        .context("Could not flush temporary file")?;
    temporary
        .persist(&destination)
        .map_err(|error| error.error)
        .context("Could not atomically replace write target")?;
    Ok(destination)
}

pub fn validate_write_content(contents: &str) -> anyhow::Result<()> {
    if contents.len() > MAX_WRITE_BYTES {
        bail!("content is larger than 64 KiB");
    }
    Ok(())
}

pub fn list_files(workspace: &Path, requested_path: &str) -> anyhow::Result<String> {
    let target = validate_directory_target(workspace, requested_path)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let mut files = Vec::new();
    let mut visited = 0;
    if target.is_file() {
        files.push(target);
    } else {
        collect_files(&target, &mut files, &mut visited, 0)?;
    }
    files.sort();

    let mut output = files
        .iter()
        .take(500)
        .map(|path| {
            path.strip_prefix(&workspace)
                .unwrap_or(path)
                .display()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    if files.len() > 500 {
        output.push_str(&format!("\n... {} more files omitted", files.len() - 500));
    }
    if output.is_empty() {
        output.push_str("No files found.");
    }
    Ok(truncate_output(output, MAX_SEARCH_OUTPUT_BYTES))
}

pub fn search_files(workspace: &Path, requested_path: &str, query: &str) -> anyhow::Result<String> {
    let query = query.trim();
    if query.is_empty() {
        bail!("search text cannot be empty");
    }
    if query.len() > 1024 {
        bail!("search text cannot exceed 1 KiB");
    }

    let target = validate_directory_target(workspace, requested_path)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let mut files = Vec::new();
    let mut visited = 0;
    if target.is_file() {
        files.push(target);
    } else {
        collect_files(&target, &mut files, &mut visited, 0)?;
    }
    files.sort();

    let mut output = Vec::new();
    let mut bytes_scanned = 0_u64;
    let mut omitted = 0;
    for path in files {
        let metadata = fs::metadata(&path).context("Could not inspect search file")?;
        if metadata.len() > MAX_SEARCH_FILE_BYTES
            || bytes_scanned.saturating_add(metadata.len()) > MAX_SEARCH_TOTAL_BYTES
        {
            omitted += 1;
            continue;
        }
        bytes_scanned += metadata.len();
        let file = fs::File::open(&path).context("Could not open search file")?;
        let mut contents = String::new();
        match file
            .take(MAX_SEARCH_FILE_BYTES + 1)
            .read_to_string(&mut contents)
        {
            Ok(_) if contents.len() as u64 <= MAX_SEARCH_FILE_BYTES => {}
            Ok(_) => {
                omitted += 1;
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(error).context("Could not read search file"),
        }
        let relative = path.strip_prefix(&workspace).unwrap_or(&path).display();
        for (index, line) in contents.lines().enumerate() {
            if line.contains(query) {
                let preview = line.chars().take(512).collect::<String>();
                let truncated = line.chars().count() > 512;
                output.push(format!(
                    "{relative}:{}: {}{}",
                    index + 1,
                    preview.trim(),
                    if truncated { "..." } else { "" }
                ));
                if output.len() == MAX_SEARCH_RESULTS {
                    break;
                }
            }
        }
        if output.len() == MAX_SEARCH_RESULTS {
            break;
        }
    }
    if omitted > 0 {
        output.push(format!(
            "... skipped {omitted} files over the 1 MiB per-file or 16 MiB total scan limit"
        ));
    }
    if output.is_empty() {
        output.push("No matches found.".to_owned());
    }
    Ok(truncate_output(output.join("\n"), MAX_SEARCH_OUTPUT_BYTES))
}

pub fn apply_text_patch(
    workspace: &Path,
    requested_path: &str,
    search: &str,
    replacement: &str,
) -> anyhow::Result<String> {
    if search.is_empty() {
        bail!("patch search text cannot be empty");
    }
    let original = read_text_file(workspace, requested_path)?;
    let mut matches = original.match_indices(search);
    let Some((index, _)) = matches.next() else {
        bail!("patch context was not found in the target file");
    };
    if matches.next().is_some() {
        bail!("patch context is ambiguous; include more surrounding text");
    }
    let mut updated =
        String::with_capacity(original.len().saturating_sub(search.len()) + replacement.len());
    updated.push_str(&original[..index]);
    updated.push_str(replacement);
    updated.push_str(&original[index + search.len()..]);
    validate_write_content(&updated)?;
    Ok(updated)
}

pub fn validate_workspace_command(program: &str, args: &[String]) -> anyhow::Result<()> {
    let args_str = args.iter().map(String::as_str).collect::<Vec<_>>();
    let allowed = matches!(
        (program, args_str.as_slice()),
        ("git", ["status", "--short"])
            | ("git", ["diff", "--stat"])
            | ("git", ["log", "-5", "--oneline"])
            | ("git", ["worktree", "list", "--porcelain"])
            | ("cargo", ["fmt", "--all", "--", "--check"])
            | ("cargo", ["check"])
            | ("cargo", ["test"])
            | ("cargo", ["clippy", "--all-targets", "--", "-D", "warnings"])
    ) || requested_worktree_action(program, args).is_some()
        || is_managed_rust_compile(program, args)
        || is_managed_rust_binary(program, args);
    if !allowed {
        bail!(
            "command is not in the workspace execution policy; allowed commands are read-only Git status/diff/log/worktree-list, managed worktree add/remove under .agent-worktrees, and cargo fmt --check, check, test, or clippy"
        );
    }
    #[cfg(target_os = "macos")]
    if !Path::new("/usr/bin/sandbox-exec").is_file() {
        bail!("sandbox-exec is required for sandboxed command execution");
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    bail!("sandboxed commands are not supported on this operating system");
    #[cfg(target_os = "linux")]
    if !Path::new("/usr/bin/bwrap").is_file() && !Path::new("/bin/bwrap").is_file() {
        bail!("Bubblewrap (bwrap) is required for sandboxed command execution");
    }
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    Ok(())
}

pub fn run_rust_code(workspace: &Path, code: &str) -> anyhow::Result<String> {
    validate_rust_code(code)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let code_directory = workspace.join(".agent-code");
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before the Unix epoch")?
        .as_nanos();
    let sequence = CODE_RUN_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let run_id = format!("{timestamp:x}-{sequence:x}");
    let source_name = format!("run-{run_id}.rs");
    let binary_name = format!("run-{run_id}");
    #[cfg(target_os = "windows")]
    let binary_name = format!("{binary_name}.exe");
    let source_path = code_directory.join(&source_name);
    let binary_path = code_directory.join(&binary_name);
    let source_arg = format!(".agent-code/{source_name}");
    let binary_arg = format!(".agent-code/{binary_name}");
    let compile_args = vec![
        "--edition=2024".to_owned(),
        source_arg,
        "-o".to_owned(),
        binary_arg.clone(),
    ];
    let run_arg = format!("./{binary_arg}");
    validate_workspace_command("rustc", &compile_args)?;
    validate_workspace_command(&run_arg, &[])?;
    match fs::symlink_metadata(&code_directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            bail!(".agent-code must be a real directory inside the workspace")
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&code_directory).context("Could not create code-mode directory")?;
        }
        Err(error) => return Err(error).context("Could not inspect code-mode directory"),
    }
    if !fs::canonicalize(&code_directory)
        .context("Could not resolve code-mode directory")?
        .starts_with(&workspace)
    {
        bail!("code-mode directory resolves outside the workspace");
    }
    let mut source = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&source_path)
        .context("Could not create temporary Rust source")?;
    if let Err(error) = source.write_all(code.as_bytes()) {
        drop(source);
        let error = anyhow::Error::new(error).context("Could not write temporary Rust source");
        return match cleanup_rust_artifacts(&source_path, &binary_path) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(error.context(format!(
                "Temporary Rust artifact cleanup also failed: {cleanup_error:#}"
            ))),
        };
    }
    drop(source);

    let execution = (|| {
        let compile = run_workspace_command(&workspace, "rustc", &compile_args)?;
        if !compile.starts_with("Exit status: 0\n") {
            return Ok(compile);
        }
        run_workspace_command(&workspace, &run_arg, &[])
    })();

    let cleanup = cleanup_rust_artifacts(&source_path, &binary_path);
    match (execution, cleanup) {
        (Ok(output), Ok(())) => Ok(output),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(error.context(format!(
            "Temporary Rust artifact cleanup also failed: {cleanup_error:#}"
        ))),
    }
}

fn cleanup_rust_artifacts(source_path: &Path, binary_path: &Path) -> anyhow::Result<()> {
    let remove_if_present = |path: &Path, description: &str| match fs::symlink_metadata(path) {
        Ok(_) => fs::remove_file(path).with_context(|| format!("Could not remove {description}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Could not inspect {description}")),
    };
    let source_cleanup = remove_if_present(source_path, "temporary Rust source");
    let binary_cleanup = remove_if_present(binary_path, "temporary Rust executable");
    source_cleanup.and(binary_cleanup)
}

pub fn validate_rust_code(code: &str) -> anyhow::Result<()> {
    if code.len() > MAX_RUST_CODE_BYTES {
        bail!("Rust code is larger than 32 KiB");
    }
    Ok(())
}

pub fn run_workspace_command(
    workspace: &Path,
    program: &str,
    args: &[String],
) -> anyhow::Result<String> {
    validate_workspace_command(program, args)?;
    let worktree_action = requested_worktree_action(program, args);
    if let Some(action) = worktree_action {
        match action {
            WorktreeAction::Add(name) => prepare_worktree_target(workspace, name)?,
            WorktreeAction::Remove(name) => prepare_worktree_removal(workspace, name)?,
        }
    }
    #[cfg(target_os = "linux")]
    {
        run_linux_sandboxed_command(workspace, program, args, worktree_action)
    }
    #[cfg(target_os = "macos")]
    {
        run_macos_sandboxed_command(workspace, program, args, worktree_action)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_sandbox::run_command(workspace, program, args, worktree_action)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (workspace, program, args);
        bail!("sandboxed commands are not supported on this operating system")
    }
}

#[cfg(target_os = "linux")]
fn run_linux_sandboxed_command(
    workspace: &Path,
    program: &str,
    args: &[String],
    worktree_action: Option<WorktreeAction<'_>>,
) -> anyhow::Result<String> {
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let git_root = if program == "git" {
        Some(find_git_root(&workspace)?)
    } else {
        None
    };
    let git_metadata = git_root.as_deref().map(find_git_metadata).transpose()?;
    let mut command = Command::new("/usr/bin/bwrap");
    if !Path::new("/usr/bin/bwrap").is_file() {
        command = Command::new("/bin/bwrap");
    }
    command.args([
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/bin",
        "/bin",
        "--ro-bind",
        "/lib",
        "/lib",
        "--dir",
        "/workspace",
        "--bind",
    ]);
    command.arg(&workspace).args(["/workspace"]);
    if let Some(git_root) = &git_root {
        command
            .args(["--dir", "/repo"])
            .args(["--ro-bind"])
            .arg(git_root)
            .args(["/repo"]);
    }
    if let Some(metadata) = &git_metadata {
        command.args(["--dir", "/git"]);
        if worktree_action.is_some() {
            command
                .args(["--bind"])
                .arg(&metadata.common_dir)
                .arg("/git");
        } else {
            command
                .args(["--ro-bind"])
                .arg(&metadata.common_dir)
                .arg("/git");
        }
    }
    command.args([
        "--chdir",
        "/workspace",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]);
    if let Some(metadata) = &git_metadata {
        add_bubblewrap_host_paths(
            &mut command,
            worktree_action.is_some().then_some(workspace.as_path()),
            Some(metadata.common_dir.as_path()),
            worktree_action.is_some(),
        )?;
    }
    if let (Some(git_root), Some(metadata)) = (&git_root, &git_metadata) {
        command.args([
            "--setenv",
            "GIT_DIR",
            metadata
                .git_dir
                .to_str()
                .context("Git metadata path must be valid UTF-8")?,
        ]);
        command.args([
            "--setenv",
            "GIT_COMMON_DIR",
            metadata
                .common_dir
                .to_str()
                .context("Git metadata path must be valid UTF-8")?,
        ]);
        command.args([
            "--setenv",
            "GIT_WORK_TREE",
            if &workspace == git_root {
                "/workspace"
            } else {
                "/repo"
            },
        ]);
    }
    command.args([
        "--dir",
        "/tmp/cargo",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "CARGO_HOME",
        "/tmp/cargo",
        "--setenv",
        "CARGO_NET_OFFLINE",
        "true",
        "--setenv",
        "PATH",
        "/tmp/cargo/bin:/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin",
        "--setenv",
        "GIT_OPTIONAL_LOCKS",
        "0",
    ]);
    bind_optional_read_only(&mut command, Path::new("/lib64"), "/lib64");
    bind_optional_read_only(
        &mut command,
        Path::new("/etc/alternatives"),
        "/etc/alternatives",
    );
    bind_optional_read_only(
        &mut command,
        Path::new("/usr/local/cargo"),
        "/usr/local/cargo",
    );
    bind_optional_read_only(&mut command, Path::new("/usr/local/bin"), "/usr/local/bin");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".cargo")));
    if let Some(cargo_home) = cargo_home {
        bind_optional_read_only(&mut command, &cargo_home.join("bin"), "/tmp/cargo/bin");
        for cache in ["registry", "git"] {
            bind_optional_read_only(
                &mut command,
                &cargo_home.join(cache),
                &format!("/tmp/cargo/{cache}"),
            );
        }
    }
    if let Some(rustup_home) = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".rustup")))
    {
        bind_optional_read_only(&mut command, &rustup_home, "/tmp/rustup");
        command.args(["--setenv", "RUSTUP_HOME", "/tmp/rustup"]);
    }
    command.arg("--").arg(program);
    match worktree_action {
        Some(WorktreeAction::Add(name)) => {
            command.args([
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--detach",
            ]);
            let target = workspace.join(".agent-worktrees").join(name);
            command
                .arg(
                    target
                        .to_str()
                        .context("Worktree path must be valid UTF-8")?,
                )
                .arg("HEAD");
        }
        Some(WorktreeAction::Remove(name)) => {
            command.args(["-c", "core.hooksPath=/dev/null", "worktree", "remove"]);
            let target = workspace.join(".agent-worktrees").join(name);
            command.arg(
                target
                    .to_str()
                    .context("Worktree path must be valid UTF-8")?,
            );
        }
        None => {
            command.args(args);
        }
    };

    run_bounded_command(command)
}

#[cfg(target_os = "linux")]
fn add_bubblewrap_host_paths(
    command: &mut Command,
    workspace: Option<&Path>,
    git_metadata: Option<&Path>,
    writable_git_metadata: bool,
) -> anyhow::Result<()> {
    if workspace
        .is_some_and(|workspace| workspace == Path::new("/") || workspace == Path::new("/tmp"))
    {
        bail!("workspace cannot be the filesystem or temporary-directory root");
    }
    let paths = [workspace, git_metadata]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut directories = Vec::new();
    for path in &paths {
        let Some(parent) = path.parent() else {
            continue;
        };
        let Ok(relative_parent) = parent.strip_prefix("/tmp") else {
            continue;
        };
        let mut directory = PathBuf::from("/tmp");
        for component in relative_parent.components() {
            directory.push(component);
            directories.push(directory.clone());
        }
        directories.push((*path).to_path_buf());
    }
    directories.sort_by_key(|path| path.components().count());
    directories.dedup();
    for directory in directories {
        command.args(["--dir"]).arg(directory);
    }
    let mut top_level_directories = paths
        .iter()
        .filter_map(|path| {
            let relative = path.strip_prefix("/tmp").ok()?;
            relative.components().next().map(|component| {
                let mut top_level = PathBuf::from("/tmp");
                top_level.push(component);
                top_level
            })
        })
        .collect::<Vec<_>>();
    top_level_directories.sort();
    top_level_directories.dedup();
    for directory in top_level_directories {
        command.args(["--ro-bind"]).arg(&directory).arg(&directory);
    }
    if let Some(workspace) = workspace {
        command.args(["--bind"]).arg(workspace).arg(workspace);
    }
    if let Some(git_metadata) = git_metadata {
        if writable_git_metadata {
            command.args(["--bind"]).arg(git_metadata).arg(git_metadata);
        } else {
            command
                .args(["--ro-bind"])
                .arg(git_metadata)
                .arg(git_metadata);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_macos_sandboxed_command(
    workspace: &Path,
    program: &str,
    args: &[String],
    worktree_action: Option<WorktreeAction<'_>>,
) -> anyhow::Result<String> {
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let git_root = if program == "git" {
        Some(find_git_root(&workspace)?)
    } else {
        None
    };
    let git_metadata = git_root.as_deref().map(find_git_metadata).transpose()?;
    let scratch = tempfile::tempdir_in(&workspace)
        .context("Could not create sandbox temporary directory in workspace")?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".cargo")));
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".rustup")));

    let profile = build_macos_sandbox_profile(
        &workspace,
        git_root.as_deref(),
        worktree_action.is_some(),
        cargo_home.as_deref(),
        rustup_home.as_deref(),
    )?;

    let mut profile_file =
        tempfile::NamedTempFile::new().context("Could not create sandbox profile")?;
    profile_file
        .write_all(profile.as_bytes())
        .context("Could not write sandbox profile")?;
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .arg("-f")
        .arg(profile_file.path())
        .arg(program)
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", macos_command_path(cargo_home.as_deref()))
        .env("HOME", scratch.path())
        .env("TMPDIR", scratch.path())
        .env("CARGO_NET_OFFLINE", "true")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if let (Some(git_root), Some(metadata)) = (&git_root, &git_metadata) {
        command
            .env("GIT_DIR", &metadata.git_dir)
            .env("GIT_COMMON_DIR", &metadata.common_dir)
            .env("GIT_WORK_TREE", git_root);
    }
    if let Some(cargo_home) = cargo_home {
        command.env("CARGO_HOME", cargo_home);
    }
    if let Some(rustup_home) = rustup_home {
        command.env("RUSTUP_HOME", rustup_home);
    }
    match worktree_action {
        Some(WorktreeAction::Add(name)) => {
            command.args([
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--detach",
            ]);
            command
                .arg(workspace.join(".agent-worktrees").join(name))
                .arg("HEAD");
        }
        Some(WorktreeAction::Remove(name)) => {
            command.args(["-c", "core.hooksPath=/dev/null", "worktree", "remove"]);
            command.arg(workspace.join(".agent-worktrees").join(name));
        }
        None => {
            command.args(args);
        }
    }
    run_bounded_command(command)
}

#[cfg(any(target_os = "macos", test))]
fn sandbox_profile_path(path: &Path) -> anyhow::Result<String> {
    let path = path
        .to_str()
        .context("Sandbox paths must be valid UTF-8")?
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    if path.chars().any(char::is_control) {
        bail!("Sandbox paths cannot contain control characters");
    }
    Ok(format!("\"{path}\""))
}

#[cfg(any(target_os = "macos", test))]
fn build_macos_sandbox_profile(
    workspace: &Path,
    git_root: Option<&Path>,
    allow_git_metadata_write: bool,
    cargo_home: Option<&Path>,
    rustup_home: Option<&Path>,
) -> anyhow::Result<String> {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow sysctl-read)\n\
         (allow file-read* (literal \"/dev/null\"))\n",
    );
    let mut read_paths = vec![
        workspace.to_path_buf(),
        PathBuf::from("/System"),
        PathBuf::from("/usr"),
        PathBuf::from("/bin"),
        PathBuf::from("/sbin"),
        PathBuf::from("/usr/libexec"),
        PathBuf::from("/Library/Developer/CommandLineTools"),
        PathBuf::from("/Applications/Xcode.app"),
        PathBuf::from("/opt/homebrew"),
        PathBuf::from("/usr/local"),
    ];
    if let Some(git_root) = git_root {
        read_paths.push(git_root.to_path_buf());
        let metadata = find_git_metadata(git_root)?;
        read_paths.push(metadata.git_dir);
        read_paths.push(metadata.common_dir);
    }
    if let Some(cargo_home) = cargo_home {
        read_paths.push(cargo_home.join("bin"));
        read_paths.push(cargo_home.join("registry"));
        read_paths.push(cargo_home.join("git"));
    }
    if let Some(rustup_home) = rustup_home {
        read_paths.push(rustup_home.to_path_buf());
    }
    for path in &read_paths {
        if path.exists() {
            profile.push_str(&format!(
                "(allow file-read* (subpath {}))\n",
                sandbox_profile_path(path)?
            ));
        }
    }
    profile.push_str(&format!(
        "(allow file-write* (subpath {}))\n",
        sandbox_profile_path(workspace)?
    ));
    if let Some(git_root) = git_root {
        if allow_git_metadata_write {
            let metadata = find_git_metadata(git_root)?;
            profile.push_str(&format!(
                "(allow file-write* (subpath {}))\n",
                sandbox_profile_path(&metadata.common_dir)?
            ));
        }
    }
    profile.push_str("(deny network*)\n");
    Ok(profile)
}

#[cfg(target_os = "macos")]
fn macos_command_path(cargo_home: Option<&Path>) -> String {
    let mut paths = Vec::new();
    if let Some(cargo_home) = cargo_home {
        paths.push(cargo_home.join("bin").display().to_string());
    }
    paths.extend([
        "/opt/homebrew/bin".to_owned(),
        "/usr/local/bin".to_owned(),
        "/usr/bin".to_owned(),
        "/bin".to_owned(),
        "/sbin".to_owned(),
    ]);
    paths.join(":")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_bounded_command(mut command: Command) -> anyhow::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start sandboxed command")?;
    let stdout = child
        .stdout
        .take()
        .context("Could not capture sandbox output")?;
    let stderr = child
        .stderr
        .take()
        .context("Could not capture sandbox errors")?;
    let stdout_reader = thread::spawn(|| read_limited_output(stdout));
    let stderr_reader = thread::spawn(|| read_limited_output(stderr));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                #[cfg(unix)]
                let _ = terminate_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(error).context("Could not check sandbox process");
            }
        }
        if started.elapsed() >= MAX_COMMAND_RUNTIME {
            #[cfg(unix)]
            terminate_process_group(child.id())?;
            #[cfg(not(unix))]
            child
                .kill()
                .context("Could not stop timed-out sandbox process")?;
            child.wait().context("Could not reap sandbox process")?;
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            bail!("sandboxed command timed out after 30 seconds");
        }
        thread::sleep(Duration::from_millis(20));
    };

    #[cfg(unix)]
    terminate_process_group(child.id())?;
    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("Sandbox stdout reader panicked"))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("Sandbox stderr reader panicked"))??;
    Ok(format!(
        "Exit status: {}\nstdout:\n{}\nstderr:\n{}",
        status.code().unwrap_or(-1),
        stdout,
        stderr
    ))
}

#[cfg(unix)]
fn terminate_process_group(child_id: u32) -> anyhow::Result<()> {
    let process_group = libc::pid_t::try_from(child_id).context("Invalid sandbox process ID")?;
    // The sandbox process is made the leader of its own process group before spawn.
    let result = unsafe { libc::kill(-process_group, libc::SIGKILL) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error).context("Could not stop sandbox process group")
    }
}

fn requested_worktree_action<'a>(program: &str, args: &'a [String]) -> Option<WorktreeAction<'a>> {
    if program != "git"
        || args.len() < 5
        || args[0] != "-c"
        || args[1] != git_hooks_disabled_path()
        || args[2] != "worktree"
    {
        return None;
    }
    if args.len() == 7 && args[3] == "add" && args[4] == "--detach" && args[6] == "HEAD" {
        let name = args[5].strip_prefix(".agent-worktrees/")?;
        validate_worktree_name(name).ok()?;
        return Some(WorktreeAction::Add(name));
    }
    if args.len() == 5 && args[3] == "remove" {
        let name = args[4].strip_prefix(".agent-worktrees/")?;
        validate_worktree_name(name).ok()?;
        return Some(WorktreeAction::Remove(name));
    }
    None
}

fn managed_code_name<'a>(path: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let name = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if name.is_empty()
        || name.len() > 40
        || !name
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
    {
        return None;
    }
    Some(name)
}

fn is_managed_rust_compile(program: &str, args: &[String]) -> bool {
    if program != "rustc" || args.len() != 4 || args[0] != "--edition=2024" || args[2] != "-o" {
        return false;
    }
    let Some(source_id) = managed_code_name(&args[1], ".agent-code/run-", ".rs") else {
        return false;
    };
    #[cfg(target_os = "windows")]
    let executable_suffix = ".exe";
    #[cfg(not(target_os = "windows"))]
    let executable_suffix = "";
    managed_code_name(&args[3], ".agent-code/run-", executable_suffix) == Some(source_id)
}

fn is_managed_rust_binary(program: &str, args: &[String]) -> bool {
    #[cfg(target_os = "windows")]
    let executable_suffix = ".exe";
    #[cfg(not(target_os = "windows"))]
    let executable_suffix = "";
    args.is_empty() && managed_code_name(program, "./.agent-code/run-", executable_suffix).is_some()
}

#[cfg(target_os = "windows")]
pub fn git_hooks_disabled_path() -> &'static str {
    "core.hooksPath=NUL"
}

#[cfg(not(target_os = "windows"))]
pub fn git_hooks_disabled_path() -> &'static str {
    "core.hooksPath=/dev/null"
}

pub fn validate_worktree_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        bail!("worktree name must be 1-64 ASCII letters, numbers, hyphens, or underscores");
    }
    Ok(())
}

fn prepare_worktree_target(workspace: &Path, name: &str) -> anyhow::Result<()> {
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let git_root = find_git_root(&workspace)?;
    let git_dir = fs::canonicalize(git_root.join(".git"))
        .context("Worktree creation requires an in-repository .git directory")?;
    if !git_dir.starts_with(&git_root) || !git_dir.is_dir() {
        bail!("refusing to write Git metadata outside the repository");
    }
    let parent = workspace.join(".agent-worktrees");
    match fs::symlink_metadata(&parent) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            bail!("worktree directory must be a real directory inside the workspace")
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&parent).context("Could not create workspace worktree directory")?;
        }
        Err(error) => return Err(error).context("Could not inspect worktree directory"),
    }
    if !fs::canonicalize(&parent)
        .context("Could not resolve worktree directory")?
        .starts_with(&workspace)
    {
        bail!("worktree directory resolves outside the workspace");
    }
    let target = parent.join(name);
    match fs::symlink_metadata(&target) {
        Ok(_) => bail!("worktree target already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Could not inspect worktree target"),
    }
}

fn prepare_worktree_removal(workspace: &Path, name: &str) -> anyhow::Result<()> {
    validate_worktree_name(name)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    find_git_root(&workspace)?;
    let parent = workspace.join(".agent-worktrees");
    let parent_metadata =
        fs::symlink_metadata(&parent).context("Managed worktree directory does not exist")?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        bail!("managed worktree directory must be a real directory");
    }
    let parent =
        fs::canonicalize(parent).context("Could not resolve managed worktree directory")?;
    if !parent.starts_with(&workspace) {
        bail!("managed worktree directory resolves outside the workspace");
    }
    let target = parent.join(name);
    let metadata = fs::symlink_metadata(&target).context("Managed worktree does not exist")?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("managed worktree target must be a real directory");
    }
    let target = fs::canonicalize(target).context("Could not resolve managed worktree")?;
    if target.parent() != Some(parent.as_path()) {
        bail!("managed worktree target resolves outside its directory");
    }
    Ok(())
}

pub fn resolve_managed_worktree(workspace: &Path, name: &str) -> anyhow::Result<PathBuf> {
    validate_worktree_name(name)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve base workspace")?;
    let parent = workspace.join(".agent-worktrees");
    let parent_metadata =
        fs::symlink_metadata(&parent).context("Managed worktree directory does not exist")?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        bail!("managed worktree directory must be a real directory");
    }
    let parent =
        fs::canonicalize(parent).context("Could not resolve managed worktree directory")?;
    if !parent.starts_with(&workspace) {
        bail!("managed worktree directory resolves outside the base workspace");
    }
    let target = parent.join(name);
    let metadata = fs::symlink_metadata(&target).context("Managed worktree does not exist")?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("managed worktree target must be a real directory");
    }
    let target = fs::canonicalize(target).context("Could not resolve managed worktree")?;
    if target.parent() != Some(parent.as_path()) {
        bail!("managed worktree target resolves outside its directory");
    }
    let output = run_workspace_command(
        &workspace,
        "git",
        &[
            "worktree".to_owned(),
            "list".to_owned(),
            "--porcelain".to_owned(),
        ],
    )?;
    let stdout = output
        .split_once("\nstdout:\n")
        .map(|(_, stdout)| stdout)
        .context("Git worktree listing did not include standard output")?;
    if !stdout.lines().any(|line| {
        line.strip_prefix("worktree ")
            .and_then(|path| fs::canonicalize(path).ok())
            .is_some_and(|path| path == target)
    }) {
        bail!("directory is not a registered Git worktree: {stdout}");
    }
    Ok(target)
}

pub(crate) fn find_git_root(workspace: &Path) -> anyhow::Result<PathBuf> {
    workspace
        .ancestors()
        .find(|path| path.join(".git").is_dir() || path.join(".git").is_file())
        .map(Path::to_path_buf)
        .context("Git command requires a repository with a .git directory or worktree file")
}

pub(crate) fn find_git_metadata(git_root: &Path) -> anyhow::Result<GitMetadata> {
    let dot_git = git_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        fs::canonicalize(dot_git).context("Could not resolve Git metadata directory")?
    } else {
        let contents = fs::read_to_string(&dot_git).context("Could not read Git worktree file")?;
        let target = contents
            .trim()
            .strip_prefix("gitdir:")
            .context("Invalid Git worktree file")?
            .trim();
        let target = PathBuf::from(target);
        fs::canonicalize(if target.is_absolute() {
            target
        } else {
            git_root.join(target)
        })
        .context("Could not resolve Git worktree metadata")?
    };
    if !git_dir.is_dir() {
        bail!("Git metadata path is not a directory");
    }
    let common_dir_file = git_dir.join("commondir");
    let common_dir = match fs::read_to_string(&common_dir_file) {
        Ok(relative) => {
            let path = PathBuf::from(relative.trim());
            fs::canonicalize(if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            })
            .context("Could not resolve shared Git metadata directory")?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
        Err(error) => return Err(error).context("Could not read shared Git metadata path"),
    };
    if !common_dir.is_dir() || !git_dir.starts_with(&common_dir) {
        bail!("Git metadata directories are not in a valid worktree layout");
    }
    Ok(GitMetadata {
        git_dir,
        common_dir,
    })
}

#[cfg(target_os = "linux")]
fn bind_optional_read_only(command: &mut Command, source: &Path, destination: &str) {
    if source.is_dir() {
        if destination.starts_with("/tmp/") {
            command.args(["--dir", destination]);
        }
        command.args(["--ro-bind"]).arg(source).arg(destination);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_limited_output(mut reader: impl Read) -> std::io::Result<String> {
    let mut bytes = Vec::with_capacity(MAX_COMMAND_OUTPUT_BYTES);
    let mut buffer = [0; 4096];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let remaining = MAX_COMMAND_OUTPUT_BYTES.saturating_sub(bytes.len());
        bytes.extend_from_slice(&buffer[..count.min(remaining)]);
        truncated |= count > remaining;
    }
    let mut output = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        output.push_str("\n... output truncated at 16 KiB");
    }
    Ok(output)
}

fn truncate_output(mut output: String, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output;
    }
    let mut end = max_bytes;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output.push_str("\n... output truncated");
    output
}

pub fn validate_directory_target(
    workspace: &Path,
    requested_path: &str,
) -> anyhow::Result<PathBuf> {
    let relative_path = validate_relative_path(requested_path)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let target = fs::canonicalize(workspace.join(relative_path))
        .with_context(|| format!("Could not find {requested_path}"))?;
    if !target.starts_with(&workspace) {
        bail!("path is outside the current working directory");
    }
    if !fs::metadata(&target)
        .context("Could not inspect path")?
        .is_dir()
        && !fs::metadata(&target)
            .context("Could not inspect path")?
            .is_file()
    {
        bail!("path is not a regular file or directory");
    }
    Ok(target)
}

fn collect_files(
    directory: &Path,
    files: &mut Vec<PathBuf>,
    visited: &mut usize,
    depth: usize,
) -> anyhow::Result<()> {
    if depth > 32 {
        return Ok(());
    }
    let mut entries = fs::read_dir(directory)
        .with_context(|| format!("Could not list {}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .context("Could not read directory entries")?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        *visited += 1;
        if *visited > MAX_DIRECTORY_ENTRIES {
            bail!("workspace traversal reached the 10,000-entry limit");
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let file_type = entry.file_type().context("Could not inspect file entry")?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if matches!(
                name.as_ref(),
                ".git" | ".agent-sessions" | "target" | "node_modules" | ".venv"
            ) {
                continue;
            }
            collect_files(&entry.path(), files, visited, depth + 1)?;
        } else if file_type.is_file() {
            files.push(entry.path());
        }
    }
    Ok(())
}

fn resolve_existing_file(workspace: &Path, requested_path: &str) -> anyhow::Result<PathBuf> {
    let relative_path = validate_relative_path(requested_path)?;
    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let file_path = fs::canonicalize(workspace.join(relative_path))
        .with_context(|| format!("Could not find {requested_path}"))?;
    if !file_path.starts_with(&workspace) {
        bail!("file is outside the current working directory");
    }
    if !fs::metadata(&file_path)
        .context("Could not inspect file")?
        .is_file()
    {
        bail!("path is not a regular file");
    }
    Ok(file_path)
}

fn validate_relative_path(requested_path: &str) -> anyhow::Result<&Path> {
    let relative_path = Path::new(requested_path);
    if relative_path.as_os_str().is_empty() || relative_path.is_absolute() {
        bail!("provide a non-empty path relative to the current working directory");
    }
    Ok(relative_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_text_inside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::write(workspace.path().join("sample.rs"), "fn main() {}\n").expect("write fixture");

        assert_eq!(
            read_text_file(workspace.path(), "sample.rs").expect("read file"),
            "fn main() {}\n"
        );
    }

    #[test]
    fn rejects_paths_outside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let outside = tempfile::NamedTempFile::new().expect("outside file");

        assert!(read_text_file(workspace.path(), outside.path().to_str().unwrap()).is_err());
        assert!(read_text_file(workspace.path(), "../outside").is_err());
    }

    #[test]
    fn rejects_large_files_and_binary_text() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::write(
            workspace.path().join("large.txt"),
            vec![b'x'; 32 * 1024 + 1],
        )
        .expect("write large fixture");
        fs::write(workspace.path().join("binary.dat"), [0xff, 0xfe]).expect("write binary fixture");

        assert!(read_text_file(workspace.path(), "large.txt").is_err());
        assert!(read_text_file(workspace.path(), "binary.dat").is_err());
    }

    #[test]
    fn writes_only_inside_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::write(workspace.path().join("existing.txt"), "old").expect("write fixture");

        write_text_file(workspace.path(), "existing.txt", "new").expect("replace file");
        write_text_file(workspace.path(), "new.txt", "created").expect("create file");

        assert_eq!(
            fs::read_to_string(workspace.path().join("existing.txt")).expect("read replaced file"),
            "new"
        );
        assert_eq!(
            fs::read_to_string(workspace.path().join("new.txt")).expect("read created file"),
            "created"
        );
        assert!(write_text_file(workspace.path(), "../outside.txt", "no").is_err());
    }

    #[test]
    fn deletes_only_existing_regular_files_inside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::write(workspace.path().join("remove.txt"), "contents").expect("write fixture");
        fs::create_dir(workspace.path().join("directory")).expect("create directory fixture");

        assert!(validate_delete_target(workspace.path(), "../outside.txt").is_err());
        assert!(validate_delete_target(workspace.path(), "directory").is_err());
        assert!(validate_delete_target(workspace.path(), "missing.txt").is_err());

        let deleted = delete_file(workspace.path(), "remove.txt").expect("delete file");
        assert_eq!(deleted, workspace.path().join("remove.txt"));
        assert!(!deleted.exists());
    }

    #[test]
    fn lists_and_searches_workspace_files_with_bounds() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir(workspace.path().join("src")).expect("create source directory");
        fs::create_dir(workspace.path().join("target")).expect("create target directory");
        fs::create_dir(workspace.path().join(".agent-sessions"))
            .expect("create saved session directory");
        fs::write(workspace.path().join("src/main.rs"), "fn main() {}\n")
            .expect("write source fixture");
        fs::write(
            workspace.path().join("target/generated.rs"),
            "fn main() {}\n",
        )
        .expect("write generated fixture");
        fs::write(
            workspace.path().join(".agent-sessions/private.json"),
            "conversation data",
        )
        .expect("write saved session fixture");

        let files = list_files(workspace.path(), ".").expect("list files");
        assert!(files.contains("src/main.rs"));
        assert!(!files.contains("target/generated.rs"));
        assert!(!files.contains(".agent-sessions"));
        let matches =
            search_files(workspace.path(), "src", "fn main").expect("search source directory");
        assert!(matches.contains("src/main.rs:1: fn main() {}"));
        assert!(
            !search_files(workspace.path(), ".", "conversation data")
                .expect("search should skip saved session")
                .contains("private.json")
        );
        assert!(
            search_files(workspace.path(), ".", "not present")
                .expect("empty search result")
                .contains("No matches")
        );
    }

    #[test]
    fn exact_text_patch_requires_one_match() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        fs::write(workspace.path().join("sample.rs"), "let value = 1;\n").expect("write fixture");

        assert_eq!(
            apply_text_patch(workspace.path(), "sample.rs", "value = 1", "value = 2")
                .expect("unique exact replacement"),
            "let value = 2;\n"
        );
        assert!(apply_text_patch(workspace.path(), "sample.rs", "missing", "new").is_err());
        fs::write(
            workspace.path().join("sample.rs"),
            "value = 1;\nvalue = 1;\n",
        )
        .expect("write ambiguous fixture");
        assert!(apply_text_patch(workspace.path(), "sample.rs", "value = 1", "value = 2").is_err());
    }

    #[test]
    fn command_policy_rejects_arbitrary_shell_execution() {
        assert!(
            validate_workspace_command("sh", &["-c".to_owned(), "echo unsafe".to_owned()]).is_err()
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(
            validate_workspace_command("git", &["status".to_owned(), "--short".to_owned()]).is_ok()
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        assert!(
            validate_workspace_command("git", &["status".to_owned(), "--short".to_owned()])
                .expect_err("commands must fail closed without an OS sandbox")
                .to_string()
                .contains("not supported")
        );
        assert!(validate_workspace_command("cargo", &["run".to_owned()]).is_err());
        assert!(
            validate_workspace_command(
                "git",
                &[
                    "-c".to_owned(),
                    git_hooks_disabled_path().to_owned(),
                    "worktree".to_owned(),
                    "remove".to_owned(),
                    ".agent-worktrees/../outside".to_owned(),
                ],
            )
            .is_err()
        );
        assert!(
            validate_workspace_command(
                "git",
                &[
                    "-c".to_owned(),
                    git_hooks_disabled_path().to_owned(),
                    "worktree".to_owned(),
                    "remove".to_owned(),
                    "--force".to_owned(),
                    ".agent-worktrees/topic".to_owned(),
                ],
            )
            .is_err()
        );
    }

    #[test]
    fn macos_profile_denies_network_and_limits_writes() {
        let parent = tempfile::tempdir().expect("temporary root");
        let workspace = parent.path().join("workspace-quoted\"");
        let git_dir = parent.path().join(".git");
        fs::create_dir(&workspace).expect("create workspace");
        fs::create_dir(&git_dir).expect("create git metadata");
        let canonical_parent = fs::canonicalize(parent.path()).expect("resolve temporary root");
        let canonical_workspace = fs::canonicalize(&workspace).expect("resolve workspace");

        let profile = build_macos_sandbox_profile(
            &canonical_workspace,
            Some(&canonical_parent),
            true,
            None,
            None,
        )
        .expect("build sandbox profile");

        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("workspace-quoted\\\""));
        assert!(profile.contains("(allow file-write* (subpath"));
        assert!(profile.contains(".git"));
        assert!(!profile.contains("(allow file-write* (subpath \"/tmp\""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runs_an_allowed_git_command_in_bubblewrap() {
        if !Path::new("/usr/bin/bwrap").is_file() && !Path::new("/bin/bwrap").is_file() {
            return;
        }
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(workspace.path())
            .status()
            .expect("initialize temporary repository");
        assert!(init.success());
        let nested_workspace = workspace.path().join("development");
        fs::create_dir(&nested_workspace).expect("create nested workspace");

        let output = run_workspace_command(
            &nested_workspace,
            "git",
            &["status".to_owned(), "--short".to_owned()],
        )
        .expect("sandboxed git status");
        assert!(output.contains("Exit status: 0"), "{output}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runs_proposed_rust_in_bubblewrap_and_cleans_temporary_files() {
        if (!Path::new("/usr/bin/bwrap").is_file() && !Path::new("/bin/bwrap").is_file())
            || Command::new("rustc").arg("--version").output().is_err()
        {
            return;
        }
        let parent = tempfile::tempdir().expect("temporary parent");
        let workspace = parent.path().join("workspace");
        fs::create_dir(&workspace).expect("create workspace");
        let outside_path = parent.path().join("outside.txt");
        let code = format!(
            "fn main() {{ let blocked = std::fs::write({:?}, \"escaped\").is_err(); println!(\"hello; blocked={{blocked}}\"); }}",
            outside_path.to_string_lossy()
        );

        let output = run_rust_code(&workspace, &code).expect("run approved Rust source");

        assert!(output.contains("Exit status: 0"), "{output}");
        assert!(output.contains("hello; blocked=true"), "{output}");
        assert!(
            !outside_path.exists(),
            "sandbox wrote outside the workspace"
        );
        assert_eq!(
            fs::read_dir(workspace.join(".agent-code"))
                .expect("code-mode directory")
                .count(),
            0,
            "temporary source and binary should be removed"
        );

        let compile_error =
            run_rust_code(&workspace, "fn main( {").expect("return compiler diagnostics");
        assert!(compile_error.contains("Exit status: 1"), "{compile_error}");
        assert_eq!(
            fs::read_dir(workspace.join(".agent-code"))
                .expect("code-mode directory")
                .count(),
            0,
            "compile failures should also remove temporary files"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stops_background_children_when_sandboxed_program_exits() {
        if (!Path::new("/usr/bin/bwrap").is_file() && !Path::new("/bin/bwrap").is_file())
            || Command::new("rustc").arg("--version").output().is_err()
            || Command::new("sleep").arg("1").output().is_err()
        {
            return;
        }
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let started = Instant::now();

        let output = run_rust_code(
            workspace.path(),
            "fn main() { use std::os::unix::process::CommandExt; let mut child = std::process::Command::new(\"sleep\"); child.arg(\"8\").process_group(0).spawn().unwrap(); }",
        )
        .expect("run source that starts a background child");

        assert!(output.contains("Exit status: 0"), "{output}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "sandbox waited for a background child instead of stopping it"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runs_cargo_format_check_in_bubblewrap() {
        if !Path::new("/usr/bin/bwrap").is_file() && !Path::new("/bin/bwrap").is_file() {
            return;
        }
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = run_workspace_command(
            workspace,
            "cargo",
            &[
                "fmt".to_owned(),
                "--all".to_owned(),
                "--".to_owned(),
                "--check".to_owned(),
            ],
        )
        .expect("sandboxed cargo fmt");
        assert!(output.contains("Exit status: 0"), "{output}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn creates_a_detached_worktree_only_inside_the_workspace() {
        if !Path::new("/usr/bin/bwrap").is_file() && !Path::new("/bin/bwrap").is_file() {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repository.path())
            .status()
            .expect("initialize temporary repository");
        assert!(init.success());
        fs::write(repository.path().join("README.md"), "fixture\n").expect("write fixture");
        let add = Command::new("git")
            .args(["add", "README.md"])
            .current_dir(repository.path())
            .status()
            .expect("stage fixture");
        assert!(add.success());
        let commit = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ])
            .current_dir(repository.path())
            .status()
            .expect("commit fixture");
        assert!(commit.success());

        let workspace = repository.path().join("development");
        fs::create_dir(&workspace).expect("create nested workspace");
        let args = [
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--detach",
            ".agent-worktrees/test",
            "HEAD",
        ]
        .map(str::to_owned);
        assert!(validate_workspace_command("git", &args).is_ok());
        let output =
            run_workspace_command(&workspace, "git", &args).expect("create sandboxed worktree");

        assert!(output.contains("Exit status: 0"), "{output}");
        assert!(workspace.join(".agent-worktrees/test/README.md").is_file());
        let target =
            resolve_managed_worktree(&workspace, "test").expect("resolve managed worktree");
        assert_eq!(
            target,
            fs::canonicalize(workspace.join(".agent-worktrees/test")).expect("canonical worktree")
        );
        let output =
            run_workspace_command(&target, "git", &["status".to_owned(), "--short".to_owned()])
                .expect("run Git status from switched worktree");
        assert!(output.contains("Exit status: 0"), "{output}");

        let remove_args = [
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "remove",
            ".agent-worktrees/test",
        ]
        .map(str::to_owned);
        assert!(validate_workspace_command("git", &remove_args).is_ok());
        let output =
            run_workspace_command(&workspace, "git", &remove_args).expect("remove worktree");
        assert!(output.contains("Exit status: 0"), "{output}");
        assert!(!workspace.join(".agent-worktrees/test").exists());
        assert!(resolve_managed_worktree(&workspace, "test").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_write_through_symlinks() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("temporary workspace");
        let outside = tempfile::NamedTempFile::new().expect("outside file");
        symlink(outside.path(), workspace.path().join("outside-link")).expect("create symlink");

        assert!(write_text_file(workspace.path(), "outside-link", "no").is_err());
        assert!(delete_file(workspace.path(), "outside-link").is_err());
        assert!(outside.path().exists());
    }
}
