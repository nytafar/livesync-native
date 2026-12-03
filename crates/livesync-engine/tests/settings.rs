//! Settings sync, the taking half, against the mock CouchDB: `i:` documents
//! under `.obsidian/` applied to the local files of a vault with a settings
//! table, and nothing of it ever written to the remote.

mod common;

use common::{Mock, DB};
use livesync_engine::{Engine, EngineConfig};
use livesync_model::hidden::{hidden_deletion, hidden_doc_id, hidden_entry};
use livesync_model::settings::{Mode, SettingsTable};
use livesync_model::splitter::{chunk_file, SplitParams};
use livesync_remote::{Couch, RemoteConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

struct Env {
    mock: Mock,
    dir: tempfile::TempDir,
}

fn table(mode: Option<Mode>, off: &[&str], share: &[&str]) -> SettingsTable {
    let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
    SettingsTable {
        mode,
        off: v(off),
        follow: vec![],
        share: v(share),
    }
}

/// Obsidian's layout: two spaces, no trailing newline.
fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap()
}

impl Env {
    async fn new() -> Env {
        Env {
            mock: Mock::start().await,
            dir: tempfile::tempdir().unwrap(),
        }
    }
    fn vault(&self) -> PathBuf {
        self.dir.path().join("vault")
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }
    fn engine(&self, settings: Option<SettingsTable>) -> Engine {
        self.engine_with(settings, |_| {})
    }
    fn engine_with(&self, settings: Option<SettingsTable>, f: impl FnOnce(&mut EngineConfig)) -> Engine {
        let couch = Couch::new(&RemoteConfig {
            url: self.mock.url.clone(),
            database: DB.into(),
            username: Some("u".into()),
            password: Some("p".into()),
        })
        .unwrap();
        let mut cfg = EngineConfig::new(self.vault(), self.state().join("index.sqlite"));
        cfg.batch_limit = 4;
        cfg.concurrency = 2;
        cfg.rebuild_quiet = Duration::ZERO;
        cfg.settle = Duration::from_millis(100);
        cfg.watch = false;
        cfg.settings = settings;
        f(&mut cfg);
        Engine::open(couch, cfg).unwrap()
    }
    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.vault().join(rel)).ok()
    }
    fn json(&self, rel: &str) -> Value {
        serde_json::from_str(&self.read(rel).unwrap_or_else(|| panic!("{rel} missing"))).unwrap()
    }
    fn write(&self, rel: &str, text: &str) {
        let p = self.vault().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    /// Store a hidden file as the plugin stores it (`hidden_entry`, pinned
    /// by the golden vectors), as a new revision on top of the winner.
    fn put_hidden(&self, path: &str, content: &[u8]) -> String {
        let chunked = chunk_file(path, content, &SplitParams::default());
        let pieces: Vec<&str> = chunked.chunks.iter().map(|(_, d)| d.as_str()).collect();
        let children = self.mock.put_chunks(&pieces);
        self.mock
            .put(hidden_entry(path, &children, 1_790_000_000_000, chunked.size, true))
    }
    fn put_hidden_json(&self, path: &str, v: &Value) -> String {
        self.put_hidden(path, pretty(v).as_bytes())
    }
    /// Delete it as the plugin does (`hidden_deletion`).
    fn delete_hidden(&self, path: &str) {
        let id = hidden_doc_id(path, true);
        let stored = self.mock.doc(&id).unwrap();
        self.mock.put(hidden_deletion(&stored, path, 1_800_000_000_000));
    }
    fn kept(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let root = self.state().join(livesync_engine::settings::KEPT_DIR);
        for run in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let mut stack = vec![run.path()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(&d).unwrap().flatten() {
                    if e.file_type().unwrap().is_dir() {
                        stack.push(e.path());
                    } else {
                        let rel = e
                            .path()
                            .strip_prefix(run.path())
                            .unwrap()
                            .to_string_lossy()
                            .into_owned();
                        out.push((rel, std::fs::read_to_string(e.path()).unwrap()));
                    }
                }
            }
        }
        out.sort();
        out
    }
}

/// Every revision of every document the mock holds (what a client wrote).
fn revisions(m: &Mock) -> BTreeMap<String, usize> {
    m.state
        .lock()
        .unwrap()
        .trees
        .iter()
        .map(|(id, t)| (id.clone(), t.revs.len()))
        .collect()
}

/// A remote with notes and a real-looking `.obsidian/`.
fn seed(env: &Env) {
    let m = &env.mock;
    m.put_text("Notes/a.md", &["# A\n"]);
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "dark", "fontSize": 16}));
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview", "obsidian-git"]),
    );
    env.put_hidden(".obsidian/snippets/wide.css", b".wide { max-width: 100%; }\n");
    env.put_hidden(".obsidian/plugins/dataview/main.js", b"module.exports = {};\n");
    env.put_hidden_json(".obsidian/plugins/dataview/data.json", &json!({"refresh": 2500}));
    env.put_hidden(".obsidian/plugins/obsidian-git/main.js", b"git();\n");
    // Never synced, whatever the table says.
    env.put_hidden_json(".obsidian/workspace.json", &json!({"main": {}}));
    env.put_hidden_json(
        ".obsidian/plugins/obsidian-livesync/data.json",
        &json!({"couchDB_PASSWORD": "secret"}),
    );
    env.put_hidden(".obsidian/plugins/dataview/node_modules/x/index.js", b"x\n");
    env.put_hidden(".obsidian/plugins/dataview/.git/config", b"[core]\n");
}

#[tokio::test]
async fn follow_takes_settings_and_writes_nothing_to_the_remote() {
    // The same remote, synced two-way once with a table and once without.
    let with = Env::new().await;
    let without = Env::new().await;
    seed(&with);
    seed(&without);
    let before = revisions(&with.mock);
    with.mock.clear_requests();
    without.mock.clear_requests();

    let t = table(Some(Mode::Follow), &[], &[]);
    with.engine(Some(t)).sync_once().await.unwrap();
    without.engine(None).sync_once().await.unwrap();

    // Taken: the settings, the snippet, a plugin and its data.
    assert_eq!(
        with.json(".obsidian/app.json"),
        json!({"theme": "dark", "fontSize": 16})
    );
    assert!(with.read(".obsidian/snippets/wide.css").is_some());
    assert!(with.read(".obsidian/plugins/dataview/main.js").is_some());
    assert_eq!(
        with.json(".obsidian/plugins/dataview/data.json"),
        json!({"refresh": 2500})
    );
    // The remote's bytes as they are.
    assert_eq!(
        with.read(".obsidian/app.json").unwrap(),
        pretty(&json!({"theme": "dark", "fontSize": 16}))
    );
    // Never written: the workspace, the LiveSync plugin, node_modules, .git.
    for p in [
        ".obsidian/workspace.json",
        ".obsidian/plugins/obsidian-livesync",
        ".obsidian/plugins/dataview/node_modules",
        ".obsidian/plugins/dataview/.git",
    ] {
        assert!(!with.vault().join(p).exists(), "{p} was written");
    }
    // Without a table, `.obsidian/` is left alone as ever.
    assert!(!without.vault().join(".obsidian").exists());
    assert!(without.read("Notes/a.md").is_some());

    // The remote: no `i:` document gained a revision, and every write is
    // one the same sync without a table made too.
    let after = revisions(&with.mock);
    for (id, n) in &before {
        if id.starts_with("i:") {
            assert_eq!(after.get(id), Some(n), "{id} was written");
        }
    }
    assert!(after.keys().all(|id| before.contains_key(id) || !id.starts_with("i:")));
    assert_eq!(with.mock.writes(), without.mock.writes());
    assert_eq!(
        after.len(),
        revisions(&without.mock).len(),
        "the same documents on both remotes"
    );

    // A second sync after local edits under `.obsidian/` (a change, a new
    // file, a deletion) pushes nothing either.
    with.write(
        ".obsidian/app.json",
        &pretty(&json!({"theme": "light", "fontSize": 16})),
    );
    with.write(".obsidian/snippets/new.css", "a {}\n");
    std::fs::remove_file(with.vault().join(".obsidian/snippets/wide.css")).unwrap();
    with.mock.clear_requests();
    let e = with.engine(Some(table(Some(Mode::Follow), &[], &[])));
    e.sync_once().await.unwrap();
    let docs: Vec<_> = with
        .mock
        .writes()
        .into_iter()
        .filter(|(_, p)| !p.contains("/_local/"))
        .collect();
    assert!(docs.is_empty(), "{docs:?}");
    assert_eq!(revisions(&with.mock), after);
}

#[tokio::test]
async fn a_local_override_survives_another_keys_change_and_loses_to_its_own() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "dark", "fontSize": 16}));
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    // Changed on this device: an override.
    env.write(
        ".obsidian/app.json",
        &pretty(&json!({"theme": "light", "fontSize": 16})),
    );
    // Another key changes on the remote: both.
    env.put_hidden(".obsidian/app.json", br#"{"theme":"dark","fontSize":18}"#);
    let e = env.engine(t());
    e.pull_once().await.unwrap();
    assert_eq!(
        env.read(".obsidian/app.json").unwrap(),
        "{\n  \"theme\": \"light\",\n  \"fontSize\": 18\n}"
    );
    assert!(env.kept().is_empty());
    assert_eq!(e.settings_report().written, 1);
    drop(e);
    // The remote changes the same key: the remote wins, the override is kept aside.
    env.put_hidden(".obsidian/app.json", br#"{"theme":"system","fontSize":18}"#);
    env.engine(t()).pull_once().await.unwrap();
    assert_eq!(
        env.json(".obsidian/app.json"),
        json!({"theme": "system", "fontSize": 18})
    );
    let kept = env.kept();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].0, ".obsidian/app.json");
    assert!(kept[0].1.contains("light"));
    // Nothing moved on the remote: nothing happens, whatever is local.
    env.write(".obsidian/app.json", "{\"theme\": \"mine\"}");
    env.engine(t()).pull_once().await.unwrap();
    assert_eq!(env.read(".obsidian/app.json").unwrap(), "{\"theme\": \"mine\"}");
}

#[tokio::test]
async fn the_plugin_list_is_projected() {
    let env = Env::new().await;
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview", "obsidian-git", "calendar"]),
    );
    env.put_hidden(".obsidian/plugins/obsidian-git/main.js", b"git();\n");
    env.put_hidden_json(".obsidian/plugins/obsidian-git/data.json", &json!({"a": 1}));
    let t = table(None, &["plugin/obsidian-git"], &[]);
    env.engine(Some(t.clone())).pull_once().await.unwrap();
    // Without LiveSync and without what is off here, as Obsidian writes it.
    assert_eq!(
        env.read(".obsidian/community-plugins.json").unwrap(),
        "[\n  \"dataview\",\n  \"calendar\"\n]"
    );
    // The plugin's files are off; its data is an item of its own.
    assert!(!env.vault().join(".obsidian/plugins/obsidian-git/main.js").exists());
    assert!(env.vault().join(".obsidian/plugins/obsidian-git/data.json").exists());

    // Turned off here in Obsidian; a new plugin enabled elsewhere.
    env.write(".obsidian/community-plugins.json", &pretty(&json!(["calendar"])));
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview", "obsidian-git", "calendar", "tasks"]),
    );
    env.engine(Some(t.clone())).pull_once().await.unwrap();
    assert_eq!(
        env.json(".obsidian/community-plugins.json"),
        json!(["calendar", "tasks"])
    );

    // The table turns obsidian-git on: the list follows without a remote change.
    env.engine(Some(table(None, &[], &[]))).pull_once().await.unwrap();
    assert_eq!(
        env.json(".obsidian/community-plugins.json"),
        json!(["obsidian-git", "calendar", "tasks"])
    );
    assert!(env.vault().join(".obsidian/plugins/obsidian-git/main.js").exists());
}

#[tokio::test]
async fn ids_hidden_here_leave_the_local_plugin_list() {
    let env = Env::new().await;
    // A follower whose list already enables LiveSync and a plugin off here.
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["obsidian-livesync", "git", "mine"])),
    );
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview", "git"]),
    );
    let t = || Some(table(None, &["plugin/git"], &[]));
    env.engine(t()).pull_once().await.unwrap();
    // First contact: hidden IDs gone, the local-only one stays.
    assert_eq!(
        env.json(".obsidian/community-plugins.json"),
        json!(["dataview", "mine"])
    );
    assert_eq!(env.kept().len(), 1, "the local version is kept aside");
    // Turned on again locally (Obsidian, or a hand edit): gone at the next pass.
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["dataview", "mine", "git"])),
    );
    env.engine(t()).pull_once().await.unwrap();
    assert_eq!(
        env.json(".obsidian/community-plugins.json"),
        json!(["dataview", "mine"])
    );
    // A plugin off here that the remote list does not hold is a local matter.
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["dataview", "mine", "calendar"])),
    );
    env.engine(Some(table(None, &["plugin/git", "plugin/calendar"], &[])))
        .pull_once()
        .await
        .unwrap();
    assert_eq!(
        env.json(".obsidian/community-plugins.json"),
        json!(["dataview", "mine", "calendar"])
    );

    // A vault that allows the plugin: its entry is left as it is.
    let env = Env::new().await;
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["obsidian-livesync", "git"])),
    );
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview", "git"]),
    );
    env.engine_with(t(), |c| c.allow_plugin = true)
        .pull_once()
        .await
        .unwrap();
    assert_eq!(
        env.json(".obsidian/community-plugins.json"),
        json!(["dataview", "obsidian-livesync"])
    );
    // ... and never added where it was not.
    let env = Env::new().await;
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview"]),
    );
    env.engine_with(t(), |c| c.allow_plugin = true)
        .pull_once()
        .await
        .unwrap();
    assert_eq!(env.json(".obsidian/community-plugins.json"), json!(["dataview"]));
}

#[tokio::test]
async fn first_contact_keeps_local_only_keys_and_files() {
    let env = Env::new().await;
    env.write(".obsidian/app.json", &pretty(&json!({"mine": 1, "shared": 1})));
    env.write(".obsidian/snippets/local.css", "local {}\n");
    env.write(".obsidian/hotkeys.json", &pretty(&json!({"k": 1})));
    env.put_hidden_json(".obsidian/app.json", &json!({"shared": 2, "theirs": 3}));
    // Deleted on the remote before this device ever met it: the local file stays.
    env.put_hidden_json(".obsidian/hotkeys.json", &json!({"k": 2}));
    env.delete_hidden(".obsidian/hotkeys.json");
    // The same value in another layout: adopted, not rewritten.
    env.write(".obsidian/appearance.json", "{\"a\":1}");
    env.put_hidden_json(".obsidian/appearance.json", &json!({"a": 1}));
    let e = env.engine(Some(table(None, &[], &[])));
    e.pull_once().await.unwrap();
    assert_eq!(
        env.json(".obsidian/app.json"),
        json!({"shared": 2, "theirs": 3, "mine": 1})
    );
    assert_eq!(env.read(".obsidian/snippets/local.css").unwrap(), "local {}\n");
    assert_eq!(env.json(".obsidian/hotkeys.json"), json!({"k": 1}));
    assert_eq!(env.read(".obsidian/appearance.json").unwrap(), "{\"a\":1}");
    // The local value of a shared key was replaced: a copy is kept.
    let kept = env.kept();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, ".obsidian/app.json");
}

#[tokio::test]
async fn explicit_deletions_remove_the_local_file_and_keep_a_copy() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/plugins/old/data.json", &json!({"a": 1}));
    env.put_hidden(".obsidian/plugins/old/main.js", b"old();\n");
    env.put_hidden_json(".obsidian/core-plugins.json", &json!({"sync": false}));
    env.put_hidden_json(".obsidian/app.json", &json!({"keep": true}));
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    assert!(env.read(".obsidian/plugins/old/main.js").is_some());
    // An override here, then removed there (`deleted: true`).
    env.write(".obsidian/plugins/old/data.json", &pretty(&json!({"a": 2})));
    env.delete_hidden(".obsidian/plugins/old/main.js");
    env.delete_hidden(".obsidian/plugins/old/data.json");
    // A CouchDB tombstone for the ID: deleted explicitly too.
    env.mock
        .put(json!({"_id": hidden_doc_id(".obsidian/core-plugins.json", true), "_deleted": true}));
    let e = env.engine(t());
    e.pull_once().await.unwrap();
    assert!(!env.vault().join(".obsidian/plugins/old").exists());
    assert!(env.read(".obsidian/core-plugins.json").is_none());
    assert_eq!(e.settings_report().removed, 3);
    // `.obsidian/` itself stays, emptied folders below it go.
    assert!(env.vault().join(".obsidian").is_dir());
    // Every removal keeps a copy aside, changed here or not.
    let kept: Vec<String> = env.kept().into_iter().map(|(p, _)| p).collect();
    assert_eq!(
        kept,
        [
            ".obsidian/core-plugins.json",
            ".obsidian/plugins/old/data.json",
            ".obsidian/plugins/old/main.js"
        ]
    );
}

#[tokio::test]
async fn a_document_that_is_not_on_the_server_is_not_a_deletion() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.put_hidden(".obsidian/plugins/p/main.js", b"p();\n");
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    // Gone without a trace (another device rebuilt the database without them).
    env.mock.remove_doc(&id(".obsidian/app.json"));
    env.mock.remove_doc(&id(".obsidian/plugins/p/main.js"));
    let e = env.engine(t());
    e.pull_once().await.unwrap();
    assert_eq!(env.json(".obsidian/app.json"), json!({"a": 1}));
    assert_eq!(env.read(".obsidian/plugins/p/main.js").unwrap(), "p();\n");
    let r = e.settings_report();
    assert_eq!(r.removed, 0, "{r:?}");
    assert_eq!(r.skipped.get("not-on-server").map(|p| p.len()), Some(2), "{r:?}");
    assert!(env.kept().is_empty());
}

#[tokio::test]
async fn a_share_device_pushes_back_what_a_rebuilt_database_lacks() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.put_hidden(".obsidian/plugins/p/main.js", b"p();\n");
    env.put_hidden(".obsidian/snippets/s.css", b"s\n");
    env.engine(share()).sync_once().await.unwrap();
    env.mock.remove_doc(&id(".obsidian/app.json"));
    env.mock.remove_doc(&id(".obsidian/plugins/p/main.js"));
    let e = env.engine(share());
    e.request_full_fetch().unwrap();
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.removed, 0, "{r:?}");
    assert_eq!(env.json(".obsidian/app.json"), json!({"a": 1}));
    assert_eq!(env.read(".obsidian/plugins/p/main.js").unwrap(), "p();\n");
    assert!(env.kept().is_empty());
    // Pushed back once the fetch completed.
    assert_eq!(content_json(&env.mock, ".obsidian/app.json"), json!({"a": 1}));
    assert_eq!(env.mock.content(&id(".obsidian/plugins/p/main.js")).unwrap(), b"p();\n");
    assert_eq!(r.pushed, 2, "{r:?}");
}

#[tokio::test]
async fn removals_wait_for_an_owed_full_fetch() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/snippets/s.css", b"s\n");
    env.put_hidden(".obsidian/snippets/t.css", b"t\n");
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    env.delete_hidden(".obsidian/snippets/s.css");
    let e = env.engine(t());
    e.request_full_fetch().unwrap();
    e.pull_once().await.unwrap();
    let r = e.settings_report();
    // Held while the fetch ran, removed once it completed.
    assert_eq!(r.skipped.get("removal-held-fetch").map(|p| p.len()), Some(1), "{r:?}");
    assert_eq!(r.removed, 1, "{r:?}");
    assert!(env.read(".obsidian/snippets/s.css").is_none());
}

#[tokio::test]
async fn many_removals_at_once_are_held_until_allowed() {
    let env = Env::new().await;
    for i in 0..12 {
        env.put_hidden(&format!(".obsidian/snippets/s{i}.css"), b"s\n");
    }
    for i in 0..30 {
        env.put_hidden(&format!(".obsidian/themes/T/f{i}.css"), b"t\n");
    }
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    for i in 0..12 {
        env.delete_hidden(&format!(".obsidian/snippets/s{i}.css"));
    }
    // 12 of 42: under half, but more than 10 at once.
    let e = env.engine(t());
    e.pull_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.removed, 0, "{r:?}");
    assert_eq!(r.skipped.get("removal-held-many").map(|p| p.len()), Some(12), "{r:?}");
    assert!(env.read(".obsidian/snippets/s0.css").is_some());
    drop(e);
    // Allowed for one run: removed, each kept aside.
    let e = env.engine_with(t(), |c| c.allow_mass_delete = true);
    e.pull_once().await.unwrap();
    assert_eq!(e.settings_report().removed, 12);
    assert_eq!(env.kept().len(), 12);
}

/// The files of `paths` still here.
fn here(env: &Env, paths: impl IntoIterator<Item = String>) -> usize {
    paths.into_iter().filter(|p| env.vault().join(p).exists()).count()
}

#[tokio::test]
async fn removals_that_trickle_in_one_per_pass_are_held_once_too_many() {
    // A folder deleted on a plugin device arrives one document at a time,
    // a pass each: the limits count over a window, not per pass.
    let env = Env::new().await;
    let snip = |i: usize| format!(".obsidian/snippets/s{i:02}.css");
    for i in 0..60 {
        env.put_hidden(&snip(i), b"s\n");
    }
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    // Ten passes, one deletion each: removed (ten within the window).
    for i in 0..10 {
        env.delete_hidden(&snip(i));
        let e = env.engine(t());
        e.pull_once().await.unwrap();
        assert_eq!(e.settings_report().removed, 1, "pass {i}: {:?}", e.settings_report());
    }
    // The eleventh trips the hold, and it stays: later ones are held too,
    // across engines (the count is kept in the vault's state).
    for i in 10..14 {
        env.delete_hidden(&snip(i));
        let e = env.engine(t());
        e.pull_once().await.unwrap();
        let r = e.settings_report();
        assert_eq!(r.removed, 0, "pass {i}: {r:?}");
        assert_eq!(
            r.skipped.get("removal-held-many").map(|p| p.len()),
            Some(i - 9),
            "pass {i}: {r:?}"
        );
    }
    assert_eq!(here(&env, (10..14).map(snip)), 4);
    // Released as ever: what is held then goes, and the count starts over.
    let e = env.engine_with(t(), |c| c.allow_mass_delete = true);
    e.pull_once().await.unwrap();
    assert_eq!(e.settings_report().removed, 4, "{:?}", e.settings_report());
    drop(e);
    // The release does not carry over: a new trickle trips again at the eleventh.
    for i in 14..25 {
        env.delete_hidden(&snip(i));
        let e = env.engine(t());
        e.pull_once().await.unwrap();
        let held = e.settings_report().skipped.contains_key("removal-held-many");
        assert_eq!(held, i == 24, "pass {i}: {:?}", e.settings_report());
    }
    assert_eq!(here(&env, (14..25).map(snip)), 1);
}

#[tokio::test]
async fn the_removal_window_rolls_until_a_hold_and_then_stands_still() {
    let env = Env::new().await;
    let snip = |i: usize| format!(".obsidian/snippets/s{i:02}.css");
    for i in 0..40 {
        env.put_hidden(&snip(i), b"s\n");
    }
    let window = Duration::from_millis(1500);
    let t = || Some(table(None, &[], &[]));
    let engine = || env.engine_with(t(), |c| c.settings_removal_window = window);
    engine().pull_once().await.unwrap();
    let pass = |from: usize, to: usize| {
        for i in from..to {
            env.delete_hidden(&snip(i));
        }
        async {
            let e = engine();
            e.pull_once().await.unwrap();
            e.settings_report()
        }
    };
    // Eight now, eight once the window has passed: neither is too many.
    assert_eq!(pass(0, 8).await.removed, 8);
    tokio::time::sleep(window + Duration::from_millis(200)).await;
    assert_eq!(pass(8, 16).await.removed, 8);
    // Three more within the window: eleven, held.
    let r = pass(16, 19).await;
    assert_eq!(r.removed, 0, "{r:?}");
    // Once held, the window stands still: one more after it would have
    // passed is held too, with the ones before.
    tokio::time::sleep(window + Duration::from_millis(200)).await;
    let r = pass(19, 20).await;
    assert_eq!(r.removed, 0, "{r:?}");
    assert_eq!(r.skipped.get("removal-held-many").map(|p| p.len()), Some(4), "{r:?}");
    // Put back on the server (all but one): what is left is no mass removal.
    for i in 16..19 {
        env.put_hidden(&snip(i), b"s\n");
    }
    let r = pass(0, 0).await;
    assert_eq!(r.removed, 1, "{r:?}");
}

#[tokio::test]
async fn deletions_that_trickle_out_one_per_pass_are_held_once_too_many() {
    let env = Env::new().await;
    let snip = |i: usize| format!(".obsidian/snippets/s{i:02}.css");
    for i in 0..30 {
        env.put_hidden(&snip(i), b"s\n");
    }
    env.engine(share()).sync_once().await.unwrap();
    let gone = |i: usize| env.mock.doc(&id(&snip(i))).unwrap()["deleted"] == true;
    for i in 0..13 {
        std::fs::remove_file(env.vault().join(snip(i))).unwrap();
        let e = env.engine(share());
        e.sync_once().await.unwrap();
        let r = e.settings_report();
        assert_eq!(r.deleted, u64::from(i < 10), "pass {i}: {r:?}");
        if i >= 10 {
            assert!(
                r.not_pushed
                    .iter()
                    .any(|(k, p)| k.starts_with("deletion held: ") && p.len() == i - 9),
                "pass {i}: {r:?}"
            );
        }
    }
    assert!((0..10).all(gone) && !(10..13).any(gone));
    let e = env.engine_with(share(), |c| c.allow_mass_delete = true);
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().deleted, 3);
    assert!((10..13).all(gone));
}

#[tokio::test]
async fn a_document_this_device_cannot_read_is_neither_taken_removed_nor_pushed() {
    const PASS: &str = "settings test passphrase";
    let env = Env {
        mock: Mock::start_encrypted(PASS).await,
        dir: tempfile::tempdir().unwrap(),
    };
    let pass = |c: &mut EngineConfig| c.passphrase = Some(livesync_crypto::Passphrase::new(PASS));
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.engine_with(share(), pass).sync_once().await.unwrap();
    assert_eq!(env.json(".obsidian/app.json"), json!({"a": 1}));
    // A new revision whose metadata this device cannot decrypt.
    let mut d = env.mock.doc(&id(".obsidian/app.json")).unwrap();
    d.as_object_mut().unwrap().remove("_conflicts");
    d["eden"] = json!({"h:++encrypted-hkdf": {"data": format!("%={}", "A".repeat(80)), "epoch": 999_999}});
    let held = env.mock.put(d);
    env.write(".obsidian/app.json", &pretty(&json!({"a": 2})));
    let e = env.engine_with(share(), pass);
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(env.json(".obsidian/app.json"), json!({"a": 2}), "{r:?}");
    assert_eq!((r.removed, r.pushed, r.written), (0, 0, 0), "{r:?}");
    assert_eq!(r.skipped.get("cannot-be-read").map(|p| p.len()), Some(1), "{r:?}");
    assert!(r.not_pushed.keys().any(|k| k.contains("cannot be decrypted")), "{r:?}");
    assert_eq!(rev_of(&env.mock, ".obsidian/app.json"), held);
    assert!(env.kept().is_empty());
    drop(e);
    // Nor does publish replace it: the passphrase here may be the wrong one.
    let r = env.engine_with(share(), pass).settings_publish(false).await.unwrap();
    assert_eq!(r.pushed, 0, "{r:?}");
    assert!(
        r.not_pushed.keys().any(|k| k.contains("passphrase here may differ")),
        "{r:?}"
    );
    assert_eq!(rev_of(&env.mock, ".obsidian/app.json"), held);
}

#[tokio::test]
async fn a_version_with_a_missing_chunk_is_left_by_a_sync_and_repaired_by_publish() {
    use livesync_engine::settings::MISSING_CHUNK_WAY_OUT;
    let env = Env::new().await;
    let app = ".obsidian/app.json";
    env.put_hidden_json(app, &json!({"a": 1}));
    env.engine(share()).sync_once().await.unwrap();
    // A new revision whose chunk never reached the server, and an edit here.
    env.mock.put(hidden_entry(
        app,
        &["h:never-written".to_string()],
        1_800_000_000_000,
        9,
        true,
    ));
    env.write(app, &pretty(&json!({"a": 2})));
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(env.json(app), json!({"a": 2}), "{r:?}");
    assert_eq!(r.skipped.get("missing-chunk").map(|p| p.len()), Some(1), "{r:?}");
    assert!(
        r.not_pushed.get(MISSING_CHUNK_WAY_OUT).is_some_and(|p| p.contains(app)),
        "{r:?}"
    );
    assert!(MISSING_CHUNK_WAY_OUT.contains("lsync settings publish"));
    drop(e);
    // The dry run says it repairs it; publish does.
    let r = env.engine(share()).settings_publish(true).await.unwrap();
    assert_eq!(r.published, vec![(app.to_string(), "repair".to_string())], "{r:?}");
    let r = env.engine(share()).settings_publish(false).await.unwrap();
    assert_eq!((r.pushed, r.published.len()), (1, 1), "{r:?}");
    assert_eq!(content_json(&env.mock, app), json!({"a": 2}));
}

#[tokio::test]
async fn a_file_to_retry_is_counted_once_however_many_passes_try_it() {
    let env = Env::new().await;
    for p in [".obsidian/a.json", ".obsidian/b.json"] {
        env.mock.put(hidden_entry(
            p,
            &["h:never-written".to_string()],
            1_800_000_000_000,
            9,
            true,
        ));
    }
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    // A sync makes more than one pass (each tries both files again).
    assert!(r.passes > 1, "{r:?}");
    assert_eq!(r.retry.len(), 2, "{r:?}");
    assert!(livesync_engine::settings::describe(&r).contains("2 to retry"), "{r:?}");
}

#[tokio::test]
async fn publish_never_replaces_a_version_that_cannot_be_decrypted() {
    const PASS: &str = "settings test passphrase";
    let env = Env {
        mock: Mock::start_encrypted(PASS).await,
        dir: tempfile::tempdir().unwrap(),
    };
    let pass = |c: &mut EngineConfig| c.passphrase = Some(livesync_crypto::Passphrase::new(PASS));
    let app = ".obsidian/app.json";
    env.put_hidden_json(app, &json!({"a": 1}));
    env.engine_with(share(), pass).sync_once().await.unwrap();
    // A new revision whose chunk does not decrypt (written with another
    // passphrase, or damaged), and an edit here.
    env.put_hidden_json(app, &json!({"a": 3}));
    let chunk = env.mock.doc(&id(app)).unwrap()["children"][0]
        .as_str()
        .unwrap()
        .to_string();
    let mut c = env.mock.doc(&chunk).unwrap();
    let data = c["data"].as_str().unwrap().to_string();
    let i = data.len() / 2;
    let flipped = if &data[i..i + 1] == "A" { "B" } else { "A" };
    c["data"] = json!(format!("{}{flipped}{}", &data[..i], &data[i + 1..]));
    c.as_object_mut().unwrap().remove("_conflicts");
    env.mock.put(c);
    env.write(app, &pretty(&json!({"a": 2})));
    let e = env.engine_with(share(), pass);
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.skipped.get("cannot-be-decrypted").map(|p| p.len()), Some(1), "{r:?}");
    assert!(
        r.not_pushed
            .keys()
            .any(|k| k.contains("cannot be decrypted here") && k.contains("passphrase here may differ")),
        "{r:?}"
    );
    drop(e);
    let r = env.engine_with(share(), pass).settings_publish(true).await.unwrap();
    assert!(r.published.is_empty(), "{r:?}");
    assert!(
        r.not_pushed
            .keys()
            .any(|k| k.contains("publish does not replace it") && k.contains("passphrase here may differ")),
        "{r:?}"
    );
    let r = env.engine_with(share(), pass).settings_publish(false).await.unwrap();
    assert_eq!(r.pushed, 0, "{r:?}");
    assert_eq!(env.json(app), json!({"a": 2}));
}

#[tokio::test]
async fn off_items_and_symlinks_are_never_written_or_read() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/themes/Minimal/theme.css", b"body {}\n");
    env.put_hidden(".obsidian/plugins/dev/main.js", b"remote();\n");
    env.put_hidden_json(".obsidian/plugins/dev/data.json", &json!({"remote": true}));
    env.put_hidden(".obsidian/snippets/x.css", b"x {}\n");
    // A plugin under development: its folder links to a checkout.
    let checkout = env.dir.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("main.js"), "local();\n").unwrap();
    std::fs::create_dir_all(env.vault().join(".obsidian/plugins")).unwrap();
    std::os::unix::fs::symlink(&checkout, env.vault().join(".obsidian/plugins/dev")).unwrap();
    // A snippet that is itself a symlink.
    let outside = env.dir.path().join("outside.css");
    std::fs::write(&outside, "outside {}\n").unwrap();
    std::fs::create_dir_all(env.vault().join(".obsidian/snippets")).unwrap();
    std::os::unix::fs::symlink(&outside, env.vault().join(".obsidian/snippets/x.css")).unwrap();

    let e = env.engine(Some(table(None, &["theme/*"], &[])));
    e.pull_once().await.unwrap();
    assert!(
        !env.vault().join(".obsidian/themes").exists(),
        "an off item was written"
    );
    assert_eq!(std::fs::read_to_string(checkout.join("main.js")).unwrap(), "local();\n");
    assert!(!checkout.join("data.json").exists(), "written through a symlink");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside {}\n");
    assert!(std::fs::symlink_metadata(env.vault().join(".obsidian/snippets/x.css"))
        .unwrap()
        .file_type()
        .is_symlink());
    let r = e.settings_report();
    assert_eq!(r.written, 0, "{r:?}");
    assert_eq!(r.skipped.get("symlink").map(|p| p.len()), Some(3), "{r:?}");
    assert_eq!(r.skipped.get("off").map(|p| p.len()), Some(1), "{r:?}");
}

#[tokio::test]
async fn a_document_path_that_leaves_its_place_is_never_taken() {
    let env = Env::new().await;
    // Out of the vault.
    env.put_hidden(".obsidian/../../escaped.txt", b"escaped\n");
    // Into the credentials file, through another plugin's folder.
    env.put_hidden_json(
        ".obsidian/plugins/x/../obsidian-livesync/data.json",
        &json!({"couchDB_PASSWORD": "theirs"}),
    );
    env.put_hidden(".obsidian/./snippets/dot.css", b"dot\n");
    // A document whose ID is not the one its path maps to.
    let chunked = chunk_file(".obsidian/snippets/a.css", b"a\n", &SplitParams::default());
    let pieces: Vec<&str> = chunked.chunks.iter().map(|(_, d)| d.as_str()).collect();
    let children = env.mock.put_chunks(&pieces);
    let mut d = hidden_entry(".obsidian/snippets/a.css", &children, 1, chunked.size, true);
    d["_id"] = json!(id(".obsidian/snippets/b.css"));
    env.mock.put(d);
    env.write(
        ".obsidian/plugins/obsidian-livesync/data.json",
        "{\"couchDB_PASSWORD\":\"mine\"}",
    );
    let e = env.engine(Some(table(None, &[], &[])));
    e.pull_once().await.unwrap();
    assert!(
        !env.dir.path().join("escaped.txt").exists(),
        "written outside the vault"
    );
    assert_eq!(
        env.read(".obsidian/plugins/obsidian-livesync/data.json").unwrap(),
        "{\"couchDB_PASSWORD\":\"mine\"}"
    );
    assert!(env.read(".obsidian/snippets/dot.css").is_none());
    assert!(env.read(".obsidian/snippets/a.css").is_none());
    assert!(env.read(".obsidian/snippets/b.css").is_none());
    let r = e.settings_report();
    assert_eq!(r.written, 0, "{r:?}");
    assert_eq!(r.skipped.get("unsafe-path").map(|p| p.len()), Some(4), "{r:?}");
    assert!(env.kept().is_empty());
    assert!(!env.state().join(livesync_engine::settings::KEPT_DIR).exists());
    drop(e);

    // In `share`, the file such a path names is never read or pushed either.
    let env = Env::new().await;
    env.put_hidden(".obsidian/../outside.txt", b"remote\n");
    std::fs::create_dir_all(env.vault()).unwrap();
    std::fs::write(env.vault().join("outside.txt"), "secret\n").unwrap();
    env.engine(share()).sync_once().await.unwrap();
    std::fs::write(env.vault().join("outside.txt"), "secret, edited\n").unwrap();
    let before = revisions(&env.mock);
    env.engine(share()).sync_once().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(env.vault().join("outside.txt")).unwrap(),
        "secret, edited\n"
    );
    assert_eq!(env.mock.content(&id(".obsidian/../outside.txt")).unwrap(), b"remote\n");
    let after = revisions(&env.mock);
    assert!(
        after
            .iter()
            .filter(|(k, _)| k.starts_with("i:"))
            .all(|(k, n)| before.get(k) == Some(n)),
        "{after:?}"
    );
}

#[tokio::test]
async fn a_name_with_a_control_character_is_neither_taken_nor_pushed() {
    let env = Env::new().await;
    // A newline that forges output lines, an escape sequence, DEL, C1.
    let remote = [
        ".obsidian/snippets/x\n  settings         999 pushed\n.css",
        ".obsidian/snippets/\u{1b}[2Jx.css",
        ".obsidian/snippets/a\u{7f}b.css",
        ".obsidian/snippets/a\u{9b}b.css",
    ];
    for p in remote {
        env.put_hidden(p, b"x\n");
    }
    env.put_hidden(".obsidian/snippets/ok.css", b"ok\n");
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    let names = || -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(env.vault().join(".obsidian/snippets"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    assert_eq!(names(), vec!["ok.css".to_string()], "{r:?}");
    assert_eq!(r.skipped.get("unsafe-path").map(|p| p.len()), Some(4), "{r:?}");
    drop(e);

    // Such a name here: not pushed, and said so.
    let ids = || -> Vec<String> {
        let mut v: Vec<String> = revisions(&env.mock)
            .into_keys()
            .filter(|k| k.starts_with("i:"))
            .collect();
        v.sort();
        v
    };
    let before = ids();
    env.write(".obsidian/snippets/y\nz.css", "y\n");
    env.write(".obsidian/snippets/\u{1b}w.css", "w\n");
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(
        r.not_pushed
            .get(livesync_engine::settings::NAME_HAS_CONTROL)
            .map(|p| p.len()),
        Some(2),
        "{r:?}"
    );
    assert_eq!(ids(), before);
}

#[tokio::test]
async fn never_synced_names_hold_in_any_case_spelling_and_depth() {
    let env = Env::new().await;
    let never = [
        ".obsidian/Workspace.json",
        ".obsidian/plugins/Obsidian-LiveSync/data.json",
        ".obsidian/Plugins/obsidian-livesync/main.js",
        ".obsidian/plugins/ob\u{17f}idian-livesync/data.json",
        ".obsidian/obsidian.away/plugins/obsidian-livesync/data.json",
        ".obsidian/obsidian.away/workspace.json",
        // A hyphen (U+2010) and an en dash for `-`.
        ".obsidian/plugins/obsidian\u{2010}livesync/data.json",
        ".obsidian/plugins/obsidian\u{2013}livesync/main.js",
    ];
    for p in never {
        env.put_hidden(p, b"{\"couchDB_PASSWORD\":\"theirs\"}");
    }
    // `off` by a pattern spelled otherwise.
    env.put_hidden(".obsidian/plugins/git/main.js", b"git();\n");
    env.put_hidden(".obsidian/app.json", b"{}");
    let t = || Some(table(Some(Mode::Share), &["plugin/Git"], &[]));
    let e = env.engine(t());
    e.sync_once().await.unwrap();
    for p in never {
        assert!(env.read(p).is_none(), "{p} was written");
    }
    assert!(env.read(".obsidian/plugins/git/main.js").is_none());
    assert!(env.read(".obsidian/app.json").is_some());
    let r = e.settings_report();
    assert_eq!(
        r.skipped.get("never-synced").map(|p| p.len()),
        Some(never.len()),
        "{r:?}"
    );
    drop(e);

    // In `share`, such files here are never read or pushed.
    for p in [
        ".obsidian/obsidian.away/plugins/obsidian-livesync/data.json",
        ".obsidian/obsidian.away/workspace.json",
        ".obsidian/backup/Obsidian-Livesync/data.json",
        ".obsidian/WORKSPACE.json",
        ".obsidian/plugins/GIT/main.js",
        ".obsidian/plugins/obsidian\u{2010}livesync/data.json",
        ".obsidian/plugins/obsidian\u{ff0d}livesync/data.json",
    ] {
        env.write(p, "{\"couchDB_PASSWORD\":\"mine\"}");
    }
    let before = revisions(&env.mock);
    let e = env.engine(t());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().pushed, 0, "{:?}", e.settings_report());
    let after = revisions(&env.mock);
    assert!(
        after
            .iter()
            .filter(|(k, _)| k.starts_with("i:"))
            .all(|(k, n)| before.get(k) == Some(n)),
        "{after:?}"
    );
}

#[tokio::test]
async fn either_stored_type_is_read() {
    let env = Env::new().await;
    // An older plugin stored JSON as `plain`.
    let text = "{\n  \"legacy\": true\n}";
    let children = env.mock.put_chunks(&[text]);
    let mut doc = hidden_entry(".obsidian/types.json", &children, 5, text.len() as u64, true);
    doc["type"] = json!("plain");
    env.mock.put(doc);
    env.put_hidden_json(".obsidian/graph.json", &json!({"new": true}));
    env.engine(Some(table(None, &[], &[]))).pull_once().await.unwrap();
    assert_eq!(env.read(".obsidian/types.json").unwrap(), text);
    assert_eq!(env.json(".obsidian/graph.json"), json!({"new": true}));
}

#[tokio::test]
async fn the_daemon_takes_settings_as_they_come() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"v": 1}));
    let e = env.engine(Some(table(None, &[], &[])));
    let (tx, rx) = tokio::sync::watch::channel(false);
    let d = e.clone();
    let task = tokio::spawn(async move { d.daemon_pull_only(rx).await });
    let wait = |want: Value| {
        let env = &env;
        async move {
            for _ in 0..100 {
                if env
                    .read(".obsidian/app.json")
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    == Some(want.clone())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("not taken: {want}");
        }
    };
    wait(json!({"v": 1})).await;
    env.put_hidden_json(".obsidian/app.json", &json!({"v": 2}));
    wait(json!({"v": 2})).await;
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_ignore_regex_applies_and_sync_only_does_not() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.put_hidden_json(".obsidian/hotkeys.json", &json!({"k": 1}));
    let e = env.engine_with(Some(table(None, &[], &[])), |c| {
        c.sync_only_regex = Some("^Notes/".into());
        c.ignore_regex = Some("hotkeys".into());
    });
    e.pull_once().await.unwrap();
    assert_eq!(env.json(".obsidian/app.json"), json!({"a": 1}));
    assert!(env.read(".obsidian/hotkeys.json").is_none());
    assert_eq!(
        e.settings_report()
            .ignored
            .get("ignore_regex: hotkeys")
            .map(|p| p.len()),
        Some(1)
    );
}

// ---------------------------------------------------------------------------
// Giving (`share`)

fn share() -> Option<SettingsTable> {
    Some(table(Some(Mode::Share), &[], &[]))
}

fn id(path: &str) -> String {
    hidden_doc_id(path, true)
}

fn rev_of(m: &Mock, path: &str) -> String {
    m.doc(&id(path)).unwrap()["_rev"].as_str().unwrap().to_string()
}

fn content_json(m: &Mock, path: &str) -> Value {
    serde_json::from_slice(&m.content(&id(path)).unwrap()).unwrap()
}

#[tokio::test]
async fn share_pushes_changes_new_files_and_deletions_as_the_plugin_stores_them() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "dark"}));
    env.put_hidden(".obsidian/snippets/old.css", b"old {}\n");
    env.engine(share()).sync_once().await.unwrap();
    let r0 = rev_of(&env.mock, ".obsidian/app.json");
    let ctime0 = env.mock.doc(&id(".obsidian/app.json")).unwrap()["ctime"].clone();

    env.write(".obsidian/app.json", &pretty(&json!({"theme": "light"})));
    env.write(".obsidian/snippets/new.css", "new {}\n");
    std::fs::remove_file(env.vault().join(".obsidian/snippets/old.css")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!((r.pushed, r.deleted), (2, 1), "{r:?}");
    drop(e);

    // A change: a child of the revision the base came from.
    let tree = env.mock.state.lock().unwrap().trees[&id(".obsidian/app.json")].clone();
    let w = tree.winner().unwrap();
    assert_eq!(tree.revs[&w].parent.as_deref(), Some(r0.as_str()));
    assert!(tree.conflicts().is_empty());
    assert_eq!(content_json(&env.mock, ".obsidian/app.json"), json!({"theme": "light"}));
    let d = env.mock.doc(&id(".obsidian/app.json")).unwrap();
    assert_eq!(d["type"], "newnote");
    assert_eq!(d["path"], "i:.obsidian/app.json");
    assert_eq!(d["ctime"], ctime0, "the stored ctime is kept");
    // A new file: as the plugin stores a new one.
    let n = env.mock.doc(&id(".obsidian/snippets/new.css")).unwrap();
    assert_eq!((n["type"].as_str(), n["ctime"].as_i64()), (Some("plain"), Some(0)));
    assert_eq!(
        env.mock.content(&id(".obsidian/snippets/new.css")).unwrap(),
        b"new {}\n"
    );
    // A deletion: upstream's shape.
    let del = env.mock.doc(&id(".obsidian/snippets/old.css")).unwrap();
    assert_eq!(del["deleted"], true);
    assert_eq!(del["size"], 0);
    assert_eq!(del["children"], json!([]));
    assert!(del.get("_deleted").is_none(), "a soft deletion, as the plugin's");

    // Nothing more: our own revisions come back as the base.
    env.mock.clear_requests();
    env.engine(share()).sync_once().await.unwrap();
    assert!(no_doc_writes(&env.mock), "{:?}", env.mock.writes());
}

#[tokio::test]
async fn a_file_restored_after_this_devices_own_deletion_is_pushed_again() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/snippets/a.css", b"a {}\n");
    env.put_hidden(".obsidian/snippets/b.css", b"b {}\n");
    env.engine(share()).sync_once().await.unwrap();
    // Deleted here and pushed as a deletion.
    let path = env.vault().join(".obsidian/snippets/a.css");
    std::fs::remove_file(&path).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().deleted, 1);
    drop(e);
    assert_eq!(env.mock.doc(&id(".obsidian/snippets/a.css")).unwrap()["deleted"], true);
    // Restored as it was, from a backup: its mtime is older than the
    // deletion.
    env.write(".obsidian/snippets/a.css", "a {}\n");
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().pushed, 1, "{:?}", e.settings_report());
    let d = env.mock.doc(&id(".obsidian/snippets/a.css")).unwrap();
    assert!(d.get("deleted").is_none() || d["deleted"] == false, "{d}");
    assert_eq!(env.mock.content(&id(".obsidian/snippets/a.css")).unwrap(), b"a {}\n");
    drop(e);

    // A deletion another device made is not undone by an old file here.
    env.delete_hidden(".obsidian/snippets/b.css");
    let b = env.vault().join(".obsidian/snippets/b.css");
    env.engine(share()).sync_once().await.unwrap();
    assert!(!b.exists());
    env.write(".obsidian/snippets/b.css", "b {}\n");
    std::fs::File::options()
        .write(true)
        .open(&b)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().pushed, 0, "{:?}", e.settings_report());
}

#[tokio::test]
async fn a_missing_settings_folder_stops_the_pass() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/snippets/a.css", b"a {}\n");
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "dark"}));
    env.engine(share()).sync_once().await.unwrap();
    std::fs::remove_dir_all(env.vault().join(".obsidian")).unwrap();
    // A change on the server meanwhile is not taken either.
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "light"}));
    env.mock.clear_requests();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(
        r.stopped.as_deref(),
        Some(livesync_engine::settings::config_dir_missing(None).as_str())
    );
    assert_eq!((r.written, r.pushed, r.deleted), (0, 0, 0), "{r:?}");
    assert!(!env.vault().join(".obsidian").exists());
    assert!(no_doc_writes(&env.mock), "{:?}", env.mock.writes());
    drop(e);
    // Back: synced as before.
    std::fs::create_dir(env.vault().join(".obsidian")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().stopped, None);
    assert_eq!(env.json(".obsidian/app.json"), json!({"theme": "light"}));
}

#[tokio::test]
async fn a_file_that_went_missing_while_not_shared_is_never_deleted_remotely() {
    let env = Env::new().await;
    for f in ["a", "b", "c"] {
        env.put_hidden(&format!(".obsidian/snippets/{f}.css"), b"x {}\n");
    }
    env.engine(share()).sync_once().await.unwrap();
    // a gone while following, b while off; c shared throughout.
    let follow_a = || {
        Some(SettingsTable {
            follow: vec!["snippet/a.css".into()],
            ..table(Some(Mode::Share), &[], &[])
        })
    };
    std::fs::remove_file(env.vault().join(".obsidian/snippets/a.css")).unwrap();
    env.engine(follow_a()).sync_once().await.unwrap();
    let off_b = || Some(table(Some(Mode::Share), &["snippet/b.css"], &[]));
    env.engine(off_b()).sync_once().await.unwrap();
    std::fs::remove_file(env.vault().join(".obsidian/snippets/b.css")).unwrap();
    env.engine(off_b()).sync_once().await.unwrap();
    assert!(env.read(".obsidian/snippets/a.css").is_none());
    // Shared again, and c deleted now: only c's deletion is pushed.
    std::fs::remove_file(env.vault().join(".obsidian/snippets/c.css")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.deleted, 1, "{r:?}");
    assert_eq!(
        r.not_pushed
            .get(livesync_engine::settings::NOT_SEEN_SHARED)
            .map(|p| p.len()),
        Some(2),
        "{r:?}"
    );
    for (f, deleted) in [("a", false), ("b", false), ("c", true)] {
        let d = env.mock.doc(&id(&format!(".obsidian/snippets/{f}.css"))).unwrap();
        assert_eq!(d.get("deleted") == Some(&json!(true)), deleted, "{f}: {d}");
    }
}

#[tokio::test]
async fn a_remote_version_not_taken_here_is_one_reported_skip_not_a_retry() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "dark"}));
    let e = env.engine_with(share(), |c| c.max_size_mb = Some(1));
    e.sync_once().await.unwrap();
    drop(e);
    // Over the size limit on the server, and changed here.
    let big = json!({"theme": "dark", "pad": "x".repeat(2 << 20)});
    env.put_hidden_json(".obsidian/app.json", &big);
    std::thread::sleep(Duration::from_millis(20));
    env.write(".obsidian/app.json", &pretty(&json!({"theme": "light"})));
    let e = env.engine_with(share(), |c| c.max_size_mb = Some(1));
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert!(
        r.not_pushed
            .contains_key("the server's version is not taken here (over the size limit)"),
        "{r:?}"
    );
    assert!(!e.settings_pass_owed(), "a pass is owed again: {r:?}");
    assert_eq!(env.json(".obsidian/app.json"), json!({"theme": "light"}));
}

#[tokio::test]
async fn files_differing_only_in_case_are_reported_not_retried() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({}));
    env.write(".obsidian/snippets/Wide.css", "a {}\n");
    env.write(".obsidian/snippets/wide.css", "b {}\n");
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.pushed, 0, "{r:?}");
    let why: Vec<&String> = r
        .not_pushed
        .iter()
        .filter(|(w, _)| w.contains("differs only in case"))
        .flat_map(|(_, p)| p)
        .collect();
    assert_eq!(why.len(), 2, "{r:?}");
    assert!(!e.settings_pass_owed(), "a pass is owed again: {r:?}");
    assert!(env.mock.doc(&id(".obsidian/snippets/wide.css")).is_none());
    drop(e);
    // One goes: the other is pushed.
    std::fs::remove_file(env.vault().join(".obsidian/snippets/Wide.css")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().pushed, 1, "{:?}", e.settings_report());
}

#[tokio::test]
async fn a_file_turned_symlink_here_is_never_read_or_pushed() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/plugins/dev/main.js", b"remote();\n");
    env.put_hidden(".obsidian/snippets/x.css", b"x {}\n");
    env.engine(share()).sync_once().await.unwrap();
    // Both become links to files outside the vault, with other content.
    let checkout = env.dir.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("main.js"), "local();\n").unwrap();
    std::fs::remove_dir_all(env.vault().join(".obsidian/plugins/dev")).unwrap();
    std::os::unix::fs::symlink(&checkout, env.vault().join(".obsidian/plugins/dev")).unwrap();
    let outside = env.dir.path().join("outside.css");
    std::fs::write(&outside, "outside {}\n").unwrap();
    std::fs::remove_file(env.vault().join(".obsidian/snippets/x.css")).unwrap();
    std::os::unix::fs::symlink(&outside, env.vault().join(".obsidian/snippets/x.css")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!((r.pushed, r.deleted), (0, 0), "{r:?}");
    assert_eq!(r.not_pushed.get("a symlink here").map(|p| p.len()), Some(2), "{r:?}");
    assert_eq!(
        env.mock.content(&id(".obsidian/plugins/dev/main.js")).unwrap(),
        b"remote();\n"
    );
    assert_eq!(env.mock.content(&id(".obsidian/snippets/x.css")).unwrap(), b"x {}\n");
}

#[tokio::test]
async fn a_folder_turned_symlink_during_a_pass_is_neither_written_nor_removed_through() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/plugins/dev/main.js", b"v1();\n");
    env.put_hidden_json(".obsidian/plugins/dev/data.json", &json!({"a": 1}));
    let follow = || Some(table(Some(Mode::Follow), &[], &[]));
    env.engine(follow()).sync_once().await.unwrap();
    assert_eq!(env.read(".obsidian/plugins/dev/main.js").as_deref(), Some("v1();\n"));
    // On the server: a change to one file, a deletion of the other.
    env.put_hidden(".obsidian/plugins/dev/main.js", b"v2();\n");
    env.delete_hidden(".obsidian/plugins/dev/data.json");
    // After the first look and before the write, the folder becomes a link
    // to a checkout outside the vault (when the chunks are fetched).
    let dev = env.vault().join(".obsidian/plugins/dev");
    let checkout = env.dir.path().join("checkout");
    let (d, c) = (dev.clone(), checkout.clone());
    let done = std::sync::atomic::AtomicBool::new(false);
    env.mock.state.lock().unwrap().on_request = Some(std::sync::Arc::new(move |m: &str, p: &str| {
        if m == "POST" && p == "/db/_all_docs" && !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            std::fs::rename(&d, &c).unwrap();
            std::os::unix::fs::symlink(&c, &d).unwrap();
        }
    }));
    let e = env.engine(follow());
    e.sync_once().await.unwrap();
    env.mock.state.lock().unwrap().on_request = None;
    assert!(std::fs::symlink_metadata(&dev).unwrap().file_type().is_symlink());
    assert_eq!(
        std::fs::read_to_string(checkout.join("main.js")).unwrap(),
        "v1();\n",
        "written through a symlink"
    );
    assert!(checkout.join("data.json").exists(), "removed through a symlink");
    let r = e.settings_report();
    assert_eq!((r.written, r.removed), (0, 0), "{r:?}");
    assert_eq!(r.skipped.get("symlink").map(|p| p.len()), Some(2), "{r:?}");
}

#[tokio::test]
async fn a_push_that_meets_a_newer_revision_is_taken_first_not_forced() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"theme": "dark", "font": 1}));
    env.engine(share()).sync_once().await.unwrap();
    env.write(".obsidian/app.json", &pretty(&json!({"theme": "light", "font": 1})));
    // Another device writes between this device's read and its write.
    let weak = std::sync::Arc::downgrade(&env.mock.state);
    let theirs = {
        let chunked = chunk_file(
            ".obsidian/app.json",
            pretty(&json!({"theme": "dark", "font": 2})).as_bytes(),
            &SplitParams::default(),
        );
        let pieces: Vec<&str> = chunked.chunks.iter().map(|(_, d)| d.as_str()).collect();
        let children = env.mock.put_chunks(&pieces);
        let mut d = hidden_entry(".obsidian/app.json", &children, 1_795_000_000_000, chunked.size, true);
        d["_rev"] = json!(rev_of(&env.mock, ".obsidian/app.json"));
        d
    };
    let done = std::sync::atomic::AtomicBool::new(false);
    env.mock.state.lock().unwrap().on_request = Some(std::sync::Arc::new(move |m: &str, p: &str| {
        if m == "PUT" && p.contains("app.json") && !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            if let Some(st) = weak.upgrade() {
                let _ = st.lock().unwrap().write(theirs.clone());
            }
        }
    }));
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    env.mock.state.lock().unwrap().on_request = None;
    let r = e.settings_report();
    assert_eq!(r.pushed, 0, "{r:?}");
    assert!(r.not_pushed.contains_key("the remote changed; taken first"), "{r:?}");
    // Theirs stands, without a conflict.
    let tree = env.mock.state.lock().unwrap().trees[&id(".obsidian/app.json")].clone();
    assert!(tree.conflicts().is_empty());
    assert_eq!(
        content_json(&env.mock, ".obsidian/app.json"),
        json!({"theme": "dark", "font": 2})
    );
    drop(e);
    // The next sync takes theirs into the change here, and pushes the merge.
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(
        content_json(&env.mock, ".obsidian/app.json"),
        json!({"theme": "light", "font": 2})
    );
}

fn no_doc_writes(m: &Mock) -> bool {
    m.writes().iter().all(|(_, p)| p.contains("/_local/"))
}

#[tokio::test]
async fn share_pushes_no_churn() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/app.json", br#"{"a":1,"b":[1,2]}"#);
    env.put_hidden(".obsidian/snippets/x.css", b"x {}\n");
    env.engine(share()).sync_once().await.unwrap();
    // Obsidian rewrites the files without changing them: another layout, a
    // new mtime, the same value.
    env.write(
        ".obsidian/app.json",
        "{\n  \"b\": [\n    1,\n    2\n  ],\n  \"a\": 1\n}",
    );
    env.write(".obsidian/snippets/x.css", "x {}\n");
    let before = revisions(&env.mock);
    env.mock.clear_requests();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(revisions(&env.mock), before);
    assert!(no_doc_writes(&env.mock), "{:?}", env.mock.writes());
    assert_eq!(e.settings_report().pushed, 0);
}

#[tokio::test]
async fn a_concurrent_remote_change_is_taken_not_overwritten() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1, "b": 1}));
    env.engine(share()).sync_once().await.unwrap();
    env.write(".obsidian/app.json", &pretty(&json!({"a": 2, "b": 1})));
    // Another device changes the file after this one listed the remote and
    // before it writes: the push must not land on top of it.
    let chunked = chunk_file(".obsidian/app.json", br#"{"a":1,"b":3}"#, &SplitParams::default());
    let pieces: Vec<&str> = chunked.chunks.iter().map(|(_, d)| d.as_str()).collect();
    let children = env.mock.put_chunks(&pieces);
    let other = hidden_entry(".obsidian/app.json", &children, 1_790_000_000_000, chunked.size, true);
    env.mock
        .state
        .lock()
        .unwrap()
        .edit_before_get
        .insert(id(".obsidian/app.json"), other);
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    drop(e);
    assert!(r.not_pushed.contains_key("the remote changed; taken first"), "{r:?}");
    // The other device's revision stands, unbranched.
    let tree = env.mock.state.lock().unwrap().trees[&id(".obsidian/app.json")].clone();
    assert!(tree.conflicts().is_empty());
    assert_eq!(content_json(&env.mock, ".obsidian/app.json"), json!({"a": 1, "b": 3}));
    // The next sync takes it (merged with the local change) and gives the merge.
    env.engine(share()).sync_once().await.unwrap();
    assert_eq!(env.json(".obsidian/app.json"), json!({"a": 2, "b": 3}));
    assert_eq!(content_json(&env.mock, ".obsidian/app.json"), json!({"a": 2, "b": 3}));
    let tree = env.mock.state.lock().unwrap().trees[&id(".obsidian/app.json")].clone();
    assert!(tree.conflicts().is_empty());
}

#[tokio::test]
async fn nothing_is_pushed_onto_open_conflicts() {
    let env = Env::new().await;
    let r1 = env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.engine(share()).sync_once().await.unwrap();
    // A second leaf beside the winner (two plugin devices edited at once).
    let mut branch = env.mock.doc(&id(".obsidian/app.json")).unwrap();
    branch["_rev"] = json!("1-0000");
    branch["_revisions"] = json!({"start": 1, "ids": ["0000"]});
    env.mock.state.lock().unwrap().import(branch);
    assert_eq!(rev_of(&env.mock, ".obsidian/app.json"), r1);
    assert_eq!(
        env.mock.state.lock().unwrap().trees[&id(".obsidian/app.json")]
            .conflicts()
            .len(),
        1
    );
    env.write(".obsidian/app.json", &pretty(&json!({"a": 2})));
    let before = revisions(&env.mock);
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(revisions(&env.mock), before);
    assert_eq!(
        e.settings_report()
            .not_pushed
            .get("open conflicts on the remote")
            .map(|p| p.len()),
        Some(1)
    );
}

#[tokio::test]
async fn files_without_a_base_are_never_deleted_or_revived() {
    let env = Env::new().await;
    // Present on the remote, never here: nothing to delete.
    env.put_hidden_json(".obsidian/hotkeys.json", &json!({"k": 1}));
    // Deleted on the remote before this device met it, present here: kept
    // here, not pushed back over the deletion.
    env.put_hidden_json(".obsidian/graph.json", &json!({"g": 1}));
    env.delete_hidden(".obsidian/graph.json");
    env.write(".obsidian/graph.json", &pretty(&json!({"g": 2})));
    let e = env.engine(Some(table(Some(Mode::Share), &["config/hotkeys.json"], &[])));
    e.sync_once().await.unwrap();
    assert!(env.read(".obsidian/hotkeys.json").is_none());
    assert_eq!(
        env.mock.doc(&id(".obsidian/hotkeys.json")).unwrap()["deleted"],
        Value::Null
    );
    assert_eq!(env.mock.doc(&id(".obsidian/graph.json")).unwrap()["deleted"], true);
    assert_eq!(env.json(".obsidian/graph.json"), json!({"g": 2}));
    let r = e.settings_report();
    assert_eq!((r.pushed, r.deleted), (0, 0), "{r:?}");
    drop(e);
    // Changed here after the deletion was taken: then it is pushed.
    std::thread::sleep(Duration::from_millis(20));
    env.write(".obsidian/graph.json", &pretty(&json!({"g": 3})));
    env.engine(share()).sync_once().await.unwrap();
    assert_eq!(content_json(&env.mock, ".obsidian/graph.json"), json!({"g": 3}));
}

#[tokio::test]
async fn never_synced_paths_are_never_pushed_even_by_publish() {
    let env = Env::new().await;
    for (p, c) in [
        (".obsidian/workspace.json", "{}"),
        (".obsidian/workspace-mobile.json", "{}"),
        (
            ".obsidian/plugins/obsidian-livesync/data.json",
            "{\"couchDB_PASSWORD\":\"x\"}",
        ),
        (".obsidian/plugins/obsidian-livesync/main.js", "x"),
        (".obsidian/plugins/dv/node_modules/a.js", "x"),
        (".obsidian/plugins/dv/.git/config", "x"),
        (".obsidian/app.json", "{}"),
    ] {
        env.write(p, c);
    }
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().pushed, 1);
    drop(e);
    let r = env.engine(share()).settings_publish(false).await.unwrap();
    assert!(r.published.is_empty(), "{r:?}");
    let ids: Vec<String> = revisions(&env.mock)
        .into_keys()
        .filter(|k| k.starts_with("i:"))
        .collect();
    assert_eq!(ids, vec![id(".obsidian/app.json")]);
}

#[tokio::test]
async fn a_list_whose_projection_hides_a_plugin_is_never_pushed() {
    let env = Env::new().await;
    env.put_hidden_json(
        ".obsidian/community-plugins.json",
        &json!(["obsidian-livesync", "dataview"]),
    );
    env.engine(share()).sync_once().await.unwrap();
    let before = rev_of(&env.mock, ".obsidian/community-plugins.json");
    for local in [json!(["dataview", "calendar"]), json!(["obsidian-livesync"]), json!([])] {
        env.write(".obsidian/community-plugins.json", &pretty(&local));
        let e = env.engine(share());
        e.sync_once().await.unwrap();
        assert!(e
            .settings_report()
            .not_pushed
            .keys()
            .any(|k| k.contains("hides 1 plugin")));
        drop(e);
        let r = env.engine(share()).settings_publish(false).await.unwrap();
        assert!(r.published.is_empty() && r.pushed == 0, "{r:?}");
        assert_eq!(rev_of(&env.mock, ".obsidian/community-plugins.json"), before);
    }
    // Removed here: the list is never deleted remotely.
    std::fs::remove_file(env.vault().join(".obsidian/community-plugins.json")).unwrap();
    env.engine(share()).sync_once().await.unwrap();
    assert_eq!(rev_of(&env.mock, ".obsidian/community-plugins.json"), before);

    // A plugin off here hides it too, whatever the default mode.
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/community-plugins.json", &json!(["git", "dataview"]));
    let t = || Some(table(Some(Mode::Share), &["plugin/git"], &["config/*"]));
    env.engine(t()).sync_once().await.unwrap();
    let before = rev_of(&env.mock, ".obsidian/community-plugins.json");
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["dataview", "tasks"])),
    );
    env.engine(t()).sync_once().await.unwrap();
    assert_eq!(rev_of(&env.mock, ".obsidian/community-plugins.json"), before);

    // Hiding nothing: the list is pushed.
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/community-plugins.json", &json!(["dataview"]));
    env.engine(share()).sync_once().await.unwrap();
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["dataview", "tasks"])),
    );
    env.engine(share()).sync_once().await.unwrap();
    assert_eq!(
        content_json(&env.mock, ".obsidian/community-plugins.json"),
        json!(["dataview", "tasks"])
    );
}

#[tokio::test]
async fn a_sync_never_creates_or_revives_the_plugin_list() {
    // None on the server: not created.
    let env = Env::new().await;
    env.write(".obsidian/community-plugins.json", &pretty(&json!(["dataview"])));
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert!(
        r.not_pushed
            .contains_key(livesync_engine::settings::NOT_CREATED_BY_SYNC),
        "{r:?}"
    );
    assert!(env.mock.doc(&id(".obsidian/community-plugins.json")).is_none());
    drop(e);
    // Only publish creates it, and its dry run says so first.
    let r = env.engine(share()).settings_publish(true).await.unwrap();
    assert_eq!(
        r.published,
        vec![(".obsidian/community-plugins.json".to_string(), "create".to_string())]
    );
    assert!(env.mock.doc(&id(".obsidian/community-plugins.json")).is_none());
    let r = env.engine(share()).settings_publish(false).await.unwrap();
    assert_eq!(r.pushed, 1, "{r:?}");
    assert_eq!(
        content_json(&env.mock, ".obsidian/community-plugins.json"),
        json!(["dataview"])
    );

    // Deleted on the server, then edited here: not revived by a sync.
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/community-plugins.json", &json!(["dataview"]));
    env.engine(share()).sync_once().await.unwrap();
    env.delete_hidden(".obsidian/community-plugins.json");
    env.engine(share()).sync_once().await.unwrap();
    std::thread::sleep(Duration::from_millis(20));
    env.write(
        ".obsidian/community-plugins.json",
        &pretty(&json!(["dataview", "tasks"])),
    );
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().pushed, 0, "{:?}", e.settings_report());
    assert_eq!(
        env.mock.doc(&id(".obsidian/community-plugins.json")).unwrap()["deleted"],
        true
    );
}

#[tokio::test]
async fn pull_only_never_pushes_settings() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.engine(share()).pull_once().await.unwrap();
    env.write(".obsidian/app.json", &pretty(&json!({"a": 2})));
    env.write(".obsidian/snippets/n.css", "n\n");
    let before = revisions(&env.mock);
    env.mock.clear_requests();
    env.engine(share()).pull_once().await.unwrap();
    // The pull-only daemon, with the watcher on.
    let e = env.engine_with(share(), |c| c.watch = true);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let d = e.clone();
    let task = tokio::spawn(async move { d.daemon_pull_only(rx).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    env.write(".obsidian/snippets/m.css", "m\n");
    tokio::time::sleep(Duration::from_millis(400)).await;
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(revisions(&env.mock), before);
    assert!(no_doc_writes(&env.mock), "{:?}", env.mock.writes());
}

#[tokio::test]
async fn publish_replaces_the_remote_for_share_items_only() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"stale": true}));
    env.put_hidden(".obsidian/snippets/a.css", b"stale\n");
    env.put_hidden(".obsidian/snippets/same.css", b"same\n");
    env.put_hidden(".obsidian/snippets/remote-only.css", b"r\n");
    env.put_hidden_json(".obsidian/hotkeys.json", &json!({"stale": true}));
    env.write(".obsidian/app.json", &pretty(&json!({"fresh": true})));
    env.write(".obsidian/snippets/a.css", "fresh\n");
    env.write(".obsidian/snippets/same.css", "same\n");
    env.write(".obsidian/snippets/b.css", "new\n");
    env.write(".obsidian/hotkeys.json", &pretty(&json!({"fresh": true})));
    let t = || Some(table(Some(Mode::Follow), &[], &["config/app.json", "snippet/*"]));
    // A device that synced with every setting off (nothing taken).
    env.engine(Some(table(Some(Mode::Off), &[], &[])))
        .sync_once()
        .await
        .unwrap();
    let before = revisions(&env.mock);
    let r = env.engine(t()).settings_publish(true).await.unwrap();
    assert_eq!(
        r.published,
        vec![
            (".obsidian/app.json".to_string(), "replace".to_string()),
            (".obsidian/snippets/a.css".to_string(), "replace".to_string()),
            (".obsidian/snippets/b.css".to_string(), "create".to_string()),
        ]
    );
    assert_eq!(revisions(&env.mock), before, "a dry run writes nothing");
    let r = env.engine(t()).settings_publish(false).await.unwrap();
    assert_eq!(r.pushed, 3, "{r:?}");
    assert_eq!(content_json(&env.mock, ".obsidian/app.json"), json!({"fresh": true}));
    assert_eq!(env.mock.content(&id(".obsidian/snippets/a.css")).unwrap(), b"fresh\n");
    assert_eq!(env.mock.content(&id(".obsidian/snippets/b.css")).unwrap(), b"new\n");
    // Follow items, the same file and remote-only files are left alone.
    assert_eq!(
        content_json(&env.mock, ".obsidian/hotkeys.json"),
        json!({"stale": true})
    );
    assert_eq!(
        env.mock.doc(&id(".obsidian/snippets/remote-only.css")).unwrap()["deleted"],
        Value::Null
    );
    let after = revisions(&env.mock);
    assert_eq!(
        after[&id(".obsidian/snippets/same.css")],
        before[&id(".obsidian/snippets/same.css")]
    );
    // The local files are as they were (publish takes nothing).
    assert_eq!(env.json(".obsidian/hotkeys.json"), json!({"fresh": true}));
}

#[tokio::test]
async fn a_json_stored_as_plain_is_updated_as_newnote() {
    let env = Env::new().await;
    let text = "{\"legacy\":true}";
    let children = env.mock.put_chunks(&[text]);
    let mut doc = hidden_entry(".obsidian/types.json", &children, 5, text.len() as u64, true);
    doc["type"] = json!("plain");
    doc["ctime"] = json!(1_600_000_000_000i64);
    env.mock.put(doc);
    env.engine(share()).sync_once().await.unwrap();
    env.write(".obsidian/types.json", &pretty(&json!({"legacy": false})));
    env.engine(share()).sync_once().await.unwrap();
    let d = env.mock.doc(&id(".obsidian/types.json")).unwrap();
    assert_eq!(d["type"], "newnote");
    assert_eq!(d["ctime"], 1_600_000_000_000i64);
    assert_eq!(
        content_json(&env.mock, ".obsidian/types.json"),
        json!({"legacy": false})
    );
}

#[tokio::test]
async fn mass_deletions_are_held() {
    let env = Env::new().await;
    for i in 0..8 {
        env.put_hidden(&format!(".obsidian/snippets/s{i}.css"), b"s\n");
    }
    env.engine(share()).sync_once().await.unwrap();
    std::fs::remove_dir_all(env.vault().join(".obsidian")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().deleted, 0);
    drop(e);
    assert!(env.mock.doc(&id(".obsidian/snippets/s0.css")).unwrap()["deleted"].is_null());
    // `.obsidian/` there, most of the files gone at once: held too.
    for i in 0..8 {
        env.write(&format!(".obsidian/snippets/s{i}.css"), "s\n");
    }
    for i in 0..7 {
        std::fs::remove_file(env.vault().join(format!(".obsidian/snippets/s{i}.css"))).unwrap();
    }
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.deleted, 0, "{r:?}");
    assert_eq!(
        r.not_pushed
            .iter()
            .find(|(k, _)| k.starts_with("deletion held: 7 of 8 shared files missing here at once"))
            .map(|(_, p)| p.len()),
        Some(7),
        "{r:?}"
    );
    drop(e);
    // A few at a time: pushed.
    for i in 2..7 {
        env.write(&format!(".obsidian/snippets/s{i}.css"), "s\n");
    }
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().deleted, 2);
}

#[tokio::test]
async fn deletions_are_held_against_the_files_shared_before_the_pass() {
    // Six of eight shared files missing here, while the server brings ten
    // new ones that the same pass takes: still six of eight.
    let env = Env::new().await;
    for i in 0..8 {
        env.put_hidden(&format!(".obsidian/snippets/s{i}.css"), b"s\n");
    }
    env.engine(share()).sync_once().await.unwrap();
    let fresh: Vec<Value> = (0..10)
        .map(|i| {
            let path = format!(".obsidian/snippets/n{i}.css");
            let c = chunk_file(&path, b"n\n", &SplitParams::default());
            let pieces: Vec<&str> = c.chunks.iter().map(|(_, d)| d.as_str()).collect();
            hidden_entry(&path, &env.mock.put_chunks(&pieces), 1, c.size, true)
        })
        .collect();
    for i in 0..6 {
        std::fs::remove_file(env.vault().join(format!(".obsidian/snippets/s{i}.css"))).unwrap();
    }
    // The new documents land just before the share pass lists the server
    // (the second listing of the sync), so its own take step meets them.
    let weak = std::sync::Arc::downgrade(&env.mock.state);
    let listings = std::sync::atomic::AtomicUsize::new(0);
    env.mock.state.lock().unwrap().on_request = Some(std::sync::Arc::new(move |m: &str, p: &str| {
        if m == "GET" && p == "/db/_all_docs" && listings.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            if let Some(st) = weak.upgrade() {
                let mut st = st.lock().unwrap();
                for d in &fresh {
                    let _ = st.write(d.clone());
                }
            }
        }
    }));
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    env.mock.state.lock().unwrap().on_request = None;
    let r = e.settings_report();
    assert_eq!(r.written, 10, "the new files were taken in the pass: {r:?}");
    assert_eq!(r.deleted, 0, "{r:?}");
    assert!(
        r.not_pushed.keys().any(|k| k.starts_with("deletion held: 6 of 8 ")),
        "{r:?}"
    );
    drop(e);

    // More than ten at once: held, however many are shared.
    let env = Env::new().await;
    for i in 0..40 {
        env.put_hidden(&format!(".obsidian/snippets/s{i}.css"), b"s\n");
    }
    env.engine(share()).sync_once().await.unwrap();
    for i in 0..11 {
        std::fs::remove_file(env.vault().join(format!(".obsidian/snippets/s{i}.css"))).unwrap();
    }
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.deleted, 0, "{r:?}");
    assert!(
        r.not_pushed
            .keys()
            .any(|k| k.starts_with("deletion held: 11 of 40 ") && k.contains("--allow-mass-delete")),
        "{r:?}"
    );
    drop(e);
    // Released as the note mass-delete stop is: allowed for one run.
    let e = env.engine_with(share(), |c| c.allow_mass_delete = true);
    e.sync_once().await.unwrap();
    assert_eq!(e.settings_report().deleted, 11);
    assert_eq!(env.mock.doc(&id(".obsidian/snippets/s0.css")).unwrap()["deleted"], true);
}

#[tokio::test]
async fn a_tombstone_is_not_revived_by_a_file_this_device_never_had() {
    let env = Env::new().await;
    env.put_hidden(".obsidian/snippets/z.css", b"z\n");
    env.mock
        .put(json!({"_id": id(".obsidian/snippets/z.css"), "_deleted": true}));
    env.write(".obsidian/snippets/z.css", "mine\n");
    let before = revisions(&env.mock);
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!(r.pushed, 0, "{r:?}");
    assert!(r.not_pushed.contains_key("deleted on the server"), "{r:?}");
    assert_eq!(
        revisions(&env.mock)[&id(".obsidian/snippets/z.css")],
        before[&id(".obsidian/snippets/z.css")]
    );
    assert_eq!(env.read(".obsidian/snippets/z.css").unwrap(), "mine\n");
}

#[tokio::test]
async fn the_daemon_gives_settings_changes_and_the_workspace_never_wakes_it() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"v": 1}));
    let e = env.engine_with(share(), |c| c.watch = true);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let d = e.clone();
    let task = tokio::spawn(async move { d.run(rx).await });
    async fn until(f: impl Fn() -> bool, what: &str) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out: {what}");
    }
    until(|| env.read(".obsidian/app.json").is_some(), "taken").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let passes = e.settings_report().passes;
    env.write(".obsidian/workspace.json", "{\"x\":1}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(e.settings_report().passes, passes, "the workspace woke a settings pass");
    env.write(".obsidian/app.json", &pretty(&json!({"v": 2})));
    let pushed = || {
        env.mock
            .content(&id(".obsidian/app.json"))
            .is_some_and(|c| serde_json::from_slice::<Value>(&c).ok() == Some(json!({"v": 2})))
    };
    until(pushed, "pushed").await;
    assert!(env.mock.doc(&id(".obsidian/workspace.json")).is_none());
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_ignore_file_that_names_the_config_folder_is_reported_with_its_line() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    env.put_hidden(".obsidian/snippets/x.css", b"x\n");
    env.write(".gitignore", "node_modules/\n.obsidian/\n");
    let e = env.engine_with(share(), |c| {
        c.use_ignore_files = true;
        c.ignore_files = vec![".gitignore".into()];
    });
    let rep = e.sync_once().await.unwrap();
    assert!(env.read(".obsidian/app.json").is_none());
    let s = rep.pull.settings.expect("a settings report");
    let (by, paths) = s.ignored.iter().next().expect("ignored, with why");
    assert!(by.starts_with(".gitignore:2:.obsidian/"), "{by}");
    assert_eq!(paths.len(), 2, "{paths:?}");
    // The status says so too, from the index.
    let st = e.status().unwrap().settings.expect("settings in the status");
    assert!(st.last.ignored.keys().any(|k| k.starts_with(".gitignore:2:")), "{st:?}");
    assert!(st.last_pass_ms.is_some());
    // Without a table: no settings report at all.
    drop(e);
    let rep = env.engine(None).sync_once().await.unwrap();
    assert!(rep.pull.settings.is_none());
}

#[tokio::test]
async fn the_status_tells_settings_written_after_obsidian_last_saved_its_workspace() {
    let env = Env::new().await;
    env.write(".obsidian/workspace.json", "{}");
    std::thread::sleep(Duration::from_millis(20));
    env.put_hidden_json(".obsidian/app.json", &json!({"a": 1}));
    let e = env.engine(Some(table(None, &[], &[])));
    e.pull_once().await.unwrap();
    let st = e.status().unwrap().settings.unwrap();
    assert!(st.changed_since_obsidian, "{st:?}");
    assert_eq!(st.last.written, 1);
    // Obsidian ran since and saved its workspace.
    std::thread::sleep(Duration::from_millis(20));
    env.write(".obsidian/workspace.json", "{\"x\":1}");
    assert!(!e.status().unwrap().settings.unwrap().changed_since_obsidian);
}

/// What lsync pushed, for upstream to read (`tools/golden/hidden-verify.mjs`).
/// Not in the gate; run by hand:
///
/// ```sh
/// LSYNC_HIDDEN_EXPORT=$PWD/target/hidden-export.json \
///   cargo test -p livesync-engine --test settings -- --ignored hidden_export
/// node tools/golden/hidden-verify.mjs target/hidden-export.json
/// ```
#[tokio::test]
#[ignore = "writes a file for tools/golden/hidden-verify.mjs; run by hand"]
async fn hidden_export() {
    let out = std::env::var("LSYNC_HIDDEN_EXPORT").expect("LSYNC_HIDDEN_EXPORT=<file>");
    let env = Env::new().await;
    // Stored before: a JSON as an older plugin stored it (`plain`), and a
    // snippet this device deletes.
    let text = "{\"legacy\":true}";
    let children = env.mock.put_chunks(&[text]);
    let mut doc = hidden_entry(".obsidian/types.json", &children, 5, text.len() as u64, true);
    doc["type"] = json!("plain");
    env.mock.put(doc);
    env.put_hidden(".obsidian/snippets/old.css", b"old {}\n");
    env.engine(share()).sync_once().await.unwrap();
    // This device's files: JSON, text with non-ASCII, a binary, an update, a deletion.
    let binary: Vec<u8> = (0..3000u32).map(|i| (i * 7919 % 251) as u8).collect();
    env.write(
        ".obsidian/app.json",
        &pretty(&json!({"theme": "obsidian", "nested": {"a": [1, 2]}})),
    );
    env.write(
        ".obsidian/snippets/wide.css",
        "/* bred – søk */\n.wide { max-width: 100%; }\n",
    );
    let font = env.vault().join(".obsidian/themes/T/font.woff2");
    std::fs::create_dir_all(font.parent().unwrap()).unwrap();
    std::fs::write(&font, &binary).unwrap();
    env.write(".obsidian/types.json", &pretty(&json!({"legacy": false})));
    std::fs::remove_file(env.vault().join(".obsidian/snippets/old.css")).unwrap();
    let e = env.engine(share());
    e.sync_once().await.unwrap();
    let r = e.settings_report();
    assert_eq!((r.pushed, r.deleted), (4, 1), "{r:?}");

    let b64 = |b: &[u8]| livesync_model::codec::base64_encode(b);
    let expected = vec![
        (
            ".obsidian/app.json",
            std::fs::read(env.vault().join(".obsidian/app.json")).unwrap(),
            "newnote",
            false,
        ),
        (
            ".obsidian/snippets/wide.css",
            std::fs::read(env.vault().join(".obsidian/snippets/wide.css")).unwrap(),
            "plain",
            false,
        ),
        (".obsidian/themes/T/font.woff2", binary.clone(), "newnote", false),
        (
            ".obsidian/types.json",
            std::fs::read(env.vault().join(".obsidian/types.json")).unwrap(),
            "newnote",
            false,
        ),
        (".obsidian/snippets/old.css", vec![], "plain", true),
    ];
    let st = env.mock.state.lock().unwrap();
    let mut docs = serde_json::Map::new();
    let mut chunks = serde_json::Map::new();
    for (path, ..) in &expected {
        let id = id(path);
        let d = st.docs[&id].clone();
        for c in d["children"].as_array().unwrap() {
            let c = c.as_str().unwrap();
            chunks.insert(c.into(), json!(st.chunk_data(c).unwrap()));
        }
        docs.insert(id, d);
    }
    let export = json!({
        "caseInsensitive": true,
        "docs": docs,
        "chunks": chunks,
        "expected": expected.iter().map(|(p, bytes, t, del)| json!({
            "path": p, "base64": b64(bytes), "type": t, "deleted": del,
        })).collect::<Vec<_>>(),
    });
    std::fs::write(&out, serde_json::to_vec_pretty(&export).unwrap()).unwrap();
    eprintln!("wrote {out}");
}
