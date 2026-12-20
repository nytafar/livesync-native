//! The Windows service: what the logon task runs (`lsync service run`),
//! and how `lsync service` stops it and sees whether it runs.
//!
//! Task Scheduler starts a program at logon, but does not start it again
//! when it exits with an error (its "restart on failure" covers only a
//! program that could not be started), keeps no log, and gives a console
//! program a window. So the task runs this supervisor under a console host
//! without a window (`conhost.exe --headless`), and the supervisor does
//! what systemd's `Restart=on-failure` and launchd's `KeepAlive` do:
//!
//! - it runs `lsync serve` with its output appended to
//!   `%LOCALAPPDATA%\lsync\logs\lsync.log` (moved to `lsync.log.1` when it
//!   passes 10 MiB, at a start);
//! - after a failure (any exit but 0) it waits [`RESTART_SECS`] and starts
//!   it again; a clean stop (exit 0) ends the supervisor too;
//! - one supervisor per user and session (a named mutex), which is also
//!   how `lsync service status` tells that it runs;
//! - `lsync service uninstall` (and a reinstall) stop it through a named
//!   event: the supervisor sets `lsync serve`'s own stop event (or sends it
//!   a Ctrl+Break), which stops it as SIGTERM does, and waits for it;
//! - `lsync serve` runs in a job object that ends with the supervisor, so
//!   ending the task (`schtasks /End`) never leaves it running alone.
//!
//! At sign-out Windows ends both (the engine's locks die with the
//! process); at the next sign-in the task starts them again.

/// How long the supervisor waits before it starts `lsync serve` again after
/// a failure, as `RestartSec=10` and `ThrottleInterval` do elsewhere.
pub const RESTART_SECS: u64 = 10;
use anyhow::{anyhow, Context, Result};
use livesync_engine::platform::windows::{current_user, named_mutex, wide, NamedMutexError};
use std::io::Write;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation as F;
use windows_sys::Win32::System::Console as C;
use windows_sys::Win32::System::JobObjects as J;
use windows_sys::Win32::System::Threading as T;

/// The log moves aside at a start once it is this large.
const LOG_LIMIT: u64 = 10 * 1024 * 1024;
/// How long a stopping `lsync serve` gets before it is ended.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// How long `lsync service` waits for a supervisor to stop.
pub const SUPERVISOR_STOP_WAIT: Duration = Duration::from_secs(40);

fn sid() -> String {
    current_user()
        .map(|s| s.to_string_sid())
        .unwrap_or_else(|_| "unknown".into())
}

/// The supervisor's mutex and stop event: one per user, in the session's
/// namespace.
fn names() -> (String, String) {
    let s = sid();
    (
        format!("Local\\lsync-service-{s}"),
        format!("Local\\lsync-service-stop-{s}"),
    )
}

/// Where the service's log goes.
pub fn log_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("lsync").join("logs"))
}

/// Whether a supervisor runs for this user in this session.
pub fn running() -> bool {
    let w = wide(names().0);
    // SAFETY: a valid name; the handle is closed at once.
    let h = unsafe { T::OpenMutexW(windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE, 0, w.as_ptr()) };
    if h.is_null() {
        return false;
    }
    unsafe { F::CloseHandle(h) };
    true
}

/// Ask a running supervisor to stop, and wait for it. `None` when none
/// runs; `Some(false)` when it did not stop within `wait`.
pub fn stop_running(wait: Duration) -> Option<bool> {
    let w = wide(names().1);
    // SAFETY: a valid name.
    let h = unsafe { T::OpenEventW(T::EVENT_MODIFY_STATE, 0, w.as_ptr()) };
    if h.is_null() {
        return running().then_some(false);
    }
    // SAFETY: an event handle we own.
    let h = unsafe { OwnedHandle::from_raw_handle(h) };
    unsafe { T::SetEvent(h.as_raw_handle()) };
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if !running() {
            return Some(true);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Some(!running())
}

/// The stop event, for the console handler.
static STOP: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(null_mut());
/// Set once `lsync serve` ended for good, for the console handler.
static DONE: AtomicBool = AtomicBool::new(false);

/// Ctrl+C, Ctrl+Break, closing the console, sign-out and shutdown: stop
/// (`lsync serve` has its own handler too). For the last three Windows
/// ends the process when this returns, so it waits a little for `lsync
/// serve` to finish first (the job would end it with the supervisor).
unsafe extern "system" fn on_console(kind: u32) -> i32 {
    let ev = STOP.load(Ordering::SeqCst);
    if !ev.is_null() {
        unsafe { T::SetEvent(ev) };
    }
    if matches!(
        kind,
        C::CTRL_CLOSE_EVENT | C::CTRL_LOGOFF_EVENT | C::CTRL_SHUTDOWN_EVENT
    ) {
        let end = Instant::now() + Duration::from_secs(4);
        while !DONE.load(Ordering::SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    1
}

/// A line in the log, with the time in UTC as `lsync serve`'s own lines
/// have it, so the two read in order.
fn note(log: &Path, msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "{} lsync service: {msg}", utc_timestamp());
    }
}

/// Now, as `2026-01-31T12:00:00.000Z`.
fn utc_timestamp() -> String {
    // SAFETY: SYSTEMTIME is plain data; GetSystemTime fills it.
    let mut t: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetSystemTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Move a large log aside (one old log kept).
fn rotate(log: &Path) {
    if std::fs::metadata(log).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let old = log.with_extension("log.1");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(log, &old);
    }
}

fn job() -> Result<OwnedHandle> {
    // SAFETY: an unnamed job with default security.
    let h = unsafe { J::CreateJobObjectW(null(), null()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error()).context("creating a job object");
    }
    // SAFETY: a fresh handle we own.
    let job = unsafe { OwnedHandle::from_raw_handle(h) };
    let mut info: J::JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = J::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the structure and its size.
    let ok = unsafe {
        J::SetInformationJobObject(
            job.as_raw_handle(),
            J::JobObjectExtendedLimitInformation,
            (&info as *const J::JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<J::JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("setting up the job object");
    }
    Ok(job)
}

/// How one run of `lsync serve` ended.
enum Ended {
    /// It exited with this code.
    Exited(u32),
    /// A stop was asked for; it was stopped.
    Stopped,
}

fn wait_either(child: &std::process::Child, stop: &OwnedHandle, wait: Option<Duration>) -> Option<bool> {
    let handles = [child.as_raw_handle(), stop.as_raw_handle()];
    let ms = wait.map_or(T::INFINITE, |w| w.as_millis().min(u32::MAX as u128 - 1) as u32);
    // SAFETY: two valid handles.
    let r = unsafe { T::WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) };
    match r {
        F::WAIT_OBJECT_0 => Some(true),
        x if x == F::WAIT_OBJECT_0 + 1 => Some(false),
        _ => None,
    }
}

fn run_once(
    log: &Path,
    args: &[String],
    env: &[(String, String)],
    job: &OwnedHandle,
    stop: &OwnedHandle,
) -> Result<Ended> {
    rotate(log);
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    let err = out.try_clone()?;
    let exe = std::env::current_exe().context("finding this lsync binary")?;
    let mut child = std::process::Command::new(&exe)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        // Its own process group: a Ctrl+Break reaches it alone.
        .creation_flags(T::CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    // SAFETY: valid job and process handles.
    if unsafe { J::AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
        note(
            log,
            &format!(
                "could not tie lsync serve to the supervisor ({}); it may outlive it",
                std::io::Error::last_os_error()
            ),
        );
    }
    note(log, &format!("started lsync serve (pid {})", child.id()));
    match wait_either(&child, stop, None) {
        Some(true) | None => {}
        Some(false) => {
            note(log, "stopping lsync serve");
            // Its stop event; Ctrl+Break (same console) if it has none yet.
            let by_event = livesync_engine::platform::windows::set_event(
                &livesync_engine::platform::windows::stop_event_name(child.id()),
            )
            .unwrap_or(false);
            // SAFETY: no preconditions; the child is in its own group.
            let sent = by_event || unsafe { C::GenerateConsoleCtrlEvent(C::CTRL_BREAK_EVENT, child.id()) } != 0;
            let stopped = sent && wait_either(&child, stop, Some(STOP_WAIT)) == Some(true);
            if !stopped {
                note(log, "lsync serve did not stop in time; ending it");
                let _ = child.kill();
            }
            let _ = child.wait();
            return Ok(Ended::Stopped);
        }
    }
    let status = child.wait()?;
    Ok(Ended::Exited(status.code().map_or(1, |c| c as u32)))
}

/// `lsync service run`: supervise `lsync serve` (see the module docs).
/// `global` are the arguments that go before `serve` (`--config FILE`).
pub fn supervise(global: &[String], env: &[(String, String)]) -> Result<u8> {
    let dir = log_dir().ok_or_else(|| anyhow!("LOCALAPPDATA is not set, so the service has no place for its log"))?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let log = dir.join("lsync.log");
    let (mutex_name, stop_name) = names();
    let _one = match named_mutex(&mutex_name) {
        Ok(m) => m,
        Err(NamedMutexError::Busy) => {
            note(&log, "already running for this user; this one exits");
            return Ok(0);
        }
        Err(NamedMutexError::Unavailable(e)) => return Err(e).context("the supervisor's mutex"),
    };
    let w = wide(&stop_name);
    // SAFETY: an auto-reset event, not set, by name.
    let h = unsafe { T::CreateEventW(null(), 0, 0, w.as_ptr()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error()).context("the supervisor's stop event");
    }
    // SAFETY: a fresh handle we own.
    let stop = unsafe { OwnedHandle::from_raw_handle(h) };
    STOP.store(stop.as_raw_handle(), Ordering::SeqCst);
    // SAFETY: a handler with the right signature, for the process's life.
    unsafe { C::SetConsoleCtrlHandler(Some(on_console), 1) };
    let job = job()?;
    let mut args: Vec<String> = global.to_vec();
    args.push("serve".into());
    note(&log, &format!("supervisor started (pid {})", std::process::id()));
    let code = loop {
        match run_once(&log, &args, env, &job, &stop) {
            Ok(Ended::Stopped) => {
                note(&log, "stopped");
                break 0;
            }
            Ok(Ended::Exited(0)) => {
                note(&log, "lsync serve stopped; the supervisor ends too");
                break 0;
            }
            Ok(Ended::Exited(c)) => {
                note(
                    &log,
                    &format!("lsync serve exited with code {c}; starting it again in {RESTART_SECS} s"),
                );
            }
            Err(e) => {
                note(&log, &format!("{e:#}; trying again in {RESTART_SECS} s"));
            }
        }
        // SAFETY: a valid event handle.
        if unsafe { T::WaitForSingleObject(stop.as_raw_handle(), (RESTART_SECS * 1000) as u32) } == F::WAIT_OBJECT_0 {
            note(&log, "stopped");
            break 0;
        }
    };
    DONE.store(true, Ordering::SeqCst);
    Ok(code)
}

/// The last `lines` lines of the log, and with `follow` what is appended
/// to it after (across a move aside), until interrupted.
pub fn show_log(log: &Path, lines: usize, follow: bool) -> Result<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(log).with_context(|| format!("no log yet at {}", log.display()))?;
    let len = f.metadata()?.len();
    // Enough of the end for `lines` lines of a usual length.
    let back = (lines as u64 * 400).max(64 * 1024).min(len);
    f.seek(SeekFrom::Start(len - back))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = text.lines().collect();
    let mut out = std::io::stdout().lock();
    for l in &all[all.len().saturating_sub(lines)..] {
        writeln!(out, "{l}")?;
    }
    out.flush()?;
    drop(out);
    if !follow {
        return Ok(0);
    }
    let mut pos = len;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
        if now < pos {
            // Moved aside: the new log from its start.
            f = match std::fs::File::open(log) {
                Ok(f) => f,
                Err(_) => continue,
            };
            pos = 0;
        }
        if now > pos {
            f.seek(SeekFrom::Start(pos))?;
            let mut chunk = Vec::new();
            f.read_to_end(&mut chunk)?;
            pos += chunk.len() as u64;
            let mut out = std::io::stdout().lock();
            out.write_all(&chunk)?;
            out.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_supervisor_logs_in_utc_as_serve_does() {
        let t = utc_timestamp();
        // 2026-01-31T12:00:00.000Z
        assert_eq!(t.len(), 24, "{t}");
        assert!(
            t.ends_with('Z') && t.as_bytes()[10] == b'T' && t.as_bytes()[19] == b'.',
            "{t}"
        );
    }

    #[test]
    fn the_log_moves_aside_only_when_large() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("lsync.log");
        std::fs::write(&log, "small\n").unwrap();
        rotate(&log);
        assert!(log.exists());
        let f = std::fs::File::create(&log).unwrap();
        f.set_len(LOG_LIMIT + 1).unwrap();
        drop(f);
        rotate(&log);
        assert!(!log.exists());
        assert!(d.path().join("lsync.log.1").exists());
    }

    #[test]
    fn no_supervisor_is_none_to_stop() {
        // This user's supervisor is not running in the test session (an
        // installed one would be, which the test then leaves alone).
        if !running() {
            assert_eq!(stop_running(Duration::from_millis(10)), None);
        }
    }
}
