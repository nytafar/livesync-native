//! The admin's connection: reads go to the server, writes are recorded
//! (with secrets taken out) and, unless this is a dry run, sent.

use super::{fail, AdminEnv, Kind};
use anyhow::Result;
use livesync_remote::admin::Method;
use livesync_remote::admin::{Reply, Server};
use livesync_remote::RemoteError;
use serde::Serialize;
use serde_json::Value;
use std::sync::Mutex;

/// A write, as a dry run prints it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Planned {
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
}

impl Planned {
    pub fn line(&self) -> String {
        match &self.body {
            Some(b) => format!("{} {} {}", self.method, self.path, b),
            None => format!("{} {}", self.method, self.path),
        }
    }
}

pub struct Admin {
    server: Server,
    user: String,
    dry_run: bool,
    planned: Mutex<Vec<Planned>>,
}

/// Fields that hold a secret in a body, shown as `***`: a password, or a
/// user document's hash of one.
const SECRET_FIELDS: [&str; 4] = ["password", "password_sha", "derived_key", "salt"];

fn redact(body: &Value) -> Value {
    match body {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let v = if SECRET_FIELDS.contains(&k.as_str()) {
                        Value::String("***".into())
                    } else {
                        redact(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        v => v.clone(),
    }
}

impl Admin {
    /// The connection, unchecked (the doctor checks it as it goes).
    pub fn new(env: &AdminEnv, dry_run: bool) -> Result<Admin> {
        let server = Server::new(&env.url, Some(&env.user), Some(env.password.expose()))
            .map_err(|e| fail(Kind::Error, format!("LSYNC_ADMIN_URL: {e}")))?;
        Ok(Admin {
            server,
            user: env.user.clone(),
            dry_run,
            planned: Mutex::new(Vec::new()),
        })
    }

    /// The connection, once the server answered and took the credentials
    /// as a server admin's.
    pub async fn connect(env: &AdminEnv, dry_run: bool) -> Result<Admin> {
        let a = Admin::new(env, dry_run)?;
        a.check_admin().await?;
        Ok(a)
    }

    /// `GET /_session`: the server answers, the credentials are good, and
    /// they are a server admin's. Returns the roles.
    pub async fn check_admin(&self) -> Result<Vec<String>> {
        let r = self.get(&["_session"], &[]).await?;
        if r.status == 401 {
            return Err(fail(
                Kind::Auth,
                format!(
                    "the server at {} refused LSYNC_ADMIN_USER and LSYNC_ADMIN_PASSWORD (401)",
                    self.url()
                ),
            ));
        }
        if !r.ok() {
            return Err(fail(
                Kind::Error,
                format!(
                    "unexpected answer to GET /_session ({}): {}; is LSYNC_ADMIN_URL a CouchDB server?",
                    r.status,
                    r.reason()
                ),
            ));
        }
        let roles: Vec<String> = r
            .body
            .pointer("/userCtx/roles")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if !roles.iter().any(|r| r == "_admin") {
            let name = r.body.pointer("/userCtx/name").and_then(Value::as_str).unwrap_or("");
            return Err(fail(
                Kind::Auth,
                if name.is_empty() {
                    format!("the server at {} did not log LSYNC_ADMIN_USER in", self.url())
                } else {
                    format!("{name} is not a server admin on {} (no _admin role)", self.url())
                },
            ));
        }
        Ok(roles)
    }

    pub fn url(&self) -> String {
        self.server.url().to_string()
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn planned(&self) -> Vec<Planned> {
        self.planned.lock().unwrap().clone()
    }

    /// `/a/b?c=d`, relative to the server URL.
    fn path(&self, segments: &[&str], query: &[(&str, &str)]) -> String {
        let u = self.server.url_of(segments, query);
        let base = self.server.url().path().trim_end_matches('/');
        let p = u.path().strip_prefix(base).unwrap_or(u.path());
        match u.query() {
            Some(q) => format!("{p}?{q}"),
            None => p.to_string(),
        }
    }

    fn unreachable(&self, e: RemoteError) -> anyhow::Error {
        fail(
            Kind::Unreachable,
            format!("cannot reach the server at {}: {e}", self.url()),
        )
    }

    pub async fn get(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<Reply> {
        let r = self
            .server
            .request(Method::GET, segments, query, None)
            .await
            .map_err(|e| self.unreachable(e))?;
        Ok(r)
    }

    /// A JSON document: `None` on a 404, an error on anything but 2xx.
    pub async fn get_json(&self, segments: &[&str]) -> Result<Option<Value>> {
        let r = self.get(segments, &[]).await?;
        if r.status == 404 {
            return Ok(None);
        }
        Ok(Some(self.expect(r, "GET", segments)?))
    }

    /// The body of a 2xx answer, else an error naming the request.
    pub fn expect(&self, r: Reply, method: &str, segments: &[&str]) -> Result<Value> {
        if r.ok() {
            return Ok(r.body);
        }
        let kind = if r.status == 401 { Kind::Auth } else { Kind::Error };
        Err(fail(
            kind,
            format!(
                "unexpected answer to {method} {} ({}): {}",
                self.path(segments, &[]),
                r.status,
                r.reason()
            ),
        ))
    }

    /// A write: recorded, and sent unless this is a dry run (`None` then).
    pub async fn write(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Option<Reply>> {
        self.planned.lock().unwrap().push(Planned {
            method: method.to_string(),
            path: self.path(segments, query),
            body: body.map(redact),
        });
        if self.dry_run {
            return Ok(None);
        }
        let r = self
            .server
            .request(method, segments, query, body)
            .await
            .map_err(|e| self.unreachable(e))?;
        Ok(Some(r))
    }

    /// A write that must succeed (2xx), in a dry run assumed to.
    pub async fn write_ok(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<()> {
        let m = method.to_string();
        if let Some(r) = self.write(method, segments, query, body).await? {
            self.expect(r, &m, segments)?;
        }
        Ok(())
    }

    /// Whether `user` can log in with `password` (never in a dry run's plan:
    /// it writes nothing).
    pub async fn password_works(&self, user: &str, password: &str) -> Result<bool> {
        Ok(self
            .server
            .session_as(user, password)
            .await
            .map_err(|e| self.unreachable(e))?
            .is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secrets_are_redacted() {
        let b = json!({"name":"a","password":"p","derived_key":"k","salt":"s","nested":{"password":"q"},"roles":[]});
        assert_eq!(
            redact(&b),
            json!({"name":"a","password":"***","derived_key":"***","salt":"***","nested":{"password":"***"},"roles":[]})
        );
    }
}
