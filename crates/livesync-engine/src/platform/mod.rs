//! Platform-specific seam implementations. This is the only module in the
//! engine where `cfg(target_os)` may appear (spec "Platform seams").
//!
//! The watcher uses the `notify` crate (inotify on Linux and Android, FSEvents
//! on macOS, ReadDirectoryChangesW on Windows). The profile lock is `flock`
//! through `std::fs::File::try_lock` for the state directory, and for the
//! vault folder `flock` plus a host lock (`vault_lock`), because flock fails
//! on Android's shared storage.

mod lock;
mod notify_watcher;
mod vault_lock;
#[cfg(windows)]
pub mod windows;

pub use lock::{read_holder, Holder, LockError, LockFile};
pub use vault_lock::{lock_vault, record_path, VaultLock, VaultLockError};

use crate::watcher::{WatchSender, Watcher};
use std::io;

/// Whether `EPERM` on a vault path means a privacy block the user can lift
/// (macOS TCC: Full Disk Access or a folder grant), rather than an ordinary
/// permission problem (`EACCES`).
pub const PRIVACY_EPERM: bool = cfg!(target_os = "macos");

/// Whether a `.NAME.icloud` beside a missing file means iCloud Drive evicted
/// it (macOS). Elsewhere such a stub is a stale copy and holds nothing back.
pub const ICLOUD_PLACEHOLDERS: bool = cfg!(target_os = "macos");

/// The platform's default local-change watcher.
pub fn default_watcher(tx: WatchSender) -> io::Result<Box<dyn Watcher>> {
    Ok(Box::new(notify_watcher::NotifyWatcher::new(tx)?))
}

/// The native change-notification API behind `default_watcher`, for reports.
pub fn watcher_backend() -> &'static str {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        "inotify"
    } else if cfg!(target_os = "macos") {
        "FSEvents"
    } else if cfg!(windows) {
        "ReadDirectoryChangesW"
    } else {
        "kqueue"
    }
}

/// A short platform name for the milestone's `node_info.platform`.
pub fn platform_name() -> &'static str {
    std::env::consts::OS
}

/// This process's user ID, where the platform has one.
pub fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        Some(unsafe { libc::getuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// A short name for this process, for lock holder records: the first word
/// of `/proc/self/cmdline` where there is one (the package name of an
/// Android app, which runs as `app_process`), else the executable's name.
pub fn process_name() -> String {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Ok(cmd) = std::fs::read("/proc/self/cmdline") {
            let first = cmd.split(|&b| b == 0).next().unwrap_or_default();
            let first = String::from_utf8_lossy(first);
            if let Some(name) = first.rsplit('/').next().filter(|n| !n.is_empty()) {
                return name.to_string();
            }
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// This machine's host name, for the default device name.
pub fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(system_hostname)
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "device".into())
}

#[cfg(unix)]
fn system_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes; gethostname writes at
    // most that many and the result is cut at the first NUL below.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

#[cfg(not(unix))]
fn system_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// Peak resident set size of this process in KiB, where the platform reports it.
pub fn peak_rss_kib() -> Option<u64> {
    #[cfg(unix)]
    {
        // SAFETY: getrusage fills the zeroed struct it is given.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
            return None;
        }
        let max = u64::try_from(ru.ru_maxrss).ok()?;
        // Linux and Android report KiB; macOS reports bytes.
        if cfg!(target_vendor = "apple") {
            Some(max / 1024)
        } else {
            Some(max)
        }
    }
    #[cfg(windows)]
    {
        windows::peak_rss_kib()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// A file's identity (device, inode) where the platform has one, so two
/// names can be recognised as the same file. `None` elsewhere, and on
/// Windows, where metadata carries no identity: use [`path_file_id`] or
/// [`open_file_id`] there.
pub fn file_id(md: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((md.dev(), md.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        None
    }
}

/// The identity of what `p` names, not following a final symbolic link:
/// (device, inode) on Unix, (volume serial number, file index) on Windows.
pub fn path_file_id(p: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        windows::path_file_id(p)
    }
    #[cfg(not(windows))]
    {
        std::fs::symlink_metadata(p).ok().as_ref().and_then(file_id)
    }
}

/// The identity of what `p` names, following symbolic links.
pub fn path_file_id_followed(p: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        windows::path_file_id_followed(p)
    }
    #[cfg(not(windows))]
    {
        std::fs::metadata(p).ok().as_ref().and_then(file_id)
    }
}

/// The identity of an open file.
pub fn open_file_id(f: &std::fs::File) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        windows::file_id_of(f)
    }
    #[cfg(not(windows))]
    {
        f.metadata().ok().as_ref().and_then(file_id)
    }
}

/// Helpers for tests in this workspace: the same situations on every
/// platform (an unreadable folder, a read-only one, a symbolic link),
/// made with modes on Unix and with ACLs and reparse points on Windows.
#[doc(hidden)]
pub mod testutil {
    use std::io;
    use std::path::Path;

    /// Nobody, not even the owner, may read or list `p` (mode 000; Windows:
    /// a protected DACL that denies the user everything; the owner can
    /// still change it back).
    ///
    /// Windows: a folder is also held open, sharing nothing, until
    /// [`set_normal`] ([`hold_folder`]). An administrator whose backup
    /// privilege is on (as on CI runners) lists any folder whatever its
    /// DACL, since `FindFirstFileExW`, which `read_dir` is, opens it with
    /// backup intent; no privilege gets past a sharing violation, which is
    /// what a backup tool or a virus scanner holding a folder looks like.
    /// The DACL is checked first, so everyone else still meets "access is
    /// denied".
    pub fn set_unreadable(p: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        #[cfg(windows)]
        {
            let me = super::windows::current_user().unwrap().to_string_sid();
            if !p.is_dir() {
                super::windows::set_dacl(p, &format!("D:P(D;OICI;FA;;;{me})"), true).unwrap();
                return;
            }
            // What it holds: denied everything (inherited). The folder: denied
            // everything but DELETE, SYNCHRONIZE and FILE_READ_ATTRIBUTES,
            // which are granted, so that it can be held below.
            super::windows::set_dacl(
                p,
                &format!("D:P(D;OICIIO;FA;;;{me})(D;;0xe017f;;;{me})(A;;0x110080;;;{me})"),
                true,
            )
            .unwrap();
            held_open().insert(p.to_path_buf(), hold_folder(p).unwrap());
        }
    }

    /// `dir` opened for DELETE alone, sharing nothing: until the handle is
    /// closed, every other open for reading (a listing too) fails with a
    /// sharing violation, whatever the caller's privileges.
    #[cfg(windows)]
    pub fn hold_folder(dir: &Path) -> io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .access_mode(0x0001_0000)
            .share_mode(0)
            // FILE_FLAG_BACKUP_SEMANTICS: a folder opens only so.
            .custom_flags(0x0200_0000)
            .open(dir)
    }

    /// The folders [`set_unreadable`] holds open (Windows).
    #[cfg(windows)]
    fn held_open() -> std::sync::MutexGuard<'static, HeldOpen> {
        static HELD: std::sync::LazyLock<std::sync::Mutex<HeldOpen>> = std::sync::LazyLock::new(Default::default);
        HELD.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(windows)]
    type HeldOpen = std::collections::HashMap<std::path::PathBuf, std::fs::File>;

    /// The owner may read and list `p` but not change what it holds (mode
    /// 0555; Windows: read and execute only).
    pub fn set_read_only(p: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        #[cfg(windows)]
        {
            let me = super::windows::current_user().unwrap().to_string_sid();
            // FILE_GENERIC_READ | FILE_GENERIC_EXECUTE, for the folder and what it holds.
            super::windows::set_dacl(p, &format!("D:P(A;OICI;0x1200a9;;;{me})"), true).unwrap();
        }
    }

    /// Undo [`set_unreadable`] and [`set_read_only`]: mode 0755 (0644 for a
    /// file); Windows: full access for the owner, inheritance back on.
    pub fn set_normal(p: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if p.is_dir() { 0o755 } else { 0o644 };
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
        }
        #[cfg(windows)]
        {
            held_open().remove(p);
            let me = super::windows::current_user().unwrap().to_string_sid();
            let _ = super::windows::set_dacl(p, &format!("D:(A;OICI;FA;;;{me})"), false);
        }
    }

    /// Whether the current user can read `p` despite [`set_unreadable`]
    /// (root on Unix), which makes permission-based checks meaningless.
    pub fn unreadable_is_ignored(p: &Path) -> bool {
        set_unreadable(p);
        std::fs::File::open(p).is_ok()
    }

    /// A symbolic link to a folder. Windows: a symbolic link where the
    /// user may make one (Developer Mode, or an administrator, as on CI),
    /// else a junction, which lsync treats the same way (both are name
    /// surrogates: `is_symlink()` is true for either).
    pub fn symlink_dir(target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_dir(target, link) {
                Ok(()) => Ok(()),
                Err(_) => {
                    // cmd reads `/` as a switch: the paths with `\` only.
                    let plain = |p: &Path| p.as_os_str().to_string_lossy().replace('/', "\\");
                    let st = std::process::Command::new("cmd")
                        .args(["/C", "mklink", "/J"])
                        .arg(plain(link))
                        .arg(plain(target))
                        .stdout(std::process::Stdio::null())
                        .status()?;
                    if st.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other("mklink /J failed"))
                    }
                }
            }
        }
    }

    /// A symbolic link to a file. Windows needs Developer Mode or an
    /// administrator for one (there is no junction for a file): the error
    /// then says so, and the caller skips that case with the reason.
    pub fn symlink_file(target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("a file symlink needs Developer Mode or an administrator here: {e}"),
                )
            })
        }
    }

    /// Make `p` its owner's alone (mode 0600 for a file, 0700 for a
    /// folder on Unix; Windows: an owner-only DACL), as lsync wants its
    /// secrets file.
    pub fn set_private(p: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if p.is_dir() { 0o700 } else { 0o600 };
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(windows)]
        super::windows::restrict_to_owner(p).unwrap();
    }

    /// Let everyone read `p` (mode 0644, or 0755 for a folder, on Unix;
    /// Windows: Everyone may read), as an open secrets file or a shared
    /// folder would be.
    pub fn set_world_readable(p: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if p.is_dir() { 0o755 } else { 0o644 };
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(windows)]
        {
            let me = super::windows::current_user().unwrap().to_string_sid();
            let sddl = format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;WD)");
            super::windows::set_dacl(p, &sddl, true).unwrap();
        }
    }

    /// Whether `p` is readable and writable by its owner alone (mode 0600
    /// or 0700 on Unix; Windows: the DACL grants nobody else read or write,
    /// SYSTEM and Administrators aside).
    pub fn is_owner_only(p: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).unwrap().permissions().mode() & 0o077 == 0
        }
        #[cfg(windows)]
        {
            let a = super::windows::access_of(p).unwrap();
            a.owner_is_me && a.others.is_empty()
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::testutil::*;

    /// What CI depends on: a held folder cannot be listed, also where its
    /// DACL lets the caller list it (as backup privilege would).
    #[test]
    fn a_held_folder_cannot_be_listed_whatever_its_dacl() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("n.md"), b"x").unwrap();
        let held = hold_folder(d.path()).unwrap();
        let e = std::fs::read_dir(d.path()).expect_err("listed while held");
        assert_eq!(e.raw_os_error(), Some(32), "{e}"); // ERROR_SHARING_VIOLATION
        drop(held);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_unreadable_folder_and_what_it_holds_come_back() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("n.md"), b"x").unwrap();
        set_unreadable(&sub);
        assert!(std::fs::read_dir(&sub).is_err());
        assert!(std::fs::read(sub.join("n.md")).is_err());
        set_normal(&sub);
        assert_eq!(std::fs::read(sub.join("n.md")).unwrap(), b"x");
    }
}
