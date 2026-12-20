//! `lsync serve` (every enabled vault in `lsync.toml`, or one) and
//! `lsync daemon` (one vault, from any settings): one process, one runtime,
//! one log, the control socket (spec D6, D7).
//!
//! Signals: SIGHUP rereads the config (as the `reload` method does),
//! SIGUSR1 is "sync now" for every vault, SIGTERM and SIGINT stop.
//!
//! Windows has no such signals: `lsync reload` and `lsync sync-now` do
//! what SIGHUP and SIGUSR1 do, through the control pipe, and Ctrl+C,
//! Ctrl+Break (which the logon task's supervisor sends to stop it) and a
//! closed console stop it as SIGTERM does. So does the named event
//! `Local\lsync-stop-<pid>`, which any process of the same user can set
//! without sharing its console (`kill -TERM <pid>`'s twin; the logon task's
//! supervisor stops it so), and sign-out and shutdown set it: Windows
//! tells those to a hidden window ([`crate::winservice::on_session_end`]),
//! not to the console, since lsync loads user32.

use crate::config::Setup;
use crate::sdnotify::{self, Notifier};
use anyhow::{anyhow, bail, Result};
use livesync_host::control::{self, BindError, Kind, Policy};
use livesync_host::notify::{self, Notifier as DesktopNotifier};
use livesync_host::service::{ConfigSource, FixedSource, Planned, Service, Source};
use livesync_host::{Host, RunConfig};
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};
use tracing::{info, warn};

/// `lsync serve`'s own options.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ServeOpts {
    /// With --system: also let the members of this group use the control
    /// socket (the directory becomes 0750 and the socket 0660, both owned by
    /// the group)
    #[arg(long, value_name = "GROUP")]
    pub socket_group: Option<String>,
    /// Desktop notifications (notify-send on Linux, osascript on macOS, a
    /// toast on Windows) for
    /// a safety stop, the upstream stop, a remote lock, new conflicts and a
    /// vault that keeps failing: once each time one starts, never again
    /// while it holds
    #[arg(long, env = "LSYNC_NOTIFY")]
    pub notify: bool,
    /// Notify through this program instead, run as PROGRAM -- TITLE BODY
    /// with LSYNC_NOTIFY_KIND, LSYNC_NOTIFY_VAULT, LSYNC_NOTIFY_URGENCY,
    /// LSYNC_NOTIFY_TITLE and LSYNC_NOTIFY_BODY set (implies --notify; a
    /// Windows .cmd/.bat gets line breaks in TITLE and BODY as spaces)
    #[arg(long, env = "LSYNC_NOTIFY_COMMAND", value_name = "PROGRAM")]
    pub notify_command: Option<std::path::PathBuf>,
}

impl ServeOpts {
    /// The notifier asked for, if any.
    fn notifier(&self) -> Option<Arc<dyn DesktopNotifier>> {
        match &self.notify_command {
            Some(p) => Some(Arc::new(notify::Program::new(p.clone()))),
            None if self.notify => Some(Arc::new(notify::Desktop::new())),
            None => None,
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("lsync")
        .enable_all()
        .build()?)
}

#[cfg(unix)]
async fn recv(s: &mut Option<Signal>) {
    match s {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// The status line the service manager shows ("2 of 3 vault(s) running").
fn status_line(svc: &Service) -> String {
    let running = svc.host().active();
    let all = svc.names();
    if running.is_empty() {
        format!("0 of {} vault(s) running", all.len())
    } else {
        format!(
            "{} of {} vault(s) running: {}",
            running.len(),
            all.len(),
            running.join(", ")
        )
    }
}

/// Windows: run until Ctrl+C, Ctrl+Break, the console closes, or the user
/// signs out or the system shuts down (see the module docs).
#[cfg(windows)]
async fn signals(_svc: &Arc<Service>, _notify: &Option<Arc<Notifier>>) {
    use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_logoff, ctrl_shutdown};
    // Each listener in its own future; one that cannot be set up waits forever.
    macro_rules! on {
        ($make:expr) => {
            async {
                match $make {
                    Ok(mut s) => {
                        s.recv().await;
                    }
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        };
    }
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let name = livesync_engine::platform::windows::stop_event_name(std::process::id());
    match livesync_engine::platform::windows::NamedEvent::create(&name) {
        // A thread of its own (not the runtime's blocking pool, which a
        // shutdown would wait for): it waits as long as the process runs.
        Ok(ev) => {
            std::thread::spawn(move || {
                if ev.wait(None) {
                    let _ = stop_tx.send(());
                }
            });
        }
        Err(e) => warn!("no stop event {name}: {e}"),
    }
    let stop_event = async {
        if stop_rx.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    if let Err(e) = crate::winservice::on_session_end(crate::winservice::serve_stop, crate::winservice::serve_done) {
        warn!("sign-out and shutdown will end lsync without a clean stop: {e:#}");
    }
    let why = tokio::select! {
        _ = stop_event => "a stop request (or sign-out or shutdown)",
        _ = tokio::signal::ctrl_c() => "Ctrl+C",
        _ = on!(ctrl_break()) => "Ctrl+Break",
        _ = on!(ctrl_close()) => "the console closed",
        // Only without user32 loaded; kept for that case.
        _ = on!(ctrl_logoff()) => "sign-out",
        _ = on!(ctrl_shutdown()) => "shutdown",
    };
    info!("{why}: shutting down");
}

/// Run until SIGTERM or SIGINT, reloading on SIGHUP and nudging on SIGUSR1.
#[cfg(unix)]
async fn signals(svc: &Arc<Service>, notify: &Option<Arc<Notifier>>) {
    let reloads = Arc::new(sdnotify::Reloads::default());
    let mut term = signal(SignalKind::terminate()).ok();
    let mut hup = signal(SignalKind::hangup()).ok();
    let mut usr1 = signal(SignalKind::user_defined1()).ok();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = recv(&mut term) => break,
            _ = recv(&mut hup) => {
                info!("SIGHUP: rereading the config");
                let s = svc.clone();
                let n = notify.clone();
                let r = reloads.clone();
                // On its own task: a reload may wait for a running command.
                // The manager hears RELOADING=1 when the first of
                // overlapping reloads starts, READY=1 when the last ends.
                tokio::spawn(async move {
                    if r.begin() {
                        if let Some(n) = &n {
                            n.reloading();
                        }
                    }
                    if let Err(e) = s.reload().await {
                        warn!("reload: {e}");
                    }
                    if r.end() {
                        if let Some(n) = &n {
                            n.ready(&status_line(&s));
                        }
                    }
                });
            }
            _ = recv(&mut usr1) => {
                info!("SIGUSR1: reconnecting and rescanning");
                let _ = svc.sync_now(None);
            }
        }
    }
    info!("shutting down");
}

/// How long READY=1 waits for the vaults' first starts: below systemd's
/// default start timeout (90 s), so a slow disk never fails the unit.
const READY_WAIT: Duration = Duration::from_secs(60);

/// `WATCHDOG=1` at half the unit's `WatchdogSec=`, each after the
/// service's vault locks could be taken: a runtime that stops scheduling
/// tasks, or a vault stuck holding a lock, gets the service restarted.
fn spawn_watchdog(svc: &Arc<Service>, notify: &Option<Arc<Notifier>>) -> Option<tokio::task::JoinHandle<()>> {
    let n = notify.clone()?;
    let every = sdnotify::watchdog_interval()?;
    info!("watchdog: pinging the service manager every {every:?}");
    let s = svc.clone();
    let alive = Arc::new(move || {
        let _ = s.names();
        let _ = s.host().active();
    });
    Some(sdnotify::spawn_watchdog(n, every, alive))
}

/// How often a vault waiting for a locked keyring is tried again.
const KEYRING_RETRY: Duration = Duration::from_secs(20);

/// Reread the config while a vault waits for the keyring (spec D13): once
/// it is unlocked, the vault starts. Vaults that did not change are left
/// alone by a reload.
fn spawn_keyring_retry(svc: &Arc<Service>) -> tokio::task::JoinHandle<()> {
    let svc = svc.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(KEYRING_RETRY);
        tick.tick().await;
        loop {
            tick.tick().await;
            if svc.waiting_for_secrets() {
                info!("a vault waits for the keyring; trying again");
                if let Err(e) = svc.reload().await {
                    warn!("reload: {e}");
                }
            }
        }
    })
}

/// Serve the socket (when bound) and the vaults until a stop signal.
async fn run(
    svc: Arc<Service>,
    bound: Option<control::Bound>,
    policy: Policy,
    notifier: Option<Arc<dyn DesktopNotifier>>,
) {
    let notify = Notifier::from_env().map(Arc::new);
    let watchdog = spawn_watchdog(&svc, &notify);
    let keyring = spawn_keyring_retry(&svc);
    let activity = svc.spawn_activity();
    let notifications = match notifier {
        Some(n) => {
            info!("desktop notifications are on");
            // What the service shows now is not news: only changes are told.
            let events = svc.subscribe();
            let weak = Arc::downgrade(&svc);
            let status: notify::StatusReader = Arc::new(move || weak.upgrade()?.status(None).ok());
            let s = status.clone();
            let now = tokio::task::spawn_blocking(move || s()).await;
            let watch = match now {
                Ok(Some(st)) => notify::Watch::knowing(&st),
                _ => notify::Watch::new(),
            };
            Some(notify::spawn(events, watch, n, status))
        }
        None => None,
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let server = bound.map(|b| tokio::spawn(control::serve(b, svc.clone(), policy, stop_rx)));
    // READY=1 for a `Type=notify` unit: every vault's first start is
    // decided (it runs, or its supervisor retries it) and the socket accepts.
    if !svc.wait_settled(READY_WAIT).await {
        warn!("some vaults are still starting after {READY_WAIT:?}; ready anyway");
    }
    let status = status_line(&svc);
    info!("ready: {status}");
    if let Some(n) = &notify {
        n.ready(&status);
    }
    signals(&svc, &notify).await;
    if let Some(n) = &notify {
        n.stopping();
    }
    keyring.abort();
    let _ = stop_tx.send(true);
    if let Some(s) = server {
        let _ = s.await;
    }
    svc.shutdown().await;
    #[cfg(windows)]
    crate::winservice::SERVE_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
    activity.abort();
    if let Some(n) = notifications {
        n.abort();
    }
    if let Some(w) = watchdog {
        w.abort();
    }
}

fn policy(opts: &ServeOpts) -> Result<Policy> {
    let mut p = Policy::own_user();
    if let Some(g) = &opts.socket_group {
        p.group = Some(control::group_id(g).map_err(|e| anyhow!(e))?);
    }
    Ok(p)
}

/// `lsync serve [--vault NAME]`.
pub fn serve(ctx: &Setup, only: Option<String>, opts: &ServeOpts, version: &str) -> Result<u8> {
    if !ctx.config_file.exists() {
        bail!(
            "`lsync serve` runs the vaults in {}, and there is none; add one with `lsync vault add` (or run one vault from flags with `lsync daemon`)",
            ctx.config_file.display()
        );
    }
    if !ctx.is_accounts_file()? {
        bail!(
            "{} is a profile file; `lsync serve` runs the vaults of an lsync.toml. Run it with `lsync daemon`",
            ctx.config_file.display()
        );
    }
    let path = std::path::absolute(&ctx.config_file)?;
    let source = ConfigSource {
        path,
        dirs: ctx.dirs.clone(),
        secrets: ctx.secrets(),
        only: only.clone(),
    };
    // Refuse before anything starts when the config is unusable, or has no
    // such vault (later, a vault gone from the file is stopped instead).
    let vaults = source.load().map_err(|e| anyhow!(e))?;
    if let Some(n) = &only {
        if !vaults.iter().any(|v| &v.name == n) {
            bail!("no vault named {n:?} in {}", ctx.config_file.display());
        }
    }
    if opts.socket_group.is_some() && !ctx.system {
        bail!("--socket-group is for the system service: `lsync --system serve --socket-group GROUP`");
    }
    let kind = if ctx.system { Kind::System } else { Kind::User };
    let policy = policy(opts)?;
    let dir = control::service_dir(kind).map_err(|e| anyhow!(e))?;
    let bound = control::bind(&dir, &policy)?;
    let rt = runtime()?;
    rt.block_on(async {
        let host = Arc::new(Host::on_runtime(tokio::runtime::Handle::current()));
        host.allow_hidden_state();
        let svc = Service::new(host, Box::new(source), version);
        let report = svc.reload().await.map_err(|e| anyhow!(e.message))?;
        for f in &report.failed {
            warn!("vault {}: not running: {}", f.vault, f.message);
        }
        if svc.names().is_empty() {
            warn!("no vaults in the config yet; `lsync vault add` adds one, and this service picks it up");
        }
        run(svc, Some(bound), policy, opts.notifier()).await;
        Ok(0)
    })
}

/// `lsync daemon`: one vault, whatever its settings came from. Its first
/// start must succeed (or the command fails, as it always did); after that
/// the vault is supervised like the service's. The control socket is taken
/// when it is free; when another service holds it, the daemon runs without.
pub fn daemon(planned: Planned, version: &str) -> Result<u8> {
    let name = planned.name.clone();
    let bound = match control::service_dir(Kind::User).map_err(BindError::Unsafe) {
        Ok(dir) => match control::bind(&dir, &Policy::own_user()) {
            Ok(b) => Some(b),
            Err(e @ BindError::Running { .. }) => {
                info!("{e}; this daemon runs without a control socket");
                None
            }
            Err(e) => {
                warn!("no control socket: {e}");
                None
            }
        },
        Err(e) => {
            info!("no control socket: {e}");
            None
        }
    };
    let source = FixedSource {
        vaults: vec![planned],
        description: "the command line (lsync daemon)".into(),
    };
    let rt = runtime()?;
    rt.block_on(async {
        let host = Arc::new(Host::on_runtime(tokio::runtime::Handle::current()));
        host.allow_hidden_state();
        let svc = Service::new(host, Box::new(source), version);
        svc.reload().await.map_err(|e| anyhow!(e.message))?;
        if let Err(e) = svc.wait_started(&name).await {
            svc.shutdown().await;
            bail!("daemon: {e}");
        }
        run(svc, bound, Policy::own_user(), None).await;
        Ok(0)
    })
}

/// The one vault a daemon runs, from settings resolved by the CLI.
pub fn planned(cfg: RunConfig) -> Planned {
    Planned {
        name: cfg.id.clone(),
        account: None,
        enabled: true,
        folder: cfg.vault_path.clone(),
        state_dir: cfg.state_dir.clone(),
        run: Ok(cfg),
    }
}
