use anyhow::{Context, bail};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const MAX_FILE_BYTES: u64 = 32 * 1024;
const MAX_WRITE_BYTES: usize = 64 * 1024;

pub fn read_text_file(workspace: &Path, requested_path: &str) -> anyhow::Result<String> {
    let file_path = validate_read_target(workspace, requested_path)?;

    let metadata = fs::metadata(&file_path).context("Could not inspect file")?;
    if metadata.len() > MAX_FILE_BYTES {
        bail!("file is larger than 32 KiB; choose a smaller file");
    }

    fs::read_to_string(&file_path).context("file is not valid UTF-8 text or could not be read")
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

    #[cfg(unix)]
    #[test]
    fn refuses_to_write_through_symlinks() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("temporary workspace");
        let outside = tempfile::NamedTempFile::new().expect("outside file");
        symlink(outside.path(), workspace.path().join("outside-link")).expect("create symlink");

        assert!(write_text_file(workspace.path(), "outside-link", "no").is_err());
    }
}
