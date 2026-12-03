//! `lsync settings`: settings sync (`.obsidian/`) for a vault in `lsync.toml`:
//! its table of item modes (`[vault.NAME.settings]`) and the state of each
//! item. Reads the vault folder and the index only; never the server.
//!
//! Everything this module prints goes through [`Out`], which escapes every
//! control character in a line: the paths and names it shows come from the
//! server and the file system. Printing any other way is refused here (the
//! lints below).
#![deny(clippy::print_stdout, clippy::print_stderr)]

use crate::config::{Origin, Selected, Setup};
use crate::service::{self, Change};
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use livesync_engine::Index;
use livesync_merge::settings::{is_json_path, same};
use livesync_model::hidden::CONFIG_DIR;
use livesync_model::settings::{
    check_pattern, item_of, never_synced, project_plugin_list, Item, ItemKind, Mode, SettingsTable, LIVESYNC_PLUGIN_ID,
    PLUGIN_LIST,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// What this module prints: lines, each with its control characters
/// escaped ([`livesync_model::shown::escape_controls`]), so a path or a
/// name from the server or the file system (a newline in a file name, an
/// escape sequence) can neither forge a line nor drive the terminal. The
/// one way out of this module to stdout and stderr.
#[derive(Default)]
pub struct Out {
    text: String,
}

/// Add a formatted line to an [`Out`].
macro_rules! say {
    ($out:expr, $($arg:tt)*) => {
        $out.line(format_args!($($arg)*))
    };
}

impl Out {
    pub fn line(&mut self, args: std::fmt::Arguments<'_>) {
        let line = args.to_string();
        self.text += &livesync_model::shown::escape_controls(&line);
        self.text.push('\n');
    }

    /// JSON as it is but for a control character inside a string that
    /// serde_json leaves raw (DEL and C1), escaped as JSON does.
    pub fn json(&mut self, v: &impl Serialize) -> Result<()> {
        for c in serde_json::to_string_pretty(v)?.chars() {
            if c.is_control() && c != '\n' {
                self.text += &format!("\\u{:04x}", c as u32);
            } else {
                self.text.push(c);
            }
        }
        self.text.push('\n');
        Ok(())
    }

    /// Write it to stdout; a reader that went away (`| head`) is not an
    /// error.
    pub fn print(self) -> Result<()> {
        use std::io::Write as _;
        let mut out = std::io::stdout().lock();
        match out.write_all(self.text.as_bytes()).and_then(|()| out.flush()) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Write it to stderr.
    pub fn eprint(self) {
        use std::io::Write as _;
        let _ = std::io::stderr().lock().write_all(self.text.as_bytes());
    }
}

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// Every item under .obsidian/ (here or last taken from the server) with
    /// its mode on this device and its state
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Put items in a mode: off (never read or written here), follow (taken
    /// from the server; nothing pushed) or share (two-way). Patterns are KIND/NAME with * within the name: config/app.json,
    /// plugin/obsidian-git, plugin-data/*, theme/*, snippet/*, other/*. With
    /// no pattern, set the mode of every item no list names; a vault without
    /// a table gets one, which turns settings sync on
    Set {
        /// off, follow or share
        mode: String,
        /// Items as KIND/NAME, * matching within the name. Kinds: config (a
        /// file directly in .obsidian/: config/app.json), snippet
        /// (snippet/wide.css), theme (theme/Minimal), plugin (a plugin's
        /// files but data.json: plugin/dataview), plugin-data (its
        /// data.json: plugin-data/dataview), other (anything else, by its
        /// first folder). None: the default mode for items no list names
        patterns: Vec<String>,
    },
    /// Replace the server's settings with this device's for its share items
    /// (for a server holding stale settings): every share file here that
    /// differs from the server's is pushed, without taking first. Nothing is
    /// deleted on the server, and never-synced paths, a plugin list that
    /// hides plugins here and documents with open conflicts are left alone.
    /// Run it with --dry-run first: it lists what would be replaced
    Publish {
        /// List what would be replaced or created; write nothing
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
}

/// One item as `ls` shows it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ItemState {
    pub item: String,
    pub mode: &'static str,
    /// in sync, local override, local only, not here, off, never synced, ...
    pub state: String,
    /// Files of the item here.
    pub files: usize,
}

/// A file whose version on the server the last pass could not read.
const UNREADABLE: &str = "the server's version cannot be read";

/// What `publish` does to a version that cannot be read.
const REPAIR: &str = "the server's version cannot be read (a chunk of it is missing on the server); publishing replaces it with this device's";

/// A share file the last pass did not push: the server's document has
/// conflicting revisions.
const CONFLICTED: &str = "open conflicts on the server: nothing pushed until they are resolved (on a plugin device)";

/// What a mode does, as `settings set` says it.
fn mode_meaning(m: Mode) -> &'static str {
    match m {
        Mode::Off => "never read or written here, and nothing of it pushed",
        Mode::Follow => "taken from the server (merged with changes here); nothing pushed",
        Mode::Share => {
            "taken from the server, and what changes here is pushed: edits, new files, and deletions of files seen here while shared"
        }
    }
}

/// A file under `.obsidian/` as found locally.
enum Found {
    File(Vec<u8>),
    Symlink,
}

/// The files under `.obsidian/`, by vault path. Symlinks are listed, never
/// followed; `node_modules` and `.git` folders are not entered.
fn local_files(vault: &Path) -> BTreeMap<String, Found> {
    let mut out = BTreeMap::new();
    let root = vault.join(CONFIG_DIR);
    let mut stack = vec![(root, CONFIG_DIR.to_string())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let child = format!("{rel}/{name}");
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                out.insert(child, Found::Symlink);
            } else if ft.is_dir() {
                if name != "node_modules" && name != ".git" {
                    stack.push((e.path(), child));
                }
            } else if ft.is_file() {
                if let Ok(b) = std::fs::read(e.path()) {
                    out.insert(child, Found::File(b));
                }
            }
        }
    }
    out
}

/// Whether some segment of `rel` is a symlink inside the vault.
fn below_symlink(vault: &Path, rel: &str) -> bool {
    let mut p = vault.to_path_buf();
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

/// The state of every item, from the vault folder, the index's bases and
/// the vault's filters (what an ignore file or the ignore regex keeps out).
pub fn item_states(
    vault: &Path,
    index: Option<&Index>,
    table: &SettingsTable,
    filters: Option<&livesync_engine::filters::Filters>,
    max_size: Option<u64>,
) -> Result<Vec<ItemState>> {
    Ok(states(vault, index, table, filters, max_size)?.0)
}

/// A file's path and state.
type FileState = (String, String);

/// [`item_states`], and the state of each file as well.
fn states(
    vault: &Path,
    index: Option<&Index>,
    table: &SettingsTable,
    filters: Option<&livesync_engine::filters::Filters>,
    max_size: Option<u64>,
) -> Result<(Vec<ItemState>, Vec<FileState>)> {
    let local = local_files(vault);
    let seen_shared = match index {
        Some(ix) => ix.settings_seen_shared()?,
        None => Default::default(),
    };
    let mut per_file = Vec::new();
    // What blocks: open conflicts on the server (as the last pass that
    // gave found them: a pass that only takes does not look), and versions
    // there the last pass could not read (by why).
    let last = match index {
        Some(ix) => livesync_engine::settings::last_pass_report(ix)?,
        None => None,
    };
    let conflicted: std::collections::BTreeSet<String> = match index {
        Some(ix) => livesync_engine::settings::conflicted_paths(ix)?,
        None => Default::default(),
    };
    let unreadable: BTreeMap<String, String> = last
        .iter()
        .flat_map(|r| &r.skipped)
        .filter(|(why, _)| ["missing-chunk", "cannot-be-decrypted", "cannot-be-read"].contains(&why.as_str()))
        .flat_map(|(why, paths)| paths.iter().map(move |p| (p.clone(), why.clone())))
        .collect();
    let bases: BTreeMap<String, livesync_engine::index::SettingsBase> = match index {
        Some(ix) => ix.settings_bases()?.into_iter().map(|b| (b.path.clone(), b)).collect(),
        None => BTreeMap::new(),
    };
    // What the server listed at the last pass: live documents, and those
    // deleted with `deleted: true`.
    let listing = match index {
        Some(ix) => ix.settings_remote()?,
        None => vec![],
    };
    // Deleted with `deleted: true`, at which revision.
    let deleted_there: BTreeMap<String, String> = listing
        .iter()
        .filter(|r| r.deleted)
        .map(|r| (r.path.clone(), r.rev.clone()))
        .collect();
    let server: BTreeMap<String, livesync_engine::index::SettingsRemote> = listing
        .into_iter()
        .filter(|r| !r.deleted)
        .map(|r| (r.path.clone(), r))
        .collect();
    // Whether a pass listed the server yet (else nothing is "not on the server").
    let listed = match index {
        Some(ix) => ix.get_meta("settings_last_pass")?.is_some(),
        None => false,
    };
    // Per item: the states of its files.
    let mut items: BTreeMap<Item, Vec<String>> = BTreeMap::new();
    let mut never: BTreeMap<Item, &'static str> = BTreeMap::new();
    let mut files: BTreeMap<Item, usize> = BTreeMap::new();
    let paths: std::collections::BTreeSet<&String> = local.keys().chain(bases.keys()).chain(server.keys()).collect();
    for path in paths {
        // A name with a control character has no item of its own: shown
        // under the item its escaped name would be, as never synced.
        let Some(item) = item_of(path).or_else(|| livesync_model::settings::item_of_refused(path)) else {
            continue;
        };
        let here = local.get(path);
        if here.is_some() {
            *files.entry(item.clone()).or_default() += 1;
        }
        if let Some(why) = never_synced(path) {
            // The item is never synced only when all of it is (below):
            // one such file inside it (.DS_Store, node_modules, .git) does
            // not make the item.
            never.entry(item.clone()).or_insert(why);
            continue;
        }
        let share = table.mode_of(&item) == Mode::Share;
        let base = bases.get(path);
        let on_server = server.get(path);
        let size_here = match here {
            Some(Found::File(b)) => Some(b.len() as u64),
            _ => None,
        };
        let too_large = max_size.and_then(|m| {
            [size_here, on_server.map(|r| r.size)]
                .into_iter()
                .flatten()
                .find(|n| *n > m)
                .map(|n| (n, m))
        });
        let taken = base.is_some_and(|b| on_server.is_none_or(|r| r.rev == b.rev));
        let state: String = if let Some(by) = filters.and_then(|f| f.settings_exclusion(path)) {
            format!("ignored by {by}")
        } else if let Some((n, m)) = too_large {
            format!(
                "over the size limit ({n} bytes; max_size_mb is {} MB)",
                m / (1024 * 1024)
            )
        } else if let Some(why) = unreadable.get(path.as_str()) {
            match why.as_str() {
                "missing-chunk" if share => format!(
                    "{UNREADABLE} (a chunk of it is missing): `lsync settings publish` replaces it with this device's"
                ),
                "missing-chunk" => format!("{UNREADABLE} (a chunk of it is missing); kept as it is here"),
                "cannot-be-decrypted" => format!(
                    "{UNREADABLE} here (it cannot be decrypted: {})",
                    livesync_engine::settings::PASSPHRASE_MAY_DIFFER
                ),
                _ => format!("{UNREADABLE} here, as of the last sync"),
            }
        } else if on_server.is_some() && !taken {
            "on the server, not taken yet".into()
        } else {
            match (here, base) {
                (Some(Found::Symlink), _) => "symlink".into(),
                _ if below_symlink(vault, path) => "symlink".into(),
                // Taken once, not on the server now: kept here, never removed.
                (Some(Found::File(_)), Some(b)) if deleted_there.contains_key(path.as_str()) && b.content.is_some() => {
                    "deleted on the server, not removed here yet".into()
                }
                (Some(Found::File(_)), Some(b)) if listed && on_server.is_none() && b.content.is_some() => {
                    if share {
                        "to push: not on the server".into()
                    } else {
                        "not on the server (kept here)".into()
                    }
                }
                (Some(Found::File(l)), Some(b)) => match &b.content {
                    Some(c) if same(l, c, is_json_path(path)) => "in sync".into(),
                    Some(_) if share => "to push".into(),
                    Some(_) => "local override".into(),
                    // Deleted on the server: kept here, never pushed back
                    // unless it changes here after the deletion, or the
                    // deletion was this device's own (the file came back).
                    None if share && b.pushed && deleted_there.get(path.as_str()) == Some(&b.rev) => "to push".into(),
                    None if share
                        && std::fs::symlink_metadata(vault.join(path))
                            .is_ok_and(|m| livesync_engine::push::mtime_ms(&m) > b.seen_ms) =>
                    {
                        "to push".into()
                    }
                    None => "local only".into(),
                },
                (Some(Found::File(_)), None) if share => "to push".into(),
                (Some(Found::File(_)), None) => "local only".into(),
                (None, Some(b)) if b.content.is_some() && share && seen_shared.contains(path.as_str()) => {
                    "to delete on the server".into()
                }
                (None, Some(b)) if b.content.is_some() && share => {
                    "missing here since before it was shared (not deleted on the server)".into()
                }
                (None, Some(b)) if b.content.is_some() => "removed here".into(),
                (None, _) => continue,
            }
        };
        let mut state = state;
        if share && conflicted.contains(path.as_str()) {
            state = CONFLICTED.into();
        }
        if path == PLUGIN_LIST {
            let hidden = base
                .and_then(|b| b.remote.as_deref())
                .and_then(|r| project_plugin_list(r, |id| plugin_off(table, id)))
                .map(|p| p.hidden)
                .unwrap_or_default();
            if !hidden.is_empty() {
                if state == "to push" {
                    state = "local override".into();
                }
                state = format!(
                    "{state}; read-only here (the list hides {} plugin{}: {})",
                    hidden.len(),
                    if hidden.len() == 1 { "" } else { "s" },
                    hidden.join(", ")
                );
            }
        }
        per_file.push((path.clone(), state.clone()));
        items.entry(item).or_default().push(state);
    }
    for item in never.keys() {
        items.entry(item.clone()).or_default();
    }
    let mut out = Vec::new();
    for (item, states) in items {
        let mode = table.mode_of(&item);
        let has = |p: &str| states.iter().any(|s| s.starts_with(p));
        let state = if let Some(why) = never.get(&item).filter(|_| states.is_empty()) {
            format!("never synced: {why}")
        } else if mode == Mode::Off {
            "off: not read or written here".to_string()
        } else if has("symlink") {
            "never synced: a symlink here (never replaced, never read)".to_string()
        } else if let Some(s) = states.iter().find(|s| s.starts_with("ignored by ")) {
            s.clone()
        } else if let Some(s) = states.iter().find(|s| s.starts_with("over the size limit")) {
            s.clone()
        } else if let Some(s) = states.iter().find(|s| s.contains("read-only here")) {
            s.clone()
        } else if let Some(s) = states.iter().find(|s| s.starts_with(UNREADABLE)) {
            s.clone()
        } else {
            [
                CONFLICTED,
                "on the server, not taken yet",
                "not on the server (kept here)",
                "deleted on the server, not removed here yet",
                "to push: not on the server",
                "to push",
                "to delete on the server",
                "missing here since before it was shared (not deleted on the server)",
                "local override",
                "removed here",
                "local only",
                "in sync",
            ]
            .into_iter()
            .find(|s| has(s))
            .unwrap_or("in sync")
            .to_string()
        };
        out.push(ItemState {
            item: item.to_string(),
            mode: mode.as_str(),
            state,
            files: files.get(&item).copied().unwrap_or(0),
        });
    }
    Ok((out, per_file))
}

/// After `settings set`: forget which files were seen while shared for
/// items no longer share (a file missing from now on is a local matter
/// until a pass sees it shared), and, when items became share, say what the
/// next sync pushes.
fn after_set(ctx: &Setup, name: &str, v: &livesync_host::config::Vault, t: &SettingsTable, mode: Mode) -> Result<()> {
    let index_path = v.state_path(name, &ctx.dirs).join("index.sqlite");
    let ix = if index_path.exists() {
        Some(Index::open(&index_path)?)
    } else {
        None
    };
    if let Some(ix) = &ix {
        let unshared: Vec<String> = ix
            .settings_seen_shared()?
            .into_iter()
            .filter(|p| item_of(p).is_none_or(|i| t.mode_of(&i) != Mode::Share))
            .collect();
        ix.set_settings_seen_shared(&unshared, false)?;
    }
    if mode != Mode::Share {
        return Ok(());
    }
    let folder = v.folder_path(&ctx.dirs);
    let filters = vault_filters(v, &folder, ix.as_ref());
    let max_size = v.max_size_mb.filter(|m| *m > 0).map(|m| m * 1024 * 1024);
    let (_, files) = states(&folder, ix.as_ref(), t, filters.as_ref(), max_size)?;
    let push: Vec<&(String, String)> = files
        .iter()
        .filter(|(p, s)| {
            (s.starts_with("to push") || s == "to delete on the server")
                && item_of(p).is_some_and(|i| t.mode_of(&i) == Mode::Share)
        })
        .collect();
    let mut out = Out::default();
    if push.is_empty() {
        say!(
            out,
            "the next sync pushes nothing: the share files here match the server's"
        );
        return out.print();
    }
    say!(
        out,
        "the next sync pushes {} file(s) that differ from the server's:",
        push.len()
    );
    for (p, s) in push {
        say!(out, "  {p}  ({s})");
    }
    out.print()
}

/// How long ago `ms` (since the epoch) was, roughly.
fn age(ms: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(ms);
    let s = (now - ms).max(0) / 1000;
    match s {
        0..=89 => format!("{s} s ago"),
        90..=5399 => format!("{} min ago", s / 60),
        5400..=129_599 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

/// The vault's filters now (ignore files read from disk), with the case
/// rule the index adopted; `None` when they cannot be built.
fn vault_filters(
    v: &livesync_host::config::Vault,
    folder: &Path,
    ix: Option<&Index>,
) -> Option<livesync_engine::filters::Filters> {
    let w = v.what_syncs().ok()?;
    let case_sensitive = ix
        .and_then(|ix| ix.get_meta("adopted_tweaks").ok().flatten())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|t| t.get("handleFilenameCaseSensitive").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    livesync_engine::filters::FilterSettings {
        use_ignore_files: w.use_ignore_files,
        ignore_files: w.ignore_files,
        ignore_regex: v.ignore_regex.clone().filter(|s| !s.trim().is_empty()),
        sync_only_regex: Some(w.sync_only_regex).filter(|s| !s.trim().is_empty()),
        sync_dot_paths: w.sync_dot_paths,
    }
    .for_vault(folder, case_sensitive)
    .ok()
}

fn plugin_off(table: &SettingsTable, id: &str) -> bool {
    livesync_model::settings::name_key(id) == LIVESYNC_PLUGIN_ID
        || table.mode_of(&Item {
            kind: ItemKind::Plugin,
            name: id.to_string(),
        }) == Mode::Off
}

/// The vault in `lsync.toml` this command acts on.
fn vault_name(sel: &Selected) -> Result<&str> {
    match &sel.origin {
        Origin::Vault { .. } => Ok(&sel.name),
        Origin::Profile { .. } => {
            bail!("settings sync needs a vault in lsync.toml (`lsync vault add`); a profile file has no settings table")
        }
    }
}

pub fn run(ctx: &Setup, sel: &Selected, cfg: &crate::config::FileConfig, cmd: SettingsCmd) -> Result<u8> {
    let name = vault_name(sel)?.to_string();
    match cmd {
        SettingsCmd::Publish { dry_run, json } => publish(ctx, sel, cfg, &name, dry_run, json),
        SettingsCmd::Set { mode, patterns } => {
            let mode = Mode::parse(&mode).map_err(|e| anyhow!(e))?;
            for (i, p) in patterns.iter().enumerate() {
                check_pattern(p).map_err(|e| anyhow!("pattern {}: {e}", i + 1))?;
            }
            let mut file = crate::manage::open(ctx)?;
            let cfg = file.config(&ctx.dirs).map_err(|e| anyhow!(e))?;
            let Some(v) = cfg.vault.get(&name) else {
                bail!("no vault named {name:?} in {}", ctx.config_file.display());
            };
            let new_table = v.settings.is_none();
            let mut t = v.settings.clone().unwrap_or_default();
            if patterns.is_empty() {
                t.mode = Some(mode);
            } else {
                t.set(mode, &patterns);
            }
            let list =
                |l: &[String]| (!l.is_empty()).then(|| toml_edit::Value::Array(l.iter().map(|s| s.as_str()).collect()));
            let mut set = |key: &str, value: Option<toml_edit::Value>| {
                file.set_in("vault", &name, "settings", key, value)
                    .map_err(|e| anyhow!(e))
            };
            // An empty table still turns settings sync on: give it its mode.
            let m = t
                .mode
                .or(Some(t.default_mode()))
                .filter(|_| new_table || t.mode.is_some());
            set("mode", m.map(|m| m.as_str().into()))?;
            set("off", list(&t.off))?;
            set("follow", list(&t.follow))?;
            set("share", list(&t.share))?;
            let saved = file.save(&ctx.dirs).map_err(|e| anyhow!(e))?;
            let t = saved.vault[&name].settings.clone().unwrap_or_default();
            let mut out = Out::default();
            for p in &patterns {
                if let Some(why) = livesync_model::settings::ineffective(&t, mode, p) {
                    say!(out, "note: {why}");
                }
                if let Some(why) = livesync_model::settings::plugin_data_note(&t, mode, p) {
                    say!(out, "note: {why}");
                }
            }
            let what = if patterns.is_empty() {
                "items no list names".to_string()
            } else {
                patterns.join(", ")
            };
            if new_table {
                say!(
                    out,
                    "settings sync is on for vault {name}: .obsidian/ is synced item by item, as the table below says"
                );
            }
            say!(out, "{what}: {} ({})", mode.as_str(), mode_meaning(mode));
            say!(out, "[vault.{name}.settings]");
            say!(out, "  default  {}", t.default_mode().as_str());
            for (label, l) in [("off", &t.off), ("follow", &t.follow), ("share", &t.share)] {
                if !l.is_empty() {
                    say!(out, "  {label:<8} {}", l.join(", "));
                }
            }
            out.print()?;
            after_set(ctx, &name, &saved.vault[&name], &t, mode)?;
            service::config_changed(ctx, &Change::Vault(name));
            Ok(0)
        }
        SettingsCmd::Ls { json } => {
            let cfg = ctx.load_accounts()?.unwrap_or_default();
            let Some(v) = cfg.vault.get(&name) else {
                bail!("no vault named {name:?} in {}", ctx.config_file.display());
            };
            let Some(t) = &v.settings else {
                let mut out = Out::default();
                say!(
                    out,
                    "settings sync is off for vault {name} (turn it on with `lsync settings set follow`)"
                );
                out.print()?;
                return Ok(0);
            };
            let index_path = v.state_path(&name, &ctx.dirs).join("index.sqlite");
            let ix = if index_path.exists() {
                Some(Index::open(&index_path)?)
            } else {
                None
            };
            let folder = v.folder_path(&ctx.dirs);
            let filters = vault_filters(v, &folder, ix.as_ref());
            let max_size = v.max_size_mb.filter(|m| *m > 0).map(|m| m * 1024 * 1024);
            let states = item_states(&folder, ix.as_ref(), t, filters.as_ref(), max_size)?;
            // Written whole, and a reader that stops early (`| head`) ends
            // the listing, not the program.
            let mut out = Out::default();
            if json {
                out.json(&states)?;
            } else {
                say!(
                    out,
                    "settings of vault {name}: {} by default",
                    t.default_mode().as_str()
                );
                let seen = ix
                    .as_ref()
                    .and_then(|ix| ix.settings_remote().ok())
                    .and_then(|r| r.iter().map(|r| r.seen_ms).max());
                match (&ix, seen) {
                    (None, _) => say!(out, "  (no index yet: nothing taken from the server so far)"),
                    (Some(_), None) => say!(out, "  (the server's settings not listed yet: run a sync)"),
                    (Some(_), Some(ms)) => say!(out, "  (the server's settings as of the last sync, {})", age(ms)),
                }
                let w = states.iter().map(|s| s.item.len()).max().unwrap_or(4).max(4);
                for s in &states {
                    say!(out, "  {:<w$}  {:<6}  {}", s.item, s.mode, s.state);
                }
            }
            out.print()?;
            Ok(0)
        }
    }
}

fn publish(
    ctx: &Setup,
    sel: &Selected,
    cfg: &crate::config::FileConfig,
    name: &str,
    dry_run: bool,
    json: bool,
) -> Result<u8> {
    if sel.settings.is_none() {
        bail!("settings sync is off for vault {name} (turn it on with `lsync settings set follow`)");
    }
    if !dry_run {
        crate::two_way_allowed(sel, "settings publish")?;
    }
    let what = if dry_run {
        "settings publish --dry-run"
    } else {
        "settings publish"
    };
    let r = match crate::routed(sel, cfg, &ctx.dirs, what)? {
        // The dry run writes nothing: the service runs it on its vault.
        Some((mut client, vault, fingerprint)) if dry_run => {
            let p = serde_json::json!({
                "vault": vault,
                "fingerprint": fingerprint,
                "allow_plugin": sel.tuning.allow_plugin,
            });
            match crate::command(&mut client, livesync_host::protocol::method::SETTINGS_PREVIEW, p)? {
                Ok(r) => serde_json::from_value(r.report)?,
                Err(refusal) => {
                    let mut out = Out::default();
                    say!(out, "settings publish refused: {refusal}");
                    out.eprint();
                    return Ok(2);
                }
            }
        }
        Some((client, vault, _)) => bail!(
            "vault {vault} is run by the lsync service (socket {}); publish needs the vault to itself, so stop the service, or disable the vault (`lsync vault disable {vault}`), first (`lsync settings publish --dry-run` runs beside it)",
            client.path().display()
        ),
        None => {
            let engine = crate::engine_for(sel, cfg, &ctx.dirs, &crate::PushOpts::default())?;
            crate::rt()?.block_on(engine.settings_publish(dry_run))?
        }
    };
    let mut out = Out::default();
    if json {
        out.json(&r)?;
        out.print()?;
        return Ok(0);
    }
    for (p, what) in &r.published {
        let note = match what.as_str() {
            "create" => livesync_engine::settings::PLUGIN_LIST_CREATED,
            "repair" => livesync_engine::settings::PLUGIN_LIST_REPAIRED,
            _ => continue,
        };
        if p == PLUGIN_LIST {
            say!(out, "note: {PLUGIN_LIST}: {note}");
        }
    }
    publish_text(&mut out, &r, dry_run);
    details(&mut out, &r, "  ");
    out.print()?;
    Ok(0)
}

/// What `publish` says before the details: what it published, or would,
/// and never that there is nothing to publish while files are held back.
fn publish_text(out: &mut Out, r: &livesync_engine::settings::SettingsReport, dry_run: bool) {
    let waiting = r.waiting();
    if dry_run && !r.published.is_empty() {
        say!(
            out,
            "would publish {} file(s) from this device to the server:",
            r.published.len()
        );
        for (p, what) in &r.published {
            say!(out, "  {what:<8} {p}");
        }
        if r.published.iter().any(|(_, what)| what == "repair") {
            say!(out, "repair: {REPAIR}");
        }
        say!(out, "run `lsync settings publish` without --dry-run to write them");
        if waiting > 0 {
            say!(out, "{waiting} other file(s) would not be published (below)");
        }
        return;
    }
    let done = if dry_run { 0 } else { r.pushed };
    match (done, waiting, dry_run) {
        (0, 0, true) => say!(
            out,
            "nothing to publish: the server has this device's share files already"
        ),
        (0, 0, false) => say!(
            out,
            "nothing published: the server has this device's share files already"
        ),
        (0, n, true) => say!(out, "nothing would be published now: {n} file(s) held back (below)"),
        (0, n, false) => say!(out, "nothing published: {n} file(s) held back (below)"),
        (d, 0, _) => say!(out, "published {d} file(s) to the server"),
        (d, n, _) => say!(
            out,
            "published {d} file(s) to the server; {n} file(s) held back (below)"
        ),
    }
    let repaired: Vec<&str> = r
        .published
        .iter()
        .filter(|(_, what)| what == "repair")
        .map(|(p, _)| p.as_str())
        .collect();
    if !dry_run && !repaired.is_empty() {
        say!(out, "repaired {}: {REPAIR}", repaired.join(", "));
    }
}

/// Paths, shortened to the first few.
fn some(paths: &std::collections::BTreeSet<String>) -> String {
    const SHOWN: usize = 3;
    let mut v: Vec<&str> = paths.iter().map(String::as_str).take(SHOWN).collect();
    if paths.len() > SHOWN {
        v.push("...");
    }
    v.join(", ")
}

/// The settings part of `pull` and `sync`: one summary line, then what was
/// kept aside, hidden, ignored (and by what) or not pushed (and why).
pub fn print_report(r: &livesync_engine::settings::SettingsReport) {
    let mut out = Out::default();
    say!(out, "  settings         {}", summary(r));
    details(&mut out, r, "                   ");
    let _ = out.print();
}

fn summary(r: &livesync_engine::settings::SettingsReport) -> String {
    if r.stopped.is_some() {
        return "stopped: nothing done (see below)".into();
    }
    let mut parts = Vec::new();
    let taken = r.written.saturating_sub(r.merged);
    for (n, what) in [
        (taken, "taken"),
        (r.merged, "merged"),
        (r.removed, "removed"),
        (r.pushed, "pushed"),
        (r.deleted, "deletions pushed"),
        (r.retry.len() as u64, "to retry"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    let waiting = r.waiting();
    match (parts.is_empty(), waiting) {
        (true, 0) => "nothing to do".into(),
        (true, n) => format!("nothing changed; {n} file(s) held, skipped or not pushed (below)"),
        (false, _) => parts.join(", "),
    }
}

fn details(out: &mut Out, r: &livesync_engine::settings::SettingsReport, pad: &str) {
    if let Some(why) = &r.stopped {
        say!(out, "{pad}{why}");
    }
    for k in &r.kept {
        say!(out, "{pad}local version kept aside: {k}");
    }
    if !r.hidden.is_empty() {
        say!(
            out,
            "{pad}plugin list hides {} here ({}); the list is read-only on this device",
            r.hidden.len(),
            r.hidden.join(", ")
        );
    }
    for (by, paths) in &r.ignored {
        say!(out, "{pad}ignored by {by}: {} file(s) ({})", paths.len(), some(paths));
    }
    for (why, paths) in &r.skipped {
        let why = match why.as_str() {
            "too-large" => "over the size limit",
            "symlink" => "a symlink here",
            "never-synced" => "never synced",
            "off" => "off here",
            "not-a-file" => "not a regular file here",
            "not-a-plugin-list" => "not a list of plugin IDs",
            "unsafe-path" => "an unsafe path, or an ID that is not its path's; never taken",
            "not-on-server" => "not on the server (kept here, nothing removed)",
            "cannot-be-read" => "the server's document cannot be read here (kept as it is)",
            "missing-chunk" => {
                "a chunk of the server's version is missing there (kept as it is here; for a share item, `lsync settings publish` replaces it)"
            }
            "cannot-be-decrypted" => {
                "the server's version cannot be decrypted here (kept as it is; the passphrase here may differ from the one that wrote it)"
            }
            "removal-held-fetch" => "deleted on the server; removal held until the full fetch completes",
            "removal-held-many" => {
                "deleted on the server, too many within 10 minutes; removal held until allowed (allow mass deletes if this is intended: lsync sync --allow-mass-delete)"
            }
            other => other,
        };
        say!(out, "{pad}not taken ({why}): {} file(s) ({})", paths.len(), some(paths));
    }
    for (why, paths) in &r.not_pushed {
        say!(out, "{pad}not pushed ({why}): {}", some(paths));
    }
}

/// The settings lines of `lsync status`.
pub fn print_status(st: &livesync_engine::settings::SettingsStatus, fmt_ms: impl Fn(Option<i64>) -> String) {
    let mut out = Out::default();
    say!(
        out,
        "settings        last pass {}: {}",
        fmt_ms(st.last_pass_ms),
        summary(&st.last)
    );
    details(&mut out, &st.last, "                ");
    if let Some(c) = &st.last_change {
        say!(
            out,
            "                last change {}: {}",
            fmt_ms(st.last_change_ms),
            summary(c)
        );
    }
    if st.changed_since_obsidian {
        say!(
            out,
            "                settings changed here ({}) after Obsidian last saved its workspace ({}): reopen Obsidian to load them",
            fmt_ms(st.written_ms),
            fmt_ms(st.obsidian_saved_ms)
        );
    }
    let _ = out.print();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published(r: &livesync_engine::settings::SettingsReport, dry_run: bool) -> String {
        let mut out = Out::default();
        publish_text(&mut out, r, dry_run);
        out.text
    }

    fn table(off: &[&str], share: &[&str]) -> SettingsTable {
        SettingsTable {
            mode: None,
            off: off.iter().map(|s| s.to_string()).collect(),
            follow: vec![],
            share: share.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn states_of_local_items_without_an_index() {
        let d = tempfile::tempdir().unwrap();
        let v = d.path();
        let w = |rel: &str, s: &str| {
            let p = v.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        w(".obsidian/app.json", "{}");
        w(".obsidian/workspace.json", "{}");
        w(".obsidian/plugins/obsidian-livesync/data.json", "{}");
        w(".obsidian/plugins/git/main.js", "x");
        w(".obsidian/plugins/git/node_modules/a/b.js", "x");
        w(".obsidian/snippets/a.css", "x");
        std::os::unix::fs::symlink(v.join(".obsidian/plugins/git"), v.join(".obsidian/plugins/dev")).unwrap();
        let s = item_states(v, None, &table(&["plugin/git"], &["snippet/*"]), None, None).unwrap();
        let get = |i: &str| s.iter().find(|x| x.item == i).unwrap_or_else(|| panic!("{i}: {s:?}"));
        assert_eq!(get("config/app.json").state, "local only");
        assert!(get("config/workspace.json").state.starts_with("never synced"));
        assert!(get("plugin-data/obsidian-livesync").state.starts_with("never synced"));
        assert!(get("plugin/git").state.starts_with("off"));
        assert_eq!(get("plugin/git").files, 1, "node_modules is not entered");
        assert_eq!(get("snippet/a.css").state, "to push");
        assert_eq!(get("snippet/a.css").mode, "share");
        assert!(get("other/plugins").state.contains("symlink"), "{s:?}");
        // An item is never synced only when all of it is: one such file
        // inside it does not name the item.
        w(".obsidian/plugins/.DS_Store", "x");
        w(".obsidian/themes/T/theme.css", "t");
        w(".obsidian/themes/T/.DS_Store", "x");
        w(".obsidian/themes/Mac/.DS_Store", "x");
        let s = item_states(v, None, &table(&[], &[]), None, None).unwrap();
        let get = |i: &str| s.iter().find(|x| x.item == i).unwrap_or_else(|| panic!("{i}: {s:?}"));
        assert!(get("other/plugins").state.contains("symlink"), "{s:?}");
        assert_eq!(get("theme/T").state, "local only", "{s:?}");
        assert!(get("theme/Mac").state.starts_with("never synced: macOS"), "{s:?}");
    }

    #[test]
    fn summaries_never_say_nothing_to_do_while_files_wait() {
        use livesync_engine::settings::SettingsReport;
        let quiet = SettingsReport::default();
        assert_eq!(summary(&quiet), "nothing to do");
        let mut held = SettingsReport::default();
        held.not_pushed
            .entry("deletion held".into())
            .or_default()
            .insert(".obsidian/a.json".into());
        held.skipped
            .entry("removal-held-many".into())
            .or_default()
            .insert(".obsidian/b.json".into());
        // As asked: not waiting.
        held.skipped
            .entry("off".into())
            .or_default()
            .insert(".obsidian/c.json".into());
        assert_eq!(
            summary(&held),
            "nothing changed; 2 file(s) held, skipped or not pushed (below)"
        );
        let stopped = SettingsReport {
            stopped: Some("x".into()),
            ..Default::default()
        };
        assert!(summary(&stopped).starts_with("stopped"));

        // Publish, in both runs.
        assert!(published(&quiet, true).starts_with("nothing to publish"));
        assert!(published(&quiet, false).starts_with("nothing published: the server has"));
        assert_eq!(
            published(&held, true),
            "nothing would be published now: 2 file(s) held back (below)\n"
        );
        assert_eq!(
            published(&held, false),
            "nothing published: 2 file(s) held back (below)\n"
        );
        let mut some = held.clone();
        some.published.push((".obsidian/d.json".into(), "replace".into()));
        assert!(published(&some, true).ends_with("2 other file(s) would not be published (below)\n"));
        some.pushed = 1;
        assert_eq!(
            published(&some, false),
            "published 1 file(s) to the server; 2 file(s) held back (below)\n"
        );
    }

    #[test]
    fn states_against_the_bases_and_the_filters() {
        use livesync_engine::index::SettingsBase;
        let d = tempfile::tempdir().unwrap();
        let v = d.path().join("vault");
        let w = |rel: &str, s: &str| {
            let p = v.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        let ix = Index::open(&d.path().join("index.sqlite")).unwrap();
        let base = |path: &str, content: &str| {
            ix.set_settings_base(&SettingsBase {
                path: path.into(),
                doc_id: format!("i:{path}"),
                rev: "1-a".into(),
                remote: Some(content.as_bytes().to_vec()),
                content: Some(content.as_bytes().to_vec()),
                seen_ms: 1,
                pushed: false,
            })
            .unwrap();
        };
        // Same value, another layout: in sync. Changed: an override (follow) or to push (share).
        w(".obsidian/app.json", "{\n  \"a\": 1\n}");
        base(".obsidian/app.json", r#"{"a":1}"#);
        w(".obsidian/hotkeys.json", r#"{"k":2}"#);
        base(".obsidian/hotkeys.json", r#"{"k":1}"#);
        w(".obsidian/appearance.json", r#"{"x":2}"#);
        base(".obsidian/appearance.json", r#"{"x":1}"#);
        base(".obsidian/snippets/gone.css", "g");
        // Seen here while shared: missing now, a deletion to push. Never
        // seen shared: a local matter.
        ix.set_settings_seen_shared(&[".obsidian/snippets/gone.css".into()], true)
            .unwrap();
        base(".obsidian/snippets/unseen.css", "u");
        // The remote list names a plugin that is off here: read-only.
        w(".obsidian/community-plugins.json", r#"["dataview","calendar"]"#);
        base(".obsidian/community-plugins.json", r#"["dataview","git"]"#);
        // Taken once, not on the server now (a rebuilt database), and one
        // deleted there that is still here.
        w(".obsidian/snippets/lost.css", "l");
        base(".obsidian/snippets/lost.css", "l");
        w(".obsidian/graph.json", "{}");
        base(".obsidian/graph.json", "{}");
        w(".obsidian/types.json", "{}");
        base(".obsidian/types.json", "{}");
        // Deleted on the server by this device, then back here as it was
        // (its mtime before the deletion): to push. The same file after
        // another device's deletion stays local.
        for (rel, pushed) in [
            (".obsidian/snippets/back.css", true),
            (".obsidian/snippets/theirs.css", false),
        ] {
            w(rel, "b");
            ix.set_settings_base(&SettingsBase {
                path: rel.into(),
                doc_id: format!("i:{rel}"),
                rev: "2-f".into(),
                remote: None,
                content: None,
                seen_ms: i64::MAX,
                pushed,
            })
            .unwrap();
        }
        // The last pass that gave found open conflicts on hotkeys.json's
        // document; the last pass only took (it does not look).
        ix.set_meta("settings_conflicted", r#"[".obsidian/hotkeys.json"]"#)
            .unwrap();
        ix.set_meta("settings_last_pass", r#"{"at_ms":1,"report":{"passes":1}}"#)
            .unwrap();
        // Kept out by the vault's .gitignore.
        w(".gitignore", "themes/\n.obsidian/themes/\n");
        w(".obsidian/themes/Minimal/theme.css", "t");
        let f = livesync_engine::filters::FilterSettings {
            use_ignore_files: true,
            ignore_files: vec![".gitignore".into()],
            ignore_regex: None,
            sync_only_regex: None,
            sync_dot_paths: vec![],
        }
        .for_vault(&v, false)
        .unwrap();
        let t = SettingsTable {
            mode: None,
            off: vec!["plugin/git".into()],
            follow: vec![],
            share: vec![
                "config/hotkeys.json".into(),
                "snippet/*".into(),
                "config/community-plugins.json".into(),
            ],
        };
        // What the server listed: one taken, one this device never took,
        // one too large, one off.
        let seen = |path: &str, rev: &str, size: u64| livesync_engine::index::SettingsRemote {
            path: path.into(),
            doc_id: format!("i:{path}"),
            rev: rev.into(),
            size,
            deleted: false,
            seen_ms: 1,
        };
        ix.set_settings_remote(&[
            seen(".obsidian/app.json", "1-a", 7),
            seen(".obsidian/hotkeys.json", "1-a", 7),
            seen(".obsidian/appearance.json", "1-a", 7),
            seen(".obsidian/community-plugins.json", "1-a", 7),
            seen(".obsidian/snippets/new.css", "1-b", 5),
            seen(".obsidian/snippets/huge.css", "1-c", 50 << 20),
            seen(".obsidian/plugins/git/main.js", "1-d", 5),
            livesync_engine::index::SettingsRemote {
                deleted: true,
                ..seen(".obsidian/types.json", "2-e", 0)
            },
            livesync_engine::index::SettingsRemote {
                deleted: true,
                ..seen(".obsidian/snippets/back.css", "2-f", 0)
            },
            livesync_engine::index::SettingsRemote {
                deleted: true,
                ..seen(".obsidian/snippets/theirs.css", "2-f", 0)
            },
        ])
        .unwrap();
        let s = item_states(&v, Some(&ix), &t, Some(&f), Some(10 << 20)).unwrap();
        let get = |i: &str| {
            s.iter()
                .find(|x| x.item == i)
                .unwrap_or_else(|| panic!("{i}: {s:?}"))
                .state
                .clone()
        };
        assert_eq!(get("config/app.json"), "in sync");
        assert_eq!(get("config/hotkeys.json"), CONFLICTED);
        assert_eq!(get("config/appearance.json"), "local override");
        assert_eq!(get("snippet/gone.css"), "to delete on the server");
        assert_eq!(
            get("snippet/unseen.css"),
            "missing here since before it was shared (not deleted on the server)"
        );
        let l = get("config/community-plugins.json");
        assert!(
            l.starts_with("local override; read-only here (the list hides 1 plugin: git)"),
            "{l}"
        );
        assert_eq!(get("snippet/new.css"), "on the server, not taken yet");
        assert_eq!(get("snippet/lost.css"), "to push: not on the server");
        assert_eq!(get("config/graph.json"), "not on the server (kept here)");
        assert_eq!(get("config/types.json"), "deleted on the server, not removed here yet");
        assert_eq!(get("snippet/back.css"), "to push");
        assert_eq!(get("snippet/theirs.css"), "local only");
        assert!(get("snippet/huge.css").starts_with("over the size limit (52428800 bytes; max_size_mb is 10 MB)"));
        assert!(get("plugin/git").starts_with("off"));
        let th = get("theme/Minimal");
        assert!(th.starts_with("ignored by .gitignore:2:.obsidian/themes/"), "{th}");
    }
}
