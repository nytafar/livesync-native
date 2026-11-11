//! An in-process CouchDB server for `lsync admin`: basic auth (a server
//! admin, and the users in `_users`), `/_session`, `/_cluster_setup`,
//! `/_node/_local/_config`, `/_all_dbs`, databases (create, info, delete),
//! `_security`, documents with revisions, `_local` documents and
//! `_all_docs` by key range. Users' passwords are kept apart from their
//! documents, as CouchDB keeps only a hash. Records every request, and can
//! fail a chosen one, so tests can assert what was written and in which
//! order, and what a half-done command leaves.

#![allow(dead_code)]

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub const ADMIN: &str = "root";
pub const ADMIN_PASSWORD: &str = "admin-secret-Q7";

#[derive(Clone, Debug, Default)]
pub struct Db {
    pub docs: BTreeMap<String, Value>,
    pub local: BTreeMap<String, Value>,
    pub security: Value,
}

#[derive(Default)]
pub struct MockState {
    pub config: BTreeMap<String, BTreeMap<String, String>>,
    pub cluster_state: String,
    pub dbs: BTreeMap<String, Db>,
    /// User passwords (CouchDB keeps a hash in the document).
    pub passwords: BTreeMap<String, String>,
    /// (method, path with query) of every request.
    pub requests: Vec<(String, String)>,
    /// Answer this request (method, path) once with a 500.
    pub fail: Option<(String, String)>,
    pub version: String,
}

#[derive(Clone)]
pub struct Mock {
    pub state: Arc<Mutex<MockState>>,
    pub url: String,
}

/// CouchDB 3's security for a new database (`default_security = admin_only`).
pub fn admin_only() -> Value {
    json!({"members": {"roles": ["_admin"]}, "admins": {"roles": ["_admin"]}})
}

impl Mock {
    /// A server set up the way LiveSync wants it (`couchdb-init.sh`).
    pub async fn start() -> Mock {
        let mut st = MockState {
            cluster_state: "single_node_enabled".into(),
            version: "3.5.1".into(),
            ..Default::default()
        };
        let mut set = |s: &str, k: &str, v: &str| {
            st.config.entry(s.into()).or_default().insert(k.into(), v.into());
        };
        set("chttpd", "require_valid_user", "true");
        set("chttpd_auth", "require_valid_user", "true");
        set("httpd", "WWW-Authenticate", "Basic realm=\"couchdb\"");
        set("chttpd", "max_http_request_size", "4294967296");
        set("couchdb", "max_document_size", "50000000");
        set("chttpd", "enable_cors", "true");
        set("httpd", "enable_cors", "true");
        set(
            "cors",
            "origins",
            "app://obsidian.md,capacitor://localhost,http://localhost",
        );
        set("cors", "credentials", "true");
        for d in ["_users", "_replicator"] {
            st.dbs.insert(
                d.into(),
                Db {
                    security: admin_only(),
                    ..Default::default()
                },
            );
        }
        let state = Arc::new(Mutex::new(st));
        let app = Router::new().fallback(handle).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Mock {
            state,
            url: format!("http://{addr}"),
        }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut MockState) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    pub fn add_user(&self, name: &str, password: &str) {
        self.with(|s| {
            let id = format!("org.couchdb.user:{name}");
            s.dbs.get_mut("_users").unwrap().docs.insert(
                id.clone(),
                json!({"_id": id, "_rev": "1-a", "name": name, "type": "user", "roles": [], "password_scheme": "pbkdf2"}),
            );
            s.passwords.insert(name.into(), password.into());
        });
    }

    /// A database made by hand, with this `_security` and these documents.
    pub fn add_db(&self, name: &str, security: Value, docs: &[Value]) {
        self.with(|s| {
            let mut db = Db {
                security,
                ..Default::default()
            };
            for d in docs {
                let id = d["_id"].as_str().unwrap().to_string();
                let mut d = d.clone();
                d["_rev"] = json!("1-x");
                db.docs.insert(id, d);
            }
            s.dbs.insert(name.into(), db);
        });
    }

    pub fn db(&self, name: &str) -> Option<Db> {
        self.with(|s| s.dbs.get(name).cloned())
    }

    pub fn security(&self, name: &str) -> Value {
        self.db(name).unwrap().security
    }

    /// The requests that would change something (not GET or HEAD).
    pub fn writes(&self) -> Vec<String> {
        self.with(|s| {
            s.requests
                .iter()
                .filter(|(m, _)| m != "GET" && m != "HEAD")
                .map(|(m, p)| format!("{m} {p}"))
                .collect()
        })
    }

    pub fn clear(&self) {
        self.with(|s| s.requests.clear());
    }

    pub fn fail_once(&self, method: &str, path: &str) {
        self.with(|s| s.fail = Some((method.into(), path.into())));
    }
}

type S = State<Arc<Mutex<MockState>>>;

fn err(status: StatusCode, error: &str, reason: &str) -> Response {
    (status, Json(json!({"error": error, "reason": reason}))).into_response()
}

fn ok(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

/// The logged-in user: (name, roles), or `None`.
fn login(st: &MockState, headers: &HeaderMap) -> Option<(String, Vec<String>)> {
    let h = headers.get("authorization")?.to_str().ok()?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(h.strip_prefix("Basic ")?)
        .ok()?;
    let s = String::from_utf8(raw).ok()?;
    let (u, p) = s.split_once(':')?;
    if u == ADMIN && p == ADMIN_PASSWORD {
        return Some((u.into(), vec!["_admin".into()]));
    }
    if st.passwords.get(u).is_some_and(|x| x == p) {
        let roles = st.dbs["_users"].docs[&format!("org.couchdb.user:{u}")]["roles"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        return Some((u.into(), roles));
    }
    None
}

fn decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned()
}

fn next_rev(old: Option<&Value>) -> String {
    let n = old
        .and_then(|d| d.get("_rev"))
        .and_then(Value::as_str)
        .and_then(|r| r.split('-').next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0);
    format!("{}-{:x}", n + 1, n * 7919 + 17)
}

async fn handle(State(st): S, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let mut st = st.lock().unwrap();
    let path_q = match uri.query() {
        Some(q) => format!("{}?{}", uri.path(), q),
        None => uri.path().to_string(),
    };
    st.requests.push((method.to_string(), path_q.clone()));
    if st
        .fail
        .as_ref()
        .is_some_and(|(m, p)| *m == method.as_str() && *p == path_q)
    {
        st.fail = None;
        return err(StatusCode::INTERNAL_SERVER_ERROR, "unknown_error", "injected failure");
    }
    let segs: Vec<String> = uri
        .path()
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(decode)
        .collect();
    let query: BTreeMap<String, String> = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let Some((user, roles)) = login(&st, &headers) else {
        return err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Name or password is incorrect.",
        );
    };
    let body: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let s: Vec<&str> = segs.iter().map(String::as_str).collect();
    if s == ["_session"] && method == Method::GET {
        return ok(
            StatusCode::OK,
            json!({"ok": true, "userCtx": {"name": user, "roles": roles}}),
        );
    }
    if !roles.iter().any(|r| r == "_admin") {
        return err(StatusCode::FORBIDDEN, "forbidden", "You are not a server admin.");
    }
    match (method.clone(), s.as_slice()) {
        (Method::GET, []) => ok(
            StatusCode::OK,
            json!({"couchdb": "Welcome", "version": st.version, "vendor": {"name": "mock"}}),
        ),
        (Method::GET, ["_cluster_setup"]) => ok(StatusCode::OK, json!({"state": st.cluster_state})),
        (Method::GET, ["_node", "_local", "_config"]) => {
            let mut v = serde_json::to_value(&st.config).unwrap();
            v["admins"] = json!({ADMIN: "-pbkdf2-hash"});
            ok(StatusCode::OK, v)
        }
        (Method::PUT, ["_node", "_local", "_config", section, key]) => {
            let Some(Value::String(new)) = body else {
                return err(StatusCode::BAD_REQUEST, "bad_request", "a JSON string");
            };
            let old = st
                .config
                .entry(section.to_string())
                .or_default()
                .insert(key.to_string(), new)
                .unwrap_or_default();
            ok(StatusCode::OK, Value::String(old))
        }
        (Method::GET, ["_all_dbs"]) => ok(StatusCode::OK, json!(st.dbs.keys().collect::<Vec<_>>())),
        (Method::PUT, [db]) => {
            if st.dbs.contains_key(*db) {
                return err(
                    StatusCode::PRECONDITION_FAILED,
                    "file_exists",
                    "The database could not be created, the file already exists.",
                );
            }
            st.dbs.insert(
                db.to_string(),
                Db {
                    security: admin_only(),
                    ..Default::default()
                },
            );
            ok(StatusCode::CREATED, json!({"ok": true}))
        }
        (Method::DELETE, [db]) => match st.dbs.remove(*db) {
            Some(_) => ok(StatusCode::OK, json!({"ok": true})),
            None => err(StatusCode::NOT_FOUND, "not_found", "Database does not exist."),
        },
        (m, [db, rest @ ..]) => {
            let Some(d) = st.dbs.get_mut(*db) else {
                return err(StatusCode::NOT_FOUND, "not_found", "Database does not exist.");
            };
            match (m, rest) {
                (Method::GET, []) => {
                    let n = d.docs.len() as u64;
                    ok(
                        StatusCode::OK,
                        json!({"db_name": db, "doc_count": n, "doc_del_count": 0,
                               "sizes": {"file": 4096 + n * 1000, "active": n * 900, "external": n * 800}}),
                    )
                }
                (Method::GET, ["_security"]) => ok(StatusCode::OK, d.security.clone()),
                (Method::PUT, ["_security"]) => {
                    d.security = body.unwrap_or(json!({}));
                    ok(StatusCode::OK, json!({"ok": true}))
                }
                (Method::GET, ["_all_docs"]) => {
                    let key = |k: &str| query.get(k).and_then(|v| serde_json::from_str::<String>(v).ok());
                    let (start, end) = (key("startkey"), key("endkey"));
                    let rows: Vec<Value> = d
                        .docs
                        .iter()
                        .filter(|(id, _)| {
                            start.as_ref().is_none_or(|s| *id >= s) && end.as_ref().is_none_or(|e| *id <= e)
                        })
                        .map(|(id, doc)| json!({"id": id, "key": id, "value": {"rev": doc["_rev"]}, "doc": doc}))
                        .collect();
                    ok(
                        StatusCode::OK,
                        json!({"total_rows": d.docs.len(), "offset": 0, "rows": rows}),
                    )
                }
                (Method::GET, ["_local", id]) => match d.local.get(*id) {
                    Some(v) => ok(StatusCode::OK, v.clone()),
                    None => err(StatusCode::NOT_FOUND, "not_found", "missing"),
                },
                (Method::PUT, ["_local", id]) => {
                    let mut v = body.unwrap_or(json!({}));
                    v["_id"] = json!(format!("_local/{id}"));
                    v["_rev"] = json!("0-1");
                    d.local.insert(id.to_string(), v);
                    ok(
                        StatusCode::CREATED,
                        json!({"ok": true, "id": format!("_local/{id}"), "rev": "0-1"}),
                    )
                }
                (Method::GET, [id]) => match d.docs.get(*id) {
                    Some(v) => ok(StatusCode::OK, v.clone()),
                    None => err(StatusCode::NOT_FOUND, "not_found", "missing"),
                },
                (Method::PUT, [id]) => {
                    let mut v = body.unwrap_or(json!({}));
                    let old = d.docs.get(*id);
                    let given = v.get("_rev").and_then(Value::as_str).map(str::to_string);
                    let current = old
                        .and_then(|o| o.get("_rev"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if given != current {
                        return err(StatusCode::CONFLICT, "conflict", "Document update conflict.");
                    }
                    let rev = next_rev(old);
                    v["_id"] = json!(id);
                    v["_rev"] = json!(rev);
                    let mut password = None;
                    if *db == "_users" {
                        if let Some(p) = v.as_object_mut().and_then(|o| o.remove("password")) {
                            password = p.as_str().map(str::to_string);
                            v["password_scheme"] = json!("pbkdf2");
                        }
                    }
                    d.docs.insert(id.to_string(), v.clone());
                    if let Some(p) = password {
                        let name = v["name"].as_str().unwrap_or_default().to_string();
                        st.passwords.insert(name, p);
                    }
                    ok(StatusCode::CREATED, json!({"ok": true, "id": id, "rev": rev}))
                }
                (Method::DELETE, [id]) => {
                    let cur = d
                        .docs
                        .get(*id)
                        .and_then(|o| o.get("_rev"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    match cur {
                        None => err(StatusCode::NOT_FOUND, "not_found", "missing"),
                        Some(r) if query.get("rev") != Some(&r) => {
                            err(StatusCode::CONFLICT, "conflict", "Document update conflict.")
                        }
                        Some(_) => {
                            let removed = d.docs.remove(*id).unwrap();
                            if *db == "_users" {
                                let name = removed["name"].as_str().unwrap_or_default().to_string();
                                st.passwords.remove(&name);
                            }
                            ok(StatusCode::OK, json!({"ok": true}))
                        }
                    }
                }
                _ => err(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "not in the mock"),
            }
        }
        _ => err(StatusCode::NOT_FOUND, "not_found", "not in the mock"),
    }
}
