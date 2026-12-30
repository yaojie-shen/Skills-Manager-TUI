//! Small filesystem helpers shared by the core.

use anyhow::{Context, Result};
use std::borrow::Cow;
use std::path::Path;

/// Neutralize terminal control characters while preserving multiline text.
/// Clean input is returned without allocation.
pub fn display_safe(text: &str) -> Cow<'_, str> {
    if !text
        .chars()
        .any(|c| (c.is_control() && !matches!(c, '\n' | '\t')) || matches!(c, '\u{80}'..='\u{9f}'))
    {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.replace("\r\n", "\n")
            .chars()
            .map(|c| {
                if (c.is_control() && !matches!(c, '\n' | '\t')) || matches!(c, '\u{80}'..='\u{9f}')
                {
                    '\u{fffd}'
                } else {
                    c
                }
            })
            .collect(),
    )
}

/// Write `data` to `path` via a temporary file in the same directory and an atomic rename.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("path has no file name")?;
    use std::io::Write;
    let tmp = dir.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let mut file =
        std::fs::File::create_new(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    if let Err(error) = file
        .write_all(data)
        .and_then(|_| std::fs::rename(&tmp, path))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

/// Recursively copy a directory. Symlinks are recreated as symlinks.
pub fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    let reading = || format!("reading {}", src.display());
    for entry in std::fs::read_dir(src).with_context(reading)? {
        let entry = entry.with_context(reading)?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let copying = || format!("copying {} to {}", from.display(), to.display());
        let ft = entry.file_type().with_context(copying)?;
        if ft.is_symlink() {
            let target = std::fs::read_link(&from).with_context(copying)?;
            std::os::unix::fs::symlink(target, &to).with_context(copying)?;
        } else if ft.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).with_context(copying)?;
        }
    }
    Ok(())
}

/// Is `path` a symlink (without following it)?
/// Ignored Git data can contain the only copy of local commits, including
/// in a nested repository or a worktree with a .git file.
pub(crate) fn contains_git(path: &Path) -> anyhow::Result<bool> {
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        if entry?.file_name() == ".git" {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Resolve a symlink target to an absolute, normalized path without requiring it to exist.
pub fn link_target_abs(link: &Path) -> Option<std::path::PathBuf> {
    let target = std::fs::read_link(link).ok()?;
    let abs = if target.is_absolute() {
        target
    } else {
        link.parent()?.join(target)
    };
    Some(normalize(&abs))
}

/// Lexically normalize `.` and `..` components.
pub fn normalize(p: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Names that never count as skills or as content.
pub fn is_ignored_name(name: &str) -> bool {
    matches!(name, ".git" | "__pycache__" | ".DS_Store") || name.ends_with(".pyc")
}

/// Directory-name validation for skill keys: one path segment, no hidden names.
pub fn valid_skill_key(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && name != ".."
}

/// Whether a Tag or preset store entry name is a document. Hidden names
/// (editor swap files, `.DS_Store`, atomic-write temporaries) and names without
/// a `.toml` extension (`work.toml~`, `README`) are not, and are left alone.
pub(crate) fn is_store_document_name(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let name = name.as_bytes();
    !name.starts_with(b".") && name.ends_with(b".toml")
}

/// Refuse to publish `destination` when a file that store readers ignore (for
/// example `Work.TOML` or `.work.toml`) in `physical`, the store's current
/// entries, already holds the same name once case and Unicode normalization
/// are disregarded: case-insensitive filesystems resolve one to the other.
pub(crate) fn reject_ignored_occupant(
    physical: &[std::path::PathBuf],
    sources: &std::collections::BTreeSet<std::path::PathBuf>,
    destination: &Path,
    kind: &str,
) -> Result<()> {
    let key = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(crate::group_filename::collision_key)
    };
    let wanted = key(destination);
    if let Some(occupant) = physical.iter().find(|path| {
        !sources.contains(*path)
            && !path.file_name().is_some_and(is_store_document_name)
            && key(path) == wanted
    }) {
        anyhow::bail!(
            "cannot write {kind} file {}: {} already uses that name (ignoring case), and Skills Manager does not read it as a {kind}; rename or remove {}, then retry",
            destination.display(),
            occupant.display(),
            occupant.display()
        );
    }
    Ok(())
}

/// Whether a `repos/` entry name is a repository metadata document: a store
/// document name, or the hidden `.root.toml` for standalone remote skills.
/// Every reader of `repos/` uses this, so they agree on what they ignore.
pub(crate) fn is_repository_document_name(name: &std::ffi::OsStr) -> bool {
    is_store_document_name(name) || name == ".root.toml"
}

/// Reject debris left by an interrupted metadata file-set transaction.
pub(crate) fn reject_interrupted_transaction(
    path: &Path,
    file_type: &std::fs::FileType,
) -> Result<()> {
    if file_type.is_dir()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".file-set-"))
    {
        anyhow::bail!(
            "an interrupted metadata transaction left {}; it holds original-N (pre-change files) and stage-N/claimed-N entries; restore what you need (originals are also in .skills-meta/backups when a migration was running), then remove the directory",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod display_tests {
    use super::display_safe;
    use std::borrow::Cow;

    #[test]
    fn display_safe_borrows_clean_text() {
        let text = "clean 文本\nwith\ttabs";
        assert!(matches!(display_safe(text), Cow::Borrowed(value) if value == text));
    }

    #[test]
    fn display_safe_replaces_terminal_controls() {
        assert_eq!(display_safe("a\x1b\x07\u{7f}\u{80}\u{9f}z"), "a�����z");
    }
}
