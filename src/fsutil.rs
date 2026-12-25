//! Small file helpers shared by the server and the CLI.

use std::path::Path;

/// Write a file that only its owner can read. On Unix the file is created
/// with that permission, so there is no moment when others can read it. On
/// Windows the file gets the folder's access rules; keep the folder private.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        // The mode above only applies to a new file; tighten one that existed.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_bytes())
}

/// Remove every symbolic link under `dir`. Source fetched from elsewhere must
/// not be able to point the build at files outside its own folder.
pub fn remove_symlinks(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            // A link to a folder is removed as a folder on Windows, as a file elsewhere.
            if std::fs::remove_file(&path).is_err() {
                std::fs::remove_dir(&path)?;
            }
        } else if kind.is_dir() {
            remove_symlinks(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_creates_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        write_private(&path, "one").unwrap();
        write_private(&path, "2").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "2");
        assert!(write_private(&dir.path().join("no/such/folder/x"), "x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_private_is_owner_only_even_over_an_open_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, "new").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn remove_symlinks_removes_links_and_keeps_files() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("real.txt"), "ok").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("Dockerfile")).unwrap();
        std::os::unix::fs::symlink(dir.path(), src.join("sub/up")).unwrap();
        remove_symlinks(&src).unwrap();
        assert!(src.join("real.txt").exists());
        assert!(std::fs::symlink_metadata(src.join("Dockerfile")).is_err());
        assert!(std::fs::symlink_metadata(src.join("sub/up")).is_err());
        assert!(outside.exists(), "the link's target must be untouched");
    }

    #[test]
    fn remove_symlinks_on_a_plain_tree_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/f"), "x").unwrap();
        remove_symlinks(dir.path()).unwrap();
        assert!(dir.path().join("a/b/f").exists());
        assert!(remove_symlinks(&dir.path().join("missing")).is_err());
    }
}
