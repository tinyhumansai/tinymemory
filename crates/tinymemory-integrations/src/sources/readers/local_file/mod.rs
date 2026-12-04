//! One local file, read whole and size-capped.
//!
//! The folder and file readers share this: both resolve a configured path
//! against the workspace, both refuse files over
//! [`FOLDER_FILE_SIZE_CAP_BYTES`], and both hand the raw bytes on so a host
//! converter can handle formats that are not UTF-8 text (PDF, DOCX).
//!
//! `read_beneath` opens a file relative to a root without following a
//! symbolic link at the root or at any component below it: on Unix each
//! component is opened through the directory handle above it, so a path that is
//! replaced after it was listed cannot redirect the read. The canonicalising
//! containment guard the conversation reader applies, [`ensure_within_base`],
//! lives here too.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::documents::RawDocument;
use chrono::{DateTime, Utc};

use crate::sources::FOLDER_FILE_SIZE_CAP_BYTES;
use crate::sources::error::{Error, Result};

/// A file read from disk, before any conversion.
#[derive(Debug, Clone)]
pub struct LocalFile {
    /// The canonical absolute path the bytes were read from.
    pub path: PathBuf,
    /// The id the reader listed it under (folder-relative, slash-separated,
    /// or the file name for a single-file source).
    pub id: String,
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// Last modification time, when the filesystem reports one.
    pub modified: Option<DateTime<Utc>>,
}

impl LocalFile {
    /// The file as a [`RawDocument`] for conversion: the bytes, named by the
    /// listed id so format and language detection see the extension.
    #[must_use]
    pub fn to_raw_document(&self) -> RawDocument {
        RawDocument::new(self.bytes.clone()).with_filename(self.id.clone())
    }

    /// The body decoded as UTF-8.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] with [`std::io::ErrorKind::InvalidData`] when the file
    /// is not valid UTF-8; it is reported, never lossily decoded.
    pub fn text(&self) -> Result<String> {
        String::from_utf8(self.bytes.clone()).map_err(|error| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("stream did not contain valid UTF-8: {error}"),
            ))
        })
    }
}

/// Resolve a configured path against the workspace.
///
/// An absolute path is taken verbatim. A **relative** path is anchored on the
/// workspace instead of the process working directory, which is whatever
/// directory the host happened to start in (for the desktop app, its build
/// directory — tinyhumansai/openhuman#5830).
pub(crate) fn resolve_base(base_path: &str, workspace: &Path) -> PathBuf {
    let configured = Path::new(base_path);
    if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        workspace.join(configured)
    }
}

/// Canonicalize `target` and ensure it stays within canonicalized `base`.
///
/// This is the shared path-traversal guard for local readers. Both paths must
/// exist (they are passed through [`std::fs::canonicalize`], which resolves
/// symlinks and `..` segments). If the resolved target escapes the base
/// directory, the guard refuses it.
///
/// # Errors
///
/// [`Error::PathEscape`] carrying `"path traversal denied"` when the target
/// escapes, [`Error::Io`] when either path cannot be canonicalised.
pub fn ensure_within_base(base: &Path, target: &Path) -> Result<PathBuf> {
    let canonical_base = std::fs::canonicalize(base)?;
    let canonical_target = std::fs::canonicalize(target)?;
    if !canonical_target.starts_with(&canonical_base) {
        return Err(Error::PathEscape("path traversal denied".to_string()));
    }
    Ok(canonical_target)
}

/// The modification time of `metadata`, as a UTC instant.
pub(crate) fn modified_at(metadata: &std::fs::Metadata) -> Option<DateTime<Utc>> {
    metadata.modified().ok().map(DateTime::<Utc>::from)
}

/// Read `canonical` (already containment-checked by the caller) whole,
/// refusing it when it is over the size cap.
pub(crate) fn read_capped(canonical: PathBuf, id: String) -> Result<LocalFile> {
    let metadata = std::fs::metadata(&canonical)?;
    if metadata.len() > FOLDER_FILE_SIZE_CAP_BYTES {
        return Err(Error::TooLarge(format!(
            "file exceeds {FOLDER_FILE_SIZE_CAP_BYTES}-byte limit: {}",
            canonical.display()
        )));
    }
    let bytes = std::fs::read(&canonical)?;
    Ok(LocalFile {
        modified: modified_at(&metadata),
        path: canonical,
        id,
        bytes,
    })
}

/// The error for a path that is, or passes through, a symbolic link.
pub(crate) fn symlink_refused(path: &Path) -> Error {
    Error::PathEscape(format!("symbolic link refused: {}", path.display()))
}

/// Refuse `path` when it is itself a symbolic link.
///
/// A missing path passes; the caller reports it in its own terms.
pub(crate) fn refuse_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(symlink_refused(path)),
        _ => Ok(()),
    }
}

/// Read `relative` under `root` whole, refusing it when it is over the size
/// cap, when it is not a regular file, or when the root or any component of
/// `relative` is a symbolic link.
///
/// The returned [`LocalFile::path`] is the canonical root joined with
/// `relative`: the file that was actually read.
pub(crate) fn read_beneath(root: &Path, relative: &Path, id: String) -> Result<LocalFile> {
    let components = normal_components(relative)?;
    let shown = root.join(relative);
    let Some((last, parents)) = components.split_last() else {
        return Err(Error::Invalid(format!(
            "not a file path: {}",
            relative.display()
        )));
    };
    let (file, real_root) = open::open_beneath(root, parents, last, &shown)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::Invalid(format!(
            "not a regular file: {}",
            shown.display()
        )));
    }
    let too_large = || {
        Error::TooLarge(format!(
            "file exceeds {FOLDER_FILE_SIZE_CAP_BYTES}-byte limit: {}",
            shown.display()
        ))
    };
    if metadata.len() > FOLDER_FILE_SIZE_CAP_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(FOLDER_FILE_SIZE_CAP_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > FOLDER_FILE_SIZE_CAP_BYTES {
        return Err(too_large());
    }
    let path = components
        .iter()
        .fold(real_root, |path, component| path.join(component));
    Ok(LocalFile {
        modified: modified_at(&metadata),
        path,
        id,
        bytes,
    })
}

/// The plain names in `relative`; a root, prefix or `..` is a path escape.
fn normal_components(relative: &Path) -> Result<Vec<&OsStr>> {
    let mut names = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => names.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::PathEscape("path traversal denied".to_string()));
            }
        }
    }
    Ok(names)
}

#[cfg(unix)]
mod open {
    use super::*;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::os::fd::{AsFd, OwnedFd};

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const REGULAR: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::NOCTTY)
        .union(OFlags::CLOEXEC);

    /// Open the root as a directory handle, then each component through the
    /// handle above it, never following a symbolic link.
    pub(super) fn open_beneath(
        root: &Path,
        parents: &[&OsStr],
        last: &OsStr,
        shown: &Path,
    ) -> Result<(File, PathBuf)> {
        let mut dir = rustix::fs::open(root, DIRECTORY, Mode::empty()).map_err(|errno| {
            refusal(errno, shown, || {
                std::fs::symlink_metadata(root)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
            })
        })?;
        let real_root = std::fs::canonicalize(root)?;
        let opened = rustix::fs::fstat(&dir).map_err(std::io::Error::from)?;
        let real = rustix::fs::stat(&real_root).map_err(std::io::Error::from)?;
        if (opened.st_dev, opened.st_ino) != (real.st_dev, real.st_ino) {
            return Err(symlink_refused(root));
        }
        for name in parents {
            dir = open_at(&dir, name, DIRECTORY, shown)?;
        }
        let file = open_at(&dir, last, REGULAR, shown)?;
        Ok((File::from(file), real_root))
    }

    fn open_at(dir: &OwnedFd, name: &OsStr, flags: OFlags, shown: &Path) -> Result<OwnedFd> {
        rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|errno| {
            refusal(errno, shown, || {
                rustix::fs::statat(dir.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink)
            })
        })
    }

    fn refusal(errno: Errno, shown: &Path, is_symlink: impl FnOnce() -> bool) -> Error {
        if is_symlink() {
            symlink_refused(shown)
        } else if errno == Errno::NOENT {
            Error::NotFound(format!("file not found: {}", shown.display()))
        } else {
            Error::Io(errno.into())
        }
    }
}

#[cfg(not(unix))]
mod open {
    use super::*;

    /// Refuse a symbolic link (or other name-surrogate reparse point) at the
    /// root or at any component, then open the file.
    pub(super) fn open_beneath(
        root: &Path,
        parents: &[&OsStr],
        last: &OsStr,
        shown: &Path,
    ) -> Result<(File, PathBuf)> {
        let mut path = root.to_path_buf();
        check(&path, shown)?;
        for name in parents.iter().copied().chain([last]) {
            path.push(name);
            check(&path, shown)?;
        }
        let real_root = std::fs::canonicalize(root)?;
        Ok((File::open(&path)?, real_root))
    }

    fn check(path: &Path, shown: &Path) -> Result<()> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => Err(symlink_refused(shown)),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(Error::NotFound(
                format!("file not found: {}", shown.display()),
            )),
            Err(error) => Err(Error::Io(error)),
        }
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
