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

    // Snippets shared: the new one is pushed, the follow override is not.
    m.ok(&["--vault", "notes", "settings", "set", "share", "snippet/*"]);
    m.ok(&["--vault", "notes", "sync"]);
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

    // The plugin's data, with its credentials, never left this machine.
    assert!(hidden_ids(&mock).iter().all(|id| !id.contains("obsidian-livesync")));
    // A pull-only vault refuses to publish.
    m.ok(&["vault", "edit", "notes", "--mode", "pull-only"]);
    let (code, _, err) = m.code(&["--vault", "notes", "settings", "publish"]);
    assert_ne!(code, 0);
    assert!(err.contains("pull-only"), "{err}");
}
