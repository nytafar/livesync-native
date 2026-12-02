//! Settings sync, the taking half: `i:` documents under `.obsidian/` applied
//! to the local files for a vault with a settings table. Nothing under
//! `.obsidian/` is ever pushed from here: every mode but `off` takes from the
//! remote as `follow` does (`share` is accepted and waits for the pushing half).
//!
//! The rules are pure functions elsewhere (`livesync_model::settings` for
//! items, modes, the never-synced list and the plugin-list projection,
//! `livesync_merge::settings` for what happens to a file); this applies them.
//!
//! A pass reads every `i:` document (`_all_docs` over the `i:` range) and
//! compares each with its base: the remote content this device last applied,
//! kept in the index. It runs after a catch-up whenever the changes feed
//! brought an `i:` document, and once per engine (so a new or changed table
//! is applied at the next sync).

use crate::engine::{held_or_stop, Engine, EngineError};
use crate::filters::IgnoreState;
use crate::index::SettingsBase;

type Result<T> = std::result::Result<T, EngineError>;
use crate::vaultfs::{self, Expect, RemoveOutcome, WriteError};
use livesync_merge::settings::{is_json_path, take, Action};
use livesync_model::doc::{classify_doc, Classified};
use livesync_model::hidden::{in_config_dir, vault_path_of, HIDDEN_PREFIX};
use livesync_model::settings::{item_of, never_synced, project_plugin_list, Item, ItemKind, Mode, SettingsTable};
use livesync_model::settings::{LIVESYNC_PLUGIN_ID, PLUGIN_LIST};
use livesync_model::FileDoc;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use tracing::{debug, info, warn};

/// Where the copies of replaced local versions go, in the state folder.
pub const KEPT_DIR: &str = "settings-kept";

/// What the settings passes of this engine did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SettingsReport {
    /// Passes run.
    pub passes: u64,
    /// Local files written (the remote's or a merge).
    pub written: u64,
    /// Local files removed after a remote deletion.
    pub removed: u64,
    /// Files whose remote version is already in place (or kept as a local
    /// override); their base moved on.
    pub taken: u64,
    /// Copies of replaced local versions, by path in the state folder.
    pub kept: Vec<String>,
    /// Files left alone, by why (`off`, `never-synced`, `symlink`, ...).
    pub skipped: BTreeMap<String, u64>,
    /// Files to try again at the next pass (a local edit raced the write,
    /// a chunk was missing, an I/O error).
    pub retry: u64,
}

/// One file the pass looks at.
/// A file's remote content (`None`: deleted), or why it could not be put together.
type Fetched = std::result::Result<Option<Vec<u8>>, String>;

struct Work {
    path: String,
    /// The remote's winning document (`None`: not listed any more).
    doc: Option<FileDoc>,
    base: Option<SettingsBase>,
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
        id == LIVESYNC_PLUGIN_ID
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

    /// What the settings passes did so far.
    pub fn settings_report(&self) -> SettingsReport {
        self.inner.settings_report.lock().unwrap().clone()
    }

    fn settings_count(&self, f: impl FnOnce(&mut SettingsReport)) {
        f(&mut self.inner.settings_report.lock().unwrap());
    }

    fn settings_skip(&self, path: &str, why: &str) {
        debug!("{path}: settings not taken ({why})");
        self.settings_count(|r| *r.skipped.entry(why.to_string()).or_default() += 1);
    }

    /// Run a settings pass when one is owed. Only a refusal (content this
    /// vault must not read) is an error; anything else is logged and the
    /// pass is owed again, so it never stops the file sync.
    pub(crate) async fn settings_if_owed(&self) -> Result<()> {
        if self.settings_table().is_none() || !self.inner.settings_owed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        match self.settings_pass().await {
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

    /// Every `i:` document under `.obsidian/`, by vault path.
    async fn list_hidden(&self) -> Result<BTreeMap<String, FileDoc>> {
        const PAGE: usize = 200;
        let end = format!("{HIDDEN_PREFIX}\u{fff0}");
        let mut out: BTreeMap<String, FileDoc> = BTreeMap::new();
        let mut start = HIDDEN_PREFIX.to_string();
        let mut first = true;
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
                    continue;
                }
                let Some(doc) = row.doc.filter(|d| !d.is_null()) else {
                    continue;
                };
                match classify_doc(&doc) {
                    Classified::File(f) => {
                        let Some(vp) = vault_path_of(&f.path).filter(|p| in_config_dir(p)) else {
                            continue;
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
                    }
                    _ => {}
                }
            }
            first = false;
            match last {
                Some(k) if n >= PAGE => start = k,
                _ => break,
            }
        }
        Ok(out)
    }

    /// One pass. `Ok(true)`: some file is to be tried again.
    async fn settings_pass(&self) -> Result<bool> {
        let Some(table) = self.settings_table().cloned() else {
            return Ok(false);
        };
        let _ops = self.inner.ops.lock().await;
        self.settings_count(|r| r.passes += 1);
        let remote = self.list_hidden().await?;
        let bases: HashMap<String, SettingsBase> = self
            .with_index(|ix| ix.settings_bases())?
            .into_iter()
            .map(|b| (b.path.clone(), b))
            .collect();
        let root = Path::new(&self.inner.vault_canon).to_path_buf();
        let filters = self.filters();
        filters.refresh();
        let max = self.inner.runtime.lock().unwrap().max_size_bytes;

        let paths: BTreeSet<&String> = remote.keys().chain(bases.keys()).collect();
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
            // syncOnlyRegEx does not apply to hidden files (upstream's isTargetFile).
            if filters.ignore_regex_hits(path) {
                self.settings_skip(path, "ignore-regex");
                continue;
            }
            if !matches!(filters.ignore_state(path), IgnoreState::Synced { .. }) {
                self.settings_skip(path, "ignore-file");
                continue;
            }
            let doc = remote.get(path).cloned();
            let base = bases.get(path).cloned();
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
        if work.is_empty() {
            return Ok(false);
        }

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
                    _ => self.assemble(d, &chunks).map(Some),
                },
            };
            ready.push((w, content));
        }
        drop(chunks);
        let this = self.clone();
        tokio::task::spawn_blocking(move || -> Result<bool> {
            let mut retry = false;
            for (w, content) in ready {
                match content {
                    Ok(remote) => retry |= this.settings_apply(&table, &root, w, remote)?,
                    Err(why) => {
                        warn!("settings: {}: not taken ({why}); tried again later", w.path);
                        this.settings_count(|r| r.retry += 1);
                        retry = true;
                    }
                }
            }
            Ok(retry)
        })
        .await
        .map_err(EngineError::other)?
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
        let remote_eff = match (&remote_raw, path == PLUGIN_LIST) {
            (Some(r), true) => match project_plugin_list(r, projection_hides(table)) {
                Some(p) => {
                    if !p.hidden.is_empty() {
                        debug!("settings: {path}: hiding {}", p.hidden.join(", "));
                    }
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
        let t = take(base_eff, local.as_deref(), remote_eff.as_deref(), json);
        let record = |applied: Option<&[u8]>| -> Result<()> {
            let Some(d) = &doc else {
                return self.with_index(|ix| ix.delete_settings_base(&path));
            };
            let b = SettingsBase {
                path: path.clone(),
                doc_id: d.id.clone(),
                rev: d.rev.clone(),
                remote: remote_raw.clone(),
                content: applied.map(<[u8]>::to_vec),
                seen_ms: vaultfs::now_ms(),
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
                        self.keep_copy(&path, l)?;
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
                        self.settings_count(|r| r.retry += 1);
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
                        self.settings_count(|r| r.written += 1);
                        record(applied)?;
                        Ok(false)
                    }
                    Err(WriteError::Diverged { .. }) => {
                        debug!("settings: {path}: changed while it was read; tried again later");
                        self.settings_count(|r| r.retry += 1);
                        Ok(true)
                    }
                    Err(e) => {
                        warn!("settings: {path}: {e}; tried again later");
                        self.settings_count(|r| r.retry += 1);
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
                if t.local_lost {
                    self.keep_copy(&path, l)?;
                }
                match vaultfs::remove_if_matches(root, &target, &vaultfs::hash_bytes(l)) {
                    Ok(RemoveOutcome::Removed | RemoveOutcome::AlreadyGone | RemoveOutcome::Trashed { .. }) => {
                        info!("settings: {path}: removed, as on the remote");
                        self.settings_count(|r| r.removed += 1);
                        record(None)?;
                        Ok(false)
                    }
                    Ok(RemoveOutcome::Raced { displaced }) => {
                        self.put_back(&path, displaced, None);
                        self.settings_count(|r| r.retry += 1);
                        Ok(true)
                    }
                    Ok(RemoveOutcome::Diverged { .. }) => {
                        self.settings_count(|r| r.retry += 1);
                        Ok(true)
                    }
                    Err(e) => {
                        warn!("settings: {path}: cannot remove it ({e}); tried again later");
                        self.settings_count(|r| r.retry += 1);
                        Ok(true)
                    }
                }
            }
        }
    }

    /// Keep a copy of a local version about to be replaced or removed, in
    /// the state folder (`settings-kept/<time>/<path>`), and say so.
    fn keep_copy(&self, rel: &str, content: &[u8]) -> Result<()> {
        let dir = self.inner.state_dir.join(KEPT_DIR).join(vaultfs::now_ms().to_string());
        let p = dir.join(rel);
        let res = p
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&p, content));
        match res {
            Ok(()) => {
                warn!(
                    "settings: {rel}: the local version held changes the remote's replaces; a copy is kept in {}",
                    p.display()
                );
                let shown = p.display().to_string();
                self.settings_count(|r| r.kept.push(shown));
                Ok(())
            }
            // Never replace what could not be kept.
            Err(e) => Err(EngineError::Other(format!(
                "settings: {rel}: cannot keep a copy of the local version in {} ({e}); not replaced",
                dir.display()
            ))),
        }
    }
}
