//! `flock` lock files and the holder record they carry (part of the
//! `ProfileLock` seam, spec "Platform seams").
//!
//! A [`LockFile`] is an exclusive `flock` (`std::fs::File::try_lock`), which
//! the kernel drops when the process dies, so it never goes stale. The state
//! directory's lock is one; the vault folder's flock is part of
//! [`super::VaultLock`]. The file's content is only a [`Holder`] record, so
//! a refused engine can say who has the lock: it plays no part in the
//! locking itself.

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// An exclusive advisory lock (`flock`) on a lock file, held until dropped.
#[derive(Debug)]
pub struct LockFile {
    _file: File,
    pub path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("{0} is locked by another lsync process")]
    Busy(PathBuf),
    #[error("cannot lock {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Who holds a lock: written into the lock file by the process that took it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub pid: u32,
    #[serde(default)]
    pub uid: Option<u32>,
    /// Process name (`/proc/self/cmdline` where there is one: the package
    /// name for the Android app, `lsync` for the CLI).
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub host: String,
    /// The holder's state directory (which profile). Only in the state
    /// folder's record, never in the vault's (see `for_vault`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_dir: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub since_ms: i64,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

impl Holder {
    /// This process, for an engine with this state directory.
    pub fn current(state_dir: &Path) -> Holder {
        Holder {
            pid: std::process::id(),
            uid: super::current_uid(),
            process: super::process_name(),
            host: super::hostname(),
            state_dir: state_dir.display().to_string(),
            since_ms: crate::vaultfs::now_ms(),
        }
    }
}

impl Holder {
    /// The record kept in the vault folder: enough to name the process
    /// (name, pid, uid, and the host, without which a pid on a shared
    /// network folder means nothing), but no local paths or times. Other
    /// tools may replicate the vault's dot-files to other machines.
    pub fn for_vault(&self) -> Holder {
        Holder {
            state_dir: String::new(),
            since_ms: 0,
            ..self.clone()
        }
    }
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = if self.process.is_empty() {
            "a process"
        } else {
            &self.process
        };
        write!(f, "{name} (pid {}", self.pid)?;
        if let Some(uid) = self.uid {
            write!(f, ", uid {uid}")?;
        }
        if !self.host.is_empty() && self.host != super::hostname() {
            write!(f, ", on {}", self.host)?;
        }
        write!(f, ")")?;
        if !self.state_dir.is_empty() {
            write!(f, " with state folder {}", self.state_dir)?;
        }
        Ok(())
    }
}

/// The holder record in a lock file, if it has a readable one.
pub fn read_holder(path: &Path) -> Option<Holder> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// `flock` needs a writable descriptor here (Linux emulates it with `fcntl`
/// locks on NFS, which refuse a write lock on a read-only descriptor).
fn wants_write_access(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::EBADF)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// Windows: a lock on a marker byte past the end of the file, not on the
/// whole file, so the holder record stays readable while the lock is held
/// (`windows::try_lock_marker`).
#[cfg(windows)]
fn try_lock(file: &File) -> Result<(), Option<io::Error>> {
    super::windows::try_lock_marker(file)
}

#[cfg(not(windows))]
fn try_lock(file: &File) -> Result<(), Option<io::Error>> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(fs::TryLockError::WouldBlock) => Err(None),
        Err(fs::TryLockError::Error(e)) => Err(Some(e)),
    }
}

impl LockFile {
    /// Take the lock without waiting. An existing lock file is opened
    /// read-only, so a refused attempt never writes to it (no change event
    /// for the holder's watcher, no write on shared storage).
    ///
    /// The lock counts only if the path still names the locked file
    /// afterwards: a lock file removed or replaced between open and lock (a
    /// temp cleaner, a sync tool renaming a copy in) is opened again.
    pub fn try_acquire(path: &Path) -> Result<LockFile, LockError> {
        for _ in 0..3 {
            let l = Self::try_acquire_once(path)?;
            if l.is_current() {
                return Ok(l);
            }
        }
        Err(LockError::Io {
            path: path.to_path_buf(),
            source: io::Error::other("the lock file keeps being replaced"),
        })
    }

    /// Whether the lock path still names the file this lock holds. A lock
    /// whose file was removed or replaced no longer stops anyone: the next
    /// engine creates a new file and locks that. `true` where the platform
    /// has no file identity.
    pub fn is_current(&self) -> bool {
        let held = super::open_file_id(&self._file);
        let named = fs::metadata(&self.path).is_ok();
        match (held, named) {
            (Some(h), true) => super::path_file_id_followed(&self.path) == Some(h),
            (Some(_), false) => false,
            (None, _) => true,
        }
    }

    fn try_acquire_once(path: &Path) -> Result<LockFile, LockError> {
        let io_err = |source| LockError::Io {
            path: path.to_path_buf(),
            source,
        };
        let busy = || LockError::Busy(path.to_path_buf());
        let open_rw = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
        };
        let (file, writable) = match File::open(path) {
            Ok(f) => (f, false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir).map_err(io_err)?;
                }
                (open_rw().map_err(io_err)?, true)
            }
            Err(e) => return Err(io_err(e)),
        };
        let file = match try_lock(&file) {
            Ok(()) => file,
            Err(None) => return Err(busy()),
            Err(Some(e)) if !writable && wants_write_access(&e) => {
                let file = open_rw().map_err(io_err)?;
                match try_lock(&file) {
                    Ok(()) => file,
                    Err(None) => return Err(busy()),
                    Err(Some(e)) => return Err(io_err(e)),
                }
            }
            Err(Some(e)) => return Err(io_err(e)),
        };
        Ok(LockFile {
            _file: file,
            path: path.to_path_buf(),
        })
    }

    /// As [`LockFile::try_acquire`], for a lock file in a folder another
    /// user may have prepared (root's lock beside a config): a symlink at
    /// `path` is refused, never followed (a dangling one would otherwise
    /// make the open create its target), only a regular file is locked, and
    /// a missing one is created with `O_EXCL`, mode 0600, never through
    /// anything already there. The parent folder must exist.
    #[cfg(unix)]
    pub fn try_acquire_no_follow(path: &Path) -> Result<LockFile, LockError> {
        for _ in 0..3 {
            let l = Self::try_acquire_no_follow_once(path)?;
            if l.is_current() {
                return Ok(l);
            }
        }
        Err(LockError::Io {
            path: path.to_path_buf(),
            source: io::Error::other("the lock file keeps being replaced"),
        })
    }

    #[cfg(unix)]
    fn try_acquire_no_follow_once(path: &Path) -> Result<LockFile, LockError> {
        use std::os::unix::fs::OpenOptionsExt;
        let io_err = |source| LockError::Io {
            path: path.to_path_buf(),
            source,
        };
        // O_NONBLOCK: a FIFO under the name does not hang the open.
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let open_existing = |write: bool| {
            OpenOptions::new()
                .read(true)
                .write(write)
                .custom_flags(flags)
                .open(path)
        };
        let symlink = |e: &io::Error| e.raw_os_error() == Some(libc::ELOOP);
        let refuse_link = || io::Error::other("it is a symbolic link; a lock file is never followed through one");
        let mut opened = None;
        for _ in 0..3 {
            match open_existing(false) {
                Ok(f) => {
                    opened = Some((f, false));
                    break;
                }
                Err(e) if symlink(&e) => return Err(io_err(refuse_link())),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // O_CREAT|O_EXCL: fails on anything at the name, a
                    // dangling symlink included, so nothing else is created.
                    match OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(flags)
                        .open(path)
                    {
                        Ok(f) => {
                            opened = Some((f, true));
                            break;
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(io_err(e)),
                    }
                }
                Err(e) => return Err(io_err(e)),
            }
        }
        let Some((file, writable)) = opened else {
            return Err(io_err(io::Error::other("the lock file keeps appearing and going")));
        };
        if !file.metadata().map_err(io_err)?.file_type().is_file() {
            return Err(io_err(io::Error::other("it is not a regular file")));
        }
        let busy = || LockError::Busy(path.to_path_buf());
        let file = match try_lock(&file) {
            Ok(()) => file,
            Err(None) => return Err(busy()),
            Err(Some(e)) if !writable && wants_write_access(&e) => {
                let file = match open_existing(true) {
                    Ok(f) => f,
                    Err(e) if symlink(&e) => return Err(io_err(refuse_link())),
                    Err(e) => return Err(io_err(e)),
                };
                match try_lock(&file) {
                    Ok(()) => file,
                    Err(None) => return Err(busy()),
                    Err(Some(e)) => return Err(io_err(e)),
                }
            }
            Err(Some(e)) => return Err(io_err(e)),
        };
        Ok(LockFile {
            _file: file,
            path: path.to_path_buf(),
        })
    }

    /// Write the holder record (best effort; it only names the holder).
    pub fn record(&self, holder: &Holder) -> io::Result<()> {
        write_holder(&self.path, holder)
    }
}

/// Replace a holder record. Only the lock's holder calls this.
pub(crate) fn write_holder(path: &Path, holder: &Holder) -> io::Result<()> {
    let json = serde_json::to_vec(holder).map_err(io::Error::other)?;
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(path)?;
    f.write_all(&json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_lock_refuses_and_names_its_holder() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s/lsync.lock");
        let held = LockFile::try_acquire(&p).unwrap();
        let me = Holder::current(Path::new("/state/a"));
        held.record(&me).unwrap();
        assert!(matches!(LockFile::try_acquire(&p), Err(LockError::Busy(_))));
        assert_eq!(read_holder(&p), Some(me.clone()));
        let shown = me.to_string();
        assert!(shown.contains(&format!("pid {}", std::process::id())), "{shown}");
        assert!(shown.contains("/state/a"), "{shown}");
        drop(held);
        LockFile::try_acquire(&p).unwrap();
    }

    #[test]
    fn a_refused_attempt_leaves_the_file_alone() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lsync.lock");
        let held = LockFile::try_acquire(&p).unwrap();
        held.record(&Holder::current(d.path())).unwrap();
        let before = (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap());
        assert!(LockFile::try_acquire(&p).is_err());
        let after = (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap());
        assert_eq!(before, after);
    }

    /// A lock whose file was removed (macOS cleans `/tmp`) or replaced (a
    /// sync tool renamed a copy in) no longer counts, and a fresh
    /// acquisition locks the file the path names now. Windows cannot remove
    /// or replace an open file unless it was opened to allow that, which a
    /// lock file is (std opens with every share mode).
    #[test]
    fn a_removed_or_replaced_lock_file_is_noticed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lsync.lock");
        let held = LockFile::try_acquire(&p).unwrap();
        assert!(held.is_current());
        fs::remove_file(&p).unwrap();
        assert!(!held.is_current());
        let other = LockFile::try_acquire(&p).unwrap();
        assert!(other.is_current());
        drop(other);
        fs::write(d.path().join("copy"), b"").unwrap();
        fs::rename(d.path().join("copy"), &p).unwrap();
        assert!(!held.is_current());
    }

    /// A lock file someone else prepared: a symlink (dangling or not) is
    /// refused and its target neither created nor changed; a new lock file
    /// is 0600; a held lock is busy as with `try_acquire`.
    #[cfg(unix)]
    #[test]
    fn a_no_follow_lock_never_goes_through_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".lsync.toml.lock");
        let target = d.path().join("nologin");
        std::os::unix::fs::symlink(&target, &p).unwrap();
        let e = LockFile::try_acquire_no_follow(&p).unwrap_err().to_string();
        assert!(e.contains("symbolic link"), "{e}");
        assert!(!target.exists(), "a dangling link's target is not created");
        fs::write(&target, "root's").unwrap();
        assert!(LockFile::try_acquire_no_follow(&p).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "root's");
        fs::remove_file(&p).unwrap();
        fs::create_dir(&p).unwrap();
        assert!(LockFile::try_acquire_no_follow(&p).is_err(), "a folder");
        fs::remove_dir(&p).unwrap();

        let held = LockFile::try_acquire_no_follow(&p).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(matches!(LockFile::try_acquire_no_follow(&p), Err(LockError::Busy(_))));
        assert!(matches!(LockFile::try_acquire(&p), Err(LockError::Busy(_))));
        drop(held);
        LockFile::try_acquire_no_follow(&p).unwrap();
    }

    #[test]
    fn the_vault_record_has_no_paths_or_times() {
        let full = Holder::current(Path::new("/home/someone/.local/state/lsync/p"));
        let v = full.for_vault();
        let json = String::from_utf8(serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(!json.contains("state_dir") && !json.contains("since_ms"), "{json}");
        assert_eq!(
            (v.pid, v.uid, &v.process, &v.host),
            (full.pid, full.uid, &full.process, &full.host)
        );
    }

    #[test]
    fn an_unreadable_record_names_nobody() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lsync.lock");
        fs::write(&p, b"").unwrap();
        assert_eq!(read_holder(&p), None);
        fs::write(&p, b"{\"pid\":7}").unwrap();
        assert_eq!(read_holder(&p).map(|h| h.pid), Some(7));
    }
}
