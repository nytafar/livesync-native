//! `lsync admin`: the CouchDB server behind Self-hosted LiveSync, from the
//! command line. Checks and sets the server settings LiveSync needs, manages
//! users, and creates, shares, lists and deletes vaults (one database each,
//! its owner in `_security`'s `admins.names`, everyone with access in
//! `members.names`).
//!
//! The server is the only store: every answer is read from it each time.
//! Credentials come only from `LSYNC_ADMIN_URL`, `LSYNC_ADMIN_USER` and
//! `LSYNC_ADMIN_PASSWORD` (the environment, or `--env-file`), never from
//! `lsync.toml`, the command line or the secret stores, and never appear in
//! output, errors or `--dry-run`.

mod client;
mod doctor;
mod security;
pub mod setup_uri;
mod users;
mod vaults;

use anyhow::Result;
use clap::{Args, Subcommand};
use livesync_host::secret::Secret;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use client::Admin;

#[derive(Args, Debug)]
pub struct AdminArgs {
    /// Read LSYNC_ADMIN_URL, LSYNC_ADMIN_USER and LSYNC_ADMIN_PASSWORD from
    /// this file (KEY=VALUE lines) where the environment does not set them
    #[arg(long, global = true, value_name = "FILE")]
    env_file: Option<PathBuf>,
    /// Print JSON (errors too, on stdout, beside the message on stderr)
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: AdminCmd,
}

#[derive(Subcommand, Debug)]
enum AdminCmd {
    /// Check the server settings Self-hosted LiveSync depends on, each with
    /// its current and expected value. Exits 3 when one is wrong
    Doctor {
        /// Set the settings reported as wrong (and only those), and list each change
        #[arg(long)]
        fix: bool,
        /// With --fix: print the requests it would send, and send none
        #[arg(long, requires = "fix")]
        dry_run: bool,
    },
    /// CouchDB users: add, ls, passwd, rm
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Vaults (one database each): create, share, unshare, ls, rm, setup-uri
    Vault {
        #[command(subcommand)]
        cmd: VaultCmd,
    },
}

#[derive(Subcommand, Debug)]
enum UserCmd {
    /// Create a CouchDB user. The password is read with --password-stdin,
    /// or generated and printed once
    Add {
        name: String,
        /// Read the password from stdin instead of generating one
        #[arg(long)]
        password_stdin: bool,
        /// Print the requests it would send, and send none
        #[arg(long)]
        dry_run: bool,
    },
    /// List the users, with the vaults each can reach and owns
    Ls,
    /// Set a new password: read with --password-stdin, or generated and printed once
    Passwd {
        name: String,
        #[arg(long)]
        password_stdin: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a user and take the name out of every vault's _security.
    /// Refused while the user owns a vault. Asks on a terminal; otherwise
    /// needs --yes NAME
    Rm {
        name: String,
        /// The user's name again, to confirm without a terminal
        #[arg(long, value_name = "NAME")]
        yes: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
enum VaultCmd {
    /// Create the database, close it to all but its owner, and prepare it
    /// so that lsync and the official clients both sync it
    Create {
        name: String,
        /// The user who owns it
        #[arg(long, value_name = "USER")]
        owner: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Give a user access
    Share {
        name: String,
        #[arg(long = "with", value_name = "USER")]
        with: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Take a user's access away (never the owner's)
    Unshare {
        name: String,
        #[arg(long = "from", value_name = "USER")]
        from: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// List the vaults: owner, members, size, documents, and whether each
    /// is a LiveSync database
    Ls {
        /// Only the vaults this user can reach
        #[arg(long, value_name = "USER")]
        member: Option<String>,
    },
    /// Delete the database. Asks on a terminal; otherwise needs --yes NAME
    Rm {
        name: String,
        /// The vault's name again, to confirm without a terminal
        #[arg(long, value_name = "NAME")]
        yes: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Print a setup URI for the Self-hosted LiveSync plugin (and the
    /// official CLI's `setup`), and the matching `lsync account add` and
    /// `lsync vault add` lines
    SetupUri {
        name: String,
        /// The user it is for
        #[arg(long = "for", value_name = "USER")]
        for_user: String,
        /// The server URL the user's devices use (default: LSYNC_ADMIN_URL)
        #[arg(long, value_name = "URL")]
        public_url: Option<String>,
        /// Read the URI's passphrase from stdin (the first line) instead of
        /// generating one
        #[arg(long)]
        passphrase_stdin: bool,
        /// Read the user's password from stdin (after the passphrase, when
        /// both are read) to put it in the URI
        #[arg(long, conflicts_with = "password_env")]
        password_stdin: bool,
        /// Take the user's password from this environment variable
        #[arg(long, value_name = "VAR")]
        password_env: Option<String>,
    },
}

/// Why a command stopped, and so its exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An unexpected answer, a missing setting: 1.
    Error,
    /// Refused for safety: 2 (as a gate's refusal).
    Refused,
    /// No such user or vault: 6.
    NotFound,
    /// Exists with other settings: 7.
    Conflict,
    /// Wrong credentials, or not a server admin: 8.
    Auth,
    /// The server does not answer: 9.
    Unreachable,
}

impl Kind {
    pub fn code(self) -> u8 {
        match self {
            Kind::Error => 1,
            Kind::Refused => 2,
            Kind::NotFound => 6,
            Kind::Conflict => 7,
            Kind::Auth => 8,
            Kind::Unreachable => 9,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Error => "error",
            Kind::Refused => "refused",
            Kind::NotFound => "not_found",
            Kind::Conflict => "conflict",
            Kind::Auth => "auth",
            Kind::Unreachable => "unreachable",
        }
    }
}

/// `doctor`: finished, but a setting is wrong.
pub const EXIT_NEEDS_ATTENTION: u8 = 3;

#[derive(Debug)]
pub struct Fail {
    pub kind: Kind,
    pub msg: String,
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Fail {}

pub fn fail(kind: Kind, msg: impl Into<String>) -> anyhow::Error {
    Fail { kind, msg: msg.into() }.into()
}

/// The kind of an error (an unexpected one is [`Kind::Error`]).
pub fn kind_of(e: &anyhow::Error) -> Kind {
    e.downcast_ref::<Fail>().map_or(Kind::Error, |f| f.kind)
}

/// What a command reports: its JSON and its lines for people.
pub struct Report {
    pub json: Value,
    pub text: Vec<String>,
    pub code: u8,
}

impl Report {
    pub fn new(json: Value, text: Vec<String>) -> Report {
        Report { json, text, code: 0 }
    }
}

/// The admin's server and credentials.
pub struct AdminEnv {
    pub url: String,
    pub user: String,
    pub password: Secret,
}

const VARS: [&str; 3] = ["LSYNC_ADMIN_URL", "LSYNC_ADMIN_USER", "LSYNC_ADMIN_PASSWORD"];

/// `KEY=VALUE` lines: `#` comments, an optional `export `, values in single
/// or double quotes or bare. No expansion.
fn parse_env_file(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        out.insert(k.trim().to_string(), v.to_string());
    }
    out
}

/// The three variables: the environment's, else the file's.
pub fn load_env(file: Option<&Path>, environ: &dyn Fn(&str) -> Option<String>) -> Result<AdminEnv> {
    let from_file = match file {
        None => HashMap::new(),
        Some(p) => {
            let text = std::fs::read_to_string(p)
                .map_err(|e| fail(Kind::Error, format!("cannot read --env-file {}: {e}", p.display())))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = std::fs::metadata(p) {
                    if m.permissions().mode() & 0o077 != 0 {
                        eprintln!(
                            "warning: {} can be read by other users; it holds a server admin's password (chmod 600 it)",
                            p.display()
                        );
                    }
                }
            }
            parse_env_file(&text)
        }
    };
    let get = |k: &str| {
        environ(k)
            .filter(|v| !v.is_empty())
            .or_else(|| from_file.get(k).cloned().filter(|v| !v.is_empty()))
    };
    let (url, user, password) = (get(VARS[0]), get(VARS[1]), get(VARS[2]));
    let missing: Vec<&str> = VARS
        .iter()
        .zip([&url, &user, &password])
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| *k)
        .collect();
    if !missing.is_empty() {
        return Err(fail(
            Kind::Error,
            format!(
                "lsync admin needs a server admin's credentials in LSYNC_ADMIN_URL, LSYNC_ADMIN_USER and LSYNC_ADMIN_PASSWORD, from the environment or a file given with --env-file; missing: {}",
                missing.join(", ")
            ),
        ));
    }
    let url = url.expect("checked");
    if livesync_remote::url_userinfo(&url).is_some() {
        return Err(fail(
            Kind::Error,
            "LSYNC_ADMIN_URL holds credentials; put them in LSYNC_ADMIN_USER and LSYNC_ADMIN_PASSWORD instead",
        ));
    }
    Ok(AdminEnv {
        url,
        user: user.expect("checked"),
        password: Secret::new(password.expect("checked")),
    })
}

/// Whether a person is at this command (both stdin and stderr a terminal).
pub(crate) fn on_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// `lsync admin ...`: run it and print the report or the failure. Returns
/// the exit code.
pub fn run(args: AdminArgs) -> u8 {
    let json = args.json;
    let result = (|| -> Result<Report> {
        let env = load_env(args.env_file.as_deref(), &|k| std::env::var(k).ok())?;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(dispatch(&env, args.cmd))
    })();
    match result {
        Ok(r) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&r.json).unwrap_or_default());
            } else {
                for l in &r.text {
                    println!("{l}");
                }
            }
            r.code
        }
        Err(e) => {
            let (kind, msg) = match e.downcast_ref::<Fail>() {
                Some(f) => (f.kind, f.msg.clone()),
                None => (Kind::Error, format!("{e:#}")),
            };
            eprintln!("lsync admin: {msg}");
            if json {
                let v = json!({"error": {"kind": kind.name(), "exit": kind.code(), "message": msg}});
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            }
            kind.code()
        }
    }
}

async fn dispatch(env: &AdminEnv, cmd: AdminCmd) -> Result<Report> {
    let dry_run = match &cmd {
        AdminCmd::Doctor { dry_run, .. } => *dry_run,
        AdminCmd::User { cmd } => match cmd {
            UserCmd::Add { dry_run, .. } | UserCmd::Passwd { dry_run, .. } | UserCmd::Rm { dry_run, .. } => *dry_run,
            UserCmd::Ls => false,
        },
        AdminCmd::Vault { cmd } => match cmd {
            VaultCmd::Create { dry_run, .. }
            | VaultCmd::Share { dry_run, .. }
            | VaultCmd::Unshare { dry_run, .. }
            | VaultCmd::Rm { dry_run, .. } => *dry_run,
            VaultCmd::Ls { .. } | VaultCmd::SetupUri { .. } => false,
        },
    };
    if let AdminCmd::Doctor { fix, .. } = cmd {
        // The doctor checks the connection and the credentials itself, and
        // reports them as checks.
        let admin = Admin::new(env, dry_run)?;
        let r = doctor::run(&admin, fix).await?;
        return Ok(with_plan(&admin, r));
    }
    let admin = Admin::connect(env, dry_run).await?;
    let r = match cmd {
        AdminCmd::Doctor { .. } => unreachable!("handled above"),
        AdminCmd::User { cmd } => match cmd {
            UserCmd::Add {
                name, password_stdin, ..
            } => users::add(&admin, &name, password_stdin).await?,
            UserCmd::Ls => users::ls(&admin).await?,
            UserCmd::Passwd {
                name, password_stdin, ..
            } => users::passwd(&admin, &name, password_stdin).await?,
            UserCmd::Rm { name, yes, .. } => users::rm(&admin, &name, yes.as_deref()).await?,
        },
        AdminCmd::Vault { cmd } => match cmd {
            VaultCmd::Create { name, owner, .. } => vaults::create(&admin, &name, &owner).await?,
            VaultCmd::Share { name, with, .. } => vaults::share(&admin, &name, &with).await?,
            VaultCmd::Unshare { name, from, .. } => vaults::unshare(&admin, &name, &from).await?,
            VaultCmd::Ls { member } => vaults::ls(&admin, member.as_deref()).await?,
            VaultCmd::Rm { name, yes, .. } => vaults::rm(&admin, &name, yes.as_deref()).await?,
            VaultCmd::SetupUri {
                name,
                for_user,
                public_url,
                passphrase_stdin,
                password_stdin,
                password_env,
            } => {
                let o = vaults::SetupUriOpts {
                    public_url: public_url.unwrap_or_else(|| env.url.clone()),
                    passphrase_stdin,
                    password_stdin,
                    password_env,
                };
                vaults::setup_uri(&admin, &name, &for_user, &o).await?
            }
        },
    };
    Ok(with_plan(&admin, r))
}

/// A dry run's report: what would have been sent.
fn with_plan(admin: &Admin, mut r: Report) -> Report {
    if !admin.dry_run() {
        return r;
    }
    let planned = admin.planned();
    if let Some(o) = r.json.as_object_mut() {
        o.insert("dry_run".into(), Value::Bool(true));
        o.insert("requests".into(), serde_json::to_value(&planned).unwrap_or_default());
    }
    r.text.push(if planned.is_empty() {
        "dry run: nothing would be sent".into()
    } else {
        "dry run: would send, in this order (nothing was sent):".into()
    });
    for p in &planned {
        r.text.push(format!("  {}", p.line()));
    }
    r
}

/// Read a secret from stdin: the whole of it, or line by line when more
/// than one is read.
pub(crate) struct Stdin {
    lines: Option<std::vec::IntoIter<String>>,
}

impl Stdin {
    pub fn new() -> Stdin {
        Stdin { lines: None }
    }

    /// The next line of stdin (read whole on first use), without its newline.
    pub fn next(&mut self, what: &str) -> Result<Secret> {
        if self.lines.is_none() {
            use std::io::Read;
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| fail(Kind::Error, format!("reading {what} from stdin: {e}")))?;
            let v: Vec<String> = s.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
            self.lines = Some(v.into_iter());
        }
        match self.lines.as_mut().and_then(Iterator::next) {
            Some(l) if !l.is_empty() => Ok(Secret::new(l)),
            _ => Err(fail(Kind::Error, format!("no {what} on stdin"))),
        }
    }
}

/// A user name CouchDB takes for `org.couchdb.user:NAME`.
pub(crate) fn check_user_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('_') || name.contains(':') || name.chars().any(char::is_control) {
        return Err(fail(
            Kind::Error,
            format!("{name:?} is not a user name CouchDB takes: not empty, not starting with '_', without ':'"),
        ));
    }
    Ok(())
}

/// A database name CouchDB takes, without `/` (which would need escaping in
/// every client) and not one of the server's own (`_users`, ...).
pub(crate) fn check_vault_name(name: &str) -> Result<()> {
    let ok = name.len() <= 238
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_$()+-".contains(c));
    if !ok {
        return Err(fail(
            Kind::Error,
            format!("{name:?} is not a vault name: a database name starts with a lower-case letter and has only lower-case letters, digits and _$()+-"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("admin.env");
        std::fs::write(
            &f,
            "# admin\nexport LSYNC_ADMIN_URL=\"http://127.0.0.1:8411\"\nLSYNC_ADMIN_USER='root'\nLSYNC_ADMIN_PASSWORD=s3=cret\n",
        )
        .unwrap();
        let none = |_: &str| None;
        let e = load_env(Some(&f), &none).unwrap();
        assert_eq!(
            (e.url.as_str(), e.user.as_str(), e.password.expose()),
            ("http://127.0.0.1:8411", "root", "s3=cret")
        );
        // The environment wins.
        let env = |k: &str| (k == "LSYNC_ADMIN_USER").then(|| "other".to_string());
        assert_eq!(load_env(Some(&f), &env).unwrap().user, "other");
        // Missing ones are named, and no value is.
        let err = load_env(None, &env).err().unwrap().to_string();
        assert!(err.contains("missing: LSYNC_ADMIN_URL, LSYNC_ADMIN_PASSWORD"), "{err}");
        // Credentials in the URL are refused.
        let env = |k: &str| match k {
            "LSYNC_ADMIN_URL" => Some("http://a:b@h".to_string()),
            _ => Some("x".to_string()),
        };
        assert!(load_env(None, &env).is_err());
    }

    #[test]
    fn names() {
        assert!(check_vault_name("notes-alice").is_ok());
        for bad in ["_users", "Notes", "a/b", "", "1x"] {
            assert!(check_vault_name(bad).is_err(), "{bad}");
        }
        assert!(check_user_name("alice@example.net").is_ok());
        for bad in ["", "_admin", "a:b"] {
            assert!(check_user_name(bad).is_err(), "{bad}");
        }
    }
}
