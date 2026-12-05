//! The I/O seam under the WAL.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "OsWalFile is the OS side of the WalFile seam"
)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The one file the WAL lives in, and the directory that holds it.
///
/// The WAL does all its I/O through this trait so tests can substitute
/// `SimDisk` (feature `testing`), which simulates power loss.
///
/// Contract:
///
/// 1. **Created on open.** An implementation opens the file, creating it
///    empty if it does not exist.
/// 2. **Append only.** [`append`](Self::append) writes at the end of the
///    file. The bytes are readable at once but not durable.
/// 3. **Sync.** Once [`sync`](Self::sync) returns `Ok`, every byte appended
///    and every truncation so far survives power loss, provided the file's
///    directory entry does.
/// 4. **Directory sync.** Once [`sync_dir`](Self::sync_dir) returns `Ok`,
///    the file's directory entry survives power loss. Until then a newly
///    created file may vanish.
/// 5. **Atomic replace.** Once [`replace`](Self::replace) returns `Ok`,
///    the file holds exactly the new bytes, durably, and appends go after
///    them. If it fails or the power is lost partway, the file holds
///    either its old contents (as rule 3 leaves them) or the new ones,
///    never a mix.
/// 6. **No retries.** After any error, the state on disk is unknown.
///
/// # Errors
///
/// Every method returns the [`io::Error`] the medium reports, after which
/// rule 6 holds.
pub trait WalFile: Send {
    /// The whole file.
    ///
    /// # Errors
    ///
    /// See [the trait's](WalFile#errors).
    fn read_all(&mut self) -> io::Result<Vec<u8>>;

    /// Append `bytes` at the end of the file.
    ///
    /// # Errors
    ///
    /// See [the trait's](WalFile#errors).
    fn append(&mut self, bytes: &[u8]) -> io::Result<()>;

    /// Make every append and truncation so far durable.
    ///
    /// # Errors
    ///
    /// See [the trait's](WalFile#errors).
    fn sync(&mut self) -> io::Result<()>;

    /// Cut the file to `len` bytes.
    ///
    /// # Errors
    ///
    /// See [the trait's](WalFile#errors).
    fn truncate(&mut self, len: u64) -> io::Result<()>;

    /// Make the file's directory entry durable.
    ///
    /// # Errors
    ///
    /// See [the trait's](WalFile#errors).
    fn sync_dir(&mut self) -> io::Result<()>;

    /// Replace the whole file with `bytes`.
    ///
    /// # Errors
    ///
    /// See [the trait's](WalFile#errors).
    fn replace(&mut self, bytes: &[u8]) -> io::Result<()>;
}

/// The WAL file `wal` in a directory on the real filesystem, locked so
/// only one Node at a time appends to it.
pub struct OsWalFile {
    file: File,
    dir: PathBuf,
}

impl OsWalFile {
    /// Open `dir/wal`, creating the file and, if needed, `dir` itself (but
    /// not `dir`'s parents). The lock that keeps other Nodes out is released
    /// when this is dropped.
    ///
    /// # Errors
    ///
    /// - [`io::ErrorKind::WouldBlock`] if another Node, in this process or
    ///   another, has it open: two writers would give out the same Commit
    ///   Timestamps.
    /// - Any other [`io::Error`] creating, opening or syncing `dir` or the
    ///   file.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        if !dir.exists() {
            fs::create_dir(&dir)?;
        }
        // Make the directory's own entry durable. Done on every open, not
        // only after creating it: an earlier run may have created it and
        // crashed before this sync.
        if let Some(parent) = dir.parent() {
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            sync_dir(parent)?;
        }
        let file = open_locked(&dir.join("wal"))?;
        Ok(Self { file, dir })
    }
}

/// Open the file at `path` for reading and appending, creating it if
/// needed, and lock it.
fn open_locked(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)?;
    file.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("{} is already open in another Node", path.display()),
        ),
        fs::TryLockError::Error(e) => e,
    })?;
    Ok(file)
}

impl WalFile for OsWalFile {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }

    fn sync(&mut self) -> io::Result<()> {
        // `F_FULLFSYNC` on Apple platforms, where plain `fsync` does not
        // flush the disk's cache (ADR 0004).
        self.file.sync_all()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        sync_dir(&self.dir)
    }

    /// Write `bytes` to `wal.new`, sync it, rename it over `wal` and sync
    /// the directory. The new file is locked before the rename, so no other
    /// Node can open the WAL between the rename and this handle moving to it.
    fn replace(&mut self, bytes: &[u8]) -> io::Result<()> {
        let new = self.dir.join("wal.new");
        let mut file = open_locked(&new)?;
        // Left over from a crash during an earlier replace.
        file.set_len(0)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&new, self.dir.join("wal"))?;
        sync_dir(&self.dir)?;
        self.file = file;
        Ok(())
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Windows cannot open a directory as a file; NTFS journals directory
/// entries itself.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::wal::conformance;

    #[test]
    fn passes_conformance_suite() {
        let root = std::env::temp_dir().join(format!("psdb-wal-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let next = Cell::new(0);
        conformance::run_all(|| {
            let dir = root.join(next.get().to_string());
            next.set(next.get() + 1);
            move || OsWalFile::open(&dir).unwrap()
        });
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn replace_keeps_the_wal_locked_and_overwrites_a_leftover_new_file() {
        let dir = std::env::temp_dir().join(format!("psdb-wal-replace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("wal.new"), b"left by a crash").unwrap();
        let mut file = OsWalFile::open(&dir).unwrap();
        file.replace(b"ab").unwrap();
        assert_eq!(fs::read(dir.join("wal")).unwrap(), b"ab");
        assert!(!dir.join("wal.new").exists());
        assert_eq!(
            OsWalFile::open(&dir).err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        drop(file);
        fs::remove_dir_all(&dir).unwrap();
    }
}
