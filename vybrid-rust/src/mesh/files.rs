//! Walk each directory using a descriptor. A symlink swapped in after planning
//! must never redirect a later read or write outside the assigned root.
use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) fn validate(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 1024
            && path.trim() == path
            && !path.contains(['\\', '\0'])
            && !path.chars().any(char::is_control)
            && Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "use a relative path without traversal"
    );
    for part in path.split('/') {
        let s = part.to_ascii_lowercase();
        ensure!(
            !matches!(
                s.as_str(),
                "" | "."
                    | ".."
                    | ".git"
                    | ".vybrid"
                    | ".ssh"
                    | ".gnupg"
                    | ".aws"
                    | ".cargo"
                    | "target"
                    | "id_rsa"
                    | "id_ed25519"
                    | ".netrc"
                    | "credentials"
                    | "credentials.toml"
            ) && !s.starts_with(".env")
                && !s.ends_with(".pem")
                && !s.ends_with(".key"),
            "protected or invalid path {path}"
        );
    }
    Ok(())
}

fn parent(root: &Path, path: &str, create: bool) -> Result<(File, String)> {
    validate(path)?;
    let mut dir = File::from(fs::open(root, DIRECTORY, Mode::empty())?);
    let mut parts = path.split('/');
    let name = parts.next_back().context("expected a filename")?;
    for part in parts {
        let next = match fs::openat(&dir, part, DIRECTORY, Mode::empty()) {
            Err(rustix::io::Errno::NOENT) if create => {
                fs::mkdirat(&dir, part, Mode::from_raw_mode(0o755))?;
                fs::openat(&dir, part, DIRECTORY, Mode::empty())?
            }
            other => other?,
        };
        dir = File::from(next);
        ensure!(
            matches!(
                fs::statat(&dir, ".git", AtFlags::SYMLINK_NOFOLLOW),
                Err(rustix::io::Errno::NOENT)
            ),
            "nested repositories need a separate mesh"
        );
    }
    Ok((dir, name.to_owned()))
}

pub(super) fn check_path(root: &Path, path: &str) -> Result<()> {
    validate(path)?;
    let mut current = root.to_owned();
    for part in path.split('/') {
        current.push(part);
        match current.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(m) if current == root.join(path) => {
                ensure!(
                    m.is_file() && m.nlink() == 1,
                    "{path} must be a regular, unlinked file"
                );
            }
            Ok(m) => ensure!(
                m.is_dir() && !current.join(".git").try_exists()?,
                "unsafe directory for {path}"
            ),
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
pub(super) struct Version {
    pub text: String,
    device: u64,
    inode: u64,
}

fn read_at(dir: &File, name: &str) -> Result<Version> {
    let file = File::from(fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "expected a regular file with one link"
    );
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= MAX_BYTES, "mesh file limit is 4 MiB");
    Ok(Version {
        text,
        device: meta.dev(),
        inode: meta.ino(),
    })
}

pub(super) fn read(root: &Path, path: &str) -> Result<Version> {
    let (dir, name) = parent(root, path, false)?;
    read_at(&dir, &name).with_context(|| format!("cannot read {path}"))
}

pub(super) fn apply(
    root: &Path,
    path: &str,
    expected: Option<&Version>,
    content: &str,
    authorized: impl Fn() -> bool,
) -> Result<()> {
    ensure!(
        content.len() as u64 <= MAX_BYTES,
        "mesh file limit is 4 MiB"
    );
    ensure!(authorized(), "write revoked");
    let (dir, name) = parent(root, path, expected.is_none())?;
    let mode = match expected {
        Some(previous) => {
            ensure!(
                &read_at(&dir, &name)? == previous,
                "stale read for {path}. Read again"
            );
            let meta = fs::statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
            Mode::from_raw_mode(meta.st_mode & 0o777)
        }
        None => Mode::from_raw_mode(0o644),
    };
    let tmp = format!(".vybrid-mesh-{}", uuid::Uuid::new_v4());
    let mut file = File::from(fs::openat(
        &dir,
        &tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let mut retain = false;
    let result = (|| -> Result<()> {
        file.write_all(content.as_bytes())?;
        fs::fchmod(&file, mode)?;
        file.sync_data()?;
        if let Some(previous) = expected {
            ensure!(
                &read_at(&dir, &name)? == previous,
                "stale read for {path}. Read again"
            );
            ensure!(authorized(), "write revoked");
            #[cfg(target_os = "linux")]
            {
                // Exchange keeps the actual displaced file available for a final
                // identity check even if an editor saved between read and rename.
                fs::renameat_with(&dir, &tmp, &dir, &name, fs::RenameFlags::EXCHANGE)?;
                if !read_at(&dir, &tmp).is_ok_and(|old| &old == previous) {
                    retain = true;
                    if read_at(&dir, &name).is_ok_and(|new| {
                        new.text == content && file.metadata().is_ok_and(|m| m.ino() == new.inode)
                    }) && fs::renameat_with(&dir, &tmp, &dir, &name, fs::RenameFlags::EXCHANGE)
                        .is_ok()
                    {
                        retain = false;
                        bail!("concurrent edit preserved for {path}");
                    }
                    bail!("concurrent changes at {path}. Displaced version preserved beside it as {tmp}");
                }
            }
            #[cfg(not(target_os = "linux"))]
            fs::renameat(&dir, &tmp, &dir, &name)?;
        } else {
            ensure!(authorized(), "write revoked");
            // A hard link installs the new file only when the name is vacant.
            if let Err(error) = fs::linkat(&dir, &tmp, &dir, &name, AtFlags::empty()) {
                bail!("cannot create {path} without replacing an existing file: {error}");
            }
        }
        Ok(())
    })();
    if !retain {
        let _ = fs::unlinkat(&dir, &tmp, AtFlags::empty());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_aliases_and_protected_paths() {
        for path in [
            "",
            "/tmp/a",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            ".git/config",
            "a/.env.local",
            "auth.key",
            "target/a",
            "a\\b",
            "a\nb",
        ] {
            assert!(validate(path).is_err(), "{path:?}");
        }
        assert!(validate("src/你好 world.rs").is_ok());
    }

    #[test]
    fn revoked_writes_leave_no_new_file_or_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(apply(root, "empty/new", None, "oops", || false).is_err());
        assert!(!root.join("empty").exists());
        apply(root, "file", None, "initial", || true).unwrap();
        let initial = read(root, "file").unwrap();
        let valid = std::cell::Cell::new(true);
        assert!(apply(root, "file", Some(&initial), "oops", || valid
            .replace(false))
        .is_err());
        assert_eq!(read(root, "file").unwrap().text, "initial");
        assert_eq!(root.read_dir().unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exchange_preserves_save_between_last_check_and_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        apply(root, "file", None, "initial", || true).unwrap();
        let initial = read(root, "file").unwrap();
        let first = std::cell::Cell::new(true);
        let result = apply(root, "file", Some(&initial), "oops", || {
            if !first.replace(false) {
                std::fs::write(root.join("file"), "user save").unwrap();
            }
            true
        });
        assert!(result.unwrap_err().to_string().contains("concurrent edit"));
        assert_eq!(read(root, "file").unwrap().text, "user save");
        assert_eq!(root.read_dir().unwrap().count(), 1);
    }

    #[test]
    fn checks_identity_content_and_link_count_at_commit() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        apply(root, "d/f", None, "text", || true).unwrap();
        let first = read(root, "d/f").unwrap();
        assert!(apply(root, "d/f", None, "oops", || true).is_err());
        fs::write(root.join("d/f"), "user").unwrap();
        assert!(apply(root, "d/f", Some(&first), "oops", || true).is_err());
        fs::rename(root.join("d/f"), root.join("saved")).unwrap();
        fs::write(root.join("d/f"), "text").unwrap();
        assert!(apply(root, "d/f", Some(&first), "oops", || true).is_err());
        fs::hard_link(root.join("d/f"), root.join("alias")).unwrap();
        assert!(read(root, "alias").is_err());
        std::os::unix::fs::symlink(root.join("d"), root.join("sym")).unwrap();
        assert!(apply(root, "sym/new", None, "oops", || true).is_err());
        assert_eq!(fs::read_to_string(root.join("saved")).unwrap(), "user");
    }
}
