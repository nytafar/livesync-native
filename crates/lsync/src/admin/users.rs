//! `lsync admin user add|ls|passwd|rm`: documents in `_users`
//! (`org.couchdb.user:NAME`), and the names in each vault's `_security`.

use super::client::Admin;
use super::security::Security;
use super::vaults::{confirm_destructive, scan_security};
use super::{check_user_name, fail, Kind, Report, Stdin};
use anyhow::Result;
use livesync_host::secret::Secret;
use livesync_remote::admin::Method;
use serde_json::{json, Value};

pub(crate) fn user_doc_id(name: &str) -> String {
    format!("org.couchdb.user:{name}")
}

/// The user's document in `_users`, or `None`.
pub(crate) async fn get_user(admin: &Admin, name: &str) -> Result<Option<Value>> {
    admin.get_json(&["_users", &user_doc_id(name)]).await
}

/// A user's roles, from their document.
pub(crate) fn roles_of(doc: &Value) -> Vec<String> {
    doc.get("roles")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The password given on stdin, or a new one (`true` when generated).
fn password(password_stdin: bool) -> Result<(Secret, bool)> {
    if password_stdin {
        Ok((Stdin::new().next("password")?, false))
    } else {
        Ok((Secret::new(super::setup_uri::random_secret(24)), true))
    }
}

pub async fn add(admin: &Admin, name: &str, password_stdin: bool) -> Result<Report> {
    check_user_name(name)?;
    let (pw, generated) = password(password_stdin)?;
    if get_user(admin, name).await?.is_some() {
        // Exists: the same user when the password given is its password.
        if password_stdin && !admin.password_works(name, pw.expose()).await? {
            return Err(fail(
                Kind::Conflict,
                format!("user {name} exists with another password; nothing was changed (set it with `lsync admin user passwd {name}`)"),
            ));
        }
        return Ok(Report::new(
            json!({"user": name, "result": "unchanged", "password": null, "password_generated": false}),
            vec![if password_stdin {
                format!("user {name}: unchanged (exists, with this password)")
            } else {
                format!("user {name}: unchanged (exists; its password was not changed, set a new one with `lsync admin user passwd {name}`)")
            }],
        ));
    }
    let doc = json!({
        "_id": user_doc_id(name),
        "name": name,
        "type": "user",
        "roles": [],
        "password": pw.expose(),
    });
    admin
        .write_ok(Method::PUT, &["_users", &user_doc_id(name)], &[], Some(&doc))
        .await?;
    let shown = (generated && !admin.dry_run()).then(|| pw.expose().to_string());
    let mut text = vec![format!("user {name}: created")];
    if let Some(p) = &shown {
        text.push(format!("password: {p}"));
        text.push("(shown once; it is not stored anywhere else)".into());
    }
    Ok(Report::new(
        json!({"user": name, "result": "created", "password": shown, "password_generated": generated}),
        text,
    ))
}

pub async fn passwd(admin: &Admin, name: &str, password_stdin: bool) -> Result<Report> {
    check_user_name(name)?;
    let (pw, generated) = password(password_stdin)?;
    let Some(mut doc) = get_user(admin, name).await? else {
        return Err(fail(Kind::NotFound, format!("no user {name}")));
    };
    if password_stdin && admin.password_works(name, pw.expose()).await? {
        return Ok(Report::new(
            json!({"user": name, "result": "unchanged", "password": null, "password_generated": false}),
            vec![format!("user {name}: unchanged (it has this password)")],
        ));
    }
    let o = doc
        .as_object_mut()
        .ok_or_else(|| fail(Kind::Error, format!("the document of user {name} is not an object")))?;
    // The server hashes it and drops the old hash fields.
    o.insert("password".into(), Value::String(pw.expose().to_string()));
    let r = admin
        .write(Method::PUT, &["_users", &user_doc_id(name)], &[], Some(&doc))
        .await?;
    if let Some(r) = r {
        if r.status == 409 {
            return Err(fail(
                Kind::Error,
                format!("user {name} changed while its password was set; nothing was changed, try again"),
            ));
        }
        admin.expect(r, "PUT", &["_users", &user_doc_id(name)])?;
    }
    let shown = (generated && !admin.dry_run()).then(|| pw.expose().to_string());
    let mut text = vec![format!("user {name}: password changed")];
    if let Some(p) = &shown {
        text.push(format!("password: {p}"));
        text.push("(shown once; it is not stored anywhere else)".into());
    }
    Ok(Report::new(
        json!({"user": name, "result": "changed", "password": shown, "password_generated": generated}),
        text,
    ))
}

pub async fn ls(admin: &Admin) -> Result<Report> {
    let r = admin
        .get(
            &["_users", "_all_docs"],
            &[
                ("include_docs", "true"),
                ("startkey", "\"org.couchdb.user:\""),
                ("endkey", "\"org.couchdb.user;\""),
            ],
        )
        .await?;
    let body = admin.expect(r, "GET", &["_users", "_all_docs"])?;
    let vaults = scan_security(admin).await?;
    let mut users = Vec::new();
    for row in body.get("rows").and_then(Value::as_array).into_iter().flatten() {
        let Some(doc) = row.get("doc") else { continue };
        let Some(name) = doc.get("name").and_then(Value::as_str) else {
            continue;
        };
        let roles = roles_of(doc);
        let reach: Vec<&str> = vaults
            .iter()
            .filter(|(_, s)| s.can_reach(name, &roles))
            .map(|(n, _)| n.as_str())
            .collect();
        let owns: Vec<&str> = vaults
            .iter()
            .filter(|(_, s)| s.owns(name))
            .map(|(n, _)| n.as_str())
            .collect();
        users.push(json!({"name": name, "roles": roles, "vaults": reach, "owns": owns}));
    }
    let open: Vec<&str> = vaults
        .iter()
        .filter(|(_, s)| s.open())
        .map(|(n, _)| n.as_str())
        .collect();
    let mut text = Vec::new();
    if users.is_empty() {
        text.push("no users".to_string());
    } else {
        text.push(format!("{:<20} {:<24} {:<24} roles", "user", "owns", "can open"));
        for u in &users {
            let list = |k: &str| {
                let v: Vec<&str> = u[k].as_array().unwrap().iter().filter_map(Value::as_str).collect();
                if v.is_empty() {
                    "-".to_string()
                } else {
                    v.join(",")
                }
            };
            text.push(format!(
                "{:<20} {:<24} {:<24} {}",
                u["name"].as_str().unwrap_or(""),
                list("owns"),
                list("vaults"),
                list("roles")
            ));
        }
    }
    if !open.is_empty() {
        text.push(format!(
            "OPEN TO EVERY USER: {} (no members; `lsync admin vault share NAME --with USER` closes it)",
            open.join(", ")
        ));
    }
    Ok(Report::new(json!({"users": users, "open_vaults": open}), text))
}

pub async fn rm(admin: &Admin, name: &str, yes: Option<&str>) -> Result<Report> {
    check_user_name(name)?;
    let doc = get_user(admin, name).await?;
    let vaults = scan_security(admin).await?;
    let owned: Vec<&str> = vaults
        .iter()
        .filter(|(_, s)| s.owns(name))
        .map(|(n, _)| n.as_str())
        .collect();
    let member_of: Vec<(&String, Security)> = vaults
        .iter()
        .filter_map(|(n, s)| s.without_member(name).map(|less| (n, less)))
        .collect();
    if doc.is_none() && member_of.is_empty() {
        return Err(fail(Kind::NotFound, format!("no user {name}, and no vault names it")));
    }
    if !owned.is_empty() {
        return Err(fail(
            Kind::Refused,
            format!(
                "user {name} owns {}; delete those vaults first (`lsync admin vault rm`); nothing was changed",
                owned.join(", ")
            ),
        ));
    }
    let would_open: Vec<&str> = member_of
        .iter()
        .filter(|(_, less)| less.open())
        .map(|(n, _)| n.as_str())
        .collect();
    if !would_open.is_empty() {
        return Err(fail(
            Kind::Refused,
            format!(
                "user {name} is the only member of {}: without them it would be open to every user; share it with someone else first; nothing was changed",
                would_open.join(", ")
            ),
        ));
    }
    let names: Vec<&str> = member_of.iter().map(|(n, _)| n.as_str()).collect();
    confirm_destructive(
        admin,
        "user",
        name,
        yes,
        &format!(
            "Remove user {name}{}?",
            if names.is_empty() {
                String::new()
            } else {
                format!(" and their access to {}", names.join(", "))
            }
        ),
    )?;
    // Names first: a user made again later with this name must not find
    // access left behind by a half-done removal.
    let mut done: Vec<&str> = Vec::new();
    for (vault, less) in &member_of {
        let r = admin
            .write_ok(Method::PUT, &[vault, "_security"], &[], Some(&less.to_value()))
            .await;
        if let Err(e) = r {
            return Err(fail(
                super::kind_of(&e),
                format!(
                    "{e}; user {name} still exists{}; run this again to finish",
                    if done.is_empty() {
                        String::new()
                    } else {
                        format!(", and was already taken out of {}", done.join(", "))
                    }
                ),
            ));
        }
        done.push(vault);
    }
    if let Some(doc) = &doc {
        let rev = doc.get("_rev").and_then(Value::as_str).unwrap_or_default();
        let r = admin
            .write(Method::DELETE, &["_users", &user_doc_id(name)], &[("rev", rev)], None)
            .await;
        let r = match r {
            Ok(Some(r)) => Some(r),
            Ok(None) => None,
            Err(e) => {
                return Err(fail(
                    super::kind_of(&e),
                    format!("{e}; user {name} was taken out of every vault but still exists; run this again to finish"),
                ))
            }
        };
        if let Some(r) = r {
            if let Err(e) = admin.expect(r, "DELETE", &["_users", &user_doc_id(name)]) {
                return Err(fail(
                    super::kind_of(&e),
                    format!("{e}; user {name} was taken out of every vault but still exists; run this again to finish"),
                ));
            }
        }
    }
    let mut text = vec![format!(
        "user {name}: {}",
        if doc.is_some() {
            "removed"
        } else {
            "was already removed"
        }
    )];
    if !names.is_empty() {
        text.push(format!("  taken out of {}", names.join(", ")));
    }
    Ok(Report::new(
        json!({"user": name, "result": "removed", "user_existed": doc.is_some(), "vaults_updated": names}),
        text,
    ))
}
