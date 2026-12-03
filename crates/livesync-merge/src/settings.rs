//! Settings sync, the taking half: what a device does with a file under
//! `.obsidian/` when the remote's version of it moved, given the base (the
//! remote content it last applied) and the local file.
//!
//! Beside upstream's object merge (`json.rs`, pinned by golden vectors), on
//! its order-preserving JSON value and writer, with two rules upstream does
//! not have: where both sides changed one key the remote wins (upstream
//! leaves the conflict open), and an array of strings (the plugin lists) is
//! merged as a set.

use crate::json::{parse, Json, Style};

/// What to do with the local file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Leave it as it is.
    Keep,
    /// Write these bytes in its place.
    Write(Vec<u8>),
    /// Remove it.
    Remove,
}

/// The outcome of [`take`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    pub action: Action,
    /// The local version held something the result does not (a change of
    /// its own that the remote overrode, or a file replaced without a base):
    /// keep a copy of it before writing or removing.
    pub local_lost: bool,
    /// The bytes written are composed here (a merge), not the remote's.
    pub composed: bool,
}

impl Take {
    fn keep() -> Take {
        Take {
            action: Action::Keep,
            local_lost: false,
            composed: false,
        }
    }
}

/// Whether a path is compared as JSON (by value, never by bytes).
pub fn is_json_path(path: &str) -> bool {
    path.len() >= 5 && path[path.len() - 5..].eq_ignore_ascii_case(".json")
}

/// The layout lsync writes JSON it composes in: as Obsidian writes it, two
/// spaces, no trailing newline.
fn obsidian_style() -> Style {
    Style {
        indent: Some("  ".into()),
        eol: "\n",
        final_newline: false,
    }
}

fn parse_bytes(b: &[u8]) -> Option<Json> {
    parse(std::str::from_utf8(b).ok()?).ok()
}

/// Two versions are the same: as JSON values for JSON files (when both
/// parse), else byte for byte.
pub fn same(a: &[u8], b: &[u8], json: bool) -> bool {
    if a == b {
        return true;
    }
    if !json {
        return false;
    }
    match (parse_bytes(a), parse_bytes(b)) {
        (Some(x), Some(y)) => value_eq(&x, &y),
        _ => false,
    }
}

/// JSON value equality: objects whatever their key order, numbers as
/// upstream compares them, arrays in order.
fn value_eq(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Obj(x), Json::Obj(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.iter().find(|(k2, _)| k2 == k).is_some_and(|(_, w)| value_eq(v, w)))
        }
        (Json::Arr(x), Json::Arr(y)) => x.len() == y.len() && x.iter().zip(y).all(|(v, w)| value_eq(v, w)),
        _ => a == b,
    }
}

/// [`value_eq`], with arrays of strings compared as sets (for telling
/// whether a merge kept everything of one side).
fn loose_eq(a: &Json, b: &Json) -> bool {
    match (string_set(a), string_set(b)) {
        (Some(x), Some(y)) => {
            let (x, y): (std::collections::BTreeSet<&str>, std::collections::BTreeSet<&str>) =
                (x.into_iter().collect(), y.into_iter().collect());
            x == y
        }
        _ => match (a, b) {
            (Json::Obj(x), Json::Obj(y)) => {
                x.len() == y.len()
                    && x.iter()
                        .all(|(k, v)| y.iter().find(|(k2, _)| k2 == k).is_some_and(|(_, w)| loose_eq(v, w)))
            }
            _ => value_eq(a, b),
        },
    }
}

fn get<'a>(m: &'a [(String, Json)], k: &str) -> Option<&'a Json> {
    m.iter().find(|(x, _)| x == k).map(|(_, v)| v)
}

fn opt_eq(a: Option<&Json>, b: Option<&Json>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => value_eq(x, y),
        _ => false,
    }
}

/// The strings of an array of strings (an empty array counts).
fn string_set(v: &Json) -> Option<Vec<&str>> {
    match v {
        Json::Arr(a) => a
            .iter()
            .map(|e| match e {
                Json::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// A three-way set merge of string lists: the remote's entries in its order
/// (less those the local side removed from the base), then the local
/// additions in their order.
pub fn set_merge<'a>(base: &[&'a str], local: &[&'a str], remote: &[&'a str]) -> Vec<&'a str> {
    let removed: Vec<&str> = base.iter().copied().filter(|b| !local.contains(b)).collect();
    let mut out: Vec<&str> = Vec::with_capacity(remote.len() + local.len());
    for r in remote {
        if !removed.contains(r) && !out.contains(r) {
            out.push(r);
        }
    }
    for l in local {
        if !base.contains(l) && !out.contains(l) {
            out.push(l);
        }
    }
    out
}

/// A three-way merge where the second side (`winner`) wins where both
/// changed the same key. `None` stands for "absent" (a deleted key).
/// Objects merge key by key (the winner's keys in its order, then the
/// other side's own); arrays of strings merge as sets; anything else that
/// both changed is the winner's.
fn merge3(base: Option<&Json>, other: Option<&Json>, winner: Option<&Json>) -> Option<Json> {
    if opt_eq(other, base) {
        return winner.cloned();
    }
    if opt_eq(winner, base) || opt_eq(other, winner) {
        return other.cloned();
    }
    match (other, winner) {
        (Some(Json::Obj(o)), Some(Json::Obj(w))) => {
            let empty = Vec::new();
            let b = match base {
                Some(Json::Obj(b)) => b,
                _ => &empty,
            };
            let mut out: Vec<(String, Json)> = Vec::new();
            let keys = w
                .iter()
                .map(|(k, _)| k)
                .chain(o.iter().map(|(k, _)| k).filter(|k| get(w, k).is_none()))
                .chain(
                    b.iter()
                        .map(|(k, _)| k)
                        .filter(|k| get(w, k).is_none() && get(o, k).is_none()),
                );
            for k in keys {
                if out.iter().any(|(x, _)| x == k) {
                    continue;
                }
                if let Some(v) = merge3(get(b, k), get(o, k), get(w, k)) {
                    out.push((k.clone(), v));
                }
            }
            Some(Json::Obj(out))
        }
        (Some(o), Some(w)) => match (string_set(o), string_set(w)) {
            (Some(os), Some(ws)) => {
                let bs = match base.map(string_set) {
                    Some(Some(b)) => b,
                    None => Vec::new(),
                    // The base was something else: no common ground.
                    Some(None) => return winner.cloned(),
                };
                let merged = set_merge(&bs, &os, &ws);
                Some(Json::Arr(
                    merged.into_iter().map(|s| Json::Str(s.to_string())).collect(),
                ))
            }
            _ => winner.cloned(),
        },
        _ => winner.cloned(),
    }
}

/// The remote side of a file, for taking. A document that is merely not
/// there is neither: it is never taken, and nothing is removed for it (a
/// rebuilt database, a device that lost it); only an explicit deletion
/// removes a local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote<'a> {
    /// The winning revision's content.
    Live(&'a [u8]),
    /// Deleted explicitly: a document with `deleted: true`, or a CouchDB
    /// tombstone for its ID.
    Deleted,
}

/// What to do with a local file under `.obsidian/`, taking from the remote.
///
/// - `base`: the remote content this device last applied (`None`: it never
///   met the file, or it last saw it deleted);
/// - `local`: the file as it is (`None`: there is none);
/// - `remote`: the remote document's winning content, or its deletion;
/// - `json`: compare and merge as JSON ([`is_json_path`]).
///
/// The remote is the same as the base: nothing, whatever the local file
/// holds. The remote changed and the local file is the base: the remote is
/// written (not when it is the same JSON value). Both changed: a JSON object
/// merges key by key with the remote winning a key both changed, an array of
/// strings merges as a set, anything else is replaced by the remote. With no
/// base the same holds with an empty base, so local-only keys stay. An
/// explicit remote deletion removes the local file, unless this device never
/// had a base for it (a local-only file stays).
pub fn take(base: Option<&[u8]>, local: Option<&[u8]>, remote: Remote<'_>, json: bool) -> Take {
    let remote = match remote {
        Remote::Live(r) => r,
        Remote::Deleted => {
            return match (base, local) {
                (Some(b), Some(l)) => Take {
                    action: Action::Remove,
                    local_lost: !same(l, b, json),
                    composed: false,
                },
                _ => Take::keep(),
            }
        }
    };
    if base.is_some_and(|b| same(b, remote, json)) {
        return Take::keep();
    }
    let Some(local) = local else {
        // Gone here, changed (or new) there: the remote's file.
        return Take {
            action: Action::Write(remote.to_vec()),
            local_lost: false,
            composed: false,
        };
    };
    if same(local, remote, json) {
        return Take::keep();
    }
    let write_remote = |lost: bool| Take {
        action: Action::Write(remote.to_vec()),
        local_lost: lost,
        composed: false,
    };
    if base.is_some_and(|b| same(local, b, json)) {
        return write_remote(false);
    }
    // Both changed, or no base.
    if !json {
        return write_remote(true);
    }
    let (Some(l), Some(r)) = (parse_bytes(local), parse_bytes(remote)) else {
        return write_remote(true);
    };
    let b = match base {
        Some(bb) => match parse_bytes(bb) {
            Some(v) => Some(v),
            // An unreadable base: nothing in common to merge from.
            None => return write_remote(true),
        },
        None => None,
    };
    let mergeable =
        matches!((&l, &r), (Json::Obj(_), Json::Obj(_))) || (string_set(&l).is_some() && string_set(&r).is_some());
    if !mergeable {
        return write_remote(true);
    }
    let merged = merge3(b.as_ref(), Some(&l), Some(&r)).expect("both sides are present");
    // Did the result keep every local change? Merging the local side back
    // in with it winning changes nothing then.
    let lost = merge3(b.as_ref(), Some(&merged), Some(&l)).is_none_or(|back| !loose_eq(&back, &merged));
    if value_eq(&merged, &l) {
        return Take::keep();
    }
    if value_eq(&merged, &r) {
        return write_remote(lost);
    }
    Take {
        action: Action::Write(obsidian_style().write(&merged).into_bytes()),
        local_lost: lost,
        composed: true,
    }
}

/// The remote document of a file, for giving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDoc {
    /// No document.
    None,
    /// Deleted; the deletion was taken here at `seen_ms`.
    Deleted { seen_ms: i64 },
    /// A live document.
    Live,
}

/// What a `share` file gives to the remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Give {
    Nothing,
    /// The local file, as a child of the revision the base came from (or a
    /// new document).
    Push,
    /// The deletion, as a child of the base's revision.
    Delete,
}

/// The giving rule, after taking (so `base` is the content applied from the
/// remote's current revision; `None`: no base, or the base is a deletion).
/// `local` is the file's bytes and mtime.
///
/// - A live remote with a base: a local change is pushed (JSON compared by
///   value, so a rewrite in another layout is no change), a local deletion
///   is pushed. Without a base nothing: the file is taken first.
/// - A remote deletion: a local file is pushed only when it changed after
///   the deletion was taken (a file kept at first contact is not revived).
/// - No document: a local file is pushed.
///
/// A file this device never had a base for is never deleted remotely.
pub fn give(base: Option<&[u8]>, local: Option<(&[u8], i64)>, remote: RemoteDoc, json: bool) -> Give {
    match (remote, base, local) {
        (RemoteDoc::Live, Some(b), Some((l, _))) => {
            if same(l, b, json) {
                Give::Nothing
            } else {
                Give::Push
            }
        }
        (RemoteDoc::Live, Some(_), None) => Give::Delete,
        (RemoteDoc::Live, None, _) => Give::Nothing,
        (RemoteDoc::Deleted { seen_ms }, _, Some((_, mtime))) if mtime > seen_ms => Give::Push,
        (RemoteDoc::Deleted { .. }, _, _) => Give::Nothing,
        (RemoteDoc::None, _, Some(_)) => Give::Push,
        (RemoteDoc::None, _, None) => Give::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(t: &Take) -> String {
        match &t.action {
            Action::Write(b) => String::from_utf8(b.clone()).unwrap(),
            Action::Keep => "<keep>".into(),
            Action::Remove => "<remove>".into(),
        }
    }

    fn rem(r: Option<&str>) -> Remote<'_> {
        r.map_or(Remote::Deleted, |r| Remote::Live(r.as_bytes()))
    }

    fn tk(base: Option<&str>, local: Option<&str>, remote: Option<&str>) -> Take {
        take(base.map(str::as_bytes), local.map(str::as_bytes), rem(remote), true)
    }

    #[test]
    fn remote_same_as_base_keeps_whatever_is_local() {
        // Compared as values: compact against indented is no change.
        let t = tk(
            Some(r#"{"a":1,"b":2}"#),
            Some("{\n  \"a\": 9\n}"),
            Some("{\n  \"b\": 2,\n  \"a\": 1\n}"),
        );
        assert_eq!(t, Take::keep());
        let t = tk(Some(r#"{"a":1}"#), None, Some(r#"{"a":1}"#));
        assert_eq!(t, Take::keep(), "a file deleted here stays deleted");
    }

    #[test]
    fn remote_changed_local_is_base_writes_the_remote_bytes() {
        let t = tk(Some(r#"{"a":1}"#), Some("{\n  \"a\": 1\n}"), Some(r#"{"a":2}"#));
        assert_eq!(s(&t), r#"{"a":2}"#);
        assert!(!t.local_lost && !t.composed);
        // The same value already: nothing to write.
        let t = tk(Some(r#"{"a":1}"#), Some("{\n  \"a\": 2\n}"), Some(r#"{"a":2}"#));
        assert_eq!(t, Take::keep());
    }

    #[test]
    fn an_override_survives_another_keys_change_and_loses_to_its_own() {
        let base = "{\n  \"theme\": \"dark\",\n  \"font\": 16\n}";
        let local = "{\n  \"theme\": \"light\",\n  \"font\": 16\n}";
        // The remote changed another key: both changes in the result.
        let t = tk(Some(base), Some(local), Some(r#"{"theme":"dark","font":18}"#));
        assert_eq!(s(&t), "{\n  \"theme\": \"light\",\n  \"font\": 18\n}");
        assert!(t.composed && !t.local_lost);
        // The remote changed the same key: the remote wins, a copy is kept.
        let t = tk(Some(base), Some(local), Some(r#"{"theme":"system","font":16}"#));
        assert_eq!(s(&t), r#"{"theme":"system","font":16}"#);
        assert!(t.local_lost && !t.composed);
        // Both, nested.
        let t = tk(
            Some(r#"{"p":{"a":1,"b":1},"q":1}"#),
            Some(r#"{"p":{"a":2,"b":1},"q":1}"#),
            Some(r#"{"p":{"a":1,"b":3},"q":2}"#),
        );
        assert_eq!(s(&t), "{\n  \"p\": {\n    \"a\": 2,\n    \"b\": 3\n  },\n  \"q\": 2\n}");
    }

    #[test]
    fn deleted_and_added_keys() {
        // Remote deleted a key the local side left alone: gone.
        let t = tk(
            Some(r#"{"a":1,"b":1,"c":1}"#),
            Some(r#"{"a":2,"b":1,"c":1}"#),
            Some(r#"{"a":1,"c":1}"#),
        );
        assert_eq!(s(&t), "{\n  \"a\": 2,\n  \"c\": 1\n}");
        assert!(!t.local_lost);
        // Remote deleted a key the local side changed: the remote wins.
        let t = tk(Some(r#"{"a":1,"b":1}"#), Some(r#"{"a":1,"b":5}"#), Some(r#"{"a":2}"#));
        assert_eq!(s(&t), r#"{"a":2}"#);
        assert!(t.local_lost);
        // A key added on each side: both kept, the remote's first.
        let t = tk(Some(r#"{"a":1}"#), Some(r#"{"a":1,"l":1}"#), Some(r#"{"a":1,"r":1}"#));
        assert_eq!(s(&t), "{\n  \"a\": 1,\n  \"r\": 1,\n  \"l\": 1\n}");
        // A key the local side deleted stays deleted while the remote leaves it.
        let t = tk(
            Some(r#"{"a":1,"b":1}"#),
            Some(r#"{"a":1}"#),
            Some(r#"{"a":1,"b":1,"c":1}"#),
        );
        assert_eq!(s(&t), "{\n  \"a\": 1,\n  \"c\": 1\n}");
    }

    #[test]
    fn plugin_lists_merge_as_sets() {
        // Turned off here, a new one enabled there: off stays off.
        let base = r#"["a","b","c"]"#;
        let t = tk(Some(base), Some(r#"["a","c"]"#), Some(r#"["a","b","c","d"]"#));
        assert_eq!(s(&t), "[\n  \"a\",\n  \"c\",\n  \"d\"\n]");
        assert!(!t.local_lost);
        // Added here: kept, last, in the remote's order otherwise.
        let t = tk(Some(base), Some(r#"["x","a","b","c"]"#), Some(r#"["c","b","a"]"#));
        assert_eq!(s(&t), "[\n  \"c\",\n  \"b\",\n  \"a\",\n  \"x\"\n]");
        assert!(!t.local_lost);
        // Removed there: removed here.
        let t = tk(Some(base), Some(r#"["a","b","c","x"]"#), Some(r#"["a","c"]"#));
        assert_eq!(s(&t), "[\n  \"a\",\n  \"c\",\n  \"x\"\n]");
        assert_eq!(set_merge(&["a"], &["a", "a"], &["a", "b", "b"]), vec!["a", "b"]);
    }

    #[test]
    fn first_contact_keeps_local_only_keys() {
        let t = tk(
            None,
            Some(r#"{"mine":1,"shared":1}"#),
            Some(r#"{"shared":2,"theirs":3}"#),
        );
        assert_eq!(s(&t), "{\n  \"shared\": 2,\n  \"theirs\": 3,\n  \"mine\": 1\n}");
        assert!(t.local_lost, "the local value of a shared key is replaced");
        let t = tk(None, Some(r#"{"mine":1}"#), Some(r#"{"theirs":3}"#));
        assert!(!t.local_lost);
        let t = tk(None, Some(r#"["x","a"]"#), Some(r#"["a","b"]"#));
        assert_eq!(s(&t), "[\n  \"a\",\n  \"b\",\n  \"x\"\n]");
        // Not there yet: written as the remote has it.
        let t = tk(None, None, Some("{\"a\":1}\n"));
        assert_eq!(s(&t), "{\"a\":1}\n");
        // Already the same value: adopted, not written.
        assert_eq!(tk(None, Some("{\n  \"a\": 1\n}"), Some(r#"{"a":1}"#)), Take::keep());
    }

    #[test]
    fn anything_else_is_replaced_by_the_remote() {
        // Mixed shapes, numbers arrays, invalid JSON.
        let t = tk(Some(r#"{"a":1}"#), Some(r#"[1,2]"#), Some(r#"{"a":2}"#));
        assert_eq!(s(&t), r#"{"a":2}"#);
        assert!(t.local_lost);
        let t = tk(Some(r#"[1]"#), Some(r#"[1,2]"#), Some(r#"[0,1]"#));
        assert_eq!(s(&t), r#"[0,1]"#);
        let t = tk(Some(r#"{"a":1}"#), Some("{ broken"), Some(r#"{"a":2}"#));
        assert_eq!(s(&t), r#"{"a":2}"#);
        assert!(t.local_lost);
        // Arrays of objects inside an object: the remote's where both changed.
        let t = tk(
            Some(r#"{"l":[{"id":1}],"k":1}"#),
            Some(r#"{"l":[{"id":2}],"k":1}"#),
            Some(r#"{"l":[{"id":3}],"k":1}"#),
        );
        assert_eq!(s(&t), r#"{"l":[{"id":3}],"k":1}"#);
        // Not JSON: bytes, the remote's.
        let css = |b: Option<&str>, l: Option<&str>, r: Option<&str>| {
            take(b.map(str::as_bytes), l.map(str::as_bytes), rem(r), false)
        };
        let t = css(Some("a"), Some("b"), Some("c"));
        assert_eq!(s(&t), "c");
        assert!(t.local_lost);
        let t = css(Some("a"), Some("a"), Some("c"));
        assert!(!t.local_lost);
        let t = css(None, Some("mine"), Some("theirs"));
        assert!(t.local_lost, "replaced without a base: a copy is kept");
        // Bytes, not values, for non-JSON: whitespace is a change.
        assert_eq!(s(&css(Some("a"), Some("a"), Some("a "))), "a ");
    }

    #[test]
    fn deletions() {
        let t = tk(Some(r#"{"a":1}"#), Some("{\n  \"a\": 1\n}"), None);
        assert_eq!(t.action, Action::Remove);
        assert!(!t.local_lost);
        let t = tk(Some(r#"{"a":1}"#), Some(r#"{"a":2}"#), None);
        assert_eq!(t.action, Action::Remove);
        assert!(t.local_lost, "a removed override is kept");
        assert_eq!(
            tk(None, Some(r#"{"a":2}"#), None),
            Take::keep(),
            "a local-only file stays"
        );
        assert_eq!(tk(Some(r#"{"a":1}"#), None, None), Take::keep());
    }

    #[test]
    fn json_paths() {
        assert!(is_json_path(".obsidian/app.json"));
        assert!(is_json_path(".obsidian/Hotkeys.JSON"));
        assert!(!is_json_path(".obsidian/snippets/a.css"));
        assert!(!is_json_path("json"));
    }

    #[test]
    fn giving() {
        let b = br#"{"a":1}"#;
        let live = RemoteDoc::Live;
        // A rewrite in another layout is no change; a value change is.
        assert_eq!(give(Some(b), Some((b"{\n  \"a\": 1\n}", 9)), live, true), Give::Nothing);
        assert_eq!(give(Some(b), Some((br#"{"a":2}"#, 9)), live, true), Give::Push);
        assert_eq!(give(Some(b"x"), Some((b"x ", 9)), live, false), Give::Push);
        assert_eq!(give(Some(b), None, live, true), Give::Delete);
        // No base: never deleted remotely, never pushed over a live document.
        assert_eq!(give(None, None, live, true), Give::Nothing);
        assert_eq!(give(None, Some((b, 9)), live, true), Give::Nothing);
        assert_eq!(give(None, None, RemoteDoc::None, true), Give::Nothing);
        assert_eq!(give(None, Some((b, 9)), RemoteDoc::None, true), Give::Push);
        // Over a deletion: only a file changed after it was taken.
        let del = RemoteDoc::Deleted { seen_ms: 10 };
        assert_eq!(give(None, Some((b, 9)), del, true), Give::Nothing);
        assert_eq!(give(None, Some((b, 11)), del, true), Give::Push);
        assert_eq!(give(None, None, del, true), Give::Nothing);
    }
}
