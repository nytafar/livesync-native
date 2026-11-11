//! `lsync admin vault create|share|unshare|ls|rm|setup-uri`: one database
//! per vault, ownership and access in its `_security`.

use super::client::Admin;
use super::security::{assess, prepared, LiveSync, PreparedDoc, Security};
use super::setup_uri::{self, Randoms};
use super::users::{get_user, roles_of};
use super::{check_user_name, check_vault_name, fail, kind_of, on_terminal, Kind, Report, Stdin};
use anyhow::Result;
use base64::Engine;
use livesync_model::doc::{MILESTONE_LOCAL_ID, SYNC_PARAMS_LOCAL_ID, VERSION_DOC_ID};
use livesync_model::gate;
use livesync_remote::admin::Method;
use serde_json::{json, Map, Value};

/// Every database but the server's own (`_users`, `_replicator`, ...).
pub(crate) async fn all_vaults(admin: &Admin) -> Result<Vec<String>> {
    let r = admin.get(&["_all_dbs"], &[]).await?;
    let v = admin.expect(r, "GET", &["_all_dbs"])?;
    let Some(a) = v.as_array() else {
        return Err(fail(Kind::Error, "unexpected answer to GET /_all_dbs: not a list"));
    };
    Ok(a.iter()
        .filter_map(Value::as_str)
        .filter(|n| !n.starts_with('_'))
        .map(str::to_string)
        .collect())
}

async fn security_of(admin: &Admin, vault: &str) -> Result<Option<Security>> {
    match admin.get_json(&[vault, "_security"]).await? {
        Some(v) => Ok(Some(
            Security::parse(&v).map_err(|e| fail(Kind::Error, format!("vault {vault}: {e}")))?,
        )),
        None => Ok(None),
    }
}

/// Each vault's `_security` (a database deleted meanwhile left out).
pub(crate) async fn scan_security(admin: &Admin) -> Result<Vec<(String, Security)>> {
    let mut out = Vec::new();
    for v in all_vaults(admin).await? {
        if let Some(s) = security_of(admin, &v).await? {
            out.push((v, s));
        }
    }
    Ok(out)
}

/// A destructive command goes ahead only with `--yes NAME`, or a yes on a
/// terminal (none needed for a dry run, which deletes nothing).
pub(crate) fn confirm_destructive(
    admin: &Admin,
    what: &str,
    name: &str,
    yes: Option<&str>,
    question: &str,
) -> Result<()> {
    match yes {
        Some(y) if y == name => Ok(()),
        Some(y) => Err(fail(
            Kind::Refused,
            format!("--yes names {y:?}, not the {what} {name:?}; nothing was changed"),
        )),
        None if admin.dry_run() => Ok(()),
        None if on_terminal() => {
            if crate::prompt::confirm(question, &format!("confirm with --yes {name}"))? {
                Ok(())
            } else {
                Err(fail(Kind::Refused, "not confirmed; nothing was changed"))
            }
        }
        None => Err(fail(
            Kind::Refused,
            format!("`lsync admin {what} rm` deletes; with no terminal to ask on, confirm it with --yes {name}"),
        )),
    }
}

/// A vault's LiveSync documents and its database info.
struct Docs {
    doc_count: u64,
    size: u64,
    version: Option<Value>,
    milestone: Option<Value>,
    params: Option<Value>,
}

async fn docs_of(admin: &Admin, vault: &str, info: &Value) -> Result<Docs> {
    Ok(Docs {
        doc_count: info.get("doc_count").and_then(Value::as_u64).unwrap_or(0),
        size: info.pointer("/sizes/file").and_then(Value::as_u64).unwrap_or(0),
        version: admin.get_json(&[vault, VERSION_DOC_ID]).await?,
        milestone: admin.get_json(&[vault, "_local", MILESTONE_LOCAL_ID]).await?,
        params: admin.get_json(&[vault, "_local", SYNC_PARAMS_LOCAL_ID]).await?,
    })
}

fn new_salt() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn now_ms() -> i64 {
    livesync_engine::vaultfs::now_ms()
}

/// Write `docs` in order; on a failure, say what is left.
async fn write_prepared(
    admin: &Admin,
    vault: &str,
    docs: &[PreparedDoc],
    left: &dyn Fn(&[&str]) -> String,
) -> Result<()> {
    let mut done: Vec<&str> = Vec::new();
    for d in docs {
        let segs: Vec<&str> = if d.id.starts_with("_local/") {
            vec![vault, "_local", &d.id["_local/".len()..]]
        } else {
            vec![vault, d.id.as_str()]
        };
        if let Err(e) = admin.write_ok(Method::PUT, &segs, &[], Some(&d.body)).await {
            return Err(fail(kind_of(&e), format!("{e}; {}", left(&done))));
        }
        done.push(d.what);
    }
    Ok(())
}

pub async fn create(admin: &Admin, name: &str, owner: &str) -> Result<Report> {
    check_vault_name(name)?;
    check_user_name(owner)?;
    if get_user(admin, owner).await?.is_none() {
        return Err(fail(
            Kind::NotFound,
            format!("no user {owner}; add it first with `lsync admin user add {owner}`"),
        ));
    }
    let again = format!(
        "run `lsync admin vault create {name} --owner {owner}` again to finish it, or delete it with `lsync admin vault rm {name}`"
    );
    let Some(info) = admin.get_json(&[name]).await? else {
        // A new vault: the database, closed at once, then its documents.
        let r = admin.write(Method::PUT, &[name], &[], None).await?;
        if let Some(r) = r {
            if r.status == 412 {
                return Err(fail(
                    Kind::Conflict,
                    format!("vault {name} was created by someone else just now; nothing was changed"),
                ));
            }
            admin.expect(r, "PUT", &[name])?;
        }
        let sec = Security::for_owner(owner);
        if let Err(e) = admin
            .write_ok(Method::PUT, &[name, "_security"], &[], Some(&sec.to_value()))
            .await
        {
            return Err(fail(
                kind_of(&e),
                format!(
                    "{e}; vault {name} is left created and empty, with the server's default security (only server admins can open it when couchdb/default_security is admin_only, CouchDB 3's default; see `lsync admin doctor`): {again}"
                ),
            ));
        }
        let docs = prepared(now_ms(), &new_salt());
        let all: Vec<&str> = docs.iter().map(|d| d.what).collect();
        write_prepared(admin, name, &docs, &|done| {
            format!(
                "vault {name} is left created and closed to all but {owner}, {}: {again}",
                if done.is_empty() {
                    format!("without its documents ({})", all.join(", "))
                } else {
                    format!(
                        "with its {} but not the rest ({})",
                        done.join(", "),
                        all[done.len()..].join(", ")
                    )
                }
            )
        })
        .await?;
        return Ok(Report::new(
            json!({"vault": name, "owner": owner, "result": "created", "written": all}),
            vec![
                format!("vault {name}: created, owned by {owner}, closed to everyone else"),
                format!("  prepared with its {}", all.join(", ")),
                format!("  give a device access with `lsync admin vault setup-uri {name} --for {owner}`"),
            ],
        ));
    };
    // It exists: the same vault, or half of one this command made, or a conflict.
    let sec = security_of(admin, name)
        .await?
        .ok_or_else(|| fail(Kind::Error, format!("vault {name} went away while it was read")))?;
    let docs = docs_of(admin, name, &info).await?;
    let unowned_and_empty = sec.owners().is_empty()
        && docs.doc_count == 0
        && docs.version.is_none()
        && docs.milestone.is_none()
        && docs.params.is_none();
    if !unowned_and_empty && sec.owners() != [owner.to_string()] {
        let who = if sec.owners().is_empty() {
            "no owner".to_string()
        } else {
            format!("owner {}", sec.owners().join(", "))
        };
        return Err(fail(
            Kind::Conflict,
            format!("vault {name} exists with {who}; nothing was changed"),
        ));
    }
    if !unowned_and_empty && sec.open() {
        return Err(fail(
            Kind::Conflict,
            format!("vault {name} exists, owned by {owner}, but open to every user of the server; nothing was changed (`lsync admin vault share {name} --with {owner}` closes it)"),
        ));
    }
    let fresh = prepared(now_ms(), &new_salt());
    let missing: Vec<PreparedDoc> = fresh
        .into_iter()
        .filter(|d| match d.what {
            "milestone" => docs.milestone.is_none(),
            "sync parameters" => docs.params.is_none(),
            _ => docs.version.is_none(),
        })
        .collect();
    if missing.is_empty() && !unowned_and_empty {
        return match assess(docs.version.as_ref(), docs.milestone.as_ref(), docs.doc_count) {
            LiveSync::Refused(r) => Err(fail(
                Kind::Conflict,
                format!("vault {name} exists, owned by {owner}, but lsync would refuse it: {r}"),
            )),
            _ => Ok(Report::new(
                json!({"vault": name, "owner": owner, "result": "unchanged", "written": []}),
                vec![format!("vault {name}: unchanged (exists, owned by {owner}, prepared)")],
            )),
        };
    }
    // Only what an earlier `vault create` of this vault would have left:
    // no documents but the version document.
    if docs.doc_count != u64::from(docs.version.is_some()) {
        return Err(fail(
            Kind::Conflict,
            format!(
                "vault {name} exists with {} documents but without its {}: not a vault this command made, or one a client already wrote to; nothing was changed",
                docs.doc_count,
                missing.iter().map(|d| d.what).collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    let find = |what: &str| missing.iter().find(|d| d.what == what).map(|d| d.body.clone());
    let version = docs.version.clone().or_else(|| find("version document"));
    let milestone = docs.milestone.clone().or_else(|| find("milestone"));
    if let LiveSync::Refused(r) = assess(version.as_ref(), milestone.as_ref(), 1) {
        return Err(fail(
            Kind::Conflict,
            format!("vault {name} exists, but lsync would refuse it: {r}; nothing was changed"),
        ));
    }
    if unowned_and_empty {
        let sec = Security::for_owner(owner);
        admin
            .write_ok(Method::PUT, &[name, "_security"], &[], Some(&sec.to_value()))
            .await
            .map_err(|e| {
                fail(
                    kind_of(&e),
                    format!("{e}; vault {name} is left empty and not closed to all but {owner}: {again}"),
                )
            })?;
    }
    let all: Vec<&str> = missing.iter().map(|d| d.what).collect();
    write_prepared(admin, name, &missing, &|done| {
        format!(
            "vault {name} is left closed to all but {owner}, still without its {}: {again}",
            all[done.len()..].join(", ")
        )
    })
    .await?;
    Ok(Report::new(
        json!({"vault": name, "owner": owner, "result": "completed", "written": all}),
        vec![format!(
            "vault {name}: completed (it existed, owned by {owner}); written now: {}",
            all.join(", ")
        )],
    ))
}

async fn vault_and_security(admin: &Admin, name: &str) -> Result<Security> {
    check_vault_name(name)?;
    if admin.get_json(&[name]).await?.is_none() {
        return Err(fail(Kind::NotFound, format!("no vault {name}")));
    }
    security_of(admin, name)
        .await?
        .ok_or_else(|| fail(Kind::NotFound, format!("no vault {name}")))
}

fn members_text(s: &Security) -> String {
    if s.open() {
        "everyone (open)".into()
    } else {
        let mut v = s.members.names.clone();
        v.extend(s.members.roles.iter().map(|r| format!("role:{r}")));
        v.join(", ")
    }
}

pub async fn share(admin: &Admin, name: &str, user: &str) -> Result<Report> {
    check_user_name(user)?;
    let sec = vault_and_security(admin, name).await?;
    if get_user(admin, user).await?.is_none() {
        return Err(fail(Kind::NotFound, format!("no user {user}")));
    }
    let Some(more) = sec.with_member(user) else {
        return Ok(Report::new(
            json!({"vault": name, "user": user, "result": "unchanged", "members": sec.members.names, "was_open": false}),
            vec![format!(
                "vault {name}: unchanged ({user} has access); members: {}",
                members_text(&sec)
            )],
        ));
    };
    admin
        .write_ok(Method::PUT, &[name, "_security"], &[], Some(&more.to_value()))
        .await?;
    let mut text = vec![format!(
        "vault {name}: shared with {user}; members: {}",
        members_text(&more)
    )];
    if sec.open() {
        text.push("  it was open to every user of the server; now only its owner and members can open it".to_string());
    }
    Ok(Report::new(
        json!({"vault": name, "user": user, "result": "shared", "members": more.members.names, "was_open": sec.open()}),
        text,
    ))
}

pub async fn unshare(admin: &Admin, name: &str, user: &str) -> Result<Report> {
    check_user_name(user)?;
    let sec = vault_and_security(admin, name).await?;
    if sec.owns(user) {
        return Err(fail(
            Kind::Refused,
            format!("{user} owns vault {name}; an owner keeps access (delete the vault with `lsync admin vault rm {name}`); nothing was changed"),
        ));
    }
    let Some(less) = sec.without_member(user) else {
        let note = if sec.open() {
            " (but the vault is open to every user)"
        } else {
            ""
        };
        return Ok(Report::new(
            json!({"vault": name, "user": user, "result": "unchanged", "members": sec.members.names}),
            vec![format!(
                "vault {name}: unchanged ({user} is not a member{note}); members: {}",
                members_text(&sec)
            )],
        ));
    };
    if less.open() {
        return Err(fail(
            Kind::Refused,
            format!("{user} is the only member of vault {name}: without them it would be open to every user of the server; nothing was changed"),
        ));
    }
    admin
        .write_ok(Method::PUT, &[name, "_security"], &[], Some(&less.to_value()))
        .await?;
    Ok(Report::new(
        json!({"vault": name, "user": user, "result": "unshared", "members": less.members.names}),
        vec![format!(
            "vault {name}: {user} no longer has access; members: {}",
            members_text(&less)
        )],
    ))
}

fn human_size(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KiB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

pub async fn ls(admin: &Admin, member: Option<&str>) -> Result<Report> {
    let roles = match member {
        None => Vec::new(),
        Some(u) => {
            check_user_name(u)?;
            let doc = get_user(admin, u)
                .await?
                .ok_or_else(|| fail(Kind::NotFound, format!("no user {u}")))?;
            roles_of(&doc)
        }
    };
    let mut rows = Vec::new();
    let mut text = Vec::new();
    for name in all_vaults(admin).await? {
        let Some(info) = admin.get_json(&[&name]).await? else {
            continue;
        };
        let Some(sec) = security_of(admin, &name).await? else {
            continue;
        };
        if let Some(u) = member {
            if !sec.can_reach(u, &roles) {
                continue;
            }
        }
        let d = docs_of(admin, &name, &info).await?;
        let ls = assess(d.version.as_ref(), d.milestone.as_ref(), d.doc_count);
        let refusal = match &ls {
            LiveSync::Refused(r) => Some(r.clone()),
            _ => None,
        };
        let owner = match sec.owners() {
            [one] => Some(one.clone()),
            _ => None,
        };
        text.push(format!(
            "{:<24} {:<14} {:>8} {:>10}  {:<8} {}",
            name,
            if sec.owners().is_empty() {
                "-".to_string()
            } else {
                sec.owners().join(",")
            },
            d.doc_count,
            human_size(d.size),
            ls.name(),
            if sec.open() {
                "OPEN TO EVERY USER".to_string()
            } else {
                members_text(&sec)
            }
        ));
        rows.push(json!({
            "name": name,
            "owner": owner,
            "owners": sec.owners(),
            "members": sec.members.names,
            "member_roles": sec.members.roles,
            "admin_roles": sec.admins.roles,
            "open": sec.open(),
            "doc_count": d.doc_count,
            "size_bytes": d.size,
            "livesync": ls.is_livesync(),
            "lsync": ls.name(),
            "refusal": refusal,
        }));
    }
    if text.is_empty() {
        text.push(match member {
            Some(u) => format!("no vault {u} can open"),
            None => "no vaults".into(),
        });
    } else {
        text.insert(
            0,
            format!(
                "{:<24} {:<14} {:>8} {:>10}  {:<8} members",
                "vault", "owner", "docs", "size", "livesync"
            ),
        );
        if rows.iter().any(|r| r["lsync"] == "refused") {
            text.push("(refused: a LiveSync database lsync's gate refuses; `--json` says why)".into());
        }
    }
    Ok(Report::new(json!({ "vaults": rows }), text))
}

pub async fn rm(admin: &Admin, name: &str, yes: Option<&str>) -> Result<Report> {
    check_vault_name(name)?;
    let Some(info) = admin.get_json(&[name]).await? else {
        return Err(fail(Kind::NotFound, format!("no vault {name}")));
    };
    let count = info.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
    confirm_destructive(
        admin,
        "vault",
        name,
        yes,
        &format!("Delete vault {name} ({count} documents) on the server, for every device and user?"),
    )?;
    admin.write_ok(Method::DELETE, &[name], &[], None).await?;
    Ok(Report::new(
        json!({"vault": name, "result": "removed", "doc_count": count}),
        vec![format!("vault {name}: deleted ({count} documents)")],
    ))
}

pub struct SetupUriOpts {
    pub public_url: String,
    pub passphrase_stdin: bool,
    pub password_stdin: bool,
    pub password_env: Option<String>,
}

/// A shell word: as is when it is plain, else in single quotes.
fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// A name `lsync.toml` takes, made from another one.
fn lsync_name(s: &str) -> String {
    let mut n: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if !n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        n.insert(0, 'v');
        n.truncate(64);
    }
    n
}

pub async fn setup_uri(admin: &Admin, name: &str, user: &str, o: &SetupUriOpts) -> Result<Report> {
    check_user_name(user)?;
    let sec = vault_and_security(admin, name).await?;
    let Some(udoc) = get_user(admin, user).await? else {
        return Err(fail(Kind::NotFound, format!("no user {user}")));
    };
    if !sec.can_reach(user, &roles_of(&udoc)) {
        return Err(fail(
            Kind::Refused,
            format!(
                "{user} cannot open vault {name}; share it first with `lsync admin vault share {name} --with {user}`"
            ),
        ));
    }
    let info = admin
        .get_json(&[name])
        .await?
        .ok_or_else(|| fail(Kind::NotFound, format!("no vault {name}")))?;
    let d = docs_of(admin, name, &info).await?;
    match assess(d.version.as_ref(), d.milestone.as_ref(), d.doc_count) {
        LiveSync::Ok => {}
        LiveSync::No => {
            return Err(fail(
                Kind::Refused,
                format!("vault {name} is not prepared for LiveSync (no milestone, no version document): a device given it would set it up anew, in a form lsync refuses; prepare it with `lsync admin vault create {name} --owner OWNER`"),
            ))
        }
        LiveSync::Refused(r) => {
            return Err(fail(
                Kind::Refused,
                format!("vault {name} is a LiveSync database lsync refuses ({r}); no setup URI for it"),
            ))
        }
    }
    let preferred: Map<String, Value> = d
        .milestone
        .as_ref()
        .and_then(|m| m.pointer(&format!("/tweak_values/{}", gate::PREFERRED)))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let server = {
        let u = url::Url::parse(o.public_url.trim())
            .map_err(|e| fail(Kind::Error, format!("the server URL for devices is not valid: {e}")))?;
        if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some() {
            return Err(fail(
                Kind::Error,
                "the server URL for devices must be http:// or https://, without credentials",
            ));
        }
        u.as_str().trim_end_matches('/').to_string()
    };
    let mut stdin = Stdin::new();
    let (passphrase, generated) = if o.passphrase_stdin {
        (stdin.next("passphrase")?, false)
    } else {
        (livesync_host::secret::Secret::new(setup_uri::random_secret(24)), true)
    };
    let password = if o.password_stdin {
        Some(stdin.next("password")?)
    } else if let Some(var) = &o.password_env {
        match std::env::var(var) {
            Ok(v) if !v.is_empty() => Some(livesync_host::secret::Secret::new(v)),
            _ => return Err(fail(Kind::Error, format!("{var} is not set (--password-env)"))),
        }
    } else {
        None
    };
    if let Some(p) = &password {
        if !admin.password_works(user, p.expose()).await? {
            return Err(fail(
                Kind::Error,
                format!("the server does not take the password given for {user}; no setup URI was made"),
            ));
        }
    }
    // The connection, and the vault's own PREFERRED settings, so a device
    // set up from it matches the vault (upstream's encoder may leave out
    // what is at its default; a receiving device fills those in).
    let mut s = Map::new();
    s.insert("couchDB_URI".into(), json!(server));
    s.insert("couchDB_USER".into(), json!(user));
    s.insert(
        "couchDB_PASSWORD".into(),
        json!(password.as_ref().map(|p| p.expose()).unwrap_or("")),
    );
    s.insert("couchDB_DBNAME".into(), json!(name));
    s.insert("remoteType".into(), json!(""));
    s.insert("encrypt".into(), json!(false));
    s.insert("passphrase".into(), json!(""));
    s.insert("usePathObfuscation".into(), json!(false));
    for (k, v) in preferred {
        s.insert(k, v);
    }
    for k in [
        "configPassphraseStore",
        "encryptedCouchDBConnection",
        "encryptedPassphrase",
        "encryptedIdDerivationKey",
    ] {
        s.insert(k.into(), json!(""));
    }
    let settings = serde_json::to_string(&Value::Object(s))?;
    let uri = setup_uri::encode(&settings, passphrase.expose(), &Randoms::new())?;
    let account = lsync_name(user);
    let vault = lsync_name(name);
    let lines = vec![
        format!(
            "lsync account add {} --url {} --user {}",
            shell_word(&account),
            shell_word(&server),
            shell_word(user)
        ),
        format!(
            "lsync vault add {} --account {} --db {} --folder ~/{}",
            shell_word(&vault),
            shell_word(&account),
            shell_word(name),
            shell_word(&vault)
        ),
    ];
    let mut text = vec![format!("setup URI for {user}, vault {name} on {server}:"), uri.clone()];
    if generated {
        text.push(format!(
            "passphrase: {}  (shown once; give it to {user} apart from the URI)",
            passphrase.expose()
        ));
    } else {
        text.push("passphrase: the one given on stdin".into());
    }
    text.push(if password.is_some() {
        format!("{user}'s password is in the URI")
    } else {
        format!("{user}'s password is not in the URI: type it into the device's Remote Configuration after applying it")
    });
    text.push("for lsync (it asks for the password; use another --folder as you like):".into());
    text.extend(lines.iter().map(|l| format!("  {l}")));
    Ok(Report::new(
        json!({
            "vault": name,
            "user": user,
            "server": server,
            "uri": uri,
            "passphrase": generated.then(|| passphrase.expose().to_string()),
            "passphrase_generated": generated,
            "password_included": password.is_some(),
            "lsync": lines,
        }),
        text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_names() {
        assert_eq!(shell_word("alice@x.net"), "alice@x.net");
        assert_eq!(shell_word("a b'c"), r"'a b'\''c'");
        assert_eq!(lsync_name("alice@x.net"), "alice-x.net");
        assert_eq!(lsync_name("_x"), "v_x");
        assert_eq!(lsync_name("a$b(c)"), "a-b-c-");
        assert_eq!(human_size(1536), "1.5 KiB");
    }
}
