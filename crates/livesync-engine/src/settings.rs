//! Settings sync: `i:` documents under `.obsidian/` applied to the local
//! files of a vault with a settings table (taking: `follow` and `share`), and
//! this device's changes to its `share` items pushed in the plugin's shape
//! (giving: two-way sessions only, never from a pull-only one). `follow`
//! never writes to the remote.
//!
//! The rules are pure functions elsewhere (`livesync_model::settings` for
//! items, modes, the never-synced list and the plugin-list projection,
//! `livesync_merge::settings` for what happens to a file); this applies them.
//!
//! A pass reads every `i:` document (`_all_docs` over the `i:` range) and
//! compares each with its base: the remote content this device last applied
//! or pushed, kept in the index. Taking runs after a catch-up whenever the
//! changes feed brought an `i:` document, and once per engine (so a new or
//! changed table is applied at the next sync). Giving runs after the push of
//! a two-way sync, with every full push pass of the daemon, and when a change
//! under `.obsidian/` has settled (the watcher; never-synced paths do not wake
//! it). A push is a child of the revision read, so a remote that moved is
//! taken first, and nothing is pushed onto open conflicts.

use crate::engine::{held_or_stop, Engine, EngineError};
use crate::index::SettingsBase;

type Result<T> = std::result::Result<T, EngineError>;
use crate::vaultfs::{self, Expect, RemoveOutcome, WriteError};
use livesync_merge::settings::{give, is_json_path, same, take, Action, Give, Remote, RemoteDoc};
use livesync_model::doc::{classify_doc, Classified};
use livesync_model::hidden::{
    hidden_deletion, hidden_entry, hidden_update, in_config_dir, settings_path_of, vault_path_of, CONFIG_DIR,
    HIDDEN_PREFIX,
};
use livesync_model::settings::{
    item_of, never_synced, plugin_list_pushable, project_plugin_list, Item, ItemKind, Mode, SettingsTable,
};
use livesync_model::settings::{plugin_list_creatable, without_hidden, LIVESYNC_PLUGIN_ID, PLUGIN_LIST};
use livesync_model::FileDoc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use tracing::{debug, info, warn};

/// A take-step skip reason as a phrase.
fn skip_label(why: &str) -> &str {
    match why {
        "too-large" => "over the size limit",
        "symlink" => "a symlink here",
        "not-a-file" => "not a regular file here",
        "never-synced" => "never synced",
        "off" => "off here",
        "cannot-be-read" => "it cannot be read",
        "missing-chunk" => "a chunk of it is missing on the server",
        "cannot-be-decrypted" => "it cannot be decrypted here",
        "not-a-plugin-list" => "not a list of plugin IDs",
        "unsafe-path" => "an unsafe path",
        other => other,
    }
}

/// Why a file is not pushed onto the server's document.
pub const OPEN_CONFLICTS: &str = "open conflicts on the remote";

/// Why a file here is not pushed: a name no device may write.
pub const NAME_HAS_CONTROL: &str =
    "its name has a control character (a newline, an escape, ...): rename it to share it";

/// Why a file missing here is not pushed as a deletion.
pub const NOT_SEEN_SHARED: &str = "missing here since before it was shared: a local matter, not deleted on the server";

/// Why a pass does nothing while `.obsidian/` is missing here, with the
/// commands for the vault named `vault` (in `lsync.toml`; `VAULT` when the
/// engine has no name for it).
pub fn config_dir_missing(vault: Option<&str>) -> String {
    let vault = vault.unwrap_or("VAULT");
    format!(".obsidian/ is missing here, and this device has taken settings before: nothing is taken, removed or pushed. Put .obsidian/ back, or start settings sync over (lsync vault edit {vault} --unset settings, then lsync --vault {vault} settings set follow or share)")
}

/// Why a sync does not push `community-plugins.json` when the server has
/// none (or deleted it).
pub const NOT_CREATED_BY_SYNC: &str =
    "the server has no plugin list: a sync never creates one (lsync settings publish does, and says what that means)";

/// What creating `community-plugins.json` on the server means, said by
/// `publish` (its dry run too).
pub const PLUGIN_LIST_CREATED: &str = "the server has no plugin list, so publishing creates it from this device's. A plugin device with Hidden File Sync applies this list as it is, at once; it does not name obsidian-livesync and does not enable LiveSync, so LiveSync is switched off on such a device until it is enabled there again";

/// What replacing an unreadable `community-plugins.json` (a chunk of it
/// missing on the server) means, said as [`PLUGIN_LIST_CREATED`] is.
pub const PLUGIN_LIST_REPAIRED: &str = "the server's plugin list cannot be read (a chunk of it is missing), so publishing replaces it with this device's. A plugin device with Hidden File Sync applies this list as it is, at once; it does not name obsidian-livesync and does not enable LiveSync, so LiveSync is switched off on such a device until it is enabled there again";

/// Where the copies of replaced local versions go, in the state folder.
pub const KEPT_DIR: &str = "settings-kept";

/// What settings passes did: this session's (`Engine::settings_report`, in
/// the pull report), and the last pass's (kept in the index for `status`).
/// Paths left alone are listed by why, each once however many passes saw it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsReport {
    /// Passes run.
    pub passes: u64,
    /// Local files written (the remote's or a merge).
    pub written: u64,
    /// Local files written with a merge of both sides (also in `written`).
    pub merged: u64,
    /// Local files removed after a remote deletion.
    pub removed: u64,
    /// Files whose remote version is already in place (or kept as a local
    /// override); their base moved on.
    pub taken: u64,
    /// Copies of replaced local versions, by path in the state folder.
    pub kept: Vec<String>,
    /// Plugins the projected `community-plugins.json` hides here.
    pub hidden: Vec<String>,
    /// Files pushed (changed or new).
    pub pushed: u64,
    /// Deletions pushed.
    pub deleted: u64,
    /// Files left alone when taking, by why (`off`, `never-synced`,
    /// `symlink`, ...): the paths.
    pub skipped: BTreeMap<String, BTreeSet<String>>,
    /// Files kept out by an ignore file or the ignore regex, by what (the
    /// file, line and pattern, or the regex rule): the paths.
    pub ignored: BTreeMap<String, BTreeSet<String>>,
    /// `share` files not pushed, by why (open conflicts, the remote moved,
    /// a read-only plugin list, held deletions, ...): the paths.
    pub not_pushed: BTreeMap<String, BTreeSet<String>>,
    /// What `publish` replaced or would replace: (path, what), what being
    /// `create`, `replace`, or `repair` (a version a chunk of which is
    /// missing on the server, which nothing can read).
    pub published: Vec<(String, String)>,
    /// Files to try again at the next pass (a local edit raced the write,
    /// a chunk was missing, an I/O error), each once however many passes
    /// tried it.
    pub retry: BTreeSet<String>,
    /// Why a pass did nothing at all (`.obsidian/` missing here), and what
    /// to do.
    pub stopped: Option<String>,
}

impl SettingsReport {
    /// Whether files changed: written, removed, pushed, or kept aside.
    pub fn changed(&self) -> bool {
        self.written + self.removed + self.pushed + self.deleted > 0 || !self.kept.is_empty()
    }

    /// Files held, skipped or not pushed for a reason worth telling: what
    /// a summary must not call "nothing to do".
    pub fn waiting(&self) -> usize {
        self.skipped
            .iter()
            .filter(|(w, _)| is_loud_skip(w))
            .map(|(_, p)| p.len())
            .sum::<usize>()
            + self.not_pushed.values().map(BTreeSet::len).sum::<usize>()
    }

    /// Anything to tell beyond "nothing to do".
    pub fn is_quiet(&self) -> bool {
        self.written + self.removed + self.pushed + self.deleted == 0
            && self.retry.is_empty()
            && self.stopped.is_none()
            && self.kept.is_empty()
            && self.hidden.is_empty()
            && self.ignored.is_empty()
            && self.not_pushed.is_empty()
            && !self.skipped.keys().any(|w| LOUD_SKIPS.contains(&w.as_str()))
    }
}

/// Whether a reason for not taking a file is worth a line every pass
/// (`off` and never-synced paths are as asked, and shown by `settings ls`).
pub fn is_loud_skip(why: &str) -> bool {
    LOUD_SKIPS.contains(&why)
}

const LOUD_SKIPS: [&str; 11] = [
    "too-large",
    "symlink",
    "not-a-file",
    "not-a-plugin-list",
    "unsafe-path",
    "not-on-server",
    "cannot-be-read",
    "missing-chunk",
    "cannot-be-decrypted",
    "removal-held-fetch",
    "removal-held-many",
];

/// The last settings pass, as `status` shows it (from the index).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsStatus {
    /// When the last pass ended.
    pub last_pass_ms: Option<i64>,
    /// What it did.
    pub last: SettingsReport,
    /// The last pass that changed something (wrote, removed, pushed or
    /// kept a file aside), when the last pass did not.
    pub last_change_ms: Option<i64>,
    pub last_change: Option<SettingsReport>,
    /// When a settings file here was last written or removed.
    pub written_ms: Option<i64>,
    /// When Obsidian last saved its workspace (`.obsidian/workspace.json`):
    /// roughly when it last ran.
    pub obsidian_saved_ms: Option<i64>,
    /// Settings were written after Obsidian last saved its workspace: a
    /// running Obsidian has not loaded them yet (as far as that can be told).
    pub changed_since_obsidian: bool,
}

/// The last pass as kept in the index.
#[derive(Serialize, Deserialize)]
struct LastPass {
    at_ms: i64,
    report: SettingsReport,
}

/// The last settings pass's report, as kept in the index (`None`: no pass
/// yet).
pub fn last_pass_report(ix: &crate::index::Index) -> rusqlite::Result<Option<SettingsReport>> {
    Ok(ix
        .get_meta(SETTINGS_LAST)?
        .and_then(|l| serde_json::from_str::<LastPass>(&l).ok())
        .map(|l| l.report))
}

/// [`SettingsStatus`] from the index of the vault at `vault`.
pub(crate) fn settings_status(ix: &crate::index::Index, vault: &Path) -> rusqlite::Result<Option<SettingsStatus>> {
    let Some(last) = ix.get_meta(SETTINGS_LAST)? else {
        return Ok(None);
    };
    let last: Option<LastPass> = serde_json::from_str(&last).ok();
    let change: Option<LastPass> = match ix.get_meta(SETTINGS_LAST_CHANGE)? {
        Some(c) => serde_json::from_str(&c).ok(),
        None => None,
    };
    let change = change.filter(|c| last.as_ref().is_some_and(|l| !l.report.changed() && c.at_ms <= l.at_ms));
    let written_ms = ix.get_meta(SETTINGS_WRITTEN)?.and_then(|v| v.parse().ok());
    let obsidian_saved_ms = std::fs::metadata(vault.join(CONFIG_DIR).join("workspace.json"))
        .ok()
        .map(|m| crate::push::mtime_ms(&m));
    Ok(Some(SettingsStatus {
        last_pass_ms: last.as_ref().map(|l| l.at_ms),
        last: last.map(|l| l.report).unwrap_or_default(),
        last_change_ms: change.as_ref().map(|c| c.at_ms),
        last_change: change.map(|c| c.report),
        written_ms,
        obsidian_saved_ms,
        changed_since_obsidian: matches!((written_ms, obsidian_saved_ms), (Some(w), Some(o)) if w > o),
    }))
}

/// One line for a pass or a session: what changed, and what was left alone and why.
pub fn describe(r: &SettingsReport) -> String {
    let mut parts = Vec::new();
    if let Some(why) = &r.stopped {
        parts.push(format!("stopped: {why}"));
    }
    let mut n = |count: u64, what: &str| {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    };
    n(r.written - r.merged.min(r.written), "taken");
    n(r.merged, "merged with local changes");
    n(r.removed, "removed as on the server");
    n(r.pushed, "pushed");
    n(r.deleted, "deletions pushed");
    n(r.kept.len() as u64, "local versions kept aside");
    n(r.retry.len() as u64, "to retry");
    if !r.hidden.is_empty() {
        parts.push(format!("plugin list hides {}", r.hidden.join(", ")));
    }
    for (by, paths) in &r.ignored {
        parts.push(format!("{} ignored by {by}", paths.len()));
    }
    for (why, paths) in r.skipped.iter().filter(|(w, _)| LOUD_SKIPS.contains(&w.as_str())) {
        parts.push(format!("{} not taken: {why}", paths.len()));
    }
    for (why, paths) in &r.not_pushed {
        parts.push(format!("{} not pushed: {why}", paths.len()));
    }
    if parts.is_empty() {
        "nothing to do".into()
    } else {
        parts.join("; ")
    }
}

/// Index meta: the last pass (`LastPass` as JSON).
const SETTINGS_LAST: &str = "settings_last_pass";
/// Index meta: the last pass that changed something (JSON), for `status`.
const SETTINGS_LAST_CHANGE: &str = "settings_last_change";
/// Index meta: the files the last pass that gave did not push for open
/// conflicts on the server (JSON list), for `settings ls`: a pass that
/// only takes does not look.
const SETTINGS_CONFLICTED: &str = "settings_conflicted";

/// The files the last pass that gave found with open conflicts on the
/// server ([`OPEN_CONFLICTS`]).
pub fn conflicted_paths(ix: &crate::index::Index) -> rusqlite::Result<BTreeSet<String>> {
    Ok(ix
        .get_meta(SETTINGS_CONFLICTED)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

/// Index meta: when a settings file was last written or removed here (ms).
const SETTINGS_WRITTEN: &str = "settings_written_ms";

/// Whether a pass gives to the remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Giving {
    /// Take only (pull-only, and the pull side of a two-way run).
    No,
    /// Take, then push this device's `share` changes.
    Share,
    /// `lsync settings publish`: no taking; this device's `share` files
    /// replace the remote's.
    Publish { dry_run: bool },
}

/// One file the pass looks at.
/// A file's remote content (`None`: deleted), or why it could not be put together.
type Fetched = std::result::Result<Option<Vec<u8>>, (&'static str, String)>;

/// What the passphrase has to do with a version that cannot be decrypted.
pub const PASSPHRASE_MAY_DIFFER: &str = "the passphrase here may differ from the one that wrote it";

/// Why a sync does not push over a version a chunk of which is missing on
/// the server, and what does.
pub const MISSING_CHUNK_WAY_OUT: &str = "the server's version cannot be read: a chunk of it is missing on the server; `lsync settings publish` replaces it with this device's";

/// Why the server's version of `d` cannot be put together from `chunks`,
/// as a skip key: a chunk that failed to decrypt (`cannot-be-decrypted`),
/// else one that is not on the server or not a chunk (`missing-chunk`),
/// else anything else (`cannot-be-read`).
fn unreadable_key(d: &FileDoc, chunks: &crate::engine::Chunks) -> &'static str {
    let fetched = |c: &String| !d.eden.contains_key(c);
    if d.children
        .iter()
        .filter(|c| fetched(c))
        .any(|c| chunks.failed.contains_key(c))
    {
        "cannot-be-decrypted"
    } else if d
        .children
        .iter()
        .filter(|c| fetched(c))
        .any(|c| !chunks.data.contains_key(c))
    {
        "missing-chunk"
    } else {
        "cannot-be-read"
    }
}

struct Work {
    path: String,
    /// The remote's winning document (`None`: a CouchDB tombstone for the
    /// base's ID; a document that is merely not there is never worked on).
    doc: Option<FileDoc>,
    base: Option<SettingsBase>,
}

/// What the server holds for settings, as one pass reads it.
#[derive(Default)]
struct Listing {
    /// Documents under `.obsidian/` (live, or with `deleted: true`), by
    /// vault path, each checked (`settings_path_of`).
    docs: BTreeMap<String, FileDoc>,
    /// `i:` documents nothing may be done for, by ID, with why: held (they
    /// cannot be decrypted), metadata encrypted, an unsafe path or an ID
    /// that is not its path's, not a file document.
    unreadable: HashMap<String, String>,
    /// Paths with a base but no listed document: what the server says
    /// for the base's ID.
    unlisted: HashMap<String, Unlisted>,
}

/// A path with a base whose document the listing does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unlisted {
    /// A CouchDB tombstone: deleted explicitly.
    Tombstone,
    /// Not on the server (never was, purged, or a rebuilt database without
    /// it): neither taken nor removed; in `share`, pushed again.
    Absent,
    /// Nothing may be done for it this pass, with why.
    Unreadable(String),
}

/// Removals held when more than this many would go at once (on either
/// side), whatever the share of the files they are.
const MASS_CHANGE_ANY: usize = 10;
/// ... or more than this many that are also over half of the shared files
/// (the bases with content at the start of the pass).
const MASS_CHANGE_HALF: usize = 5;

/// Whether `n` removals (or deletions) are too many, against `shared` files
/// (bases with content, and the ones removed within the window).
fn mass_change(n: usize, shared: usize) -> bool {
    n > MASS_CHANGE_ANY || (n > MASS_CHANGE_HALF && n * 2 > shared)
}

/// Index meta: the removals settings sync made within the window and
/// whether the limits tripped, for each side (`Removals` as JSON). Kept in
/// the index so the count survives passes and a restart.
const SETTINGS_REMOVALS: &str = "settings_removals";

/// Which way a removal goes: a file removed here after a deletion on the
/// server (take), or a deletion pushed for a file missing here (give).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Take,
    Give,
}

/// One side's recent removals.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Window {
    /// When each was made (ms since the epoch), within the window.
    made: Vec<i64>,
    /// When the limits tripped. While set, the window stops moving (what was
    /// made before the hold keeps counting) and removals are held, until a
    /// run that allows mass deletes, or until nothing is held any more.
    tripped_ms: Option<i64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Removals {
    take: Window,
    give: Window,
}

/// What a pass does with the removals it would make on one side.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// Make them; `record`: count them in the window (not when a run that
    /// allows mass deletes released them: that covers them, and only them).
    Go { record: bool },
    /// Hold them, with why.
    Held(String),
}

/// A duration as a phrase ("10 minutes").
fn phrase(d: std::time::Duration) -> String {
    match d.as_secs() {
        s if s >= 120 && s % 60 == 0 => format!("{} minutes", s / 60),
        s => format!("{s} s"),
    }
}

/// The local state of a settings path: a regular file's bytes, nothing, or
/// something lsync leaves alone (a folder, a symlink, unreadable).
enum Local {
    File(Vec<u8>),
    Absent,
    Other(String),
}

/// Whether `rel` (vault-relative) is, or lies below, a symlink in the vault
/// at `root`. A path that stops existing part way is not.
pub(crate) fn symlink_on_path(root: &Path, rel: &str) -> bool {
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        p.push(seg);
        match std::fs::symlink_metadata(&p) {
            Ok(md) if md.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

fn read_local(root: &Path, rel: &str) -> Local {
    let p = root.join(rel);
    match std::fs::symlink_metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Local::Absent,
        Err(e) => Local::Other(format!("cannot be read ({e})")),
        Ok(md) if !md.is_file() => Local::Other("not a regular file".into()),
        Ok(_) => match std::fs::read(&p) {
            Ok(b) => Local::File(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Local::Absent,
            Err(e) => Local::Other(format!("cannot be read ({e})")),
        },
    }
}

/// The remote list as this device sees it ([`project_plugin_list`]): without
/// the LiveSync plugin and the plugins that are `off` here.
fn projection_hides(table: &SettingsTable) -> impl Fn(&str) -> bool + '_ {
    move |id: &str| {
        livesync_model::settings::name_key(id) == LIVESYNC_PLUGIN_ID
            || table.mode_of(&Item {
                kind: ItemKind::Plugin,
                name: id.to_string(),
            }) == Mode::Off
    }
}

impl Engine {
    /// Settings sync is on for this vault (it has a settings table).
    pub(crate) fn settings_table(&self) -> Option<&SettingsTable> {
        self.inner.cfg.settings.as_ref()
    }

    /// A pass is owed (an `i:` document came in, or none ran yet).
    pub(crate) fn owe_settings(&self) {
        self.inner.settings_owed.store(true, Ordering::SeqCst);
    }

    /// The full fetch completed: a pass is owed if one held removals for it.
    pub(crate) fn owe_settings_after_fetch(&self) {
        if self.inner.settings_wait_fetch.swap(false, Ordering::SeqCst) {
            self.owe_settings();
        }
    }

    /// What the settings passes did so far.
    pub fn settings_report(&self) -> SettingsReport {
        self.inner.settings_report.lock().unwrap().clone()
    }

    /// Count into this session's report and the current pass's.
    fn settings_count(&self, f: impl Fn(&mut SettingsReport)) {
        f(&mut self.inner.settings_report.lock().unwrap());
        f(&mut self.inner.settings_pass.lock().unwrap());
    }

    /// An ignore file or the ignore regex keeps it out (counted by what, so
    /// a vault whose `.gitignore` names `.obsidian/` says so).
    fn settings_ignored(&self, path: &str, by: &str) {
        debug!("{path}: settings not synced (ignored by {by})");
        self.settings_count(|r| {
            r.ignored.entry(by.to_string()).or_default().insert(path.to_string());
        });
    }

    fn settings_skip(&self, path: &str, why: &str) {
        debug!("{path}: settings not taken ({why})");
        self.settings_count(|r| {
            r.skipped.entry(why.to_string()).or_default().insert(path.to_string());
        });
    }

    /// Run a settings pass when one is owed. Only a refusal (content this
    /// vault must not read) is an error; anything else is logged and the
    /// pass is owed again, so it never stops the file sync.
    pub(crate) async fn settings_if_owed(&self) -> Result<()> {
        if self.settings_table().is_none() || !self.inner.settings_owed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        match self.settings_pass(Giving::No).await {
            Ok(retry) => {
                if retry {
                    self.owe_settings();
                }
                Ok(())
            }
            Err(e @ EngineError::Refused(_)) => {
                self.owe_settings();
                Err(e)
            }
            Err(e) => {
                self.owe_settings();
                warn!("settings: the pass failed ({e}); it runs again with the next sync");
                Ok(())
            }
        }
    }

    /// Every `i:` document under `.obsidian/`, by vault path, and the `i:`
    /// documents that cannot be read.
    async fn list_hidden(&self) -> Result<Listing> {
        const PAGE: usize = 200;
        let end = format!("{HIDDEN_PREFIX}\u{fff0}");
        let mut listing = Listing::default();
        let out = &mut listing.docs;
        let mut start = HIDDEN_PREFIX.to_string();
        let mut first = true;
        let ci = self.ids_case_insensitive();
        loop {
            let rows = self
                .inner
                .couch
                .all_docs_page(Some(&start), Some(&end), PAGE, true)
                .await?;
            let n = rows.len();
            let mut last = None;
            for row in rows {
                let key = row.key.clone().unwrap_or_default();
                last = Some(key.clone());
                if !first && key == start {
                    continue; // the page's first row is the last one of the page before
                }
                if let Some(u) = &row.undecryptable {
                    held_or_stop(u)?;
                    warn!("settings: {key}: {}; left alone", u.error);
                    listing.unreadable.insert(
                        key.clone(),
                        format!("it cannot be decrypted ({}): {PASSPHRASE_MAY_DIFFER}", u.error),
                    );
                    continue;
                }
                let Some(doc) = row.doc.filter(|d| !d.is_null()) else {
                    continue;
                };
                match classify_doc(&doc) {
                    Classified::File(f) => {
                        // The one place a document becomes a path: a safe one
                        // below `.obsidian/`, under the ID it maps to, or none.
                        let vp = match settings_path_of(&f.id, &f.path, ci) {
                            Ok(Some(vp)) => vp,
                            Ok(None) => continue,
                            Err(why) => {
                                warn!("settings: {} ({}): {why}; never taken", f.id, f.path);
                                self.settings_skip(&f.path, "unsafe-path");
                                listing.unreadable.insert(f.id.clone(), why);
                                continue;
                            }
                        };
                        if let Some(other) = out.get(vp) {
                            warn!(
                                "settings: {vp}: two documents ({} and {}); taking the first",
                                other.id, f.id
                            );
                            continue;
                        }
                        out.insert(vp.to_string(), f);
                    }
                    Classified::Encrypted { id } => {
                        warn!("settings: {id}: its metadata is encrypted; left alone");
                        listing.unreadable.insert(id, "its metadata is encrypted".into());
                    }
                    Classified::Tombstone { .. } => {}
                    _ => {
                        listing.unreadable.insert(key.clone(), "not a file document".into());
                    }
                }
            }
            first = false;
            match last {
                Some(k) if n >= PAGE => start = k,
                _ => break,
            }
        }
        Ok(listing)
    }

    /// What the server says for each base whose document is not listed,
    /// where it matters (the base had content, or a file is here): a
    /// tombstone, not there, or unreadable. `Ok(true)`: try again later.
    async fn settings_unlisted(
        &self,
        table: &SettingsTable,
        listing: &mut Listing,
        bases: &HashMap<String, SettingsBase>,
        root: &Path,
    ) -> Result<bool> {
        let mut retry = false;
        for (path, b) in bases {
            if listing.docs.contains_key(path) {
                continue;
            }
            let Some(item) = item_of(path) else { continue };
            if never_synced(path).is_some() || table.mode_of(&item) == Mode::Off {
                continue;
            }
            if b.content.is_none() && std::fs::symlink_metadata(root.join(path)).is_err() {
                continue;
            }
            let state = if let Some(why) = listing.unreadable.get(&b.doc_id) {
                Unlisted::Unreadable(why.clone())
            } else {
                match self.inner.couch.fetch_doc(&b.doc_id, false).await {
                    Ok(livesync_remote::DocFetch::Deleted) => Unlisted::Tombstone,
                    Ok(livesync_remote::DocFetch::Missing(_)) => Unlisted::Absent,
                    Ok(livesync_remote::DocFetch::Found(_)) => {
                        retry = true;
                        Unlisted::Unreadable("written while the server was listed; taken at the next pass".into())
                    }
                    Err(e) => {
                        retry = true;
                        Unlisted::Unreadable(format!("it cannot be read now ({e})"))
                    }
                }
            };
            listing.unlisted.insert(path.clone(), state);
        }
        Ok(retry)
    }

    /// Removals wait while a full fetch of the server is owed or a rebuild
    /// is settling: what is missing then may only not be there yet.
    fn removals_wait_for_fetch(&self) -> Result<bool> {
        use crate::engine::meta_keys as meta;
        self.with_index(
            |ix| Ok(ix.get_meta(meta::NEEDS_FETCH)?.is_some() || ix.get_meta(meta::REBUILD_WAIT)?.is_some()),
        )
    }

    fn removals(&self) -> Result<Removals> {
        self.with_index(|ix| {
            Ok(ix
                .get_meta(SETTINGS_REMOVALS)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default())
        })
    }

    fn set_removals(&self, r: &Removals) -> Result<()> {
        let s = serde_json::to_string(r).unwrap_or_default();
        self.with_index(|ix| ix.set_meta(SETTINGS_REMOVALS, &s))
    }

    /// Judge the `n` removals a pass would make on `side`: the limits count
    /// them together with the ones made within the window (on that side),
    /// against `shared_now` (the bases with content at the start of the
    /// pass) and every removal within the window (both sides: they were
    /// shared files before). A side once held stays held, its window
    /// standing still, until a run allows mass deletes (which covers what
    /// is held then, and starts the count over) or nothing is held there.
    fn judge_removals(&self, side: Side, n: usize, shared_now: usize) -> Result<Verdict> {
        let now = vaultfs::now_ms();
        let window = self.inner.cfg.settings_removal_window;
        let since = now - window.as_millis() as i64;
        let mut all = self.removals()?;
        let before = serde_json::to_string(&all).unwrap_or_default();
        for w in [&mut all.take, &mut all.give] {
            if w.tripped_ms.is_none() {
                w.made.retain(|t| *t > since);
            }
        }
        let shared = shared_now + all.take.made.len() + all.give.made.len();
        let w = match side {
            Side::Take => &mut all.take,
            Side::Give => &mut all.give,
        };
        let recent = w.made.len();
        let count = recent + n;
        let verdict = if n == 0 || !mass_change(count, shared) {
            // Within the limits, or nothing to hold: no hold (any more).
            w.tripped_ms = None;
            Verdict::Go { record: true }
        } else if self.inner.cfg.allow_mass_delete {
            *w = Window::default();
            Verdict::Go { record: false }
        } else {
            let frozen = w.tripped_ms.is_some();
            w.tripped_ms.get_or_insert(now);
            let what = match side {
                Side::Take => "settings file(s) deleted on the server",
                Side::Give => "shared file(s) missing here",
            };
            let made = match side {
                Side::Take => "removed here",
                Side::Give => "deletions pushed",
            };
            Verdict::Held(if recent == 0 {
                match side {
                    Side::Take => format!("{n} of {shared} settings files deleted on the server at once"),
                    Side::Give => format!("{n} of {shared} shared files missing here at once"),
                }
            } else if frozen {
                format!("{n} {what}; {count} of {shared} with the {recent} {made} before the hold began")
            } else {
                format!(
                    "{n} {what}; {count} of {shared} with the {recent} {made} in the last {}",
                    phrase(window)
                )
            })
        };
        if serde_json::to_string(&all).unwrap_or_default() != before {
            self.set_removals(&all)?;
        }
        Ok(verdict)
    }

    /// Count `made` removals on `side` into the window.
    fn record_removals(&self, side: Side, made: u64) -> Result<()> {
        if made == 0 {
            return Ok(());
        }
        let now = vaultfs::now_ms();
        let mut all = self.removals()?;
        let w = match side {
            Side::Take => &mut all.take,
            Side::Give => &mut all.give,
        };
        w.made.extend(std::iter::repeat_n(now, made as usize));
        self.set_removals(&all)
    }

    /// One pass: take, then give when `giving` says so. `Ok(true)`: some
    /// file is to be tried again.
    async fn settings_pass(&self, giving: Giving) -> Result<bool> {
        let Some(table) = self.settings_table().cloned() else {
            return Ok(false);
        };
        let _ops = self.inner.ops.lock().await;
        *self.inner.settings_pass.lock().unwrap() = SettingsReport::default();
        self.settings_count(|r| r.passes += 1);
        let result = self.settings_pass_inner(&table, giving).await;
        // Kept for `status`: the last pass, and when files here last changed.
        let pass = self.inner.settings_pass.lock().unwrap().clone();
        let now = vaultfs::now_ms();
        let last = serde_json::to_string(&LastPass {
            at_ms: now,
            report: pass.clone(),
        })
        .unwrap_or_default();
        self.with_index(|ix| {
            ix.set_meta(SETTINGS_LAST, &last)?;
            if pass.changed() {
                ix.set_meta(SETTINGS_LAST_CHANGE, &last)?;
            }
            if pass.written + pass.removed > 0 {
                ix.set_meta(SETTINGS_WRITTEN, &now.to_string())?;
            }
            if giving == Giving::Share {
                let conflicted = pass.not_pushed.get(OPEN_CONFLICTS).cloned().unwrap_or_default();
                ix.set_meta(
                    SETTINGS_CONFLICTED,
                    &serde_json::to_string(&conflicted).unwrap_or_default(),
                )?;
            }
            Ok(())
        })?;
        if !pass.is_quiet() {
            info!("settings: {}", describe(&pass));
        }
        result
    }

    async fn settings_pass_inner(&self, table: &SettingsTable, giving: Giving) -> Result<bool> {
        // `.obsidian/` gone while this device has taken settings: whatever
        // follows (taking it all back, deletions) would act on an accident.
        // Nothing is done until the folder is back or settings sync starts
        // over.
        let root = Path::new(&self.inner.vault_canon).to_path_buf();
        if !root.join(CONFIG_DIR).is_dir() && self.with_index(|ix| ix.has_settings_bases())? {
            let why = config_dir_missing(self.inner.cfg.vault_name.as_deref());
            warn!("settings: {why}");
            self.settings_count(|r| r.stopped = Some(why.clone()));
            return Ok(false);
        }
        let mut remote = self.list_hidden().await?;
        // What the server has, for `lsync settings ls`.
        let now = vaultfs::now_ms();
        let seen: Vec<crate::index::SettingsRemote> = remote
            .docs
            .iter()
            .map(|(p, d)| crate::index::SettingsRemote {
                path: p.clone(),
                doc_id: d.id.clone(),
                rev: d.rev.clone(),
                size: d.size,
                deleted: d.deleted,
                seen_ms: now,
            })
            .collect();
        self.with_index(|ix| ix.set_settings_remote(&seen))?;
        let filters = self.filters();
        filters.refresh();
        // The bases at the start of the pass: what a mass change is measured
        // against (nothing created in this pass counts).
        let bases: HashMap<String, SettingsBase> = self
            .with_index(|ix| ix.settings_bases())?
            .into_iter()
            .map(|b| (b.path.clone(), b))
            .collect();
        let shared = bases.values().filter(|b| b.content.is_some()).count();
        self.settings_mark_seen(table, &root)?;
        let mut retry = self.settings_unlisted(table, &mut remote, &bases, &root).await?;
        if !matches!(giving, Giving::Publish { .. }) {
            retry |= self.settings_take(table, &remote, &root, &filters, shared).await?;
        }
        if giving != Giving::No {
            retry |= self
                .settings_give(table, &remote, &root, &filters, giving, shared)
                .await?;
        }
        self.settings_mark_seen(table, &root)?;
        Ok(retry)
    }

    /// Record which files this pass sees here while their item is `share`,
    /// and forget it for items that are not: a deletion is pushed only for
    /// a file seen here while shared, so a file that went missing while its
    /// item was `follow` or `off` stays a local matter.
    fn settings_mark_seen(&self, table: &SettingsTable, root: &Path) -> Result<()> {
        let bases = self.with_index(|ix| ix.settings_bases())?;
        let seen = self.with_index(|ix| ix.settings_seen_shared())?;
        let (mut set, mut clear) = (Vec::new(), Vec::new());
        for b in bases {
            let shared = item_of(&b.path).is_some_and(|i| table.mode_of(&i) == Mode::Share);
            let here = shared
                && std::fs::symlink_metadata(root.join(&b.path)).is_ok_and(|m| m.is_file())
                && !symlink_on_path(root, &b.path);
            if here && !seen.contains(&b.path) {
                set.push(b.path);
            } else if !shared && seen.contains(&b.path) {
                clear.push(b.path);
            }
        }
        self.with_index(|ix| {
            ix.set_settings_seen_shared(&set, true)?;
            ix.set_settings_seen_shared(&clear, false)
        })
    }

    /// Take from the remote. `Ok(true)`: some file is to be tried again.
    async fn settings_take(
        &self,
        table: &SettingsTable,
        remote: &Listing,
        root: &Path,
        filters: &crate::filters::Filters,
        shared: usize,
    ) -> Result<bool> {
        let bases: HashMap<String, SettingsBase> = self
            .with_index(|ix| ix.settings_bases())?
            .into_iter()
            .map(|b| (b.path.clone(), b))
            .collect();
        let max = self.inner.runtime.lock().unwrap().max_size_bytes;
        let table = table.clone();
        let root = root.to_path_buf();

        let paths: BTreeSet<&String> = remote.docs.keys().chain(bases.keys()).collect();
        let mut work: Vec<Work> = Vec::new();
        for path in paths {
            let Some(item) = item_of(path) else { continue };
            if never_synced(path).is_some() {
                self.settings_skip(path, "never-synced");
                continue;
            }
            if table.mode_of(&item) == Mode::Off {
                self.settings_skip(path, "off");
                continue;
            }
            if let Some(by) = filters.settings_exclusion(path) {
                self.settings_ignored(path, &by);
                continue;
            }
            let doc = remote.docs.get(path).cloned();
            let base = bases.get(path).cloned();
            if doc.is_none() {
                // Removed only for an explicit deletion: a document that is
                // not there, or cannot be read, leaves the file and the base.
                match remote.unlisted.get(path) {
                    Some(Unlisted::Tombstone) => {}
                    Some(Unlisted::Absent) => {
                        if base.as_ref().is_some_and(|b| b.content.is_some()) {
                            debug!("settings: {path}: not on the server; left as it is");
                            self.settings_skip(path, "not-on-server");
                        }
                        continue;
                    }
                    Some(Unlisted::Unreadable(why)) => {
                        warn!("settings: {path}: the server's document {why}; left as it is");
                        self.settings_skip(path, "cannot-be-read");
                        continue;
                    }
                    None => continue,
                }
            }
            // The remote is the base: nothing, whatever the local file holds.
            // The plugin list is looked at anyway: what it hides follows the table.
            let unchanged = match (&doc, &base) {
                (Some(d), Some(b)) => b.rev == d.rev && b.doc_id == d.id,
                (None, Some(b)) => b.content.is_none(),
                _ => false,
            };
            if unchanged && path != PLUGIN_LIST {
                continue;
            }
            if let Some(d) = &doc {
                if let (Some(m), false) = (max, d.deleted) {
                    if d.size > m {
                        self.settings_skip(path, "too-large");
                        continue;
                    }
                }
            }
            if symlink_on_path(&root, path) {
                // A plugin under development links its files to a checkout:
                // never replaced, never read.
                self.settings_skip(path, "symlink");
                continue;
            }
            work.push(Work {
                path: path.clone(),
                doc,
                base,
            });
        }
        // Removals: explicit deletions of files this device has, with content
        // it took. None while a full fetch is owed, none when many go at once.
        let removing = |w: &Work| {
            w.doc.as_ref().is_none_or(|d| d.deleted)
                && w.base.as_ref().is_some_and(|b| b.content.is_some())
                && std::fs::symlink_metadata(root.join(&w.path)).is_ok_and(|m| m.is_file())
        };
        let n = work.iter().filter(|w| removing(w)).count();
        let mut record = false;
        if self.removals_wait_for_fetch()? {
            if n > 0 {
                let msg = format!("{n} settings file(s) deleted on the server; not removed here until the full fetch of the server completes");
                warn!("settings: {msg}");
                self.inner.settings_wait_fetch.store(true, Ordering::SeqCst);
                let (held, rest): (Vec<Work>, Vec<Work>) = work.into_iter().partition(|w| removing(w));
                for w in &held {
                    self.settings_skip(&w.path, "removal-held-fetch");
                }
                work = rest;
            }
        } else {
            match self.judge_removals(Side::Take, n, shared)? {
                Verdict::Go { record: r } => record = r,
                Verdict::Held(why) => {
                    warn!("settings: {why}; not removing them here (allow mass deletes if this is intended: lsync sync --allow-mass-delete)");
                    let (held, rest): (Vec<Work>, Vec<Work>) = work.into_iter().partition(|w| removing(w));
                    for w in &held {
                        self.settings_skip(&w.path, "removal-held-many");
                    }
                    work = rest;
                }
            }
        }
        if work.is_empty() {
            return Ok(false);
        }
        let removed_before = self.inner.settings_pass.lock().unwrap().removed;

        // The remote contents: from the base when the revision is the
        // base's (the plugin list), else fetched.
        let mut wanted: Vec<(String, u64)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for w in &work {
            let Some(d) = &w.doc else { continue };
            if d.deleted || w.base.as_ref().is_some_and(|b| b.rev == d.rev && b.doc_id == d.id) {
                continue;
            }
            let per = if d.children.is_empty() {
                0
            } else {
                d.size * 4 / 3 / d.children.len() as u64 + 64
            };
            for c in &d.children {
                if !d.eden.contains_key(c) && seen.insert(c.clone()) {
                    wanted.push((c.clone(), per));
                }
            }
        }
        let chunks = self.fetch_chunks(wanted).await?;
        let mut ready: Vec<(Work, Fetched)> = Vec::new();
        for w in work {
            let content = match &w.doc {
                None => Ok(None),
                Some(d) if d.deleted => Ok(None),
                Some(d) => match &w.base {
                    Some(b) if b.rev == d.rev && b.doc_id == d.id => Ok(b.remote.clone()),
                    _ => self
                        .assemble(d, &chunks)
                        .map(Some)
                        .map_err(|why| (unreadable_key(d, &chunks), why)),
                },
            };
            ready.push((w, content));
        }
        drop(chunks);
        let this = self.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<bool> {
            let mut retry = false;
            for (w, content) in ready {
                match content {
                    Ok(remote) => retry |= this.settings_apply(&table, &root, w, remote)?,
                    Err((key, why)) => {
                        // Neither taken nor removed: the file and its base stay.
                        warn!("settings: {}: not taken ({why}); tried again later", w.path);
                        this.settings_skip(&w.path, key);
                        this.settings_count(|r| {
                            r.retry.insert(w.path.clone());
                        });
                        retry = true;
                    }
                }
            }
            Ok(retry)
        })
        .await
        .map_err(EngineError::other)?;
        // Whatever was removed counts into the window, even when a later
        // file failed.
        if record {
            let removed = self.inner.settings_pass.lock().unwrap().removed - removed_before;
            self.record_removals(Side::Take, removed)?;
        }
        result
    }

    /// Apply one file. `Ok(true)`: to be tried again.
    fn settings_apply(&self, table: &SettingsTable, root: &Path, w: Work, remote_raw: Option<Vec<u8>>) -> Result<bool> {
        let Work { path, doc, base } = w;
        let local = match read_local(root, &path) {
            Local::File(b) => Some(b),
            Local::Absent => None,
            Local::Other(why) => {
                warn!("settings: {path}: {why}; left alone");
                self.settings_skip(&path, "not-a-file");
                return Ok(false);
            }
        };
        // The plugin list: the remote side as this device sees it.
        let mut projected_away: Vec<String> = Vec::new();
        let remote_eff = match (&remote_raw, path == PLUGIN_LIST) {
            (Some(r), true) => match project_plugin_list(r, projection_hides(table)) {
                Some(p) => {
                    projected_away = p.hidden.clone();
                    if !p.hidden.is_empty() {
                        debug!("settings: {path}: hiding {}", p.hidden.join(", "));
                    }
                    let hidden = p.hidden.clone();
                    self.settings_count(|r| r.hidden = hidden.clone());
                    Some(p.bytes)
                }
                None => {
                    warn!("settings: {path}: the remote's is not a list of plugin IDs; left alone");
                    self.settings_skip(&path, "not-a-plugin-list");
                    return Ok(false);
                }
            },
            (r, _) => r.clone(),
        };
        let base_eff = base.as_ref().and_then(|b| b.content.as_deref());
        let json = is_json_path(&path);
        let remote_side = match remote_eff.as_deref() {
            Some(r) => Remote::Live(r),
            // Only explicit deletions reach this far: `deleted: true`, or a tombstone.
            None => Remote::Deleted,
        };
        let mut t = take(base_eff, local.as_deref(), remote_side, json);
        // The projection applies to the result too: what it hides from the
        // remote list does not stay enabled through the local list.
        if !projected_away.is_empty() {
            let after = match &t.action {
                Action::Write(b) => Some(b.clone()),
                Action::Keep => local.clone(),
                Action::Remove => None,
            };
            let clean = after
                .as_deref()
                .and_then(|a| without_hidden(a, &projected_away, self.inner.cfg.allow_plugin));
            if let Some(clean) = clean {
                info!(
                    "settings: {path}: hidden here, so left out of the local list: {}",
                    projected_away.join(", ")
                );
                // The local version held entries the result does not.
                t.local_lost |= local
                    .as_deref()
                    .is_some_and(|l| without_hidden(l, &projected_away, self.inner.cfg.allow_plugin).is_some());
                t.action = Action::Write(clean);
                t.composed = true;
            }
        }
        let record = |applied: Option<&[u8]>| -> Result<()> {
            // A tombstone: the base becomes the deletion, at the revision it had.
            let (doc_id, rev) = match (&doc, &base) {
                (Some(d), _) => (d.id.clone(), d.rev.clone()),
                (None, Some(b)) => (b.doc_id.clone(), b.rev.clone()),
                (None, None) => return Ok(()),
            };
            let b = SettingsBase {
                path: path.clone(),
                doc_id,
                rev,
                remote: remote_raw.clone(),
                content: applied.map(<[u8]>::to_vec),
                seen_ms: vaultfs::now_ms(),
                pushed: false,
            };
            self.with_index(|ix| ix.set_settings_base(&b))
        };
        // The base is the remote side as applied (the projection, for the list).
        let applied = remote_eff.as_deref();
        let target = root.join(&path);
        match t.action {
            Action::Keep => {
                if base_eff != applied {
                    self.settings_count(|r| r.taken += 1);
                }
                record(applied)?;
                Ok(false)
            }
            Action::Write(bytes) => {
                let local_hash = local.as_deref().map(vaultfs::hash_bytes);
                if symlink_on_path(root, &path) {
                    self.settings_skip(&path, "symlink");
                    return Ok(false);
                }
                if t.local_lost {
                    if let Some(l) = &local {
                        self.keep_copy(&path, l, "the local version held changes the remote's replaces")?;
                    }
                }
                let expect = match &local_hash {
                    Some(h) => Expect::Hash(h.clone()),
                    None => Expect::Absent,
                };
                // Composed JSON is new content; anything else keeps the document's time.
                let mtime = match (&doc, t.composed) {
                    (Some(d), false) => d.mtime,
                    _ => vaultfs::now_ms(),
                };
                match vaultfs::atomic_write(&target, &bytes, mtime, &expect) {
                    Ok(wr) if wr.displaced.is_some() => {
                        warn!("settings: {path}: edited while it was written; the edit is put back and the file tried again later");
                        self.put_back(&path, wr.displaced.unwrap(), Some(&wr.state.hash));
                        self.settings_count(|r| {
                            r.retry.insert(path.clone());
                        });
                        Ok(true)
                    }
                    Ok(_) => {
                        info!(
                            "settings: {path}: {}",
                            if t.composed {
                                "merged with the local changes"
                            } else {
                                "taken from the remote"
                            }
                        );
                        self.settings_count(|r| {
                            r.written += 1;
                            r.merged += u64::from(t.composed);
                        });
                        record(applied)?;
                        Ok(false)
                    }
                    Err(WriteError::Diverged { .. }) => {
                        debug!("settings: {path}: changed while it was read; tried again later");
                        self.settings_count(|r| {
                            r.retry.insert(path.clone());
                        });
                        Ok(true)
                    }
                    Err(e) => {
                        warn!("settings: {path}: {e}; tried again later");
                        self.settings_count(|r| {
                            r.retry.insert(path.clone());
                        });
                        Ok(true)
                    }
                }
            }
            Action::Remove => {
                let Some(l) = &local else {
                    record(None)?;
                    return Ok(false);
                };
                if symlink_on_path(root, &path) {
                    self.settings_skip(&path, "symlink");
                    return Ok(false);
                }
                // Every removal keeps a copy aside.
                self.keep_copy(&path, l, "removed, as deleted on the server")?;
                // Empty folders go, `.obsidian/` itself never.
                match vaultfs::remove_if_matches(&root.join(CONFIG_DIR), &target, &vaultfs::hash_bytes(l)) {
                    Ok(RemoveOutcome::Removed | RemoveOutcome::AlreadyGone | RemoveOutcome::Trashed { .. }) => {
                        info!("settings: {path}: removed, as on the remote");
                        self.settings_count(|r| r.removed += 1);
                        record(None)?;
                        Ok(false)
                    }
                    Ok(RemoveOutcome::Raced { displaced }) => {
                        self.put_back(&path, displaced, None);
                        self.settings_count(|r| {
                            r.retry.insert(path.clone());
                        });
                        Ok(true)
                    }
                    Ok(RemoveOutcome::Diverged { .. }) => {
                        self.settings_count(|r| {
                            r.retry.insert(path.clone());
                        });
                        Ok(true)
                    }
                    Err(e) => {
                        warn!("settings: {path}: cannot remove it ({e}); tried again later");
                        self.settings_count(|r| {
                            r.retry.insert(path.clone());
                        });
                        Ok(true)
                    }
                }
            }
        }
    }

    /// Keep a copy of a local version about to be replaced or removed, in
    /// the state folder (`settings-kept/<time>/<path>`), and say so.
    fn keep_copy(&self, rel: &str, content: &[u8], why: &str) -> Result<()> {
        // Only a settings path: anything else could land outside the state folder.
        if !in_config_dir(rel) {
            return Err(EngineError::Other(format!(
                "settings: {rel:?}: not a settings path; not replaced"
            )));
        }
        // One folder per copy, never one another copy is in: two copies in
        // the same millisecond (a pass removing several files) get `<ms>`
        // and `<ms>-1`, and nothing overwrites a kept copy.
        let root = self.inner.state_dir.join(KEPT_DIR);
        let ms = vaultfs::now_ms();
        let mut res = std::fs::create_dir_all(&root);
        let mut dir = root.join(ms.to_string());
        let mut p = dir.join(rel);
        if res.is_ok() {
            for n in 0u32.. {
                dir = root.join(if n == 0 { ms.to_string() } else { format!("{ms}-{n}") });
                match std::fs::create_dir(&dir) {
                    Ok(()) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 10_000 => continue,
                    Err(e) => {
                        res = Err(e);
                        break;
                    }
                }
            }
            p = dir.join(rel);
            if res.is_ok() {
                res = p.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| {
                    use std::io::Write as _;
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&p)
                        .and_then(|mut f| f.write_all(content))
                });
            }
        }
        match res {
            Ok(()) => {
                warn!(
                    "settings: {rel}: {why}; a copy of the local version is kept in {}",
                    p.display()
                );
                let shown = p.display().to_string();
                self.settings_count(|r| r.kept.push(shown.clone()));
                Ok(())
            }
            // Never replace what could not be kept.
            Err(e) => Err(EngineError::Other(format!(
                "settings: {rel}: cannot keep a copy of the local version in {} ({e}); not replaced",
                dir.display()
            ))),
        }
    }

    /// Tests only: whether a settings pass is owed (the next sync runs one).
    #[doc(hidden)]
    pub fn settings_pass_owed(&self) -> bool {
        self.inner.settings_owed.load(Ordering::SeqCst)
    }

    /// Why this session may not push settings now, if it may not: a
    /// pull-only session, held pushes (an owed full fetch, a resolution
    /// after a lock), a safety stop.
    fn settings_push_held(&self) -> Result<Option<String>> {
        if !self.inner.may_write.load(Ordering::SeqCst) {
            return Ok(Some("this session is pull-only".into()));
        }
        if let Some(why) = self.pushes_held()? {
            return Ok(Some(why.to_string()));
        }
        if self
            .with_index(|ix| ix.get_meta(crate::engine::meta_keys::SAFETY_STOP))?
            .is_some()
        {
            return Ok(Some("a safety stop is in force".into()));
        }
        Ok(None)
    }

    fn settings_not_pushed(&self, path: &str, why: &str) {
        debug!("settings: {path}: not pushed ({why})");
        self.settings_count(|r| {
            r.not_pushed
                .entry(why.to_string())
                .or_default()
                .insert(path.to_string());
        });
    }

    /// A two-way session: take, then push this device's `share` changes.
    /// Errors as [`Engine::settings_if_owed`]: only a refusal is one.
    pub(crate) async fn settings_share(&self) -> Result<()> {
        if self.settings_table().is_none() {
            return Ok(());
        }
        self.inner.settings_owed.store(false, Ordering::SeqCst);
        match self.settings_pass(Giving::Share).await {
            Ok(retry) => {
                if retry {
                    self.owe_settings();
                }
                Ok(())
            }
            Err(e @ EngineError::Refused(_)) => {
                self.owe_settings();
                Err(e)
            }
            Err(e) => {
                self.owe_settings();
                warn!("settings: the pass failed ({e}); it runs again with the next sync");
                Ok(())
            }
        }
    }

    /// Whether any item can be `share` here (so `.obsidian/` is watched).
    pub(crate) fn settings_may_share(&self) -> bool {
        self.settings_table()
            .is_some_and(|t| t.default_mode() == Mode::Share || !t.share.is_empty())
    }

    /// `lsync settings publish`: this device's files replace the remote's for
    /// its `share` items, without taking first (for a remote that holds stale
    /// settings). Nothing is deleted remotely, and every other rule holds:
    /// never-synced paths, the plugin list's, open conflicts, the revision
    /// read. With `dry_run`, nothing is written and the report's `published`
    /// lists what would be.
    pub async fn settings_publish(&self, dry_run: bool) -> Result<SettingsReport> {
        if self.settings_table().is_none() {
            return Err(EngineError::Other(
                "settings sync is off for this vault (it has no settings table)".into(),
            ));
        }
        self.check_plugin_guard()?;
        if !dry_run {
            self.inner.may_write.store(true, Ordering::SeqCst);
        }
        self.connect_gate(false).await?;
        if let Some(why) = self.pushes_held()? {
            return Err(EngineError::Other(format!(
                "not publishing: {why}; a two-way sync completes it first"
            )));
        }
        *self.inner.settings_report.lock().unwrap() = SettingsReport::default();
        self.settings_pass(Giving::Publish { dry_run }).await?;
        Ok(self.settings_report())
    }

    /// Give to the remote (`share` items only). `Ok(true)`: to be tried again.
    async fn settings_give(
        &self,
        table: &SettingsTable,
        remote: &Listing,
        root: &Path,
        filters: &crate::filters::Filters,
        giving: Giving,
        shared: usize,
    ) -> Result<bool> {
        let ci = self.ids_case_insensitive();
        let publish = matches!(giving, Giving::Publish { .. });
        let dry_run = giving == Giving::Publish { dry_run: true };
        if !dry_run {
            if let Some(why) = self.settings_push_held()? {
                debug!("settings: nothing pushed: {why}");
                return Ok(false);
            }
        }
        let bases: HashMap<String, SettingsBase> = self
            .with_index(|ix| ix.settings_bases())?
            .into_iter()
            .map(|b| (b.path.clone(), b))
            .collect();
        let mut paths: BTreeSet<String> = local_settings_files(root).into_iter().collect();
        paths.extend(
            bases
                .iter()
                .filter(|(_, b)| b.content.is_some())
                .map(|(p, _)| p.clone()),
        );
        let max = self.inner.runtime.lock().unwrap().max_size_bytes;
        let mut retry = false;
        let mut plans: Vec<Plan> = Vec::new();
        // What the take step of this pass left alone, and why: such a path
        // waits for that to change, not for another pass.
        let not_taken: HashMap<String, String> = {
            let pass = self.inner.settings_pass.lock().unwrap();
            pass.skipped
                .iter()
                .flat_map(|(why, paths)| paths.iter().map(move |p| (p.clone(), why.clone())))
                .collect()
        };
        // Files here whose names differ only in case, on a database that
        // does not tell them apart (one document for both): neither is
        // pushed, once, until one goes.
        let mut by_id: HashMap<String, Vec<&String>> = HashMap::new();
        if ci {
            for path in &paths {
                by_id
                    .entry(livesync_model::hidden::hidden_doc_id(path, true))
                    .or_default()
                    .push(path);
            }
        }
        let collides = |path: &String| -> Option<String> {
            let same = by_id.get(&livesync_model::hidden::hidden_doc_id(path, true))?;
            (same.len() > 1).then(|| {
                let others: Vec<&str> = same
                    .iter()
                    .filter(|p| p.as_str() != path.as_str())
                    .map(|p| p.as_str())
                    .collect();
                format!(
                    "another file here differs only in case ({}), and the database holds one document for both",
                    others.join(", ")
                )
            })
        };
        for path in &paths {
            let Some(item) = item_of(path) else {
                // A name with a control character here: never pushed (no
                // device may write it), and said where it would have been.
                let item = livesync_model::settings::item_of_refused(path);
                if item.is_some_and(|i| table.mode_of(&i) == Mode::Share) {
                    warn!("settings: {path}: its name has a control character; not pushed");
                    self.settings_not_pushed(path, NAME_HAS_CONTROL);
                }
                continue;
            };
            if never_synced(path).is_some() || table.mode_of(&item) != Mode::Share {
                continue;
            }
            let known = remote.docs.contains_key(path) || bases.contains_key(path);
            if let Some(by) = filters.settings_exclusion(path) {
                if !known {
                    self.settings_ignored(path, &by);
                }
                continue;
            }
            if symlink_on_path(root, path) {
                self.settings_not_pushed(path, "a symlink here");
                continue;
            }
            if let Some(why) = collides(path) {
                warn!("settings: {path}: {why}; not pushed");
                self.settings_not_pushed(path, &why);
                continue;
            }
            let local = match read_local(root, path) {
                Local::File(b) => {
                    let mtime = std::fs::symlink_metadata(root.join(path))
                        .map(|m| crate::push::mtime_ms(&m))
                        .unwrap_or(0);
                    Some((b, mtime))
                }
                Local::Absent => None,
                Local::Other(why) => {
                    self.settings_not_pushed(path, &why);
                    continue;
                }
            };
            if let (Some(m), Some((b, _))) = (max, &local) {
                if b.len() as u64 > m {
                    self.settings_not_pushed(path, "over the size limit");
                    continue;
                }
            }
            let doc = remote.docs.get(path);
            let base = bases.get(path);
            let json = is_json_path(path);
            // What the server says for a path it does not list.
            let unlisted = match doc {
                Some(_) => None,
                None => match remote.unlisted.get(path) {
                    Some(u) => Some(u.clone()),
                    None => remote
                        .unreadable
                        .get(&livesync_model::hidden::hidden_doc_id(path, ci))
                        .map(|why| Unlisted::Unreadable(why.clone())),
                },
            };
            if let Some(Unlisted::Unreadable(why)) = &unlisted {
                // Neither absent nor deleted: nothing is pushed for it.
                self.settings_not_pushed(path, &format!("the server's document {why}"));
                continue;
            }
            let over_tombstone = unlisted == Some(Unlisted::Tombstone);
            let action = if publish {
                if local.is_none() {
                    continue; // publish never deletes
                }
                Give::Push
            } else {
                let state = match (doc, base) {
                    // A tombstone: as a deletion, which this device took (the
                    // base is the deletion) or never had.
                    (None, b) if over_tombstone => RemoteDoc::Deleted {
                        seen_ms: b.filter(|b| b.content.is_none()).map_or(i64::MAX, |b| b.seen_ms),
                    },
                    // Not on the server (a rebuilt database without it, a
                    // device that lost it): a file here is pushed again. Only
                    // when pushes are not held, so never while a full fetch
                    // is owed (checked above).
                    (None, _) => RemoteDoc::None,
                    (Some(d), Some(b)) if b.rev == d.rev && b.doc_id == d.id => {
                        if d.deleted && b.pushed {
                            // This device's own deletion, still the server's:
                            // a file here again (restored as it was, its
                            // mtime older than the deletion) is pushed.
                            RemoteDoc::Deleted { seen_ms: i64::MIN }
                        } else if d.deleted {
                            RemoteDoc::Deleted { seen_ms: b.seen_ms }
                        } else {
                            RemoteDoc::Live
                        }
                    }
                    // A deletion this device never took: a local file is not
                    // pushed over it (it may be what the deletion removed).
                    (Some(d), None) if d.deleted => RemoteDoc::Deleted { seen_ms: i64::MAX },
                    (Some(_), _) => {
                        // Taken first, at the next pass; unless this pass's
                        // take left it alone for a reason another pass does
                        // not change (over the size limit, a symlink, ...).
                        match not_taken.get(path) {
                            Some(why) if why == "missing-chunk" => self.settings_not_pushed(path, MISSING_CHUNK_WAY_OUT),
                            Some(why) if why == "cannot-be-decrypted" => self.settings_not_pushed(
                                path,
                                &format!(
                                    "the server's version cannot be decrypted here ({PASSPHRASE_MAY_DIFFER}); nothing is pushed over it"
                                ),
                            ),
                            Some(why) => self.settings_not_pushed(
                                path,
                                &format!("the server's version is not taken here ({})", skip_label(why)),
                            ),
                            None => {
                                retry = true;
                                self.settings_not_pushed(path, "the remote changed; taken first");
                            }
                        }
                        continue;
                    }
                };
                let base_content = match state {
                    RemoteDoc::Live => base.and_then(|b| b.content.as_deref()),
                    _ => None,
                };
                give(
                    base_content,
                    local.as_ref().map(|(b, m)| (b.as_slice(), *m)),
                    state,
                    json,
                )
            };
            if action == Give::Nothing {
                continue;
            }
            plans.push(Plan {
                path: path.clone(),
                doc: doc.cloned(),
                action,
                // `publish` replaces the server's, deletions included.
                over_tombstone: over_tombstone || publish,
                repair: false,
                local,
                remote_raw: base
                    .filter(|b| doc.is_some_and(|d| b.rev == d.rev))
                    .and_then(|b| b.remote.clone()),
            });
        }
        if plans.is_empty() {
            if !publish {
                // No deletion to hold here any more: a hold is over.
                self.judge_removals(Side::Give, 0, shared)?;
            }
            return Ok(retry);
        }

        // Publishing compares with the remote's current content (it took nothing first).
        if publish {
            let mut wanted = Vec::new();
            for p in &plans {
                if let Some(d) = p.doc.as_ref().filter(|d| !d.deleted && p.remote_raw.is_none()) {
                    let per = if d.children.is_empty() {
                        0
                    } else {
                        d.size * 4 / 3 / d.children.len() as u64 + 64
                    };
                    wanted.extend(
                        d.children
                            .iter()
                            .filter(|c| !d.eden.contains_key(*c))
                            .map(|c| (c.clone(), per)),
                    );
                }
            }
            let chunks = self.fetch_chunks(wanted).await?;
            let mut kept = Vec::new();
            for mut p in plans {
                if let Some(d) = p.doc.as_ref().filter(|d| !d.deleted) {
                    if p.remote_raw.is_none() {
                        match self.assemble(d, &chunks) {
                            Ok(b) => p.remote_raw = Some(b),
                            // A chunk missing on the server: nothing can read
                            // that version, and publishing replaces it.
                            Err(_) if unreadable_key(d, &chunks) == "missing-chunk" => p.repair = true,
                            Err(_) if unreadable_key(d, &chunks) == "cannot-be-decrypted" => {
                                self.settings_not_pushed(
                                    &p.path,
                                    &format!(
                                        "the server's version cannot be decrypted here, so publish does not replace it: {PASSPHRASE_MAY_DIFFER}"
                                    ),
                                );
                                continue;
                            }
                            Err(why) => {
                                self.settings_not_pushed(
                                    &p.path,
                                    &format!("the remote version cannot be read ({why})"),
                                );
                                continue;
                            }
                        }
                    }
                    let (l, _) = p.local.as_ref().expect("publish plans a local file");
                    if p.remote_raw
                        .as_deref()
                        .is_some_and(|r| same(l, r, is_json_path(&p.path)))
                    {
                        continue; // the same already
                    }
                } else {
                    p.remote_raw = None;
                }
                kept.push(p);
            }
            plans = kept;
        }

        // The plugin list: pushed only over a live list whose projection
        // hides nothing, never deleted remotely, and never created (or
        // revived after a deletion) by a sync: a plugin device with Hidden
        // File Sync applies it as it is, and an lsync device's list never
        // names LiveSync. Only `publish` creates it, and says what that means.
        let hides = projection_hides(table);
        plans.retain(|p| {
            if p.path != PLUGIN_LIST {
                return true;
            }
            let live = p.doc.as_ref().is_some_and(|d| !d.deleted);
            let verdict = match (&p.action, &p.local) {
                (Give::Push, Some((l, _))) if live && !p.repair => {
                    plugin_list_pushable(p.remote_raw.as_deref(), l, &hides)
                }
                (Give::Push, Some((l, _))) if publish => plugin_list_creatable(l, &hides),
                (Give::Push, Some(_)) => Err(NOT_CREATED_BY_SYNC.to_string()),
                _ => Err("the plugin list is never deleted remotely".to_string()),
            };
            match verdict {
                Ok(()) => true,
                Err(why) => {
                    self.settings_not_pushed(&p.path, &why);
                    false
                }
            }
        });

        // A deletion only for a file this device saw here while its item was
        // share: one that went missing while follow or off is a local matter.
        let seen = self.with_index(|ix| ix.settings_seen_shared())?;
        plans.retain(|p| {
            if p.action != Give::Delete || seen.contains(&p.path) {
                return true;
            }
            self.settings_not_pushed(&p.path, NOT_SEEN_SHARED);
            false
        });

        // Deletions: none when `.obsidian/` itself is gone, none when too
        // many go within the window (counted with the deletions pushed in
        // it, against the shared files), unless mass deletes are allowed for
        // this run. `publish` never deletes.
        let deletions = plans.iter().filter(|p| p.action == Give::Delete).count();
        let mut record = false;
        let why = if publish {
            None
        } else if deletions > 0 && !root.join(CONFIG_DIR).is_dir() {
            Some(format!("deletion held: {CONFIG_DIR}/ is missing here"))
        } else {
            match self.judge_removals(Side::Give, deletions, shared)? {
                Verdict::Go { record: r } => {
                    record = r;
                    None
                }
                Verdict::Held(why) => Some(format!(
                    "deletion held: {why} (allow mass deletes if this is intended: lsync sync --allow-mass-delete)"
                )),
            }
        };
        if let Some(why) = why {
            warn!("settings: {deletions} deletion(s) not pushed: {why}");
            for p in plans.iter().filter(|p| p.action == Give::Delete) {
                self.settings_not_pushed(&p.path, &why);
            }
            plans.retain(|p| p.action != Give::Delete);
        }

        let deleted_before = self.inner.settings_pass.lock().unwrap().deleted;
        let mut failed = None;
        for p in plans {
            match self.settings_push_one(p, publish, dry_run).await {
                Ok(r) => retry |= r,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        // Whatever was deleted counts into the window, even when a later
        // push failed.
        if record {
            let deleted = self.inner.settings_pass.lock().unwrap().deleted - deleted_before;
            self.record_removals(Side::Give, deleted)?;
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(retry),
        }
    }

    /// Push one planned file: against the revision read, never onto open
    /// conflicts. `Ok(true)`: to be tried again.
    async fn settings_push_one(&self, p: Plan, publish: bool, dry_run: bool) -> Result<bool> {
        let ci = self.ids_case_insensitive();
        let id = match &p.doc {
            Some(d) => d.id.clone(),
            None => livesync_model::hidden::hidden_doc_id(&p.path, ci),
        };
        let expect = p.doc.as_ref().map(|d| d.rev.clone());
        let current = match self.inner.couch.fetch_doc(&id, true).await? {
            livesync_remote::DocFetch::Found(v) => Some(v),
            // A tombstone: never revived by a file this device did not take
            // that deletion for (but by `publish`).
            livesync_remote::DocFetch::Deleted if !p.over_tombstone => {
                self.settings_not_pushed(&p.path, "deleted on the server");
                return Ok(false);
            }
            _ => None,
        };
        let current_rev = current.as_ref().and_then(|v| v["_rev"].as_str()).map(str::to_string);
        if current_rev != expect {
            self.settings_not_pushed(&p.path, "the remote changed; taken first");
            self.owe_settings();
            return Ok(true);
        }
        if current
            .as_ref()
            .and_then(|v| v.get("_conflicts"))
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty())
        {
            warn!(
                "settings: {}: the remote document has open conflicts; not pushed (resolve them on a plugin device)",
                p.path
            );
            self.settings_not_pushed(&p.path, OPEN_CONFLICTS);
            return Ok(false);
        }
        let what = match (&p.action, &current) {
            (Give::Delete, _) => "delete",
            (_, Some(v)) if !v.get("deleted").and_then(Value::as_bool).unwrap_or(false) => {
                if p.repair {
                    "repair"
                } else {
                    "replace"
                }
            }
            _ => "create",
        };
        if publish && p.path == PLUGIN_LIST && what == "create" {
            warn!("settings: {PLUGIN_LIST}: {PLUGIN_LIST_CREATED}");
        }
        if publish && p.path == PLUGIN_LIST && what == "repair" {
            warn!("settings: {PLUGIN_LIST}: {PLUGIN_LIST_REPAIRED}");
        }
        if dry_run {
            self.settings_count(|r| r.published.push((p.path.clone(), what.to_string())));
            return Ok(false);
        }
        let now = vaultfs::now_ms();
        let (doc, pushed) = match (&p.action, &p.local) {
            (Give::Push, Some((bytes, mtime))) => {
                let (split, ids) = {
                    let rt = self.inner.runtime.lock().unwrap();
                    (rt.split, rt.chunk_ids.clone())
                };
                let chunked = {
                    let (path, bytes) = (p.path.clone(), bytes.clone());
                    tokio::task::spawn_blocking(move || {
                        livesync_model::splitter::chunk_file_with(&path, &bytes, &split, &ids)
                    })
                    .await
                    .map_err(EngineError::other)?
                };
                if chunked.lossy {
                    self.settings_not_pushed(&p.path, "not valid UTF-8");
                    return Ok(false);
                }
                self.upload_chunks(&chunked.chunks, &Default::default()).await?;
                let children: Vec<String> = chunked.chunks.iter().map(|(c, _)| c.clone()).collect();
                let mut d = match &current {
                    Some(v) => hidden_update(v, &children, *mtime, chunked.size)
                        .ok_or_else(|| EngineError::Other(format!("{id}: the stored document has no hidden path")))?,
                    None => hidden_entry(&p.path, &children, *mtime, chunked.size, ci),
                };
                if let Some(r) = &current_rev {
                    d["_rev"] = json!(r);
                }
                (d, Some(bytes.clone()))
            }
            (Give::Delete, _) => {
                let Some(v) = &current else { return Ok(false) };
                let vp = v["path"]
                    .as_str()
                    .and_then(vault_path_of)
                    .unwrap_or(&p.path)
                    .to_string();
                (hidden_deletion(v, &vp, now), None)
            }
            _ => return Ok(false),
        };
        match self.inner.couch.put_doc(&doc).await? {
            livesync_remote::PutOutcome::Saved { rev } => {
                let b = SettingsBase {
                    path: p.path.clone(),
                    doc_id: id,
                    rev: rev.clone(),
                    remote: pushed.clone(),
                    content: pushed.clone(),
                    seen_ms: now,
                    pushed: true,
                };
                self.with_index(|ix| ix.set_settings_base(&b))?;
                if publish {
                    self.settings_count(|r| r.published.push((p.path.clone(), what.to_string())));
                }
                if pushed.is_some() {
                    info!("settings: {}: pushed ({rev})", p.path);
                    self.settings_count(|r| r.pushed += 1);
                } else {
                    info!("settings: {}: deletion pushed ({rev})", p.path);
                    self.settings_count(|r| r.deleted += 1);
                }
                Ok(false)
            }
            livesync_remote::PutOutcome::Conflict => {
                self.settings_not_pushed(&p.path, "the remote changed; taken first");
                self.owe_settings();
                Ok(true)
            }
        }
    }
}

/// A file the give step pushes.
struct Plan {
    path: String,
    /// The remote document as listed (`None`: none).
    doc: Option<FileDoc>,
    action: Give,
    /// The server has a tombstone for the ID and the push may revive it
    /// (this device took that deletion, and the file changed since).
    over_tombstone: bool,
    /// The local bytes and mtime (`None`: gone here).
    local: Option<(Vec<u8>, i64)>,
    /// The remote content at the listed revision, when known.
    remote_raw: Option<Vec<u8>>,
    /// `publish` replaces a version a chunk of which is missing on the
    /// server ("repair").
    repair: bool,
}

/// Regular files under `.obsidian/`, by vault path. Symlinks are not
/// followed, and `node_modules` and `.git` folders are not entered.
pub fn local_settings_files(vault: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(vault.join(CONFIG_DIR), CONFIG_DIR.to_string())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let child = format!("{rel}/{name}");
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if name != "node_modules" && name != ".git" {
                    stack.push((e.path(), child));
                }
            } else if ft.is_file() {
                out.push(child);
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineConfig;
    use livesync_remote::{Couch, RemoteConfig};

    fn engine(dir: &Path) -> Engine {
        let couch = Couch::new(&RemoteConfig {
            url: "http://127.0.0.1:9".into(),
            database: "db".into(),
            username: None,
            password: None,
        })
        .unwrap();
        let vault = dir.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        Engine::open(couch, EngineConfig::new(vault, dir.join("state/index.sqlite"))).unwrap()
    }

    #[test]
    fn a_kept_copy_never_leaves_the_kept_folder() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        for rel in [
            ".obsidian/../../../x.txt",
            "../x.txt",
            ".obsidian/a/../../../x.txt",
            "/x.txt",
        ] {
            assert!(e.keep_copy(rel, b"x", "test").is_err(), "{rel}");
        }
        assert!(!d.path().join("state").join(KEPT_DIR).exists());
        assert!(!d.path().join("x.txt").exists() && !d.path().join("state/x.txt").exists());
        e.keep_copy(".obsidian/app.json", b"a", "test").unwrap();
        assert_eq!(e.settings_report().kept.len(), 1);
    }

    #[test]
    fn kept_copies_made_at_once_never_overwrite_each_other() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        for i in 0..50 {
            e.keep_copy(".obsidian/app.json", format!("{i}").as_bytes(), "test")
                .unwrap();
        }
        let kept = e.settings_report().kept;
        let distinct: std::collections::BTreeSet<&String> = kept.iter().collect();
        assert_eq!(distinct.len(), 50, "{kept:?}");
        for (i, p) in kept.iter().enumerate() {
            assert_eq!(std::fs::read_to_string(p).unwrap(), format!("{i}"), "{p}");
        }
    }
}
