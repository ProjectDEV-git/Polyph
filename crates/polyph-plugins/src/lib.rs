//! Polyph's extension points, as plain data and files (no I/O beyond the
//! file system, no daemon types):
//!
//! - [`manifest`]: plugins, folders with a `polyph-plugin.toml` that give
//!   agents an MCP tool server and run hooks on room events. The daemon
//!   runs both inside the agent sandbox, with only the network hosts the
//!   manifest declares.
//! - [`store`]: plugins installed for one person on one device.
//! - [`skills`]: instruction folders (`<name>/SKILL.md`) that agents find
//!   through Polyph's MCP tools; shared with the repository in
//!   `.polyph/skills/`, or personal in the Polyph home.
//! - [`templates`]: starter `polyph.toml` and skills for a repository.

use std::path::{Component, Path, PathBuf};

pub mod manifest;
pub mod skills;
pub mod store;
pub mod templates;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Exists(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Lower-case letters, digits and dashes, 1 to 40 characters, starting with a letter.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Largest file the daemon reads from an agent's worktree.
pub const MAX_WORKTREE_READ: u64 = 1024 * 1024;

/// Reads `rel` under `root` (an agent's worktree) without following links.
/// Agents write their worktree, so a link there could make the daemon read
/// the person's own files into a prompt or a room (SEC-16). A symbolic link
/// on any part of `rel`, a path leaving `root`, or a file over `max` bytes is
/// an error.
pub fn read_under(root: &Path, rel: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    let refuse = |why: String| Error::new(ErrorKind::InvalidInput, why);
    let mut path = root.to_path_buf();
    let mut last = None;
    for c in rel.components() {
        let Component::Normal(c) = c else { return Err(refuse(format!("{} leaves the worktree", rel.display()))) };
        path.push(c);
        let m = std::fs::symlink_metadata(&path)?;
        if m.file_type().is_symlink() {
            return Err(refuse(format!("{} is a symbolic link", path.display())));
        }
        last = Some(m);
    }
    let Some(m) = last.filter(|m| m.is_file()) else { return Err(refuse(format!("{} is not a file", path.display()))) };
    let too_big = || Error::new(ErrorKind::FileTooLarge, format!("{} is over {max} bytes", path.display()));
    if m.len() > max {
        return Err(too_big());
    }
    // Never through a link swapped in after the checks above, and never
    // waiting on a pipe swapped in for the file.
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = open.open(&path)?;
    // What was opened: a regular file, the one checked above, with no other
    // name (a hard link is another name for a file that may lie outside the
    // root), and not over `max`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let o = f.metadata()?;
        if !o.is_file() {
            return Err(refuse(format!("{} is not a file", path.display())));
        }
        if (o.dev(), o.ino()) != (m.dev(), m.ino()) {
            return Err(refuse(format!("{} changed while being read", path.display())));
        }
        if o.nlink() > 1 {
            return Err(refuse(format!("{} is a hard link", path.display())));
        }
        if o.len() > max {
            return Err(too_big());
        }
    }
    // shortcut: Windows has no swap check after the link checks; add one (file IDs) if agents run unsandboxed there.
    let mut buf = vec![];
    f.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(too_big());
    }
    Ok(buf)
}

/// The path of `rel` under `root`, its folder checked to hold no links
/// (`create`: made where missing).
fn plain_path(root: &Path, rel: &Path, create: bool) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    let refuse = |why: String| Error::new(ErrorKind::InvalidInput, why);
    let mut path = root.to_path_buf();
    let mut parts = rel.components().peekable();
    if parts.peek().is_none() {
        return Err(refuse("empty path".into()));
    }
    while let Some(c) = parts.next() {
        let Component::Normal(c) = c else { return Err(refuse(format!("{} leaves the worktree", rel.display()))) };
        path.push(c);
        if parts.peek().is_none() {
            break;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(refuse(format!("{} is not a plain folder", path.display()))),
            Err(e) if e.kind() == ErrorKind::NotFound && create => std::fs::create_dir(&path)?,
            Err(e) => return Err(e),
        }
    }
    Ok(path)
}

/// Writes `data` to `rel` under `root`, making folders as needed, without
/// following links: a path through a linked folder, a link or a hard link in
/// the file's place, and anything but a regular file are errors.
pub fn write_under(root: &Path, rel: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Write};
    let path = plain_path(root, rel, true)?;
    let refuse = |why: &str| Error::new(ErrorKind::InvalidInput, format!("{} {why}", path.display()));
    match std::fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() => return Err(refuse("is not a file")),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut open = std::fs::OpenOptions::new();
    // Emptied only once it is known to be a plain file.
    open.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut f = open.open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = f.metadata()?;
        if !m.is_file() || m.nlink() > 1 {
            return Err(refuse("is not a plain file"));
        }
    }
    f.set_len(0)?;
    f.write_all(data)
}

/// Deletes the file (or link) `rel` under `root`, not through a linked folder.
pub fn remove_under(root: &Path, rel: &Path) -> std::io::Result<()> {
    std::fs::remove_file(plain_path(root, rel, false)?)
}

/// [`read_under`] as UTF-8 text, at most [`MAX_WORKTREE_READ`] bytes.
pub fn read_text_under(root: &Path, rel: &Path) -> std::io::Result<String> {
    String::from_utf8(read_under(root, rel, MAX_WORKTREE_READ)?)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn worktree_writes_stay_inside() {
        let d = tempfile::tempdir().unwrap();
        let (root, outside) = (d.path().join("wt"), d.path().join("out"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_under(&root, Path::new("a/b/c.txt"), b"longer").unwrap();
        write_under(&root, Path::new("a/b/c.txt"), b"one").unwrap();
        assert_eq!(std::fs::read(root.join("a/b/c.txt")).unwrap(), b"one");
        assert!(write_under(&root, Path::new("../out/x"), b"x").is_err());
        assert!(write_under(&root, Path::new("a/b"), b"x").is_err(), "a folder");
        remove_under(&root, Path::new("a/b/c.txt")).unwrap();
        assert!(!root.join("a/b/c.txt").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::write(outside.join("mine"), "mine").unwrap();
            symlink(&outside, root.join("dir")).unwrap();
            symlink(outside.join("mine"), root.join("file")).unwrap();
            std::fs::hard_link(outside.join("mine"), root.join("hard")).unwrap();
            for p in ["dir/new", "dir/mine", "file", "hard"] {
                assert!(write_under(&root, Path::new(p), b"theirs").is_err(), "{p}");
            }
            assert!(remove_under(&root, Path::new("dir/mine")).is_err());
            assert_eq!(std::fs::read(outside.join("mine")).unwrap(), b"mine");
            assert!(!outside.join("new").exists());
        }
    }

    #[test]
    fn worktree_reads_refuse_links_and_big_files() {
        let d = tempfile::tempdir().unwrap();
        let (root, outside) = (d.path().join("wt"), d.path().join("secret"));
        std::fs::create_dir_all(root.join(".polyph")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("brief.md"), "secret").unwrap();
        std::fs::write(root.join(".polyph/brief.md"), "ok").unwrap();
        assert_eq!(read_text_under(&root, Path::new(".polyph/brief.md")).unwrap(), "ok");
        assert!(read_text_under(&root, Path::new("../secret/brief.md")).is_err());
        assert!(read_text_under(&root, Path::new(".polyph")).is_err(), "a directory");
        std::fs::write(root.join("big"), vec![b'x'; 11]).unwrap();
        let e = read_under(&root, Path::new("big"), 10).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::FileTooLarge);
        assert_eq!(read_under(&root, Path::new("big"), 11).unwrap().len(), 11);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // A linked file pointing outside.
            std::fs::remove_file(root.join(".polyph/brief.md")).unwrap();
            symlink(outside.join("brief.md"), root.join(".polyph/brief.md")).unwrap();
            assert!(read_text_under(&root, Path::new(".polyph/brief.md")).is_err());
            // A linked parent folder.
            std::fs::remove_dir_all(root.join(".polyph")).unwrap();
            symlink(&outside, root.join(".polyph")).unwrap();
            assert!(read_text_under(&root, Path::new(".polyph/brief.md")).is_err());
            // A hard link to a file outside.
            std::fs::hard_link(outside.join("brief.md"), root.join("hard.md")).unwrap();
            let e = read_text_under(&root, Path::new("hard.md")).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
            // A pipe is refused, never waited on.
            let fifo = root.join("pipe");
            assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
            assert!(read_text_under(&root, Path::new("pipe")).is_err());
        }
    }
}
