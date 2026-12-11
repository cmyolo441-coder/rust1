use anyhow::{Context, bail};
use std::{fs, path::Path};

const MAX_FILE_BYTES: u64 = 32 * 1024;

pub fn read_text_file(workspace: &Path, requested_path: &str) -> anyhow::Result<String> {
    let relative_path = Path::new(requested_path);
    if relative_path.as_os_str().is_empty() || relative_path.is_absolute() {
        bail!("provide a non-empty path relative to the current working directory");
    }

    let workspace = fs::canonicalize(workspace).context("Could not resolve working directory")?;
    let file_path = fs::canonicalize(workspace.join(relative_path))
        .with_context(|| format!("Could not find {}", relative_path.display()))?;
    if !file_path.starts_with(&workspace) {
        bail!("file is outside the current working directory");
    }

    let metadata = fs::metadata(&file_path).context("Could not inspect file")?;
    if !metadata.is_file() {
        bail!("path is not a regular file");
    }
    if metadata.len() > MAX_FILE_BYTES {
        bail!("file is larger than 32 KiB; choose a smaller file");
    }

    fs::read_to_string(&file_path).context("file is not valid UTF-8 text or could not be read")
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
}
