//! A database's `_security`, as vaults use it, and the documents a vault
//! needs before its first client: what [`prepared`] writes and
//! [`assess`] reads back.
//!
//! Ownership: the owner is in `admins.names`, everyone with access (the
//! owner included) in `members.names`. A database whose members have no
//! names and no roles is open to every user of the server.

use super::{fail, Kind};
use anyhow::Result;
use livesync_model::doc::{MILESTONE_LOCAL_ID, SYNC_PARAMS_LOCAL_ID, VERSION_DOC_ID};
use livesync_model::gate;
use serde_json::{json, Map, Value};

/// `admins` or `members`, with any other keys kept as found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    pub names: Vec<String>,
    pub roles: Vec<String>,
    other: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Security {
    pub admins: Group,
    pub members: Group,
    other: Map<String, Value>,
}

fn strings(v: Option<&Value>, what: &str) -> Result<Vec<String>> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| fail(Kind::Error, format!("_security {what} holds a non-string")))
            })
            .collect(),
        Some(_) => Err(fail(Kind::Error, format!("_security {what} is not a list"))),
    }
}

impl Group {
    fn parse(v: Option<&Value>, what: &str) -> Result<Group> {
        let Some(v) = v.filter(|v| !v.is_null()) else {
            return Ok(Group::default());
        };
        let Some(o) = v.as_object() else {
            return Err(fail(Kind::Error, format!("_security {what} is not an object")));
        };
        let mut other = o.clone();
        other.remove("names");
        other.remove("roles");
        Ok(Group {
            names: strings(o.get("names"), &format!("{what}.names"))?,
            roles: strings(o.get("roles"), &format!("{what}.roles"))?,
            other,
        })
    }

    fn to_value(&self) -> Value {
        let mut o = self.other.clone();
        o.insert("names".into(), json!(self.names));
        o.insert("roles".into(), json!(self.roles));
        Value::Object(o)
    }

    fn has(&self, name: &str) -> bool {
        self.names.iter().any(|n| n == name)
    }
}

impl Security {
    /// Fails closed on anything but the shape CouchDB documents.
    pub fn parse(v: &Value) -> Result<Security> {
        let Some(o) = v.as_object() else {
            return Err(fail(Kind::Error, "_security is not an object"));
        };
        let mut other = o.clone();
        other.remove("admins");
        other.remove("members");
        Ok(Security {
            admins: Group::parse(o.get("admins"), "admins")?,
            members: Group::parse(o.get("members"), "members")?,
            other,
        })
    }

    /// A new vault's: `owner` its only admin and only member.
    pub fn for_owner(owner: &str) -> Security {
        let g = Group {
            names: vec![owner.to_string()],
            ..Group::default()
        };
        Security {
            admins: g.clone(),
            members: g,
            other: Map::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        let mut o = self.other.clone();
        o.insert("admins".into(), self.admins.to_value());
        o.insert("members".into(), self.members.to_value());
        Value::Object(o)
    }

    /// Open to every user of the server: no member names and no member roles.
    pub fn open(&self) -> bool {
        self.members.names.is_empty() && self.members.roles.is_empty()
    }

    pub fn owners(&self) -> &[String] {
        &self.admins.names
    }

    pub fn owns(&self, user: &str) -> bool {
        self.admins.has(user)
    }

    /// Whether `user`, with `roles`, can open the database.
    pub fn can_reach(&self, user: &str, roles: &[String]) -> bool {
        self.open()
            || self.members.has(user)
            || self.admins.has(user)
            || roles
                .iter()
                .any(|r| self.members.roles.contains(r) || self.admins.roles.contains(r))
    }

    /// With `user` added to the members (`None`: already there).
    pub fn with_member(&self, user: &str) -> Option<Security> {
        if self.members.has(user) {
            return None;
        }
        let mut s = self.clone();
        s.members.names.push(user.to_string());
        Some(s)
    }

    /// With `user` taken out of the members (`None`: not there).
    pub fn without_member(&self, user: &str) -> Option<Security> {
        if !self.members.has(user) {
            return None;
        }
        let mut s = self.clone();
        s.members.names.retain(|n| n != user);
        Some(s)
    }
}

/// The PREFERRED tweaks of a vault made here: the official CLI 1.0.49's
/// for a new vault (`getEffectiveTweakValues` of `init-settings`), with
/// `pathNormalizationVersion` 0, the path identity of every database set up
/// before 1.0.46 and the one lsync syncs. Every key is one lsync knows.
pub fn preferred_tweaks() -> Map<String, Value> {
    let v = json!({
        "useIgnoreFiles": false,
        "useCustomRequestHandler": false,
        "batch_size": 25,
        "batches_limit": 25,
        "useTimeouts": false,
        "readChunksOnline": true,
        "hashCacheMaxCount": 300,
        "hashCacheMaxAmount": 50,
        "concurrencyOfReadChunksOnline": 40,
        "minimumIntervalOfReadChunksOnline": 50,
        "ignoreFiles": ".gitignore",
        "syncMaxSizeInMB": 50,
        "enableChunkSplitterV2": false,
        "usePluginSyncV2": true,
        "handleFilenameCaseSensitive": false,
        "E2EEAlgorithm": "v2",
        "chunkSplitterVersion": "v3-rabin-karp",
        "minimumChunkSize": 20,
        "longLineThreshold": 250,
        "encrypt": false,
        "usePathObfuscation": false,
        "idDerivationVersion": 0,
        "pathNormalizationVersion": 0,
        "encryptInternalMetadata": false,
        "enableCompression": false,
        "useEden": false,
        "customChunkSize": 0,
        "useDynamicIterationCount": false,
        "hashAlg": "xxhash64",
        "maxChunksInEden": 10,
        "maxTotalLengthInEden": 1024,
        "maxAgeInEden": 10,
        "useSegmenter": false
    });
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

/// One of the documents a vault is prepared with.
pub struct PreparedDoc {
    /// The path below the database (`_local/...` for local documents).
    pub id: String,
    pub body: Value,
    pub what: &'static str,
}

/// What a vault is prepared with, in the order it is written:
///
/// 1. The milestone (`_local/obsydian_livesync_milestone`), no node in it
///    yet, its PREFERRED tweaks [`preferred_tweaks`]. lsync refuses a
///    database without one, and an official client whose path identity
///    differs from PREFERRED's is refused by its own gate (upstream checks
///    `pathNormalizationVersion` even with config-mismatch checking off).
/// 2. The sync parameters (`_local/obsidian_livesync_sync_parameters`)
///    with a new PBKDF2 salt, as the first official client would write them.
/// 3. The version document (`obsydian_livesync_version`, generation 12, no
///    features), last: with it, upstream's setup and first Fetch take the
///    database as an existing one and adopt its path identity
///    (`inspectDatabasePathIdentity`) instead of setting it up anew with
///    NFC path identity, which lsync refuses. Written last, a failure
///    before it leaves the milestone to guard the database.
pub fn prepared(now_ms: i64, salt_b64: &str) -> Vec<PreparedDoc> {
    vec![
        PreparedDoc {
            id: format!("_local/{MILESTONE_LOCAL_ID}"),
            body: json!({
                "type": "milestoneinfo",
                "created": now_ms,
                "locked": false,
                "accepted_nodes": [],
                "node_chunk_info": {},
                "node_info": {},
                "tweak_values": {gate::PREFERRED: preferred_tweaks()},
            }),
            what: "milestone",
        },
        PreparedDoc {
            id: format!("_local/{SYNC_PARAMS_LOCAL_ID}"),
            body: json!({
                "type": "sync-parameters",
                "protocolVersion": 2,
                "pbkdf2salt": salt_b64,
            }),
            what: "sync parameters",
        },
        PreparedDoc {
            id: VERSION_DOC_ID.to_string(),
            body: json!({"type": "versioninfo", "version": 12}),
            what: "version document",
        },
    ]
}

/// What the LiveSync documents of a database say.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveSync {
    /// No version document and no milestone: not a LiveSync database (yet).
    No,
    /// A LiveSync database lsync's gate takes (as a new device would see it).
    Ok,
    /// A LiveSync database lsync refuses, and why.
    Refused(String),
}

impl LiveSync {
    pub fn is_livesync(&self) -> bool {
        !matches!(self, LiveSync::No)
    }

    pub fn name(&self) -> &'static str {
        match self {
            LiveSync::No => "no",
            LiveSync::Ok => "yes",
            LiveSync::Refused(_) => "refused",
        }
    }
}

/// lsync's connect gate on these documents, as a device that never synced
/// it would meet them (`doc_count` of the database).
pub fn assess(version: Option<&Value>, milestone: Option<&Value>, doc_count: u64) -> LiveSync {
    if version.is_none() && milestone.is_none() {
        return LiveSync::No;
    }
    let refused = |r: gate::Refusal| LiveSync::Refused(r.to_string());
    if let Err(r) = gate::assess_version_doc(version, doc_count > 0) {
        return refused(r);
    }
    let Some(m) = milestone else {
        return refused(gate::Refusal::MissingMilestone);
    };
    let parsed = match gate::Milestone::parse(m) {
        Ok(p) => p,
        Err(r) => return refused(r),
    };
    if let Err(r) = gate::assess_milestone(&parsed, "") {
        return refused(r);
    }
    let Some(p) = parsed.preferred() else {
        return refused(gate::Refusal::MissingPreferredTweaks);
    };
    if let Err(r) = gate::assess_supported_tweaks(p) {
        return refused(r);
    }
    let unknown = gate::unknown_tweaks(None, p);
    if !unknown.is_empty() {
        return refused(gate::Refusal::UnknownTweaks(unknown.join(", ")));
    }
    LiveSync::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_round_trip_and_access() {
        let raw = json!({"admins":{"names":["alice"],"roles":["ops"]},"members":{"names":["alice","bob"],"roles":[],"x":1},"y":true});
        let s = Security::parse(&raw).unwrap();
        assert_eq!(s.to_value(), raw);
        assert!(s.owns("alice") && !s.owns("bob"));
        assert!(s.can_reach("bob", &[]) && !s.can_reach("carol", &[]));
        assert!(s.can_reach("carol", &["ops".into()]));
        assert!(!s.open());
        assert!(s.with_member("bob").is_none());
        let less = s.without_member("bob").unwrap();
        assert_eq!(less.members.names, vec!["alice"]);
        assert!(Security::parse(&json!({})).unwrap().open());
        assert!(Security::parse(&json!({"members":{"names":"x"}})).is_err());
    }

    #[test]
    fn a_prepared_vault_passes_lsyncs_gate() {
        let docs = prepared(1, "c2FsdA==");
        let ids: Vec<&str> = docs.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "_local/obsydian_livesync_milestone",
                "_local/obsidian_livesync_sync_parameters",
                "obsydian_livesync_version"
            ]
        );
        assert_eq!(assess(Some(&docs[2].body), Some(&docs[0].body), 1), LiveSync::Ok);
        // Half-made: the milestone alone is a vault lsync syncs (an empty
        // database needs no version document).
        assert_eq!(assess(None, Some(&docs[0].body), 0), LiveSync::Ok);
        assert_eq!(assess(None, None, 0), LiveSync::No);
        assert!(matches!(assess(Some(&docs[2].body), None, 1), LiveSync::Refused(_)));
        // Every tweak is one lsync knows, and supports.
        let t = preferred_tweaks();
        assert!(gate::unknown_tweaks(None, &t).is_empty());
        assert!(gate::unsupported_tweaks(&t).is_empty());
        // NFC path identity is refused.
        let nfc = json!({"type":"versioninfo","version":13,"used_features":["nfc-path-identity-v1"]});
        assert!(matches!(
            assess(Some(&nfc), Some(&docs[0].body), 1),
            LiveSync::Refused(_)
        ));
    }
}
