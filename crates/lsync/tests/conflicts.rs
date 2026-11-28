//! `lsync conflicts` through the binary, against the mock CouchDB: identical
//! roots (text and binary, chunked differently), keep by revision without a
//! base, merged content from a file, a winner that already holds the kept
//! content, more than two leaves, a plan, undo (of every side a resolution
//! discarded, after compaction, and from records of the first log format),
//! unreadable leaves never kept, IDs that keep the path's case, a winner
//! write whose answer is lost, dry runs that write nothing, an end-to-end
//! encrypted database, a vault lsync does not run (its folder never
//! touched), and a vault the service runs (it takes the result from the
//! changes feed).

#[path = "../../livesync-engine/tests/common/mod.rs"]
mod common;

use common::{Mock, DB};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

struct Machine {
    _dir: tempfile::TempDir,
    root: PathBuf,
    env: Vec<(String, String)>,
}

impl Machine {
    /// A machine with the vault `notes` on the mock; `extra` goes into its
    /// `[vault.notes]` table. The vault folder is not created.
    fn new(mock: &Mock, extra: &str) -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for d in ["home", "config/lsync", "state"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("config/lsync/lsync.toml"),
            format!(
                "[account.dev]\nurl = \"{}\"\nusername = \"u\"\n\n[vault.notes]\naccount = \"dev\"\ndatabase = \"{DB}\"\nfolder = \"{}\"\n{extra}",
                mock.url,
                root.join("vaults/notes").display()
            ),
        )
        .unwrap();
        let secrets = root.join("config/lsync/secrets.toml");
        std::fs::write(&secrets, "\"dev\" = \"pw\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
        Machine {
            _dir: dir,
            root,
            env: vec![],
        }
    }

    fn folder(&self) -> PathBuf {
        self.root.join("vaults/notes")
    }

    fn state(&self) -> PathBuf {
        self.root.join("state/lsync/notes")
    }

    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.state().join("conflicts.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lsync"));
        c.env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("LSYNC_RUNTIME_DIR", self.root.join("run"))
            .env("RUST_LOG", "info")
            .current_dir(&self.root)
            .args(args);
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).stdin(Stdio::null()).output().unwrap()
    }

    fn exits(&self, code: i32, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(
            out.status.code(),
            Some(code),
            "lsync {args:?}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn json(&self, code: i32, args: &[&str]) -> Value {
        let out = self.exits(code, args);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
    }
}

const PATH: &str = "notes/a.md";

fn id(path: &str) -> String {
    livesync_model::path::path_to_id(path, true)
}

/// A text document split into `pieces` (its chunks stored).
fn text(mock: &Mock, path: &str, pieces: &[&str], mtime: i64) -> Value {
    let children = mock.put_chunks(pieces);
    json!({
        "_id": id(path), "path": path, "type": "plain", "children": children,
        "ctime": 1_700_000_000_000i64, "mtime": mtime,
        "size": pieces.iter().map(|p| p.len()).sum::<usize>(), "eden": {}
    })
}

/// A binary document whose bytes are cut into base64 pieces of `piece_len` bytes.
fn binary(mock: &Mock, path: &str, bytes: &[u8], piece_len: usize, mtime: i64) -> Value {
    let pieces: Vec<String> = bytes
        .chunks(piece_len)
        .map(livesync_model::codec::base64_encode)
        .collect();
    let refs: Vec<&str> = pieces.iter().map(String::as_str).collect();
    let children = mock.put_chunks(&refs);
    json!({
        "_id": id(path), "path": path, "type": "newnote", "children": children,
        "ctime": 1, "mtime": mtime, "size": bytes.len(), "eden": {}
    })
}

fn leaves_of(mock: &Mock, id: &str) -> Vec<String> {
    mock.state.lock().unwrap().trees[id].leaves()
}

fn live_leaves(mock: &Mock, id: &str) -> Vec<String> {
    let st = mock.state.lock().unwrap();
    let t = &st.trees[id];
    t.leaves().into_iter().filter(|r| !t.revs[r].deleted).collect()
}

#[test]
fn identical_text_roots_chunked_differently_resolve_automatically() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let a = mock.put_root(text(&mock, PATH, &["hello ", "world\n"], 1_000), "aaaa");
    let b = mock.put_root(text(&mock, PATH, &["hello world\n"], 2_000), "bbbb");
    assert_eq!(mock.doc(&id(PATH)).unwrap()["_rev"], b.as_str());

    let l = m.json(0, &["conflicts", "list", "--json"]);
    let c = &l["conflicts"][0];
    assert_eq!(l["conflicts"].as_array().unwrap().len(), 1, "{l}");
    assert_eq!(c["path"], PATH);
    assert_eq!(c["has_base"], false);
    assert_eq!(c["auto"]["outcome"], "identical", "{c}");
    assert_eq!(c["leaves"][0]["rev"], b.as_str());
    assert_eq!(c["leaves"][0]["winner"], true);
    assert_eq!(c["leaves"][1]["rev"], a.as_str());
    assert_eq!(c["leaves"][0]["hash"], c["leaves"][1]["hash"]);
    assert_eq!(l["summary"]["auto_resolvable"], 1);
    let text = m.exits(0, &["conflicts", "list"]);
    assert!(text.contains(PATH) && text.contains("identical"), "{text}");

    mock.clear_requests();
    let r = m.json(0, &["conflicts", "resolve", "--auto", "--json"]);
    assert_eq!(r["results"][0]["status"], "resolved", "{r}");
    assert_eq!(r["results"][0]["removed"], json!([a]));
    assert_eq!(r["results"][0]["writes_content"], false);
    // Only the losing leaf deleted, against its own revision: no content
    // written, no chunk uploaded.
    let writes = mock.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].0, "PUT");
    let d = mock.doc(&id(PATH)).unwrap();
    assert_eq!(d["_rev"], b.as_str());
    assert!(d.get("_conflicts").is_none(), "{d}");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"hello world\n");
    assert_eq!(live_leaves(&mock, &id(PATH)), vec![b.clone()]);

    let log = m.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["id"], 1);
    assert_eq!(log[0]["how"], "auto");
    assert_eq!(log[0]["rule"], "identical");
    assert_eq!(log[0]["kept_rev"], b.as_str());
    assert_eq!(log[0]["removed_revs"], json!([a]));
    assert_eq!(log[0]["path"], PATH);
    assert!(log[0]["content_hash"].is_string());
    let h = m.json(0, &["conflicts", "history", "--json"]);
    assert_eq!(h["resolutions"][0]["removed_revs"], json!([a]));

    // Nothing left: list is empty, --auto has nothing to do.
    assert_eq!(m.json(0, &["conflicts", "list", "--json"])["conflicts"], json!([]));
    assert_eq!(
        m.json(0, &["conflicts", "resolve", "--auto", "--json"])["results"],
        json!([])
    );
}

#[test]
fn identical_binary_roots_chunked_differently_resolve_automatically() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let bytes: Vec<u8> = (0u8..=200).chain(0..57).collect();
    let p = "img/pic.png";
    let a = mock.put_root(binary(&mock, p, &bytes, 7, 1_000), "aaaa");
    let b = mock.put_root(binary(&mock, p, &bytes, 50, 2_000), "bbbb");
    {
        let st = mock.state.lock().unwrap();
        let t = &st.trees[&id(p)];
        assert_ne!(
            t.revs[&a].body.as_ref().unwrap()["children"],
            t.revs[&b].body.as_ref().unwrap()["children"]
        );
    }
    let l = m.json(0, &["conflicts", "list", "--json"]);
    assert_eq!(l["conflicts"][0]["auto"]["outcome"], "identical", "{l}");
    let r = m.json(0, &["conflicts", "resolve", "--auto", "--json"]);
    assert_eq!(r["results"][0]["status"], "resolved", "{r}");
    assert_eq!(live_leaves(&mock, &id(p)), vec![b]);
    assert_eq!(mock.content(&id(p)).unwrap(), bytes);

    // Binary that differs stays open (rule 6).
    let c = mock.put_root(binary(&mock, "img/other.png", &[1, 2, 3], 2, 1_000), "cccc");
    mock.put_root(binary(&mock, "img/other.png", &[1, 2, 4], 2, 2_000), "dddd");
    let r = m.json(3, &["conflicts", "resolve", "--auto", "img/other.png", "--json"]);
    assert_eq!(r["results"][0]["status"], "open", "{r}");
    assert!(leaves_of(&mock, &id("img/other.png")).contains(&c));
    assert_eq!(live_leaves(&mock, &id("img/other.png")).len(), 2);
}

#[test]
fn a_superset_without_base_stays_open_and_is_kept_by_revision() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let short = mock.put_root(text(&mock, PATH, &["# A\nline one\n"], 1_000), "ffff");
    let long = mock.put_root(text(&mock, PATH, &["# A\nline one\nline two\n"], 2_000), "1111");
    // The higher hash wins: the short one.
    assert_eq!(mock.doc(&id(PATH)).unwrap()["_rev"], short.as_str());

    let l = m.json(0, &["conflicts", "list", "--json"]);
    assert_eq!(l["conflicts"][0]["auto"]["outcome"], "open");
    assert_eq!(l["conflicts"][0]["auto"]["reason"], "no_base");
    let r = m.json(3, &["conflicts", "resolve", "--auto", "--json"]);
    assert_eq!(r["results"][0]["status"], "open");
    assert_eq!(live_leaves(&mock, &id(PATH)).len(), 2);

    let s = m.json(0, &["conflicts", "show", PATH, "--json"]);
    assert_eq!(s["base"], Value::Null);
    assert_eq!(s["winner"]["rev"], short.as_str());
    assert_eq!(s["losers"][0]["rev"], long.as_str());
    let text = s["merge3"][0]["text"].as_str().unwrap();
    assert!(text.contains("<<<<<<<") && text.contains("line two"), "{text}");
    assert!(s["merge3"][0]["conflicts"].as_u64().unwrap() >= 1);
    let shown = m.exits(0, &["conflicts", "show", PATH]);
    assert!(shown.contains("base    none") && shown.contains(">>>>>>>"), "{shown}");

    // Without an index here, `local` has nothing to name.
    let out = m.run(&["conflicts", "resolve", PATH, "--keep", "local"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no index for vault notes"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    m.exits(1, &["conflicts", "resolve", PATH, "--keep", "both"]);

    // Keep the longer one by a prefix of its revision: stored on the winner
    // first, then the loser deleted.
    mock.clear_requests();
    let r = m.json(0, &["conflicts", "resolve", PATH, "--keep", &long[..4], "--json"]);
    let res = &r["results"][0];
    assert_eq!(res["status"], "resolved", "{r}");
    assert_eq!(res["keep"], "leaf");
    assert_eq!(res["kept_rev"], long.as_str());
    assert_eq!(res["removed"], json!([long]));
    let written = res["written_rev"].as_str().unwrap().to_string();
    assert!(written.starts_with("2-"), "{written}");
    let writes = mock.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    let d = mock.doc(&id(PATH)).unwrap();
    assert_eq!(d["_rev"], written.as_str());
    assert!(d.get("_conflicts").is_none());
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"# A\nline one\nline two\n");
    {
        let st = mock.state.lock().unwrap();
        let t = &st.trees[&id(PATH)];
        assert_eq!(t.revs[&written].parent.as_deref(), Some(short.as_str()));
        assert!(t
            .revs
            .values()
            .any(|n| n.parent.as_deref() == Some(long.as_str()) && n.deleted));
    }
    let log = m.log();
    assert_eq!(log[0]["how"], "keep");
    assert_eq!(log[0]["choice"], &long[..4]);
    assert_eq!(log[0]["winner_rev"], short.as_str());
    assert_eq!(log[0]["written_rev"], written.as_str());
    assert!(m.exits(0, &["conflicts", "history"]).contains(PATH));
}

#[test]
fn undo_brings_back_the_removed_side() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let w = mock.put_root(text(&mock, PATH, &["winner text\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["loser text\n"], 1_000), "1111");
    m.exits(0, &["conflicts", "resolve", PATH, "--keep", &w]);
    assert_eq!(live_leaves(&mock, &id(PATH)), vec![w.clone()]);
    m.exits(0, &["conflicts", "undo", "1"]);
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"loser text\n");
    let last = m.log().last().unwrap().clone();
    assert_eq!(last["how"], "undo");
    assert_eq!(last["kept_rev"], l.as_str());
    // The undo overwrote the winner it found, so it is undone in turn.
    let out = m.exits(0, &["conflicts", "undo", "2"]);
    assert!(
        out.contains(&format!("brought back the winner {w} that resolution 2 overwrote")),
        "{out}"
    );
    assert_eq!(
        mock.content(&id(PATH)).unwrap(),
        b"winner text
"
    );
    // Identical leaves lose no content: nothing to bring back.
    mock.put_root(
        text(
            &mock,
            "same.md",
            &["same
"],
            1_000,
        ),
        "aaaa",
    );
    mock.put_root(
        text(
            &mock,
            "same.md",
            &[
                "sa", "me
",
            ],
            2_000,
        ),
        "bbbb",
    );
    m.exits(0, &["conflicts", "resolve", "--auto", "same.md"]);
    let out = m.run(&["conflicts", "undo", "4"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("lost no content"));
}

#[test]
fn merged_content_from_a_file_goes_on_the_winner_and_the_losers_go() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let base = mock.put(text(&mock, PATH, &["one\ntwo\nthree\n"], 1_000));
    let w = mock.put_branch_with(text(&mock, PATH, &["one\nTWO\nthree\n"], 3_000), &base, "ffff");
    let l = mock.put_branch_with(text(&mock, PATH, &["one\n2\nthree\n"], 2_000), &base, "1111");
    let s = m.json(0, &["conflicts", "show", PATH, "--json"]);
    assert_eq!(s["base"]["rev"], base.as_str());
    assert_eq!(s["base"]["source"], "server");
    assert_eq!(s["auto"]["outcome"], "open");
    assert_eq!(s["auto"]["reason"], "overlapping_lines");
    let view = s["merge3"][0]["text"].as_str().unwrap();
    assert!(
        view.contains("||||||| base") && view.starts_with("one\n<<<<<<<"),
        "{view}"
    );

    let merged = m.root.join("merged.md");
    std::fs::write(&merged, "one\nTWO (2)\nthree\nfour\n").unwrap();
    let r = m.json(
        0,
        &[
            "conflicts",
            "resolve",
            PATH,
            "--content-file",
            merged.to_str().unwrap(),
            "--json",
        ],
    );
    let res = &r["results"][0];
    assert_eq!(res["status"], "resolved", "{r}");
    assert_eq!(res["keep"], "content");
    assert_eq!(res["removed"], json!([l]));
    let written = res["written_rev"].as_str().unwrap();
    assert_eq!(mock.doc(&id(PATH)).unwrap()["_rev"], written);
    assert!(written.starts_with("3-"));
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"one\nTWO (2)\nthree\nfour\n");
    assert_eq!(live_leaves(&mock, &id(PATH)), vec![written.to_string()]);
    assert_eq!(
        mock.state.lock().unwrap().trees[&id(PATH)].revs[written]
            .parent
            .as_deref(),
        Some(w.as_str())
    );
    let log = m.log();
    assert_eq!(log[0]["how"], "content");
    assert_eq!(
        log[0]["content_hash"],
        livesync_engine::vaultfs::hash_bytes(b"one\nTWO (2)\nthree\nfour\n")
    );
}

#[test]
fn a_winner_that_already_holds_the_kept_content_is_only_freed_of_the_losers() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let w = mock.put_root(text(&mock, PATH, &["keep me\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["drop me\n"], 1_000), "1111");
    let merged = m.root.join("same.md");
    std::fs::write(&merged, "keep me\n").unwrap();
    mock.clear_requests();
    let r = m.json(
        0,
        &[
            "conflicts",
            "resolve",
            PATH,
            "--content-file",
            merged.to_str().unwrap(),
            "--json",
        ],
    );
    let res = &r["results"][0];
    assert_eq!(res["status"], "resolved", "{r}");
    assert_eq!(res["keep"], "winner");
    assert_eq!(res["writes_content"], false);
    assert_eq!(res["written_rev"], Value::Null);
    assert_eq!(res["removed"], json!([l]));
    let writes = mock.writes();
    assert_eq!(writes.len(), 1, "only the loser's deletion: {writes:?}");
    assert_eq!(mock.doc(&id(PATH)).unwrap()["_rev"], w.as_str());
    assert_eq!(live_leaves(&mock, &id(PATH)), vec![w]);
}

#[test]
fn more_than_two_leaves() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    // Three identical roots: --auto takes them pair by pair.
    let p = "three.md";
    let a = mock.put_root(text(&mock, p, &["same\n"], 1_000), "aaaa");
    let b = mock.put_root(text(&mock, p, &["sa", "me\n"], 1_500), "bbbb");
    let c = mock.put_root(text(&mock, p, &["s", "ame\n"], 3_000), "cccc");
    let l = m.json(0, &["conflicts", "list", "--json"]);
    let pairs = l["conflicts"][0]["auto"]["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 2, "{l}");
    // Upstream's order: same generation, older mtime first.
    assert_eq!(pairs[0]["right"], a.as_str());
    assert_eq!(pairs[1]["right"], b.as_str());
    let r = m.json(0, &["conflicts", "resolve", "--auto", p, "--json"]);
    assert_eq!(r["results"][0]["removed"], json!([a, b]));
    assert_eq!(live_leaves(&mock, &id(p)), vec![c]);

    // Three different roots: one kept by revision, both others removed.
    let q = "four.md";
    let x = mock.put_root(text(&mock, q, &["x\n"], 1_000), "aaaa");
    let y = mock.put_root(text(&mock, q, &["y\n"], 1_000), "bbbb");
    let z = mock.put_root(text(&mock, q, &["z\n"], 1_000), "cccc");
    let r = m.json(0, &["conflicts", "resolve", q, "--keep", &y, "--json"]);
    let mut removed: Vec<String> = serde_json::from_value(r["results"][0]["removed"].clone()).unwrap();
    removed.sort();
    assert_eq!(removed, vec![x, y]);
    assert_eq!(mock.content(&id(q)).unwrap(), b"y\n");
    let live = live_leaves(&mock, &id(q));
    assert_eq!(live.len(), 1);
    assert!(live[0].starts_with("2-"));
    assert_eq!(
        mock.state.lock().unwrap().trees[&id(q)].revs[&live[0]]
            .parent
            .as_deref(),
        Some(z.as_str())
    );
}

#[test]
fn dry_runs_write_nothing() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    mock.put_root(text(&mock, PATH, &["same\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, PATH, &["sa", "me\n"], 2_000), "bbbb");
    mock.put_root(text(&mock, "b.md", &["one\n"], 1_000), "aaaa");
    let lb = mock.put_root(text(&mock, "b.md", &["two\n"], 2_000), "1111");
    let merged = m.root.join("m.md");
    std::fs::write(&merged, "merged\n").unwrap();
    let plan = m.root.join("plan.json");
    std::fs::write(
        &plan,
        json!({"vault": "notes", "resolutions": [{"path": "b.md", "keep": lb}, {"path": PATH, "auto": true}]})
            .to_string(),
    )
    .unwrap();
    mock.clear_requests();
    // b.md stays open: exit 3, as without --dry-run.
    let r = m.json(3, &["conflicts", "resolve", "--auto", "--dry-run", "--json"]);
    assert_eq!(r["dry_run"], true);
    let statuses: Vec<&str> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["open", "would_resolve"], "{r}");
    m.json(
        0,
        &["conflicts", "resolve", "b.md", "--keep", &lb, "--dry-run", "--json"],
    );
    let r = m.json(
        0,
        &[
            "conflicts",
            "resolve",
            "b.md",
            "--content-file",
            merged.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(r["results"][0]["writes_content"], true);
    let r = m.json(
        0,
        &[
            "conflicts",
            "resolve",
            "--plan",
            plan.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(r["summary"]["resolved"], 2, "{r}");
    assert!(m
        .exits(0, &["conflicts", "resolve", "--auto", PATH, "--dry-run"])
        .contains("nothing was written"));
    assert_eq!(mock.writes(), vec![], "a dry run wrote to the server");
    assert!(!m.state().join("conflicts.jsonl").exists());
    assert_eq!(live_leaves(&mock, &id(PATH)).len(), 2);
}

#[test]
fn a_plan_is_applied_in_order_and_skips_what_changed() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let a1 = mock.put_root(text(&mock, "a.md", &["a1\n"], 1_000), "aaaa");
    let a2 = mock.put_root(text(&mock, "a.md", &["a2\n"], 2_000), "bbbb");
    mock.put_root(text(&mock, "b.md", &["b\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, "b.md", &["b\n"], 2_000), "bbbb");
    mock.put_root(text(&mock, "c.md", &["c1\n"], 1_000), "aaaa");
    let c2 = mock.put_root(text(&mock, "c.md", &["c2\n"], 2_000), "bbbb");
    std::fs::create_dir_all(m.root.join("plan")).unwrap();
    std::fs::write(m.root.join("plan/c.md"), "c merged\n").unwrap();
    let plan = m.root.join("plan/plan.json");
    std::fs::write(
        &plan,
        json!({"vault": "notes", "resolutions": [
            {"path": "a.md", "keep": a1, "leaves": [a1, a2], "note": "the older is right"},
            {"path": "b.md", "auto": true},
            {"path": "c.md", "content_file": "c.md", "leaves": [c2, "1-gone"]},
        ]})
        .to_string(),
    )
    .unwrap();
    let r = m.json(3, &["conflicts", "resolve", "--plan", plan.to_str().unwrap(), "--json"]);
    let st: Vec<&str> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["status"].as_str().unwrap())
        .collect();
    assert_eq!(st, ["resolved", "resolved", "changed"], "{r}");
    assert_eq!(mock.content(&id("a.md")).unwrap(), b"a1\n");
    assert_eq!(live_leaves(&mock, &id("b.md")).len(), 1);
    assert_eq!(live_leaves(&mock, &id("c.md")).len(), 2);
    // A plan for another vault, or with two ways for one entry, is refused
    // before anything is written.
    std::fs::write(&plan, json!({"vault": "other", "resolutions": []}).to_string()).unwrap();
    m.exits(1, &["conflicts", "resolve", "--plan", plan.to_str().unwrap()]);
    std::fs::write(
        &plan,
        json!({"resolutions": [{"path": "c.md", "auto": true, "keep": c2}]}).to_string(),
    )
    .unwrap();
    m.exits(1, &["conflicts", "resolve", "--plan", plan.to_str().unwrap()]);
}

#[test]
fn a_vault_lsync_does_not_run_is_resolved_on_the_server_only() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    // Disabled, and its folder is not on this machine at all.
    let m = Machine::new(&mock, "enabled = false\n");
    let a = mock.put_root(text(&mock, PATH, &["same\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, PATH, &["sa", "me\n"], 2_000), "bbbb");
    mock.put_root(text(&mock, "b.md", &["one\n"], 1_000), "aaaa");
    let lb = mock.put_root(text(&mock, "b.md", &["two\n"], 2_000), "1111");
    m.json(0, &["conflicts", "list", "--json"]);
    m.json(0, &["conflicts", "show", PATH, "--json"]);
    let r = m.json(0, &["conflicts", "resolve", "--auto", PATH, "--json"]);
    assert_eq!(r["results"][0]["removed"], json!([a]));
    assert_eq!(r["index"], false);
    assert_eq!(r["served"], false);
    m.exits(0, &["conflicts", "resolve", "b.md", "--keep", &lb]);
    assert_eq!(mock.content(&id("b.md")).unwrap(), b"two\n");
    assert!(!m.folder().exists(), "the vault folder was created");
    let state: Vec<String> = std::fs::read_dir(m.state())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(state, ["conflicts.jsonl"], "only the log is written");

    // Same with the folder there: nothing in it changes.
    std::fs::create_dir_all(m.folder()).unwrap();
    std::fs::write(m.folder().join("x.md"), "x").unwrap();
    mock.put_root(text(&mock, "c.md", &["same\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, "c.md", &["same\n"], 2_000), "bbbb");
    m.exits(0, &["conflicts", "resolve", "--auto"]);
    let files: Vec<String> = std::fs::read_dir(m.folder())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, ["x.md"]);
}

#[test]
fn a_pull_only_vault_only_reports() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "mode = \"pull-only\"\n");
    mock.put_root(text(&mock, PATH, &["same\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, PATH, &["same\n"], 2_000), "bbbb");
    m.json(0, &["conflicts", "list", "--json"]);
    m.json(0, &["conflicts", "resolve", "--auto", "--dry-run", "--json"]);
    mock.clear_requests();
    m.exits(1, &["conflicts", "resolve", "--auto"]);
    assert_eq!(mock.writes(), vec![]);
}

#[test]
fn a_locked_database_is_resolved_as_it_is() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    // Rebuilt elsewhere: locked, with the devices that fetched since accepted.
    mock.update_milestone(|ms| ms["locked"] = json!(true));
    let a = mock.put_root(text(&mock, PATH, &["same\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, PATH, &["same\n"], 2_000), "bbbb");
    let r = m.json(0, &["conflicts", "resolve", "--auto", "--json"]);
    assert_eq!(r["locked"], true);
    assert_eq!(r["results"][0]["removed"], json!([a]));
}

#[test]
fn an_encrypted_database_is_resolved_through_its_passphrase() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start_encrypted("pass phrase"));
    let mut m = Machine::new(&mock, "");
    let a = mock.put_root(text(&mock, PATH, &["secret ", "text\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, PATH, &["secret text\n"], 2_000), "bbbb");
    mock.put_root(text(&mock, "b.md", &["one\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, "b.md", &["two\n"], 2_000), "1111");
    // Without the passphrase: refused, as the gate does.
    let out = m.run(&["conflicts", "list"]);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    m.env.push(("LSYNC_PASSPHRASE".into(), "wrong".into()));
    assert_eq!(m.run(&["conflicts", "list"]).status.code(), Some(2));
    m.env[0].1 = "pass phrase".into();
    let l = m.json(0, &["conflicts", "list", "--json"]);
    // Sorted by path.
    assert_eq!(l["conflicts"][0]["path"], "b.md");
    assert_eq!(l["conflicts"][0]["auto"]["outcome"], "open", "{l}");
    assert_eq!(l["conflicts"][1]["auto"]["outcome"], "identical", "{l}");
    let r = m.json(0, &["conflicts", "resolve", "--auto", PATH, "--json"]);
    assert_eq!(r["results"][0]["removed"], json!([a]));
    // New content: encrypted chunks under the passphrase's IDs (the mock's
    // guard refuses anything else).
    let merged = m.root.join("m.md");
    std::fs::write(&merged, "merged secret\n").unwrap();
    m.exits(
        0,
        &[
            "conflicts",
            "resolve",
            "b.md",
            "--content-file",
            merged.to_str().unwrap(),
        ],
    );
    assert_eq!(mock.content(&id("b.md")).unwrap(), b"merged secret\n");
    let d = mock.doc(&id("b.md")).unwrap();
    assert!(d["children"][0].as_str().unwrap().starts_with("h:+"), "{d}");
    // A loser kept by revision: its (decrypted) body goes on the winner,
    // sealed again on the way out.
    mock.put_root(text(&mock, "c.md", &["winner\n"], 2_000), "ffff");
    let lc = mock.put_root(text(&mock, "c.md", &["kept\n"], 1_000), "1111");
    m.exits(0, &["conflicts", "resolve", "c.md", "--keep", &lc]);
    assert_eq!(mock.content(&id("c.md")).unwrap(), b"kept\n");
    assert_eq!(live_leaves(&mock, &id("c.md")).len(), 1);
    // Undo after compaction: the overwritten winner from the log's saved
    // body, its chunks decrypted with the passphrase.
    mock.compact();
    let n = m.log().last().unwrap()["id"].as_u64().unwrap().to_string();
    let u = m.json(0, &["conflicts", "undo", &n, "--json"]);
    assert_eq!(u["source"], "log", "{u}");
    assert_eq!(mock.content(&id("c.md")).unwrap(), b"winner\n");
    assert!(mock.take_violations().is_empty());
}

#[test]
fn a_vault_the_service_runs_takes_the_result_from_the_feed() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    std::fs::create_dir_all(m.folder()).unwrap();
    let w = mock.put_root(text(&mock, PATH, &["the winner\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["the loser\n"], 1_000), "1111");
    let _ = w;
    let log = m.root.join("serve.log");
    let mut child: Child = m
        .cmd(&["serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let file = m.folder().join(PATH);
    wait_until("the winner written by the service", || {
        std::fs::read_to_string(&file).is_ok_and(|t| t == "the winner\n")
    });
    let r = m.json(0, &["conflicts", "resolve", PATH, "--keep", &l, "--json"]);
    assert_eq!(r["served"], true, "{r}");
    assert_eq!(r["results"][0]["status"], "resolved");
    wait_until("the kept side in the file", || {
        std::fs::read_to_string(&file).is_ok_and(|t| t == "the loser\n")
    });
    let st = m.json(0, &["status", "--json"]);
    assert_eq!(st["conflicted"], json!([]), "{st}");
    // The log is in the service's state folder.
    assert_eq!(m.log().len(), 1);
    let _ = child.kill();
    let _ = child.wait();
}

fn content_file(m: &Machine, name: &str, text: &str) -> String {
    let f = m.root.join(name);
    std::fs::write(&f, text).unwrap();
    f.to_str().unwrap().to_string()
}

#[test]
fn undo_after_keep_of_a_loser_brings_back_the_overwritten_winner() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let w = mock.put_root(text(&mock, PATH, &["winner text\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["loser text\n"], 1_000), "1111");
    let out = m.exits(0, &["conflicts", "resolve", PATH, "--keep", &l]);
    // The kept leaf's content went on the winner, and its leaf went: said
    // apart, not as "kept" and "removed" of the same revision.
    assert!(
        out.contains(&format!("the content of {l} stored on the winner as new revision 2-")),
        "{out}"
    );
    assert!(out.contains(&format!("the leaf {l} removed")), "{out}");
    assert!(!out.contains("kept (stored"), "{out}");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"loser text\n");

    let rec = &m.log()[0];
    let sides = rec["sides"].as_array().unwrap();
    assert_eq!(sides.len(), 2, "{rec}");
    assert_eq!(sides[0]["rev"], w.as_str());
    assert_eq!(sides[0]["role"], "winner");
    assert_eq!(sides[0]["hash"], livesync_engine::vaultfs::hash_bytes(b"winner text\n"));
    assert!(sides[0]["body"]["children"].is_array(), "{rec}");
    assert_eq!(sides[1]["rev"], l.as_str());
    assert_eq!(sides[1]["role"], "loser");
    assert!(sides[1]["tombstone_rev"].as_str().unwrap().starts_with("2-"), "{rec}");

    // The removed leaf's content is what was kept: nothing to bring back.
    let out = m.run(&["conflicts", "undo", "1", "--rev", &l]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is what resolution 1 kept"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d = m.json(0, &["conflicts", "undo", "1", "--dry-run", "--json"]);
    assert_eq!(d["brings_back"], w.as_str(), "{d}");
    assert_eq!(d["side"], "winner");
    let u = m.json(0, &["conflicts", "undo", "1", "--json"]);
    assert_eq!(u["brought_back"], w.as_str(), "{u}");
    assert_eq!(u["side"], "winner");
    assert_eq!(u["source"], "server");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"winner text\n");
    // The undo is undoable in turn: it overwrote the winner it found.
    let undo_rec = m.log().last().unwrap().clone();
    assert_eq!(undo_rec["undoes"], 1);
    assert_eq!(undo_rec["sides"][0]["role"], "winner");
    m.exits(0, &["conflicts", "undo", "2"]);
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"loser text\n");
}

#[test]
fn undo_after_content_file_brings_back_the_overwritten_winner_or_the_loser() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let base = mock.put(text(&mock, PATH, &["one\ntwo\nthree\n"], 1_000));
    let w = mock.put_branch_with(text(&mock, PATH, &["one\nTWO\nthree\n"], 3_000), &base, "ffff");
    let l = mock.put_branch_with(text(&mock, PATH, &["one\n2\nthree\n"], 2_000), &base, "1111");
    let merged = content_file(&m, "merged.md", "one\nTWO (2)\nthree\n");
    m.exits(0, &["conflicts", "resolve", PATH, "--content-file", &merged]);
    // Two sides lost content: undo asks which, naming both.
    let out = m.run(&["conflicts", "undo", "1"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("the winner {w} that resolution 1 overwrote"))
            && err.contains(&format!("the leaf {l} that resolution 1 removed")),
        "{err}"
    );
    let u = m.json(0, &["conflicts", "undo", "1", "--rev", &w[..6], "--json"]);
    assert_eq!(u["side"], "winner", "{u}");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"one\nTWO\nthree\n");
    let out = m.exits(0, &["conflicts", "undo", "1", "--rev", &l]);
    assert!(out.contains(&format!("brought back the leaf {l}")), "{out}");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"one\n2\nthree\n");
}

#[test]
fn undo_works_after_compaction() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    // The overwritten winner: after compaction only the log's saved body
    // tells its chunks.
    let w = mock.put_root(text(&mock, PATH, &["winner ", "text\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["loser text\n"], 1_000), "1111");
    m.exits(0, &["conflicts", "resolve", PATH, "--keep", &l]);
    mock.compact();
    assert!(mock.state.lock().unwrap().trees[&id(PATH)].revs[&w].body.is_none());
    let u = m.json(0, &["conflicts", "undo", "1", "--json"]);
    assert_eq!(u["brought_back"], w.as_str(), "{u}");
    assert_eq!(u["source"], "log");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"winner text\n");

    // A removed leaf: its own body is compacted away, its tombstone's is not.
    let p = "b.md";
    let bw = mock.put_root(text(&mock, p, &["keep\n"], 2_000), "ffff");
    let bl = mock.put_root(text(&mock, p, &["removed\n"], 1_000), "1111");
    m.exits(0, &["conflicts", "resolve", p, "--keep", &bw]);
    let n = m.log().last().unwrap()["id"].as_u64().unwrap().to_string();
    mock.compact();
    assert!(mock.state.lock().unwrap().trees[&id(p)].revs[&bl].body.is_none());
    let u = m.json(0, &["conflicts", "undo", &n, "--json"]);
    assert_eq!(u["brought_back"], bl.as_str(), "{u}");
    assert_eq!(u["side"], "loser");
    assert_eq!(u["source"], "tombstone");
    assert_eq!(mock.content(&id(p)).unwrap(), b"removed\n");
}

#[test]
fn records_from_before_the_format_change_still_undo() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let w = mock.put_root(text(&mock, PATH, &["winner text\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["loser text\n"], 1_000), "1111");
    m.exits(0, &["conflicts", "resolve", PATH, "--keep", &l]);
    // Rewrite the record as the first version of the log wrote it.
    let mut rec = m.log()[0].clone();
    let o = rec.as_object_mut().unwrap();
    o.remove("sides");
    o.remove("error");
    let log = m.state().join("conflicts.jsonl");
    std::fs::write(&log, format!("{rec}\n")).unwrap();
    assert!(m.exits(0, &["conflicts", "history"]).contains(PATH));
    let h = m.json(0, &["conflicts", "history", "--json"]);
    assert_eq!(h["resolutions"][0]["sides"], json!([]), "{h}");
    // The winner it overwrote is found by winner_rev, and read from the server.
    let u = m.json(0, &["conflicts", "undo", "1", "--json"]);
    assert_eq!(u["brought_back"], w.as_str(), "{u}");
    assert_eq!(u["source"], "server");
    assert_eq!(mock.content(&id(PATH)).unwrap(), b"winner text\n");
    // The removed leaf, whose content was kept, is not offered.
    assert_eq!(m.run(&["conflicts", "undo", "1", "--rev", &l]).status.code(), Some(1));
}

#[test]
fn keeping_an_unreadable_leaf_is_refused() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    // The loser names a chunk the server does not have.
    let mut broken = text(&mock, PATH, &["readable\n"], 1_000);
    broken["children"] = json!(["h:missing-chunk"]);
    broken["size"] = json!(9);
    let w = mock.put_root(text(&mock, PATH, &["winner\n"], 2_000), "ffff");
    let l = mock.put_root(broken, "1111");
    mock.clear_requests();
    let r = m.json(3, &["conflicts", "resolve", PATH, "--keep", &l, "--json"]);
    let res = &r["results"][0];
    assert_eq!(res["status"], "refused", "{r}");
    assert!(res["detail"].as_str().unwrap().contains("cannot be read"), "{r}");
    assert_eq!(mock.writes(), vec![], "a refused keep wrote");
    assert_eq!(live_leaves(&mock, &id(PATH)).len(), 2);

    // An unreadable winner is not kept either (its readable loser would go).
    let p = "b.md";
    let mut broken = text(&mock, p, &["x\n"], 2_000);
    broken["children"] = json!(["h:missing-too"]);
    let bw = mock.put_root(broken, "ffff");
    mock.put_root(text(&mock, p, &["readable loser\n"], 1_000), "1111");
    let r = m.json(3, &["conflicts", "resolve", p, "--keep", &bw, "--json"]);
    assert_eq!(r["results"][0]["status"], "refused", "{r}");
    // The same from a plan.
    let plan = m.root.join("plan.json");
    std::fs::write(
        &plan,
        json!({"resolutions": [{"path": PATH, "keep": l}, {"path": p, "keep": bw}]}).to_string(),
    )
    .unwrap();
    let r = m.json(3, &["conflicts", "resolve", "--plan", plan.to_str().unwrap(), "--json"]);
    assert_eq!(r["results"][0]["status"], "refused", "{r}");
    assert_eq!(r["results"][1]["status"], "refused", "{r}");
    assert_eq!(mock.writes(), vec![], "a refused keep wrote");
    assert_eq!(live_leaves(&mock, &id(p)).len(), 2);
    // A readable choice still removes the unreadable leaf (a deliberate
    // choice; the log keeps its body for undo).
    m.exits(0, &["conflicts", "resolve", PATH, "--keep", &w]);
    assert_eq!(live_leaves(&mock, &id(PATH)), vec![w]);
}

#[test]
fn auto_resolves_a_document_whose_id_keeps_the_path_case() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    // Written before IDs were lower-cased: its ID is not path_to_id(path).
    let p = "Notes/Legacy.md";
    let mut a = text(&mock, p, &["same\n"], 1_000);
    let mut b = text(&mock, p, &["sa", "me\n"], 2_000);
    a["_id"] = json!(p);
    b["_id"] = json!(p);
    mock.put_root(a, "aaaa");
    let wb = mock.put_root(b, "bbbb");
    assert_ne!(id(p), p);
    let r = m.json(0, &["conflicts", "resolve", "--auto", "--json"]);
    assert_eq!(r["results"][0]["status"], "resolved", "{r}");
    assert_eq!(r["results"][0]["id"], p);
    assert_eq!(live_leaves(&mock, p), vec![wb]);

    // By path too.
    let q = "Notes/Other.md";
    let mut a = text(&mock, q, &["x\n"], 1_000);
    let mut b = text(&mock, q, &["x\n"], 2_000);
    a["_id"] = json!(q);
    b["_id"] = json!(q);
    mock.put_root(a, "aaaa");
    mock.put_root(b, "bbbb");
    let r = m.json(0, &["conflicts", "resolve", "--auto", q, "--json"]);
    assert_eq!(r["results"][0]["status"], "resolved", "{r}");
    assert_eq!(live_leaves(&mock, q).len(), 1);
}

#[test]
fn a_winner_write_without_an_answer_is_logged_and_undoable() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "");
    let w = mock.put_root(text(&mock, PATH, &["winner text\n"], 2_000), "ffff");
    let l = mock.put_root(text(&mock, PATH, &["loser text\n"], 1_000), "1111");
    // The server stores the write and the answer is lost.
    mock.state.lock().unwrap().lose_next_put_response = true;
    let r = m.json(3, &["conflicts", "resolve", PATH, "--keep", &l, "--json"]);
    let res = &r["results"][0];
    assert_eq!(res["status"], "failed", "{r}");
    assert!(res["detail"].as_str().unwrap().contains("may have stored it"), "{r}");
    assert_eq!(res["log_id"], 1);
    // No leaf was removed: the loser is still live beside the new winner.
    assert_eq!(live_leaves(&mock, &id(PATH)).len(), 2);
    let rec = &m.log()[0];
    assert!(rec["error"].as_str().unwrap().contains(&w), "{rec}");
    assert_eq!(rec["removed_revs"], json!([]));
    assert_eq!(rec["sides"][0]["rev"], w.as_str());
    assert!(m.exits(0, &["conflicts", "history"]).contains("may have stored it"));
}

#[test]
fn dry_run_notes_say_nothing_was_written() {
    let rt = runtime();
    let mock = rt.block_on(Mock::start());
    let m = Machine::new(&mock, "enabled = false\n");
    mock.put_root(text(&mock, PATH, &["same\n"], 1_000), "aaaa");
    mock.put_root(text(&mock, PATH, &["same\n"], 2_000), "bbbb");
    let r = m.json(0, &["conflicts", "resolve", "--auto", "--dry-run", "--json"]);
    assert_eq!(r["note"], "dry run: nothing was written", "{r}");
    let out = m.exits(0, &["conflicts", "resolve", "--auto", "--dry-run"]);
    assert!(!out.contains("server was changed"), "{out}");
}
