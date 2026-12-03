//! `lsync settings` through the binary, on the engine's mock CouchDB: a
//! vault imported from the plugin's file turns settings sync on, takes and
//! gives with `lsync sync`, and publishes. The plugin's own data (its
//! credentials) is never pushed.

#[path = "../../livesync-engine/tests/common/mod.rs"]
mod common;

use common::{Mock, DB};
use livesync_model::hidden::{hidden_doc_id, hidden_entry};
use livesync_model::splitter::{chunk_file, SplitParams};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Machine {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Machine {
    fn new() -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for d in ["home", "config", "state", "run"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Machine { _dir: dir, root }
    }

    fn vault(&self) -> PathBuf {
        self.root.join("Notes")
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.vault().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.vault().join(rel)).ok()
    }

    fn code(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_lsync"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("LSYNC_RUNTIME_DIR", self.root.join("run"))
            .env("RUST_LOG", "warn")
            .current_dir(&self.root)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (code, out, err) = self.code(args);
        assert_eq!(code, 0, "lsync {args:?}:\n{out}\n{err}");
        out
    }

    /// The plugin's data.json in the vault (the plugin not enabled), imported.
    fn import(&self, mock: &Mock) {
        let data = json!({
            "settingVersion": 10, "remoteType": "", "configPassphraseStore": "",
            "couchDB_URI": mock.url, "couchDB_USER": "u", "couchDB_PASSWORD": "synthetic-pw",
            "couchDB_DBNAME": DB, "encryptedCouchDBConnection": "", "remoteConfigurations": {},
            "activeConfigurationId": "", "encrypt": false, "usePathObfuscation": false,
            "hashAlg": "xxhash64", "syncIgnoreRegEx": "", "syncOnlyRegEx": "", "useIgnoreFiles": false,
            "ignoreFiles": ".gitignore"
        });
        self.write(".obsidian/plugins/obsidian-livesync/data.json", &data.to_string());
        let p = self.vault().join(".obsidian/plugins/obsidian-livesync/data.json");
        let out = self.ok(&["import", p.to_str().unwrap(), "--name", "notes"]);
        assert!(out.contains("added vault notes"), "{out}");
    }
}

fn put_hidden(mock: &Mock, path: &str, text: &str) {
    let c = chunk_file(
        path,
        text.as_bytes(),
        &SplitParams::from_tweaks(common::preferred().as_object().unwrap()),
    );
    let pieces: Vec<&str> = c.chunks.iter().map(|(_, d)| d.as_str()).collect();
    let children = mock.put_chunks(&pieces);
    mock.put(hidden_entry(path, &children, 1_790_000_000_000, c.size, true));
}

fn remote_json(mock: &Mock, path: &str) -> Value {
    serde_json::from_slice(&mock.content(&hidden_doc_id(path, true)).unwrap()).unwrap()
}

fn hidden_ids(mock: &Mock) -> Vec<String> {
    let st = mock.state.lock().unwrap();
    st.trees.keys().filter(|k| k.starts_with("i:")).cloned().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_sync_through_the_cli() {
    let mock = Mock::start().await;
    put_hidden(&mock, ".obsidian/app.json", r#"{"theme":"dark"}"#);
    put_hidden(&mock, ".obsidian/snippets/wide.css", "wide {}\n");
    let m = Machine::new();
    m.import(&mock);

    // Without a table, `.obsidian/` is left alone.
    m.ok(&["--vault", "notes", "sync"]);
    assert!(m.read(".obsidian/app.json").is_none());

    // On, following: taken; nothing pushed.
    let out = m.ok(&["--vault", "notes", "settings", "set", "follow"]);
    assert!(out.contains("settings sync is on"), "{out}");
    m.ok(&["--vault", "notes", "sync"]);
    assert_eq!(m.read(".obsidian/app.json").as_deref(), Some(r#"{"theme":"dark"}"#));
    assert_eq!(m.read(".obsidian/snippets/wide.css").as_deref(), Some("wide {}\n"));
    m.write(".obsidian/app.json", "{\n  \"theme\": \"light\"\n}");
    m.write(".obsidian/snippets/mine.css", "mine {}\n");
    m.ok(&["--vault", "notes", "sync"]);
    assert_eq!(remote_json(&mock, ".obsidian/app.json"), json!({"theme": "dark"}));
    assert_eq!(hidden_ids(&mock).len(), 2);

    // What the user sees: the override, and a snippet to push once shared.
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(ls.contains("config/app.json") && ls.contains("local override"), "{ls}");
    let st = m.ok(&["--vault", "notes", "status"]);
    assert!(st.contains("settings        last pass"), "{st}");
    // The last pass changed nothing; the one before took two files.
    assert!(st.contains("last change") && st.contains("2 taken"), "{st}");
    let v: Value = serde_json::from_str(&m.ok(&["--vault", "notes", "status", "--json"])).unwrap();
    assert!(v["settings"]["last_pass_ms"].is_i64(), "{v}");

    // Snippets shared: the new one is pushed, the follow override is not.
    let out = m.ok(&["--vault", "notes", "settings", "set", "share", "snippet/*"]);
    assert!(
        out.contains("snippet/*: share (taken from the server, and what changes here is pushed"),
        "{out}"
    );
    assert!(
        out.contains("the next sync pushes 1 file(s) that differ from the server's:")
            && out.contains("  .obsidian/snippets/mine.css  (to push)"),
        "{out}"
    );
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(ls.contains("snippet/mine.css") && ls.contains("to push"), "{ls}");
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("  settings         1 pushed"), "{out}");
    assert_eq!(
        mock.content(&hidden_doc_id(".obsidian/snippets/mine.css", true))
            .unwrap(),
        b"mine {}\n"
    );
    assert_eq!(remote_json(&mock, ".obsidian/app.json"), json!({"theme": "dark"}));

    // Publish app.json: the dry run lists it, the real one replaces it.
    m.ok(&["--vault", "notes", "settings", "set", "share", "config/app.json"]);
    let out = m.ok(&["--vault", "notes", "settings", "publish", "--dry-run"]);
    assert!(out.contains("replace  .obsidian/app.json"), "{out}");
    assert_eq!(remote_json(&mock, ".obsidian/app.json"), json!({"theme": "dark"}));
    let out = m.ok(&["--vault", "notes", "settings", "publish"]);
    assert!(out.contains("published 1 file(s)"), "{out}");
    assert_eq!(remote_json(&mock, ".obsidian/app.json"), json!({"theme": "light"}));

    // The server has no plugin list: a sync never creates it, publish does
    // and says what that means for plugin devices.
    m.write(".obsidian/community-plugins.json", "[\n  \"dataview\"\n]");
    m.ok(&[
        "--vault",
        "notes",
        "settings",
        "set",
        "share",
        "config/community-plugins.json",
    ]);
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("a sync never creates one"), "{out}");
    assert!(!hidden_ids(&mock).iter().any(|id| id.contains("community-plugins")));
    for args in [
        &["--vault", "notes", "settings", "publish", "--dry-run"][..],
        &["--vault", "notes", "settings", "publish"],
    ] {
        let out = m.ok(args);
        assert!(
            out.contains("A plugin device with Hidden File Sync applies this list as it is")
                && out.contains("does not enable LiveSync"),
            "{out}"
        );
    }
    assert_eq!(
        remote_json(&mock, ".obsidian/community-plugins.json"),
        json!(["dataview"])
    );

    // A plugin off: its data is a separate item, and the note says so.
    let out = m.ok(&["--vault", "notes", "settings", "set", "off", "plugin/obsidian-git"]);
    assert!(
        out.contains("note: plugin/obsidian-git is off, but the plugin's data.json is a separate item (plugin-data/obsidian-git)"),
        "{out}"
    );
    let out = m.ok(&["--vault", "notes", "settings", "set", "off", "plugin-data/obsidian-git"]);
    assert!(!out.contains("note:"), "{out}");

    // An item off here is still listed, from what the server had.
    put_hidden(&mock, ".obsidian/themes/T/theme.css", "t {}\n");
    let out = m.ok(&["--vault", "notes", "settings", "set", "off", "theme/*"]);
    assert!(!out.contains("note:"), "{out}");
    m.ok(&["--vault", "notes", "sync"]);
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(
        ls.contains("theme/T") && ls.contains("off: not read or written here"),
        "{ls}"
    );
    assert!(ls.contains("the server's settings as of the last sync"), "{ls}");
    assert!(m.read(".obsidian/themes/T/theme.css").is_none());
    // Patterns that cannot take effect say so.
    let out = m.ok(&["--vault", "notes", "settings", "set", "follow", "theme/T"]);
    assert!(out.contains("note: theme/T stays off"), "{out}");
    let out = m.ok(&["--vault", "notes", "settings", "set", "share", "config/workspace.json"]);
    assert!(out.contains("note: config/workspace.json is never synced"), "{out}");
    let (code, _, err) = m.code(&["--vault", "notes", "settings", "set", "shar"]);
    assert_ne!(code, 0);
    assert!(err.contains("unknown mode \"shar\""), "{err}");

    // A .gitignore that names .obsidian/ keeps it out, and says so.
    m.write(".gitignore", ".obsidian/\n");
    m.ok(&["vault", "edit", "notes", "--use-ignore-files", "true"]);
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("ignored by .gitignore:1:.obsidian/"), "{out}");
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(ls.contains("ignored by .gitignore:1:.obsidian/"), "{ls}");

    // The plugin's data, with its credentials, never left this machine.
    assert!(hidden_ids(&mock).iter().all(|id| !id.contains("obsidian-livesync")));
    // A pull-only vault refuses to publish.
    m.ok(&["vault", "edit", "notes", "--mode", "pull-only"]);
    let (code, _, err) = m.code(&["--vault", "notes", "settings", "publish"]);
    assert_ne!(code, 0);
    assert!(err.contains("pull-only"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_settings_folder_stops_settings_sync_until_it_starts_over() {
    let mock = Mock::start().await;
    put_hidden(&mock, ".obsidian/app.json", r#"{"theme":"dark"}"#);
    put_hidden(&mock, ".obsidian/snippets/wide.css", "wide {}\n");
    let m = Machine::new();
    m.import(&mock);
    m.ok(&["--vault", "notes", "settings", "set", "share"]);
    m.ok(&["--vault", "notes", "sync"]);
    assert!(m.read(".obsidian/app.json").is_some());

    // The folder goes (the plugin's data.json with it): nothing is done.
    std::fs::remove_dir_all(m.vault().join(".obsidian")).unwrap();
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("settings         stopped"), "{out}");
    assert!(
        out.contains("Put .obsidian/ back, or start settings sync over")
            && out.contains("lsync vault edit notes --unset settings"),
        "{out}"
    );
    assert!(!out.contains("VAULT"), "{out}");
    assert!(!m.vault().join(".obsidian").exists());
    let gone = mock.doc(&hidden_doc_id(".obsidian/app.json", true)).unwrap();
    assert!(gone.get("deleted").is_none(), "{gone}");

    // Starting over: the records go with the table, and a sync takes it all.
    let out = m.ok(&["vault", "edit", "notes", "--unset", "settings"]);
    assert!(out.contains("its records in the index are cleared"), "{out}");
    m.ok(&["--vault", "notes", "settings", "set", "follow"]);
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(ls.contains("the server's settings not listed yet"), "{ls}");
    m.ok(&["--vault", "notes", "sync"]);
    assert_eq!(m.read(".obsidian/app.json").as_deref(), Some(r#"{"theme":"dark"}"#));
    assert_eq!(m.read(".obsidian/snippets/wide.css").as_deref(), Some("wide {}\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_removed_while_followed_is_not_deleted_once_shared_again() {
    let mock = Mock::start().await;
    put_hidden(&mock, ".obsidian/snippets/wide.css", "wide {}\n");
    put_hidden(&mock, ".obsidian/app.json", r#"{"theme":"dark"}"#);
    let m = Machine::new();
    m.import(&mock);
    m.ok(&["--vault", "notes", "settings", "set", "share"]);
    m.ok(&["--vault", "notes", "sync"]);
    // Followed, removed, shared again, with no sync in between.
    m.ok(&["--vault", "notes", "settings", "set", "follow", "snippet/wide.css"]);
    std::fs::remove_file(m.vault().join(".obsidian/snippets/wide.css")).unwrap();
    let out = m.ok(&["--vault", "notes", "settings", "set", "share", "snippet/wide.css"]);
    assert!(out.contains("the next sync pushes nothing"), "{out}");
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("a local matter, not deleted on the server"), "{out}");
    let d = mock.doc(&hidden_doc_id(".obsidian/snippets/wide.css", true)).unwrap();
    assert!(d.get("deleted").is_none(), "{d}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plugin_guard_says_its_sentence_once_and_ls_survives_a_closed_pipe() {
    let mock = Mock::start().await;
    let m = Machine::new();
    m.import(&mock);
    m.ok(&["--vault", "notes", "settings", "set", "follow"]);
    m.write(".obsidian/community-plugins.json", r#"["obsidian-livesync"]"#);
    for args in [
        &["--vault", "notes", "settings", "publish", "--dry-run"][..],
        &["--vault", "notes", "settings", "publish"],
        &["--vault", "notes", "sync"],
    ] {
        let (code, out, err) = m.code(args);
        assert_ne!(code, 0, "{args:?}");
        let said = format!("{out}{err}");
        assert_eq!(
            said.matches("the plugin and this client would both write").count(),
            1,
            "{args:?}: {said}"
        );
    }

    // `lsync settings ls | head`: the reader goes away first.
    for i in 0..40 {
        m.write(&format!(".obsidian/snippets/s{i}.css"), "s {}\n");
    }
    for args in [
        &["--vault", "notes", "settings", "ls"][..],
        &["--vault", "notes", "settings", "ls", "--json"],
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lsync"))
            .env_clear()
            .env("HOME", m.root.join("home"))
            .env("XDG_CONFIG_HOME", m.root.join("config"))
            .env("XDG_STATE_HOME", m.root.join("state"))
            .env("LSYNC_RUNTIME_DIR", m.root.join("run"))
            .current_dir(&m.root)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("panicked"), "{args:?}: {err}");
        assert_eq!(out.status.code(), Some(0), "{args:?}: {err}");
    }
}

/// No control character but the line ends (and the log's own colours),
/// and no line that a name forged.
fn printable(text: &str) -> bool {
    // Drop the colour codes (ESC [ digits and semicolons m) the logger writes.
    let mut plain = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        plain += &rest[..at];
        let after = &rest[at + 2..];
        let n = after
            .find(|c: char| !c.is_ascii_digit() && c != ';')
            .unwrap_or(after.len());
        if after[n..].starts_with('m') {
            rest = &after[n + 1..];
        } else {
            plain += &rest[at..at + 1];
            rest = &rest[at + 1..];
        }
    }
    plain += rest;
    let text = plain;
    !text.chars().any(|c| c.is_control() && c != '\n')
        && !text.lines().any(|l| l.trim_start().starts_with("settings         99"))
}

#[tokio::test(flavor = "multi_thread")]
async fn names_with_control_characters_are_refused_and_never_printed_raw() {
    let mock = Mock::start().await;
    for p in [
        ".obsidian/snippets/x\n  settings         999 pushed\n.css",
        ".obsidian/snippets/\u{1b}[2Jx.css",
        ".obsidian/snippets/n\0ul.css",
    ] {
        put_hidden(&mock, p, "x\n");
    }
    let m = Machine::new();
    m.import(&mock);
    m.ok(&["--vault", "notes", "settings", "set", "share"]);
    m.write(".obsidian/snippets/y\n  settings         998 pushed\n.css", "y\n");
    m.write(".obsidian/snippets/\u{1b}]0;title\u{7}.css", "t\n");
    let before = hidden_ids(&mock);
    for args in [
        &["--vault", "notes", "sync"][..],
        &["--vault", "notes", "status"],
        &["--vault", "notes", "settings", "ls"],
        &["--vault", "notes", "settings", "ls", "--json"],
        &["--vault", "notes", "settings", "publish", "--dry-run"],
        &["--vault", "notes", "settings", "publish", "--dry-run", "--json"],
    ] {
        let (code, out, err) = m.code(args);
        assert_eq!(code, 0, "{args:?}: {out}{err}");
        assert!(printable(&out) && printable(&err), "{args:?}:\n{out:?}\n{err:?}");
        if args[2] == "sync" {
            assert!(
                out.contains("x\\n  settings         999 pushed\\n.css") && out.contains("\\u{1b}[2Jx.css"),
                "{args:?}: {out}"
            );
            assert!(out.contains("its name has a control character"), "{out}");
            assert!(err.contains("y\\n  settings         998 pushed\\n.css"), "{err}");
        }
    }
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(ls.contains("snippet/\\u{1b}]0;title\\u{7}.css"), "{ls}");
    // Nothing written here, nothing pushed there.
    let names: Vec<String> = std::fs::read_dir(m.vault().join(".obsidian/snippets"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(hidden_ids(&mock), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_with_a_missing_chunk_is_named_and_publish_repairs_it() {
    let mock = Mock::start().await;
    put_hidden(&mock, ".obsidian/app.json", r#"{"theme":"dark"}"#);
    let m = Machine::new();
    m.import(&mock);
    m.ok(&["--vault", "notes", "settings", "set", "share"]);
    m.ok(&["--vault", "notes", "sync"]);
    // A revision whose chunk never reached the server, and an edit here.
    mock.put(hidden_entry(
        ".obsidian/app.json",
        &["h:never-written".to_string()],
        1_800_000_000_000,
        9,
        true,
    ));
    m.write(".obsidian/app.json", r#"{"theme":"light"}"#);
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("`lsync settings publish` replaces it"), "{out}");
    assert!(out.contains("1 to retry"), "{out}");
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    assert!(
        ls.contains("config/app.json") && ls.contains("the server's version cannot be read (a chunk of it is missing)"),
        "{ls}"
    );
    assert!(!ls.contains("not taken yet"), "{ls}");
    let out = m.ok(&["--vault", "notes", "settings", "publish", "--dry-run"]);
    assert!(
        out.contains("  repair   .obsidian/app.json") && out.contains("repair: the server's version cannot be read"),
        "{out}"
    );
    let out = m.ok(&["--vault", "notes", "settings", "publish"]);
    assert!(out.contains("repaired .obsidian/app.json"), "{out}");
    assert_eq!(remote_json(&mock, ".obsidian/app.json"), json!({"theme": "light"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn ls_says_a_file_with_open_conflicts_is_not_pushed_after_any_pass() {
    let mock = Mock::start().await;
    put_hidden(&mock, ".obsidian/app.json", r#"{"theme":"dark"}"#);
    put_hidden(&mock, ".obsidian/snippets/a.css", "a {}\n");
    let m = Machine::new();
    m.import(&mock);
    m.ok(&["--vault", "notes", "settings", "set", "share"]);
    m.ok(&["--vault", "notes", "sync"]);
    // A second leaf beside the winner (two plugin devices edited at once).
    let id = hidden_doc_id(".obsidian/app.json", true);
    let mut branch = mock.doc(&id).unwrap();
    branch.as_object_mut().unwrap().remove("_conflicts");
    branch["_rev"] = json!("1-0000");
    branch["_revisions"] = json!({"start": 1, "ids": ["0000"]});
    mock.state.lock().unwrap().import(branch);
    m.write(".obsidian/app.json", r#"{"theme":"light"}"#);
    // Another file is pushed in the same sync: it comes back through the
    // changes feed, and the sync's last pass only takes.
    m.write(".obsidian/snippets/a.css", "b {}\n");
    let out = m.ok(&["--vault", "notes", "sync"]);
    assert!(out.contains("not pushed (open conflicts on the remote)"), "{out}");
    let ls = m.ok(&["--vault", "notes", "settings", "ls"]);
    let line = ls.lines().find(|l| l.contains("config/app.json")).unwrap();
    assert!(line.contains("open conflicts on the server"), "{ls}");
}
