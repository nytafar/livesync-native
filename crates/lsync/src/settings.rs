//! `lsync settings`: settings sync (`.obsidian/`) for a vault in `lsync.toml`:
//! its table of item modes (`[vault.NAME.settings]`) and the state of each
//! item. Reads the vault folder and the index only; never the server.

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

/// The state of every item, from the vault folder and the index's bases.
pub fn item_states(vault: &Path, index: Option<&Index>, table: &SettingsTable) -> Result<Vec<ItemState>> {
    let local = local_files(vault);
    let bases: BTreeMap<String, livesync_engine::index::SettingsBase> = match index {
        Some(ix) => ix.settings_bases()?.into_iter().map(|b| (b.path.clone(), b)).collect(),
        None => BTreeMap::new(),
    };
    // Per item: file states.
    let mut items: BTreeMap<Item, Vec<&'static str>> = BTreeMap::new();
    let mut never: BTreeMap<Item, &'static str> = BTreeMap::new();
    let mut files: BTreeMap<Item, usize> = BTreeMap::new();
    let mut hidden: Vec<String> = Vec::new();
    let paths: std::collections::BTreeSet<&String> = local.keys().chain(bases.keys()).collect();
    for path in paths {
        let Some(item) = item_of(path) else { continue };
        let here = local.get(path);
        if here.is_some() {
            *files.entry(item.clone()).or_default() += 1;
        }
        if let Some(why) = never_synced(path) {
            // node_modules and .git inside an item do not make the item.
            if path.split('/').all(|s| s != "node_modules" && s != ".git") {
                never.insert(item.clone(), why);
            }
            continue;
        }
        let base = bases.get(path);
        let state = match (here, base) {
            (Some(Found::Symlink), _) => "symlink",
            _ if below_symlink(vault, path) => "symlink",
            (Some(Found::File(l)), Some(b)) => match &b.content {
                Some(c) if same(l, c, is_json_path(path)) => "in sync",
                Some(_) => "local override",
                None => "local only",
            },
            (Some(Found::File(_)), None) => "local only",
            (None, Some(b)) if b.content.is_some() => "removed here",
            (None, _) => continue,
        };
        if path == PLUGIN_LIST {
            if let Some(p) = base
                .and_then(|b| b.remote.as_deref())
                .and_then(|r| project_plugin_list(r, |id| plugin_off(table, id)))
            {
                hidden = p.hidden;
            }
        }
        items.entry(item).or_default().push(state);
    }
    for item in never.keys() {
        items.entry(item.clone()).or_default();
    }
    let mut out = Vec::new();
    for (item, states) in items {
        let mode = table.mode_of(&item);
        let state = if let Some(why) = never.get(&item) {
            format!("never synced: {why}")
        } else if mode == Mode::Off {
            "off: not read or written here".to_string()
        } else if states.contains(&"symlink") {
            "never synced: a symlink here (never replaced, never read)".to_string()
        } else {
            let mut s = ["local override", "removed here", "local only", "in sync"]
                .into_iter()
                .find(|s| states.contains(s))
                .unwrap_or("in sync")
                .to_string();
            if item.kind == ItemKind::Config
                && format!("{CONFIG_DIR}/{}", item.name) == PLUGIN_LIST
                && !hidden.is_empty()
            {
                s.push_str(&format!(
                    "; hidden here: {} (read-only on this device)",
                    hidden.join(", ")
                ));
            }
            s
        };
        out.push(ItemState {
            item: item.to_string(),
            mode: mode.as_str(),
            state,
            files: files.get(&item).copied().unwrap_or(0),
        });
    }
    Ok(out)
}

fn plugin_off(table: &SettingsTable, id: &str) -> bool {
    id == LIVESYNC_PLUGIN_ID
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
            for p in &patterns {
                if let Some(why) = livesync_model::settings::ineffective(&t, mode, p) {
                    println!("note: {why}");
                }
            }
            if new_table {
                println!("settings sync is on for vault {name}: .obsidian/ is taken from the server, item by item");
            }
            println!("[vault.{name}.settings]");
            println!("  default  {}", t.default_mode().as_str());
            for (label, l) in [("off", &t.off), ("follow", &t.follow), ("share", &t.share)] {
                if !l.is_empty() {
                    println!("  {label:<8} {}", l.join(", "));
                }
            }
            service::config_changed(ctx, &Change::Vault(name));
            Ok(0)
        }
        SettingsCmd::Ls { json } => {
            let cfg = ctx.load_accounts()?.unwrap_or_default();
            let Some(v) = cfg.vault.get(&name) else {
                bail!("no vault named {name:?} in {}", ctx.config_file.display());
            };
            let Some(t) = &v.settings else {
                println!("settings sync is off for vault {name} (turn it on with `lsync settings set follow`)");
                return Ok(0);
            };
            let index_path = v.state_path(&name, &ctx.dirs).join("index.sqlite");
            let ix = if index_path.exists() {
                Some(Index::open(&index_path)?)
            } else {
                None
            };
            let states = item_states(&v.folder_path(&ctx.dirs), ix.as_ref(), t)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&states)?);
                return Ok(0);
            }
            println!("settings of vault {name}: {} by default", t.default_mode().as_str());
            if ix.is_none() {
                println!("  (no index yet: nothing taken from the server so far)");
            }
            let w = states.iter().map(|s| s.item.len()).max().unwrap_or(4).max(4);
            for s in &states {
                println!("  {:<w$}  {:<6}  {}", s.item, s.mode, s.state);
            }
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
    if let Some((client, vault, _)) = crate::routed(sel, cfg, &ctx.dirs, "settings publish")? {
        bail!(
            "vault {vault} is run by the lsync service (socket {}); publish needs the vault to itself, so stop the service, or disable the vault (`lsync vault disable {vault}`), first",
            client.path().display()
        );
    }
    let engine = crate::engine_for(sel, cfg, &ctx.dirs, &crate::PushOpts::default())?;
    let r = crate::rt()?.block_on(engine.settings_publish(dry_run))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(0);
    }
    if dry_run {
        if r.published.is_empty() {
            println!("nothing to publish: the server has this device's share files already");
        } else {
            println!(
                "would publish {} file(s) from this device to the server:",
                r.published.len()
            );
            for (p, what) in &r.published {
                println!("  {what:<8} {p}");
            }
            println!("run `lsync settings publish` without --dry-run to write them");
        }
    } else if r.pushed == 0 {
        println!("nothing published: the server has this device's share files already");
    } else {
        println!("published {} file(s) to the server", r.pushed);
    }
    for (why, n) in &r.not_pushed {
        println!("  not published ({n}): {why}");
    }
    for (by, n) in &r.ignored {
        println!("  ignored ({n}): by {by}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let s = item_states(v, None, &table(&["plugin/git"], &["snippet/*"])).unwrap();
        let get = |i: &str| s.iter().find(|x| x.item == i).unwrap_or_else(|| panic!("{i}: {s:?}"));
        assert_eq!(get("config/app.json").state, "local only");
        assert!(get("config/workspace.json").state.starts_with("never synced"));
        assert!(get("plugin-data/obsidian-livesync").state.starts_with("never synced"));
        assert!(get("plugin/git").state.starts_with("off"));
        assert_eq!(get("plugin/git").files, 1, "node_modules is not entered");
        assert_eq!(get("snippet/a.css").state, "local only");
        assert_eq!(get("snippet/a.css").mode, "share");
        assert!(get("other/plugins").state.contains("symlink"), "{s:?}");
    }
}
