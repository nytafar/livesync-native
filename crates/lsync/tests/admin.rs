//! `lsync admin` through the binary, against an in-process CouchDB
//! (`admin/mock.rs`): credentials only from LSYNC_ADMIN_* or --env-file,
//! each exit code, --json, --dry-run sending nothing, idempotent repeats,
//! the order of a vault's writes and what a half-done one leaves, and the
//! setup URI's contents. No network.

#[path = "admin/mock.rs"]
mod mock;
#[path = "../src/admin/setup_uri.rs"]
#[allow(dead_code)]
mod setup_uri;

use mock::{Mock, ADMIN, ADMIN_PASSWORD};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}\n{}", self.stdout, self.stderr))
    }
}

/// `lsync ARGS` with only the given environment (and a throwaway HOME).
fn run_env(args: &[&str], env: &[(&str, &str)], stdin: Option<&str>) -> Out {
    let home = tempfile::tempdir().unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_lsync"));
    c.env_clear()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(s) = stdin {
        input.write_all(s.as_bytes()).unwrap();
    }
    drop(input);
    let o = child.wait_with_output().unwrap();
    // No config was made: the admin commands never touch lsync.toml.
    assert!(
        !home.path().join("config/lsync").exists(),
        "lsync admin made a config folder"
    );
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

async fn admin(m: &Mock, args: &[&str]) -> Out {
    admin_in(m, args, None).await
}

async fn admin_in(m: &Mock, args: &[&str], stdin: Option<&str>) -> Out {
    let url = m.url.clone();
    let mut full = vec!["admin".to_string()];
    full.extend(args.iter().map(|s| s.to_string()));
    let stdin = stdin.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        let a: Vec<&str> = full.iter().map(String::as_str).collect();
        let o = run_env(
            &a,
            &[
                ("LSYNC_ADMIN_URL", &url),
                ("LSYNC_ADMIN_USER", ADMIN),
                ("LSYNC_ADMIN_PASSWORD", ADMIN_PASSWORD),
            ],
            stdin.as_deref(),
        );
        assert!(
            !o.stdout.contains(ADMIN_PASSWORD) && !o.stderr.contains(ADMIN_PASSWORD),
            "the admin password was printed:\n{}\n{}",
            o.stdout,
            o.stderr
        );
        o
    })
    .await
    .unwrap()
}

fn livesync_security(owner: &str, members: &[&str]) -> Value {
    json!({"admins": {"names": [owner], "roles": []}, "members": {"names": members, "roles": []}})
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_come_only_from_the_admin_variables() {
    let m = Mock::start().await;
    let url = m.url.clone();
    let none = tokio::task::spawn_blocking(|| run_env(&["admin", "vault", "ls"], &[], None))
        .await
        .unwrap();
    assert_eq!(none.code, 1, "{}", none.stderr);
    for v in ["LSYNC_ADMIN_URL", "LSYNC_ADMIN_USER", "LSYNC_ADMIN_PASSWORD"] {
        assert!(none.stderr.contains(v), "{}", none.stderr);
    }
    // The sync settings are not admin credentials.
    let u = url.clone();
    let sync_vars = tokio::task::spawn_blocking(move || {
        run_env(
            &["admin", "vault", "ls"],
            &[
                ("LSYNC_URL", &u),
                ("LSYNC_USER", ADMIN),
                ("LSYNC_PASSWORD", ADMIN_PASSWORD),
            ],
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(sync_vars.code, 1);
    // From a file, the environment winning.
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("admin.env");
    std::fs::write(
        &f,
        format!("LSYNC_ADMIN_URL={url}\nLSYNC_ADMIN_USER=nobody\nLSYNC_ADMIN_PASSWORD='{ADMIN_PASSWORD}'\n"),
    )
    .unwrap();
    let fp = f.to_str().unwrap().to_string();
    let o = tokio::task::spawn_blocking(move || {
        run_env(
            &["admin", "--env-file", &fp, "vault", "ls", "--json"],
            &[("LSYNC_ADMIN_USER", ADMIN)],
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json(), json!({"vaults": []}));
    // Never on the command line.
    let o = admin(&m, &["vault", "ls", "--password", "x"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("leave out --password"), "{}", o.stderr);
    let o = admin(&m, &["--url", "http://elsewhere", "vault", "ls"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("--url"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_and_unreachable_exit_codes() {
    let m = Mock::start().await;
    m.add_user("alice", "alice-pw");
    let url = m.url.clone();
    let wrong = tokio::task::spawn_blocking(move || {
        run_env(
            &["admin", "vault", "ls", "--json"],
            &[
                ("LSYNC_ADMIN_URL", &url),
                ("LSYNC_ADMIN_USER", ADMIN),
                ("LSYNC_ADMIN_PASSWORD", "nope"),
            ],
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(wrong.code, 8, "{}", wrong.stderr);
    assert_eq!(wrong.json()["error"]["kind"], "auth");
    assert!(!wrong.stderr.contains("nope"));
    let url = m.url.clone();
    let not_admin = tokio::task::spawn_blocking(move || {
        run_env(
            &["admin", "user", "ls"],
            &[
                ("LSYNC_ADMIN_URL", &url),
                ("LSYNC_ADMIN_USER", "alice"),
                ("LSYNC_ADMIN_PASSWORD", "alice-pw"),
            ],
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(not_admin.code, 8, "{}", not_admin.stderr);
    assert!(not_admin.stderr.contains("not a server admin"), "{}", not_admin.stderr);
    let gone = tokio::task::spawn_blocking(|| {
        run_env(
            &["admin", "doctor", "--json"],
            &[
                ("LSYNC_ADMIN_URL", "http://127.0.0.1:9"),
                ("LSYNC_ADMIN_USER", ADMIN),
                ("LSYNC_ADMIN_PASSWORD", ADMIN_PASSWORD),
            ],
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(gone.code, 9, "{}", gone.stderr);
    assert_eq!(gone.json()["error"]["kind"], "unreachable");
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_and_fixes_only_what_is_wrong() {
    let m = Mock::start().await;
    let o = admin(&m, &["doctor", "--json"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(o.json()["wrong"], 0);

    m.with(|s| {
        s.config.get_mut("chttpd").unwrap().remove("require_valid_user");
        s.config
            .get_mut("couchdb")
            .unwrap()
            .insert("max_document_size".into(), "8000000".into());
        s.config
            .get_mut("cors")
            .unwrap()
            .insert("origins".into(), "https://notes.example.net".into());
        s.config
            .entry("couch_peruser".into())
            .or_default()
            .insert("enable".into(), "true".into());
        s.dbs.remove("_replicator");
        s.cluster_state = "cluster_disabled".into();
    });
    m.clear();
    let o = admin(&m, &["doctor", "--json"]).await;
    assert_eq!(o.code, 3, "{}", o.stderr);
    let j = o.json();
    let status = |n: &str| {
        j["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == n)
            .unwrap_or_else(|| panic!("no check {n}"))["status"]
            .clone()
    };
    assert_eq!(status("chttpd/require_valid_user"), "wrong");
    assert_eq!(status("chttpd_auth/require_valid_user"), "ok");
    assert_eq!(status("couchdb/max_document_size"), "wrong");
    assert_eq!(status("cors/origins"), "wrong");
    assert_eq!(status("single-node setup"), "wrong");
    assert_eq!(status("couch_peruser/enable"), "info");
    assert_eq!(j["wrong"], 4);
    assert!(m.writes().is_empty(), "{:?}", m.writes());

    // A dry run lists the writes and sends none.
    let o = admin(&m, &["doctor", "--fix", "--dry-run", "--json"]).await;
    assert_eq!(o.code, 3);
    let j = o.json();
    assert_eq!(j["dry_run"], true);
    let paths: Vec<&str> = j["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "/_replicator",
            "/_node/_local/_config/chttpd/require_valid_user",
            "/_node/_local/_config/couchdb/max_document_size",
            "/_node/_local/_config/cors/origins"
        ]
    );
    assert!(m.writes().is_empty(), "{:?}", m.writes());

    let o = admin(&m, &["doctor", "--fix"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout
            .contains("changed couchdb/max_document_size: 8000000 -> 50000000"),
        "{}",
        o.stdout
    );
    assert_eq!(m.writes().len(), 4, "{:?}", m.writes());
    m.with(|s| {
        assert_eq!(s.config["chttpd"]["require_valid_user"], "true");
        assert_eq!(
            s.config["cors"]["origins"],
            "https://notes.example.net,app://obsidian.md,capacitor://localhost,http://localhost"
        );
        // Reported only, never changed.
        assert_eq!(s.config["couch_peruser"]["enable"], "true");
        assert!(s.dbs.contains_key("_replicator"));
        s.cluster_state = "cluster_finished".into();
    });
    let o = admin(&m, &["doctor"]).await;
    assert_eq!(o.code, 0, "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn users() {
    let m = Mock::start().await;
    // Generated, shown once, and it works.
    let o = admin(&m, &["user", "add", "alice", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let j = o.json();
    assert_eq!(j["result"], "created");
    let pw = j["password"].as_str().unwrap().to_string();
    assert_eq!(pw.len(), 24);
    assert_eq!(m.with(|s| s.passwords["alice"].clone()), pw);
    // Again: unchanged, no password.
    m.clear();
    let o = admin(&m, &["user", "add", "alice", "--json"]).await;
    assert_eq!(o.json()["result"], "unchanged");
    assert_eq!(o.json()["password"], Value::Null);
    let o = admin_in(
        &m,
        &["user", "add", "alice", "--password-stdin", "--json"],
        Some(&format!("{pw}\n")),
    )
    .await;
    assert_eq!(o.json()["result"], "unchanged");
    // Another password: a conflict, nothing changed.
    let o = admin_in(&m, &["user", "add", "alice", "--password-stdin"], Some("other\n")).await;
    assert_eq!(o.code, 7, "{}", o.stderr);
    assert!(m.writes().is_empty(), "{:?}", m.writes());
    // A dry run sends nothing and shows no password.
    let o = admin_in(
        &m,
        &["user", "add", "bob", "--password-stdin", "--dry-run", "--json"],
        Some("bob-secret\n"),
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(!o.stdout.contains("bob-secret"), "{}", o.stdout);
    assert_eq!(o.json()["requests"][0]["body"]["password"], "***");
    assert!(m.writes().is_empty());
    let o = admin_in(&m, &["user", "add", "bob", "--password-stdin"], Some("bob-secret\n")).await;
    assert_eq!(o.code, 0);
    assert!(!o.stdout.contains("bob-secret"));
    // passwd
    let o = admin_in(
        &m,
        &["user", "passwd", "bob", "--password-stdin", "--json"],
        Some("bob-2\n"),
    )
    .await;
    assert_eq!(o.json()["result"], "changed");
    assert_eq!(m.with(|s| s.passwords["bob"].clone()), "bob-2");
    let o = admin_in(
        &m,
        &["user", "passwd", "bob", "--password-stdin", "--json"],
        Some("bob-2\n"),
    )
    .await;
    assert_eq!(o.json()["result"], "unchanged");
    let o = admin(&m, &["user", "passwd", "carol"]).await;
    assert_eq!(o.code, 6);
    let o = admin(&m, &["user", "add", "_admin"]).await;
    assert_eq!(o.code, 1);

    // ls: the vaults each can reach and owns, and open ones plainly.
    m.add_db("notes-alice", livesync_security("alice", &["alice", "bob"]), &[]);
    m.add_db("public", json!({}), &[]);
    let o = admin(&m, &["user", "ls", "--json"]).await;
    let j = o.json();
    let alice = j["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["name"] == "alice")
        .unwrap()
        .clone();
    assert_eq!(alice["owns"], json!(["notes-alice"]));
    assert_eq!(alice["vaults"], json!(["notes-alice", "public"]));
    assert_eq!(j["open_vaults"], json!(["public"]));
    let o = admin(&m, &["user", "ls"]).await;
    assert!(o.stdout.contains("OPEN TO EVERY USER: public"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn user_rm_takes_the_name_out_first_and_refuses_an_owner() {
    let m = Mock::start().await;
    m.add_user("alice", "a");
    m.add_user("bob", "b");
    m.add_db("notes-alice", livesync_security("alice", &["alice", "bob"]), &[]);
    m.add_db("only-bob", livesync_security("alice", &["bob"]), &[]);
    let o = admin(&m, &["user", "rm", "alice", "--yes", "alice"]).await;
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("owns notes-alice, only-bob"), "{}", o.stderr);
    // bob is the only member of only-bob: removing him would open it.
    let o = admin(&m, &["user", "rm", "bob", "--yes", "bob"]).await;
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("only-bob"), "{}", o.stderr);
    m.with(|s| {
        s.dbs.get_mut("only-bob").unwrap().security = livesync_security("alice", &["alice", "bob"]);
    });
    // No terminal and no --yes, or the wrong name: refused.
    let o = admin(&m, &["user", "rm", "bob"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("--yes bob"), "{}", o.stderr);
    let o = admin(&m, &["user", "rm", "bob", "--yes", "alice"]).await;
    assert_eq!(o.code, 2);
    assert!(m.writes().is_empty(), "{:?}", m.writes());
    let o = admin(&m, &["user", "rm", "bob", "--dry-run", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json()["requests"].as_array().unwrap().len(), 3);
    assert!(m.writes().is_empty());
    let o = admin(&m, &["user", "rm", "bob", "--yes", "bob", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json()["vaults_updated"], json!(["notes-alice", "only-bob"]));
    assert_eq!(
        m.writes(),
        [
            "PUT /notes-alice/_security",
            "PUT /only-bob/_security",
            "DELETE /_users/org.couchdb.user:bob?rev=1-a"
        ]
    );
    assert_eq!(m.security("notes-alice")["members"]["names"], json!(["alice"]));
    let o = admin(&m, &["user", "rm", "bob", "--yes", "bob"]).await;
    assert_eq!(o.code, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_create_is_closed_prepared_and_idempotent() {
    let m = Mock::start().await;
    let o = admin(&m, &["vault", "create", "notes-alice", "--owner", "alice"]).await;
    assert_eq!(o.code, 6, "{}", o.stderr);
    m.add_user("alice", "a");
    m.add_user("bob", "b");
    m.clear();
    let o = admin(
        &m,
        &[
            "vault",
            "create",
            "notes-alice",
            "--owner",
            "alice",
            "--dry-run",
            "--json",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json()["requests"].as_array().unwrap().len(), 5);
    assert!(m.writes().is_empty());
    assert!(m.db("notes-alice").is_none());

    let o = admin(&m, &["vault", "create", "notes-alice", "--owner", "alice", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json()["result"], "created");
    // Closed before anything is in it, the version document last.
    assert_eq!(
        m.writes(),
        [
            "PUT /notes-alice",
            "PUT /notes-alice/_security",
            "PUT /notes-alice/_local/obsydian_livesync_milestone",
            "PUT /notes-alice/_local/obsidian_livesync_sync_parameters",
            "PUT /notes-alice/obsydian_livesync_version"
        ]
    );
    let db = m.db("notes-alice").unwrap();
    assert_eq!(db.security, livesync_security("alice", &["alice"]));
    assert_eq!(db.docs["obsydian_livesync_version"]["version"], 12);
    let ms = &db.local["obsydian_livesync_milestone"];
    assert_eq!(ms["tweak_values"]["PREFERRED"]["pathNormalizationVersion"], 0);
    assert_eq!(ms["accepted_nodes"], json!([]));
    assert_eq!(
        db.local["obsidian_livesync_sync_parameters"]["pbkdf2salt"]
            .as_str()
            .unwrap()
            .len(),
        44
    );

    // Again: unchanged. Another owner: a conflict. Neither writes.
    m.clear();
    let o = admin(&m, &["vault", "create", "notes-alice", "--owner", "alice", "--json"]).await;
    assert_eq!(o.json()["result"], "unchanged");
    let o = admin(&m, &["vault", "create", "notes-alice", "--owner", "bob", "--json"]).await;
    assert_eq!(o.code, 7);
    assert_eq!(o.json()["error"]["kind"], "conflict");
    assert!(m.writes().is_empty(), "{:?}", m.writes());

    // A database with data that is not a vault this command made.
    m.add_db("other", livesync_security("alice", &["alice"]), &[json!({"_id": "x"})]);
    let o = admin(&m, &["vault", "create", "other", "--owner", "alice"]).await;
    assert_eq!(o.code, 7, "{}", o.stderr);
    // NFC path identity, set up by a client: lsync would refuse it.
    m.add_db(
        "nfc",
        livesync_security("alice", &["alice"]),
        &[json!({"_id": "obsydian_livesync_version", "type": "versioninfo", "version": 13, "used_features": ["nfc-path-identity-v1"]})],
    );
    let o = admin(&m, &["vault", "create", "nfc", "--owner", "alice"]).await;
    assert_eq!(o.code, 7, "{}", o.stderr);
    assert!(o.stderr.contains("nfc-path-identity-v1"), "{}", o.stderr);
    assert!(m.writes().is_empty(), "{:?}", m.writes());
    // Invalid names never reach the server.
    let o = admin(&m, &["vault", "create", "_users", "--owner", "alice"]).await;
    assert_eq!(o.code, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_half_made_vault_says_what_it_left_and_is_finished_by_a_rerun() {
    let m = Mock::start().await;
    m.add_user("alice", "a");
    // Fails after the milestone: closed, with the milestone guarding it.
    m.fail_once("PUT", "/v1/_local/obsidian_livesync_sync_parameters");
    let o = admin(&m, &["vault", "create", "v1", "--owner", "alice"]).await;
    assert_eq!(o.code, 1, "{}", o.stderr);
    assert!(
        o.stderr.contains("left created and closed to all but alice, with its milestone but not the rest (sync parameters, version document)"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("again to finish"), "{}", o.stderr);
    m.clear();
    let o = admin(&m, &["vault", "create", "v1", "--owner", "alice", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json()["result"], "completed");
    assert_eq!(o.json()["written"], json!(["sync parameters", "version document"]));
    assert_eq!(
        m.writes(),
        [
            "PUT /v1/_local/obsidian_livesync_sync_parameters",
            "PUT /v1/obsydian_livesync_version"
        ]
    );
    // Fails before its _security: the server's default (admin only), empty.
    m.fail_once("PUT", "/v2/_security");
    let o = admin(&m, &["vault", "create", "v2", "--owner", "alice"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("default security"), "{}", o.stderr);
    assert_eq!(m.security("v2"), mock::admin_only());
    let o = admin(&m, &["vault", "create", "v2", "--owner", "alice", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.json()["result"], "completed");
    assert_eq!(m.security("v2"), livesync_security("alice", &["alice"]));
    assert_eq!(m.db("v2").unwrap().local.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn share_unshare_ls_rm() {
    let m = Mock::start().await;
    m.add_user("alice", "a");
    m.add_user("bob", "b");
    let o = admin(&m, &["vault", "create", "notes", "--owner", "alice"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = admin(&m, &["vault", "share", "notes", "--with", "carol"]).await;
    assert_eq!(o.code, 6);
    let o = admin(&m, &["vault", "share", "nope", "--with", "bob"]).await;
    assert_eq!(o.code, 6);
    m.clear();
    let o = admin(&m, &["vault", "share", "notes", "--with", "bob", "--dry-run"]).await;
    assert_eq!(o.code, 0);
    assert!(m.writes().is_empty());
    let o = admin(&m, &["vault", "share", "notes", "--with", "bob", "--json"]).await;
    assert_eq!(o.json()["result"], "shared");
    assert_eq!(m.security("notes")["members"]["names"], json!(["alice", "bob"]));
    let o = admin(&m, &["vault", "share", "notes", "--with", "bob", "--json"]).await;
    assert_eq!(o.json()["result"], "unchanged");

    let o = admin(&m, &["vault", "ls", "--member", "bob", "--json"]).await;
    let v = &o.json()["vaults"][0];
    assert_eq!(v["name"], "notes");
    assert_eq!(v["owner"], "alice");
    assert_eq!(v["members"], json!(["alice", "bob"]));
    assert_eq!(v["open"], false);
    assert_eq!(v["livesync"], true);
    assert_eq!(v["lsync"], "yes");
    assert_eq!(v["doc_count"], 1);

    let o = admin(&m, &["vault", "unshare", "notes", "--from", "alice"]).await;
    assert_eq!(o.code, 2, "{}", o.stderr);
    let o = admin(&m, &["vault", "unshare", "notes", "--from", "bob", "--json"]).await;
    assert_eq!(o.json()["result"], "unshared");
    assert_eq!(m.security("notes")["members"]["names"], json!(["alice"]));
    let o = admin(&m, &["vault", "unshare", "notes", "--from", "bob", "--json"]).await;
    assert_eq!(o.json()["result"], "unchanged");
    let o = admin(&m, &["vault", "ls", "--member", "bob", "--json"]).await;
    assert_eq!(o.json()["vaults"], json!([]));

    // An open database is shown as such; sharing closes it.
    m.add_db(
        "wide",
        json!({"admins": {"names": [], "roles": []}, "members": {"names": [], "roles": []}}),
        &[json!({"_id": "a"})],
    );
    let o = admin(&m, &["vault", "ls"]).await;
    assert!(o.stdout.contains("OPEN TO EVERY USER"), "{}", o.stdout);
    let o = admin(&m, &["vault", "ls", "--member", "bob", "--json"]).await;
    assert_eq!(o.json()["vaults"][0]["name"], "wide");
    assert_eq!(o.json()["vaults"][0]["open"], true);
    assert_eq!(o.json()["vaults"][0]["livesync"], false);
    let o = admin(&m, &["vault", "share", "wide", "--with", "bob", "--json"]).await;
    assert_eq!(o.json()["was_open"], true);

    // rm: refused without --yes off a terminal, or with the wrong name.
    m.clear();
    let o = admin(&m, &["vault", "rm", "notes"]).await;
    assert_eq!(o.code, 2);
    let o = admin(&m, &["vault", "rm", "notes", "--yes", "note"]).await;
    assert_eq!(o.code, 2);
    let o = admin(&m, &["vault", "rm", "notes", "--dry-run", "--json"]).await;
    assert_eq!(o.json()["requests"][0]["method"], "DELETE");
    assert!(m.writes().is_empty());
    let o = admin(&m, &["vault", "rm", "notes", "--yes", "notes", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(m.db("notes").is_none());
    let o = admin(&m, &["vault", "rm", "notes", "--yes", "notes"]).await;
    assert_eq!(o.code, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_uri_holds_the_vault_and_its_settings() {
    let m = Mock::start().await;
    m.add_user("alice", "alice-pw");
    m.add_user("bob", "bob-pw");
    let o = admin(&m, &["vault", "create", "notes", "--owner", "alice"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = admin(&m, &["vault", "setup-uri", "notes", "--for", "bob"]).await;
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("share it first"), "{}", o.stderr);
    m.add_db("plain", livesync_security("alice", &["alice"]), &[]);
    let o = admin(&m, &["vault", "setup-uri", "plain", "--for", "alice"]).await;
    assert_eq!(o.code, 2, "{}", o.stderr);

    // Generated passphrase, no password.
    m.clear();
    let o = admin(
        &m,
        &[
            "vault",
            "setup-uri",
            "notes",
            "--for",
            "alice",
            "--public-url",
            "https://couch.example.net/",
            "--json",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(m.writes().is_empty());
    let j = o.json();
    let pass = j["passphrase"].as_str().unwrap();
    assert_eq!(j["password_included"], false);
    let s: Value = serde_json::from_str(&setup_uri::decode(j["uri"].as_str().unwrap(), pass).unwrap()).unwrap();
    assert_eq!(s["couchDB_URI"], "https://couch.example.net");
    assert_eq!(s["couchDB_USER"], "alice");
    assert_eq!(s["couchDB_PASSWORD"], "");
    assert_eq!(s["couchDB_DBNAME"], "notes");
    assert_eq!(s["remoteType"], "");
    assert_eq!(s["pathNormalizationVersion"], 0);
    assert_eq!(s["encrypt"], false);
    assert_eq!(s["customChunkSize"], 0);
    assert_eq!(
        j["lsync"],
        json!([
            "lsync account add alice --url https://couch.example.net --user alice",
            "lsync vault add notes --account alice --db notes --folder ~/notes"
        ])
    );
    // Passphrase and password from stdin, the password checked first.
    let o = admin_in(
        &m,
        &[
            "vault",
            "setup-uri",
            "notes",
            "--for",
            "alice",
            "--passphrase-stdin",
            "--password-stdin",
            "--json",
        ],
        Some("my phrase\nwrong\n"),
    )
    .await;
    assert_eq!(o.code, 1, "{}", o.stderr);
    let o = admin_in(
        &m,
        &[
            "vault",
            "setup-uri",
            "notes",
            "--for",
            "alice",
            "--passphrase-stdin",
            "--password-stdin",
            "--json",
        ],
        Some("my phrase\nalice-pw\n"),
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let j = o.json();
    assert_eq!(j["passphrase"], Value::Null);
    assert_eq!(j["password_included"], true);
    let s: Value = serde_json::from_str(&setup_uri::decode(j["uri"].as_str().unwrap(), "my phrase").unwrap()).unwrap();
    assert_eq!(s["couchDB_PASSWORD"], "alice-pw");
    assert_eq!(s["couchDB_URI"], m.url.as_str());
}
