//! Open conflicts, read and resolved on the server (spec D9, #7), for
//! `lsync conflicts`.
//!
//! Everything here is a server-side operation on the vault's database: no
//! vault folder, no engine, no lock. A vault whose engine runs (the service,
//! a daemon) takes the result from the changes feed like any other remote
//! change; a vault synced now and then takes it at its next pull; a vault
//! lsync does not run on this machine is never touched locally.
//!
//! - **Which pair, as upstream** (commonlib 0.4.3 `ConflictManager.ts`
//!   `compareConflictCandidates`): left is the winning revision; the losers
//!   are taken in order of generation, then mtime, then revision ID.
//! - **The base**: the highest-generation revision in both leaves' histories
//!   whose body the server still has; else, where the vault has an index on
//!   this machine, that revision as its history table recorded it (D12).
//! - **The rules** are [`livesync_merge::merge`]'s, one pair at a time,
//!   until every loser is resolved or one needs a person.
//! - **On the wire, as upstream**: content that is not the winner's is
//!   stored on the winning leaf (`_rev` = the winner, mtime = now), its
//!   chunks uploaded first; then each resolved loser is deleted against its
//!   own revision (its body with `_deleted: true`, as commonlib's
//!   `deleteDBEntry` with a `rev`). Every write names the revision it
//!   replaces, so a document that changed since it was read is never
//!   overwritten: the write is refused (409) and reported, and a crash
//!   between the writes leaves a conflict that can be resolved again, never
//!   a lost side.

use crate::engine::{verify_passphrase, EngineError};
use crate::folders::{ranges, PAGE};
use crate::index::{Index, RevisionRow};
use crate::vaultfs::{hash_bytes, now_ms};
use livesync_crypto::Passphrase;
use livesync_merge::{Input, Merge, Outcome, Overlap, Rule, Settings, Side, Version};
use livesync_model::chunk::{ChunkIdScheme, PassphraseHash};
use livesync_model::codec::{self, CodecError};
use livesync_model::doc::{classify_doc, Classified, MILESTONE_LOCAL_ID, SYNC_PARAMS_LOCAL_ID, VERSION_DOC_ID};
use livesync_model::gate::{self, Milestone, Refusal};
use livesync_model::path::{is_internal_id, path_to_id};
use livesync_model::scope::Scope;
use livesync_model::splitter::{chunk_file_with, SplitParams};
use livesync_model::{FileDoc, FileKind};
use livesync_remote::{Couch, DocFetch, Encryption, PutOutcome, RemoteError};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

type Result<T> = std::result::Result<T, EngineError>;

/// The vault's database, opened for reading and resolving conflicts: the
/// connect gate's checks without its writes, and the encryption settled.
pub struct Remote {
    couch: Couch,
    split: SplitParams,
    ids: ChunkIdScheme,
    case_insensitive: bool,
    /// Whether the database is end-to-end encrypted (and the passphrase opens it).
    pub encrypted: bool,
    /// Whether the database is locked (rebuilt elsewhere, or a rebuild under way).
    pub locked: bool,
}

/// One live leaf of a conflicted document, as read.
#[derive(Debug, Clone)]
pub struct Leaf {
    pub rev: String,
    pub path: String,
    pub mtime: i64,
    pub ctime: i64,
    pub size: u64,
    /// LiveSync's soft deletion (`deleted: true`).
    pub deleted: bool,
    pub kind: FileKind,
    /// The body as read (decrypted), without `_conflicts`.
    pub body: Value,
    /// The reassembled bytes, or why they cannot be read.
    pub content: std::result::Result<Vec<u8>, String>,
    /// This revision and its ancestors, newest first (as the server tells).
    pub history: Vec<String>,
}

impl Leaf {
    /// xxh64 of the content, as the index hashes files.
    pub fn hash(&self) -> Option<String> {
        self.content.as_ref().ok().map(|c| hash_bytes(c))
    }

    fn version(&self) -> Option<Version<'_>> {
        let content = self.content.as_ref().ok()?;
        Some(Version {
            content,
            mtime: self.mtime,
            deleted: self.deleted,
        })
    }

    fn same_as(&self, other: &Leaf) -> bool {
        matches!((&self.content, &other.content), (Ok(a), Ok(b)) if a == b) && self.deleted == other.deleted
    }

    /// What it takes to rebuild this leaf's content once CouchDB has
    /// compacted its body away (the chunks stay): the fields a file
    /// document's content is read from, as read (decrypted).
    pub fn saved_body(&self) -> Value {
        saved_body(&self.body)
    }
}

/// The fields of a file document its content is read from (`path`, `type`,
/// `children`, `eden`, `size`, `mtime`, `ctime`, `deleted`): enough to
/// rebuild the content from the chunks once CouchDB compacted the body away.
pub fn saved_body(body: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for k in ["path", "type", "children", "eden", "size", "mtime", "ctime", "deleted"] {
        if let Some(v) = body.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// A common ancestor of the winner and one loser.
#[derive(Debug, Clone)]
pub struct Base {
    pub rev: String,
    pub mtime: i64,
    pub size: u64,
    pub deleted: bool,
    pub content: Vec<u8>,
    /// `server` (the body is still there) or `history` (rebuilt from the
    /// vault's history table).
    pub source: &'static str,
}

/// A document with more than one live leaf.
#[derive(Debug, Clone)]
pub struct Conflict {
    pub id: String,
    /// The winner's path.
    pub path: String,
    pub winner: Leaf,
    /// The losing leaves, in upstream's order.
    pub losers: Vec<Leaf>,
    /// The base of the winner and each loser (by the loser's revision).
    pub bases: HashMap<String, Option<Base>>,
}

impl Conflict {
    pub fn leaves(&self) -> impl Iterator<Item = &Leaf> {
        std::iter::once(&self.winner).chain(self.losers.iter())
    }

    pub fn leaf(&self, rev: &str) -> Option<&Leaf> {
        self.leaves().find(|l| l.rev == rev)
    }

    /// The live leaf revisions, the winner first.
    pub fn revs(&self) -> Vec<String> {
        self.leaves().map(|l| l.rev.clone()).collect()
    }

    pub fn base_of(&self, loser: &str) -> Option<&Base> {
        self.bases.get(loser).and_then(Option::as_ref)
    }

    /// The leaf a revision (or a unique prefix of one) names.
    pub fn find_rev(&self, rev: &str) -> std::result::Result<&Leaf, String> {
        if let Some(l) = self.leaf(rev) {
            return Ok(l);
        }
        let hits: Vec<&Leaf> = self.leaves().filter(|l| l.rev.starts_with(rev)).collect();
        match hits.as_slice() {
            [one] => Ok(one),
            [] => Err(format!(
                "{rev} is not a live leaf of {} (leaves: {})",
                self.path,
                self.revs().join(", ")
            )),
            _ => Err(format!("{rev} names more than one leaf of {}", self.path)),
        }
    }
}

/// What the winning leaf holds after a resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keep {
    /// The winner as it is.
    Winner,
    /// This leaf's content (its body, with mtime = now).
    Leaf(String),
    /// New content.
    Content(Vec<u8>),
}

/// A resolution of one conflict: what the winner holds, which leaves go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub keep: Keep,
    /// Losing leaves to delete, in order. Never the winner.
    pub remove: Vec<String>,
}

/// One pair the automatic rules looked at.
#[derive(Debug, Clone, Serialize)]
pub struct Pair {
    /// The winner's revision, or `merged` once an earlier pair changed it.
    pub left: String,
    pub right: String,
    pub base: Option<String>,
    /// The deciding rule ([`Rule::as_str`]), or `unreadable`.
    pub rule: String,
    /// `identical`, `keep`, `write` or `open` ([`Outcome::as_str`]).
    pub outcome: String,
    /// For `keep`: which side (`left` or `right`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deviations: Vec<String>,
}

/// What the automatic rules do with a conflict.
#[derive(Debug, Clone)]
pub struct AutoPlan {
    /// `identical`, `keep`, `merged` or `open`.
    pub outcome: &'static str,
    /// The deciding rule of the last pair looked at.
    pub rule: String,
    /// For `keep`: the leaf whose content is kept.
    pub keep_rev: Option<String>,
    /// Why it stays open (a stable token) and what overlaps.
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub pairs: Vec<Pair>,
    /// What can be applied: every pair resolved before the first open one.
    /// `None` when nothing can.
    pub resolution: Option<Resolution>,
}

/// The stable token and a human detail for an open merge.
pub fn open_reason(overlaps: &[Overlap]) -> (String, String) {
    let Some(first) = overlaps.first() else {
        return ("open".into(), "open".into());
    };
    let token = match first {
        Overlap::Whole(r) => r.to_string(),
        Overlap::Lines(_) => "overlapping_lines".into(),
        o => o.as_str().to_string(),
    };
    let lines = overlaps.iter().filter(|o| matches!(o, Overlap::Lines(_))).count();
    let detail = match first {
        Overlap::Whole(r) => match r.as_str() {
            "no_base" => "no common ancestor: only identical content resolves by itself".to_string(),
            "unsupported" => "not merged automatically (binary, or a kind that is not merged)".to_string(),
            _ => format!("the whole file: {r}"),
        },
        Overlap::Lines(_) => format!("{lines} hunk(s) changed differently on both sides"),
        Overlap::Key(p) => format!(
            "JSON key {} changed differently on both sides",
            p.iter()
                .map(|s| match s {
                    livesync_merge::PathSeg::Key(k) => k.clone(),
                    livesync_merge::PathSeg::Id(i) => format!("[id={i}]"),
                })
                .collect::<Vec<_>>()
                .join(".")
        ),
        Overlap::FrontmatterKey(k) => format!(
            "frontmatter key {} changed differently on both sides",
            k.as_deref().unwrap_or("(before the first key)")
        ),
        Overlap::FrontmatterOrder => "frontmatter keys reordered differently on both sides".into(),
    };
    (token, detail)
}

/// The merge settings (kinds by suffix, `newest_keys`); the defaults of D9.
pub fn settings() -> Settings {
    Settings::default()
}

/// What the automatic rules (D9) do with `c`: one pair at a time, the
/// winner against each loser in upstream's order, until all are resolved or
/// one stays open.
pub fn auto_plan(c: &Conflict, settings: &Settings) -> AutoPlan {
    let kind = settings.kind_of(&c.path);
    // The winner's content as it stands after each pair: `None` while it is
    // the winner's own, else the content and the leaf it came from.
    let mut current: Option<(Vec<u8>, i64, bool, Option<String>)> = None;
    let mut removed: Vec<String> = Vec::new();
    let mut pairs = Vec::new();
    let mut identical_only = true;
    let mut last_rule = Rule::Identical.as_str().to_string();
    let resolution = |current: &Option<(Vec<u8>, i64, bool, Option<String>)>, removed: &[String]| {
        (!removed.is_empty()).then(|| Resolution {
            keep: match current {
                None => Keep::Winner,
                Some((_, _, _, Some(rev))) => Keep::Leaf(rev.clone()),
                Some((bytes, _, _, None)) => Keep::Content(bytes.clone()),
            },
            remove: removed.to_vec(),
        })
    };
    for loser in &c.losers {
        let left = if current.is_some() {
            "merged".to_string()
        } else {
            c.winner.rev.clone()
        };
        let base = c.base_of(&loser.rev);
        let unreadable = |l: &Leaf| l.content.as_ref().err().map(|e| format!("{}: {e}", l.rev));
        let why = match &current {
            None => unreadable(&c.winner),
            Some(_) => None,
        }
        .or_else(|| unreadable(loser));
        if let Some(why) = why {
            pairs.push(Pair {
                left,
                right: loser.rev.clone(),
                base: base.map(|b| b.rev.clone()),
                rule: "unreadable".into(),
                outcome: "open".into(),
                keep: None,
                reason: Some("unreadable".into()),
                detail: Some(why.clone()),
                deviations: vec![],
            });
            return AutoPlan {
                outcome: "open",
                rule: "unreadable".into(),
                keep_rev: None,
                reason: Some("unreadable".into()),
                detail: Some(why),
                pairs,
                resolution: resolution(&current, &removed).map(|r| normalise(c, r)),
            };
        }
        let ours = match &current {
            None => c.winner.version().expect("readable"),
            Some((bytes, mtime, deleted, _)) => Version {
                content: bytes,
                mtime: *mtime,
                deleted: *deleted,
            },
        };
        let theirs = loser.version().expect("readable");
        let input = Input {
            base: base.map(|b| Version {
                content: &b.content,
                mtime: b.mtime,
                deleted: b.deleted,
            }),
            ours,
            theirs,
        };
        let m: Merge = livesync_merge::merge(kind, &input, settings);
        last_rule = m.rule.as_str().to_string();
        let mut pair = Pair {
            left,
            right: loser.rev.clone(),
            base: base.map(|b| b.rev.clone()),
            rule: m.rule.as_str().to_string(),
            outcome: m.outcome.as_str().to_string(),
            keep: None,
            reason: None,
            detail: None,
            deviations: m.deviations.iter().map(|d| d.as_str().to_string()).collect(),
        };
        match m.outcome {
            Outcome::Identical => {}
            Outcome::Keep(Side::Ours) => {
                identical_only = false;
                pair.keep = Some("left".into());
            }
            Outcome::Keep(Side::Theirs) => {
                identical_only = false;
                pair.keep = Some("right".into());
                current = Some((
                    loser.content.clone().unwrap_or_default(),
                    now_ms(),
                    loser.deleted,
                    Some(loser.rev.clone()),
                ));
            }
            Outcome::Write(bytes) => {
                identical_only = false;
                current = Some((bytes, now_ms(), false, None));
            }
            Outcome::Open(overlaps) => {
                let (token, detail) = open_reason(&overlaps);
                pair.reason = Some(token.clone());
                pair.detail = Some(detail.clone());
                pairs.push(pair);
                return AutoPlan {
                    outcome: "open",
                    rule: last_rule,
                    keep_rev: None,
                    reason: Some(token),
                    detail: Some(detail),
                    pairs,
                    resolution: resolution(&current, &removed).map(|r| normalise(c, r)),
                };
            }
        }
        pairs.push(pair);
        removed.push(loser.rev.clone());
    }
    let resolution = resolution(&current, &removed).map(|r| normalise(c, r));
    let (outcome, keep_rev) = match resolution.as_ref().map(|r| &r.keep) {
        _ if identical_only => ("identical", None),
        Some(Keep::Winner) | None => ("keep", Some(c.winner.rev.clone())),
        Some(Keep::Leaf(rev)) => ("keep", Some(rev.clone())),
        Some(Keep::Content(_)) => ("merged", None),
    };
    AutoPlan {
        outcome,
        rule: last_rule,
        keep_rev,
        reason: None,
        detail: None,
        pairs,
        resolution,
    }
}

/// The same resolution in its simplest form: content equal to the
/// winner's is the winner; content equal to a live leaf's is that leaf.
pub fn normalise(c: &Conflict, mut r: Resolution) -> Resolution {
    if let Keep::Content(bytes) = &r.keep {
        if let Some(l) = c
            .leaves()
            .find(|l| !l.deleted && l.content.as_ref().is_ok_and(|b| b == bytes))
        {
            r.keep = Keep::Leaf(l.rev.clone());
        }
    }
    if let Keep::Leaf(rev) = &r.keep {
        if *rev == c.winner.rev || c.leaf(rev).is_some_and(|l| l.same_as(&c.winner)) {
            r.keep = Keep::Winner;
        }
    }
    r.remove.retain(|x| *x != c.winner.rev);
    r
}

/// The resolution that keeps one leaf's content (or new content) and
/// removes every other leaf.
pub fn keep_only(c: &Conflict, keep: Keep) -> Resolution {
    normalise(
        c,
        Resolution {
            keep,
            remove: c.losers.iter().map(|l| l.rev.clone()).collect(),
        },
    )
}

/// What a resolution did on the server.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Applied {
    /// The new winning revision, when content was stored on the winner.
    pub written_rev: Option<String>,
    /// The leaves deleted.
    pub removed: Vec<String>,
    /// The deletion (tombstone) revision of each leaf deleted. CouchDB keeps
    /// a tombstone's body through compaction, and it is the leaf's body, so
    /// the leaf's content can be read from it as long as its chunks exist.
    pub tombstones: HashMap<String, String>,
    /// The write of the kept content on the winner failed without an answer
    /// that says whether the server stored it (a lost connection, a 5xx):
    /// the winner may have been overwritten. Nothing else was written.
    pub write_error: Option<String>,
    /// Leaves that could not be deleted (they changed meanwhile), with why.
    pub not_removed: Vec<(String, String)>,
    /// Why nothing was written (the winner changed since it was read).
    pub refused: Option<String>,
    pub chunks_uploaded: u64,
    /// xxh64 of what the winner holds afterwards (as planned when refused).
    pub content_hash: Option<String>,
}

impl Applied {
    /// Everything planned is done.
    pub fn complete(&self) -> bool {
        self.refused.is_none() && self.write_error.is_none() && self.not_removed.is_empty()
    }
}

/// The content (and its hash) a resolution leaves on the winner.
pub fn result_hash(c: &Conflict, r: &Resolution) -> Option<String> {
    match &r.keep {
        Keep::Winner => c.winner.hash(),
        Keep::Leaf(rev) => c.leaf(rev).and_then(Leaf::hash),
        Keep::Content(b) => Some(hash_bytes(b)),
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// A body without the fields CouchDB adds on reads.
fn clean_body(v: &Value) -> Value {
    let mut b = v.clone();
    if let Some(o) = b.as_object_mut() {
        for k in [
            "_conflicts",
            "_revisions",
            "_revs_info",
            "_deleted_conflicts",
            "_deleted",
        ] {
            o.remove(k);
        }
    }
    b
}

impl Remote {
    /// The connect gate's checks, without writing anything: the server is
    /// CouchDB with a LiveSync database this lsync can read (version
    /// document, milestone, settings), and the passphrase, where the
    /// database is encrypted, opens it (checked as the engine does). Never
    /// creates a salt, never registers this device.
    pub async fn open(
        couch: Couch,
        passphrase: Option<Passphrase>,
        accept_unencrypted_content: bool,
    ) -> Result<Remote> {
        let root = match couch.server_root().await {
            Ok(v) => v,
            Err(RemoteError::Decode { .. }) | Err(RemoteError::Http { status: 404 | 405, .. }) => {
                return Err(Refusal::NotCouchDb.into())
            }
            Err(e) => return Err(e.into()),
        };
        if root.get("couchdb").and_then(Value::as_str) != Some("Welcome") {
            return Err(Refusal::NotCouchDb.into());
        }
        let info = couch.db_info().await?;
        let version_doc = match couch.fetch_doc_raw(VERSION_DOC_ID).await? {
            DocFetch::Found(d) => Some(d),
            DocFetch::Deleted | DocFetch::Missing(_) => None,
        };
        gate::assess_version_doc(version_doc.as_ref(), info.doc_count > 0)?;
        let milestone = couch.get_doc(&format!("_local/{MILESTONE_LOCAL_ID}"), false).await?;
        let milestone = Milestone::parse(&milestone.ok_or(Refusal::MissingMilestone)?)?;
        let preferred = milestone.preferred().ok_or(Refusal::MissingPreferredTweaks)?.clone();
        gate::assess_supported_tweaks(&preferred)?;
        let encrypt = preferred.get("encrypt").and_then(Value::as_bool).unwrap_or(false);
        let passphrase = passphrase.filter(|p| !p.is_empty());
        let ids = match (encrypt, passphrase) {
            (false, None) => {
                couch.set_encryption(Encryption::Plaintext);
                ChunkIdScheme::Plain
            }
            (false, Some(_)) => return Err(Refusal::PassphraseOnPlainDatabase.into()),
            (true, None) => {
                return Err(Refusal::PassphraseMissing {
                    how: "set it with `lsync vault passphrase NAME`, or give LSYNC_PASSPHRASE".into(),
                }
                .into())
            }
            (true, Some(pass)) => {
                let params = couch.get_doc(&format!("_local/{SYNC_PARAMS_LOCAL_ID}"), false).await?;
                let salt = match params.as_ref().map(livesync_crypto::parse_pbkdf2_salt) {
                    Some(Ok(s)) => s,
                    _ => return Err(Refusal::NoSyncParameters(
                        "has no usable salt".into(),
                        "lsync conflicts never creates one: sync the vault two-way once, or with an official client"
                            .into(),
                    )
                    .into()),
                };
                let p = pass.clone();
                let key = tokio::task::spawn_blocking(move || livesync_crypto::KeyContext::derive(p.expose(), &salt))
                    .await
                    .map_err(EngineError::other)?;
                let cipher = Arc::new(livesync_crypto::DocumentCipher::new(key, accept_unencrypted_content));
                verify_passphrase(&couch, &cipher).await?;
                couch.set_encryption(Encryption::Encrypted(cipher));
                ChunkIdScheme::Encrypted(PassphraseHash::from_passphrase(pass.expose()))
            }
        };
        let case_sensitive = preferred
            .get("handleFilenameCaseSensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Remote {
            couch,
            split: SplitParams::from_tweaks(&preferred),
            ids,
            case_insensitive: !case_sensitive,
            encrypted: encrypt,
            locked: milestone.locked,
        })
    }

    /// The document ID of a vault path.
    pub fn doc_id(&self, path: &str) -> String {
        path_to_id(path, self.case_insensitive)
    }

    /// Every file document with a live conflict, as `(id, path)`, sorted by
    /// path: one pass over `_all_docs` outside the chunks (metadata only,
    /// which encryption leaves readable). Files outside `scope` and the
    /// plugin's internal documents are left out.
    pub async fn conflicted(&self, scope: &Scope) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for (start, end) in ranges() {
            let mut from = start.map(str::to_string);
            let mut cursor: Option<String> = None;
            loop {
                let rows = self.couch.all_docs_page_raw(from.as_deref(), end, PAGE, true).await?;
                let n = rows.len();
                let mut last = None;
                for r in rows {
                    let Some(id) = r.key else { continue };
                    if cursor.as_deref() == Some(id.as_str()) {
                        continue;
                    }
                    last = Some(id.clone());
                    if id.starts_with("h:") || is_internal_id(&id) {
                        continue;
                    }
                    let Some(doc) = r.doc.filter(|d| !d.is_null()) else {
                        continue;
                    };
                    let has = doc
                        .get("_conflicts")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if !has {
                        continue;
                    }
                    match classify_doc(&doc) {
                        Classified::File(f) if scope.contains(&f.path) => out.push((f.id, f.path)),
                        Classified::File(_) => {}
                        Classified::Encrypted { id } => {
                            return Err(Refusal::EncryptedContent(format!(
                                "document {id}: its path is encrypted or obfuscated"
                            ))
                            .into())
                        }
                        _ => {}
                    }
                }
                if n < PAGE {
                    break;
                }
                match last {
                    Some(l) => {
                        from = Some(l.clone());
                        cursor = Some(l);
                    }
                    None => break,
                }
            }
        }
        out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    /// The document at `path`, read with its conflicts: `Ok(None)` when it
    /// has none (or does not exist). In a case-insensitive database a
    /// document whose ID keeps the path's case (written before the plugin
    /// lower-cased IDs) is found too.
    pub async fn read_path(&self, path: &str, history: Option<&Index>) -> Result<Option<Conflict>> {
        let id = self.doc_id(path);
        if let Some(c) = self.read(&id, history).await? {
            return Ok(Some(c));
        }
        let legacy = path_to_id(path, false);
        if legacy == id {
            return Ok(None);
        }
        self.read(&legacy, history).await
    }

    /// Read a document's live leaves, their content and their bases.
    /// `Ok(None)` when it has no live conflict now. `history` is the vault's
    /// index on this machine, when it has one: a base CouchDB compacted away
    /// is rebuilt from it.
    pub async fn read(&self, id: &str, history: Option<&Index>) -> Result<Option<Conflict>> {
        let doc = match self.couch.fetch_doc(id, true).await? {
            DocFetch::Found(d) => d,
            DocFetch::Deleted | DocFetch::Missing(_) => return Ok(None),
        };
        let conflicts: Vec<String> = doc
            .get("_conflicts")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if conflicts.is_empty() {
            return Ok(None);
        }
        let winner_doc = match classify_doc(&doc) {
            Classified::File(f) => f,
            Classified::Encrypted { id } => {
                return Err(
                    Refusal::EncryptedContent(format!("document {id}: its path is encrypted or obfuscated")).into(),
                )
            }
            _ => return Err(EngineError::Other(format!("{id} is not a file document"))),
        };
        let mut docs: Vec<(FileDoc, Value)> = vec![(winner_doc, clean_body(&doc))];
        for rev in &conflicts {
            let body = match self.couch.fetch_rev(id, rev).await? {
                DocFetch::Found(d) => d,
                other => {
                    return Err(EngineError::Other(format!(
                        "{id}: the conflicting revision {rev} cannot be read ({other:?})"
                    )))
                }
            };
            match classify_doc(&body) {
                Classified::File(f) => docs.push((f, clean_body(&body))),
                _ => {
                    return Err(EngineError::Other(format!(
                        "{id}: revision {rev} is not a file document"
                    )))
                }
            }
        }
        let chunks = self.fetch_chunks(docs.iter().map(|(f, _)| f)).await?;
        let mut leaves = Vec::new();
        for (f, body) in docs {
            let content = assemble(&f, &chunks);
            let history = self
                .couch
                .rev_history(id, &f.rev)
                .await?
                .unwrap_or_else(|| vec![f.rev.clone()]);
            leaves.push(Leaf {
                rev: f.rev.clone(),
                path: f.path.clone(),
                mtime: f.mtime,
                ctime: f.ctime,
                size: f.size,
                deleted: f.deleted,
                kind: f.kind,
                body,
                content,
                history,
            });
        }
        let winner = leaves.remove(0);
        leaves.sort_by(compare_candidates);
        let mut bases = HashMap::new();
        for l in &leaves {
            let base = self.base(id, &winner, l, history).await?;
            bases.insert(l.rev.clone(), base);
        }
        Ok(Some(Conflict {
            id: id.to_string(),
            path: winner.path.clone(),
            winner,
            losers: leaves,
            bases,
        }))
    }

    /// The common ancestor of two leaves: the highest generation in both
    /// histories whose content can still be had, from the server or the
    /// vault's history table.
    async fn base(&self, id: &str, a: &Leaf, b: &Leaf, history: Option<&Index>) -> Result<Option<Base>> {
        let theirs: HashSet<&String> = b.history.iter().collect();
        let mut common: Vec<&String> = a
            .history
            .iter()
            .filter(|r| theirs.contains(r) && **r != a.rev && **r != b.rev)
            .collect();
        common.sort_by_key(|r| std::cmp::Reverse(generation(r)));
        for rev in common {
            if let DocFetch::Found(body) = self.couch.fetch_rev(id, rev).await? {
                if let Classified::File(f) = classify_doc(&body) {
                    let chunks = self.fetch_chunks(std::iter::once(&f)).await?;
                    if let Ok(content) = assemble(&f, &chunks) {
                        return Ok(Some(Base {
                            rev: rev.clone(),
                            mtime: f.mtime,
                            size: f.size,
                            deleted: f.deleted,
                            content,
                            source: "server",
                        }));
                    }
                }
            }
            if let Some(row) = history.map(|ix| ix.revision(id, rev)).transpose()?.flatten() {
                if let Some(content) = self.rebuild(&row).await? {
                    return Ok(Some(Base {
                        rev: rev.clone(),
                        mtime: row.mtime,
                        size: row.size,
                        deleted: row.deleted,
                        content,
                        source: "history",
                    }));
                }
            }
        }
        Ok(None)
    }

    /// A revision's content from the history table's chunk list (the chunks
    /// are still on the server), checked against its hash where it has one.
    async fn rebuild(&self, row: &RevisionRow) -> Result<Option<Vec<u8>>> {
        let kinds: Vec<FileKind> = match row.kind.as_deref() {
            Some("plain") => vec![FileKind::Plain],
            Some("newnote") => vec![FileKind::Binary],
            // A migrated row does not know its encoding: its hash tells.
            _ if row.hash.is_some() => vec![FileKind::Plain, FileKind::Binary],
            _ => return Ok(None),
        };
        for kind in kinds {
            let f = FileDoc {
                id: row.doc_id.clone(),
                rev: row.rev.clone(),
                path: row.path.clone(),
                kind,
                children: row.children.clone(),
                mtime: row.mtime,
                ctime: row.ctime.unwrap_or(0),
                size: row.size,
                deleted: row.deleted,
                conflicts: vec![],
                eden: row.eden.clone(),
            };
            let chunks = self.fetch_chunks(std::iter::once(&f)).await?;
            if let Ok(c) = assemble(&f, &chunks) {
                if row.hash.as_ref().is_none_or(|h| *h == hash_bytes(&c)) {
                    return Ok(Some(c));
                }
            }
        }
        Ok(None)
    }

    /// The chunks of these documents (not their eden entries), decrypted and
    /// decompressed; a chunk that cannot be read is left out (its file
    /// then cannot be assembled, and says why).
    async fn fetch_chunks<'a>(&self, docs: impl Iterator<Item = &'a FileDoc>) -> Result<Chunks> {
        let mut wanted: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for d in docs {
            for c in &d.children {
                if !d.eden.contains_key(c) && seen.insert(c.clone()) {
                    wanted.push(c.clone());
                }
            }
        }
        let mut out = Chunks::default();
        for keys in wanted.chunks(100) {
            for row in self.couch.all_docs_by_keys(keys).await? {
                if let Some(u) = row.undecryptable {
                    out.failed.insert(u.id.clone(), u.error.to_string());
                    continue;
                }
                let Some(doc) = row.doc.filter(|d| !d.is_null()) else {
                    continue;
                };
                let Ok(chunk) = serde_json::from_value::<livesync_model::ChunkDoc>(doc) else {
                    continue;
                };
                if chunk.kind.as_deref() != Some("leaf") {
                    continue;
                }
                if chunk.encrypted == Some(true) {
                    out.failed.insert(chunk.id.clone(), "still encrypted".into());
                    continue;
                }
                match codec::decompress(&chunk.data) {
                    Ok(d) => {
                        out.data.insert(chunk.id, d.into_owned());
                    }
                    Err(e) => {
                        out.failed.insert(chunk.id, e.to_string());
                    }
                }
            }
        }
        Ok(out)
    }

    /// Carry out a resolution (see the module docs): the kept content on the
    /// winner first (chunks before the metadata), then each removed leaf
    /// deleted against its own revision.
    pub async fn apply(&self, c: &Conflict, r: &Resolution) -> Result<Applied> {
        let mut out = Applied {
            content_hash: result_hash(c, r),
            ..Default::default()
        };
        if r.remove.contains(&c.winner.rev) {
            return Err(EngineError::Other("a resolution never deletes the winning leaf".into()));
        }
        let now = now_ms();
        let unreadable = |l: &Leaf| {
            l.content.as_ref().err().map(|e| {
                EngineError::Other(format!(
                    "{}: {} cannot be read ({e}); a resolution never keeps a leaf whose content cannot be read",
                    c.path, l.rev
                ))
            })
        };
        let body = match &r.keep {
            Keep::Winner => {
                if let Some(e) = unreadable(&c.winner).filter(|_| !r.remove.is_empty()) {
                    return Err(e);
                }
                None
            }
            Keep::Leaf(rev) => {
                let l = c
                    .leaf(rev)
                    .ok_or_else(|| EngineError::Other(format!("{rev} is not a leaf of {}", c.path)))?;
                if let Some(e) = unreadable(l) {
                    return Err(e);
                }
                if l.same_as(&c.winner) {
                    None
                } else {
                    let mut b = clean_body(&l.body);
                    b["mtime"] = json!(now);
                    Some(b)
                }
            }
            Keep::Content(bytes) => {
                if !c.winner.deleted && c.winner.content.as_ref().is_ok_and(|w| w == bytes) {
                    None
                } else {
                    let chunked = {
                        let (p, b, s, ids) = (c.path.clone(), bytes.clone(), self.split, self.ids.clone());
                        tokio::task::spawn_blocking(move || chunk_file_with(&p, &b, &s, &ids))
                            .await
                            .map_err(EngineError::other)?
                    };
                    if chunked.lossy {
                        return Err(EngineError::Other(format!(
                            "{}: the content is not valid UTF-8, which a text file must be",
                            c.path
                        )));
                    }
                    out.chunks_uploaded = self.upload_chunks(&chunked.chunks).await?;
                    let children: Vec<String> = chunked.chunks.iter().map(|(id, _)| id.clone()).collect();
                    Some(json!({
                        "_id": c.id,
                        "path": c.path,
                        "ctime": c.winner.ctime,
                        "mtime": now,
                        "size": chunked.size,
                        "type": match chunked.kind { FileKind::Plain => "plain", FileKind::Binary => "newnote" },
                        "children": children,
                        "eden": {},
                    }))
                }
            }
        };
        if let Some(mut b) = body {
            b["_id"] = json!(c.id);
            b["_rev"] = json!(c.winner.rev);
            match self.couch.put_doc(&b).await {
                Ok(PutOutcome::Saved { rev }) => out.written_rev = Some(rev),
                Ok(PutOutcome::Conflict) => {
                    out.refused = Some(format!(
                        "the winning revision {} changed since it was read; nothing was written",
                        c.winner.rev
                    ));
                    return Ok(out);
                }
                // The server may have stored it: told (and logged) by the
                // caller, so the old winner can be found; no leaf is deleted.
                Err(e) => {
                    out.write_error = Some(e.to_string());
                    return Ok(out);
                }
            }
        }
        for rev in &r.remove {
            let Some(l) = c.leaf(rev) else {
                out.not_removed.push((rev.clone(), "not a leaf of the document".into()));
                continue;
            };
            let mut t = clean_body(&l.body);
            t["_id"] = json!(c.id);
            t["_rev"] = json!(rev);
            t["_deleted"] = json!(true);
            // An error here is reported with the leaf, not passed up: what
            // was written before it must still be told (and logged).
            match self.couch.put_doc(&t).await {
                Ok(PutOutcome::Saved { rev: tomb }) => {
                    out.tombstones.insert(rev.clone(), tomb);
                    out.removed.push(rev.clone());
                }
                Ok(PutOutcome::Conflict) => out
                    .not_removed
                    .push((rev.clone(), "changed since it was read; left as it is".into())),
                Err(e) => out.not_removed.push((rev.clone(), format!("not deleted: {e}"))),
            }
        }
        Ok(out)
    }

    /// Upload the chunks the server does not have (as the push does: one
    /// `_all_docs` look, then `_bulk_docs`); returns how many went up.
    async fn upload_chunks(&self, chunks: &[(String, String)]) -> Result<u64> {
        let mut seen = HashSet::new();
        let fresh: Vec<&(String, String)> = chunks.iter().filter(|(id, _)| seen.insert(id.clone())).collect();
        let mut count = 0u64;
        for group in fresh.chunks(100) {
            let keys: Vec<String> = group.iter().map(|(id, _)| id.clone()).collect();
            let present: HashSet<String> = self
                .couch
                .all_docs_revs(&keys)
                .await?
                .into_iter()
                .filter(|r| r.error.is_none())
                .filter(|r| {
                    !r.value
                        .as_ref()
                        .and_then(|v| v.get("deleted"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .filter_map(|r| r.key)
                .collect();
            let batch: Vec<Value> = group
                .iter()
                .filter(|(id, _)| !present.contains(id))
                .map(|(id, data)| json!({"_id": id, "type": "leaf", "data": data}))
                .collect();
            if batch.is_empty() {
                continue;
            }
            for r in self.couch.bulk_docs(&batch, true).await? {
                // `conflict`: the chunk is there already (same ID, same content).
                if let Some(e) = r.error.as_deref().filter(|e| *e != "conflict") {
                    return Err(EngineError::Other(format!(
                        "uploading chunk {}: {e} {}",
                        r.id.unwrap_or_default(),
                        r.reason.unwrap_or_default()
                    )));
                }
            }
            count += batch.len() as u64;
        }
        Ok(count)
    }

    /// The content of a side a resolution discarded, for bringing it back:
    /// from the revision's own body on the server, else its tombstone's
    /// body (a removed leaf), else the body the log saved, else the vault's
    /// history table. A source whose content does not match `want.hash` is
    /// passed over (and named in [`Found::mismatched`]).
    pub async fn revision_content(&self, id: &str, want: &Wanted<'_>, history: Option<&Index>) -> Result<Found> {
        let mut out = Found::default();
        let mut bodies: Vec<(&'static str, Value)> = Vec::new();
        if let DocFetch::Found(b) = self.couch.fetch_rev(id, want.rev).await? {
            bodies.push(("server", b));
        }
        if let Some(t) = want.tombstone {
            if let DocFetch::Found(b) = self.couch.fetch_rev(id, t).await? {
                bodies.push(("tombstone", b));
            }
        }
        if let Some(b) = want.body {
            bodies.push(("log", b.clone()));
        }
        let matches = |c: &[u8]| want.hash.is_none_or(|h| h == hash_bytes(c));
        for (source, mut body) in bodies {
            body["_id"] = json!(id);
            body["_rev"] = json!(want.rev);
            if let Some(o) = body.as_object_mut() {
                o.remove("_deleted");
            }
            if let Classified::File(f) = classify_doc(&body) {
                let chunks = self.fetch_chunks(std::iter::once(&f)).await?;
                match assemble(&f, &chunks) {
                    Ok(c) if matches(&c) => {
                        out.content = Some((c, f.deleted, source));
                        return Ok(out);
                    }
                    Ok(_) => out.mismatched.push(source),
                    Err(e) => out.unreadable.push(format!("{source}: {e}")),
                }
            }
        }
        if let Some(row) = history.map(|ix| ix.revision(id, want.rev)).transpose()?.flatten() {
            match self.rebuild(&row).await? {
                Some(c) if matches(&c) => {
                    out.content = Some((c, row.deleted, "history"));
                    return Ok(out);
                }
                Some(_) => out.mismatched.push("history"),
                None => out.unreadable.push("history: its chunks cannot be read".into()),
            }
        }
        Ok(out)
    }

    /// The current winner of a document with its conflicts (`None`: gone).
    pub async fn current(&self, id: &str) -> Result<Option<Value>> {
        Ok(match self.couch.fetch_doc(id, true).await? {
            DocFetch::Found(d) => Some(d),
            _ => None,
        })
    }

    /// Store `content` on the current winner of a document that has no
    /// conflict (for undo): chunks first, then the metadata against the
    /// winner's revision. `Ok(None)` when the winner changed meanwhile.
    pub async fn write_on(&self, winner: &Value, content: &[u8]) -> Result<Option<String>> {
        let id = str_of(winner, "_id").unwrap_or_default().to_string();
        let rev = str_of(winner, "_rev").unwrap_or_default().to_string();
        let path = str_of(winner, "path").unwrap_or_default().to_string();
        let chunked = chunk_file_with(&path, content, &self.split, &self.ids);
        if chunked.lossy {
            return Err(EngineError::Other(format!("{path}: the content is not valid UTF-8")));
        }
        self.upload_chunks(&chunked.chunks).await?;
        let children: Vec<String> = chunked.chunks.iter().map(|(id, _)| id.clone()).collect();
        let doc = json!({
            "_id": id,
            "_rev": rev,
            "path": path,
            "ctime": winner.get("ctime").cloned().unwrap_or(json!(now_ms())),
            "mtime": now_ms(),
            "size": chunked.size,
            "type": match chunked.kind { FileKind::Plain => "plain", FileKind::Binary => "newnote" },
            "children": children,
            "eden": {},
        });
        Ok(match self.couch.put_doc(&doc).await? {
            PutOutcome::Saved { rev } => Some(rev),
            PutOutcome::Conflict => None,
        })
    }
}

/// Where the content of a discarded side may still be had.
#[derive(Debug, Clone, Copy)]
pub struct Wanted<'a> {
    pub rev: &'a str,
    /// The tombstone revision, for a removed leaf.
    pub tombstone: Option<&'a str>,
    /// The body the log saved ([`Leaf::saved_body`]).
    pub body: Option<&'a Value>,
    /// xxh64 of its content, when known.
    pub hash: Option<&'a str>,
}

/// What [`Remote::revision_content`] found.
#[derive(Debug, Default)]
pub struct Found {
    /// The content, whether it is a (soft) deletion, and the source:
    /// `server`, `tombstone`, `log` or `history`.
    pub content: Option<(Vec<u8>, bool, &'static str)>,
    /// Sources whose content did not match the hash.
    pub mismatched: Vec<&'static str>,
    /// Sources whose chunks could not be read, with why.
    pub unreadable: Vec<String>,
}

fn generation(rev: &str) -> u64 {
    rev.split_once('-')
        .and_then(|(n, _)| n.parse().ok())
        .unwrap_or(u64::MAX)
}

/// Upstream's order of the losing leaves (commonlib 0.4.3
/// `compareConflictCandidates`): generation, then mtime (a missing one
/// first), then the revision ID by code unit.
fn compare_candidates(a: &Leaf, b: &Leaf) -> std::cmp::Ordering {
    generation(&a.rev)
        .cmp(&generation(&b.rev))
        .then(a.mtime.cmp(&b.mtime))
        .then_with(|| a.rev.encode_utf16().cmp(b.rev.encode_utf16()))
}

#[derive(Default)]
struct Chunks {
    data: HashMap<String, String>,
    failed: HashMap<String, String>,
}

/// A document's bytes from its chunks (eden entries first): text pieces
/// joined, binary pieces decoded from base64 one by one and joined.
fn assemble(doc: &FileDoc, chunks: &Chunks) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(doc.size.min(64 << 20) as usize);
    let mut missing = 0usize;
    for c in &doc.children {
        let piece: std::borrow::Cow<'_, str> = match (doc.eden.get(c), chunks.data.get(c)) {
            (Some(e), _) => codec::decompress(e).map_err(|e| format!("eden chunk {c}: {e}"))?,
            (None, Some(d)) => std::borrow::Cow::Borrowed(d.as_str()),
            (None, None) => {
                if let Some(why) = chunks.failed.get(c) {
                    return Err(format!("chunk {c} cannot be read ({why})"));
                }
                missing += 1;
                continue;
            }
        };
        match doc.kind {
            FileKind::Plain => out.extend_from_slice(piece.as_bytes()),
            FileKind::Binary => match codec::decode_binary_piece(&piece) {
                Ok(b) => out.extend_from_slice(&b),
                Err(CodecError::LegacyPercentEncoding) => return Err("legacy %-encoded binary chunk".into()),
                Err(e) => return Err(format!("chunk {c}: {e}")),
            },
        }
    }
    if missing > 0 {
        return Err(format!(
            "{missing} of {} chunks missing on the server",
            doc.children.len()
        ));
    }
    if doc.deleted && doc.children.is_empty() {
        return Ok(out);
    }
    if out.len() as u64 != doc.size && doc.size != 0 {
        return Err(format!("size {} but the content is {} bytes", doc.size, out.len()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(rev: &str, text: &str, mtime: i64) -> Leaf {
        Leaf {
            rev: rev.into(),
            path: "a.md".into(),
            mtime,
            ctime: 0,
            size: text.len() as u64,
            deleted: false,
            kind: FileKind::Plain,
            body: json!({}),
            content: Ok(text.as_bytes().to_vec()),
            history: vec![rev.into()],
        }
    }

    fn conflict(winner: Leaf, mut losers: Vec<Leaf>) -> Conflict {
        losers.sort_by(compare_candidates);
        let bases = losers.iter().map(|l| (l.rev.clone(), None)).collect();
        Conflict {
            id: "a.md".into(),
            path: "a.md".into(),
            winner,
            losers,
            bases,
        }
    }

    #[test]
    fn losers_in_upstream_order() {
        let c = conflict(
            leaf("3-w", "x", 1),
            vec![
                leaf("2-b", "x", 5),
                leaf("2-a", "x", 5),
                leaf("1-z", "x", 9),
                leaf("2-c", "x", 1),
            ],
        );
        let order: Vec<&str> = c.losers.iter().map(|l| l.rev.as_str()).collect();
        assert_eq!(order, ["1-z", "2-c", "2-a", "2-b"]);
    }

    #[test]
    fn identical_roots_without_base_resolve() {
        let c = conflict(leaf("1-b", "same\n", 2), vec![leaf("1-a", "same\n", 1)]);
        let p = auto_plan(&c, &settings());
        assert_eq!(p.outcome, "identical");
        assert_eq!(
            p.resolution,
            Some(Resolution {
                keep: Keep::Winner,
                remove: vec!["1-a".into()]
            })
        );
    }

    #[test]
    fn a_superset_without_base_stays_open() {
        let c = conflict(leaf("1-b", "a\nb\n", 2), vec![leaf("1-a", "a\n", 1)]);
        let p = auto_plan(&c, &settings());
        assert_eq!(p.outcome, "open");
        assert_eq!(p.reason.as_deref(), Some("no_base"));
        assert_eq!(p.resolution, None);
    }

    #[test]
    fn stops_at_the_first_open_pair_and_keeps_what_came_before() {
        let c = conflict(
            leaf("2-w", "same\n", 3),
            vec![leaf("1-a", "same\n", 1), leaf("1-b", "other\n", 2)],
        );
        let p = auto_plan(&c, &settings());
        assert_eq!(p.outcome, "open");
        assert_eq!(p.pairs.len(), 2);
        assert_eq!(
            p.resolution,
            Some(Resolution {
                keep: Keep::Winner,
                remove: vec!["1-a".into()]
            })
        );
    }

    #[test]
    fn content_equal_to_a_leaf_is_that_leaf() {
        let c = conflict(leaf("2-w", "w\n", 3), vec![leaf("1-a", "a\n", 1)]);
        assert_eq!(
            keep_only(&c, Keep::Content(b"a\n".to_vec())),
            Resolution {
                keep: Keep::Leaf("1-a".into()),
                remove: vec!["1-a".into()]
            }
        );
        assert_eq!(keep_only(&c, Keep::Content(b"w\n".to_vec())).keep, Keep::Winner);
        assert_eq!(keep_only(&c, Keep::Leaf("2-w".into())).remove, vec!["1-a".to_string()]);
    }

    #[test]
    fn unreadable_leaves_stay_open() {
        let mut l = leaf("1-a", "", 1);
        l.content = Err("chunk h:x missing".into());
        let c = conflict(leaf("1-b", "x", 2), vec![l]);
        let p = auto_plan(&c, &settings());
        assert_eq!(p.outcome, "open");
        assert_eq!(p.reason.as_deref(), Some("unreadable"));
    }
}
