//! A profile as the app hands it over. The checks that apply before an
//! engine is opened for it are the host's (`livesync_host::RunConfig`).

use livesync_engine::{EngineConfig, Passphrase};
use livesync_host::{Handover, RunConfig, Tuning, WhatSyncs};
use livesync_model::scope::{Scope, ScopeMode};
use livesync_remote::RemoteConfig;
use std::path::PathBuf;

/// Folder-scope mode (spec "Folder scope").
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ScopeKind {
    All,
    Include,
    Exclude,
}

/// Everything one engine needs. The app resolves the password and the
/// passphrase from its SecretStore just before handing this over; they are
/// never stored here.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct ProfileConfig {
    /// Stable profile ID (also keys the app's secret and state folder).
    pub id: String,
    /// Vault folder (absolute, e.g. `/storage/emulated/0/Documents/Obsidian/notes`).
    pub vault_path: String,
    /// Folder for the sync index, outside the vault (app-private storage).
    pub state_dir: String,
    pub url: String,
    pub database: String,
    pub username: String,
    pub password: String,
    /// The remote database's end-to-end encryption passphrase; empty for a
    /// database that is not encrypted.
    pub passphrase: String,
    pub scope_kind: ScopeKind,
    pub scope_folders: Vec<String>,
    /// Follow the remote read-only (`lsync daemon --pull-only`).
    pub pull_only: bool,
    /// Device name advertised in the milestone.
    pub device_name: String,
    /// Local `syncIgnoreRegEx` (upstream format); empty for none.
    pub ignore_regex: String,
}

impl std::fmt::Debug for ProfileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileConfig")
            .field("id", &self.id)
            .field("vault_path", &self.vault_path)
            .field("state_dir", &self.state_dir)
            .field("url", &self.url)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("password", &"***")
            .field("passphrase", &if self.passphrase.is_empty() { "" } else { "***" })
            .field("scope_kind", &self.scope_kind)
            .field("scope_folders", &self.scope_folders)
            .field("pull_only", &self.pull_only)
            .field("device_name", &self.device_name)
            .finish()
    }
}

/// The refusal's advice for an end-to-end encrypted database in the app.
pub const APP_PASSPHRASE_HOW: &str = "enter the passphrase the database was encrypted with under \"End-to-end encryption passphrase\" in this vault's settings";

impl ProfileConfig {
    /// What the host runs: this profile, with a phone's fewer chunk fetches
    /// in flight than a desktop's.
    pub fn run_config(&self) -> RunConfig {
        let scope_mode = match self.scope_kind {
            ScopeKind::All => ScopeMode::All,
            ScopeKind::Include => ScopeMode::Include,
            ScopeKind::Exclude => ScopeMode::Exclude,
        };
        RunConfig {
            id: self.id.clone(),
            vault_path: self.vault_path.clone(),
            state_dir: self.state_dir.clone(),
            url: self.url.clone(),
            database: self.database.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            passphrase: (!self.passphrase.is_empty()).then(|| Passphrase::new(self.passphrase.clone())),
            accept_unencrypted_content: false,
            scope_mode,
            scope_folders: self.scope_folders.clone(),
            pull_only: self.pull_only,
            device_name: self.device_name.clone(),
            ignore_regex: self.ignore_regex.clone(),
            concurrency: Some(4),
            max_size_mb: None,
            allow_mass_delete: false,
            remove_out_of_scope_copies: false,
            rebuild_quiet: None,
            // The desktop defaults: remote deletions go to the vault's
            // `.trash/`; no ignore files or dot-paths yet (no UI for them).
            what_syncs: WhatSyncs::default(),
            // The app has no plugin handover switch or timing settings yet:
            // the guards and the platform defaults apply, and the plugin
            // guard's refusal names no switch.
            tuning: Tuning {
                handover: Handover::Unavailable,
                passphrase_how: Some(APP_PASSPHRASE_HOW.into()),
                ..Tuning::default()
            },
        }
    }

    pub fn scope(&self) -> Result<Scope, String> {
        self.run_config().scope()
    }

    pub fn remote(&self) -> RemoteConfig {
        self.run_config().remote()
    }

    pub fn index_path(&self) -> PathBuf {
        self.run_config().index_path()
    }

    /// Check the fields that do not need the network or the disk.
    pub fn validate(&self) -> Result<(), String> {
        self.run_config().validate()
    }

    pub fn engine_config(&self) -> Result<EngineConfig, String> {
        self.run_config().engine_config()
    }
}

pub use livesync_host::paths::comparable;

/// Whether two folders are the same, or one lies inside the other (spec
/// "Designed for multiple vaults": vault folders may not overlap).
#[uniffi::export]
pub fn paths_overlap(a: &str, b: &str) -> bool {
    livesync_host::paths_overlap(a, b)
}

/// Normalise and check a folder list for a scope mode; returns the folders
/// as the engine will match them (lower-cased, without slashes at either end).
#[uniffi::export]
pub fn check_scope(kind: ScopeKind, folders: Vec<String>) -> Result<Vec<String>, crate::LiveSyncError> {
    let probe = ProfileConfig {
        id: "x".into(),
        vault_path: "/x".into(),
        state_dir: "/y".into(),
        url: String::new(),
        database: String::new(),
        username: String::new(),
        password: String::new(),
        passphrase: String::new(),
        scope_kind: kind,
        scope_folders: folders,
        pull_only: true,
        device_name: String::new(),
        ignore_regex: String::new(),
    };
    probe
        .scope()
        .map(|s| s.prefixes)
        .map_err(|msg| crate::LiveSyncError::Invalid { msg })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_is_component_wise_and_case_insensitive() {
        assert!(paths_overlap(
            "/storage/emulated/0/Documents/Obsidian/a",
            "/storage/emulated/0/Documents/Obsidian/a/"
        ));
        assert!(paths_overlap(
            "/storage/emulated/0/Documents/Obsidian/a",
            "/storage/emulated/0/documents/obsidian/A"
        ));
        assert!(paths_overlap(
            "/storage/emulated/0/Documents/Obsidian",
            "/storage/emulated/0/Documents/Obsidian/a"
        ));
        assert!(paths_overlap("/x/a/b", "/x/a"));
        assert!(
            !paths_overlap("/x/a", "/x/ab"),
            "a sibling with a common name prefix is not inside"
        );
        assert!(!paths_overlap("/x/a", "/x/b"));
        assert!(paths_overlap("/x/a/../b", "/x/b"));
    }

    #[test]
    fn overlap_follows_links() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        std::fs::create_dir(&real).unwrap();
        livesync_engine::platform::testutil::symlink_dir(&real, &d.path().join("link")).unwrap();
        assert!(paths_overlap(
            &d.path().join("link").display().to_string(),
            &real.join("inner").display().to_string()
        ));
        // Neither folder exists yet; the link above them still resolves.
        assert!(paths_overlap(
            &d.path().join("link/new/a").display().to_string(),
            &real.join("new").display().to_string()
        ));
        assert!(!paths_overlap(
            &d.path().join("link/new/a").display().to_string(),
            &real.join("new/b").display().to_string()
        ));
    }

    /// What makes `/x` absolute here: Windows wants a drive.
    const ROOT: &str = if cfg!(windows) { "C:" } else { "" };

    fn cfg() -> ProfileConfig {
        ProfileConfig {
            id: "p1".into(),
            vault_path: format!("{ROOT}/storage/emulated/0/Documents/Obsidian/v"),
            state_dir: format!("{ROOT}/data/user/0/app/files/profiles/p1"),
            url: "https://couch.example.net".into(),
            database: "vault".into(),
            username: "u".into(),
            password: "secret".into(),
            passphrase: String::new(),
            scope_kind: ScopeKind::All,
            scope_folders: vec![],
            pull_only: true,
            device_name: "phone".into(),
            ignore_regex: String::new(),
        }
    }

    #[test]
    fn validation() {
        assert!(cfg().validate().is_ok());
        let mut c = cfg();
        c.state_dir = format!("{}/.state", c.vault_path);
        assert!(c.validate().unwrap_err().contains("outside the vault"));
        let mut c = cfg();
        c.url = "couch.example.net".into();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.scope_kind = ScopeKind::Include;
        assert!(c.validate().unwrap_err().contains("at least one folder"));
        c.scope_folders = vec![" Notes/ ".into(), "".into()];
        assert!(c.validate().is_ok());
        assert_eq!(c.scope().unwrap().prefixes, vec!["notes".to_string()]);
        c.scope_folders = vec![".obsidian".into()];
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.vault_path = "relative/vault".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn debug_never_shows_the_password_or_the_passphrase() {
        let mut c = cfg();
        c.passphrase = "open-sesame-throwaway".into();
        let shown = format!("{c:?}");
        assert!(!shown.contains("secret"));
        assert!(!shown.contains("open-sesame"));
    }

    #[test]
    fn the_passphrase_reaches_the_engine_only_when_set() {
        assert!(cfg().engine_config().unwrap().passphrase.is_none());
        let mut c = cfg();
        c.passphrase = "open-sesame-throwaway".into();
        let ec = c.engine_config().unwrap();
        assert_eq!(ec.passphrase.unwrap().expose(), "open-sesame-throwaway");
        assert!(ec.passphrase_how.contains("this vault's settings"));
    }

    #[test]
    fn engine_config_carries_scope_and_device() {
        let mut c = cfg();
        c.scope_kind = ScopeKind::Exclude;
        c.scope_folders = vec!["Private".into()];
        let ec = c.engine_config().unwrap();
        assert_eq!(ec.scope.prefixes, vec!["private".to_string()]);
        assert_eq!(ec.device_name.as_deref(), Some("phone"));
        assert!(ec.ignore_regex.is_none());
        assert!(ec.index_path.ends_with("p1/index.sqlite"));
        // No `--allow-plugin` in the app: the plugin guard says only to turn
        // the plugin off.
        assert!(!ec.allow_plugin);
        assert_eq!(ec.plugin_handover, None);
    }
}
