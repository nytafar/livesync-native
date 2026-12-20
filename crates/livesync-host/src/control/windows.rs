//! The control channel on Windows: a named pipe with the control socket's
//! protocol and the same guarantees, by Windows' own means.
//!
//! - **Where.** `\\.\pipe\lsync.<SID>` for the user's service, where
//!   `<SID>` is the user's security identifier; with `$LSYNC_RUNTIME_DIR`,
//!   `\\.\pipe\lsync.<SID>.<hash of that folder>`, so services with folders
//!   of their own (the testbed, tests) run side by side. The folder,
//!   `%LOCALAPPDATA%\lsync\run` by default, holds `control.lock`.
//! - **Never on the network.** The pipe rejects remote clients
//!   (`PIPE_REJECT_REMOTE_CLIENTS`).
//! - **Who may connect.** The pipe's DACL lets in only the service's user
//!   (no one else can even open it), and each connection's client process
//!   is checked as well (`GetNamedPipeClientProcessId`, then that process's
//!   token): another user gets one `forbidden` line. A system service and
//!   `--socket-group` are Unix-only.
//! - **One service per folder.** The service holds `control.lock` (a
//!   `LockFileEx` lock, released by the kernel when the process dies) for
//!   as long as it runs, and creates the pipe's first instance with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE`, which fails while any other process
//!   has that name, so the service never shares it.
//! - **A known limit: the name can be taken first.** Pipe names are
//!   machine-wide and this one is predictable, unlike a Unix socket in a
//!   folder only its user may enter. Another local user who creates a pipe
//!   by that name first keeps the service from starting (it says another
//!   process has the pipe), and the commands then run on their own or
//!   refuse that pipe (below). Nothing is exposed either way; it takes a
//!   second account on the machine, and ends when that user's process does.
//! - **The client checks the service too.** It opens the pipe only to
//!   identify (`SECURITY_IDENTIFICATION`, so the service cannot act as the
//!   client), and uses it only when the server's process runs as this user
//!   (`GetNamedPipeServerProcessId`). No pipe (or one this user may not
//!   open) is no service: the CLI runs the command itself.

use super::{connection, BindError, ClientError, Conn, Kind, LOCK_NAME};
use crate::service::Service;
use livesync_engine::platform::windows::{
    account_name, current_user, owner_only_sddl, process_user, restrict_to_owner, SecurityDescriptor,
};
use livesync_engine::platform::{read_holder, Holder, LockError, LockFile};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::watch;
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation as F;
use windows_sys::Win32::Storage::FileSystem as FS;
use windows_sys::Win32::System::Pipes as P;
use windows_sys::Win32::System::Threading as T;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// The prefix of every lsync pipe.
const PIPE_PREFIX: &str = r"\\.\pipe\lsync.";

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The user service's folder when `LSYNC_RUNTIME_DIR` is not set.
fn default_dir() -> Option<PathBuf> {
    env_dir("LOCALAPPDATA").map(|d| d.join("lsync").join("run"))
}

/// The directory a service binds its pipe for (it holds `control.lock`).
pub fn service_dir(kind: Kind) -> Result<PathBuf, String> {
    if kind == Kind::System {
        return Err(
            "a system service is not supported on Windows; run `lsync serve` as the user (`lsync service install`)"
                .into(),
        );
    }
    if let Some(d) = env_dir("LSYNC_RUNTIME_DIR") {
        return Ok(d);
    }
    default_dir().ok_or_else(|| {
        "neither LOCALAPPDATA nor LSYNC_RUNTIME_DIR is set, so there is no place for the control pipe's lock".into()
    })
}

fn user_sid() -> String {
    current_user()
        .map(|s| s.to_string_sid())
        .unwrap_or_else(|_| "unknown".into())
}

/// The pipe of the service whose folder is `dir`.
pub fn socket_path(dir: &Path) -> PathBuf {
    let sid = user_sid();
    let is_default = default_dir().is_some_and(|d| same_dir(&d, dir));
    if is_default {
        return PathBuf::from(format!("{PIPE_PREFIX}{sid}"));
    }
    let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let key = abs.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let h = xxhash_rust::xxh64::xxh64(key.as_bytes(), 0);
    PathBuf::from(format!("{PIPE_PREFIX}{sid}.{h:016x}"))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::path::absolute(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// `lsync --system` has no service on Windows; nothing to switch to.
pub fn use_system_service() {}

/// The pipes a client tries: the one for `$LSYNC_RUNTIME_DIR` when it is
/// set, else the user service's.
pub fn client_sockets() -> Vec<PathBuf> {
    service_dir(Kind::User)
        .map(|d| vec![socket_path(&d)])
        .unwrap_or_default()
}

/// This user, as messages name it (`DOMAIN\user`).
pub fn current_user_label() -> String {
    let sid = user_sid();
    account_name(&sid)
}

/// `--socket-group` is Unix-only.
pub fn group_id(name: &str) -> Result<u32, String> {
    Err(format!(
        "--socket-group {name} is not supported on Windows: only the service's own user may use its control pipe"
    ))
}

/// Who may use a service's pipe: its own user (a SID string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub user: String,
    /// Always `None` on Windows (see [`group_id`]).
    pub group: Option<u32>,
}

impl Policy {
    pub fn own_user() -> Policy {
        Policy {
            user: user_sid(),
            group: None,
        }
    }

    /// Whether the client process `pid` may use the pipe: it runs as the
    /// policy's user.
    pub fn admits_process(&self, pid: u32) -> Result<(), String> {
        match process_user(pid) {
            Ok(u) if u.to_string_sid() == self.user => Ok(()),
            Ok(u) => Err(format!("process {pid} of {}", account_name(&u.to_string_sid()))),
            Err(e) => Err(format!("process {pid}, whose user cannot be read ({e})")),
        }
    }
}

/// Make `dir` a folder of this user's alone: created when missing (with
/// its parents), refused when it is a link or someone else's, and
/// restricted to the owner when others can reach it and it holds nothing
/// but the lock.
pub fn prepare_dir(dir: &Path, group: Option<u32>) -> Result<(), BindError> {
    if group.is_some() {
        return Err(BindError::Unsafe("--socket-group is not supported on Windows".into()));
    }
    match std::fs::create_dir_all(dir) {
        Ok(()) => {}
        Err(e) => return Err(BindError::Io(format!("creating {}: {e}", dir.display()))),
    }
    let md = std::fs::symlink_metadata(dir).map_err(|e| BindError::Io(format!("{}: {e}", dir.display())))?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(BindError::Unsafe(format!(
            "{} is not a folder of its own (a link or a file); remove it or set LSYNC_RUNTIME_DIR",
            dir.display()
        )));
    }
    let a = livesync_engine::platform::windows::access_of(dir)
        .map_err(|e| BindError::Io(format!("reading the permissions of {}: {e}", dir.display())))?;
    if !a.owner_is_me {
        return Err(BindError::Unsafe(format!(
            "{} belongs to {}, not to this user; the control pipe needs a folder of its own",
            dir.display(),
            account_name(&a.owner)
        )));
    }
    if !a.others.is_empty() {
        let foreign = std::fs::read_dir(dir)
            .map_err(|e| BindError::Io(format!("{}: {e}", dir.display())))?
            .filter_map(|e| e.ok())
            .any(|e| e.file_name() != LOCK_NAME);
        if foreign {
            return Err(BindError::Unsafe(format!(
                "{} can be reached by other users and holds other files; the control pipe needs a folder of its own (set LSYNC_RUNTIME_DIR to an empty folder)",
                dir.display()
            )));
        }
        restrict_to_owner(dir).map_err(|e| BindError::Io(format!("restricting {}: {e}", dir.display())))?;
    }
    Ok(())
}

/// A bound control pipe: its first instance, the security it is made
/// with, and the lock that makes the folder ours.
pub struct Bound {
    first: OwnedHandle,
    name: PathBuf,
    sd: SecurityDescriptor,
    _lock: LockFile,
}

impl Bound {
    pub fn path(&self) -> &Path {
        &self.name
    }
}

/// The pipe's flags: duplex, overlapped (tokio needs it), byte mode.
fn open_mode(first: bool) -> u32 {
    let mut m = FS::PIPE_ACCESS_DUPLEX | FS::FILE_FLAG_OVERLAPPED;
    if first {
        m |= FS::FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    m
}

/// Create the first instance of the pipe for `dir` (see the module docs).
/// Needs no runtime: [`serve`] takes it over.
pub fn bind(dir: &Path, policy: &Policy) -> Result<Bound, BindError> {
    prepare_dir(dir, policy.group)?;
    let name = socket_path(dir);
    let lock_path = dir.join(LOCK_NAME);
    let lock = match LockFile::try_acquire(&lock_path) {
        Ok(l) => l,
        Err(LockError::Busy(p)) => {
            return Err(BindError::Running {
                path: name.clone(),
                holder: read_holder(&p).map(|h| format!(" ({h})")).unwrap_or_default(),
            })
        }
        Err(e) => return Err(BindError::Io(e.to_string())),
    };
    if let Err(e) = lock.record(&Holder::current(dir)) {
        debug!("cannot record the holder in {}: {e}", lock_path.display());
    }
    let me = current_user().map_err(|e| BindError::Io(format!("reading this user: {e}")))?;
    let sd = SecurityDescriptor::from_sddl(&owner_only_sddl(&me))
        .map_err(|e| BindError::Io(format!("the control pipe's security: {e}")))?;
    let attrs = sd.attributes();
    let w = livesync_engine::platform::windows::wide(&name);
    // SAFETY: valid name and attributes (pointing at `sd`, alive here).
    let h = unsafe {
        P::CreateNamedPipeW(
            w.as_ptr(),
            open_mode(true),
            P::PIPE_TYPE_BYTE | P::PIPE_READMODE_BYTE | P::PIPE_WAIT | P::PIPE_REJECT_REMOTE_CLIENTS,
            P::PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            0,
            &attrs,
        )
    };
    if h == F::INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error().map(|c| c as u32) {
            // Someone has the name: another service (with another lock
            // folder spelling), or a process sitting on it, maybe another
            // user's (see the module docs).
            Some(F::ERROR_ACCESS_DENIED) | Some(F::ERROR_PIPE_BUSY) => BindError::Running {
                path: name.clone(),
                holder: " (another process has the pipe: another lsync service, or a program of another user's that took the name first)".into(),
            },
            _ => BindError::Io(format!("creating {}: {e}", name.display())),
        });
    }
    // SAFETY: a fresh, owned handle.
    let first = unsafe { OwnedHandle::from_raw_handle(h) };
    Ok(Bound {
        first,
        name,
        sd,
        _lock: lock,
    })
}

/// Serve the pipe until `shutdown` turns true. Must run on the runtime.
pub async fn serve(bound: Bound, service: Arc<Service>, policy: Policy, mut shutdown: watch::Receiver<bool>) {
    let Bound { first, name, sd, _lock } = bound;
    // SAFETY: an overlapped pipe instance we own, handed over whole.
    let mut server = match unsafe { NamedPipeServer::from_raw_handle(first.into_raw_handle()) } {
        Ok(s) => s,
        Err(e) => {
            warn!("the control pipe cannot be served: {e}");
            return;
        }
    };
    let policy = Arc::new(policy);
    info!("control pipe at {}", name.display());
    loop {
        tokio::select! {
            connected = server.connect() => {
                if let Err(e) = connected {
                    warn!("control pipe: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                // The next instance before this one is handed off, so a
                // client never finds the name gone.
                let next = {
                    let mut attrs = sd.attributes();
                    // SAFETY: the attributes point at `sd`, alive here.
                    unsafe {
                        ServerOptions::new()
                            .reject_remote_clients(true)
                            .create_with_security_attributes_raw(&name, (&mut attrs as *mut _) as *mut std::ffi::c_void)
                    }
                };
                let next = match next {
                    Ok(n) => n,
                    Err(e) => {
                        warn!("control pipe: cannot make the next instance: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let client = std::mem::replace(&mut server, next);
                let admitted = client_pid(&client).map_err(|e| format!("a client whose process cannot be named ({e})")).and_then(|pid| policy.admits_process(pid));
                let (read, write) = tokio::io::split(client);
                tokio::spawn(connection(read, write, admitted, service.clone()));
            },
            _ = shutdown.changed() => break,
        }
    }
    drop(server);
    drop(_lock);
}

fn client_pid(p: &NamedPipeServer) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: a valid pipe handle and an out-pointer.
    if unsafe { P::GetNamedPipeClientProcessId(p.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// Open the pipe at `path` as a client. `Ok(None)` when there is no service
/// there (no pipe, or one this user may not open); `Err` when the process
/// behind it is not this user's.
pub(super) fn connect(path: &Path) -> Result<Option<Box<dyn Conn>>, ClientError> {
    let name = path.as_os_str();
    let mut tries = 0;
    let file = loop {
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FS::FILE_FLAG_OVERLAPPED)
            .security_qos_flags(FS::SECURITY_IDENTIFICATION)
            .open(name);
        match opened {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(F::ERROR_PIPE_BUSY as i32) && tries < 10 => {
                tries += 1;
                let w = livesync_engine::platform::windows::wide(name);
                // SAFETY: a valid name.
                unsafe { P::WaitNamedPipeW(w.as_ptr(), 500) };
            }
            Err(e) => {
                debug!("no lsync service at {}: {e}", path.display());
                return Ok(None);
            }
        }
    };
    let mut pid = 0u32;
    // SAFETY: a valid pipe handle and an out-pointer.
    if unsafe { P::GetNamedPipeServerProcessId(file.as_raw_handle(), &mut pid) } == 0 {
        debug!(
            "no server process for {}: {}",
            path.display(),
            io::Error::last_os_error()
        );
        return Ok(None);
    }
    let me = current_user().map_err(|e| ClientError::Io(format!("reading this user: {e}")))?;
    match process_user(pid) {
        Ok(u) if u == me => {}
        Ok(u) => {
            return Err(ClientError::Unsafe(format!(
                "the process behind {} (pid {pid}) runs as {}, not as this user; not using it",
                path.display(),
                account_name(&u.to_string_sid())
            )))
        }
        Err(e) => {
            return Err(ClientError::Unsafe(format!(
                "the process behind {} (pid {pid}) cannot be checked ({e}); not using it",
                path.display()
            )))
        }
    }
    Ok(Some(Box::new(PipeConn::new(file.into())?)))
}

/// A client's end of the pipe, with overlapped reads and writes so each
/// can give up after a time (a synchronous pipe handle cannot read and
/// write at once, nor time out).
struct PipeConn {
    h: OwnedHandle,
    event: OwnedHandle,
    buf: Vec<u8>,
}

impl PipeConn {
    fn new(h: OwnedHandle) -> Result<PipeConn, ClientError> {
        // SAFETY: a manual-reset event, unnamed.
        let ev = unsafe { T::CreateEventW(null_mut(), 1, 0, null_mut()) };
        if ev.is_null() {
            return Err(ClientError::Io(format!("an event: {}", io::Error::last_os_error())));
        }
        Ok(PipeConn {
            h,
            event: unsafe { OwnedHandle::from_raw_handle(ev) },
            buf: Vec::new(),
        })
    }

    /// One overlapped read or write of `data`, giving up after `wait`.
    /// `Ok(0)` from a read: the other end closed the pipe.
    fn overlapped(&mut self, write: bool, data: *mut u8, len: u32, wait: Option<Duration>) -> io::Result<usize> {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = self.event.as_raw_handle();
        // SAFETY: `data` is valid for `len` bytes and `ov` for the whole
        // operation: it is waited for (or cancelled and waited for) below.
        unsafe { T::ResetEvent(ov.hEvent) };
        let h = self.h.as_raw_handle();
        let ok = unsafe {
            if write {
                FS::WriteFile(h, data, len, null_mut(), &mut ov)
            } else {
                FS::ReadFile(h, data, len, null_mut(), &mut ov)
            }
        };
        let mut n = 0u32;
        if ok == 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|c| c as u32) {
                Some(F::ERROR_IO_PENDING) => {
                    let ms = wait.map_or(T::INFINITE, |w| w.as_millis().clamp(1, u32::MAX as u128 - 1) as u32);
                    let r = unsafe { T::WaitForSingleObject(ov.hEvent, ms) };
                    if r == F::WAIT_TIMEOUT {
                        unsafe { CancelIoEx(h, &ov) };
                        // Wait for the cancel (or a completion that won the race).
                        if unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } != 0 {
                            return Ok(n as usize);
                        }
                        let e = io::Error::last_os_error();
                        if e.raw_os_error() == Some(F::ERROR_OPERATION_ABORTED as i32) {
                            return Err(io::Error::from(io::ErrorKind::TimedOut));
                        }
                        return Err(e);
                    }
                }
                Some(F::ERROR_BROKEN_PIPE) | Some(F::ERROR_PIPE_NOT_CONNECTED) if !write => return Ok(0),
                _ => return Err(e),
            }
        }
        if unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } == 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error().map(|c| c as u32) {
                Some(F::ERROR_BROKEN_PIPE) | Some(F::ERROR_PIPE_NOT_CONNECTED) if !write => Ok(0),
                _ => Err(e),
            };
        }
        Ok(n as usize)
    }
}

impl Conn for PipeConn {
    fn write_all_within(&mut self, buf: &[u8], wait: Duration) -> io::Result<()> {
        let end = std::time::Instant::now() + wait;
        let mut rest = buf.to_vec();
        while !rest.is_empty() {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            let n = self.overlapped(true, rest.as_mut_ptr(), rest.len() as u32, Some(left))?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            rest.drain(..n);
        }
        Ok(())
    }

    fn read_line_within(&mut self, out: &mut Vec<u8>, wait: Option<Duration>) -> io::Result<usize> {
        let end = wait.map(|w| std::time::Instant::now() + w);
        let mut taken = 0;
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                out.extend(self.buf.drain(..=i));
                return Ok(taken + i + 1);
            }
            taken += self.buf.len();
            out.append(&mut self.buf);
            let left = match end {
                Some(e) => {
                    let l = e.saturating_duration_since(std::time::Instant::now());
                    if l.is_zero() {
                        return Err(io::Error::from(io::ErrorKind::TimedOut));
                    }
                    Some(l)
                }
                None => None,
            };
            let mut chunk = vec![0u8; 16 * 1024];
            let n = self.overlapped(false, chunk.as_mut_ptr(), chunk.len() as u32, left)?;
            if n == 0 {
                return Ok(taken);
            }
            chunk.truncate(n);
            self.buf = chunk;
        }
    }
}

// SAFETY: the handles are owned and used from one thread at a time (`&mut self`).
unsafe impl Send for PipeConn {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_names_are_per_user_and_per_folder() {
        let a = socket_path(Path::new(r"C:\x\run"));
        let b = socket_path(Path::new(r"C:\X\Run\"));
        assert_eq!(a, b, "one folder, however spelt");
        assert_ne!(a, socket_path(Path::new(r"C:\y\run")));
        let s = a.to_string_lossy().into_owned();
        assert!(s.starts_with(r"\\.\pipe\lsync.S-1-"), "{s}");
        if let Some(d) = default_dir() {
            let def = socket_path(&d).to_string_lossy().into_owned();
            assert_eq!(def, format!("{PIPE_PREFIX}{}", user_sid()));
        }
    }

    #[test]
    fn only_the_own_user_is_admitted() {
        let p = Policy::own_user();
        assert!(p.admits_process(std::process::id()).is_ok());
        let other = Policy {
            user: "S-1-5-18".into(),
            group: None,
        };
        let e = other.admits_process(std::process::id()).unwrap_err();
        assert!(e.contains(&format!("process {}", std::process::id())), "{e}");
    }
}
