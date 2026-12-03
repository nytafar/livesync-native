//! Hidden File Sync documents (`i:.obsidian/...`): the format settings sync
//! reads and writes, as Self-hosted LiveSync 1.0.53 stores it through
//! commonlib 0.8.1. Pinned by `fixtures/golden/hidden_docs.json`.
//!
//! Upstream: commonlib `src/string_and_binary/path.ts` (`path2id_base`,
//! `addPrefix`, `isPlainText`), `src/services/base/PathService.ts`
//! (`path2id`: the `i:` prefix kept, the rest lower-cased on a
//! case-insensitive database), `src/managers/EntryManager/EntryManagerImpls.ts`
//! (`putDBEntryInternal`: the stored fields; `readDBEntryMeta`: the metadata a
//! deletion starts from), and the plugin's
//! `src/features/HiddenFileSync/CmdHiddenFileSync.ts` (`loadBaseSaveData`,
//! `storeInternalFileToDatabaseCore`, `deleteInternalFileOnDatabaseCore`).

use crate::doc::FileKind;
use crate::path::{is_plain_text, path_to_id};
use serde_json::{json, Map, Value};

/// The prefix of a hidden file's document path and ID (`ICHeader`).
pub const HIDDEN_PREFIX: &str = "i:";

/// The vault's settings folder: the only one settings sync covers.
pub const CONFIG_DIR: &str = ".obsidian";

/// The document path of a vault file: `i:` and the path as it is.
pub fn hidden_doc_path(vault_path: &str) -> String {
    format!("{HIDDEN_PREFIX}{vault_path}")
}

/// The document ID of a vault file: `path2id_base` on the prefixed path,
/// lower-cased as a whole when the database is case-insensitive.
pub fn hidden_doc_id(vault_path: &str, case_insensitive: bool) -> String {
    path_to_id(&hidden_doc_path(vault_path), case_insensitive)
}

/// The vault path a hidden document stands for (its `path` without `i:`),
/// when it has the prefix.
pub fn vault_path_of(doc_path: &str) -> Option<&str> {
    doc_path.strip_prefix(HIDDEN_PREFIX).filter(|p| !p.is_empty())
}

/// Why a vault path is not safe to join under the vault folder, if it is
/// not: empty or absolute, an empty, `.` or `..` segment, a control
/// character (Unicode category Cc: C0 with NUL, DEL and C1; a newline in a
/// name forges lines in every listing and log, an escape sequence drives
/// the terminal) or a backslash (a separator on Windows, and never in a
/// path upstream writes). Dot-names (`.hotreload`, `.github`) are fine.
///
/// Every path settings sync takes from a document passes this: anyone who
/// can write to the database can put any `path` there.
pub fn unsafe_path(vault_path: &str) -> Option<&'static str> {
    if vault_path.is_empty() {
        return Some("an empty path");
    }
    if vault_path.chars().any(char::is_control) {
        return Some("a control character");
    }
    if vault_path.contains('\\') {
        return Some("a backslash");
    }
    if vault_path.starts_with('/') {
        return Some("an absolute path");
    }
    for seg in vault_path.split('/') {
        match seg {
            "" => return Some("an empty segment"),
            "." | ".." => return Some("a . or .. segment"),
            _ => {}
        }
    }
    None
}

/// Whether a vault path lies in the settings folder (`.obsidian/...`) and
/// is safe to join under the vault ([`unsafe_path`]).
pub fn in_config_dir(vault_path: &str) -> bool {
    vault_path
        .strip_prefix(CONFIG_DIR)
        .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
        && unsafe_path(vault_path).is_none()
}

/// What a hidden document's `path` and `_id` stand for in settings sync:
/// `Ok(Some(vault path))` for a file under `.obsidian/` whose ID is the one
/// its path maps to, `Ok(None)` for another hidden file (not settings), and
/// `Err(why)` for one that must not be taken: an unsafe path, or an ID that
/// is not its path's (`case_insensitive`: the database's ID rule).
pub fn settings_path_of<'a>(
    doc_id: &str,
    doc_path: &'a str,
    case_insensitive: bool,
) -> Result<Option<&'a str>, String> {
    let Some(vp) = doc_path.strip_prefix(HIDDEN_PREFIX) else {
        return Ok(None);
    };
    if let Some(why) = unsafe_path(vp) {
        return Err(format!("an unsafe path ({why})"));
    }
    if !in_config_dir(vp) {
        return Ok(None);
    }
    if doc_id != hidden_doc_id(vp, case_insensitive) {
        return Err("its ID is not the one its path maps to".into());
    }
    Ok(Some(vp))
}

/// How 1.0.53 stores a hidden file: `plain` for the plain-text names
/// (`readHiddenFileAuto` reads them as text), `newnote` for everything else,
/// JSON included. Readers take whatever the document says: older plugins
/// stored JSON as `plain`.
pub fn hidden_kind(vault_path: &str) -> FileKind {
    if is_plain_text(vault_path) {
        FileKind::Plain
    } else {
        FileKind::Binary
    }
}

fn type_str(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Plain => "plain",
        FileKind::Binary => "newnote",
    }
}

/// The document a new hidden file is stored as (without `_rev`): the fields
/// `putDBEntry` puts, with `ctime` 0 as the plugin's base for a file the
/// database does not have yet. `children` are the chunk IDs in order.
pub fn hidden_entry(vault_path: &str, children: &[String], mtime: i64, size: u64, case_insensitive: bool) -> Value {
    json!({
        "children": children,
        "_id": hidden_doc_id(vault_path, case_insensitive),
        "path": hidden_doc_path(vault_path),
        "ctime": 0,
        "mtime": mtime,
        "size": size,
        "type": type_str(hidden_kind(vault_path)),
        "eden": {},
    })
}

/// A changed file stored over the document `stored` (its winning revision,
/// deleted or not), as the plugin stores it: `storeInternalFileToDatabaseCore`
/// spreads the stored entry (CmdHiddenFileSync.ts 1806-1814) and commonlib's
/// `putDBEntry` keeps its ID, path and ctime and sets the type from the
/// content, which the plugin reads by the file's name (EntryManagerImpls.ts
/// 342-371). So a `.json` an older plugin stored as `plain` becomes
/// `newnote`, as 1.0.53 writes it. Without `_rev`; the caller adds the
/// revision it read.
pub fn hidden_update(stored: &Value, children: &[String], mtime: i64, size: u64) -> Option<Value> {
    let doc_path = stored.get("path")?.as_str()?;
    let vault_path = vault_path_of(doc_path)?;
    let mut d = hidden_entry(vault_path, children, mtime, size, false);
    d["_id"] = stored.get("_id")?.clone();
    d["path"] = json!(doc_path);
    d["ctime"] = stored.get("ctime").cloned().unwrap_or(json!(0));
    Some(d)
}

/// The deletion the plugin puts over a stored hidden document `stored` (as
/// read with its `_rev`): the metadata `readDBEntryMeta` makes of it, with
/// `mtime` now, `size` 0, no children and `deleted: true`. `vault_path` is
/// the file's path as the deleting device spells it (the document keeps it).
///
/// One difference, on purpose: upstream copies `_conflicts` into the body
/// when the document has any (it removes those revisions first); this never
/// does, so the body is the same whether or not there were conflicts.
pub fn hidden_deletion(stored: &Value, vault_path: &str, now_ms: i64) -> Value {
    let get = |k: &str| stored.get(k).cloned().unwrap_or(Value::Null);
    let datatype = match stored.get("type").and_then(Value::as_str) {
        Some("newnote") => "newnote",
        _ => "plain",
    };
    let mut o = Map::new();
    o.insert("data".into(), json!(""));
    o.insert("_id".into(), get("_id"));
    o.insert("path".into(), json!(hidden_doc_path(vault_path)));
    if let Some(v) = stored.get("ctime") {
        o.insert("ctime".into(), v.clone());
    }
    o.insert("mtime".into(), json!(now_ms));
    o.insert("size".into(), json!(0));
    if let Some(r) = stored.get("_rev") {
        o.insert("_rev".into(), r.clone());
    }
    o.insert("children".into(), json!([]));
    o.insert("datatype".into(), json!(datatype));
    o.insert("deleted".into(), json!(true));
    o.insert("type".into(), json!(datatype));
    o.insert("eden".into(), stored.get("eden").cloned().unwrap_or_else(|| json!({})));
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_ids() {
        assert_eq!(hidden_doc_path(".obsidian/app.json"), "i:.obsidian/app.json");
        assert_eq!(
            hidden_doc_id(".obsidian/Hotkeys.JSON", true),
            "i:.obsidian/hotkeys.json"
        );
        assert_eq!(
            hidden_doc_id(".obsidian/Hotkeys.JSON", false),
            "i:.obsidian/Hotkeys.JSON"
        );
        assert_eq!(vault_path_of("i:.obsidian/x.json"), Some(".obsidian/x.json"));
        assert_eq!(vault_path_of("ix:.obsidian/x.json"), None);
        assert_eq!(vault_path_of("i:"), None);
        assert!(in_config_dir(".obsidian/app.json"));
        assert!(!in_config_dir(".obsidian"));
        assert!(!in_config_dir(".obsidian/"));
        assert!(!in_config_dir(".obsidianx/a"));
        assert!(!in_config_dir("notes/.obsidian/a"));
        assert_eq!(hidden_kind(".obsidian/app.json"), FileKind::Binary);
        assert_eq!(hidden_kind(".obsidian/snippets/a.css"), FileKind::Plain);
    }

    #[test]
    fn unsafe_paths_are_never_settings_paths() {
        for p in [
            ".obsidian/../../escaped.txt",
            ".obsidian/plugins/x/../obsidian-livesync/data.json",
            ".obsidian/./app.json",
            ".obsidian/snippets/..",
            ".obsidian//app.json",
            ".obsidian/app.json/",
            ".obsidian/a\\..\\..\\b",
            ".obsidian/a\0b",
            ".obsidian/snippets/x\n  settings         999 pushed\n.css",
            ".obsidian/snippets/\u{1b}[2Jx.css",
            ".obsidian/a\tb",
            ".obsidian/a\u{7f}b",
            ".obsidian/a\u{85}b",
            ".obsidian/a\u{9b}b",
            "/.obsidian/app.json",
        ] {
            assert!(unsafe_path(p).is_some() || !p.starts_with(CONFIG_DIR), "{p:?}");
            assert!(!in_config_dir(p), "{p:?}");
            let id = hidden_doc_id(p, true);
            assert!(settings_path_of(&id, &hidden_doc_path(p), true).is_err(), "{p:?}");
        }
        // Dot-names are names.
        for p in [
            ".obsidian/plugins/x/.hotreload",
            ".obsidian/.github/a.yml",
            ".obsidian/snippets/..css",
        ] {
            assert_eq!(unsafe_path(p), None, "{p}");
            assert!(in_config_dir(p), "{p}");
        }
        // Another hidden file: not settings, not refused.
        assert_eq!(settings_path_of("i:.trash/a.md", "i:.trash/a.md", true), Ok(None));
        assert_eq!(settings_path_of("a.md", "a.md", true), Ok(None));
        // The ID must be its path's.
        let p = ".obsidian/plugins/obsidian-livesync/data.json";
        assert!(settings_path_of("i:.obsidian/app.json", &hidden_doc_path(p), true).is_err());
        assert_eq!(
            settings_path_of("i:.obsidian/hotkeys.json", "i:.obsidian/Hotkeys.json", true),
            Ok(Some(".obsidian/Hotkeys.json"))
        );
        assert!(settings_path_of("i:.obsidian/hotkeys.json", "i:.obsidian/Hotkeys.json", false).is_err());
    }

    #[test]
    fn a_deletion_never_carries_conflicts() {
        let stored = json!({"_id": "i:.obsidian/a.json", "_rev": "2-x", "path": "i:.obsidian/a.json",
            "type": "newnote", "children": ["h:1"], "ctime": 5, "mtime": 6, "size": 3, "eden": {},
            "_conflicts": ["2-y"]});
        let d = hidden_deletion(&stored, ".obsidian/a.json", 9);
        assert!(d.get("_conflicts").is_none());
        assert_eq!(d["deleted"], json!(true));
        assert_eq!(d["mtime"], json!(9));
        assert_eq!(d["_rev"], json!("2-x"));
    }
}
