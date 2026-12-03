//! Settings sync (`.obsidian/`): which item a file belongs to, the mode a
//! vault's settings table gives an item, the paths that never sync, and the
//! projection of `community-plugins.json`. Pure rules; the engine applies them.
//!
//! The item names follow upstream's Customisation Sync categories.

use serde::{Deserialize, Serialize};

use crate::hidden::{in_config_dir, unsafe_path, CONFIG_DIR};
use crate::path::js_to_lower_case;

/// What kind of thing in `.obsidian/` an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemKind {
    /// A file directly in `.obsidian/`.
    Config,
    /// `.obsidian/snippets/<file>`.
    Snippet,
    /// `.obsidian/themes/<name>/**`.
    Theme,
    /// `.obsidian/plugins/<id>/**` except `data.json`.
    Plugin,
    /// `.obsidian/plugins/<id>/data.json`.
    PluginData,
    /// Anything else, by its first path segment.
    Other,
}

impl ItemKind {
    pub const ALL: [ItemKind; 6] = [
        ItemKind::Config,
        ItemKind::Snippet,
        ItemKind::Theme,
        ItemKind::Plugin,
        ItemKind::PluginData,
        ItemKind::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::Config => "config",
            ItemKind::Snippet => "snippet",
            ItemKind::Theme => "theme",
            ItemKind::Plugin => "plugin",
            ItemKind::PluginData => "plugin-data",
            ItemKind::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<ItemKind> {
        ItemKind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// One item: a kind and a name (`plugin/dataview`, `config/app.json`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Item {
    pub kind: ItemKind,
    pub name: String,
}

impl std::fmt::Display for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.kind.as_str(), self.name)
    }
}

/// The item a vault path under `.obsidian/` belongs to; `None` for any other
/// path (and for `.obsidian` itself), and for a path that is not safe to
/// join under the vault ([`unsafe_path`]: `..`, `.`, empty segments, control characters,
/// backslash), so no caller can act on one.
pub fn item_of(vault_path: &str) -> Option<Item> {
    if !in_config_dir(vault_path) {
        return None;
    }
    let rest = vault_path.strip_prefix(CONFIG_DIR)?.strip_prefix('/')?;
    let segs: Vec<&str> = rest.split('/').collect();
    // The folder names are compared as a case-insensitive file system
    // would take them (`Plugins/` is `plugins/` on macOS).
    let keys: Vec<String> = segs.iter().map(|s| name_key(s)).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let item = |kind, name: &str| {
        Some(Item {
            kind,
            name: name.to_string(),
        })
    };
    match (keys.as_slice(), segs.as_slice()) {
        ([_], [file]) => item(ItemKind::Config, file),
        (["snippets", _], [_, file]) => item(ItemKind::Snippet, file),
        // A theme is its folder; a file directly in `themes/` (as old
        // Obsidian versions kept them) is a theme of its own name.
        (["themes", _, ..], [_, name, ..]) => item(ItemKind::Theme, name),
        (["plugins", _, "data.json"], [_, id, _]) => item(ItemKind::PluginData, id),
        (["plugins", _, _, ..], [_, id, _, ..]) => item(ItemKind::Plugin, id),
        (_, [first, ..]) => item(ItemKind::Other, first),
        (_, []) => None,
    }
}

/// The item a path under `.obsidian/` would belong to but for a control
/// character in its name ([`item_of`] gives none: no device may write such
/// a name), with the name shown escaped
/// ([`crate::shown::escape_controls`]): for telling the user about the
/// file, and for the mode its item has here. `None` for any other path.
pub fn item_of_refused(vault_path: &str) -> Option<Item> {
    if !vault_path.chars().any(char::is_control) {
        return None;
    }
    let stand_in: String = vault_path
        .chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect();
    let mut item = item_of(&stand_in)?;
    // The name is a segment of the path, the same in both but for the
    // stand-ins.
    let i = stand_in.split('/').position(|s| s == item.name)?;
    item.name = crate::shown::escape_controls(vault_path.split('/').nth(i)?).into_owned();
    Some(item)
}

/// The key settings sync compares names by: compatibility-decomposed,
/// without default-ignorable code points, every dash (Unicode category Pd:
/// the hyphen U+2010, the en dash, ...) as `-`, lower-cased as JavaScript
/// does (the lower-casing the model uses for IDs), and recomposed. Wider than
/// any file system's folding (APFS and HFS+ fold case and canonical
/// equivalents, HFS+ also skips ignorable code points), so a name that a
/// file system takes for a never-synced one, or for an item a pattern names,
/// is caught: `Workspace.json`, `worK\u{212a}space.json` (Kelvin sign),
/// fullwidth letters, `obſidian-livesync` (long s), a zero-width joiner.
pub fn name_key(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let stripped: String = s
        .nfkd()
        .filter(|c| !is_ignorable(*c))
        .map(|c| if is_dash(c) { '-' } else { c })
        .collect();
    js_to_lower_case(&stripped).nfkc().collect()
}

/// Unicode's dash punctuation (General_Category Pd, Unicode 16.0), which a
/// name can hold in place of `-` and look the same: `obsidian‐livesync`
/// with U+2010 is the LiveSync plugin's folder to anyone reading it.
fn is_dash(c: char) -> bool {
    matches!(
        c,
        '\u{002D}' | '\u{058A}' | '\u{05BE}' | '\u{1400}' | '\u{1806}' | '\u{2010}'
            ..='\u{2015}'
                | '\u{2E17}'
                | '\u{2E1A}'
                | '\u{2E3A}'
                | '\u{2E3B}'
                | '\u{2E40}'
                | '\u{2E5D}'
                | '\u{301C}'
                | '\u{3030}'
                | '\u{30A0}'
                | '\u{FE31}'
                | '\u{FE32}'
                | '\u{FE58}'
                | '\u{FE63}'
                | '\u{FF0D}'
                | '\u{10D6E}'
                | '\u{10EAD}'
    )
}

/// Unicode's default-ignorable code points (DerivedCoreProperties), which
/// some file systems skip when they compare names.
fn is_ignorable(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}'
        | '\u{FFF0}'..='\u{FFF8}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
        | '\u{E0000}'..='\u{E0FFF}')
}

/// The plugin that must never sync: its folder holds the credentials, and an
/// lsync device must not run it.
pub const LIVESYNC_PLUGIN_ID: &str = "obsidian-livesync";

/// The enabled plugins, one list for every device: projected (see
/// [`project_plugin_list`]).
pub const PLUGIN_LIST: &str = ".obsidian/community-plugins.json";

/// Why a path never syncs, whatever the table says; `None` when it may.
/// Symlinks are the engine's to find (a local property, not the path's).
pub fn never_synced(vault_path: &str) -> Option<&'static str> {
    if unsafe_path(vault_path).is_some() {
        return Some("an unsafe path (an empty, . or .. segment, a control character or a backslash)");
    }
    // At any depth, compared by `name_key`: a folder moved or nested inside
    // `.obsidian/` (`obsidian.away/plugins/obsidian-livesync/`) still holds
    // the credentials, and a case-insensitive file system takes
    // `Workspace.json` for the real file.
    let keys: Vec<String> = vault_path.split('/').map(name_key).collect();
    if keys.iter().any(|k| k == "node_modules" || k == ".git") {
        return Some("a node_modules or .git folder");
    }
    if keys.iter().any(|k| k == LIVESYNC_PLUGIN_ID) {
        return Some("the LiveSync plugin (its settings hold credentials)");
    }
    match keys.last().map(String::as_str) {
        Some(".ds_store") => Some("macOS's folder metadata (.DS_Store)"),
        Some("workspace.json" | "workspace-mobile.json") => Some("the workspace layout of this device"),
        _ => None,
    }
}

/// An item's mode on a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Never read, written or pushed here.
    Off,
    /// Taken from the remote; nothing from this device is pushed.
    Follow,
    /// Two-way.
    Share,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Follow => "follow",
            Mode::Share => "share",
        }
    }

    pub fn parse(s: &str) -> Result<Mode, String> {
        match s {
            "off" => Ok(Mode::Off),
            "follow" => Ok(Mode::Follow),
            "share" => Ok(Mode::Share),
            other => Err(format!("unknown mode {other:?} (use off, follow or share)")),
        }
    }
}

/// `[vault.<name>.settings]`: the default mode and the item patterns of each
/// mode. Kept in the device's own config, never on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsTable {
    /// The mode of items no list names (default `follow`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub share: Vec<String>,
}

/// Check one item pattern: `<kind>/<name>`, where the kind is one of the
/// item kinds and `*` in the name matches within a name. The error says
/// what is wrong, not what the pattern holds.
pub fn check_pattern(p: &str) -> Result<(), String> {
    let Some((kind, name)) = p.split_once('/') else {
        return Err(
            "an item pattern is <kind>/<name> (kinds: config, snippet, theme, plugin, plugin-data, other)".into(),
        );
    };
    if ItemKind::parse(kind).is_none() {
        return Err("unknown item kind (use config, snippet, theme, plugin, plugin-data or other)".into());
    }
    if name.is_empty() || name.contains('/') {
        return Err("an item pattern names one item: <kind>/<name>, the name without '/'".into());
    }
    Ok(())
}

/// Whether `pattern` (checked) names `item`. `*` matches any run of
/// characters within the name (never the kind). Names are compared by
/// [`name_key`], so without case on every platform: `off = ["plugin/Git"]`
/// covers `plugins/git/`, which a case-insensitive file system holds as one.
pub fn pattern_matches(pattern: &str, item: &Item) -> bool {
    let Some((kind, name)) = pattern.split_once('/') else {
        return false;
    };
    ItemKind::parse(kind) == Some(item.kind) && glob(name_key(name).as_bytes(), name_key(&item.name).as_bytes())
}

fn glob(p: &[u8], s: &[u8]) -> bool {
    // Iterative `*` matching with backtracking to the last star.
    let (mut pi, mut si) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == b'*')
}

impl SettingsTable {
    /// The mode of items no list names.
    pub fn default_mode(&self) -> Mode {
        self.mode.unwrap_or(Mode::Follow)
    }

    /// Every pattern, checked; errors say which list and entry.
    pub fn check(&self) -> Result<(), String> {
        for (list, mode) in self.lists() {
            for (i, p) in list.iter().enumerate() {
                check_pattern(p).map_err(|e| format!("settings: entry {} of {}: {e}", i + 1, mode.as_str()))?;
            }
        }
        Ok(())
    }

    fn lists(&self) -> [(&Vec<String>, Mode); 3] {
        [
            (&self.off, Mode::Off),
            (&self.follow, Mode::Follow),
            (&self.share, Mode::Share),
        ]
    }

    /// An item's mode: the most restrictive of the lists that name it (off,
    /// then follow, then share), else the default mode.
    pub fn mode_of(&self, item: &Item) -> Mode {
        self.lists()
            .into_iter()
            .find(|(list, _)| list.iter().any(|p| pattern_matches(p, item)))
            .map_or(self.default_mode(), |(_, m)| m)
    }

    /// Put `patterns` in `mode`'s list and take them out of the others.
    pub fn set(&mut self, mode: Mode, patterns: &[String]) {
        for p in patterns {
            for list in [&mut self.off, &mut self.follow, &mut self.share] {
                list.retain(|x| x != p);
            }
            let list = match mode {
                Mode::Off => &mut self.off,
                Mode::Follow => &mut self.follow,
                Mode::Share => &mut self.share,
            };
            list.push(p.clone());
        }
    }
}

/// The remote plugin list as a device sees it: without
/// [`LIVESYNC_PLUGIN_ID`] and without the plugins `hide` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Projection {
    /// The file to take: the remote's bytes when nothing is hidden, else the
    /// list without the hidden entries, written as Obsidian writes it.
    pub bytes: Vec<u8>,
    /// The entries left out, in the remote's order.
    pub hidden: Vec<String>,
}

/// Project a `community-plugins.json`. `None` when it is not a JSON array of
/// strings (the file is then not taken at all).
pub fn project_plugin_list(remote: &[u8], hide: impl Fn(&str) -> bool) -> Option<Projection> {
    let v: serde_json::Value = serde_json::from_slice(remote).ok()?;
    let list = v.as_array()?;
    let mut keep = Vec::with_capacity(list.len());
    let mut hidden = Vec::new();
    for e in list {
        let id = e.as_str()?;
        if name_key(id) == LIVESYNC_PLUGIN_ID || hide(id) {
            hidden.push(id.to_string());
        } else {
            keep.push(id.to_string());
        }
    }
    let bytes = if hidden.is_empty() {
        remote.to_vec()
    } else {
        // Two-space indent, no trailing newline: as Obsidian writes it.
        serde_json::to_vec_pretty(&keep).expect("a list of strings serialises")
    };
    Some(Projection { bytes, hidden })
}

/// Whether this device may push its `community-plugins.json` over the
/// server's live list `remote` (`Ok`), or why the file is read-only here.
/// Pushed only when the projection of the remote list hides nothing, so the
/// local list is the whole truth and no entry can be dropped elsewhere; and
/// only a list of plugin IDs that names nothing hidden here (LiveSync, or a
/// plugin `off` on this device), whatever the local file holds. `None` (the
/// server has no list, or deleted it): never, since a sync never creates
/// the list (see [`plugin_list_creatable`]).
pub fn plugin_list_pushable(remote: Option<&[u8]>, local: &[u8], hide: impl Fn(&str) -> bool) -> Result<(), String> {
    let hides = |id: &str| name_key(id) == LIVESYNC_PLUGIN_ID || hide(id);
    let Some(r) = remote else {
        return Err("the server has no plugin list: a sync never creates one".into());
    };
    let p = project_plugin_list(r, hides).ok_or("the remote list is not a list of plugin IDs")?;
    if !p.hidden.is_empty() {
        return Err(format!(
            "read-only here: the list hides {} plugin{} ({})",
            p.hidden.len(),
            if p.hidden.len() == 1 { "" } else { "s" },
            p.hidden.join(", ")
        ));
    }
    plugin_list_creatable(local, hide)
}

/// Whether `lsync settings publish` may create `community-plugins.json`
/// from this device's list: a list of plugin IDs that names nothing hidden
/// here. Only `publish` creates the list, and it says what that means for
/// plugin devices.
pub fn plugin_list_creatable(local: &[u8], hide: impl Fn(&str) -> bool) -> Result<(), String> {
    let hides = |id: &str| name_key(id) == LIVESYNC_PLUGIN_ID || hide(id);
    let l = project_plugin_list(local, hides).ok_or("the local list is not a list of plugin IDs")?;
    if !l.hidden.is_empty() {
        return Err(format!("read-only here: the local list names {}", l.hidden.join(", ")));
    }
    Ok(())
}

/// After `settings set off plugin/<id>`: a note when the plugin's data
/// (`plugin-data/<id>`, its `data.json`) is a separate item that is not off
/// in `table` (the table as saved), so it still syncs.
pub fn plugin_data_note(table: &SettingsTable, mode: Mode, pattern: &str) -> Option<String> {
    let (kind, name) = pattern.split_once('/')?;
    if mode != Mode::Off || ItemKind::parse(kind)? != ItemKind::Plugin {
        return None;
    }
    let data = format!("{}/{name}", ItemKind::PluginData.as_str());
    let off = if name.contains('*') {
        table
            .off
            .iter()
            .any(|p| name_key(p) == name_key(&data) || name_key(p) == "plugin-data/*")
    } else {
        table.mode_of(&Item {
            kind: ItemKind::PluginData,
            name: name.to_string(),
        }) == Mode::Off
    };
    (!off).then(|| {
        format!(
            "{pattern} is off, but the plugin's data.json is a separate item ({data}) and still syncs; to turn it off as well: lsync settings set off {data}"
        )
    })
}

/// Why setting `pattern` to `mode` cannot take effect, if it cannot: the
/// item is never synced, or a more restrictive list still matches it
/// (`follow theme/X` under `off theme/*`).
pub fn ineffective(table: &SettingsTable, mode: Mode, pattern: &str) -> Option<String> {
    let (kind, name) = pattern.split_once('/')?;
    let kind = ItemKind::parse(kind)?;
    if !name.contains('*') {
        let path = match kind {
            ItemKind::Config => format!("{CONFIG_DIR}/{name}"),
            ItemKind::Snippet => format!("{CONFIG_DIR}/snippets/{name}"),
            ItemKind::Theme => format!("{CONFIG_DIR}/themes/{name}/theme.css"),
            ItemKind::Plugin => format!("{CONFIG_DIR}/plugins/{name}/main.js"),
            ItemKind::PluginData => format!("{CONFIG_DIR}/plugins/{name}/data.json"),
            ItemKind::Other => format!("{CONFIG_DIR}/{name}/file"),
        };
        if let Some(why) = never_synced(&path) {
            return Some(format!("{pattern} is never synced: {why}"));
        }
    }
    let stricter: Vec<(&str, &Vec<String>)> = match mode {
        Mode::Off => vec![],
        Mode::Follow => vec![("off", &table.off)],
        Mode::Share => vec![("off", &table.off), ("follow", &table.follow)],
    };
    for (list, patterns) in stricter {
        for p in patterns {
            let covers = match p.split_once('/') {
                Some((k, n)) => {
                    k == kind.as_str()
                        && (n == "*"
                            || p == pattern
                            || (!name.contains('*')
                                && pattern_matches(
                                    p,
                                    &Item {
                                        kind,
                                        name: name.to_string(),
                                    },
                                )))
                }
                None => false,
            };
            if covers {
                return Some(format!(
                    "{pattern} stays {list}: the {list} list's {p:?} still matches it (the most restrictive mode wins)"
                ));
            }
        }
    }
    None
}

/// The plugin list after a pass: `result` without the IDs the projection
/// hid from the remote list (`hidden`), so a local list never keeps
/// enabling what is hidden here, on first contact as well. An ID only the
/// local list has (the remote list does not hold it) is a local matter and
/// stays. With `keep_livesync` (a vault that allows the plugin), an
/// `obsidian-livesync` entry is left as it is. `None`: nothing to remove,
/// or not a list of plugin IDs.
pub fn without_hidden(result: &[u8], hidden: &[String], keep_livesync: bool) -> Option<Vec<u8>> {
    let v: serde_json::Value = serde_json::from_slice(result).ok()?;
    let list = v.as_array()?;
    let mut keep = Vec::with_capacity(list.len());
    let mut removed = false;
    for e in list {
        let id = e.as_str()?;
        let key = name_key(id);
        let hide = hidden.iter().any(|h| name_key(h) == key) && !(keep_livesync && key == LIVESYNC_PLUGIN_ID);
        if hide {
            removed = true;
        } else {
            keep.push(id.to_string());
        }
    }
    removed.then(|| serde_json::to_vec_pretty(&keep).expect("a list of strings serialises"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(s: &str) -> String {
        item_of(s).map(|i| i.to_string()).unwrap_or_else(|| "-".into())
    }

    #[test]
    fn items_of_paths() {
        assert_eq!(it(".obsidian/app.json"), "config/app.json");
        assert_eq!(it(".obsidian/hotkeys.json"), "config/hotkeys.json");
        assert_eq!(it(".obsidian/snippets/wide.css"), "snippet/wide.css");
        assert_eq!(it(".obsidian/snippets/deep/x.css"), "other/snippets");
        assert_eq!(it(".obsidian/themes/Minimal/theme.css"), "theme/Minimal");
        assert_eq!(it(".obsidian/themes/Minimal/sub/a.png"), "theme/Minimal");
        assert_eq!(it(".obsidian/themes/Old.css"), "theme/Old.css");
        assert_eq!(it(".obsidian/plugins/dataview/main.js"), "plugin/dataview");
        assert_eq!(it(".obsidian/plugins/dataview/manifest.json"), "plugin/dataview");
        assert_eq!(it(".obsidian/plugins/dataview/data.json"), "plugin-data/dataview");
        assert_eq!(it(".obsidian/plugins/dataview/sub/data.json"), "plugin/dataview");
        assert_eq!(it(".obsidian/plugins/stray.json"), "other/plugins");
        assert_eq!(it(".obsidian/icons/x/y.svg"), "other/icons");
        assert_eq!(it(".obsidian"), "-");
        assert_eq!(it(".obsidian/"), "-");
        assert_eq!(it(".obsidian//a"), "-");
        assert_eq!(it("notes/.obsidian/app.json"), "-");
        assert_eq!(it(".Obsidian/app.json"), "-");
        // Paths that would leave the item, or the vault: no item at all.
        for p in [
            ".obsidian/../escaped.txt",
            ".obsidian/plugins/x/../obsidian-livesync/data.json",
            ".obsidian/./app.json",
            ".obsidian/themes/..",
            ".obsidian/snippets/a\\..\\b.css",
            ".obsidian/a\0.json",
        ] {
            assert_eq!(it(p), "-", "{p:?}");
            assert!(never_synced(p).is_some(), "{p:?}");
        }
        assert_eq!(it(".obsidian/plugins/x/.hotreload"), "plugin/x");
        assert_eq!(it(".obsidian/.github/a.yml"), "other/.github");
        assert_eq!(never_synced(".obsidian/plugins/x/.hotreload"), None);
        assert_eq!(never_synced(".obsidian"), None, "the folder itself is entered");
    }

    #[test]
    fn never_synced_paths() {
        assert!(never_synced(".obsidian/plugins/obsidian-livesync/data.json").is_some());
        assert!(never_synced(".obsidian/plugins/obsidian-livesync/main.js").is_some());
        assert!(never_synced(".obsidian/workspace.json").is_some());
        assert!(never_synced(".obsidian/workspace-mobile.json").is_some());
        assert!(never_synced(".obsidian/plugins/x/node_modules/a/b.js").is_some());
        assert!(never_synced(".obsidian/plugins/x/.git/config").is_some());
        assert!(never_synced(".obsidian/plugins/x/main.js").is_none());
        assert!(never_synced(".obsidian/workspaces.json").is_none());
        assert!(never_synced(".obsidian/plugins/obsidian-livesync-x/main.js").is_none());
        // Without case, and through what a file system folds or skips.
        for p in [
            ".obsidian/Workspace.json",
            ".obsidian/WORKSPACE-MOBILE.JSON",
            ".obsidian/wor\u{212a}space.json",
            ".obsidian/\u{ff57}orkspace.json",
            ".obsidian/work\u{200d}space.json",
            ".obsidian/plugins/Obsidian-LiveSync/data.json",
            ".obsidian/Plugins/obsidian-livesync/data.json",
            ".obsidian/plugins/ob\u{17f}idian-livesync/data.json",
            ".obsidian/plugins/x/Node_Modules/a.js",
            ".obsidian/plugins/x/.GIT/config",
            ".obsidian/snippets/.ds_store",
        ] {
            assert!(never_synced(p).is_some(), "{p:?}");
        }
        // At any depth: a folder moved or nested inside `.obsidian/`.
        for p in [
            ".obsidian/obsidian.away/plugins/obsidian-livesync/data.json",
            ".obsidian/obsidian.away/workspace.json",
            ".obsidian/backup/obsidian-livesync/main.js",
            ".obsidian/plugins/x/workspace-mobile.json",
        ] {
            assert!(never_synced(p).is_some(), "{p:?}");
        }
        assert_eq!(it(".obsidian/Plugins/Dataview/data.json"), "plugin-data/Dataview");
        assert_eq!(it(".obsidian/SNIPPETS/a.css"), "snippet/a.css");
        assert_eq!(it(".obsidian/Themes/M/x.css"), "theme/M");
    }

    #[test]
    fn turning_a_plugin_off_notes_its_data_item() {
        let t = |off: &[&str]| SettingsTable {
            mode: Some(Mode::Share),
            off: off.iter().map(|s| s.to_string()).collect(),
            follow: vec![],
            share: vec![],
        };
        let n = plugin_data_note(&t(&["plugin/git"]), Mode::Off, "plugin/git").unwrap();
        assert!(n.contains("plugin-data/git") && n.contains("still syncs"), "{n}");
        assert_eq!(
            plugin_data_note(&t(&["plugin/git", "plugin-data/git"]), Mode::Off, "plugin/git"),
            None
        );
        assert_eq!(
            plugin_data_note(&t(&["plugin/git", "plugin-data/*"]), Mode::Off, "plugin/git"),
            None
        );
        assert!(plugin_data_note(&t(&["plugin/*"]), Mode::Off, "plugin/*").is_some());
        assert_eq!(
            plugin_data_note(&t(&["plugin/*", "plugin-data/*"]), Mode::Off, "plugin/*"),
            None
        );
        assert_eq!(plugin_data_note(&t(&[]), Mode::Follow, "plugin/git"), None);
        assert_eq!(plugin_data_note(&t(&["theme/x"]), Mode::Off, "theme/x"), None);
    }

    #[test]
    fn a_refused_name_still_tells_its_item() {
        assert_eq!(item_of(".obsidian/snippets/a\nb.css"), None);
        assert_eq!(it2(item_of_refused(".obsidian/snippets/a\nb.css")), "snippet/a\\nb.css");
        assert_eq!(
            it2(item_of_refused(".obsidian/plugins/x\u{1b}y/main.js")),
            "plugin/x\\u{1b}y"
        );
        assert_eq!(item_of_refused(".obsidian/snippets/ok.css"), None);
        assert_eq!(item_of_refused(".trash/a\nb"), None);
    }

    fn it2(i: Option<Item>) -> String {
        i.map(|i| i.to_string()).unwrap_or_default()
    }

    #[test]
    fn names_compare_without_case_or_folding_variants() {
        assert_eq!(name_key("Workspace.JSON"), "workspace.json");
        assert_eq!(name_key("wor\u{212a}space.json"), "workspace.json");
        assert_eq!(name_key("ob\u{17f}idian-livesync"), "obsidian-livesync");
        assert_eq!(name_key("\u{ff4f}bsidian-livesync"), "obsidian-livesync");
        assert_eq!(name_key("obsidian\u{200b}-livesync"), "obsidian-livesync");
        // Every dash (Pd) is `-`.
        for d in [
            '\u{058A}',
            '\u{05BE}',
            '\u{1400}',
            '\u{1806}',
            '\u{2010}',
            '\u{2011}',
            '\u{2012}',
            '\u{2013}',
            '\u{2014}',
            '\u{2015}',
            '\u{2E17}',
            '\u{2E1A}',
            '\u{2E3A}',
            '\u{2E3B}',
            '\u{2E40}',
            '\u{2E5D}',
            '\u{301C}',
            '\u{3030}',
            '\u{30A0}',
            '\u{FE31}',
            '\u{FE32}',
            '\u{FE58}',
            '\u{FE63}',
            '\u{FF0D}',
            '\u{10D6E}',
            '\u{10EAD}',
        ] {
            let name = format!("obsidian{d}livesync");
            assert_eq!(name_key(&name), "obsidian-livesync", "U+{:04X}", d as u32);
            let path = format!(".obsidian/plugins/{name}/data.json");
            assert!(never_synced(&path).is_some(), "U+{:04X}", d as u32);
        }
        // Nothing wider: other punctuation stays itself.
        assert_ne!(name_key("obsidian_livesync"), "obsidian-livesync");
        assert_ne!(name_key("obsidian\u{2212}livesync"), "obsidian-livesync"); // minus sign (Sm)
                                                                               // Canonical equivalents are one name.
        assert_eq!(name_key("Caf\u{e9}"), name_key("cafe\u{301}"));
        // Other names stay apart.
        assert_ne!(name_key("dataview"), name_key("dataviews"));
        // Patterns and the projection go by it.
        let t = SettingsTable {
            mode: None,
            off: vec!["plugin/Git".into(), "theme/m*".into()],
            follow: vec![],
            share: vec![],
        };
        assert_eq!(t.mode_of(&item("plugin/git")), Mode::Off);
        assert_eq!(t.mode_of(&item("plugin/GIT")), Mode::Off);
        assert_eq!(t.mode_of(&item("theme/Minimal")), Mode::Off);
        assert_eq!(t.mode_of(&item("plugin/gitx")), Mode::Follow);
        let p = project_plugin_list(br#"["Obsidian-LiveSync","dataview"]"#, |_| false).unwrap();
        assert_eq!(p.hidden, vec!["Obsidian-LiveSync"]);
        assert!(plugin_list_creatable(br#"["OBSIDIAN-LIVESYNC"]"#, |_| false).is_err());
        let h = vec!["git".to_string()];
        assert_eq!(
            without_hidden(br#"["Git","a"]"#, &h, false).unwrap(),
            b"[\n  \"a\"\n]".to_vec()
        );
    }

    fn item(s: &str) -> Item {
        let (k, n) = s.split_once('/').unwrap();
        Item {
            kind: ItemKind::parse(k).unwrap(),
            name: n.into(),
        }
    }

    #[test]
    fn patterns() {
        assert!(pattern_matches("theme/*", &item("theme/Minimal")));
        assert!(!pattern_matches("theme/*", &item("plugin/Minimal")));
        assert!(pattern_matches("plugin/obsidian-*", &item("plugin/obsidian-git")));
        assert!(!pattern_matches("plugin/obsidian-*", &item("plugin-data/obsidian-git")));
        assert!(pattern_matches("config/*.json", &item("config/app.json")));
        assert!(!pattern_matches("config/*.json", &item("config/app.css")));
        assert!(pattern_matches("snippet/a*b*c", &item("snippet/aXbYbZc")));
        assert!(!pattern_matches("snippet/a*b*c", &item("snippet/aXbYbZ")));
        assert!(pattern_matches("other/*", &item("other/icons")));
        for bad in ["theme", "themes/x", "theme/", "theme/a/b", "/x", "*/x"] {
            assert!(check_pattern(bad).is_err(), "{bad}");
        }
        check_pattern("plugin-data/*").unwrap();
    }

    #[test]
    fn the_most_restrictive_mode_wins() {
        let t: SettingsTable = toml_like(
            Some(Mode::Follow),
            &["plugin/obsidian-git", "plugin-data/obsidian-git", "theme/*"],
            &[],
            &[
                "snippet/*",
                "config/hotkeys.json",
                "theme/Minimal",
                "plugin/obsidian-git",
            ],
        );
        assert_eq!(t.mode_of(&item("plugin/obsidian-git")), Mode::Off);
        assert_eq!(t.mode_of(&item("theme/Minimal")), Mode::Off);
        assert_eq!(t.mode_of(&item("snippet/wide.css")), Mode::Share);
        assert_eq!(t.mode_of(&item("config/hotkeys.json")), Mode::Share);
        assert_eq!(t.mode_of(&item("config/app.json")), Mode::Follow);
        let mut t2 = t.clone();
        t2.follow.push("snippet/wide.css".into());
        assert_eq!(t2.mode_of(&item("snippet/wide.css")), Mode::Follow);
        assert_eq!(SettingsTable::default().mode_of(&item("config/app.json")), Mode::Follow);
        let off = toml_like(Some(Mode::Off), &[], &["config/app.json"], &[]);
        assert_eq!(off.mode_of(&item("config/app.json")), Mode::Follow);
        assert_eq!(off.mode_of(&item("config/core-plugins.json")), Mode::Off);
        t.check().unwrap();
        assert!(toml_like(None, &["nope"], &[], &[]).check().is_err());
    }

    fn toml_like(mode: Option<Mode>, off: &[&str], follow: &[&str], share: &[&str]) -> SettingsTable {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        SettingsTable {
            mode,
            off: v(off),
            follow: v(follow),
            share: v(share),
        }
    }

    #[test]
    fn set_moves_a_pattern_between_lists() {
        let mut t = SettingsTable::default();
        t.set(Mode::Off, &["theme/*".into(), "plugin/x".into()]);
        t.set(Mode::Share, &["plugin/x".into()]);
        assert_eq!(t.off, vec!["theme/*"]);
        assert_eq!(t.share, vec!["plugin/x"]);
        t.set(Mode::Share, &["plugin/x".into()]);
        assert_eq!(t.share, vec!["plugin/x"], "no duplicates");
    }

    #[test]
    fn the_plugin_list_is_projected() {
        let remote = br#"["obsidian-livesync","dataview","obsidian-git","folder-notes"]"#;
        let p = project_plugin_list(remote, |id| id == "obsidian-git").unwrap();
        assert_eq!(p.hidden, vec!["obsidian-livesync", "obsidian-git"]);
        assert_eq!(
            String::from_utf8(p.bytes).unwrap(),
            "[\n  \"dataview\",\n  \"folder-notes\"\n]"
        );
        // Nothing hidden: the remote's bytes as they are.
        let plain = b"[\"dataview\"]\n";
        let p = project_plugin_list(plain, |_| false).unwrap();
        assert!(p.hidden.is_empty());
        assert_eq!(p.bytes, plain.to_vec());
        assert!(project_plugin_list(b"{\"a\":1}", |_| false).is_none());
        assert!(project_plugin_list(b"[1]", |_| false).is_none());
        assert!(project_plugin_list(b"not json", |_| false).is_none());
    }

    #[test]
    fn patterns_that_cannot_take_effect_say_why() {
        let t = SettingsTable {
            mode: None,
            off: vec!["theme/*".into(), "plugin/git".into()],
            follow: vec!["snippet/a*".into()],
            share: vec![],
        };
        let e = ineffective(&t, Mode::Follow, "theme/Minimal").unwrap();
        assert!(e.contains("stays off") && e.contains("theme/*"), "{e}");
        assert!(ineffective(&t, Mode::Share, "plugin/git")
            .unwrap()
            .contains("stays off"));
        assert!(ineffective(&t, Mode::Share, "snippet/abc.css")
            .unwrap()
            .contains("stays follow"));
        assert!(ineffective(&t, Mode::Share, "config/workspace.json")
            .unwrap()
            .contains("never synced"));
        assert!(ineffective(&t, Mode::Share, "plugin/obsidian-livesync")
            .unwrap()
            .contains("never synced"));
        assert_eq!(ineffective(&t, Mode::Share, "snippet/b.css"), None);
        assert_eq!(
            ineffective(&t, Mode::Off, "config/workspace.json").map(|_| ()),
            Some(())
        );
        assert_eq!(ineffective(&t, Mode::Off, "theme/Minimal"), None);
        assert_eq!(
            never_synced(".obsidian/plugins/x/.DS_Store"),
            Some("macOS's folder metadata (.DS_Store)")
        );
        assert_eq!(never_synced(".obsidian/app.json.bak"), None);
        assert_eq!(
            Mode::parse("shar").unwrap_err(),
            "unknown mode \"shar\" (use off, follow or share)"
        );
    }

    #[test]
    fn hidden_ids_leave_the_local_list() {
        let hidden = vec!["obsidian-livesync".to_string(), "git".to_string()];
        let r = br#"["dataview","obsidian-livesync","git","mine"]"#;
        assert_eq!(
            without_hidden(r, &hidden, false).unwrap(),
            b"[\n  \"dataview\",\n  \"mine\"\n]"
        );
        let kept: Vec<String> = serde_json::from_slice(&without_hidden(r, &hidden, true).unwrap()).unwrap();
        assert_eq!(kept, ["dataview", "obsidian-livesync", "mine"]);
        assert_eq!(without_hidden(br#"["dataview","mine"]"#, &hidden, false), None);
        assert_eq!(without_hidden(b"{}", &hidden, false), None);
    }

    #[test]
    fn the_plugin_list_is_pushed_only_when_nothing_is_hidden() {
        let off = |id: &str| id == "git";
        let ok = br#"["dataview","calendar"]"#;
        assert_eq!(plugin_list_pushable(Some(br#"["dataview"]"#), ok, off), Ok(()));
        // No list on the server: never created by a sync, only by publish.
        assert!(plugin_list_pushable(None, ok, off).is_err());
        assert_eq!(plugin_list_creatable(ok, off), Ok(()));
        assert!(plugin_list_creatable(br#"["obsidian-livesync"]"#, off).is_err());
        // The remote names a plugin hidden here: read-only, whatever is local.
        for remote in [&br#"["dataview","git"]"#[..], br#"["obsidian-livesync"]"#] {
            let e = plugin_list_pushable(Some(remote), ok, off).unwrap_err();
            assert!(e.contains("hides 1 plugin "), "{e}");
        }
        // The local list names what is hidden here.
        let live = &br#"["dataview"]"#[..];
        assert!(plugin_list_pushable(Some(live), br#"["git"]"#, off).is_err());
        assert!(plugin_list_pushable(Some(live), br#"["obsidian-livesync"]"#, off).is_err());
        assert!(plugin_list_pushable(Some(live), b"{}", off).is_err());
        assert!(plugin_list_pushable(Some(b"{}"), ok, off).is_err());
    }
}
