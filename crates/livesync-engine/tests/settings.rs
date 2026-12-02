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

    let t = table(Some(Mode::Follow), &[], &["snippet/*"]);
    with.engine(Some(t)).sync_once().await.unwrap();
    without.engine(None).sync_once().await.unwrap();

    // Taken: the settings, the snippet (share waits for the pushing half).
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

    // A second sync after local edits under `.obsidian/` pushes nothing either.
    with.write(
        ".obsidian/app.json",
        &pretty(&json!({"theme": "light", "fontSize": 16})),
    );
    with.write(".obsidian/snippets/new.css", "a {}\n");
    with.mock.clear_requests();
    let e = with.engine(Some(table(Some(Mode::Share), &[], &[])));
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
async fn remote_deletions_remove_the_local_file() {
    let env = Env::new().await;
    env.put_hidden_json(".obsidian/plugins/old/data.json", &json!({"a": 1}));
    env.put_hidden(".obsidian/plugins/old/main.js", b"old();\n");
    env.put_hidden_json(".obsidian/core-plugins.json", &json!({"sync": false}));
    let t = || Some(table(None, &[], &[]));
    env.engine(t()).pull_once().await.unwrap();
    assert!(env.read(".obsidian/plugins/old/main.js").is_some());
    // An override here, then removed there.
    env.write(".obsidian/plugins/old/data.json", &pretty(&json!({"a": 2})));
    env.delete_hidden(".obsidian/plugins/old/main.js");
    env.delete_hidden(".obsidian/plugins/old/data.json");
    // Gone without a trace (a hard deletion): the same.
    env.mock
        .put(json!({"_id": hidden_doc_id(".obsidian/core-plugins.json", true), "_deleted": true}));
    let e = env.engine(t());
    e.pull_once().await.unwrap();
    assert!(!env.vault().join(".obsidian/plugins/old").exists());
    assert!(env.read(".obsidian/core-plugins.json").is_none());
    assert_eq!(e.settings_report().removed, 3);
    let kept = env.kept();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, ".obsidian/plugins/old/data.json");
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
    assert_eq!(r.skipped.get("symlink"), Some(&3), "{r:?}");
    assert_eq!(r.skipped.get("off"), Some(&1), "{r:?}");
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
    assert_eq!(e.settings_report().skipped.get("ignore-regex"), Some(&1));
}
