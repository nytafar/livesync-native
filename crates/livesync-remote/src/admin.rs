//! CouchDB server administration over HTTP: any path on the server (system
//! databases, `_node/_local/_config`, a database's `_security`), with the
//! status and JSON body of every answer, so the caller decides what a 404
//! or a 409 means. For `lsync admin`; the sync engine uses [`crate::Couch`].
//!
//! The server URL never holds credentials here: they are moved into basic
//! auth, and no error names the URL with them.

use crate::{http_client, RemoteError, Result};
pub use reqwest::Method;
use serde_json::Value;
use url::Url;

/// One CouchDB server, as one user.
#[derive(Clone)]
pub struct Server {
    http: reqwest::Client,
    base: Url,
    user: Option<String>,
    password: Option<String>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Server({})", self.base)
    }
}

/// A server's answer: its status and its body (JSON, or the body's text as a
/// JSON string when it is not JSON, or null when empty).
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// CouchDB's `error` and `reason`, or the start of the body.
    pub fn reason(&self) -> String {
        match (self.body.get("error"), self.body.get("reason")) {
            (Some(Value::String(e)), Some(Value::String(r))) => format!("{e}: {r}"),
            (Some(Value::String(e)), _) => e.clone(),
            _ => {
                let s = self.body.to_string();
                s.chars().take(200).collect()
            }
        }
    }
}

impl Server {
    /// `url` is the server root (`https://couch.example.net`, or a path
    /// prefix behind a proxy). Credentials in it are moved into basic auth;
    /// `user` and `password` win over them.
    pub fn new(url: &str, user: Option<&str>, password: Option<&str>) -> Result<Server> {
        let mut base =
            Url::parse(url.trim()).map_err(|e| RemoteError::Url(format!("the server URL is not valid: {e}")))?;
        match base.scheme() {
            "http" | "https" => {}
            _ => {
                return Err(RemoteError::Url(
                    "the server URL must start with http:// or https://".into(),
                ))
            }
        }
        if base.cannot_be_a_base() {
            return Err(RemoteError::Url("the server URL cannot be a base".into()));
        }
        let mut u = user.map(str::to_string).filter(|s| !s.is_empty());
        let mut p = password.map(str::to_string);
        if !base.username().is_empty() {
            u.get_or_insert_with(|| userinfo(base.username()));
            if p.is_none() {
                p = base.password().map(userinfo);
            }
            let _ = base.set_username("");
            let _ = base.set_password(None);
        }
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        Ok(Server {
            http: http_client()?,
            base,
            user: u,
            password: p,
        })
    }

    /// The server URL, without credentials.
    pub fn url(&self) -> &Url {
        &self.base
    }

    /// The URL of a path given as segments (each percent-encoded as one
    /// segment), with an optional query.
    pub fn url_of(&self, segments: &[&str], query: &[(&str, &str)]) -> Url {
        let mut u = self.base.clone();
        {
            let mut s = u.path_segments_mut().expect("checked in new");
            s.pop_if_empty();
            for seg in segments {
                s.push(seg);
            }
        }
        if !query.is_empty() {
            u.query_pairs_mut().extend_pairs(query);
        }
        u
    }

    /// Send one request and read the whole answer. Only transport trouble is
    /// an error; every HTTP status is returned.
    pub async fn request(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Reply> {
        let url = self.url_of(segments, query);
        let what = format!("{method} /{}", segments.join("/"));
        let mut rb = self.http.request(method, url).header("Accept", "application/json");
        if let Some(u) = &self.user {
            rb = rb.basic_auth(u, self.password.as_deref());
        }
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let resp = rb.send().await.map_err(|e| RemoteError::Transport {
            what: what.clone(),
            source: e.without_url(),
        })?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| RemoteError::Transport {
            what,
            source: e.without_url(),
        })?;
        let body = if bytes.iter().all(u8::is_ascii_whitespace) {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        Ok(Reply { status, body })
    }

    /// Whether `user` with `password` can log in (`GET /_session` as them):
    /// `Some(name)` as the server knows them, `None` when refused.
    pub async fn session_as(&self, user: &str, password: &str) -> Result<Option<String>> {
        let mut rb = self
            .http
            .get(self.url_of(&["_session"], &[]))
            .header("Accept", "application/json");
        rb = rb.basic_auth(user, Some(password));
        let resp = rb.send().await.map_err(|e| RemoteError::Transport {
            what: "GET /_session".into(),
            source: e.without_url(),
        })?;
        if resp.status().as_u16() == 401 {
            return Ok(None);
        }
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.map_err(|e| RemoteError::Decode {
            what: "GET /_session".into(),
            msg: e.to_string(),
        })?;
        if !(200..300).contains(&status) {
            return Err(RemoteError::Http {
                status,
                what: "GET /_session".into(),
                body: v.to_string(),
            });
        }
        Ok(v.pointer("/userCtx/name").and_then(Value::as_str).map(str::to_string))
    }
}

/// A percent-encoded part of the URL's userinfo (`+` stays `+`).
fn userinfo(s: &str) -> String {
    percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_leave_the_url() {
        let s = Server::new("http://admin:p%40s+s@127.0.0.1:5984/couch?x=1", None, None).unwrap();
        assert_eq!(s.url().as_str(), "http://127.0.0.1:5984/couch/");
        assert_eq!(s.user.as_deref(), Some("admin"));
        assert_eq!(s.password.as_deref(), Some("p@s+s"));
        assert_eq!(
            s.url_of(&["_users", "org.couchdb.user:a/b"], &[]).as_str(),
            "http://127.0.0.1:5984/couch/_users/org.couchdb.user:a%2Fb"
        );
        let s = Server::new("http://127.0.0.1:5984", Some("u"), Some("p")).unwrap();
        assert_eq!(
            s.url_of(&["db"], &[("a", "\"b\"")]).as_str(),
            "http://127.0.0.1:5984/db?a=%22b%22"
        );
        assert!(Server::new("ftp://x", None, None).is_err());
    }
}
