//! Regular file reads and write-temp-then-rename file publishing.
//!
//! Same-directory tempfile, flush + fsync, atomic persist.

use std::fs;
use std::io::Write;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Publish a fresh file or folder without replacing concurrent work.
pub fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

/// Check the opened handle, not an earlier path lookup. A FIFO on the
/// shared bus must not hang the worker and a symlink must not redirect it.
pub fn open_regular(path: &Path) -> std::io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags};
    let file = fs::File::from(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular file"));
    }
    Ok(file)
}

/// Apply the private mode as each missing component is created.
pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Atomically replace `path` with `content` (tempfile in the same directory,
/// then rename). Parent directories are created as needed.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    write_atomic_with_create_mode(path, content, false)
}

/// On Unix, create sensitive files with mode 0600 and restrict existing
/// permissions to owner read/write before publishing the replacement.
pub fn write_atomic_private(path: &Path, content: &[u8]) -> Result<(), String> {
    write_atomic_with_create_mode(path, content, true)
}

fn write_atomic_with_create_mode(
    path: &Path,
    content: &[u8],
    restrict_existing: bool,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("cannot determine parent directory for {}", path.display()))?;
    create_private_dir_all(parent)
        .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let prefix = format!(".{file_name}.relay-tmp-");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o600));
    let mut temp = builder
        .tempfile_in(parent)
        .map_err(|err| format!("cannot create temporary file: {err}"))?;
    temp.write_all(content)
        .map_err(|err| format!("cannot write temporary file: {err}"))?;
    if let Ok(metadata) = fs::metadata(path) {
        let permissions = metadata.permissions();
        #[cfg(unix)]
        let permissions = if restrict_existing {
            fs::Permissions::from_mode(permissions.mode() & 0o600)
        } else {
            permissions
        };
        temp.as_file()
            .set_permissions(permissions)
            .map_err(|err| format!("cannot preserve {} permissions: {err}", path.display()))?;
    }
    temp.as_file()
        .sync_all()
        .map_err(|err| format!("cannot sync temporary file: {err}"))?;
    temp.persist(path).map(|_| ()).map_err(|err| {
        format!(
            "cannot atomically replace {}: {}",
            path.display(),
            err.error
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn replaces_existing_file_without_leaving_a_temp_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("note.md");
        fs::write(&path, "old").unwrap();

        write_atomic(&path, b"new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn creates_missing_parent_directories() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("a/b/c.json");

        write_atomic(&path, b"{}").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn private_create_uses_owner_only_permissions() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.yaml");

        write_atomic_private(&path, b"token: x").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn replacements_preserve_ordinary_modes_and_stricter_private_modes() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("file");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&path, b"ordinary").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        write_atomic_private(&path, b"private").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }
}
