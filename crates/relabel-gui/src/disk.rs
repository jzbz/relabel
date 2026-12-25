//! Reading a label from disk and writing one back, with std alone.
//!
//! Every message leaves the file's name out: the caller knows which file it
//! asked for and puts the name in front, as the file name only, never the whole
//! path.
//!
//! # A save replaces the file whole or not at all
//!
//! The label is written to a new file beside the old one and renamed onto it, so
//! a full disk, a refused write or a crash part-way leaves the old file exactly
//! as it was. What the rename costs: the file is a new one, so a hard link to
//! the old one keeps the old text, and extended attributes and ACLs are not
//! carried across - only the permission bits are. The folder is not synced, so a
//! power cut just after a save can bring back the file as it was before it.

use relabel_render::Label;
use relabel_render::document::LoadError;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Far past any label: the reference label is under a kilobyte, and one carrying
/// a full-length image as base64 is a few hundred. The same cap relabel-cli puts
/// on a CSV, and the one the preview puts on a buffer.
pub const MAX_LABEL_BYTES: u64 = 64 << 20;

/// What a UTF-8 byte order mark looks like. Some Windows editors write one, and
/// JSON does not allow it.
const BOM: &[u8] = b"\xef\xbb\xbf";

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("it does not exist")]
    Missing,
    #[error("it is not a regular file")]
    NotAFile,
    /// The length in bytes; said in megabytes, to the nearest.
    #[error("it is {} MB, far larger than any label", (.0 + 500_000) / 1_000_000)]
    TooLarge(u64),
    #[error("it is empty")]
    Empty,
    #[error("it is not UTF-8 text")]
    NotUtf8,
    #[error(transparent)]
    Label(#[from] LoadError),
    #[error(transparent)]
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> ReadError {
        match e.kind() {
            io::ErrorKind::NotFound => ReadError::Missing,
            _ => ReadError::Io(e),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    /// Refused rather than replaced: the rename would succeed in a folder the
    /// operator can write to, and replace a file they had marked not to be, or
    /// one they could not have written.
    #[error("it is read-only; Save as saves a copy")]
    ReadOnly,
    #[error("it is a link that points nowhere")]
    DanglingLink,
    #[error("it is not a regular file")]
    NotAFile,
    /// Serialised output exceeds [`MAX_LABEL_BYTES`], which `read_label` would
    /// refuse to load back; nothing was written.
    #[error("it is {} MB, far larger than any label", (.0 + 500_000) / 1_000_000)]
    TooLarge(u64),
    /// The label itself would not load back; nothing was written.
    #[error(transparent)]
    Label(#[from] LoadError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Read a label: at most [`MAX_LABEL_BYTES`], one leading byte order mark
/// dropped, UTF-8 required.
pub fn read_label(path: &Path) -> Result<Label, ReadError> {
    let file = open_nonblocking(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ReadError::NotAFile);
    }
    let len = meta.len();
    if len > MAX_LABEL_BYTES {
        return Err(ReadError::TooLarge(len));
    }
    // Capped as it is read as well: a file can grow between the two calls.
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(MAX_LABEL_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LABEL_BYTES {
        return Err(ReadError::TooLarge(bytes.len() as u64));
    }
    let body = bytes.strip_prefix(BOM).unwrap_or(&bytes);
    if body.trim_ascii().is_empty() {
        return Err(ReadError::Empty);
    }
    let text = std::str::from_utf8(body).map_err(|_| ReadError::NotUtf8)?;
    Ok(Label::from_json(text)?)
}

/// Open `path` without blocking on a FIFO so the GUI thread cannot wedge when
/// given a named pipe; regular files ignore `O_NONBLOCK`.
fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
        )
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK (0o4000) on Linux.
        opts.custom_flags(0o4000);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK (0x0004) on macOS.
        opts.custom_flags(0x0004);
    }
    opts.open(path)
}

/// Write a label to `path`, or nothing at all: a label that would not load back
/// is refused before a byte is written.
pub fn save(path: &Path, label: &Label) -> Result<(), SaveError> {
    let Some(text) = label.to_json_capped(MAX_LABEL_BYTES as usize)? else {
        return Err(SaveError::TooLarge(MAX_LABEL_BYTES + 1));
    };
    write_atomic(path, text.as_bytes())
}

/// Replace `target` with `bytes`, whole, or leave it as it was.
///
/// Written to `NAME.part` beside the target and renamed onto it: rename(2) on
/// Unix, and MoveFileExW with MOVEFILE_REPLACE_EXISTING on Windows (std 1.98.1
/// sys/fs/windows.rs:1321-1390), each of which replaces the target in one step.
/// A symbolic link is followed, so the link stays a link and the file it points
/// at is the one replaced. A `.part` file already there is stepped round, never
/// removed: it may be another program's, or the only copy of an earlier save.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), SaveError> {
    write_atomic_with_sync(target, bytes, File::sync_all)
}

/// Errors from `File::sync_all` that mean the underlying filesystem does not
/// support full sync (e.g. macOS `F_FULLFSYNC` on SMB/FAT/exFAT returning
/// `ENOTSUP` or `EINVAL`), rather than a real writeback failure such as `EIO`,
/// `ENOSPC`, or `EDQUOT`.
fn sync_error_ignorable(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    )
}

fn write_atomic_with_sync(
    target: &Path,
    bytes: &[u8],
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> Result<(), SaveError> {
    let target = followed(target)?;
    let existing = match fs::metadata(&target) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(SaveError::NotAFile);
    }
    if existing
        .as_ref()
        .is_some_and(|m| m.permissions().readonly())
    {
        return Err(SaveError::ReadOnly);
    }
    // The mode bits above say whether anyone may write the file, not whether this
    // operator may: in a folder shared with a group, a colleague's label left at
    // 0644 can be renamed over although no editor could have written it. Opening
    // it for writing, without truncating, puts that question to the system. On
    // Unix `O_NONBLOCK | O_NOFOLLOW` prevents blocking or symlink redirection if
    // the target is swapped between `followed` and the probe.
    if existing.is_some() {
        match open_write_probe(&target) {
            Ok(probe) => {
                if !probe.metadata()?.is_file() {
                    return Err(SaveError::NotAFile);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(SaveError::ReadOnly);
            }
            Err(e) => {
                if fs::symlink_metadata(&target).is_ok_and(|m| !m.is_file()) {
                    return Err(SaveError::NotAFile);
                }
                let _ = e;
            }
        }
    }
    let path = staging_name(&target);
    let file = open_staging(&path, existing.is_some())?;
    let staged = Unfinished { path, kept: false };
    // Declared after `staged`, so on every way out, a panic included, the file is
    // closed before its name is removed.
    let mut file = file;
    file.write_all(bytes)?;
    // On macOS `sync_all` is F_FULLFSYNC, which returns ENOTSUP/EINVAL on SMB,
    // FAT and exFAT volumes; ignore only unsupported-sync errors and propagate
    // real writeback failures (EIO, ENOSPC, EDQUOT) before renaming over the
    // existing label.
    if let Err(err) = sync(&file)
        && !sync_error_ignorable(&err)
    {
        return Err(err.into());
    }
    if let Some(m) = &existing {
        // So a label kept at 0640 stays 0640: the new file was made with the
        // process's default mode.
        file.set_permissions(m.permissions())?;
    }
    drop(file);
    fs::rename(&staged.path, &target)?;
    staged.keep();
    Ok(())
}

/// Open an existing target for a write-permission probe without truncating,
/// blocking on a swapped FIFO, or following a swapped symlink.
fn open_write_probe(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK (0o4000) | O_NOFOLLOW (0o400000).
        opts.custom_flags(0o4000 | 0o400000);
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK (0o4000) | O_NOFOLLOW (0o100000 on ARM/AArch64).
        opts.custom_flags(0o4000 | 0o100000);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK (0x0004) | O_NOFOLLOW (0x0100).
        opts.custom_flags(0x0004 | 0x0100);
    }
    opts.open(path)
}

fn open_staging(path: &Path, private: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    opts.open(path)
}

/// The file a save replaces: `target` itself, or what it links to.
fn followed(target: &Path) -> Result<PathBuf, SaveError> {
    match fs::symlink_metadata(target) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(target).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                SaveError::DanglingLink
            } else {
                SaveError::Io(e)
            }
        }),
        _ => Ok(target.to_path_buf()),
    }
}

/// `a.relabel.part`, or `a.relabel (1).part` and on past any already taken.
///
/// Appended rather than substituted, so the staging file cannot take the name of
/// another of the operator's files. Taken means anything at the name, a dangling
/// link included. After 999 the plain name comes back, and `create_new` refuses
/// it: the save fails rather than touching a file it did not make.
fn staging_name(target: &Path) -> PathBuf {
    // An OsString, not a String: a name that is not UTF-8 is still a name.
    let beside = |suffix: &str| {
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        target.with_file_name(name)
    };
    let taken = |p: &Path| fs::symlink_metadata(p).is_ok();
    let first = beside(".part");
    if !taken(&first) {
        return first;
    }
    (1..1000)
        .map(|n| beside(&format!(" ({n}).part")))
        .find(|p| !taken(p))
        .unwrap_or(first)
}

/// A staging file this save made, removed when dropped unless the save kept it.
///
/// Every way out of [`write_atomic`] passes through the drop: an error from any
/// step, one added later included, and a panic unwinding. Only a process that
/// ends without unwinding leaves the file behind, and the next save steps round
/// it.
struct Unfinished {
    path: PathBuf,
    kept: bool,
}

impl Unfinished {
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.kept {
            // Best effort: the error on its way back is the one that matters.
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("relabel-disk-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_atomic_propagates_sync_writeback_errors_without_overwriting() {
        let dir = scratch_dir("sync-err");
        let target = dir.join("label.relabel");
        fs::write(&target, b"original").unwrap();

        for kind in [io::ErrorKind::Other, io::ErrorKind::StorageFull] {
            let err = write_atomic_with_sync(&target, b"replacement", |_| {
                Err(io::Error::new(kind, "writeback failed"))
            });
            assert!(matches!(err, Err(SaveError::Io(_))), "{kind:?}: {err:?}");
            assert_eq!(
                fs::read(&target).unwrap(),
                b"original",
                "target must stay intact on {kind:?}"
            );
            assert!(
                !dir.join("label.relabel.part").exists(),
                "staging file must be cleaned up on {kind:?}"
            );
        }

        for kind in [io::ErrorKind::Unsupported, io::ErrorKind::InvalidInput] {
            write_atomic_with_sync(&target, b"updated", |_| {
                Err(io::Error::new(kind, "sync unsupported"))
            })
            .expect("unsupported sync error must be ignored");
            assert_eq!(fs::read(&target).unwrap(), b"updated");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_stages_existing_file_privately_before_sync() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("stage-mode");
        let target = dir.join("secret.relabel");
        fs::write(&target, b"original").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();

        let mut observed_mode = None;
        write_atomic_with_sync(&target, b"updated", |f| {
            observed_mode = Some(f.metadata()?.permissions().mode() & 0o777);
            Ok(())
        })
        .unwrap();

        assert_eq!(
            observed_mode,
            Some(0o600),
            "staging file must be 0600 during write/sync when overwriting an existing file"
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let shared = dir.join("shared.relabel");
        fs::write(&shared, b"original").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&shared, b"updated").unwrap();
        assert_eq!(
            fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o640,
            "final permissions must still match the overwritten file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn read_label_rejects_fifo_and_device_without_blocking() {
        assert!(matches!(
            read_label(Path::new("/dev/zero")),
            Err(ReadError::NotAFile)
        ));
        let dir = scratch_dir("fifo-read");
        let fifo = dir.join("pipe.relabel");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo available on unix");
        assert!(status.success());
        assert!(matches!(read_label(&fifo), Err(ReadError::NotAFile)));
        assert!(matches!(read_label(&dir), Err(ReadError::NotAFile)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refuses_label_exceeding_max_label_bytes() {
        let dir = scratch_dir("oversized-save");
        let target = dir.join("huge.relabel");
        let mut label = Label::new(320, 96, relabel_render::target::Dpmm::DPI_203);
        label.meta.title = "x".repeat((MAX_LABEL_BYTES as usize) + 1);
        let err = save(&target, &label).unwrap_err();
        assert!(matches!(err, SaveError::TooLarge(_)), "{err:?}");
        assert!(!target.exists(), "nothing should be written on TooLarge");
        let _ = fs::remove_dir_all(&dir);
    }
}
