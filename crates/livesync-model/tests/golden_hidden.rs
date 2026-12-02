//! Hidden File Sync documents against `fixtures/golden/hidden_docs.json`
//! (tools/golden/hidden.mjs): the `i:` ID, the stored entry, its type and
//! chunks, and the deletion, as the pinned plugin stores them via commonlib.
use livesync_model::codec::base64_decode;
use livesync_model::doc::{classify_doc, Classified};
use livesync_model::hidden::{hidden_deletion, hidden_doc_id, hidden_entry, hidden_kind, hidden_update, vault_path_of};
use livesync_model::splitter::{chunk_file, SplitParams};
use livesync_model::{path, FileKind};
use serde_json::Value;
use std::path::PathBuf;

fn fixture() -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/golden/hidden_docs.json");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["meta"]["version"],
        livesync_model::upstream::COMMONLIB,
        "fixtures must come from the pinned commonlib (upstream.env)"
    );
    v
}

fn content(c: &Value) -> Vec<u8> {
    match (c["content"].get("text"), c["content"].get("base64")) {
        (Some(t), _) => t.as_str().unwrap().as_bytes().to_vec(),
        (_, Some(b)) => base64_decode(b.as_str().unwrap()).unwrap(),
        _ => panic!("no content"),
    }
}

#[test]
fn hidden_documents_match_upstream() {
    let v = fixture();
    let cases = v["cases"].as_array().unwrap();
    assert!(cases.len() >= 30);
    let now = v["deletionNow"].as_i64().unwrap();
    // The vectors split with customChunkSize 60, minimumChunkSize 20.
    let params = SplitParams {
        custom_chunk_size: 60.0,
        minimum_chunk_size: 20,
    };
    let (mut plain, mut newnote) = (0, 0);
    for c in cases {
        let p = c["path"].as_str().unwrap();
        let ci = c["caseInsensitive"].as_bool().unwrap();
        let doc = &c["doc"];
        assert_eq!(path::is_plain_text(p), c["plainText"].as_bool().unwrap(), "{p}");
        assert_eq!(hidden_doc_id(p, ci), doc["_id"].as_str().unwrap(), "{p} ci={ci}");
        let bytes = content(c);
        let chunked = chunk_file(p, &bytes, &params);
        let children: Vec<String> = chunked.chunks.iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(chunked.kind, hidden_kind(p), "{p}");
        let ours = hidden_entry(p, &children, c["mtime"].as_i64().unwrap(), chunked.size, ci);
        assert_eq!(&ours, doc, "{p} ci={ci}");
        match hidden_kind(p) {
            FileKind::Plain => plain += 1,
            FileKind::Binary => newnote += 1,
        }
        // What the reader makes of it: a file document whose path is the
        // vault path behind `i:`, whatever the case rule did to the ID.
        let mut stored = doc.clone();
        stored["_rev"] = v["storedRev"].clone();
        match classify_doc(&stored) {
            Classified::File(f) => {
                assert_eq!(vault_path_of(&f.path), Some(p));
                assert_eq!(f.kind, hidden_kind(p));
                assert!(!f.deleted);
            }
            other => panic!("{p}: {other:?}"),
        }
        // An update over a stored document of the other type, with its own ctime.
        let u = &c["update"];
        let mut prior = doc.clone();
        prior["type"] = u["priorType"].clone();
        prior["ctime"] = u["priorCtime"].clone();
        let updated = hidden_update(&prior, &children, u["mtime"].as_i64().unwrap(), chunked.size).unwrap();
        assert_eq!(&updated, &u["doc"], "{p} ci={ci}: update");
        let del = hidden_deletion(&stored, p, now);
        assert_eq!(&del, &c["deletion"], "{p} ci={ci}: deletion");
        match classify_doc(&del) {
            Classified::File(f) => assert!(f.deleted && f.children.is_empty() && f.size == 0),
            other => panic!("{p}: {other:?}"),
        }
    }
    assert!(plain > 0 && newnote > 0, "both types are pinned");
}

/// Older plugins stored `.json` as `plain`, 1.0.53 as `newnote`: a reader
/// takes the type the document has, not the one the name implies.
#[test]
fn either_type_is_read_whatever_the_name() {
    for ty in ["plain", "newnote"] {
        let d = serde_json::json!({"_id": "i:.obsidian/app.json", "_rev": "1-a", "path": "i:.obsidian/app.json",
            "type": ty, "children": [], "ctime": 1, "mtime": 2, "size": 0, "eden": {}});
        match classify_doc(&d) {
            Classified::File(f) => assert_eq!(
                f.kind,
                if ty == "plain" {
                    FileKind::Plain
                } else {
                    FileKind::Binary
                }
            ),
            other => panic!("{other:?}"),
        }
    }
}
