//! `lsync admin doctor [--fix]`: the server settings Self-hosted LiveSync
//! depends on, as upstream's `couchdb-init.sh` sets them (and
//! `scripts/ci/couchdb-init.sh` here), each with its current and expected
//! value. `--fix` sets only what is reported wrong.

use super::client::Admin;
use super::{fail, Kind, Report, EXIT_NEEDS_ATTENTION};
use anyhow::Result;
use livesync_remote::admin::Method;
use serde_json::{json, Value};

/// The origins the plugin's apps send (desktop, mobile, and a local one).
const ORIGINS: [&str; 3] = ["app://obsidian.md", "capacitor://localhost", "http://localhost"];
const SYSTEM_DBS: [&str; 2] = ["_users", "_replicator"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Status {
    Ok,
    Wrong,
    Fixed,
    /// Reported only, never changed.
    Info,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Wrong => "wrong",
            Status::Fixed => "fixed",
            Status::Info => "info",
        }
    }
}

#[derive(Debug, Clone)]
enum Fix {
    Config {
        section: &'static str,
        key: &'static str,
        value: String,
    },
    CreateDbs(Vec<&'static str>),
}

#[derive(Debug, Clone)]
struct Check {
    name: String,
    current: String,
    expected: String,
    status: Status,
    fix: Option<Fix>,
}

/// The node's configuration, `section -> key -> value`.
struct Config(Value);

impl Config {
    fn get(&self, section: &str, key: &str) -> Option<String> {
        self.0.get(section)?.get(key)?.as_str().map(str::to_string)
    }
}

fn shown(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "(unset)".into())
}

/// A setting that must be exactly `want` (`ok` decides, for looser ones).
fn exact(c: &Config, section: &'static str, key: &'static str, want: &str, ok: impl Fn(&str) -> bool) -> Check {
    let cur = c.get(section, key);
    let good = cur.as_deref().is_some_and(ok);
    Check {
        name: format!("{section}/{key}"),
        current: shown(&cur),
        expected: want.into(),
        status: if good { Status::Ok } else { Status::Wrong },
        fix: (!good).then(|| Fix::Config {
            section,
            key,
            value: want.into(),
        }),
    }
}

/// A size that must be at least `min`.
fn at_least(c: &Config, section: &'static str, key: &'static str, min: u64) -> Check {
    let cur = c.get(section, key);
    let good = cur
        .as_deref()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_some_and(|n| n >= min);
    Check {
        name: format!("{section}/{key}"),
        current: shown(&cur),
        expected: format!("{min} or more"),
        status: if good { Status::Ok } else { Status::Wrong },
        fix: (!good).then(|| Fix::Config {
            section,
            key,
            value: min.to_string(),
        }),
    }
}

fn origins(c: &Config) -> Check {
    let cur = c.get("cors", "origins");
    let have: Vec<String> = cur
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let missing: Vec<&str> = if have.iter().any(|o| o == "*") {
        Vec::new()
    } else {
        ORIGINS
            .iter()
            .copied()
            .filter(|o| !have.iter().any(|h| h == o))
            .collect()
    };
    let mut all = have.clone();
    all.extend(missing.iter().map(|s| s.to_string()));
    Check {
        name: "cors/origins".into(),
        current: shown(&cur),
        expected: format!("{} among them (or *)", ORIGINS.join(",")),
        status: if missing.is_empty() { Status::Ok } else { Status::Wrong },
        fix: (!missing.is_empty()).then(|| Fix::Config {
            section: "cors",
            key: "origins",
            value: all.join(","),
        }),
    }
}

fn evaluate(c: &Config, state: &str, dbs: &[String]) -> Vec<Check> {
    let missing: Vec<&'static str> = SYSTEM_DBS
        .iter()
        .copied()
        .filter(|d| !dbs.iter().any(|x| x == d))
        .collect();
    let setup_ok = matches!(state, "single_node_enabled" | "cluster_finished") && missing.is_empty();
    let is_true = |v: &str| v.trim() == "true";
    let peruser = c.get("couch_peruser", "enable");
    let default_security = c.get("couchdb", "default_security");
    vec![
        Check {
            name: "single-node setup".into(),
            current: if missing.is_empty() {
                format!("{state}; {} present", SYSTEM_DBS.join(", "))
            } else {
                format!("{state}; {} missing", missing.join(", "))
            },
            expected: format!(
                "single_node_enabled or cluster_finished, with {}",
                SYSTEM_DBS.join(", ")
            ),
            status: if setup_ok { Status::Ok } else { Status::Wrong },
            // The databases users and replication need; the rest of the
            // setup (bind address, admins) stays the server's.
            fix: (!missing.is_empty()).then(|| Fix::CreateDbs(missing.clone())),
        },
        exact(c, "chttpd", "require_valid_user", "true", is_true),
        exact(c, "chttpd_auth", "require_valid_user", "true", is_true),
        exact(c, "httpd", "WWW-Authenticate", "Basic realm=\"couchdb\"", |v| {
            v.trim_start().starts_with("Basic")
        }),
        at_least(c, "chttpd", "max_http_request_size", 4_294_967_296),
        at_least(c, "couchdb", "max_document_size", 50_000_000),
        exact(c, "chttpd", "enable_cors", "true", is_true),
        exact(c, "httpd", "enable_cors", "true", is_true),
        origins(c),
        exact(c, "cors", "credentials", "true", is_true),
        Check {
            name: "couchdb/default_security".into(),
            current: default_security.clone().unwrap_or_else(|| "(unset: admin_only)".into()),
            expected: "admin_only (a new database is closed until `vault create` sets its _security)".into(),
            status: if default_security.as_deref().is_none_or(|v| v.trim() == "admin_only") {
                Status::Ok
            } else {
                Status::Wrong
            },
            fix: default_security
                .as_deref()
                .is_some_and(|v| v.trim() != "admin_only")
                .then(|| Fix::Config {
                    section: "couchdb",
                    key: "default_security",
                    value: "admin_only".into(),
                }),
        },
        Check {
            name: "couch_peruser/enable".into(),
            current: peruser.clone().unwrap_or_else(|| "(unset: false)".into()),
            expected: "reported only, never changed".into(),
            status: Status::Info,
            fix: None,
        },
    ]
}

fn change_text(fix: &Fix, current: &str) -> String {
    match fix {
        Fix::Config { section, key, value } => format!("{section}/{key}: {current} -> {value}"),
        Fix::CreateDbs(d) => format!("created {}", d.join(", ")),
    }
}

pub async fn run(admin: &Admin, fix: bool) -> Result<Report> {
    let root = admin.get(&[], &[]).await?;
    if !root.ok() || root.body.get("couchdb").and_then(Value::as_str) != Some("Welcome") {
        return Err(fail(
            Kind::Error,
            format!(
                "{} does not answer as CouchDB ({}): no {{\"couchdb\":\"Welcome\"}} at its root",
                admin.url(),
                root.status
            ),
        ));
    }
    let version = root
        .body
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let roles = admin.check_admin().await?;
    let cfg = admin.get(&["_node", "_local", "_config"], &[]).await?;
    let cfg = Config(admin.expect(cfg, "GET", &["_node", "_local", "_config"])?);
    let setup = admin.get(&["_cluster_setup"], &[]).await?;
    let state = admin
        .expect(setup, "GET", &["_cluster_setup"])?
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let dbs = admin.get(&["_all_dbs"], &[]).await?;
    let dbs: Vec<String> = admin
        .expect(dbs, "GET", &["_all_dbs"])?
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();

    let major = version.split('.').next().and_then(|m| m.parse::<u32>().ok());
    let mut checks = vec![
        Check {
            name: "server".into(),
            current: format!("CouchDB {version}"),
            expected: "CouchDB".into(),
            status: Status::Ok,
            fix: None,
        },
        Check {
            name: "credentials".into(),
            current: format!("{} ({})", admin.user(), roles.join(", ")),
            expected: "a server admin (_admin)".into(),
            status: Status::Ok,
            fix: None,
        },
        Check {
            name: "CouchDB version".into(),
            current: version.clone(),
            expected: "3.x or later".into(),
            status: if major.is_some_and(|m| m >= 3) {
                Status::Ok
            } else {
                Status::Wrong
            },
            fix: None,
        },
    ];
    checks.extend(evaluate(&cfg, &state, &dbs));

    let mut changes = Vec::new();
    if fix {
        for c in checks.iter_mut() {
            let Some(f) = c.fix.clone() else { continue };
            if c.status != Status::Wrong {
                continue;
            }
            let before = c.current.clone();
            match &f {
                Fix::Config { section, key, value } => {
                    admin
                        .write_ok(
                            Method::PUT,
                            &["_node", "_local", "_config", section, key],
                            &[],
                            Some(&Value::String(value.clone())),
                        )
                        .await
                        .map_err(|e| {
                            fail(
                                super::kind_of(&e),
                                format!("{e}; changed before it: {}", changes_or_none(&changes)),
                            )
                        })?;
                    if !admin.dry_run() {
                        c.current = value.clone();
                    }
                }
                Fix::CreateDbs(d) => {
                    for db in d {
                        admin.write_ok(Method::PUT, &[db], &[], None).await.map_err(|e| {
                            fail(
                                super::kind_of(&e),
                                format!("{e}; changed before it: {}", changes_or_none(&changes)),
                            )
                        })?;
                    }
                }
            }
            changes.push(change_text(&f, &before));
            if !admin.dry_run() {
                c.status = Status::Fixed;
            }
        }
    }
    let wrong = checks.iter().filter(|c| c.status == Status::Wrong).count();
    let mut text = vec![format!(
        "server {}: CouchDB {version}, logged in as {} (a server admin)",
        admin.url(),
        admin.user()
    )];
    for c in &checks {
        let expected = match c.status {
            Status::Info => format!("({})", c.expected),
            _ => format!("expected {}", c.expected),
        };
        text.push(format!(
            "  {:<6} {:<32} {:<36} {expected}",
            match c.status {
                Status::Wrong => "WRONG",
                s => s.name(),
            },
            c.name,
            c.current,
        ));
    }
    for ch in &changes {
        text.push(format!(
            "{} {ch}",
            if admin.dry_run() { "would change" } else { "changed" }
        ));
    }
    if wrong > 0 {
        let fixable = checks
            .iter()
            .filter(|c| c.status == Status::Wrong && c.fix.is_some())
            .count();
        text.push(if fix {
            format!(
                "{wrong} wrong{}",
                if admin.dry_run() {
                    " (dry run: nothing changed)"
                } else {
                    ""
                }
            )
        } else if fixable > 0 {
            format!("{wrong} wrong; `lsync admin doctor --fix` sets {fixable} of them")
        } else {
            format!("{wrong} wrong")
        });
    } else {
        text.push("all good".into());
    }
    let json = json!({
        "server": admin.url(),
        "couchdb_version": version,
        "user": admin.user(),
        "checks": checks.iter().map(|c| json!({
            "name": c.name,
            "current": c.current,
            "expected": c.expected,
            "status": c.status.name(),
            "fixable": c.fix.is_some(),
        })).collect::<Vec<_>>(),
        "changes": changes,
        "wrong": wrong,
    });
    let mut r = Report::new(json, text);
    if wrong > 0 {
        r.code = EXIT_NEEDS_ATTENTION;
    }
    Ok(r)
}

fn changes_or_none(c: &[String]) -> String {
    if c.is_empty() {
        "nothing".into()
    } else {
        c.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_and_fixes() {
        let c = Config(json!({
            "chttpd": {"require_valid_user": "true", "max_http_request_size": "8589934592", "enable_cors": "true"},
            "chttpd_auth": {},
            "couchdb": {"max_document_size": "8000000"},
            "cors": {"origins": "https://example.net", "credentials": "true"},
        }));
        let checks = evaluate(&c, "cluster_finished", &["_users".into()]);
        let by = |n: &str| checks.iter().find(|c| c.name == n).unwrap().clone();
        assert_eq!(by("chttpd/require_valid_user").status, Status::Ok);
        assert_eq!(by("chttpd_auth/require_valid_user").status, Status::Wrong);
        assert_eq!(by("chttpd/max_http_request_size").status, Status::Ok);
        assert_eq!(by("couchdb/max_document_size").status, Status::Wrong);
        assert!(matches!(by("single-node setup").fix, Some(Fix::CreateDbs(ref d)) if d == &vec!["_replicator"]));
        match by("cors/origins").fix {
            Some(Fix::Config { value, .. }) => {
                assert_eq!(
                    value,
                    "https://example.net,app://obsidian.md,capacitor://localhost,http://localhost"
                )
            }
            f => panic!("{f:?}"),
        }
        assert_eq!(by("couchdb/default_security").status, Status::Ok);
        assert_eq!(by("couch_peruser/enable").status, Status::Info);
        assert!(by("couch_peruser/enable").fix.is_none());
    }
}
