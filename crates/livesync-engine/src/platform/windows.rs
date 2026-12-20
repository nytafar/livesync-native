//! Windows implementations of the platform seams, and the Win32 helpers the
//! host and the CLI share (the current user's SID, owner-only ACLs, process
//! identities). Everything here goes through `windows-sys`; paths passed to
//! Win32 are made absolute and verbatim (`\\?\`) first, so long paths work
//! as they do through `std::fs`.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation as F;
use windows_sys::Win32::Security as S;
use windows_sys::Win32::Security::Authorization as A;
use windows_sys::Win32::Storage::FileSystem as FS;
use windows_sys::Win32::System::Threading as T;

/// A NUL-terminated UTF-16 string.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// `p` as an absolute, verbatim (`\\?\`) path for Win32 calls that are not
/// long-path aware by themselves. Device paths and verbatim paths are kept.
pub fn verbatim(p: &Path) -> io::Result<PathBuf> {
    let abs = std::path::absolute(p)?;
    match abs.components().next() {
        Some(Component::Prefix(pre)) => match pre.kind() {
            Prefix::Verbatim(_) | Prefix::VerbatimUNC(..) | Prefix::VerbatimDisk(_) | Prefix::DeviceNS(_) => Ok(abs),
            Prefix::UNC(server, share) => {
                let mut out = PathBuf::from(r"\\?\UNC");
                out.push(server);
                out.push(share);
                for c in abs.components().skip(1) {
                    out.push(c.as_os_str());
                }
                Ok(out)
            }
            Prefix::Disk(_) => {
                let mut s = std::ffi::OsString::from(r"\\?\");
                s.push(abs.as_os_str());
                Ok(PathBuf::from(s))
            }
        },
        _ => Ok(abs),
    }
}

/// `p` without a verbatim prefix (`\\?\D:\x` is `D:\x`, `\\?\UNC\srv\share`
/// is `\\srv\share`), for the shell, which takes no verbatim path, and for
/// messages. Other paths are returned as they are.
pub fn unverbatim(p: &Path) -> PathBuf {
    match p.components().next() {
        Some(Component::Prefix(pre)) => match pre.kind() {
            Prefix::VerbatimDisk(_) => {
                let s = p.as_os_str().to_string_lossy();
                PathBuf::from(&s[4..])
            }
            Prefix::VerbatimUNC(..) => {
                let s = p.as_os_str().to_string_lossy();
                PathBuf::from(format!(r"\\{}", &s[8..]))
            }
            _ => p.to_path_buf(),
        },
        _ => p.to_path_buf(),
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// A file's identity: (volume serial number, file index).
pub fn file_id_of(f: &File) -> Option<(u64, u64)> {
    let mut info: FS::BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is valid while `f` lives; `info` is a valid out-pointer.
    if unsafe { FS::GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some((info.dwVolumeSerialNumber as u64, index))
}

/// The identity of what `p` names, without following a final symbolic link
/// (as `symlink_metadata`). Opens it with no access rights, sharing
/// everything, so an open by another program is neither needed nor
/// disturbed. `None` when it cannot be opened.
pub fn path_file_id(p: &Path) -> Option<(u64, u64)> {
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FS::FILE_SHARE_READ | FS::FILE_SHARE_WRITE | FS::FILE_SHARE_DELETE)
        .custom_flags(FS::FILE_FLAG_BACKUP_SEMANTICS | FS::FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)
        .ok()?;
    file_id_of(&f)
}

/// The identity of what `p` names, following symbolic links (as `metadata`).
pub fn path_file_id_followed(p: &Path) -> Option<(u64, u64)> {
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FS::FILE_SHARE_READ | FS::FILE_SHARE_WRITE | FS::FILE_SHARE_DELETE)
        .custom_flags(FS::FILE_FLAG_BACKUP_SEMANTICS)
        .open(p)
        .ok()?;
    file_id_of(&f)
}

/// Rename `src` to `dst`, failing with `AlreadyExists` when `dst` exists:
/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` is atomic on one volume.
pub fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let (s, d) = (wide(verbatim(src)?), wide(verbatim(dst)?));
    // SAFETY: both are valid NUL-terminated wide strings for the whole call.
    if unsafe { FS::MoveFileExW(s.as_ptr(), d.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// An exclusive lock on one byte far past the end of `f` (`LockFileEx`).
/// The rest of the file stays readable and writable through other handles,
/// so the holder record in a lock file can be read while it is held (a
/// whole-file lock, as `File::try_lock` takes, would refuse that). Released
/// by the kernel when the handle closes or the process dies.
pub fn try_lock_marker(f: &File) -> Result<(), Option<io::Error>> {
    let mut ov: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = 0;
    ov.Anonymous.Anonymous.OffsetHigh = 0x7fff_0000;
    let flags = FS::LOCKFILE_EXCLUSIVE_LOCK | FS::LOCKFILE_FAIL_IMMEDIATELY;
    // SAFETY: the handle is valid while `f` lives; `ov` outlives the call,
    // which completes synchronously (the file is not opened for overlapped I/O).
    if unsafe { FS::LockFileEx(f.as_raw_handle(), flags, 0, 1, 0, &mut ov) } != 0 {
        return Ok(());
    }
    let e = last_error();
    match e.raw_os_error().map(|c| c as u32) {
        Some(F::ERROR_LOCK_VIOLATION) | Some(F::ERROR_IO_PENDING) => Err(None),
        _ => Err(Some(e)),
    }
}

/// A named kernel object held for its existence: the name is taken while
/// any handle to it is open, and the kernel closes the handle when the
/// process dies.
#[derive(Debug)]
pub struct NamedMutex {
    _h: OwnedHandle,
}

/// Why a named mutex was not taken.
#[derive(Debug)]
pub enum NamedMutexError {
    /// Another process (any user, any session for a `Global\` name) has it.
    Busy,
    Unavailable(io::Error),
}

/// Create the named mutex `name` (e.g. `Global\lsync-...`), or report that
/// it exists already. A name held by another user is not even openable
/// (`ERROR_ACCESS_DENIED`), which is also busy.
pub fn named_mutex(name: &str) -> Result<NamedMutex, NamedMutexError> {
    let w = wide(name);
    // SAFETY: valid NUL-terminated name; default security; not owned.
    let h = unsafe { T::CreateMutexW(null(), 0, w.as_ptr()) };
    let err = last_error();
    if h.is_null() {
        return match err.raw_os_error().map(|c| c as u32) {
            Some(F::ERROR_ACCESS_DENIED) => Err(NamedMutexError::Busy),
            _ => Err(NamedMutexError::Unavailable(err)),
        };
    }
    // SAFETY: `h` is a fresh, owned handle.
    let owned = unsafe { OwnedHandle::from_raw_handle(h) };
    if err.raw_os_error().map(|c| c as u32) == Some(F::ERROR_ALREADY_EXISTS) {
        return Err(NamedMutexError::Busy);
    }
    Ok(NamedMutex { _h: owned })
}

/// A named event (manual reset) this process made, for others of the same
/// user to set: a stop request that needs no console, as a signal would.
pub struct NamedEvent {
    h: OwnedHandle,
}

impl NamedEvent {
    /// Create (or open) the event `name`, not set.
    pub fn create(name: &str) -> io::Result<NamedEvent> {
        let w = wide(name);
        // SAFETY: valid name; default security (this user's token).
        let h = unsafe { T::CreateEventW(null(), 1, 0, w.as_ptr()) };
        if h.is_null() {
            return Err(last_error());
        }
        // SAFETY: a fresh handle we own.
        Ok(NamedEvent {
            h: unsafe { OwnedHandle::from_raw_handle(h) },
        })
    }

    /// Wait until it is set (`None`: forever); whether it was.
    pub fn wait(&self, timeout: Option<std::time::Duration>) -> bool {
        let ms = timeout.map_or(T::INFINITE, |t| t.as_millis().min(u32::MAX as u128 - 1) as u32);
        // SAFETY: a valid event handle.
        unsafe { T::WaitForSingleObject(self.h.as_raw_handle(), ms) == F::WAIT_OBJECT_0 }
    }
}

/// Set the named event `name`; `Ok(false)` when no one has it open.
pub fn set_event(name: &str) -> io::Result<bool> {
    let w = wide(name);
    // SAFETY: a valid name.
    let h = unsafe { T::OpenEventW(T::EVENT_MODIFY_STATE, 0, w.as_ptr()) };
    if h.is_null() {
        let e = last_error();
        return match e.raw_os_error().map(|c| c as u32) {
            Some(F::ERROR_FILE_NOT_FOUND) => Ok(false),
            _ => Err(e),
        };
    }
    // SAFETY: a fresh handle we own.
    let h = unsafe { OwnedHandle::from_raw_handle(h) };
    if unsafe { T::SetEvent(h.as_raw_handle()) } == 0 {
        return Err(last_error());
    }
    Ok(true)
}

/// The event `lsync serve` (process `pid`) stops on, as on SIGTERM.
pub fn stop_event_name(pid: u32) -> String {
    format!("Local\\lsync-stop-{pid}")
}

/// The peak working set of this process, in KiB.
pub fn peak_rss_kib() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the pseudo handle of this process; `c` is sized as declared.
    if unsafe { K32GetProcessMemoryInfo(T::GetCurrentProcess(), &mut c, c.cb) } == 0 {
        return None;
    }
    Some(c.PeakWorkingSetSize as u64 / 1024)
}

/// The local time as `YYYY-MM-DDTHH:MM:SS`.
pub fn local_timestamp() -> String {
    let mut t: F::SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: valid out-pointer.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// Whether this process may create files and folders in the folder `p`
/// (what `access(W_OK | X_OK)` asks on Unix), as its ACL says to this
/// user's token (`AccessCheck`); nothing is created. Not by opening the
/// folder for that: a folder opens only with backup semantics, which an
/// administrator whose restore privilege is on gets through whatever the
/// ACL says, while lsync's own writes, without them, are refused.
pub fn can_write_dir(p: &Path) -> io::Result<()> {
    let w = wide(verbatim(p)?);
    let mut sd: S::PSECURITY_DESCRIPTOR = null_mut();
    let info = S::OWNER_SECURITY_INFORMATION | S::GROUP_SECURITY_INFORMATION | S::DACL_SECURITY_INFORMATION;
    // SAFETY: a valid path; `sd` is LocalFree'd below.
    let rc = unsafe {
        A::GetNamedSecurityInfoW(
            w.as_ptr(),
            A::SE_FILE_OBJECT,
            info,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    struct Free(S::PSECURITY_DESCRIPTOR);
    impl Drop for Free {
        fn drop(&mut self) {
            unsafe { F::LocalFree(self.0 as _) };
        }
    }
    let _free = Free(sd);
    // AccessCheck wants an impersonation token: this process's, duplicated.
    let mut token = null_mut();
    // SAFETY: out-pointer; the handle is owned below.
    if unsafe { T::OpenProcessToken(T::GetCurrentProcess(), S::TOKEN_QUERY | S::TOKEN_DUPLICATE, &mut token) } == 0 {
        return Err(last_error());
    }
    // SAFETY: a fresh handle we own.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut imp = null_mut();
    // SAFETY: a valid token; out-pointer.
    if unsafe { S::DuplicateToken(token.as_raw_handle(), S::SecurityImpersonation, &mut imp) } == 0 {
        return Err(last_error());
    }
    // SAFETY: a fresh handle we own.
    let imp = unsafe { OwnedHandle::from_raw_handle(imp) };
    let mapping = S::GENERIC_MAPPING {
        GenericRead: FS::FILE_GENERIC_READ,
        GenericWrite: FS::FILE_GENERIC_WRITE,
        GenericExecute: FS::FILE_GENERIC_EXECUTE,
        GenericAll: FS::FILE_ALL_ACCESS,
    };
    // SAFETY: an all-zero PRIVILEGE_SET is valid; its size is given.
    let mut privileges: S::PRIVILEGE_SET = unsafe { std::mem::zeroed() };
    let mut privileges_len = std::mem::size_of::<S::PRIVILEGE_SET>() as u32;
    let (mut granted, mut allowed) = (0u32, 0i32);
    // SAFETY: a valid descriptor and token, and out-pointers of the right size.
    let ok = unsafe {
        S::AccessCheck(
            sd,
            imp.as_raw_handle(),
            FS::FILE_ADD_FILE | FS::FILE_ADD_SUBDIRECTORY | FS::FILE_TRAVERSE,
            &mapping,
            &mut privileges,
            &mut privileges_len,
            &mut granted,
            &mut allowed,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    if allowed == 0 {
        return Err(io::Error::from_raw_os_error(F::ERROR_ACCESS_DENIED as i32));
    }
    Ok(())
}

/// The local hour, minute and second of `ms` (milliseconds since the Unix
/// epoch), in this machine's time zone.
pub fn local_hms(ms: i64) -> Option<(u16, u16, u16)> {
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // 100 ns intervals since 1601-01-01.
    let ticks = (ms.checked_add(11_644_473_600_000)?).checked_mul(10_000)?;
    let ticks = u64::try_from(ticks).ok()?;
    let ft = F::FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc: F::SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local: F::SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: valid in and out pointers.
    if unsafe { FileTimeToSystemTime(&ft, &mut utc) } == 0 {
        return None;
    }
    if unsafe { SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) } == 0 {
        return None;
    }
    Some((local.wHour, local.wMinute, local.wSecond))
}

// ----------------------------------------------------------------------
// The Recycle Bin
// ----------------------------------------------------------------------

/// The root of the volume `p` is on (`D:\`, or `\\server\share\`).
pub fn volume_root(p: &Path) -> io::Result<PathBuf> {
    let abs = std::path::absolute(p)?;
    let w = wide(&abs);
    let mut buf = vec![0u16; w.len() + 64];
    // SAFETY: valid input string; the buffer is at least as long as the input.
    if unsafe { FS::GetVolumePathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } == 0 {
        return Err(last_error());
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(unverbatim(&PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))))
}

/// Whether the folder `vault` has a Recycle Bin that keeps what is put in
/// it: only a fixed local drive does. On removable and network drives the
/// shell deletes permanently instead, which a trash must never do.
pub fn recycle_bin_for(vault: &Path) -> Result<PathBuf, String> {
    let root = volume_root(vault).map_err(|e| format!("cannot find the drive of {}: {e}", vault.display()))?;
    let w = wide(&root);
    // SAFETY: a valid root path.
    let kind = unsafe { FS::GetDriveTypeW(w.as_ptr()) };
    // DRIVE_FIXED
    if kind != 3 {
        return Err(format!(
            "{} is not on a fixed local drive, where Windows has no Recycle Bin (it would delete permanently); use trash = \"vault\"",
            vault.display()
        ));
    }
    Ok(root)
}

/// What the user's settings say the Recycle Bin of a drive does with what
/// is deleted there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinSettings {
    /// The policy "Do not move deleted files to the Recycle Bin".
    pub no_recycle_policy: bool,
    /// The drive's "Don't move files to the Recycle Bin. Remove files
    /// immediately when deleted."
    pub nuke_on_delete: bool,
    /// The drive's maximum size; a larger file is deleted permanently.
    pub max_bytes: Option<u64>,
}

impl BinSettings {
    /// The settings for the drive whose root is `root` (`D:\`), from the
    /// registry; what cannot be read counts as the default (recycle).
    pub fn of(root: &Path) -> BinSettings {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        let policy = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
        let no_recycle_policy = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
            .into_iter()
            .any(|hive| reg_dword(hive, policy, "NoRecycleFiles") == Some(1));
        let (mut nuke_on_delete, mut max_bytes) = (false, None);
        if let Some(guid) = volume_guid(root) {
            let key = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
            nuke_on_delete = reg_dword(HKEY_CURRENT_USER, &key, "NukeOnDelete") == Some(1);
            max_bytes = reg_dword(HKEY_CURRENT_USER, &key, "MaxCapacity").map(|mb| u64::from(mb) << 20);
        }
        BinSettings {
            no_recycle_policy,
            nuke_on_delete,
            max_bytes,
        }
    }

    /// Why a file of `size` bytes would be deleted permanently instead of
    /// recycled on `root`, if it would.
    pub fn refusal(&self, root: &Path, size: u64) -> Option<String> {
        if self.no_recycle_policy {
            return Some("the policy \"Do not move deleted files to the Recycle Bin\" is on".into());
        }
        if self.nuke_on_delete {
            return Some(format!(
                "the Recycle Bin of {} is set to remove files immediately",
                root.display()
            ));
        }
        match self.max_bytes {
            Some(max) if size > max => Some(format!(
                "it is larger ({size} bytes) than the Recycle Bin of {} may hold ({} MB)",
                root.display(),
                max >> 20
            )),
            _ => None,
        }
    }
}

/// `{GUID}` of the volume whose root is `root`.
fn volume_guid(root: &Path) -> Option<String> {
    let mut r = unverbatim(root).into_os_string();
    if !r.to_string_lossy().ends_with('\\') {
        r.push("\\");
    }
    let w = wide(&r);
    let mut buf = [0u16; 64];
    // SAFETY: a valid mount point string; the buffer's length is given.
    if unsafe { FS::GetVolumeNameForVolumeMountPointW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } == 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let name = String::from_utf16_lossy(&buf[..n]);
    let (start, end) = (name.find('{')?, name.find('}')?);
    Some(name[start..=end].to_string())
}

/// A DWORD from the registry, if it is there.
fn reg_dword(hive: windows_sys::Win32::System::Registry::HKEY, key: &str, value: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry as R;
    let (k, v) = (wide(key), wide(value));
    let mut data = 0u32;
    let mut len = std::mem::size_of::<u32>() as u32;
    // SAFETY: valid strings; `data` is a DWORD and `len` says so.
    let rc = unsafe {
        R::RegGetValueW(
            hive,
            k.as_ptr(),
            v.as_ptr(),
            R::RRF_RT_REG_DWORD,
            null_mut(),
            (&mut data as *mut u32).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(data)
}

/// Put `path` in the Recycle Bin (`SHFileOperationW` with
/// `FOF_ALLOWUNDO`, no UI). The shell takes no verbatim path, so `path` is
/// given without its `\\?\` prefix; it cannot take an overlong one at all:
/// such a file fails with an error, and is left in place.
pub fn recycle(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell as Sh;
    let abs = unverbatim(&std::path::absolute(path)?);
    // Double NUL terminated.
    let mut from: Vec<u16> = abs.as_os_str().encode_wide().collect();
    from.extend([0, 0]);
    let mut op: Sh::SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = Sh::FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags =
        (Sh::FOF_ALLOWUNDO | Sh::FOF_NOCONFIRMATION | Sh::FOF_SILENT | Sh::FOF_NOERRORUI | Sh::FOF_NO_UI) as u16;
    // SAFETY: `op` points at `from`, which outlives the call.
    let rc = unsafe { Sh::SHFileOperationW(&mut op) };
    if rc != 0 {
        return Err(io::Error::other(format!(
            "the shell could not move {} to the Recycle Bin (code {rc:#x})",
            abs.display()
        )));
    }
    if op.fAnyOperationsAborted != 0 {
        return Err(io::Error::other("moving to the Recycle Bin was aborted"));
    }
    Ok(())
}

/// A file in this user's Recycle Bin: `file` (`$R...`) and its record
/// (`$I...`, which keeps where it came from and when).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recycled {
    pub file: PathBuf,
    pub record: PathBuf,
    pub deleted: std::time::SystemTime,
}

/// What this user's Recycle Bin got from `original` at `since` or later,
/// newest first. The shell records the long path, so a path given by
/// short (8.3) names, or another spelling, is compared by place.
pub fn recycled_since(original: &Path, since: std::time::SystemTime) -> io::Result<Vec<Recycled>> {
    let want = unverbatim(&std::path::absolute(original)?);
    let want_place = place(&want);
    let bin = volume_root(&want)?
        .join("$Recycle.Bin")
        .join(current_user()?.to_string_sid());
    let entries = match std::fs::read_dir(&bin) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    // The record's time is the shell's, to 100 ns; allow for clock steps.
    let since = since - std::time::Duration::from_secs(2);
    let mut found = Vec::new();
    for e in entries {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(suffix) = name.strip_prefix("$I") else {
            continue;
        };
        let Ok(bytes) = std::fs::read(e.path()) else { continue };
        let Some((deleted, from)) = parse_recycle_record(&bytes) else {
            continue;
        };
        if deleted < since || place(Path::new(&from)) != want_place {
            continue;
        }
        let file = bin.join(format!("$R{suffix}"));
        if file.exists() {
            found.push(Recycled {
                file,
                record: e.path(),
                deleted,
            });
        }
    }
    found.sort_by_key(|r| std::cmp::Reverse(r.deleted));
    Ok(found)
}

/// Where `p` is, comparably: its folder resolved (long names, one
/// spelling) and its name, lower-cased. A path whose folder is gone is
/// taken as it is.
fn place(p: &Path) -> String {
    let resolved = match (p.parent().map(std::fs::canonicalize), p.file_name()) {
        (Some(Ok(dir)), Some(name)) => unverbatim(&dir).join(name),
        _ => p.to_path_buf(),
    };
    resolved.to_string_lossy().to_lowercase()
}

/// A `$I` record: when it was deleted and the path it had. Version 1
/// (Vista to 8.1) keeps the path in 260 characters, version 2 (Windows
/// 10 on) with its length: version, size, FILETIME, then the path.
fn parse_recycle_record(b: &[u8]) -> Option<(std::time::SystemTime, String)> {
    let u64_at = |i: usize| Some(u64::from_le_bytes(b.get(i..i + 8)?.try_into().ok()?));
    let utf16 = |bytes: &[u8]| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let n = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        String::from_utf16(&units[..n]).ok()
    };
    let path = match u64_at(0)? {
        1 => utf16(b.get(24..24 + 520)?)?,
        2 => {
            let n = u32::from_le_bytes(b.get(24..28)?.try_into().ok()?) as usize;
            utf16(b.get(28..28 + 2 * n)?)?
        }
        _ => return None,
    };
    // FILETIME: 100 ns since 1601.
    let ft = u64_at(16)?;
    let unix_100ns = ft.checked_sub(116_444_736_000_000_000)?;
    let deleted = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(unix_100ns.checked_mul(100)?);
    Some((deleted, path))
}

/// `p` by its 8.3 short name, where the volume gave it one (tests).
#[doc(hidden)]
pub fn short_path(p: &Path) -> Option<PathBuf> {
    let w = wide(p);
    let mut buf = vec![0u16; 1024];
    // SAFETY: a valid path; the buffer's length is given.
    let n = unsafe { FS::GetShortPathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
}

/// Where the open file `f` is now (`GetFinalPathNameByHandleW`).
pub fn final_path(f: &File) -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: a valid handle and a buffer of the given length.
        let n = unsafe { FS::GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0) };
        if n == 0 {
            return None;
        }
        if (n as usize) < buf.len() {
            return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n as usize])));
        }
        buf.resize(n as usize + 1, 0);
    }
}

// ----------------------------------------------------------------------
// Users and ACLs
// ----------------------------------------------------------------------

/// A copied SID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sid(Vec<u8>);

impl Sid {
    fn as_psid(&self) -> S::PSID {
        self.0.as_ptr() as S::PSID
    }

    /// # Safety
    /// `p` must point to a valid SID.
    unsafe fn copy_from(p: S::PSID) -> Sid {
        let len = unsafe { S::GetLengthSid(p) } as usize;
        let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, len) }.to_vec();
        Sid(bytes)
    }

    /// The SID's string form (`S-1-5-21-...`).
    pub fn to_string_sid(&self) -> String {
        let mut out: windows_sys::core::PWSTR = null_mut();
        // SAFETY: a valid SID; `out` is freed with LocalFree below.
        if unsafe { A::ConvertSidToStringSidW(self.as_psid(), &mut out) } == 0 || out.is_null() {
            return String::new();
        }
        let s = unsafe { from_wide_ptr(out) };
        unsafe { F::LocalFree(out as _) };
        s
    }
}

/// # Safety
/// `p` must point to a NUL-terminated UTF-16 string.
unsafe fn from_wide_ptr(p: *const u16) -> String {
    let mut n = 0;
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    let s = unsafe { std::slice::from_raw_parts(p, n) };
    std::ffi::OsString::from_wide(s).to_string_lossy().into_owned()
}

fn token_user(token: F::HANDLE) -> io::Result<Sid> {
    let mut len = 0u32;
    // SAFETY: a size query, then a buffer of that size.
    unsafe { S::GetTokenInformation(token, S::TokenUser, null_mut(), 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { S::GetTokenInformation(token, S::TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(last_error());
    }
    let tu = buf.as_ptr() as *const S::TOKEN_USER;
    // SAFETY: GetTokenInformation filled a TOKEN_USER whose SID points into `buf`.
    Ok(unsafe { Sid::copy_from((*tu).User.Sid) })
}

/// The user this process runs as.
pub fn current_user() -> io::Result<Sid> {
    let mut token: F::HANDLE = null_mut();
    // SAFETY: the current process's pseudo handle; `token` is closed below.
    if unsafe { T::OpenProcessToken(T::GetCurrentProcess(), S::TOKEN_QUERY, &mut token) } == 0 {
        return Err(last_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    token_user(token.as_raw_handle())
}

/// The user process `pid` runs as (needs only
/// `PROCESS_QUERY_LIMITED_INFORMATION`, which a user has on their own
/// processes).
pub fn process_user(pid: u32) -> io::Result<Sid> {
    // SAFETY: plain calls; handles are owned and closed on drop.
    let p = unsafe { T::OpenProcess(T::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if p.is_null() {
        return Err(last_error());
    }
    let p = unsafe { OwnedHandle::from_raw_handle(p) };
    let mut token: F::HANDLE = null_mut();
    if unsafe { T::OpenProcessToken(p.as_raw_handle(), S::TOKEN_QUERY, &mut token) } == 0 {
        return Err(last_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    token_user(token.as_raw_handle())
}

/// A security descriptor from SDDL, freed on drop.
pub struct SecurityDescriptor {
    sd: S::PSECURITY_DESCRIPTOR,
}

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> io::Result<SecurityDescriptor> {
        let w = wide(sddl);
        let mut sd: S::PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: valid SDDL string; `sd` is LocalFree'd on drop.
        if unsafe { A::ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), 1, &mut sd, null_mut()) } == 0 {
            return Err(last_error());
        }
        Ok(SecurityDescriptor { sd })
    }

    pub fn as_ptr(&self) -> S::PSECURITY_DESCRIPTOR {
        self.sd
    }

    /// `SECURITY_ATTRIBUTES` pointing at this descriptor (valid while it lives).
    pub fn attributes(&self) -> S::SECURITY_ATTRIBUTES {
        S::SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<S::SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { F::LocalFree(self.sd as _) };
    }
}

// SAFETY: the descriptor is an immutable heap block owned by this value.
unsafe impl Send for SecurityDescriptor {}
unsafe impl Sync for SecurityDescriptor {}

/// SDDL for "only `user`, with full access, nothing inherited from the
/// folder above" (the Windows form of mode 0600 / 0700).
pub fn owner_only_sddl(user: &Sid) -> String {
    let sid = user.to_string_sid();
    // P: protected (no inherited ACEs). OICI: inherited by what a folder holds.
    format!("O:{sid}D:P(A;OICI;FA;;;{sid})")
}

/// Restrict `path` (a file or a folder) to the current user alone: owner
/// the user, a protected DACL with one full-access entry for them (inherited
/// by what a folder holds). Administrators and SYSTEM keep what Windows
/// always lets them do (take ownership, back up), as root keeps on Unix.
pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
    let me = current_user()?;
    let sd = SecurityDescriptor::from_sddl(&owner_only_sddl(&me))?;
    let mut present = 0;
    let mut dacl: *mut S::ACL = null_mut();
    let mut defaulted = 0;
    // SAFETY: `sd` is a valid descriptor; the DACL pointer points into it.
    if unsafe { S::GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut defaulted) } == 0 {
        return Err(last_error());
    }
    let w = wide(verbatim(path)?);
    let info = S::OWNER_SECURITY_INFORMATION | S::DACL_SECURITY_INFORMATION | S::PROTECTED_DACL_SECURITY_INFORMATION;
    // SAFETY: valid path, SID and ACL for the whole call.
    let rc = unsafe {
        A::SetNamedSecurityInfoW(
            w.as_ptr(),
            A::SE_FILE_OBJECT,
            info,
            me.as_psid(),
            null_mut(),
            dacl,
            null(),
        )
    };
    if rc != 0 {
        // Setting the owner to oneself can be refused where the user may not
        // take ownership; the DACL alone still restricts access.
        let info = S::DACL_SECURITY_INFORMATION | S::PROTECTED_DACL_SECURITY_INFORMATION;
        let rc2 = unsafe {
            A::SetNamedSecurityInfoW(
                w.as_ptr(),
                A::SE_FILE_OBJECT,
                info,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            )
        };
        if rc2 != 0 {
            return Err(io::Error::from_raw_os_error(rc2 as i32));
        }
    }
    Ok(())
}

/// Replace the DACL of `path` with the one in `sddl` (e.g. `D:P(A;;FA;;;S-1-...)`).
/// `protected`: inherit nothing from the folder above; otherwise the
/// folder's inheritable entries apply again besides these.
pub fn set_dacl(path: &Path, sddl: &str, protected: bool) -> io::Result<()> {
    let sd = SecurityDescriptor::from_sddl(sddl)?;
    let (mut present, mut dacl, mut defaulted) = (0, null_mut(), 0);
    // SAFETY: `sd` is valid; the DACL pointer points into it.
    if unsafe { S::GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut defaulted) } == 0 {
        return Err(last_error());
    }
    let w = wide(verbatim(path)?);
    let info = S::DACL_SECURITY_INFORMATION
        | if protected {
            S::PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            S::UNPROTECTED_DACL_SECURITY_INFORMATION
        };
    // SAFETY: valid path and ACL for the whole call.
    let rc = unsafe {
        A::SetNamedSecurityInfoW(
            w.as_ptr(),
            A::SE_FILE_OBJECT,
            info,
            null_mut(),
            null_mut(),
            dacl,
            null(),
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

/// Who may do what to a file, as far as owner-only access is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// The owner's SID string.
    pub owner: String,
    /// Whether the owner is the current user.
    pub owner_is_me: bool,
    /// Trustees other than the current user, SYSTEM and the Administrators
    /// group that an allow entry grants read or write access to (SID
    /// strings); empty means owner-only.
    pub others: Vec<String>,
}

/// `ACCESS_ALLOWED_ACE_TYPE` (winnt.h).
const ACCESS_ALLOWED_ACE_TYPE: u32 = 0;

/// SIDs that may always read a user's files on Windows (as root on Unix):
/// SYSTEM, Administrators, and the owner rights placeholder.
const TRUSTED_SIDS: [&str; 3] = ["S-1-5-18", "S-1-5-32-544", "S-1-3-4"];

/// Read the owner and DACL of `path` and say who besides the current user
/// can read or write it.
pub fn access_of(path: &Path) -> io::Result<Access> {
    let w = wide(verbatim(path)?);
    let mut owner: S::PSID = null_mut();
    let mut dacl: *mut S::ACL = null_mut();
    let mut sd: S::PSECURITY_DESCRIPTOR = null_mut();
    let info = S::OWNER_SECURITY_INFORMATION | S::DACL_SECURITY_INFORMATION;
    // SAFETY: out-pointers into `sd`, which is LocalFree'd below.
    let rc = unsafe {
        A::GetNamedSecurityInfoW(
            w.as_ptr(),
            A::SE_FILE_OBJECT,
            info,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    struct Free(S::PSECURITY_DESCRIPTOR);
    impl Drop for Free {
        fn drop(&mut self) {
            unsafe { F::LocalFree(self.0 as _) };
        }
    }
    let _free = Free(sd);
    let me = current_user()?;
    let owner = if owner.is_null() {
        Sid(Vec::new())
    } else {
        unsafe { Sid::copy_from(owner) }
    };
    let mut others = Vec::new();
    if dacl.is_null() {
        // A NULL DACL grants everyone everything.
        others.push("S-1-1-0".to_string());
    } else {
        let count = unsafe { (*dacl).AceCount } as u32;
        let wanted = FS::FILE_GENERIC_READ | FS::FILE_GENERIC_WRITE | FS::FILE_READ_DATA | FS::FILE_WRITE_DATA;
        let wanted = wanted | F::GENERIC_READ | F::GENERIC_WRITE | F::GENERIC_ALL;
        for i in 0..count {
            let mut ace: *mut core::ffi::c_void = null_mut();
            if unsafe { S::GetAce(dacl, i, &mut ace) } == 0 {
                continue;
            }
            let header = unsafe { &*(ace as *const S::ACE_HEADER) };
            if header.AceType as u32 != ACCESS_ALLOWED_ACE_TYPE {
                continue;
            }
            let allowed = unsafe { &*(ace as *const S::ACCESS_ALLOWED_ACE) };
            if allowed.Mask & wanted == 0 {
                continue;
            }
            let sid_ptr = &allowed.SidStart as *const u32 as S::PSID;
            let sid = unsafe { Sid::copy_from(sid_ptr) };
            if sid == me {
                continue;
            }
            let s = sid.to_string_sid();
            if TRUSTED_SIDS.contains(&s.as_str()) || others.contains(&s) {
                continue;
            }
            others.push(s);
        }
    }
    Ok(Access {
        owner_is_me: owner == me,
        owner: owner.to_string_sid(),
        others,
    })
}

/// A readable name for a SID string (`DOMAIN\user`), or the string itself.
pub fn account_name(sid: &str) -> String {
    let w = wide(sid);
    let mut psid: S::PSID = null_mut();
    // SAFETY: valid string; `psid` is LocalFree'd below.
    if unsafe { A::ConvertStringSidToSidW(w.as_ptr(), &mut psid) } == 0 {
        return sid.to_string();
    }
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let (mut nl, mut dl) = (name.len() as u32, domain.len() as u32);
    let mut use_ = 0;
    let ok = unsafe {
        S::LookupAccountSidW(
            null(),
            psid,
            name.as_mut_ptr(),
            &mut nl,
            domain.as_mut_ptr(),
            &mut dl,
            &mut use_,
        )
    };
    unsafe { F::LocalFree(psid as _) };
    if ok == 0 {
        return sid.to_string();
    }
    let n = String::from_utf16_lossy(&name[..nl as usize]);
    let d = String::from_utf16_lossy(&domain[..dl as usize]);
    if d.is_empty() {
        n
    } else {
        format!("{d}\\{n}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine hands the trash its canonical vault path, which is
    /// verbatim (`\\?\D:\...`): the drive must be found from that too.
    #[test]
    fn the_recycle_bin_is_found_from_a_verbatim_path() {
        let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let canon = std::fs::canonicalize(d.path()).unwrap();
        assert!(canon.to_string_lossy().starts_with(r"\\?\"), "{}", canon.display());
        let plain = recycle_bin_for(d.path()).unwrap();
        let from_canon = recycle_bin_for(&canon).unwrap();
        assert_eq!(from_canon, plain);
        assert!(
            !from_canon.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            from_canon.display()
        );
    }

    /// The folder's ACL decides, not this token's privileges: the same
    /// answers for an administrator whose restore privilege is on (CI).
    #[test]
    fn whether_a_folder_can_be_written_is_its_acls_answer() {
        let d = tempfile::tempdir().unwrap();
        assert!(can_write_dir(d.path()).is_ok());
        let me = current_user().unwrap().to_string_sid();
        let ro = d.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        // Read and execute only, as `testutil::set_read_only` does.
        set_dacl(&ro, &format!("D:P(A;OICI;0x1200a9;;;{me})"), true).unwrap();
        let e = can_write_dir(&ro).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(5), "{e}");
        // Files may be added, not folders: still not writable as lsync needs.
        set_dacl(&ro, &format!("D:P(A;OICI;0x1200ab;;;{me})"), true).unwrap();
        assert!(can_write_dir(&ro).is_err());
        set_dacl(&ro, &format!("D:P(A;OICI;FA;;;{me})"), true).unwrap();
        assert!(can_write_dir(&ro).is_ok());
        assert!(can_write_dir(&d.path().join("missing")).is_err());
    }

    #[test]
    fn recycle_records_of_both_versions_are_read() {
        let path = r"C:\Users\me\Notes\a b.md";
        let units: Vec<u16> = path.encode_utf16().chain([0]).collect();
        let ft: u64 = 116_444_736_000_000_000 + 1_700_000_000 * 10_000_000;
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let mut v2 = Vec::new();
        v2.extend(2u64.to_le_bytes());
        v2.extend(42u64.to_le_bytes());
        v2.extend(ft.to_le_bytes());
        v2.extend((units.len() as u32).to_le_bytes());
        v2.extend(units.iter().flat_map(|u| u.to_le_bytes()));
        assert_eq!(parse_recycle_record(&v2), Some((when, path.to_string())));
        let mut v1 = Vec::new();
        v1.extend(1u64.to_le_bytes());
        v1.extend(42u64.to_le_bytes());
        v1.extend(ft.to_le_bytes());
        let mut fixed = units.clone();
        fixed.resize(260, 0);
        v1.extend(fixed.iter().flat_map(|u| u.to_le_bytes()));
        assert_eq!(parse_recycle_record(&v1), Some((when, path.to_string())));
        assert_eq!(parse_recycle_record(&v2[..30]), None, "cut short");
        assert_eq!(parse_recycle_record(&[0; 40]), None, "no version");
    }

    #[test]
    fn verbatim_paths() {
        let v = verbatim(Path::new(r"C:\a\b")).unwrap();
        assert_eq!(v, PathBuf::from(r"\\?\C:\a\b"));
        let v = verbatim(Path::new(r"\\srv\share\x")).unwrap();
        assert_eq!(v, PathBuf::from(r"\\?\UNC\srv\share\x"));
        let v = verbatim(Path::new(r"\\?\D:\x")).unwrap();
        assert_eq!(v, PathBuf::from(r"\\?\D:\x"));
        assert_eq!(unverbatim(Path::new(r"\\?\D:\x\y")), PathBuf::from(r"D:\x\y"));
        assert_eq!(
            unverbatim(Path::new(r"\\?\UNC\srv\share\x")),
            PathBuf::from(r"\\srv\share\x")
        );
        assert_eq!(unverbatim(Path::new(r"C:\a")), PathBuf::from(r"C:\a"));
    }

    #[test]
    fn a_no_replace_rename_refuses_an_existing_target() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let e = rename_noreplace(&a, &b).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        std::fs::remove_file(&b).unwrap();
        rename_noreplace(&a, &b).unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"a");
    }

    #[test]
    fn file_ids_follow_the_file_across_a_rename() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, b"a").unwrap();
        let id = path_file_id(&a).unwrap();
        std::fs::rename(&a, &b).unwrap();
        assert_eq!(path_file_id(&b), Some(id));
        std::fs::write(&a, b"a").unwrap();
        assert_ne!(path_file_id(&a), Some(id));
        assert_eq!(file_id_of(&File::open(&b).unwrap()), Some(id));
    }

    #[test]
    fn a_named_mutex_is_exclusive_until_dropped() {
        let name = format!("Local\\lsync-test-{:x}", rand::random::<u64>());
        let held = named_mutex(&name).unwrap();
        assert!(matches!(named_mutex(&name), Err(NamedMutexError::Busy)));
        drop(held);
        named_mutex(&name).unwrap();
    }

    #[test]
    fn owner_only_files_list_nobody_else() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("secret");
        std::fs::write(&p, b"x").unwrap();
        restrict_to_owner(&p).unwrap();
        let a = access_of(&p).unwrap();
        assert!(a.owner_is_me, "{a:?}");
        assert!(a.others.is_empty(), "{a:?}");
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        // Everyone added back: seen.
        let me = current_user().unwrap().to_string_sid();
        let sd = SecurityDescriptor::from_sddl(&format!("D:P(A;;FA;;;{me})(A;;FR;;;WD)")).unwrap();
        let (mut present, mut dacl, mut def) = (0, null_mut(), 0);
        unsafe { S::GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut def) };
        let w = wide(verbatim(&p).unwrap());
        let info = S::DACL_SECURITY_INFORMATION | S::PROTECTED_DACL_SECURITY_INFORMATION;
        let rc = unsafe {
            A::SetNamedSecurityInfoW(
                w.as_ptr(),
                A::SE_FILE_OBJECT,
                info,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            )
        };
        assert_eq!(rc, 0);
        let a = access_of(&p).unwrap();
        assert_eq!(a.others, vec!["S-1-1-0".to_string()]);
        assert!(account_name("S-1-1-0").to_lowercase().contains("everyone") || !account_name("S-1-1-0").is_empty());
    }

    #[test]
    fn the_current_user_owns_this_process() {
        let me = current_user().unwrap();
        assert!(me.to_string_sid().starts_with("S-1-5-"));
        assert_eq!(process_user(std::process::id()).unwrap(), me);
    }
}
