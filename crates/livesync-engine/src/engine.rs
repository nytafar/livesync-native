//! Gate evaluation, the pull loop, the daemons (pull-only and two-way) and
//! milestone registration. The push side lives in `push.rs`.

use crate::filters::{FilterSettings, Filters, IgnoreState, Verdict};
use crate::fsrules::{FsRules, PROBED_CHARS};
use crate::index::{FileRow, Index, LocalIssue, Origin, PendingRow, RevisionRow, State};
use crate::platform::{self, Holder, VaultLock, VaultLockError};
use crate::vaultfs::{self, DiskState, Expect, LockError, LockFile, RemoveOutcome, Trash, TrashMode, WriteError};
use futures::stream::{self, StreamExt};
use livesync_model::codec::{self, CodecError};
use livesync_model::doc::{classify_doc, Classified, MILESTONE_LOCAL_ID, SYNC_PARAMS_LOCAL_ID, VERSION_DOC_ID};
use livesync_model::gate::{self, Milestone, Refusal};
use livesync_model::milestone::{register_node, DeviceInfo};
use livesync_model::path::{is_internal_id, PathSkip};
use livesync_model::scope::Scope;
use livesync_model::splitter::SplitParams;
use livesync_model::{FileDoc, FileKind};
use livesync_remote::{Backoff, ChangeRow, ChangesQuery, Couch, DocFetch, Encryption, PutOutcome, RemoteError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify, Semaphore};
use tracing::{debug, info, warn};

use crate::activity::PullPhase;
use meta_keys as meta;

/// Keys used in the index `meta` table.
pub(crate) mod meta_keys {
    pub const SINCE: &str = "since";
    pub const REMOTE: &str = "remote";
    pub const NODE_ID: &str = "node_id";
    pub const CREATED: &str = "remote_created";
    pub const SALT: &str = "remote_pbkdf2salt";
    pub const TWEAKS: &str = "adopted_tweaks";
    pub const VERSION: &str = "remote_version";
    pub const LAST_GATE: &str = "last_gate";
    pub const LAST_GATE_OK: &str = "last_gate_ok_ms";
    pub const LAST_ERROR: &str = "last_error";
    pub const LAST_PULL: &str = "last_pull_ms";
    pub const REBUILD_AT: &str = "rebuild_detected_ms";
    pub const DAEMON_SEEN: &str = "daemon_heartbeat_ms";
    pub const VAULT: &str = "vault_path";
    /// The folder scope the index was last synced with (JSON).
    pub const SCOPE: &str = "scope";
    /// The probed filesystem rules (JSON).
    pub const FS_RULES: &str = "fs_rules";
    /// Which vault locks the last open took (`VaultLock::mode`), for status.
    pub const VAULT_LOCK: &str = "vault_lock";
    /// Set when a full fetch is owed: a fresh index, a rebuild seen on the
    /// remote, or an explicit `request_full_fetch`. Cleared by the two-way
    /// side once it caught up (after the quiet wait when one is owed) and
    /// registered; a read-only pull clears it only when neither a quiet wait
    /// nor a lock resolution is owed with it. While set, pushes refuse to run.
    pub const NEEDS_FETCH: &str = "needs_full_fetch";
    /// The milestone `created` value a lock was let through for (a full
    /// fetch was owed). Cleared once this node is marked resolved
    /// (`accepted_nodes`), which only the two-way side does, or once the
    /// milestone no longer locks us out. While set, pushes refuse to run.
    pub const RESOLVE_OWED: &str = "resolve_owed";
    /// A rebuild was seen: the refetch must wait until the remote stops
    /// changing before it counts as complete. `<ms> <description>`; shown
    /// by `status` while owed or running, cleared when the remote settled.
    pub const REBUILD_WAIT: &str = "rebuild_wait";
    /// Files a rebuilt (or refetched) database lacked and this device pushed
    /// back, since the last full fetch (JSON `OrphanRecord`). For `status`.
    pub const ORPHANS: &str = "rebuild_orphans";
    /// The first full push pass after a full fetch reconciles files that
    /// have no known revision (a fresh index next to an existing vault):
    /// there, a local copy older than a remote deletion of the same content
    /// is stale. Set with `needs_full_fetch`, cleared after that pass.
    pub const RECONCILE: &str = "reconcile_pending";
    /// When the node was last registered in the milestone.
    pub const REGISTERED: &str = "registered_ms";
    pub const LAST_PUSH: &str = "last_push_ms";
    /// A safety stop that needs a human (for example a mass deletion).
    pub const SAFETY_STOP: &str = "safety_stop";
    /// The documents a mass-delete stop refused to delete (JSON list of
    /// IDs): what `allow_mass_delete_once` lets through, and nothing else.
    /// Older versions did not record it.
    pub const SAFETY_STOP_DOCS: &str = "safety_stop_docs";
    /// The user's confirmation of the stop shown (JSON: the stop, the
    /// documents it lets through, whether it waits for files that cannot be
    /// checked), kept until a full pass applies it, so a restart, a reload
    /// or a command run on another engine does not lose it. It counts only
    /// while that stop is the one shown.
    pub const SAFETY_STOP_ALLOWED: &str = "safety_stop_allowed";
    /// How many deletions of a burst the daemon's maximum hold cut into
    /// parts were already sent: while the burst goes on, or a stop it led
    /// to stands, later parts are judged together with them (`DeleteHold`).
    /// Kept here so a restart does not forget them.
    pub const DELETE_BURST: &str = "delete_burst_sent";
    /// When a deletion last joined the burst or the daemon's hold (ms since
    /// the epoch): a one-shot pass decides after that whether the burst is
    /// still going on (less than `delete_hold` ago) or over.
    pub const DELETE_BURST_AT: &str = "delete_burst_at";
    /// The deletions the daemon holds (seen missing with no known
    /// destination, not decided yet, or refused by the stop; JSON list of
    /// IDs), so a restart or a one-shot pass in between still knows them
    /// while they cannot be checked (`DeleteHold`).
    pub const DELETE_HELD: &str = "delete_held";
    /// The local filters (ignore files included) the index last synced
    /// with (JSON `FilterState`), to catch up what they stop hiding.
    pub const FILTERS: &str = "filters";
    /// The upstream guard stopped syncing: the remote uses a generation,
    /// feature or setting this client does not know (`<ms> <message>`). Set
    /// by the refusal, cleared by the next gate that passes.
    pub const UPSTREAM_STOP: &str = "upstream_stop";
    /// The remote is locked against this device without a rebuild
    /// (`<ms> <message>`). Set by that refusal, cleared by the next gate that
    /// passes.
    pub const REMOTE_LOCKED: &str = "remote_locked";
    /// What stays the same while the stops above hold
    /// ([`livesync_model::Refusal::reason`]): a refusal with the same reason
    /// leaves the stop as it was recorded.
    pub const UPSTREAM_STOP_REASON: &str = "upstream_stop_reason";
    pub const REMOTE_LOCKED_REASON: &str = "remote_locked_reason";
}

/// The upstream stop's reason starts with this when content found encrypted
/// in a pull made it (not the gate).
const CONTENT_STOP: &str = "content: ";

/// A guard's stop, as [`Engine::record_error`] records it.
struct GuardStop {
    key: &'static str,
    reason_key: &'static str,
    reason: String,
    message: String,
}

/// Log what the daemon waits out. A refusal is logged at warn when its
/// reason is new, and at debug while it repeats (a guard's stop is a state,
/// logged once by [`Engine::record_error`]); other errors always at warn.
fn log_wait(last: &mut Option<String>, e: &EngineError, line: &str) {
    match e {
        EngineError::Refused(r) => {
            let reason = r.reason();
            if last.as_deref() == Some(reason.as_str()) {
                debug!("{line}");
            } else {
                warn!("{line}");
                *last = Some(reason);
            }
        }
        _ => warn!("{line}"),
    }
}

/// The message of a value recorded as `<ms> <message>`.
fn meta_text(v: &str) -> &str {
    v.split_once(' ').map_or(v, |(_, m)| m)
}

/// Aborts a spawned task when dropped.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Note prefix (and status filter) for documents whose names the vault's
/// filesystem cannot hold.
pub const UNWRITABLE_NOTE: &str = "unwritable name";
/// Note prefix for documents skipped by the case-collision guard.
pub const COLLISION_NOTE: &str = "case collision with";

/// Lock file in the state directory (next to the index).
pub const STATE_LOCK: &str = "lsync.lock";
/// Lock file at the vault root, so two profiles cannot share a vault either
/// (flocked where the filesystem allows it; see `platform::lock_vault`).
pub const VAULT_LOCK: &str = ".lsync.lock";

/// Minimum spacing between pending retries in the daemon, so a retry that
/// fails before it can reschedule its rows does not spin.
const PENDING_RETRY_MIN_GAP: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Vault root folder.
    pub vault: PathBuf,
    /// SQLite index file. Keep it outside the vault (or under a dot-directory).
    pub index_path: PathBuf,
    /// Local `syncIgnoreRegEx` (upstream format: patterns joined by `|[]|`,
    /// `!!` prefix negates, spaces and newlines are removed). Not part of the
    /// remote tweaks.
    pub ignore_regex: Option<String>,
    /// Override for `syncMaxSizeInMB` (otherwise taken from PREFERRED).
    pub max_size_mb: Option<u64>,
    /// Local `syncOnlyRegEx` (same format as `ignore_regex`): when set, only
    /// paths matching one of its entries sync.
    pub sync_only_regex: Option<String>,
    /// Honour ignore files (upstream `useIgnoreFiles`).
    pub use_ignore_files: bool,
    /// Their names (upstream `ignoreFiles`, default `.gitignore`).
    pub ignore_files: Vec<String>,
    /// Dot-paths that sync after all (each a dot-folder or dot-file).
    /// `.obsidian`, `.trash`, `.git` and lsync's own files are refused.
    pub sync_dot_paths: Vec<String>,
    /// Where a remote deletion puts the local file.
    pub trash: TrashMode,
    /// Keep a `.nomedia` at the vault root (Android, so the media scanner
    /// skips the vault's images).
    pub write_nomedia: bool,
    /// Chunk-fetch units in flight.
    pub concurrency: usize,
    /// `_changes` page size.
    pub batch_limit: usize,
    /// How often the daemon re-runs the connect gate (the upstream guard
    /// reads the version document, `used_features` and the tweaks each
    /// time), and how long it waits before checking again after a refusal.
    pub regate_interval: Duration,
    /// Run two-way on an Obsidian vault whose Self-hosted LiveSync plugin is
    /// enabled (a deliberate handover). Off: two-way sync refuses it.
    pub allow_plugin: bool,
    /// How a deliberate handover is allowed where this engine runs, for the
    /// plugin guard's refusal; `None` where there is no such switch (the
    /// Android app). Default: [`PLUGIN_HANDOVER_CLI`].
    pub plugin_handover: Option<String>,
    /// The longpoll's heartbeat: CouchDB sends a newline this often while
    /// nothing changes.
    pub heartbeat: Duration,
    /// How long the longpoll may stay silent before its connection is taken
    /// for dead and the daemon reconnects (a few heartbeats). Keep it, and
    /// the heartbeat, below [`livesync_remote::READ_TIMEOUT`], or the
    /// client's read timeout ends the longpoll first, as a plain transport
    /// error (`livesync_host::Tuning` checks it).
    pub longpoll_timeout: Duration,
    /// A jump of at least this much between the wall clock and the monotonic
    /// clock means the machine slept: the daemon reconnects (with fresh
    /// connections) and rescans at once. `None`: not watched.
    pub clock_jump: Option<Duration>,
    /// The wall clock the sleep check compares with the monotonic clock, in
    /// ms since the epoch (a seam for tests). `None`: the system clock.
    pub wall_clock: Option<WallClock>,
    /// Memory budget for in-flight chunk data, in MiB.
    pub memory_budget_mb: usize,
    /// Skip names with characters FAT-style storage refuses (`" * : < > ? \ |`
    /// and control characters) without trying them. `None`: as probed on the
    /// vault's filesystem at open. Names the filesystem rejects at write time
    /// are skipped either way.
    pub restrict_names: Option<bool>,
    /// Treat the vault's filesystem as folding case and Unicode
    /// normalisation (`Some(true)`) or not. `None`: as probed.
    pub case_insensitive: Option<bool>,
    /// How the vault's filesystem is measured at open. `None`:
    /// [`FsRules::probe`], which looks at the folder itself. A seam, so tests
    /// can run the engine as on APFS or HFS+ (which fold Unicode
    /// normalisation) from any filesystem.
    pub fs_probe: Option<FsProbe>,
    /// Folder scope (spec "Folder scope"). Changing it means opening a new
    /// engine; the change is reconciled at the next sync.
    pub scope: Scope,
    /// When the scope narrows, also remove the local copies of files that
    /// fell out of it (clean ones only; the remote is never touched).
    pub remove_out_of_scope_copies: bool,
    /// A changed file counts as settled once its size and mtime were stable
    /// this long.
    pub settle: Duration,
    /// Full rescan interval of the two-way daemon.
    pub rescan_interval: Duration,
    /// Use the platform's file watcher in the two-way daemon (otherwise
    /// periodic rescans only).
    pub watch: bool,
    /// Device name advertised in the milestone (default: `lsync-<host>`).
    pub device_name: Option<String>,
    /// After a rebuild elsewhere, the remote's update sequence must stay
    /// unchanged this long before the refetch counts as complete (the
    /// rebuilding device uploads for a while after the lock).
    pub rebuild_quiet: Duration,
    /// Allow a single sync pass to delete files en masse: more than
    /// `MASS_DELETE_MIN` (20) without a known destination that are also more
    /// than half of the tracked files, or 3 or more when the synced folders
    /// look empty (otherwise it stops and asks, in case the vault folder
    /// vanished).
    pub allow_mass_delete: bool,
    /// In the two-way daemon, local deletions with no known destination are
    /// sent only once none has gone missing for this long; then the whole
    /// burst is judged by the mass-delete stop at once (a burst the watcher
    /// spreads over several passes is still one burst).
    pub delete_hold: Duration,
    /// The longest the daemon holds deletions while new ones keep coming
    /// (a trickle never ends the hold above); then they are judged anyway.
    pub delete_hold_max: Duration,
    /// Settings sync counts the files it removes here and the deletions it
    /// pushes over this rolling window (default 10 minutes): a folder deleted
    /// elsewhere arrives one document at a time, so the limits that hold a
    /// mass removal cannot count one pass alone.
    pub settings_removal_window: Duration,
    /// Asked before any pass that could delete remote documents (a seam for
    /// the front-end, e.g. Android's "all files access" check). `None`: no
    /// check beyond the engine's own.
    pub access_check: Option<AccessCheck>,
    /// Take an flock on the vault's `.lsync.lock` as well as the host lock
    /// (default). `false` behaves as if flock failed with ENOSYS, as on
    /// Android's shared storage, so tests can run that path anywhere.
    pub vault_flock: bool,
    /// The end-to-end encryption passphrase of the remote database, for a
    /// vault whose remote has `encrypt=true` (and only then). Never logged.
    pub passphrase: Option<livesync_crypto::Passphrase>,
    /// Accept plaintext content in an encrypted database (upstream's
    /// `acceptUnencryptedContent`, default off: such a document stops the pull).
    pub accept_unencrypted_content: bool,
    /// How this front-end sets a passphrase, for the refusal when an
    /// encrypted database has none ([`PASSPHRASE_HOW_CLI`] by default).
    pub passphrase_how: String,
    /// Settings sync (`.obsidian/`): the vault's settings table. `None`: off,
    /// and `.obsidian/` is left alone as ever.
    pub settings: Option<livesync_model::settings::SettingsTable>,
    /// The vault's name in `lsync.toml`, for advice that names a command
    /// (`lsync vault edit NAME ...`). `None`: the advice says `VAULT`.
    pub vault_name: Option<String>,
}

/// Ends the reason of a remote document held because it cannot be
/// decrypted; the push side leaves such a document's file alone.
pub const HELD_NOTE: &str = "held: the local file is left alone and nothing is pushed for it";

/// How the CLI sets a vault's passphrase (the refusal's advice).
pub const PASSPHRASE_HOW_CLI: &str = "set the passphrase the database was encrypted with: `lsync vault passphrase NAME` (it asks for it, or reads it with --passphrase-stdin), or import the plugin's settings with `lsync import`";

/// A front-end check that the vault is fully visible to this process (for
/// example that Android's all-files access is still granted). `Err` carries
/// the reason; while it fails, missing files are never treated as deleted.
#[derive(Clone)]
pub struct AccessCheck(pub Arc<dyn Fn() -> std::result::Result<(), String> + Send + Sync>);

impl AccessCheck {
    pub fn new(f: impl Fn() -> std::result::Result<(), String> + Send + Sync + 'static) -> Self {
        AccessCheck(Arc::new(f))
    }
}

impl std::fmt::Debug for AccessCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessCheck(..)")
    }
}

type ProbeFn = dyn Fn(&Path) -> std::io::Result<FsRules> + Send + Sync;

/// Measures a vault folder's filesystem ([`EngineConfig::fs_probe`]).
#[derive(Clone)]
pub struct FsProbe(pub Arc<ProbeFn>);

impl FsProbe {
    pub fn new(f: impl Fn(&Path) -> std::io::Result<FsRules> + Send + Sync + 'static) -> Self {
        FsProbe(Arc::new(f))
    }
}

impl std::fmt::Debug for FsProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FsProbe(..)")
    }
}

/// A wall clock in ms since the epoch ([`EngineConfig::wall_clock`]).
#[derive(Clone)]
pub struct WallClock(pub Arc<dyn Fn() -> i64 + Send + Sync>);

impl WallClock {
    pub fn new(f: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        WallClock(Arc::new(f))
    }
}

impl std::fmt::Debug for WallClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WallClock(..)")
    }
}

/// How `lsync` (the CLI, `lsync serve`) allows a deliberate handover beside
/// an enabled plugin ([`EngineConfig::plugin_handover`]).
pub const PLUGIN_HANDOVER_CLI: &str = "run with --allow-plugin (or set allow_plugin = true for the vault)";

/// The connection defaults (spec D8). Desktops and servers: a 10 s
/// heartbeat and 25 s of silence before reconnecting, so a link that died in
/// sleep or a Wi-Fi switch is noticed within 25 s, and a 10 s clock jump
/// counts as sleep. Android keeps its 30 s heartbeat (each heartbeat wakes
/// the radio) with 75 s of silence (two and a half heartbeats), and does not
/// watch the clock: the app gets network callbacks from the system instead
/// (`NetworkMonitor`).
///
/// Both silence limits stay below the HTTP client's read timeout
/// ([`livesync_remote::READ_TIMEOUT`]), so the longpoll's own check fires
/// first and reconnects on fresh connections.
pub mod connection_defaults {
    use std::time::Duration;

    pub const DESKTOP_HEARTBEAT: Duration = Duration::from_secs(10);
    pub const DESKTOP_LONGPOLL_TIMEOUT: Duration = Duration::from_secs(25);
    pub const ANDROID_HEARTBEAT: Duration = Duration::from_secs(30);
    pub const ANDROID_LONGPOLL_TIMEOUT: Duration = Duration::from_secs(75);

    #[cfg(not(target_os = "android"))]
    pub const HEARTBEAT: Duration = DESKTOP_HEARTBEAT;
    #[cfg(not(target_os = "android"))]
    pub const LONGPOLL_TIMEOUT: Duration = DESKTOP_LONGPOLL_TIMEOUT;
    #[cfg(not(target_os = "android"))]
    pub const CLOCK_JUMP: Option<Duration> = Some(Duration::from_secs(10));

    #[cfg(target_os = "android")]
    pub const HEARTBEAT: Duration = ANDROID_HEARTBEAT;
    #[cfg(target_os = "android")]
    pub const LONGPOLL_TIMEOUT: Duration = ANDROID_LONGPOLL_TIMEOUT;
    #[cfg(target_os = "android")]
    pub const CLOCK_JUMP: Option<Duration> = None;

    /// The default regate interval.
    pub const REGATE: Duration = Duration::from_secs(300);

    // Each platform's silence limit is at least two heartbeats (as
    // `Tuning` requires of a setting), and within the client's read timeout.
    const _: () = {
        let read = livesync_remote::READ_TIMEOUT.as_millis();
        assert!(DESKTOP_HEARTBEAT.as_millis() * 2 <= DESKTOP_LONGPOLL_TIMEOUT.as_millis());
        assert!(DESKTOP_LONGPOLL_TIMEOUT.as_millis() < read);
        assert!(ANDROID_HEARTBEAT.as_millis() * 2 <= ANDROID_LONGPOLL_TIMEOUT.as_millis());
        assert!(ANDROID_LONGPOLL_TIMEOUT.as_millis() < read);
    };
}

impl EngineConfig {
    /// The local filters this config asks for.
    pub fn filter_settings(&self) -> FilterSettings {
        FilterSettings {
            use_ignore_files: self.use_ignore_files,
            ignore_files: self.ignore_files.clone(),
            ignore_regex: self.ignore_regex.clone(),
            sync_only_regex: self.sync_only_regex.clone(),
            sync_dot_paths: self.sync_dot_paths.clone(),
        }
    }

    pub fn new(vault: PathBuf, index_path: PathBuf) -> Self {
        EngineConfig {
            vault,
            index_path,
            ignore_regex: None,
            max_size_mb: None,
            sync_only_regex: None,
            use_ignore_files: false,
            ignore_files: vec![".gitignore".into()],
            sync_dot_paths: vec![],
            trash: TrashMode::Vault,
            write_nomedia: cfg!(target_os = "android"),
            concurrency: 6,
            batch_limit: 250,
            regate_interval: connection_defaults::REGATE,
            allow_plugin: false,
            plugin_handover: Some(PLUGIN_HANDOVER_CLI.into()),
            heartbeat: connection_defaults::HEARTBEAT,
            longpoll_timeout: connection_defaults::LONGPOLL_TIMEOUT,
            clock_jump: connection_defaults::CLOCK_JUMP,
            wall_clock: None,
            memory_budget_mb: 160,
            restrict_names: None,
            case_insensitive: None,
            fs_probe: None,
            scope: Scope::all(),
            remove_out_of_scope_copies: false,
            settle: Duration::from_secs(2),
            rescan_interval: Duration::from_secs(15 * 60),
            watch: true,
            device_name: None,
            rebuild_quiet: Duration::from_secs(30),
            allow_mass_delete: false,
            delete_hold: Duration::from_secs(10),
            delete_hold_max: Duration::from_secs(120),
            settings_removal_window: Duration::from_secs(10 * 60),
            access_check: None,
            vault_flock: true,
            passphrase: None,
            accept_unencrypted_content: false,
            passphrase_how: PASSPHRASE_HOW_CLI.to_string(),
            settings: None,
            vault_name: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Not the error's source: the message carries the refusal already, and
    /// an error chain (`{e:#}`) would print its sentence twice.
    #[error("refused: {0}")]
    Refused(Refusal),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error("index: {0}")]
    Index(#[from] rusqlite::Error),
    /// Another process holds the state directory or the vault.
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Other(String),
}

impl From<Refusal> for EngineError {
    fn from(r: Refusal) -> Self {
        EngineError::Refused(r)
    }
}

impl EngineError {
    pub(crate) fn other(e: impl std::fmt::Display) -> Self {
        EngineError::Other(e.to_string())
    }
}

type Result<T> = std::result::Result<T, EngineError>;

/// Outcome of the connect gate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GateReport {
    pub remote: String,
    pub node_id: String,
    pub version: i64,
    pub doc_count: u64,
    pub created: i64,
    pub locked: bool,
    pub accepted_nodes: usize,
    pub adopted_tweaks_now: bool,
    pub rebuild_detected: bool,
    pub salt_present: bool,
    pub max_size_mb: u64,
    pub case_sensitive: bool,
    /// Locked against this node, but a full fetch may proceed (fresh index or
    /// rebuild seen); the node is marked resolved after it.
    pub fetch_to_resolve: bool,
    /// A full fetch is still owed before pushing (see `fetch_to_resolve`).
    pub needs_full_fetch: bool,
}

/// Result of [`Engine::sync_once`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncReport {
    pub pull: PullReport,
    pub push: crate::push::PushReport,
}

/// Counters for one pull (or one daemon session).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PullReport {
    pub batches: u64,
    pub changes: u64,
    pub written: u64,
    pub adopted: u64,
    pub unchanged: u64,
    pub deleted: u64,
    pub dirty: u64,
    pub conflicted: u64,
    pub pending: u64,
    pub skipped: BTreeMap<String, u64>,
    pub ignored_docs: u64,
    pub chunks_fetched: u64,
    pub chunk_bytes: u64,
    pub bytes_written: u64,
    pub size_mismatches: u64,
    pub chunk_id_mismatches: u64,
    /// Local edits that landed while a remote change was being written, put back.
    pub restored_edits: u64,
    pub elapsed_ms: u64,
    /// Settings sync's report, for a vault with a settings table.
    pub settings: Option<crate::settings::SettingsReport>,
}

impl PullReport {
    /// `self - before`, for per-batch log lines.
    fn delta(&self, before: &PullReport) -> PullReport {
        let mut skipped = self.skipped.clone();
        for (k, v) in &before.skipped {
            if let Some(x) = skipped.get_mut(k) {
                *x = x.saturating_sub(*v);
            }
        }
        skipped.retain(|_, v| *v > 0);
        PullReport {
            batches: self.batches - before.batches,
            changes: self.changes - before.changes,
            written: self.written - before.written,
            adopted: self.adopted - before.adopted,
            unchanged: self.unchanged - before.unchanged,
            deleted: self.deleted - before.deleted,
            dirty: self.dirty - before.dirty,
            conflicted: self.conflicted - before.conflicted,
            pending: self.pending - before.pending,
            skipped,
            ignored_docs: self.ignored_docs - before.ignored_docs,
            chunks_fetched: self.chunks_fetched - before.chunks_fetched,
            chunk_bytes: self.chunk_bytes - before.chunk_bytes,
            bytes_written: self.bytes_written - before.bytes_written,
            size_mismatches: self.size_mismatches - before.size_mismatches,
            chunk_id_mismatches: self.chunk_id_mismatches - before.chunk_id_mismatches,
            restored_edits: self.restored_edits - before.restored_edits,
            elapsed_ms: 0,
            settings: None,
        }
    }
}

/// The reports above and this status are also read by clients of the
/// control socket, from services of other versions: a missing field takes
/// its default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub remote: Option<String>,
    pub vault: String,
    pub index: String,
    pub node_id: Option<String>,
    pub since: Option<String>,
    pub remote_created: Option<i64>,
    pub remote_version: Option<String>,
    pub last_gate: Option<String>,
    pub last_gate_ok_ms: Option<i64>,
    pub last_pull_ms: Option<i64>,
    pub last_error: Option<String>,
    pub daemon_heartbeat_ms: Option<i64>,
    pub rebuild_detected_ms: Option<i64>,
    pub counts: BTreeMap<String, u64>,
    pub dirty: Vec<FileRow>,
    pub conflicted: Vec<FileRow>,
    pub pending: Vec<PendingRow>,
    /// Skipped because the vault's filesystem cannot hold the name.
    pub unwritable: Vec<FileRow>,
    /// Skipped because another file's name folds to the same one here.
    pub collisions: Vec<FileRow>,
    /// Moved out of the folder scope locally; the remote document is kept.
    pub out_of_scope: Vec<FileRow>,
    /// Local files the push side cannot sync.
    pub local_issues: Vec<LocalIssue>,
    pub scope: Option<String>,
    /// An Obsidian vault (it has `.obsidian/`) or a plain folder of notes
    /// (`None` from a service too old to say).
    pub folder_kind: Option<vaultfs::FolderKind>,
    pub fs_rules: Option<String>,
    /// The vault locks the engine took at its last open, e.g. "flock and
    /// host lock" or "host lock only (flock: ...)" on Android's shared storage.
    pub vault_lock: Option<String>,
    pub registered_ms: Option<i64>,
    pub last_push_ms: Option<i64>,
    /// A full fetch is owed, or this node still has to be marked resolved;
    /// pushes are held until the two-way side completes it.
    pub needs_full_fetch: bool,
    /// Part of `needs_full_fetch`: this node still has to be marked resolved
    /// after a remote lock, which only the two-way side does. A read-only
    /// pull completes a plain owed fetch, never this.
    pub resolve_owed: bool,
    pub safety_stop: Option<String>,
    /// The upstream guard's stop: the remote moved past what this client
    /// knows (which generation, feature or setting, and the newest plugin
    /// version known to work), `<ms> <message>`. Syncing resumes by itself
    /// once the remote is compatible again.
    pub upstream_stop: Option<String>,
    /// The remote is locked against this device, but was not rebuilt: who
    /// holds the lock and the ways out, `<ms> <message>`. Never unlocked
    /// automatically; cleared by the next gate that passes.
    pub remote_locked: Option<String>,
    /// The user confirmed that stop; the next full pass that can check all
    /// of its files deletes them.
    pub mass_delete_allowed: bool,
    /// ... and the last full pass could not apply it, because some of its
    /// files cannot be checked now (see `local_issues`): nothing is deleted
    /// until they can be.
    pub mass_delete_waits: bool,
    /// After a rebuild: the refetch is waiting (or owes a wait) for the
    /// remote to stop changing. `<ms> <description>`.
    pub rebuild_wait: Option<String>,
    /// The last push-back of files a rebuilt or refetched database lacked:
    /// `<ms> <count> <description and paths>`.
    pub rebuild_orphans: Option<String>,
    /// Settings sync's last pass (`None`: none ran on this index).
    pub settings: Option<crate::settings::SettingsStatus>,
}

#[derive(Debug, Clone)]
pub(crate) struct Runtime {
    pub(crate) max_size_bytes: Option<u64>,
    /// Document IDs keep their case (`handleFilenameCaseSensitive`).
    pub(crate) case_sensitive_ids: bool,
    pub(crate) split: SplitParams,
    /// The PREFERRED tweaks, advertised as ours when registering.
    pub(crate) preferred: Map<String, Value>,
    /// How chunk IDs are made: plain, or mixed with the passphrase.
    pub(crate) chunk_ids: livesync_model::chunk::ChunkIdScheme,
}

/// The end-to-end encryption set up for one PBKDF2 salt: the key is derived
/// once and reused until the salt changes.
pub(crate) struct CryptoSession {
    salt: Vec<u8>,
    /// Checked against the database before it was kept.
    cipher: Arc<livesync_crypto::DocumentCipher>,
}

/// The `_all_docs` key range of encrypted chunks (`h:+…`).
const ENCRYPTED_CHUNKS: (&str, &str) = ("h:+", "h:,");

/// How many V2 ciphertexts the passphrase check tries (any one that
/// decrypts proves it; one damaged chunk does not make it wrong).
const PASSPHRASE_PROBES: usize = 3;
/// How many encrypted chunks it looks at to find them.
const PASSPHRASE_PROBE_PAGE: usize = 50;
/// How many of the most recently changed documents it reads to find the
/// latest files, and of how many files it checks a chunk.
const PASSPHRASE_RECENT_DOCS: usize = 25;
const PASSPHRASE_RECENT_FILES: usize = 5;

/// A chunk as stored that is V2 ciphertext (the only kind that tells a
/// passphrase).
fn is_v2_chunk(doc: &Value) -> bool {
    doc.get("type").and_then(Value::as_str) == Some("leaf")
        && doc.get("e_") == Some(&Value::Bool(true))
        && doc
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|d| d.starts_with(livesync_crypto::HKDF_PREFIX))
}

pub(crate) struct Inner {
    pub(crate) couch: Couch,
    pub(crate) cfg: EngineConfig,
    /// Canonical vault path, recorded in (and checked against) the index.
    pub(crate) vault_canon: String,
    pub(crate) state_dir: PathBuf,
    /// What the vault's filesystem can hold (probed at open).
    pub(crate) fs: FsRules,
    pub(crate) index: Mutex<Index>,
    pub(crate) runtime: Mutex<Runtime>,
    /// The local filters (rebuilt when the gate learns the remote's case
    /// rule). Ignore files are read lazily and cached until `refresh`.
    pub(crate) filters: Mutex<Arc<Filters>>,
    /// Where remote deletions put local files.
    pub(crate) trash: Trash,
    /// Serialises the filter catch-up (pull and push sides both run it).
    pub(crate) filters_lock: tokio::sync::Mutex<()>,
    mem: Semaphore,
    report: Mutex<PullReport>,
    /// The two-way daemon's push totals for this session (`push_report`).
    pub(crate) push_report: Mutex<crate::push::PushReport>,
    /// The next full push pass that gets to the deletions may delete what
    /// a stop refused and the user confirmed (`allow_mass_delete_once`).
    pub(crate) mass_delete_once: Mutex<Option<crate::push::Confirmed>>,
    /// The last full pass did not apply that confirmation because some of
    /// the files it covers could not be checked: it waits for them.
    pub(crate) mass_delete_waits: std::sync::atomic::AtomicBool,
    /// Deletions the daemon holds until their burst is over (`DeleteHold`).
    pub(crate) deletes_waiting: std::sync::atomic::AtomicU64,
    /// When the command that runs on this engine began, if earlier than the
    /// engine (`Engine::command_began_at`); taken by the next one-shot.
    pub(crate) command_began: Mutex<Option<i64>>,
    /// When the running one-shot `sync_once` or `push_all` began (ms since
    /// the epoch, 0: none yet): a burst a previous run left is quiet only if
    /// its last deletion was `delete_hold` before that, not before a
    /// decision a slow pull or a slow daemon stop delayed.
    pub(crate) one_shot_began: std::sync::atomic::AtomicI64,
    pub(crate) nudge: Notify,
    /// Wakes the push loop for a full rescan.
    pub(crate) rescan: Notify,
    /// Serialises the pull and push sides: a batch of remote changes and a
    /// pass of local changes never run at the same time.
    pub(crate) ops: tokio::sync::Mutex<()>,
    /// The two-way daemon allows pushes only after the gate passed and the
    /// owed full fetch and registration are done.
    pub(crate) push_enabled: AtomicBool,
    /// The revisions the index takes as files' synced versions, once
    /// committed (`Engine::subscribe`).
    pub(crate) events: tokio::sync::broadcast::Sender<crate::activity::EngineEvent>,
    /// What the two sides are doing (`Engine::activity`).
    pub(crate) activity: watch::Sender<crate::activity::Activity>,
    /// `flush` requests for the push loop (`Engine::flush`), and its wake-up.
    pub(crate) flushes: Mutex<Vec<crate::flush::FlushWaiter>>,
    pub(crate) flush_wake: Notify,
    /// Every stored revision, for each running flush (`Engine::flush`).
    pub(crate) stored_taps: crate::flush::StoredTaps,
    /// Held while materialising on a filesystem that folds names, so the
    /// collision check and the write cannot interleave across units.
    fold_lock: Mutex<()>,
    /// The milestone the gate read last (for log lines).
    last_milestone: Mutex<Option<Value>>,
    /// The key for an encrypted remote, once derived.
    pub(crate) crypto: tokio::sync::Mutex<Option<CryptoSession>>,
    /// This session may write to the remote (the two-way commands): only
    /// then may the gate create missing sync parameters.
    pub(crate) may_write: AtomicBool,
    /// A settings pass is owed (`settings.rs`).
    pub(crate) settings_owed: AtomicBool,
    /// A settings pass held removals until the full fetch completes.
    pub(crate) settings_wait_fetch: AtomicBool,
    pub(crate) settings_report: Mutex<crate::settings::SettingsReport>,
    /// The current settings pass's report.
    pub(crate) settings_pass: Mutex<crate::settings::SettingsReport>,
    // Fields drop in declaration order: the vault lock goes before the state
    // lock, and the state lock last of all, so whoever waits for the state
    // lock (the FFI host restarting a profile) finds the vault free too.
    _vault_lock: VaultLock,
    _state_lock: LockFile,
}

#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
}

/// Why a file document is not materialised.
#[derive(Debug, Clone)]
pub(crate) enum Skip {
    Path(PathSkip),
    Ignored,
    /// Not matched by `syncOnlyRegEx`.
    NotOnly,
    TooLarge(u64),
    Legacy,
    /// The vault's filesystem cannot hold this name.
    Unwritable(String),
    /// Another document's file already has this name here (case or
    /// normalisation folding).
    Collision(String),
}

impl Skip {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Skip::Path(p) => p.as_str(),
            Skip::Ignored => "ignore-regex",
            Skip::NotOnly => "sync-only-regex",
            Skip::TooLarge(_) => "too-large",
            Skip::Legacy => "legacy-notes-doc",
            Skip::Unwritable(_) => "unwritable-name",
            Skip::Collision(_) => "case-collision",
        }
    }
}

/// How a quiet wait ended.
enum Quiet {
    Settled,
    Interrupted,
}

/// Planned work for one file document whose content must be fetched.
struct Plan {
    doc: FileDoc,
    base: Option<FileRow>,
    local: Option<DiskState>,
}

fn random_node_id() -> String {
    use rand::Rng;
    const A: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut r = rand::thread_rng();
    (0..10).map(|_| A[r.gen_range(0..A.len())] as char).collect()
}

pub(crate) fn conflict_note(doc: &FileDoc) -> String {
    format!(
        "{} conflicting revision(s); resolve with an official client",
        doc.conflicts.len()
    )
}

/// Chunks a fetch got: their (decompressed) data, and the ones the
/// encryption transform could not read, with why.
#[derive(Default)]
pub(crate) struct Chunks {
    pub(crate) data: HashMap<String, String>,
    pub(crate) failed: HashMap<String, String>,
}

/// A document the encryption transform refused: plaintext content stops the
/// pull (as upstream's replication stops), anything else is held.
pub(crate) fn held_or_stop(u: &livesync_remote::Undecryptable) -> Result<()> {
    match &u.error {
        livesync_crypto::CryptoError::Rejected {
            document_id,
            content_kind,
        } => Err(Refusal::UnencryptedContent {
            document: document_id.clone(),
            kind: content_kind.to_string(),
        }
        .into()),
        _ => Ok(()),
    }
}

/// `_all_docs` rows as changes to apply: the bodies, and the documents the
/// encryption transform refused (held by `apply_batch`, never dropped).
pub(crate) fn rows_as_changes(rows: Vec<livesync_remote::AllDocsRow>) -> Vec<ChangeRow> {
    rows.into_iter()
        .filter_map(|r| {
            let doc = r.doc.filter(|d| !d.is_null());
            if doc.is_none() && r.undecryptable.is_none() {
                return None;
            }
            Some(ChangeRow {
                seq: Value::Null,
                id: r.key.unwrap_or_default(),
                changes: vec![],
                deleted: false,
                doc,
                undecryptable: r.undecryptable,
            })
        })
        .collect()
}

pub(crate) fn seq_to_string(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

impl Engine {
    /// Open the index and take the locks on the state directory and the
    /// vault (`EngineError::Busy` when another process holds either).
    pub fn open(couch: Couch, cfg: EngineConfig) -> Result<Self> {
        // A folder this process may not read (a macOS privacy block, a
        // revoked permission) is "no access", never an empty vault: the
        // engine does not start, so nothing in it can look deleted.
        let no_access = |e: std::io::Error| match crate::access::no_access(&cfg.vault, &e) {
            Some(msg) => EngineError::Other(msg),
            None => EngineError::other(e),
        };
        crate::access::check_vault_root(&cfg.vault).map_err(EngineError::Other)?;
        std::fs::create_dir_all(&cfg.vault).map_err(no_access)?;
        let canon = std::fs::canonicalize(&cfg.vault).map_err(no_access)?;
        let state_dir = cfg.index_path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let holder = Holder::current(&state_dir);
        let state_lock = match LockFile::try_acquire(&state_dir.join(STATE_LOCK)) {
            Ok(l) => l,
            Err(LockError::Busy(p)) => {
                let by = platform::read_holder(&p)
                    .map(|h| format!(", held by {h}"))
                    .unwrap_or_default();
                return Err(EngineError::Busy(format!(
                    "another LiveSync engine is using this state folder ({} is locked{by}); stop it first",
                    p.display()
                )));
            }
            Err(e) => return Err(EngineError::other(e)),
        };
        if let Err(e) = state_lock.record(&holder) {
            debug!("cannot record the holder in {}: {e}", state_lock.path.display());
        }
        // Never run without a vault lock: two engines on one folder would
        // each take the other's writes for local edits.
        let vault_lock = match platform::lock_vault(&canon, &canon.join(VAULT_LOCK), &holder, cfg.vault_flock) {
            Ok(l) => l,
            Err(e @ VaultLockError::Busy { .. }) => return Err(EngineError::Busy(format!("{e}; stop it first"))),
            Err(e @ VaultLockError::Unavailable { .. }) => {
                return Err(EngineError::Other(format!("{e}; not starting without a vault lock")))
            }
        };
        info!("vault lock: {}", vault_lock.mode());
        let mut index = Index::open(&cfg.index_path)?;
        index.set_meta(meta::VAULT_LOCK, vault_lock.mode())?;
        let (events, _) = tokio::sync::broadcast::channel(crate::activity::EVENT_BUFFER);
        let sink = events.clone();
        let stored_taps: crate::flush::StoredTaps = Default::default();
        let taps = stored_taps.clone();
        index.set_applied_sink(Box::new(move |r| {
            let ev = crate::activity::EngineEvent::of(r);
            if let crate::activity::EngineEvent::Stored(e) = &ev {
                // Each flush's own copy, which never lags; a gone one is dropped.
                taps.lock().unwrap().retain(|t| t.send(e.clone()).is_ok());
            }
            let _ = sink.send(ev);
        }));
        let probed = match &cfg.fs_probe {
            Some(p) => (p.0)(&canon),
            None => FsRules::probe(&canon),
        };
        let probe_ok = probed.is_ok();
        let mut fs = match probed {
            Ok(r) => r,
            Err(e) => {
                // Never fall back to permissive rules: on Android's shared
                // storage that would switch off the case-collision guard.
                let recorded: Option<FsRules> = index
                    .get_meta(meta::FS_RULES)?
                    .and_then(|s| serde_json::from_str(&s).ok());
                match recorded {
                    Some(r) => {
                        warn!("cannot probe the vault's filesystem ({e}); using the rules recorded at an earlier open");
                        r
                    }
                    None => {
                        warn!("cannot probe the vault's filesystem ({e}); assuming FAT-style rules (case-insensitive, restricted names)");
                        FsRules::fat()
                    }
                }
            }
        };
        match cfg.restrict_names {
            Some(true) => {
                fs.forbidden = PROBED_CHARS.to_vec();
                fs.control_chars_forbidden = true;
            }
            Some(false) => {
                fs.forbidden.clear();
                fs.control_chars_forbidden = false;
            }
            None => {}
        }
        if let Some(ci) = cfg.case_insensitive {
            fs.case_insensitive = ci;
            fs.normalization_insensitive = ci;
        }
        if index.get_meta(meta::NODE_ID)?.is_none() {
            index.set_meta(meta::NODE_ID, &random_node_id())?;
        }
        if probe_ok {
            index.set_meta(meta::FS_RULES, &serde_json::to_string(&fs).unwrap_or_default())?;
        }
        let filters = cfg.filter_settings().build(&canon, false).map_err(EngineError::Other)?;
        let trash = Trash::for_vault(cfg.trash, &canon)
            .map_err(|e| EngineError::Other(format!("trash = \"{}\": {e}", cfg.trash.as_str())))?;
        let budget = cfg.memory_budget_mb.max(16);
        // A confirmed stop a previous run (or another engine) did not apply.
        let (once, waits) = match crate::push::saved_confirmation(&index)? {
            Some((c, waits)) => (Some(c), waits),
            None => (None, false),
        };
        Ok(Engine {
            inner: Arc::new(Inner {
                couch,
                vault_canon: canon.to_string_lossy().into_owned(),
                state_dir,
                fs,
                runtime: Mutex::new(Runtime {
                    max_size_bytes: cfg.max_size_mb.map(|m| m * 1024 * 1024),
                    case_sensitive_ids: false,
                    split: SplitParams::default(),
                    preferred: Map::new(),
                    chunk_ids: Default::default(),
                }),
                filters: Mutex::new(Arc::new(filters)),
                trash,
                filters_lock: tokio::sync::Mutex::new(()),
                cfg,
                index: Mutex::new(index),
                mem: Semaphore::new(budget),
                report: Mutex::new(PullReport::default()),
                push_report: Mutex::new(crate::push::PushReport::default()),
                mass_delete_once: Mutex::new(once),
                mass_delete_waits: std::sync::atomic::AtomicBool::new(waits),
                deletes_waiting: std::sync::atomic::AtomicU64::new(0),
                command_began: Mutex::new(None),
                one_shot_began: std::sync::atomic::AtomicI64::new(0),
                nudge: Notify::new(),
                rescan: Notify::new(),
                ops: tokio::sync::Mutex::new(()),
                push_enabled: AtomicBool::new(false),
                events,
                activity: watch::Sender::new(crate::activity::Activity::default()),
                flushes: Mutex::new(Vec::new()),
                flush_wake: Notify::new(),
                stored_taps,
                fold_lock: Mutex::new(()),
                last_milestone: Mutex::new(None),
                crypto: tokio::sync::Mutex::new(None),
                may_write: AtomicBool::new(false),
                settings_owed: AtomicBool::new(true),
                settings_wait_fetch: AtomicBool::new(false),
                settings_report: Mutex::new(Default::default()),
                settings_pass: Mutex::new(Default::default()),
                _vault_lock: vault_lock,
                _state_lock: state_lock,
            }),
        })
    }

    /// The local filters as they stand (ignore files read lazily).
    pub(crate) fn filters(&self) -> Arc<Filters> {
        self.inner.filters.lock().unwrap().clone()
    }

    /// Which layer of the local filters decides `path` (vault-relative),
    /// with the ignore files as they are on disk now.
    pub fn explain(&self, path: &str) -> crate::filters::Check {
        let f = self.filters();
        f.refresh();
        f.check(path, &self.inner.cfg.scope)
    }

    /// Where remote deletions go.
    pub fn trash(&self) -> &Trash {
        &self.inner.trash
    }

    /// The probed (or configured) filesystem rules.
    pub fn fs_rules(&self) -> &FsRules {
        &self.inner.fs
    }

    pub fn config(&self) -> &EngineConfig {
        &self.inner.cfg
    }

    /// Ask the two-way daemon for a full rescan of the vault (for example
    /// after the network came back, or from a "sync now" button).
    pub fn rescan_now(&self) {
        self.inner.rescan.notify_one();
    }

    /// The network came up or went down. When up: reconnect at once and
    /// rescan (spec: rescan when the network comes back).
    pub fn network_changed(&self, up: bool) {
        if up {
            self.nudge();
            self.rescan_now();
        }
    }

    pub fn node_id(&self) -> String {
        self.inner
            .index
            .lock()
            .unwrap()
            .get_meta(meta::NODE_ID)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Wake the daemon from a backoff sleep (e.g. the network came back).
    pub fn nudge(&self) {
        self.inner.nudge.notify_one();
    }

    pub fn report(&self) -> PullReport {
        self.inner.report.lock().unwrap().clone()
    }

    pub(crate) fn reset_report(&self) {
        *self.inner.report.lock().unwrap() = PullReport::default();
        *self.inner.settings_report.lock().unwrap() = Default::default();
    }

    pub(crate) fn with_index<T>(&self, f: impl FnOnce(&Index) -> rusqlite::Result<T>) -> Result<T> {
        let ix = self.inner.index.lock().unwrap();
        Ok(f(&ix)?)
    }

    /// Record an error for `status`. The guards' stops (the upstream stop, a
    /// lock without a rebuild) are states: recorded, and logged, when one
    /// starts or its reason changes, and left alone while the same reason
    /// holds, so their time is when the stop began and watchers see no
    /// change. `last_error` then mirrors the stop. Any other refusal repeated
    /// word for word is left alone too; other errors are recorded each time.
    pub(crate) fn record_error(&self, e: &EngineError) {
        let now = vaultfs::now_ms();
        let stop = match e {
            EngineError::Refused(r) if r.is_upstream_change() => Some(self.upstream_stop_of(r)),
            EngineError::Refused(r @ Refusal::LockedWithoutRebuild { .. }) => Some(GuardStop {
                key: meta::REMOTE_LOCKED,
                reason_key: meta::REMOTE_LOCKED_REASON,
                reason: r.reason(),
                message: r.to_string(),
            }),
            _ => None,
        };
        let vault = &self.inner.vault_canon;
        let _ = self.with_index(|ix| {
            let error = match &stop {
                Some(s) => {
                    let held = ix.get_meta(s.key)?;
                    let same = ix.get_meta(s.reason_key)?.as_deref() == Some(s.reason.as_str());
                    match held {
                        Some(v) if same => v,
                        _ => {
                            if s.key == meta::UPSTREAM_STOP {
                                warn!("upstream guard: syncing stopped for {vault}: {}", s.message);
                            } else {
                                warn!("{vault}: {}", s.message);
                            }
                            let v = format!("{now} {}", s.message);
                            ix.set_meta(s.key, &v)?;
                            ix.set_meta(s.reason_key, &s.reason)?;
                            v
                        }
                    }
                }
                None => {
                    let msg = e.to_string();
                    let before = ix.get_meta(meta::LAST_ERROR)?;
                    // "Not CouchDB" is retried like a remote failure, and
                    // re-recorded like one: a wrong URL keeps failing anew.
                    let refusal = matches!(e, EngineError::Refused(r) if *r != Refusal::NotCouchDb);
                    if refusal && before.as_deref().map(meta_text) == Some(msg.as_str()) {
                        return Ok(());
                    }
                    format!("{now} {msg}")
                }
            };
            if ix.get_meta(meta::LAST_ERROR)?.as_deref() != Some(error.as_str()) {
                ix.set_meta(meta::LAST_ERROR, &error)?;
            }
            Ok(())
        });
    }

    /// The upstream stop a refusal makes, with the newest plugin the
    /// milestone lists. Content found encrypted in a pull is a stop of its
    /// own kind: the gate passes while it holds, so only a pull that gets
    /// past it lifts it ([`Engine::clear_content_stop`]).
    fn upstream_stop_of(&self, r: &Refusal) -> GuardStop {
        let node = self.node_id();
        let milestone = self.inner.last_milestone.lock().unwrap().clone();
        let seen = milestone.and_then(|m| gate::newest_remote_plugin(&m, &node));
        let message = match seen {
            // Plaintext in an encrypted database is no newer plugin's doing.
            Some(s) if !matches!(r, Refusal::UnencryptedContent { .. }) => {
                format!("{r} (the newest plugin the remote's milestone lists: {s})")
            }
            _ => r.to_string(),
        };
        let reason = match r {
            Refusal::EncryptedContent(_) | Refusal::UnencryptedContent { .. } => format!("{CONTENT_STOP}{message}"),
            _ => message.clone(),
        };
        GuardStop {
            key: meta::UPSTREAM_STOP,
            reason_key: meta::UPSTREAM_STOP_REASON,
            reason,
            message,
        }
    }

    /// A pull got past what stopped it (content found encrypted): lift that
    /// upstream stop, and the error that mirrors it.
    fn clear_content_stop(&self) -> Result<()> {
        self.with_index(|ix| {
            let content = ix
                .get_meta(meta::UPSTREAM_STOP_REASON)?
                .is_some_and(|r| r.starts_with(CONTENT_STOP));
            if content {
                info!("upstream guard: the pull got past the encrypted content; syncing resumes");
                if ix.get_meta(meta::LAST_ERROR)? == ix.get_meta(meta::UPSTREAM_STOP)? {
                    ix.delete_meta(meta::LAST_ERROR)?;
                }
                ix.delete_meta(meta::UPSTREAM_STOP)?;
                ix.delete_meta(meta::UPSTREAM_STOP_REASON)?;
            }
            Ok(())
        })
    }

    /// The plugin guard (spec D16): refuse two-way sync on an Obsidian vault
    /// whose Self-hosted LiveSync plugin is enabled, unless allowed.
    pub fn check_plugin_guard(&self) -> Result<()> {
        if self.inner.cfg.allow_plugin {
            return Ok(());
        }
        use crate::folderkind::PluginCheck;
        let vault = self.inner.vault_canon.clone();
        let handover = self.inner.cfg.plugin_handover.clone();
        let r = match crate::folderkind::check_livesync_plugin(Path::new(&vault)) {
            PluginCheck::Clear => return Ok(()),
            PluginCheck::Enabled(why) => Refusal::PluginEnabled { vault, why, handover },
            PluginCheck::Unchecked { folder, why } => Refusal::PluginUnchecked {
                vault,
                folder,
                why,
                handover,
            },
        };
        let e = EngineError::Refused(r);
        self.record_error(&e);
        Err(e)
    }

    // ------------------------------------------------------------------
    // Connect gate
    // ------------------------------------------------------------------

    /// Run the connect gate. Never writes to the remote, except a missing
    /// encryption salt a session that may write creates once every other
    /// check passed. On first contact the PREFERRED tweaks are adopted;
    /// later they must stay the same unless `adopt_tweaks` is set. A changed
    /// milestone `created` resets the index.
    ///
    /// The gate is the only thing that settles whether the database is
    /// encrypted (see [`Encryption`]); a gate that fails, for whatever
    /// reason, unsettles it at once, so a push pass in flight fails at its
    /// next write instead of finishing with what may no longer be right.
    pub async fn connect_gate(&self, adopt_tweaks: bool) -> Result<GateReport> {
        self.gate(adopt_tweaks, false).await
    }

    /// [`Engine::connect_gate`]; with `fetching`, as for a full fetch that
    /// is about to be requested (a lock lets it through, as it does an owed one).
    async fn gate(&self, adopt_tweaks: bool, fetching: bool) -> Result<GateReport> {
        let r = self.connect_gate_inner(adopt_tweaks, fetching).await;
        if r.is_err() {
            self.inner.couch.set_encryption(Encryption::Undetermined);
        }
        let summary = match &r {
            Ok(g) => format!("ok: version {} created {} locked {}", g.version, g.created, g.locked),
            Err(e) => format!("failed: {e}"),
        };
        let now = vaultfs::now_ms();
        let _ = self.with_index(|ix| {
            ix.set_meta(meta::LAST_GATE, &format!("{now} {summary}"))?;
            if r.is_ok() {
                ix.set_meta(meta::LAST_GATE_OK, &now.to_string())?;
                // A passed gate supersedes any earlier failure, and lifts
                // the gate's stops. Content found encrypted is not the
                // gate's to judge: that stop (and its error) stays until a
                // pull gets past it, or it would come and go at every regate.
                let content_stop = ix
                    .get_meta(meta::UPSTREAM_STOP_REASON)?
                    .is_some_and(|r| r.starts_with(CONTENT_STOP));
                if content_stop {
                    // Any other error since (a lock that came and went) is
                    // superseded too: the error mirrors the stop again.
                    if let Some(stop) = ix.get_meta(meta::UPSTREAM_STOP)? {
                        if ix.get_meta(meta::LAST_ERROR)?.as_deref() != Some(stop.as_str()) {
                            ix.set_meta(meta::LAST_ERROR, &stop)?;
                        }
                    }
                } else {
                    ix.delete_meta(meta::LAST_ERROR)?;
                    if ix.get_meta(meta::UPSTREAM_STOP)?.is_some() {
                        info!("upstream guard: the remote is compatible again; syncing resumes");
                    }
                    ix.delete_meta(meta::UPSTREAM_STOP)?;
                    ix.delete_meta(meta::UPSTREAM_STOP_REASON)?;
                }
            }
            Ok(())
        });
        if let Err(e) = &r {
            self.record_error(e);
        }
        r
    }

    /// Refuse when the index was made for another vault folder.
    fn check_vault(&self, ix: &Index) -> Result<()> {
        match ix.get_meta(meta::VAULT)? {
            Some(v) if v != self.inner.vault_canon => Err(Refusal::ForeignVault {
                index_vault: v,
                vault: self.inner.vault_canon.clone(),
            }
            .into()),
            _ => Ok(()),
        }
    }

    async fn connect_gate_inner(&self, adopt_tweaks: bool, fetching: bool) -> Result<GateReport> {
        self.check_vault(&self.inner.index.lock().unwrap())?;
        let couch = &self.inner.couch;
        let root = match couch.server_root().await {
            Ok(v) => v,
            // A web page or a proxy's 404 instead of CouchDB's welcome JSON.
            Err(RemoteError::Decode { .. }) => return Err(Refusal::NotCouchDb.into()),
            Err(RemoteError::Http { status: 404 | 405, .. }) => return Err(Refusal::NotCouchDb.into()),
            Err(e) => return Err(e.into()),
        };
        if root.get("couchdb").and_then(Value::as_str) != Some("Welcome") {
            return Err(Refusal::NotCouchDb.into());
        }
        let info = couch.db_info().await?;
        // As stored: it is never encrypted, and the encryption is not
        // settled yet (it is what this gate is about to settle).
        let version_doc = match couch.fetch_doc_raw(VERSION_DOC_ID).await? {
            DocFetch::Found(d) => Some(d),
            DocFetch::Deleted | DocFetch::Missing(_) => None,
        };
        // Read before the version document is judged, so a refusal can name
        // the plugin versions the milestone lists.
        let milestone = couch.get_doc(&format!("_local/{MILESTONE_LOCAL_ID}"), false).await?;
        if let Some(m) = &milestone {
            *self.inner.last_milestone.lock().unwrap() = Some(m.clone());
        }
        let version = gate::assess_version_doc(version_doc.as_ref(), info.doc_count > 0)?;
        let milestone = Milestone::parse(&milestone.ok_or(Refusal::MissingMilestone)?)?;
        let node_id = self.node_id();
        let (fresh, rebuilt, owed) = {
            let ix = self.inner.index.lock().unwrap();
            let stored = ix.get_meta(meta::CREATED)?.and_then(|s| s.parse::<i64>().ok());
            // A lingering `resolve_owed` only counts for the database
            // (`created`) whose lock it was set for.
            let resolve_owed = ix.get_meta(meta::RESOLVE_OWED)?.as_deref() == Some(&milestone.created.to_string());
            (
                stored.is_none(),
                stored.is_some_and(|c| c != milestone.created),
                fetching || ix.get_meta(meta::NEEDS_FETCH)?.is_some() || resolve_owed,
            )
        };
        // A lock (after a rebuild elsewhere) is upstream's "fetch again":
        // a client that is about to do a full fetch anyway may proceed, and
        // is marked resolved once the fetch is complete.
        let mut fetch_to_resolve = false;
        let mut lets_us_in = false;
        match gate::assess_milestone(&milestone, &node_id) {
            Ok(()) => lets_us_in = true,
            Err(Refusal::Locked | Refusal::Cleaned) if fresh || rebuilt || owed => fetch_to_resolve = true,
            // This device synced with this very database (`created`), and
            // it was locked without being rebuilt: a person's call, so the
            // refusal says who holds the lock and what the ways out are.
            Err(Refusal::Locked) => {
                let raw = self.inner.last_milestone.lock().unwrap().clone().unwrap_or_default();
                let holders = gate::lock_holders(&raw);
                return Err(Refusal::LockedWithoutRebuild { holders }.into());
            }
            Err(e) => return Err(e.into()),
        }
        // No lock against this device without a rebuild any more, whatever
        // the rest of the gate finds.
        self.with_index(|ix| {
            if ix.get_meta(meta::REMOTE_LOCKED)?.is_some() {
                info!("the remote no longer refuses this device with a lock");
            }
            ix.delete_meta(meta::REMOTE_LOCKED)?;
            ix.delete_meta(meta::REMOTE_LOCKED_REASON)
        })?;
        let preferred = milestone.preferred().ok_or(Refusal::MissingPreferredTweaks)?.clone();
        gate::assess_supported_tweaks(&preferred)?;
        let label = couch.label().to_string();
        // The index's refusals, read-only, before the encryption setup may
        // create a salt: a vault pointed at the wrong database writes nothing
        // to it. (Checked again below, under the lock, before recording.)
        self.index_refusals(&self.inner.index.lock().unwrap(), &label, &preferred, adopt_tweaks)?;
        let params = couch.get_doc(&format!("_local/{SYNC_PARAMS_LOCAL_ID}"), false).await?;
        // Before anything else is decided or recorded: a wrong or missing
        // passphrase stops here.
        let params = self.setup_encryption(&preferred, params).await?;
        let salt = params
            .as_ref()
            .and_then(|p| p.get("pbkdf2salt"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let mut adopted_now = false;
        let mut rebuild = false;
        {
            // No push pass or batch runs while the index may be reset.
            let _ops = self.inner.ops.lock().await;
            let ix = self.inner.index.lock().unwrap();
            self.check_vault(&ix)?;
            if ix.get_meta(meta::VAULT)?.is_none() {
                ix.set_meta(meta::VAULT, &self.inner.vault_canon)?;
            }
            let (adopted, diff, unknown) = self.index_refusals(&ix, &label, &preferred, adopt_tweaks)?;
            if ix.get_meta(meta::REMOTE)?.is_none() {
                ix.set_meta(meta::REMOTE, &label)?;
            }
            if adopted.is_none() || !diff.is_empty() || !unknown.is_empty() {
                if !diff.is_empty() || !unknown.is_empty() {
                    let all: Vec<String> = diff.iter().chain(&unknown).cloned().collect();
                    warn!("adopting changed or new PREFERRED tweaks: {}", all.join("; "));
                }
                ix.set_meta(meta::TWEAKS, &serde_json::to_string(&preferred).unwrap())?;
                adopted_now = true;
            }
            match ix.get_meta(meta::CREATED)?.and_then(|s| s.parse::<i64>().ok()) {
                Some(c) if c != milestone.created => {
                    warn!(
                        "remote milestone `created` changed ({c} -> {}): the remote was rebuilt elsewhere; resetting the index and refetching",
                        milestone.created
                    );
                    ix.reset_for_rebuild()?;
                    let now = vaultfs::now_ms();
                    ix.set_meta(meta::REBUILD_AT, &now.to_string())?;
                    ix.set_meta(
                        meta::REBUILD_WAIT,
                        &format!("{now} owed: the refetch waits for the rebuilt remote to stop changing before anything is pushed"),
                    )?;
                    rebuild = true;
                }
                _ => {}
            }
            if fresh || rebuild {
                ix.set_meta(meta::NEEDS_FETCH, &vaultfs::now_ms().to_string())?;
                ix.set_meta(meta::RECONCILE, &vaultfs::now_ms().to_string())?;
            }
            if fetch_to_resolve {
                ix.set_meta(meta::RESOLVE_OWED, &milestone.created.to_string())?;
            } else if lets_us_in {
                // Nothing left to resolve (unlocked, or we are accepted).
                ix.delete_meta(meta::RESOLVE_OWED)?;
            }
            ix.set_meta(meta::CREATED, &milestone.created.to_string())?;
            ix.set_meta(meta::VERSION, &version.to_string())?;
            match &salt {
                Some(s) => ix.set_meta(meta::SALT, s)?,
                None => ix.delete_meta(meta::SALT)?,
            }
        }

        let case_sensitive = preferred
            .get("handleFilenameCaseSensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_mb = self
            .inner
            .cfg
            .max_size_mb
            .unwrap_or_else(|| gate::max_size_mb(&preferred));
        let needs_full_fetch = self.with_index(|ix| ix.get_meta(meta::NEEDS_FETCH))?.is_some();
        {
            let mut rt = self.inner.runtime.lock().unwrap();
            rt.case_sensitive_ids = case_sensitive;
            rt.split = SplitParams::from_tweaks(&preferred);
            rt.preferred = preferred.clone();
            rt.max_size_bytes = if max_mb == 0 { None } else { Some(max_mb * 1024 * 1024) };
        }
        let filters = self
            .inner
            .cfg
            .filter_settings()
            .build(Path::new(&self.inner.vault_canon), case_sensitive)
            .map_err(EngineError::Other)?;
        *self.inner.filters.lock().unwrap() = Arc::new(filters);
        Ok(GateReport {
            remote: label,
            node_id,
            version,
            doc_count: info.doc_count,
            created: milestone.created,
            locked: milestone.locked,
            accepted_nodes: milestone.accepted_nodes.len(),
            adopted_tweaks_now: adopted_now,
            rebuild_detected: rebuild,
            salt_present: salt.is_some(),
            max_size_mb: max_mb,
            case_sensitive,
            fetch_to_resolve,
            needs_full_fetch,
        })
    }

    /// What the index refuses about this remote, without changing it: an
    /// index made for another database, and PREFERRED tweaks that differ
    /// from the adopted ones (or that it does not know) unless
    /// `adopt_tweaks`. Returns the adopted tweaks, the differences and the
    /// unknown ones.
    #[allow(clippy::type_complexity)]
    fn index_refusals(
        &self,
        ix: &Index,
        label: &str,
        preferred: &Map<String, Value>,
        adopt_tweaks: bool,
    ) -> Result<(Option<Map<String, Value>>, Vec<String>, Vec<String>)> {
        if let Some(r) = ix.get_meta(meta::REMOTE)?.filter(|r| r != label) {
            return Err(Refusal::ForeignIndex(r).into());
        }
        let adopted: Option<Map<String, Value>> =
            ix.get_meta(meta::TWEAKS)?.and_then(|s| serde_json::from_str(&s).ok());
        // Settings a newer plugin added are refused like changed ones,
        // also at first contact, until a person adopts them.
        let unknown = gate::unknown_tweaks(adopted.as_ref(), preferred);
        let diff = adopted
            .as_ref()
            .map(|a| gate::compare_tweaks(a, preferred))
            .unwrap_or_default();
        if !adopt_tweaks {
            if !diff.is_empty() {
                return Err(Refusal::TweakMismatch(diff.join("; ")).into());
            }
            if !unknown.is_empty() {
                return Err(Refusal::UnknownTweaks(unknown.join(", ")).into());
            }
        }
        Ok((adopted, diff, unknown))
    }

    // ------------------------------------------------------------------
    // End-to-end encryption
    // ------------------------------------------------------------------

    /// Match the vault's passphrase with the remote's `encrypt`, and with
    /// encryption on: the PBKDF2 salt (created by a session that may write,
    /// when there is none), the key (derived once per salt, off the async
    /// threads), the passphrase checked against the database, then the
    /// transform and the chunk IDs. Returns the sync parameters as they are now.
    ///
    /// Settles the `Couch`'s [`Encryption`]. Whenever what it finds is not
    /// what is in use (another salt, encryption turned on or off, a
    /// refusal), it unsettles it first, before anything slow, so writes stop
    /// at once rather than when a new key is ready.
    async fn setup_encryption(&self, preferred: &Map<String, Value>, params: Option<Value>) -> Result<Option<Value>> {
        use livesync_crypto::{parse_pbkdf2_salt, SyncParamsError};
        let couch = &self.inner.couch;
        let encrypt = preferred.get("encrypt").and_then(Value::as_bool).unwrap_or(false);
        let passphrase = self.inner.cfg.passphrase.clone().filter(|p| !p.is_empty());
        let mut session = self.inner.crypto.lock().await;
        let pass = match (encrypt, passphrase) {
            (false, None) => {
                *session = None;
                self.inner.runtime.lock().unwrap().chunk_ids = livesync_model::chunk::ChunkIdScheme::Plain;
                couch.set_encryption(Encryption::Plaintext);
                return Ok(params);
            }
            (false, Some(_)) => {
                couch.set_encryption(Encryption::Undetermined);
                return Err(Refusal::PassphraseOnPlainDatabase.into());
            }
            (true, None) => {
                couch.set_encryption(Encryption::Undetermined);
                return Err(Refusal::PassphraseMissing {
                    how: self.inner.cfg.passphrase_how.clone(),
                }
                .into());
            }
            (true, Some(p)) => p,
        };
        let id = format!("_local/{SYNC_PARAMS_LOCAL_ID}");
        let parsed = params.as_ref().map(parse_pbkdf2_salt);
        let same_salt = matches!((&parsed, session.as_ref()), (Some(Ok(salt)), Some(s)) if s.salt == *salt);
        if !same_salt {
            // Not the salt the transform in use was made for (or none, or
            // the database was plaintext until now): no write goes out with
            // it while the new one is set up, or after a refusal.
            couch.set_encryption(Encryption::Undetermined);
        }
        let (params, salt) = match parsed {
            Some(Ok(salt)) => (params, salt),
            Some(Err(SyncParamsError::InvalidSalt | SyncParamsError::NotAnObject)) => {
                return Err(Refusal::NoSyncParameters(
                    "holds a salt that is not base64".into(),
                    "lsync does not guess a salt; repair the document with an official client".into(),
                )
                .into())
            }
            None | Some(Err(SyncParamsError::NoSalt)) => {
                let what = if params.is_some() { "has no salt" } else { "is missing" };
                if !self.inner.may_write.load(Ordering::SeqCst) {
                    return Err(Refusal::NoSyncParameters(
                        what.into(),
                        "a read-only pull never writes to the remote, so it cannot create one: run a two-way `lsync sync` once, or sync with an official client".into(),
                    )
                    .into());
                }
                let any = couch
                    .all_docs_page_raw(Some(ENCRYPTED_CHUNKS.0), Some(ENCRYPTED_CHUNKS.1), 1, false)
                    .await?;
                if !any.is_empty() {
                    return Err(Refusal::NoSyncParameters(
                        what.into(),
                        "but the database holds encrypted chunks already, which a new salt would not decrypt; lsync does not create one. Check the database with an official client".into(),
                    )
                    .into());
                }
                let params = self.create_sync_params(params).await?;
                match params.as_ref().map(parse_pbkdf2_salt) {
                    Some(Ok(salt)) => (params, salt),
                    _ => {
                        return Err(Refusal::NoSyncParameters(
                            what.into(),
                            "and it could not be created; try again".into(),
                        )
                        .into())
                    }
                }
            }
        };
        if let Some(sess) = session.as_ref().filter(|s| s.salt == salt) {
            couch.set_encryption(Encryption::Encrypted(sess.cipher.clone()));
            return Ok(params);
        }
        if session.is_some() {
            warn!("the remote's encryption salt ({id}) changed; deriving the key again");
        }
        let (key_pass, key_salt) = (pass.clone(), salt.clone());
        let key =
            tokio::task::spawn_blocking(move || livesync_crypto::KeyContext::derive(key_pass.expose(), &key_salt))
                .await
                .map_err(EngineError::other)?;
        let cipher = Arc::new(livesync_crypto::DocumentCipher::new(
            key,
            self.inner.cfg.accept_unencrypted_content,
        ));
        self.verify_passphrase(&cipher).await?;
        let ids = livesync_model::chunk::ChunkIdScheme::Encrypted(
            livesync_model::chunk::PassphraseHash::from_passphrase(pass.expose()),
        );
        self.inner.runtime.lock().unwrap().chunk_ids = ids;
        couch.set_encryption(Encryption::Encrypted(cipher.clone()));
        *session = Some(CryptoSession { salt, cipher });
        info!("end-to-end encryption: the passphrase opens the remote database");
        Ok(params)
    }

    /// The passphrase against what the database holds, read-only and in a
    /// handful of requests:
    ///
    /// - the `syncinfo` document, when there is one: it decrypts, or the
    ///   passphrase is wrong;
    /// - one chunk of each of the most recently changed files (what the
    ///   other devices write now): these must decrypt. One that does not,
    ///   beside others that do or beside a `syncinfo` or older chunk that
    ///   does, is taken for damage (its file is held when it is pulled);
    ///   none decrypting, or more failing than decrypting, is a wrong
    ///   passphrase;
    /// - without recent V2 chunks, the first V2 chunks in key order, any one
    ///   of which decrypting proves it (a damaged one does not disprove it).
    ///
    /// An empty database has nothing to check.
    async fn verify_passphrase(&self, cipher: &livesync_crypto::DocumentCipher) -> Result<()> {
        use livesync_crypto::CryptoError;
        let couch = &self.inner.couch;
        let mut anchored = false;
        if let DocFetch::Found(info) = couch.fetch_doc_raw(livesync_crypto::ids::SYNCINFO_ID).await? {
            let sealed = info
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(|d| d.starts_with(livesync_crypto::HKDF_PREFIX));
            if sealed {
                match cipher.outgoing(info) {
                    Ok(_) => anchored = true,
                    Err(CryptoError::Authentication) => {
                        return Err(Refusal::WrongPassphrase("the `syncinfo` document".into()).into())
                    }
                    Err(e) => debug!("syncinfo does not tell the passphrase ({e}); trying chunks"),
                }
            }
        }

        // The most recently changed files, one chunk each.
        let mut keys: Vec<String> = Vec::new();
        for doc in couch.recent_docs_raw(PASSPHRASE_RECENT_DOCS).await? {
            let file = matches!(doc.get("type").and_then(Value::as_str), Some("plain" | "newnote"))
                && doc.get("deleted").and_then(Value::as_bool) != Some(true);
            let first = doc.get("children").and_then(Value::as_array).and_then(|c| {
                c.iter()
                    .filter_map(Value::as_str)
                    .find(|c| livesync_crypto::ids::is_encrypted_chunk_id(c))
            });
            if let Some(c) = first.filter(|_| file) {
                if !keys.iter().any(|k| k == c) {
                    keys.push(c.to_string());
                }
            }
            if keys.len() >= PASSPHRASE_RECENT_FILES {
                break;
            }
        }
        let (mut ok, mut bad) = (0usize, Vec::new());
        if !keys.is_empty() {
            for doc in couch
                .all_docs_by_keys_raw(&keys)
                .await?
                .into_iter()
                .filter_map(|r| r.doc)
                .filter(|d| !d.is_null())
            {
                if !is_v2_chunk(&doc) {
                    continue;
                }
                let id = doc.get("_id").and_then(Value::as_str).unwrap_or_default().to_string();
                match cipher.outgoing(doc) {
                    Ok(_) => ok += 1,
                    Err(CryptoError::Authentication) => bad.push(id),
                    Err(e) => debug!("chunk {id} does not tell the passphrase ({e})"),
                }
            }
        }
        if !bad.is_empty() {
            let named = || format!("encrypted chunk {} of the most recently changed files", bad.join(", "));
            if ok < bad.len() && (bad.len() > 1 || ok > 0) {
                return Err(Refusal::WrongPassphrase(named()).into());
            }
            if ok == 0 && !anchored {
                // One recent file, and its chunk fails: damage, or the
                // wrong passphrase. Older chunks tell.
                anchored = self.verify_by_first_chunks(cipher).await.is_ok();
                if !anchored {
                    return Err(Refusal::WrongPassphrase(named()).into());
                }
            }
            warn!(
                "{} does not decrypt, but the passphrase opens the rest; taken for damage (the file is held)",
                named()
            );
            return Ok(());
        }
        if ok > 0 || anchored {
            return Ok(());
        }
        self.verify_by_first_chunks(cipher).await
    }

    /// The passphrase against the first V2 chunks in key order: any one that
    /// decrypts proves it (one damaged chunk does not make it wrong).
    async fn verify_by_first_chunks(&self, cipher: &livesync_crypto::DocumentCipher) -> Result<()> {
        use livesync_crypto::CryptoError;
        let rows = self
            .inner
            .couch
            .all_docs_page_raw(
                Some(ENCRYPTED_CHUNKS.0),
                Some(ENCRYPTED_CHUNKS.1),
                PASSPHRASE_PROBE_PAGE,
                true,
            )
            .await?;
        let mut tried = Vec::new();
        let mut seen = 0usize;
        for doc in rows.into_iter().filter_map(|r| r.doc).filter(|d| !d.is_null()) {
            seen += 1;
            if !is_v2_chunk(&doc) {
                continue;
            }
            let id = doc.get("_id").and_then(Value::as_str).unwrap_or_default().to_string();
            match cipher.outgoing(doc) {
                Ok(_) => return Ok(()),
                Err(CryptoError::Authentication) => tried.push(id),
                Err(e) => debug!("chunk {id} does not tell the passphrase ({e})"),
            }
            if tried.len() >= PASSPHRASE_PROBES {
                break;
            }
        }
        match (seen, tried.is_empty()) {
            (0, _) => Ok(()),
            (_, false) => Err(Refusal::WrongPassphrase(format!("encrypted chunk {}", tried.join(", "))).into()),
            (n, true) => Err(Refusal::UnverifiablePassphrase(format!(
                "none of the first {n} encrypted chunks is V2 ciphertext (\"%=\"), the only kind lsync reads"
            ))
            .into()),
        }
    }

    /// Write the sync parameters with a new PBKDF2 salt (upstream's
    /// `SyncParamsHandler`), keeping another device's when it wrote first.
    async fn create_sync_params(&self, existing: Option<Value>) -> Result<Option<Value>> {
        use rand::RngCore;
        let couch = &self.inner.couch;
        let id = format!("_local/{SYNC_PARAMS_LOCAL_ID}");
        let mut current = existing;
        for _ in 0..3 {
            if current
                .as_ref()
                .is_some_and(|p| livesync_crypto::parse_pbkdf2_salt(p).is_ok())
            {
                return Ok(current);
            }
            let mut raw = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut raw);
            let salt = codec::base64_encode(&raw);
            let doc = match current.take() {
                Some(mut d) => {
                    d["pbkdf2salt"] = Value::from(salt);
                    d
                }
                None => serde_json::json!({
                    "_id": id, "type": "sync-parameters", "protocolVersion": 2, "pbkdf2salt": salt
                }),
            };
            match couch.put_doc(&doc).await? {
                PutOutcome::Saved { .. } => info!("created the remote's encryption salt ({id})"),
                // Another device wrote it meanwhile: theirs is the one.
                PutOutcome::Conflict => debug!("{id} was written meanwhile; reading it again"),
            }
            current = couch.get_doc(&id, false).await?;
        }
        Ok(current)
    }

    /// Register this node in the milestone (`node_info`, `tweak_values`,
    /// `node_chunk_info`), and with `mark_resolved` add it to
    /// `accepted_nodes`. Writes only when something changed. Returns whether
    /// it wrote.
    pub(crate) async fn register_node(&self, mark_resolved: bool) -> Result<bool> {
        let id = format!("_local/{MILESTONE_LOCAL_ID}");
        let device = self.device_info();
        let node = self.node_id();
        let tweaks = self.inner.runtime.lock().unwrap().preferred.clone();
        for _ in 0..3 {
            let current = self
                .inner
                .couch
                .get_doc(&id, false)
                .await?
                .ok_or(Refusal::MissingMilestone)?;
            // Never register (let alone mark resolved) against a database
            // other than the one this index was fetched from: it may have
            // been rebuilt again since the gate ran.
            let stored = self.with_index(|ix| ix.get_meta(meta::CREATED))?;
            let created = current.get("created").and_then(Value::as_i64).map(|c| c.to_string());
            if stored.is_some() && created != stored {
                return Err(EngineError::Other(format!(
                    "the remote milestone changed (created {} -> {}); checking the remote again before registering",
                    stored.unwrap_or_default(),
                    created.unwrap_or_default()
                )));
            }
            let Some(updated) = register_node(&current, &node, &device, &tweaks, vaultfs::now_ms(), mark_resolved)
            else {
                return Ok(false);
            };
            match self.inner.couch.put_doc(&updated).await? {
                PutOutcome::Saved { .. } => {
                    self.with_index(|ix| ix.set_meta(meta::REGISTERED, &vaultfs::now_ms().to_string()))?;
                    info!(
                        "registered node {node} in the milestone{}",
                        if mark_resolved { " (marked resolved)" } else { "" }
                    );
                    return Ok(true);
                }
                PutOutcome::Conflict => continue, // someone else wrote it; re-read
            }
        }
        Err(EngineError::Other(
            "milestone kept changing while registering this node".into(),
        ))
    }

    fn device_info(&self) -> DeviceInfo {
        let vault_name = Path::new(&self.inner.vault_canon)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        DeviceInfo {
            device_name: self
                .inner
                .cfg
                .device_name
                .clone()
                .unwrap_or_else(|| format!("lsync-{}", crate::platform::hostname())),
            vault_name,
            app_version: "lsync".into(),
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            platform: Some(crate::platform::platform_name().into()),
        }
    }

    // ------------------------------------------------------------------
    // Pull
    // ------------------------------------------------------------------

    fn since(&self) -> Result<Option<Value>> {
        Ok(self
            .with_index(|ix| ix.get_meta(meta::SINCE))?
            .and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// One-shot pull: gate, then page through `_changes` until caught up,
    /// then retry pending documents once.
    pub async fn pull_once(&self) -> Result<PullReport> {
        let start = Instant::now();
        self.reset_report();
        let gate = self.connect_gate(false).await?;
        info!(
            "gate ok: {} (version {}, {} docs)",
            gate.remote, gate.version, gate.doc_count
        );
        let old_scope = self.apply_scope_narrowing()?;
        self.filters_narrowing().await?;
        self.prepare_vault();
        self.catch_up(start).await?;
        self.finish_read_only_fetch()?;
        self.settings_if_owed().await?;
        self.scope_catch_up(&old_scope).await?;
        self.filters_catch_up().await?;
        self.retry_pending(true).await?;
        self.with_index(|ix| ix.set_meta(meta::LAST_PULL, &vaultfs::now_ms().to_string()))?;
        let mut rep = self.report();
        rep.elapsed_ms = start.elapsed().as_millis() as u64;
        rep.pending = self.with_index(|ix| ix.pending(None))?.len() as u64;
        rep.settings = self.settings_table().map(|_| self.settings_report());
        Ok(rep)
    }

    /// A read-only pull caught up. It completes an owed full fetch only when
    /// nothing else is owed with it: after a rebuild the quiet wait, and
    /// after a lock was let through the resolution, belong to the two-way
    /// side, so the flag stays set for it (and pushes stay held).
    fn finish_read_only_fetch(&self) -> Result<()> {
        self.with_index(|ix| {
            if ix.get_meta(meta::NEEDS_FETCH)?.is_some()
                && ix.get_meta(meta::REBUILD_WAIT)?.is_none()
                && ix.get_meta(meta::RESOLVE_OWED)?.is_none()
            {
                ix.delete_meta(meta::NEEDS_FETCH)?;
                // Settings removals held for the fetch may go now.
                self.owe_settings_after_fetch();
            }
            Ok(())
        })
    }

    /// Page through `_changes` (no longpoll) until caught up, persisting
    /// `since` after each fully applied page.
    pub(crate) async fn catch_up(&self, start: Instant) -> Result<()> {
        loop {
            let before = self.report();
            let since = self.since()?;
            let resp = self
                .inner
                .couch
                .changes(&ChangesQuery {
                    since,
                    limit: self.inner.cfg.batch_limit,
                    longpoll: false,
                    heartbeat_ms: 0,
                    idle_timeout: None,
                })
                .await?;
            let n = resp.results.len();
            if let Err(e) = self.apply_batch(resp.results).await {
                // A content stop (plaintext in an encrypted database, or
                // content this vault cannot read) shows in `status` from
                // here, for one-shot commands as for the daemon.
                if let EngineError::Refused(Refusal::EncryptedContent(_) | Refusal::UnencryptedContent { .. }) = &e {
                    self.record_error(&e);
                }
                return Err(e);
            }
            self.with_index(|ix| ix.set_meta(meta::SINCE, &seq_to_string(&resp.last_seq)))?;
            if n > 0 {
                self.log_progress(start, &before, resp.pending);
            }
            if n == 0 || resp.pending == Some(0) {
                self.settings_if_owed().await?;
                return self.clear_content_stop();
            }
        }
    }

    /// After a passed gate: remove temp files left by an interrupted run (safe,
    /// since this process holds the vault) and make sure `.nomedia` exists.
    pub(crate) fn prepare_vault(&self) {
        let vault = &self.inner.cfg.vault;
        // Our temp files lie where we write: not in ignored folders, nor in
        // dot-folders other than allowlisted ones.
        let filters = self.filters();
        let settings = self.settings_table().is_some();
        let swept = vaultfs::sweep_temp_files_in(vault, |rel| {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            // Settings sync writes in `.obsidian/` (symlinks are never entered).
            if settings && (rel == livesync_model::hidden::CONFIG_DIR || livesync_model::hidden::in_config_dir(rel)) {
                return livesync_model::settings::never_synced(rel).is_none();
            }
            (!name.starts_with('.') || filters.dot.covers(rel))
                && !matches!(filters.folder_state(rel), IgnoreState::Ignored(_))
        });
        if swept > 0 {
            info!("removed {swept} stale temp files");
        }
        if !self.inner.cfg.write_nomedia {
            return;
        }
        match vaultfs::ensure_nomedia(vault) {
            Ok(true) => info!("created .nomedia at the vault root"),
            Ok(false) => {}
            Err(e) => warn!("cannot create .nomedia at the vault root: {e}"),
        }
    }

    /// One line per applied batch: what this batch did, then running totals.
    fn log_progress(&self, start: Instant, before: &PullReport, pending: Option<u64>) {
        let total = self.report();
        let d = total.delta(before);
        info!(
            "batch: {} changes, {} written, {} adopted, {} unchanged, {} deleted, {} dirty, {} chunks ({:.1} MB); remaining {}; totals since {:.0}s ago: {} batches, {} changes, {} written",
            d.changes,
            d.written,
            d.adopted,
            d.unchanged,
            d.deleted,
            d.dirty,
            d.chunks_fetched,
            d.chunk_bytes as f64 / 1e6,
            pending.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
            start.elapsed().as_secs_f64(),
            total.batches,
            total.changes,
            total.written
        );
    }

    /// Apply one page of changes. The caller persists `since` afterwards.
    pub(crate) async fn apply_batch(&self, rows: Vec<ChangeRow>) -> Result<()> {
        let _ops = self.inner.ops.lock().await;
        // Ignore files are read afresh for every batch.
        let filters = self.filters();
        filters.refresh();
        {
            let mut r = self.inner.report.lock().unwrap();
            r.batches += 1;
            r.changes += rows.len() as u64;
        }
        // Last occurrence of each document wins.
        let mut order: Vec<String> = Vec::new();
        let mut by_id: HashMap<String, Value> = HashMap::new();
        // Documents the encryption transform refused, held (never applied).
        let mut held: HashMap<String, Box<livesync_remote::Undecryptable>> = HashMap::new();
        for row in rows {
            if let Some(u) = row.undecryptable {
                // Plaintext in an encrypted database: the pull stops before
                // anything of this batch is applied, as upstream's does.
                held_or_stop(&u)?;
                by_id.remove(&row.id);
                held.insert(row.id, u);
                continue;
            }
            held.remove(&row.id);
            if row.id.starts_with(livesync_model::hidden::HIDDEN_PREFIX) && self.settings_table().is_some() {
                self.owe_settings();
            }
            let doc = match row.doc {
                Some(d) => d,
                None if row.deleted => {
                    serde_json::json!({"_id": row.id, "_rev": row.changes.first().map(|c| c.rev.clone()), "_deleted": true})
                }
                None => continue,
            };
            if !by_id.contains_key(&row.id) {
                order.push(row.id.clone());
            }
            by_id.insert(row.id, doc);
        }

        let mut writes: Vec<FileDoc> = Vec::new();
        // With the document when it is a soft deletion (it keeps its body).
        let mut deletes: Vec<(String, Option<String>, Option<FileDoc>)> = Vec::new();
        // Deleted winners that still have live conflicting revisions.
        let mut conflicted_deletes: Vec<FileDoc> = Vec::new();
        let mut skips: Vec<(FileDoc, Skip)> = Vec::new();
        // At paths the ignore files hide (untracked, file left alone), or
        // cannot judge (deferred).
        let mut hidden: Vec<FileDoc> = Vec::new();
        let mut undecided: Vec<(FileDoc, String)> = Vec::new();
        let mut ignored = 0u64;
        // Pre-scan: refusals stop the batch before anything is applied.
        for id in &order {
            let Some(doc) = by_id.get(id) else { continue };
            match classify_doc(doc) {
                Classified::VersionDoc(v) => {
                    gate::assess_version_doc(Some(&v), true)?;
                    ignored += 1;
                }
                Classified::Encrypted { id } => return Err(Refusal::EncryptedContent(format!("document {id}")).into()),
                Classified::Tombstone { id, .. } => {
                    if id.starts_with("h:") {
                        ignored += 1;
                    } else {
                        let rev = doc.get("_rev").and_then(Value::as_str).map(str::to_string);
                        deletes.push((id, rev, None));
                    }
                }
                Classified::LegacyNote { id, path } => {
                    let path = path.unwrap_or_else(|| id.clone());
                    if is_internal_id(&id)
                        || filters.path_skip(&path).is_some()
                        || !self.inner.cfg.scope.contains(&path)
                        || !matches!(filters.ignore_state(&path), IgnoreState::Synced { .. })
                    {
                        ignored += 1;
                    } else {
                        let f = FileDoc {
                            id,
                            rev: doc.get("_rev").and_then(Value::as_str).unwrap_or_default().to_string(),
                            path,
                            kind: FileKind::Plain,
                            children: vec![],
                            mtime: 0,
                            ctime: 0,
                            size: 0,
                            deleted: false,
                            conflicts: vec![],
                            eden: Default::default(),
                        };
                        skips.push((f, Skip::Legacy));
                    }
                }
                Classified::Other { .. } => ignored += 1,
                Classified::File(f) => {
                    if let Some(c) = self.unreadable_child(&f) {
                        return Err(Refusal::EncryptedContent(format!("chunk {c} of {}", f.path)).into());
                    }
                    if is_internal_id(&f.id) {
                        ignored += 1;
                    } else if !self.inner.cfg.scope.contains(&f.path) {
                        // Outside the folder scope: invisible, whatever the
                        // path (dot-paths too). No row, and a remote deletion
                        // never touches the local file.
                        *self
                            .inner
                            .report
                            .lock()
                            .unwrap()
                            .skipped
                            .entry("out-of-scope".into())
                            .or_default() += 1;
                    } else {
                        match filters.ignore_state(&f.path) {
                            IgnoreState::Ignored(_) => hidden.push(f),
                            IgnoreState::Unknown { file, why } => {
                                undecided.push((f, format!("ignore file {file} {why}")))
                            }
                            IgnoreState::Synced { .. } if f.deleted && !f.conflicts.is_empty() => {
                                conflicted_deletes.push(f)
                            }
                            IgnoreState::Synced { .. } if f.deleted => {
                                deletes.push((f.id.clone(), Some(f.rev.clone()), Some(f)))
                            }
                            IgnoreState::Synced { .. } => match self.skip_reason(&f) {
                                Some(s) => skips.push((f, s)),
                                None => writes.push(f),
                            },
                        }
                    }
                }
            }
        }
        self.inner.report.lock().unwrap().ignored_docs += ignored;

        // Deletions and skips are quick, local-only work.
        let this = self.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            for u in held.into_values() {
                this.hold_undecryptable(&u)?;
            }
            for (id, rev, doc) in deletes {
                this.apply_delete(&id, rev.as_deref(), doc.as_ref())?;
            }
            for f in conflicted_deletes {
                this.apply_conflicted_delete(&f)?;
            }
            for (f, s) in skips {
                this.apply_skip(&f, &s)?;
            }
            for f in hidden {
                this.apply_ignored(&f)?;
            }
            for (f, why) in undecided {
                this.defer_doc(&f, &why)?;
            }
            Ok(())
        })
        .await
        .map_err(EngineError::other)??;

        // Writes: grouped into units so chunk fetches are batched, with a
        // bounded number of units in flight.
        let units = self.group_units(writes);
        let results: Vec<Result<()>> = stream::iter(units)
            .map(|u| {
                let this = self.clone();
                async move { this.process_unit(u).await }
            })
            .buffer_unordered(self.inner.cfg.concurrency.max(1))
            .collect()
            .await;
        for r in results {
            r?;
        }
        Ok(())
    }

    /// An encrypted chunk in a document of a database this vault does not
    /// decrypt (its settings say `encrypt=false`).
    pub(crate) fn unreadable_child<'a>(&self, f: &'a FileDoc) -> Option<&'a String> {
        if self.inner.couch.cipher().is_some() {
            return None;
        }
        f.children
            .iter()
            .find(|c| livesync_crypto::ids::is_encrypted_chunk_id(c))
    }

    pub(crate) fn skip_reason(&self, f: &FileDoc) -> Option<Skip> {
        let filters = self.filters();
        if let Some(p) = filters.path_skip(&f.path) {
            return Some(Skip::Path(p));
        }
        if let Some(why) = self.inner.fs.unwritable_reason(&f.path) {
            return Some(Skip::Unwritable(why));
        }
        // Rejected by the filesystem before: do not fetch it again.
        if let Ok(Some(b)) = self.with_index(|ix| ix.by_doc(&f.id)) {
            if b.state == State::Skipped && b.path == f.path {
                if let Some(n) = b.note.as_deref().filter(|n| n.starts_with(UNWRITABLE_NOTE)) {
                    let detail = n.strip_prefix(UNWRITABLE_NOTE).unwrap_or_default();
                    return Some(Skip::Unwritable(detail.trim_start_matches([':', ' ']).to_string()));
                }
            }
        }
        match filters.regex_skip(&f.path) {
            Some(true) => return Some(Skip::NotOnly),
            Some(false) => return Some(Skip::Ignored),
            None => {}
        }
        let rt = self.inner.runtime.lock().unwrap();
        if let Some(max) = rt.max_size_bytes {
            if f.size > max {
                return Some(Skip::TooLarge(f.size));
            }
        }
        None
    }

    fn apply_skip(&self, f: &FileDoc, s: &Skip) -> Result<()> {
        *self
            .inner
            .report
            .lock()
            .unwrap()
            .skipped
            .entry(s.label().to_string())
            .or_default() += 1;
        let note = match s {
            Skip::TooLarge(n) => format!("too large ({n} bytes)"),
            Skip::Unwritable(why) => {
                warn!(
                    "{}: skipped, the vault's filesystem cannot hold this name ({why})",
                    f.path
                );
                format!("{UNWRITABLE_NOTE}: {why}")
            }
            Skip::Collision(other) => {
                warn!(
                    "{}: skipped, it would land on the same file as {other} on this filesystem",
                    f.path
                );
                format!("{COLLISION_NOTE} {other}")
            }
            other => other.label().to_string(),
        };
        // Seen, not applied. A legacy note's body is not read, so there is
        // nothing to rebuild it from.
        let seen = (!matches!(s, Skip::Legacy))
            .then(|| RevisionRow::of_doc(f, None, Origin::Remote, false, vaultfs::now_ms()));
        self.with_index(|ix| {
            ix.atomically(|ix| {
                let row = match ix.by_doc(&f.id)? {
                    // Keep what we know about the file on disk; just stop syncing it.
                    Some(mut b) if b.path == f.path => {
                        b.state = State::Skipped;
                        b.note = Some(note);
                        b
                    }
                    _ => FileRow {
                        path: f.path.clone(),
                        doc_id: f.id.clone(),
                        base_rev: None,
                        base_children: vec![],
                        disk_mtime: None,
                        disk_size: None,
                        disk_hash: None,
                        state: State::Skipped,
                        note: Some(note),
                    },
                };
                ix.upsert(&row)?;
                if let Some(r) = &seen {
                    ix.record_revision(r)?;
                }
                ix.remove_pending(&f.id)
            })
        })
    }

    /// A remote document at a path the ignore files hide: not written, and
    /// a row this index had for it is dropped (the file stays as it is, and
    /// the remote document is left alone).
    fn apply_ignored(&self, f: &FileDoc) -> Result<()> {
        *self
            .inner
            .report
            .lock()
            .unwrap()
            .skipped
            .entry("ignore-file".into())
            .or_default() += 1;
        let seen = RevisionRow::of_doc(f, None, Origin::Remote, false, vaultfs::now_ms());
        let had = self.with_index(|ix| ix.by_doc(&f.id))?;
        if let Some(b) = &had {
            info!(
                "{}: ignored here now; no longer synced (the remote copy is kept)",
                b.path
            );
        }
        self.with_index(|ix| {
            ix.atomically(|ix| {
                if had.is_some() {
                    ix.delete_doc(&f.id)?;
                    ix.record_revision(&seen)?;
                }
                ix.remove_pending(&f.id)
            })
        })
    }

    fn apply_delete(&self, id: &str, rev: Option<&str>, doc: Option<&FileDoc>) -> Result<()> {
        let base = self.with_index(|ix| ix.by_doc(id))?;
        let Some(mut b) = base else {
            return self.with_index(|ix| ix.remove_pending(id));
        };
        // The deletion's revision for the history. A tombstone has no body:
        // it is filed under the path the index knows the document by.
        let known_path = b.path.clone();
        let deletion = move |applied: bool| -> Option<RevisionRow> {
            let now = vaultfs::now_ms();
            match (doc, rev) {
                (Some(d), _) => Some(RevisionRow::of_doc(d, None, Origin::Remote, applied, now)),
                (None, Some(r)) => Some(RevisionRow::tombstone(id, r, &known_path, applied, now)),
                (None, None) => None,
            }
        };
        let record = |ix: &Index, r: Option<RevisionRow>| match r {
            Some(r) => ix.record_revision(&r),
            None => Ok(()),
        };
        // The local file survives the deletion: seen, not applied.
        let keep_file = |b: &FileRow| -> Result<()> {
            let seen = deletion(false);
            self.with_index(|ix| {
                ix.atomically(|ix| {
                    ix.upsert(b)?;
                    record(ix, seen)?;
                    ix.remove_pending(id)
                })
            })
        };
        // Every local filter, not only the ignore files: settings narrowed
        // since the file was synced hide it too.
        let f = self.filters();
        match f.verdict(&b.path, &self.inner.cfg.scope) {
            Verdict::Synced { .. } => {}
            Verdict::Unknown { file, why } => {
                return self.defer(
                    id,
                    rev,
                    &b.path,
                    &format!("deletion not applied: ignore file {file} {why}"),
                );
            }
            _ => {
                // Not synced here now: the file is not ours to remove.
                debug!(
                    "{}: deleted remotely, but {}; the local file is left alone",
                    b.path,
                    f.check(&b.path, &self.inner.cfg.scope).detail
                );
                let seen = deletion(false);
                return self.with_index(|ix| {
                    ix.atomically(|ix| {
                        ix.delete_doc(id)?;
                        record(ix, seen)?;
                        ix.remove_pending(id)
                    })
                });
            }
        }
        if matches!(b.state, State::Skipped | State::OutOfScope) {
            // No file of ours at this path (or the user moved it away).
            let seen = deletion(true);
            return self.with_index(|ix| {
                ix.atomically(|ix| {
                    ix.delete_doc(id)?;
                    record(ix, seen)?;
                    ix.remove_pending(id)
                })
            });
        }
        if b.state == State::Conflicted {
            // Our revision was a conflicting branch, and the document now
            // ends in a deletion. That may be an automatic resolution
            // (upstream keeps the newer mtime, and a deletion's mtime is
            // "now"), so the local copy is the only place our edit is
            // easy to find: keep it and say so.
            warn!(
                "{}: deleted on another device while this device's version was in conflict; the local copy is kept (delete it here to accept the deletion)",
                b.path
            );
            self.inner.report.lock().unwrap().dirty += 1;
            b.state = State::Dirty;
            b.note = Some(
                "deleted on another device while this device's version was in conflict; local copy kept (delete it here to accept the deletion)".into(),
            );
            // No hash to match any more: a replayed deletion (a full fetch,
            // a rebuild) or a remote change sees a diverged file and keeps it.
            b.disk_hash = None;
            return keep_file(&b);
        }
        let target = self.inner.cfg.vault.join(&b.path);
        let outcome = match &b.disk_hash {
            Some(h) => vaultfs::trash_if_matches(&self.inner.cfg.vault, &b.path, h, &self.inner.trash),
            None => vaultfs::read_state(&target).map(|st| match st {
                None => RemoveOutcome::AlreadyGone,
                Some(s) => RemoveOutcome::Diverged { found: s.hash },
            }),
        };
        let outcome = match outcome {
            Ok(o) => o,
            // This file only: keep it and its row, retry the deletion later.
            Err(e) => return self.defer(id, rev, &b.path, &format!("deletion not applied: {e}")),
        };
        match &outcome {
            RemoveOutcome::Removed | RemoveOutcome::AlreadyGone | RemoveOutcome::Trashed { .. } => {
                self.inner.report.lock().unwrap().deleted += 1;
                match &outcome {
                    RemoveOutcome::Trashed { to } => info!("{}: deleted remotely; moved to {}", b.path, to.display()),
                    _ => debug!("deleted {}", b.path),
                }
                let applied = deletion(true);
                self.with_index(|ix| {
                    ix.atomically(|ix| {
                        ix.delete_doc(id)?;
                        record(ix, applied)?;
                        ix.remove_pending(id)
                    })
                })?;
                self.requeue_collisions(&b.path)
            }
            RemoveOutcome::Raced { displaced } => {
                // An edit landed while we removed the file: put it back.
                warn!("{}: edited while being deleted; the edit is kept", b.path);
                self.inner.report.lock().unwrap().restored_edits += 1;
                self.put_back(&b.path, displaced.clone(), None);
                b.state = State::Dirty;
                b.note = Some("deleted remotely; a local edit made meanwhile was kept".into());
                keep_file(&b)
            }
            RemoveOutcome::Diverged { .. } => {
                warn!(
                    "{}: deleted remotely, but the local file has changes; keeping it",
                    b.path
                );
                self.inner.report.lock().unwrap().dirty += 1;
                b.state = State::Dirty;
                b.note = Some("deleted remotely; local changes kept".into());
                keep_file(&b)
            }
        }
    }

    /// A deleted winner that still has live conflicting revisions (D4:
    /// a document with `_conflicts` leaves the disk alone). Typically our
    /// own edit, pushed as a branch, against a deletion on another device:
    /// the file is kept and reported as conflicted, never removed.
    fn apply_conflicted_delete(&self, f: &FileDoc) -> Result<()> {
        let Some(mut b) = self.with_index(|ix| ix.by_doc(&f.id))? else {
            // Nothing of ours on disk; the conflict is resolved elsewhere.
            return self.with_index(|ix| ix.remove_pending(&f.id));
        };
        match self.filters().verdict(&b.path, &self.inner.cfg.scope) {
            Verdict::Synced { .. } => {}
            Verdict::Unknown { file, why } => {
                return self.defer_doc(f, &format!("ignore file {file} {why}"));
            }
            _ => return self.apply_ignored(f),
        }
        match b.state {
            State::Skipped | State::OutOfScope => {
                let gone = RevisionRow::of_doc(f, None, Origin::Remote, true, vaultfs::now_ms());
                return self.with_index(|ix| {
                    ix.atomically(|ix| {
                        ix.delete_doc(&f.id)?;
                        ix.record_revision(&gone)?;
                        ix.remove_pending(&f.id)
                    })
                });
            }
            // An unpushed local edit: the push side writes it as a branch.
            // The deletion is seen, not applied: the file survives it.
            State::Dirty => {
                let seen = RevisionRow::of_doc(f, None, Origin::Remote, false, vaultfs::now_ms());
                return self.with_index(|ix| {
                    ix.atomically(|ix| {
                        ix.record_revision(&seen)?;
                        ix.remove_pending(&f.id)
                    })
                });
            }
            State::Clean | State::Conflicted => {}
        }
        let ours_is_leaf = b.base_rev.as_ref().is_some_and(|r| f.conflicts.contains(r));
        let note = if ours_is_leaf {
            format!(
                "deleted on another device; this device's version is kept as a conflicting revision ({} in conflict); resolve with an official client",
                f.conflicts.len()
            )
        } else {
            format!(
                "deleted on another device, with {}; the local file is kept",
                conflict_note(f)
            )
        };
        if b.state != State::Conflicted || b.note.as_deref() != Some(note.as_str()) {
            warn!("{}: {note}", b.path);
        }
        self.inner.report.lock().unwrap().conflicted += 1;
        b.state = State::Conflicted;
        b.note = Some(note);
        let seen = RevisionRow::of_doc(f, None, Origin::Remote, false, vaultfs::now_ms());
        self.with_index(|ix| {
            ix.atomically(|ix| {
                ix.upsert(&b)?;
                ix.record_revision(&seen)?;
                ix.remove_pending(&f.id)
            })
        })
    }

    fn group_units(&self, docs: Vec<FileDoc>) -> Vec<Vec<FileDoc>> {
        const MAX_CHUNKS: usize = 100;
        const MAX_BYTES: u64 = 4 * 1024 * 1024;
        let mut units = Vec::new();
        let mut cur: Vec<FileDoc> = Vec::new();
        let (mut chunks, mut bytes) = (0usize, 0u64);
        for d in docs {
            let (c, b) = (d.children.len(), d.size);
            if !cur.is_empty() && (chunks + c > MAX_CHUNKS || bytes + b > MAX_BYTES) {
                units.push(std::mem::take(&mut cur));
                chunks = 0;
                bytes = 0;
            }
            chunks += c;
            bytes += b;
            cur.push(d);
        }
        if !cur.is_empty() {
            units.push(cur);
        }
        units
    }

    async fn process_unit(&self, docs: Vec<FileDoc>) -> Result<()> {
        // Plan (local I/O): skip unchanged revisions, hash local files.
        let this = self.clone();
        let plans = tokio::task::spawn_blocking(move || this.plan_unit(docs))
            .await
            .map_err(EngineError::other)??;
        if plans.is_empty() {
            return Ok(());
        }
        // Memory budget: roughly 3x the base64-inflated content size.
        let est: u64 = plans.iter().map(|p| p.doc.size).sum::<u64>() * 4 / 3;
        let permits = ((est * 3) / (1024 * 1024) + 1).min(self.inner.cfg.memory_budget_mb.max(16) as u64) as u32;
        let _permit = self.inner.mem.acquire_many(permits).await.map_err(EngineError::other)?;

        // Fetch every chunk the unit needs (eden entries first).
        let mut wanted: Vec<(String, u64)> = Vec::new();
        let mut seen = HashSet::new();
        for p in &plans {
            let per_chunk = if p.doc.children.is_empty() {
                0
            } else {
                p.doc.size * 4 / 3 / p.doc.children.len() as u64 + 64
            };
            for c in &p.doc.children {
                if !p.doc.eden.contains_key(c) && seen.insert(c.clone()) {
                    wanted.push((c.clone(), per_chunk));
                }
            }
        }
        let chunks = self.fetch_chunks(wanted).await?;

        // Assemble, then write (blocking I/O).
        let mut ready: Vec<(Plan, std::result::Result<Vec<u8>, String>)> = Vec::new();
        for p in plans {
            let content = self.assemble(&p.doc, &chunks);
            ready.push((p, content));
        }
        drop(chunks);
        let this = self.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            for (p, content) in ready {
                match content {
                    Ok(bytes) => this.materialise(p, bytes)?,
                    Err(reason) => this.defer_doc(&p.doc, &reason)?,
                }
            }
            Ok(())
        })
        .await
        .map_err(EngineError::other)??;
        Ok(())
    }

    fn plan_unit(&self, docs: Vec<FileDoc>) -> Result<Vec<Plan>> {
        let mut plans = Vec::new();
        for doc in docs {
            let base = self.with_index(|ix| ix.by_doc(&doc.id))?;
            if base.as_ref().is_some_and(|b| b.state == State::OutOfScope) {
                // Moved out of scope locally: the remote copy is not brought back.
                self.inner.report.lock().unwrap().unchanged += 1;
                self.with_index(|ix| ix.remove_pending(&doc.id))?;
                continue;
            }
            if let Some(b) = &base {
                if b.path == doc.path && b.base_rev.as_deref() == Some(doc.rev.as_str()) {
                    // Same revision as on disk.
                    let mut b = b.clone();
                    let mut changed = false;
                    if b.state == State::Conflicted && doc.conflicts.is_empty() {
                        b.state = State::Clean;
                        b.note = None;
                        changed = true;
                    }
                    // Another device branched off, and our revision won:
                    // the file is right, but the conflict must be reported.
                    if b.state == State::Clean && !doc.conflicts.is_empty() {
                        b.state = State::Conflicted;
                        b.note = Some(conflict_note(&doc));
                        changed = true;
                        self.inner.report.lock().unwrap().conflicted += 1;
                    }
                    if b.state == State::Dirty {
                        let local = match vaultfs::read_state(&self.inner.cfg.vault.join(&b.path)) {
                            Ok(l) => l,
                            Err(e) => {
                                // Cannot tell whether the edit was reverted: stays dirty.
                                warn!("{}: cannot read the local file ({e}); it stays dirty", b.path);
                                Some(DiskState {
                                    hash: format!("unreadable: {e}"),
                                    size: 0,
                                    mtime_ms: 0,
                                    file_id: None,
                                })
                            }
                        };
                        if local.as_ref().map(|l| &l.hash) == b.disk_hash.as_ref() {
                            b.state = if doc.conflicts.is_empty() {
                                State::Clean
                            } else {
                                State::Conflicted
                            };
                            b.note = None;
                            changed = true;
                        }
                    }
                    if changed {
                        self.with_index(|ix| ix.upsert(&b))?;
                    }
                    self.with_index(|ix| ix.remove_pending(&doc.id))?;
                    self.inner.report.lock().unwrap().unchanged += 1;
                    continue;
                }
            }
            let local = match vaultfs::read_state(&self.inner.cfg.vault.join(&doc.path)) {
                Ok(l) => l,
                Err(e) => {
                    // This document only; the rest of the batch goes on.
                    self.io_failure(&doc, &e)?;
                    continue;
                }
            };
            // D4: the document has conflicts and our revision is one of its
            // live leaves (we pushed a branch). Keep our content on disk.
            if let Some(b) = &base {
                let ours_is_leaf = b
                    .base_rev
                    .as_ref()
                    .is_some_and(|r| *r == doc.rev || doc.conflicts.contains(r));
                let clean = local.as_ref().map(|l| &l.hash) == b.disk_hash.as_ref();
                if !doc.conflicts.is_empty() && ours_is_leaf && b.path == doc.path && clean {
                    let mut b = b.clone();
                    b.state = State::Conflicted;
                    b.note = Some(conflict_note(&doc));
                    // The winner, when it is another leaf: seen, not applied.
                    let seen = (b.base_rev.as_deref() != Some(doc.rev.as_str()))
                        .then(|| RevisionRow::of_doc(&doc, None, Origin::Remote, false, vaultfs::now_ms()));
                    self.with_index(|ix| {
                        ix.atomically(|ix| {
                            ix.upsert(&b)?;
                            if let Some(r) = &seen {
                                ix.record_revision(r)?;
                            }
                            ix.remove_pending(&doc.id)
                        })
                    })?;
                    let mut r = self.inner.report.lock().unwrap();
                    r.conflicted += 1;
                    r.unchanged += 1;
                    continue;
                }
            }
            plans.push(Plan { doc, base, local });
        }
        Ok(plans)
    }

    /// Fetch chunks with `POST _all_docs {keys}`: at most 100 keys and about
    /// 16 MB of expected data per request. Missing chunks are left out;
    /// chunks the encryption transform cannot read are listed with why (the
    /// files that need them are held), and plaintext content in an encrypted
    /// database stops the pull (the unencrypted-content policy).
    pub(crate) async fn fetch_chunks(&self, wanted: Vec<(String, u64)>) -> Result<Chunks> {
        const MAX_KEYS: usize = 100;
        const MAX_BYTES: u64 = 16 * 1024 * 1024;
        let mut out = HashMap::with_capacity(wanted.len());
        let mut failed = HashMap::new();
        let mut groups: Vec<Vec<String>> = Vec::new();
        let (mut cur, mut bytes) = (Vec::new(), 0u64);
        for (id, est) in wanted {
            if !cur.is_empty() && (cur.len() >= MAX_KEYS || bytes + est > MAX_BYTES) {
                groups.push(std::mem::take(&mut cur));
                bytes = 0;
            }
            bytes += est;
            cur.push(id);
        }
        if !cur.is_empty() {
            groups.push(cur);
        }
        for keys in groups {
            let rows = self.fetch_with_retry(&keys).await?;
            let mut fetched = 0u64;
            let mut nbytes = 0u64;
            for row in rows {
                if let Some(u) = row.undecryptable {
                    held_or_stop(&u)?;
                    warn!("chunk {}: {}", u.id, u.error);
                    failed.insert(u.id.clone(), u.error.to_string());
                    continue;
                }
                let Some(doc) = row.doc else { continue };
                let chunk: livesync_model::ChunkDoc = match serde_json::from_value(doc) {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("malformed chunk {:?}: {e}", row.key);
                        continue;
                    }
                };
                if chunk.kind.as_deref() != Some("leaf") || chunk.id.starts_with("_local/") {
                    // commonlib 0.4.3 (`isValidChunk`): anything else under a
                    // chunk's ID is not one, and the chunk counts as missing.
                    warn!("not a chunk: {:?} (type {:?})", row.key, chunk.kind);
                    continue;
                }
                // Still encrypted after the transform: no passphrase for it
                // (the transform decrypts every `h:+` chunk it reads).
                if chunk.encrypted == Some(true) {
                    return Err(Refusal::EncryptedContent(format!("chunk {}", chunk.id)).into());
                }
                let data = match codec::decompress(&chunk.data) {
                    Ok(d) => d.into_owned(),
                    Err(e) => {
                        warn!("chunk {}: {e}", chunk.id);
                        continue;
                    }
                };
                fetched += 1;
                nbytes += data.len() as u64;
                out.insert(chunk.id, data);
            }
            let mut r = self.inner.report.lock().unwrap();
            r.chunks_fetched += fetched;
            r.chunk_bytes += nbytes;
        }
        Ok(Chunks { data: out, failed })
    }

    async fn fetch_with_retry(&self, keys: &[String]) -> Result<Vec<livesync_remote::AllDocsRow>> {
        let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(10));
        loop {
            match self.inner.couch.all_docs_by_keys(keys).await {
                Ok(rows) => return Ok(rows),
                Err(e) if e.is_transient() && backoff.attempt() < 4 => {
                    let d = backoff.next_delay();
                    warn!("chunk fetch failed ({e}); retrying in {d:?}");
                    tokio::time::sleep(d).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Concatenate a document's chunks. `Err` carries a reason to defer.
    pub(crate) fn assemble(&self, doc: &FileDoc, chunks: &Chunks) -> std::result::Result<Vec<u8>, String> {
        let ids = self.inner.runtime.lock().unwrap().chunk_ids.clone();
        // `size` is the remote's word: reserve no more than 64 MiB on it.
        let mut out = Vec::with_capacity(doc.size.min(64 << 20) as usize);
        let mut missing = 0usize;
        let mut id_mismatch = 0u64;
        for c in &doc.children {
            let piece: std::borrow::Cow<'_, str> = match (doc.eden.get(c), chunks.data.get(c)) {
                (Some(e), _) => codec::decompress(e).map_err(|e| format!("eden chunk {c}: {e}"))?,
                (None, Some(d)) => std::borrow::Cow::Borrowed(d.as_str()),
                (None, None) => {
                    if let Some(why) = chunks.failed.get(c) {
                        return Err(format!("chunk {c} cannot be read ({why}); {HELD_NOTE}"));
                    }
                    missing += 1;
                    continue;
                }
            };
            if ids.chunk_id(&piece) != *c {
                id_mismatch += 1;
            }
            match doc.kind {
                FileKind::Plain => out.extend_from_slice(piece.as_bytes()),
                FileKind::Binary => match codec::decode_binary_piece(&piece) {
                    Ok(b) => out.extend_from_slice(&b),
                    Err(CodecError::LegacyPercentEncoding) => return Err("legacy %-encoded binary chunk".into()),
                    Err(e) => return Err(format!("chunk {c}: {e}")),
                },
            }
        }
        if missing > 0 {
            return Err(format!(
                "{missing} of {} chunks missing on the remote",
                doc.children.len()
            ));
        }
        let mut r = self.inner.report.lock().unwrap();
        r.chunk_id_mismatches += id_mismatch;
        if out.len() as u64 != doc.size {
            r.size_mismatches += 1;
            debug!(
                "{}: size field {} but content is {} bytes",
                doc.path,
                doc.size,
                out.len()
            );
            // commonlib's reflection (`processSizeMismatchedFiles` off, the
            // default) does not write such a file: it may be corrupted. A
            // size of 0 is let through, as some writers leave it at 0.
            if doc.size != 0 {
                return Err(format!(
                    "size {} but the content is {} bytes; not written, as the plugin does not write it either",
                    doc.size,
                    out.len()
                ));
            }
        }
        Ok(out)
    }

    fn defer(&self, id: &str, rev: Option<&str>, path: &str, reason: &str) -> Result<()> {
        warn!("{path}: deferred ({reason})");
        self.inner.report.lock().unwrap().pending += 1;
        self.with_index(|ix| ix.add_pending(id, rev, reason, vaultfs::now_ms()))
    }

    /// A remote document that cannot be decrypted (a wrong key for it, a
    /// changed ciphertext, a V1 representation): pending, with why. Its
    /// local file, if any, is left alone, and nothing is pushed for it.
    fn hold_undecryptable(&self, u: &livesync_remote::Undecryptable) -> Result<()> {
        let path = u.path.as_deref().unwrap_or(&u.id);
        // Not a file this vault syncs: nothing to hold, but said.
        if is_internal_id(&u.id) || u.id == livesync_crypto::ids::SYNCINFO_ID || !self.inner.cfg.scope.contains(path) {
            warn!("{}: {}; not a file this vault syncs, passed over", u.id, u.error);
            return Ok(());
        }
        let reason = format!("cannot be decrypted ({}); {HELD_NOTE}", u.error);
        self.defer(&u.id, u.rev.as_deref(), path, &reason)
    }

    fn defer_doc(&self, doc: &FileDoc, reason: &str) -> Result<()> {
        self.defer(&doc.id, Some(&doc.rev), &doc.path, reason)
    }

    /// A local I/O error on one document: skip it for good when the name
    /// cannot exist on this filesystem, otherwise retry it later.
    fn io_failure(&self, doc: &FileDoc, e: &std::io::Error) -> Result<()> {
        if vaultfs::is_unwritable_name_error(e, &doc.path) {
            self.apply_skip(doc, &Skip::Unwritable(e.to_string()))
        } else {
            self.defer_doc(doc, &format!("local I/O error: {e}"))
        }
    }

    /// Put fetched content on disk, if the local file is clean.
    fn materialise(&self, p: Plan, bytes: Vec<u8>) -> Result<()> {
        let Plan { doc, base, local } = p;
        let vault = &self.inner.cfg.vault;
        let target = vault.join(&doc.path);
        let remote_hash = vaultfs::hash_bytes(&bytes);
        let state = if doc.conflicts.is_empty() {
            State::Clean
        } else {
            State::Conflicted
        };
        let note = (!doc.conflicts.is_empty()).then(|| conflict_note(&doc));
        let row_for = |disk: &DiskState| FileRow {
            path: doc.path.clone(),
            doc_id: doc.id.clone(),
            base_rev: Some(doc.rev.clone()),
            base_children: doc.children.clone(),
            disk_mtime: Some(disk.mtime_ms),
            disk_size: Some(disk.size),
            disk_hash: Some(disk.hash.clone()),
            state,
            note: note.clone(),
        };
        // The revision for the history: applied, or only seen when a local
        // edit keeps it off the disk.
        let revision = |applied: bool| {
            RevisionRow::of_doc(
                &doc,
                Some(remote_hash.clone()),
                Origin::Remote,
                applied,
                vaultfs::now_ms(),
            )
        };
        let commit = |row: &FileRow, applied: bool| -> Result<()> {
            let r = revision(applied);
            self.with_index(|ix| {
                ix.atomically(|ix| {
                    ix.upsert(row)?;
                    ix.record_revision(&r)?;
                    ix.remove_pending(&doc.id)
                })
            })
        };
        let count = |f: fn(&mut PullReport)| f(&mut self.inner.report.lock().unwrap());
        // Case-collision guard: on a filesystem that folds names, never let
        // a second document land on the file of another.
        let _fold = self.inner.fs.folds().then(|| self.inner.fold_lock.lock().unwrap());
        if self.inner.fs.folds() {
            let others = self.with_index(|ix| ix.fold_collisions(&doc.path, &doc.id))?;
            if let Some(o) = others.iter().find(|o| {
                matches!(o.state, State::Clean | State::Dirty | State::Conflicted)
                    && self.inner.fs.same_name(&o.path, &doc.path)
            }) {
                return self.apply_skip(&doc, &Skip::Collision(o.path.clone()));
            }
        }
        if state == State::Conflicted {
            count(|r| r.conflicted += 1);
        }

        // Already identical on disk: adopt without touching the file.
        if let Some(l) = &local {
            if l.hash == remote_hash {
                commit(&row_for(l), true)?;
                self.cleanup_old_path(base.as_ref(), &doc.path, l);
                count(|r| r.adopted += 1);
                return Ok(());
            }
        }

        let clean = match (&local, &base) {
            (None, _) => true,
            (Some(l), Some(b)) => b.disk_hash.as_ref() == Some(&l.hash),
            (Some(_), None) => false,
        };
        if !clean {
            return self.mark_dirty(
                &doc,
                base,
                "local file differs from the last synced version; remote change not applied",
                &remote_hash,
            );
        }
        let expect = match &local {
            None => Expect::Absent,
            Some(l) => Expect::Hash(l.hash.clone()),
        };
        match vaultfs::atomic_write(&target, &bytes, doc.mtime, &expect) {
            Ok(w) if w.displaced.is_some() => {
                // An edit landed between our check and the swap. Put it back
                // and keep the old base, so the push side sends it as a
                // child of what the editor saw (a conflict, not a loss).
                warn!(
                    "{}: edited while a remote change was written; the edit is kept",
                    doc.path
                );
                count(|r| r.restored_edits += 1);
                self.put_back(&doc.path, w.displaced.unwrap(), Some(&w.state.hash));
                let row = match base {
                    Some(mut b) if b.path == doc.path => {
                        b.state = State::Dirty;
                        b.note = Some(format!("local edit during a remote update (remote {})", doc.rev));
                        b
                    }
                    _ => FileRow {
                        path: doc.path.clone(),
                        doc_id: doc.id.clone(),
                        base_rev: None,
                        base_children: vec![],
                        disk_mtime: None,
                        disk_size: None,
                        disk_hash: None,
                        state: State::Dirty,
                        note: Some("local edit during a remote update".into()),
                    },
                };
                commit(&row, false)
            }
            Ok(w) => {
                let disk = w.state;
                commit(&row_for(&disk), true)?;
                self.cleanup_old_path(base.as_ref(), &doc.path, &disk);
                let mut r = self.inner.report.lock().unwrap();
                r.written += 1;
                r.bytes_written += bytes.len() as u64;
                debug!("wrote {}", doc.path);
                Ok(())
            }
            Err(WriteError::Diverged { .. }) => self.mark_dirty(
                &doc,
                base,
                "local file changed during the write; remote change not applied",
                &remote_hash,
            ),
            Err(WriteError::Io { source, .. }) => self.io_failure(&doc, &source),
        }
    }

    /// After a case-only rename, remove the old path if it is a different,
    /// still-clean file.
    fn cleanup_old_path(&self, base: Option<&FileRow>, new_path: &str, new_disk: &DiskState) {
        let Some(b) = base else { return };
        if b.path == new_path {
            return;
        }
        let vault = &self.inner.cfg.vault;
        // A case-only rename on a case-insensitive filesystem: the old name
        // may be the very file just written or adopted, even when the inode
        // numbers differ (FUSE need not keep them stable). Remove it only when
        // the directory listings show both spellings as separate entries.
        if b.path.to_lowercase() == new_path.to_lowercase()
            && !(vaultfs::exists_with_exact_case(vault, &b.path) && vaultfs::exists_with_exact_case(vault, new_path))
        {
            return;
        }
        let old = vault.join(&b.path);
        let Ok(Some(old_state)) = vaultfs::read_state(&old) else {
            return;
        };
        if old_state.file_id.is_some() && old_state.file_id == new_disk.file_id {
            return; // same file on a case-insensitive filesystem
        }
        if let Some(h) = &b.disk_hash {
            if *h == old_state.hash {
                if let Ok(RemoveOutcome::Raced { displaced }) =
                    vaultfs::remove_if_matches(&self.inner.cfg.vault, &old, h)
                {
                    self.put_back(&b.path, displaced, None);
                }
            }
        }
    }

    /// Put content displaced by a race back at `rel`: over the file we just
    /// wrote (`over` is its hash) or where nothing is now. If that fails
    /// too, keep it in the state directory's `recovered/` folder.
    pub(crate) fn put_back(&self, rel: &str, content: Vec<u8>, over: Option<&str>) {
        let target = self.inner.cfg.vault.join(rel);
        let expect = match over {
            Some(h) => Expect::Hash(h.to_string()),
            None => Expect::Absent,
        };
        match vaultfs::atomic_write(&target, &content, vaultfs::now_ms(), &expect) {
            Ok(w) if w.displaced.is_none() => {}
            Ok(w) => {
                self.save_recovered(rel, &content);
                if let Some(d) = w.displaced {
                    self.save_recovered(rel, &d);
                }
            }
            Err(_) => {
                self.save_recovered(rel, &content);
            }
        }
    }

    /// Save content to the state directory's `recovered/` folder. Returns
    /// whether it was saved.
    pub(crate) fn save_recovered(&self, rel: &str, content: &[u8]) -> bool {
        let dir = self.inner.state_dir.join("recovered");
        let name = format!("{}-{}", vaultfs::now_ms(), rel.replace('/', "%2F"));
        let p = dir.join(name);
        match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&p, content)) {
            Ok(()) => {
                warn!("{rel}: a copy was saved to {}", p.display());
                true
            }
            Err(e) => {
                warn!("{rel}: could not save a copy to {}: {e}", dir.display());
                false
            }
        }
    }

    /// Documents skipped because they collided with `path` get another try.
    fn requeue_collisions(&self, path: &str) -> Result<()> {
        let note = format!("{COLLISION_NOTE} {path}");
        self.with_index(|ix| {
            for r in ix.list_state_with_note(State::Skipped, &note, 100)? {
                if r.note.as_deref() == Some(note.as_str()) {
                    ix.delete_doc(&r.doc_id)?;
                    ix.add_pending_now(&r.doc_id, "the colliding file is gone", vaultfs::now_ms())?;
                }
            }
            Ok(())
        })
    }

    /// The local file holds an edit: the remote revision (whose content
    /// hashes to `remote_hash`) is recorded as seen, not applied.
    fn mark_dirty(&self, doc: &FileDoc, base: Option<FileRow>, why: &str, remote_hash: &str) -> Result<()> {
        let seen = RevisionRow::of_doc(
            doc,
            Some(remote_hash.to_string()),
            Origin::Remote,
            false,
            vaultfs::now_ms(),
        );
        warn!("{}: {why}", doc.path);
        self.inner.report.lock().unwrap().dirty += 1;
        let note = format!("{why} (remote {})", doc.rev);
        let row = match base {
            Some(mut b) if b.path == doc.path => {
                b.state = State::Dirty;
                b.note = Some(note);
                b
            }
            _ => FileRow {
                path: doc.path.clone(),
                doc_id: doc.id.clone(),
                base_rev: None,
                base_children: vec![],
                disk_mtime: None,
                disk_size: None,
                disk_hash: None,
                state: State::Dirty,
                note: Some(note),
            },
        };
        self.with_index(|ix| {
            ix.atomically(|ix| {
                ix.upsert(&row)?;
                ix.record_revision(&seen)?;
                ix.remove_pending(&doc.id)
            })
        })
    }

    /// Re-fetch documents that could not be applied earlier.
    async fn retry_pending(&self, all: bool) -> Result<usize> {
        let due = self.with_index(|ix| ix.pending(if all { None } else { Some(vaultfs::now_ms()) }))?;
        if due.is_empty() {
            return Ok(0);
        }
        info!("retrying {} pending document(s)", due.len());
        let mut rows = Vec::new();
        for p in &due {
            let doc = match self.inner.couch.fetch_doc(&p.doc_id, true).await {
                // Still unreadable: held again by `apply_batch`.
                Err(RemoteError::Crypto(u)) => {
                    rows.push(ChangeRow {
                        seq: Value::Null,
                        id: p.doc_id.clone(),
                        changes: vec![],
                        deleted: false,
                        doc: None,
                        undecryptable: Some(u),
                    });
                    continue;
                }
                r => r?,
            };
            let doc = match doc {
                DocFetch::Found(d) => d,
                DocFetch::Deleted => serde_json::json!({"_id": p.doc_id, "_deleted": true}),
                // Not a deletion: the database may have been recreated, or a
                // proxy answered for something else. Touch nothing; retry later.
                DocFetch::Missing(reason) => {
                    if self.with_index(|ix| ix.by_doc(&p.doc_id))?.is_none() {
                        // Nothing local depends on it (for example a refetch
                        // queued for a document a rebuild dropped).
                        debug!("{}: gone from the remote and not tracked locally; dropped", p.doc_id);
                        self.with_index(|ix| ix.remove_pending(&p.doc_id))?;
                        continue;
                    }
                    let why = format!("document missing on the remote (404 {reason}); local file left alone");
                    warn!("{}: {why}", p.doc_id);
                    self.with_index(|ix| ix.add_pending(&p.doc_id, p.rev.as_deref(), &why, vaultfs::now_ms()))?;
                    continue;
                }
            };
            rows.push(ChangeRow {
                seq: Value::Null,
                id: p.doc_id.clone(),
                changes: vec![],
                deleted: false,
                doc: Some(doc),
                undecryptable: None,
            });
        }
        self.apply_batch(rows).await?;
        Ok(due.len())
    }

    // ------------------------------------------------------------------
    // Daemon
    // ------------------------------------------------------------------

    /// Follow `_changes` with longpoll until `shutdown` turns true, without
    /// ever writing to the remote. Gate refusals stop syncing; the gate is
    /// re-checked periodically so a lifted lock resumes without a restart.
    pub async fn daemon_pull_only(&self, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.daemon(shutdown, false).await
    }

    /// The two-way daemon: the pull loop here, the push loop (watcher,
    /// settle queue, periodic rescans) beside it. Pushes start once the gate
    /// passed, the remote was caught up (with a full fetch when one is owed)
    /// and this node is registered in the milestone.
    ///
    /// Refuses at once on an Obsidian vault whose Self-hosted LiveSync
    /// plugin is enabled (unless `allow_plugin`); the check is repeated at
    /// every regate, and ends the run when the plugin was turned on.
    ///
    /// The engine is marked ended whenever this returns, early refusals
    /// included, so a wait or flush on it ends then too.
    pub async fn run(&self, shutdown: watch::Receiver<bool>) -> Result<()> {
        let r = self.run_inner(shutdown).await;
        self.mark_ended();
        r
    }

    async fn run_inner(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        self.check_plugin_guard()?;
        self.inner.may_write.store(true, Ordering::SeqCst);
        // Each side stops when the caller says so, or when the other side
        // ended (a fatal error on one side stops both).
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut push = tokio::spawn(self.clone().push_loop(stop_rx.clone()));
        // If the caller drops this future (cancels the run), the push side
        // goes with it instead of finishing a pass detached.
        let _push_guard = AbortOnDrop(push.abort_handle());
        let pull = self.daemon(stop_rx, true);
        tokio::pin!(pull);
        let result = tokio::select! {
            r = &mut pull => {
                let _ = stop_tx.send(true);
                let pushed = push.await.map_err(EngineError::other)?;
                r.and(pushed.map(|_| ()))
            }
            r = &mut push => {
                let _ = stop_tx.send(true);
                let pulled = pull.await;
                r.map_err(EngineError::other)?.map(|_| ()).and(pulled)
            }
            _ = shutdown.changed() => {
                let _ = stop_tx.send(true);
                let pulled = pull.await;
                let pushed = push.await.map_err(EngineError::other)?;
                pulled.and(pushed.map(|_| ()))
            }
        };
        self.inner.push_enabled.store(false, Ordering::SeqCst);
        result
    }

    /// One two-way pass: gate, pull until caught up (a full fetch when one is
    /// owed), register, then push everything that changed locally.
    pub async fn sync_once(&self) -> Result<SyncReport> {
        self.check_plugin_guard()?;
        self.inner.may_write.store(true, Ordering::SeqCst);
        self.begin_one_shot();
        let start = Instant::now();
        self.reset_report();
        let gate = self.connect_gate(false).await?;
        info!(
            "gate ok: {} (version {}, {} docs)",
            gate.remote, gate.version, gate.doc_count
        );
        let old_scope = self.apply_scope_narrowing()?;
        self.filters_narrowing().await?;
        self.prepare_vault();
        self.catch_up(start).await?;
        let done = self.after_catch_up(&gate, &old_scope, None).await?;
        debug_assert!(done, "only a shutdown interrupts, and sync_once has none");
        let push = self.push_pass(false).await?;
        // Settings: take, then push this device's `share` changes.
        self.settings_share().await?;
        // Our own writes come back through the changes feed; take them in so
        // `since` is current.
        self.catch_up(start).await?;
        self.retry_pending(true).await?;
        self.with_index(|ix| ix.set_meta(meta::LAST_PULL, &vaultfs::now_ms().to_string()))?;
        let mut pull = self.report();
        pull.settings = self.settings_table().map(|_| self.settings_report());
        pull.elapsed_ms = start.elapsed().as_millis() as u64;
        pull.pending = self.with_index(|ix| ix.pending(None))?.len() as u64;
        Ok(SyncReport { pull, push })
    }

    /// Start over from the remote, as upstream's "Fetch": forget every
    /// revision and `since` (disk hashes are kept, so clean files are
    /// refreshed and edited ones protected), then do a full fetch at the
    /// next sync and mark this node resolved after it. This is how a lock
    /// that does not come with a rebuild (or `cleaned`) is cleared.
    ///
    /// Not refused by the plugin guard, nor by the gate: a pull-only vault
    /// fetches too. A two-way fetch goes through [`Engine::sync_fetch`],
    /// which runs both first, so a refused vault's index is not reset for a
    /// sync that cannot run.
    pub fn request_full_fetch(&self) -> Result<()> {
        self.with_index(|ix| {
            ix.reset_for_rebuild()?;
            ix.set_meta(meta::NEEDS_FETCH, &vaultfs::now_ms().to_string())?;
            ix.set_meta(meta::RECONCILE, &vaultfs::now_ms().to_string())
        })
    }

    /// A two-way sync from a full fetch (`lsync fetch`, and the service's
    /// fetch command): the plugin guard and the connect gate first, so a vault
    /// they refuse (a wrong passphrase, an index made for another database)
    /// keeps its index as it was; then the index is reset for the fetch
    /// ([`Engine::request_full_fetch`]) and the sync runs.
    pub async fn sync_fetch(&self) -> Result<SyncReport> {
        self.check_plugin_guard()?;
        self.inner.may_write.store(true, Ordering::SeqCst);
        self.gate(false, true).await?;
        self.request_full_fetch()?;
        self.sync_once().await
    }

    /// Why pushes must wait, if they must: a full fetch is owed, or this
    /// node still has to be marked resolved after a lock was let through.
    /// The push passes check this themselves, so no caller can push into a
    /// database that is being rebuilt or that we have not fully fetched.
    pub(crate) fn pushes_held(&self) -> Result<Option<&'static str>> {
        self.with_index(|ix| {
            Ok(if ix.get_meta(meta::NEEDS_FETCH)?.is_some() {
                Some("a full fetch of the remote is still owed")
            } else if ix.get_meta(meta::RESOLVE_OWED)?.is_some() {
                Some("this device is not yet marked resolved after a remote lock")
            } else {
                None
            })
        })
    }

    /// After the pull caught up: finish an owed full fetch (waiting for a
    /// rebuilding device to finish uploading), catch up a widened scope,
    /// register this node, and allow pushes. Returns false when a shutdown
    /// interrupted the quiet wait: then nothing is registered, no flag is
    /// cleared and pushes stay off, so the next start does it all again.
    async fn after_catch_up(
        &self,
        gate: &GateReport,
        old_scope: &Scope,
        shutdown: Option<&mut watch::Receiver<bool>>,
    ) -> Result<bool> {
        let (needs_fetch, wait_owed) = self.with_index(|ix| {
            Ok((
                ix.get_meta(meta::NEEDS_FETCH)?.is_some(),
                ix.get_meta(meta::REBUILD_WAIT)?.is_some(),
            ))
        })?;
        if wait_owed && !needs_fetch {
            self.with_index(|ix| ix.delete_meta(meta::REBUILD_WAIT))?; // stale
        }
        if needs_fetch && (wait_owed || gate.rebuild_detected || gate.fetch_to_resolve || gate.locked) {
            match self.wait_until_quiet(shutdown).await? {
                Quiet::Settled => {}
                Quiet::Interrupted => {
                    info!("stopped during the quiet wait; the full fetch is completed at the next start");
                    return Ok(false);
                }
            }
        }
        self.scope_catch_up(old_scope).await?;
        self.filters_catch_up().await?;
        self.retry_pending(true).await?;
        let resolve_owed = self.with_index(|ix| ix.get_meta(meta::RESOLVE_OWED))?.is_some();
        let mark_resolved = needs_fetch || resolve_owed;
        self.register_node(mark_resolved).await?;
        if mark_resolved {
            self.with_index(|ix| {
                if needs_fetch {
                    // A new full fetch: its push-backs are reported afresh.
                    ix.delete_meta(meta::ORPHANS)?;
                }
                ix.delete_meta(meta::NEEDS_FETCH)?;
                ix.delete_meta(meta::RESOLVE_OWED)
            })?;
            // Settings removals held for the fetch may go now.
            self.owe_settings_after_fetch();
            info!("full fetch complete; this node is registered and marked resolved");
        }
        self.inner.push_enabled.store(true, Ordering::SeqCst);
        Ok(true)
    }

    /// After a rebuild elsewhere the rebuilding device keeps uploading for a
    /// while. Pull until the remote's update sequence stays the same for
    /// `rebuild_quiet`, so the fetch is complete before we push anything.
    ///
    /// - A nudge (network change, "sync now") restarts the window; it never
    ///   ends it early.
    /// - A database holding nothing but the version document is not quiet
    ///   yet (the rebuilder has not started uploading), up to 20 windows.
    /// - A shutdown returns `Interrupted`.
    async fn wait_until_quiet(&self, mut shutdown: Option<&mut watch::Receiver<bool>>) -> Result<Quiet> {
        let quiet = self.inner.cfg.rebuild_quiet;
        let started = Instant::now();
        let started_ms = vaultfs::now_ms();
        let max_empty = quiet * 20;
        let mut rounds = 0u32;
        loop {
            if quiet.is_zero() {
                break;
            }
            let info = self.inner.couch.db_info().await?;
            let before = seq_to_string(&info.update_seq);
            let msg = format!(
                "waiting since {started_ms} for the rebuilt remote to stay unchanged for {quiet:.0?} ({} documents so far){}",
                info.doc_count,
                self.rebuilder_note()
            );
            self.with_index(|ix| ix.set_meta(meta::REBUILD_WAIT, &format!("{} {msg}", vaultfs::now_ms())))?;
            if rounds == 0 {
                info!("{msg}");
            } else {
                debug!("{msg}");
            }
            rounds += 1;
            enum Woke {
                Timer,
                Nudged,
                Shutdown,
            }
            let woke = match shutdown.as_deref_mut() {
                Some(rx) => tokio::select! {
                    _ = tokio::time::sleep(quiet) => Woke::Timer,
                    _ = self.inner.nudge.notified() => Woke::Nudged,
                    _ = rx.changed() => Woke::Shutdown,
                },
                None => tokio::select! {
                    _ = tokio::time::sleep(quiet) => Woke::Timer,
                    _ = self.inner.nudge.notified() => Woke::Nudged,
                },
            };
            match woke {
                Woke::Shutdown => return Ok(Quiet::Interrupted),
                Woke::Nudged => {
                    info!("nudged during the quiet wait; catching up and restarting the {quiet:.0?} window");
                    self.catch_up(Instant::now()).await?;
                    continue;
                }
                Woke::Timer => {}
            }
            let after = self.inner.couch.db_info().await?;
            if before != seq_to_string(&after.update_seq) {
                self.catch_up(Instant::now()).await?;
                continue;
            }
            if after.doc_count <= 1 && started.elapsed() < max_empty {
                info!("the rebuilt remote is quiet but still empty; waiting for the rebuilding device to upload");
                continue;
            }
            if after.doc_count <= 1 {
                warn!(
                    "the rebuilt remote stayed empty for {:.0?}; treating it as settled",
                    started.elapsed()
                );
            }
            break;
        }
        self.with_index(|ix| ix.delete_meta(meta::REBUILD_WAIT))?;
        if !quiet.is_zero() {
            info!("the rebuilt remote settled after {:.0?}", started.elapsed());
        }
        Ok(Quiet::Settled)
    }

    /// For the quiet-wait log: which node(s) the milestone accepts (the
    /// rebuilder) and when they last connected.
    fn rebuilder_note(&self) -> String {
        // Best effort, from the milestone the gate read last.
        let Some(v) = self.inner.last_milestone.lock().unwrap().clone() else {
            return String::new();
        };
        let accepted: Vec<String> = v
            .get("accepted_nodes")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if accepted.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = accepted
            .iter()
            .map(|n| {
                let info = v.get("node_info").and_then(|i| i.get(n));
                let name = info
                    .and_then(|i| i.get("device_name"))
                    .and_then(Value::as_str)
                    .unwrap_or(n);
                match info.and_then(|i| i.get("last_connected")).and_then(Value::as_i64) {
                    Some(t) => format!("{name} (last connected {t})"),
                    None => name.to_string(),
                }
            })
            .collect();
        format!("; accepted node(s): {}", parts.join(", "))
    }

    /// The wall clock, in ms since the epoch (`EngineConfig::wall_clock`).
    fn wall_ms(&self) -> i64 {
        match &self.inner.cfg.wall_clock {
            Some(c) => (c.0)(),
            None => vaultfs::now_ms(),
        }
    }

    async fn daemon(&self, mut shutdown: watch::Receiver<bool>, two_way: bool) -> Result<()> {
        let mut sleep_watch = self
            .inner
            .cfg
            .clock_jump
            .map(|t| SleepWatch::new(t, Instant::now(), self.wall_ms()));
        let mut backoff = Backoff::default();
        let mut prepared = false;
        let mut caught_up_once = false;
        let mut old_scope: Option<Scope> = None;
        // The reason of the refusal the daemon last waited out, so a
        // refusal that repeats at every check is logged once.
        let mut refused: Option<String> = None;
        // What the pull side does, for `activity` (and so `idle`); the
        // daemon counts as ended when this goes.
        let _running = crate::activity::Running::start(self, two_way);
        'outer: loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            self.set_pull_phase(PullPhase::Starting);
            if two_way {
                if let Err(e) = self.check_plugin_guard() {
                    self.inner.push_enabled.store(false, Ordering::SeqCst);
                    return Err(e);
                }
            }
            self.reset_report();
            let gate = match self.connect_gate(false).await {
                Ok(g) => {
                    info!("gate ok: {} (version {}, created {})", g.remote, g.version, g.created);
                    if g.rebuild_detected {
                        warn!("remote was rebuilt; refetching everything");
                    }
                    if self.pushes_held()?.is_some() {
                        // Stop pushing at once; `after_catch_up` turns it
                        // back on when the owed fetch is complete.
                        self.inner.push_enabled.store(false, Ordering::SeqCst);
                    }
                    if !prepared {
                        old_scope = Some(self.apply_scope_narrowing()?);
                        // Before the catch-up: no remote deletion in it may
                        // reach a file the filters hide now.
                        self.filters_narrowing().await?;
                        let this = self.clone();
                        tokio::task::spawn_blocking(move || this.prepare_vault()).await.ok();
                        prepared = true;
                    }
                    g
                }
                Err(e) => {
                    self.inner.push_enabled.store(false, Ordering::SeqCst);
                    let wait = match &e {
                        // Mid-rebuild states clear within seconds to minutes.
                        EngineError::Refused(
                            Refusal::MissingMilestone
                            | Refusal::Locked
                            | Refusal::LockedWithoutRebuild { .. }
                            | Refusal::MissingVersionDoc,
                        ) => Duration::from_secs(30),
                        // A decode error or a 404/405 from a restarting
                        // proxy reads as "not CouchDB" too, and clears by
                        // itself: retried like a remote failure.
                        EngineError::Refused(Refusal::NotCouchDb) => backoff.next_delay(),
                        EngineError::Refused(_) => {
                            // Only a person clears this one: `wait` says so
                            // instead of waiting it out.
                            let why = e.to_string();
                            self.set_activity(|a| a.refused = Some(why));
                            self.inner.cfg.regate_interval
                        }
                        EngineError::Remote(_) => backoff.next_delay(),
                        _ => return Err(e),
                    };
                    self.set_retrying(&e);
                    log_wait(
                        &mut refused,
                        &e,
                        &format!("{e}; not syncing, checking again in {wait:.0?}"),
                    );
                    if self.sleep_or_shutdown(wait, &mut shutdown).await {
                        return Ok(());
                    }
                    continue;
                }
            };
            let session = Instant::now();
            self.set_activity(|a| {
                a.refused = None;
                a.pull = PullPhase::CatchingUp;
            });
            // Catch up without longpoll first, so we know when we are current.
            let caught = match self.catch_up(session).await {
                Ok(()) => {
                    let scope = old_scope.clone().unwrap_or_else(|| self.inner.cfg.scope.clone());
                    let owed = match self.pushes_held() {
                        Ok(h) => h.is_some(),
                        Err(e) => return Err(e),
                    };
                    let r = if two_way && caught_up_once && !owed {
                        // A routine re-gate: refresh the registration (at
                        // most once a minute) and carry on pushing.
                        match self.register_node(false).await {
                            Ok(_) => {
                                self.inner.push_enabled.store(true, Ordering::SeqCst);
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    } else if two_way {
                        match self.after_catch_up(&gate, &scope, Some(&mut shutdown)).await {
                            Ok(true) => Ok(()),
                            Ok(false) => return Ok(()), // shut down during the quiet wait
                            Err(e) => Err(e),
                        }
                    } else {
                        match self.finish_read_only_fetch() {
                            Ok(()) => match self.scope_catch_up(&scope).await {
                                Ok(()) => self.filters_catch_up().await.map(|_| ()),
                                Err(e) => Err(e),
                            },
                            Err(e) => Err(e),
                        }
                    };
                    if r.is_ok() {
                        refused = None;
                        // A completed catch-up is a pull: the first one of
                        // the run, and any later one that brought changes.
                        if !caught_up_once || self.report().changes > 0 {
                            self.with_index(|ix| ix.set_meta(meta::LAST_PULL, &vaultfs::now_ms().to_string()))?;
                        }
                        old_scope = Some(self.inner.cfg.scope.clone());
                        caught_up_once = true;
                    }
                    r
                }
                Err(e) => Err(e),
            };
            if let Err(e) = caught {
                self.record_error(&e);
                self.inner.push_enabled.store(false, Ordering::SeqCst);
                let wait = match &e {
                    EngineError::Refused(_) => self.inner.cfg.regate_interval,
                    EngineError::Remote(_) | EngineError::Other(_) => backoff.next_delay(),
                    _ => return Err(e),
                };
                self.set_retrying(&e);
                log_wait(
                    &mut refused,
                    &e,
                    &format!("catching up failed: {e}; retrying in {wait:.0?}"),
                );
                if self.sleep_or_shutdown(wait, &mut shutdown).await {
                    return Ok(());
                }
                continue 'outer;
            }
            if *shutdown.borrow() {
                return Ok(());
            }
            let regate_at = Instant::now() + self.inner.cfg.regate_interval;
            let mut last_retry: Option<Instant> = None;
            // The last batch said more changes are waiting on the server.
            let mut behind = false;
            loop {
                let retry_allowed_at = last_retry.map(|t| t + PENDING_RETRY_MIN_GAP);
                let due = self.pending_due_at(retry_allowed_at)?;
                if due.is_some_and(|d| d <= Instant::now()) {
                    self.set_pull_phase(PullPhase::Applying);
                    if let Err(e) = self.retry_pending(false).await {
                        warn!("pending retry failed: {e}");
                    }
                    last_retry = Some(Instant::now());
                }
                self.set_pull_phase(if behind { PullPhase::CatchingUp } else { PullPhase::Live });
                let _ = self.with_index(|ix| ix.set_meta(meta::DAEMON_SEEN, &vaultfs::now_ms().to_string()));
                // Leave the longpoll open unless a pending row falls due or
                // it is time to re-run the gate.
                let retry_allowed_at = last_retry.map(|t| t + PENDING_RETRY_MIN_GAP);
                let wake_at = match self.pending_due_at(retry_allowed_at)? {
                    Some(d) => d.min(regate_at),
                    None => regate_at,
                };
                let since = self.since()?;
                let q = ChangesQuery {
                    since,
                    limit: self.inner.cfg.batch_limit,
                    longpoll: true,
                    heartbeat_ms: self.inner.cfg.heartbeat.as_millis() as u64,
                    idle_timeout: Some(self.inner.cfg.longpoll_timeout),
                };
                enum Woke<T> {
                    Changes(T),
                    Timer,
                    Nudged,
                    Slept(Duration),
                }
                let poll = self.inner.couch.changes(&q);
                tokio::pin!(poll);
                let res = loop {
                    let tick = sleep_watch.as_ref().map(SleepWatch::every);
                    tokio::select! {
                        r = &mut poll => break Woke::Changes(r),
                        _ = tokio::time::sleep_until(wake_at.into()) => break Woke::Timer,
                        // Network change or similar: reconnect and re-check now.
                        _ = self.inner.nudge.notified() => break Woke::Nudged,
                        _ = shutdown.changed() => return Ok(()),
                        // Compare the clocks now and then; the longpoll stays open.
                        _ = async { match tick { Some(t) => tokio::time::sleep(t).await, None => std::future::pending().await } } => {
                            if let Some(j) = sleep_watch.as_mut().and_then(|w| w.check(Instant::now(), self.wall_ms())) {
                                break Woke::Slept(j);
                            }
                        }
                    }
                };
                let res = match res {
                    Woke::Changes(r) => Some(r),
                    Woke::Timer => {
                        if Instant::now() >= regate_at {
                            continue 'outer;
                        }
                        None
                    }
                    Woke::Nudged => {
                        // A network change: the pooled connections went out
                        // over the old link and may hang until the read
                        // timeout, so the gate runs on fresh ones.
                        debug!("nudged: reconnecting and checking the remote again");
                        self.inner.couch.reset_connections();
                        continue 'outer;
                    }
                    Woke::Slept(j) => {
                        info!(
                            "the wall clock moved {j:.0?} further than the monotonic clock: the machine slept; reconnecting and rescanning"
                        );
                        self.inner.couch.reset_connections();
                        self.rescan_now();
                        continue 'outer;
                    }
                };
                match res {
                    None => {}
                    Some(Ok(resp)) => {
                        backoff.reset();
                        behind = resp.pending.unwrap_or(0) > 0;
                        if resp.results.is_empty() {
                            self.with_index(|ix| ix.set_meta(meta::SINCE, &seq_to_string(&resp.last_seq)))?;
                            continue;
                        }
                        let before = self.report();
                        self.set_pull_phase(PullPhase::Applying);
                        match self.apply_batch(resp.results).await {
                            Ok(()) => {
                                self.with_index(|ix| {
                                    ix.set_meta(meta::SINCE, &seq_to_string(&resp.last_seq))?;
                                    ix.set_meta(meta::LAST_PULL, &vaultfs::now_ms().to_string())
                                })?;
                                self.log_progress(session, &before, resp.pending);
                                if let Err(e) = self.settings_if_owed().await {
                                    self.record_error(&e);
                                }
                            }
                            Err(e) => {
                                self.record_error(&e);
                                if let EngineError::Refused(_) = e {
                                    // A version document that changed in the
                                    // feed, encrypted content: stop pushing
                                    // too until a gate passes again.
                                    self.inner.push_enabled.store(false, Ordering::SeqCst);
                                }
                                let wait = match &e {
                                    EngineError::Refused(_) => self.inner.cfg.regate_interval,
                                    EngineError::Remote(_) => backoff.next_delay(),
                                    _ => return Err(e),
                                };
                                self.set_retrying(&e);
                                log_wait(
                                    &mut refused,
                                    &e,
                                    &format!("batch failed: {e}; reconnecting in {wait:.0?}"),
                                );
                                if self.sleep_or_shutdown(wait, &mut shutdown).await {
                                    return Ok(());
                                }
                                continue 'outer;
                            }
                        }
                    }
                    Some(Err(e)) => {
                        let mut wait = backoff.next_delay();
                        if let RemoteError::Silent { .. } = e {
                            // A link that died in sleep or a network switch:
                            // the pooled connections are likely dead too. A
                            // proxy that buffers the heartbeats looks the same,
                            // so the wait stays short either way.
                            self.inner.couch.reset_connections();
                            wait = wait.min(self.inner.cfg.heartbeat);
                            warn!(
                                "the changes feed was silent for {:.0?} (no heartbeat); reconnecting. If this repeats while the server is up, a proxy may be buffering /_changes (nginx: proxy_buffering off), or raise longpoll_timeout_secs",
                                self.inner.cfg.longpoll_timeout
                            );
                        }
                        let e = EngineError::from(e);
                        self.record_error(&e);
                        self.set_retrying(&e);
                        warn!("changes feed failed: {e}; reconnecting in {wait:.0?}");
                        if self.sleep_or_shutdown(wait, &mut shutdown).await {
                            return Ok(());
                        }
                        continue 'outer;
                    }
                }
            }
        }
    }

    /// When the earliest pending row is due, as an `Instant`, but not before
    /// `not_before`. `None` when nothing is pending.
    fn pending_due_at(&self, not_before: Option<Instant>) -> Result<Option<Instant>> {
        let Some(due_ms) = self.with_index(|ix| ix.next_pending_due())? else {
            return Ok(None);
        };
        let wait = Duration::from_millis((due_ms - vaultfs::now_ms()).max(0) as u64);
        let at = Instant::now() + wait;
        Ok(Some(not_before.map_or(at, |nb| at.max(nb))))
    }

    /// Sleep, waking early on a nudge. Returns true on shutdown.
    ///
    /// A nudge is a network change, as in the longpoll: the pooled
    /// connections went out over the old link, so the regate that follows
    /// runs on fresh ones.
    async fn sleep_or_shutdown(&self, d: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(d) => false,
            _ = self.inner.nudge.notified() => {
                debug!("nudged during a wait: reconnecting and checking the remote again");
                self.inner.couch.reset_connections();
                false
            }
            _ = shutdown.changed() => true,
        }
    }

    // ------------------------------------------------------------------
    // Status
    // ------------------------------------------------------------------

    /// The stops and the last error recorded (as in [`Engine::status`]),
    /// and nothing else: a few reads of the index's meta table, for watchers
    /// that look often.
    pub fn alerts(&self) -> Result<Alerts> {
        let ix = self.inner.index.lock().unwrap();
        Ok(Alerts {
            safety_stop: ix.get_meta(meta::SAFETY_STOP)?,
            last_error: ix.get_meta(meta::LAST_ERROR)?,
            upstream_stop: ix.get_meta(meta::UPSTREAM_STOP)?,
            remote_locked: ix.get_meta(meta::REMOTE_LOCKED)?,
        })
    }

    pub fn status(&self) -> Result<Status> {
        status_from_index(
            &self.inner.index.lock().unwrap(),
            &self.inner.cfg.vault,
            &self.inner.cfg.index_path,
        )
    }
}

/// What [`Engine::alerts`] reads: the fields of [`Status`] of that name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Alerts {
    pub safety_stop: Option<String>,
    pub last_error: Option<String>,
    pub upstream_stop: Option<String>,
    pub remote_locked: Option<String>,
}

/// Tells sleep from the clocks (spec D8): the monotonic clock stops while
/// the machine sleeps (`CLOCK_MONOTONIC` on Linux and Android, the uptime
/// clock on macOS), the wall clock does not. When the wall clock moved at
/// least `threshold` further than the monotonic one between two looks, the
/// machine slept (or the clock was set forward, which costs one reconnect).
#[derive(Debug, Clone)]
pub(crate) struct SleepWatch {
    threshold: Duration,
    mono: Instant,
    wall_ms: i64,
}

impl SleepWatch {
    pub(crate) fn new(threshold: Duration, mono: Instant, wall_ms: i64) -> Self {
        SleepWatch {
            threshold,
            mono,
            wall_ms,
        }
    }

    /// How often to look: half the threshold, between 50 ms and 5 s.
    pub(crate) fn every(&self) -> Duration {
        (self.threshold / 2).clamp(Duration::from_millis(50), Duration::from_secs(5))
    }

    /// Look at the clocks: the jump when there was one. Either way the next
    /// look compares with this one.
    pub(crate) fn check(&mut self, mono: Instant, wall_ms: i64) -> Option<Duration> {
        let mono_ms = mono.saturating_duration_since(self.mono).as_millis() as i64;
        let wall = wall_ms - self.wall_ms;
        self.mono = mono;
        self.wall_ms = wall_ms;
        let gap = wall - mono_ms;
        (gap >= self.threshold.as_millis() as i64).then(|| Duration::from_millis(gap as u64))
    }
}

/// Status straight from an index file (no network).
pub fn status_from_index(ix: &Index, vault: &Path, index_path: &Path) -> Result<Status> {
    let num = |k: &str| -> Result<Option<i64>> { Ok(ix.get_meta(k)?.and_then(|s| s.parse().ok())) };
    let confirmed = crate::push::saved_confirmation(ix)?;
    Ok(Status {
        remote: ix.get_meta(meta::REMOTE)?,
        vault: vault.display().to_string(),
        index: index_path.display().to_string(),
        node_id: ix.get_meta(meta::NODE_ID)?,
        since: ix.get_meta(meta::SINCE)?,
        remote_created: num(meta::CREATED)?,
        remote_version: ix.get_meta(meta::VERSION)?,
        last_gate: ix.get_meta(meta::LAST_GATE)?,
        last_gate_ok_ms: num(meta::LAST_GATE_OK)?,
        last_pull_ms: num(meta::LAST_PULL)?,
        last_error: ix.get_meta(meta::LAST_ERROR)?,
        daemon_heartbeat_ms: num(meta::DAEMON_SEEN)?,
        rebuild_detected_ms: num(meta::REBUILD_AT)?,
        counts: ix.counts_by_state()?.into_iter().collect(),
        dirty: ix.list_state(State::Dirty, 50)?,
        conflicted: ix.list_state(State::Conflicted, crate::activity::CONFLICTS_LISTED)?,
        pending: ix.pending(None)?,
        unwritable: ix.list_state_with_note(State::Skipped, UNWRITABLE_NOTE, 200)?,
        collisions: ix.list_state_with_note(State::Skipped, COLLISION_NOTE, 200)?,
        out_of_scope: ix.list_state(State::OutOfScope, 200)?,
        local_issues: ix.issues()?,
        scope: ix
            .get_meta(meta::SCOPE)?
            .and_then(|s| serde_json::from_str::<Scope>(&s).ok())
            .map(|s| s.describe()),
        folder_kind: Some(vaultfs::FolderKind::of(vault)),
        fs_rules: ix.get_meta(meta::FS_RULES)?,
        vault_lock: ix.get_meta(meta::VAULT_LOCK)?,
        registered_ms: num(meta::REGISTERED)?,
        last_push_ms: num(meta::LAST_PUSH)?,
        needs_full_fetch: ix.get_meta(meta::NEEDS_FETCH)?.is_some() || ix.get_meta(meta::RESOLVE_OWED)?.is_some(),
        resolve_owed: ix.get_meta(meta::RESOLVE_OWED)?.is_some(),
        safety_stop: ix.get_meta(meta::SAFETY_STOP)?,
        upstream_stop: ix.get_meta(meta::UPSTREAM_STOP)?,
        remote_locked: ix.get_meta(meta::REMOTE_LOCKED)?,
        mass_delete_allowed: confirmed.is_some(),
        mass_delete_waits: confirmed.is_some_and(|(_, waits)| waits),
        rebuild_wait: ix.get_meta(meta::REBUILD_WAIT)?,
        rebuild_orphans: ix
            .get_meta(meta::ORPHANS)?
            .and_then(|s| serde_json::from_str::<crate::push::OrphanRecord>(&s).ok())
            .map(|r| r.describe()),
        settings: crate::settings::settings_status(ix, vault)?,
    })
}

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, SleepWatch};
    use crate::filters::{parse_regex_list as parse_ignore, RegexRule as IgnoreRule};

    #[test]
    fn ignore_rules() {
        let r = parse_ignore("\\/\\.git\\/|[]|^Private/|[]|!!\\.md$", false).unwrap();
        assert_eq!(r.len(), 3);
        assert!(r[0].re.is_match("a/.git/x"));
        assert!(r[1].re.is_match("private/x.md"), "case-insensitive by default");
        assert!(r[2].negate);
        assert!(parse_ignore("", false).unwrap().is_empty());
    }

    #[test]
    fn a_wall_clock_jump_past_the_monotonic_clock_is_sleep() {
        let t0 = Instant::now();
        let mut w = SleepWatch::new(Duration::from_secs(10), t0, 1_000_000);
        assert_eq!(w.every(), Duration::from_secs(5));
        // Both clocks moved alike: no sleep, however long it was.
        assert_eq!(w.check(t0 + Duration::from_secs(60), 1_060_000), None);
        // A little drift or an NTP step below the threshold: no sleep.
        assert_eq!(w.check(t0 + Duration::from_secs(65), 1_069_000), None);
        // The wall clock went 1 h further than the monotonic one.
        assert_eq!(
            w.check(t0 + Duration::from_secs(70), 1_069_000 + 5_000 + 3_600_000),
            Some(Duration::from_secs(3600))
        );
        // The next look compares with that one, not with the start.
        assert_eq!(
            w.check(t0 + Duration::from_secs(75), 1_069_000 + 10_000 + 3_600_000),
            None
        );
        // The wall clock set back is not sleep.
        assert_eq!(w.check(t0 + Duration::from_secs(80), 1_000_000), None);
        assert_eq!(
            SleepWatch::new(Duration::from_millis(20), t0, 0).every(),
            Duration::from_millis(50)
        );
    }

    fn ignored(rules: &[IgnoreRule], path: &str) -> bool {
        rules.iter().any(|r| r.re.is_match(path) != r.negate)
    }

    #[test]
    fn ignore_rules_match_upstream_syntax() {
        // A single `!` is part of the pattern, not a negation.
        let r = parse_ignore("!draft", false).unwrap();
        assert!(!r[0].negate);
        assert!(ignored(&r, "notes/!draft.md"));
        assert!(!ignored(&r, "notes/draft.md"));
        // `!!` negates: everything that does not match is ignored.
        let r = parse_ignore("!!^keep/", false).unwrap();
        assert!(r[0].negate);
        assert!(ignored(&r, "other/x.md"));
        assert!(!ignored(&r, "keep/x.md"));
        // Spaces and newlines are removed from the whole list before splitting.
        let r = parse_ignore("^a b/ |[]|\n^c/\n|[]|  ", false).unwrap();
        assert_eq!(r.len(), 2);
        assert!(ignored(&r, "ab/x.md"));
        assert!(!ignored(&r, "a b/x.md"));
        assert!(ignored(&r, "c/x.md"));
    }
}
