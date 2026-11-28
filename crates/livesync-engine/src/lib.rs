//! LiveSync sync engine: two-way sync between a vault folder and a LiveSync
//! CouchDB database.
//!
//! The engine talks to CouchDB directly: it follows the filtered `_changes`
//! feed, fetches chunks on demand and materialises files into a vault folder,
//! and pushes local changes back (chunks first, then metadata against the
//! revision the file was synced at). Locally it keeps only a SQLite sync
//! index (spec D2). `Engine::pull_once` and `Engine::daemon_pull_only` never
//! write to the remote.

pub mod access;
pub mod activity;
pub mod adopt;
pub mod conflicts;
pub mod engine;
pub mod filters;
pub mod flush;
pub mod folderkind;
pub mod folders;
pub mod fsrules;
pub mod index;
pub mod logbridge;
pub mod platform;
pub mod push;
mod scopesync;
pub mod vaultfs;
pub mod watcher;

pub use activity::{
    parse_rev, Activity, EngineEvent, Idle, PullPhase, Reached, RevisionEvent, Target, WaitFor, WaitOutcome,
    WeakEngine, CONFLICTS_LISTED,
};
pub use adopt::{AdoptEntry, AdoptOptions, AdoptReport};
pub use engine::{
    AccessCheck, Alerts, Engine, EngineConfig, EngineError, GateReport, PullReport, Status, SyncReport, WallClock,
};
pub use flush::{FlushOutcome, FlushReport, FlushedPath};
pub use folders::{list_remote_folders, local_top_folders, FolderEntry, FolderListing};
pub use index::{FileRow, Index, LocalIssue, Origin, RevisionRow, State};
/// The end-to-end encryption passphrase type ([`EngineConfig::passphrase`]).
pub use livesync_crypto::Passphrase;
pub use push::{Confirmation, PushReport};
