//! What the vault's filesystem can hold, probed at vault open (spec
//! "Platform seams", `FsRules`): case folding, Unicode-normalisation folding,
//! forbidden characters and the longest file name. Nothing here assumes a
//! platform; a vault on an exFAT stick under Linux gets the same rules as
//! Android's shared storage because the probe measures them.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

/// Characters some filesystems refuse in names (FAT, exFAT, NTFS, Android's
/// shared storage). `/` separates components and is never probed.
pub const PROBED_CHARS: [char; 8] = ['"', '*', ':', '<', '>', '?', '\\', '|'];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsRules {
    /// `A.md` and `a.md` name the same file.
    pub case_insensitive: bool,
    /// NFC and NFD spellings name the same file.
    pub normalization_insensitive: bool,
    /// Characters a name may not contain.
    pub forbidden: Vec<char>,
    /// Control characters (U+0001..U+001F, U+007F) are refused.
    pub control_chars_forbidden: bool,
    /// Longest file name, in bytes (UTF-16 code units where
    /// `name_limit_utf16`).
    pub max_name_bytes: usize,
    /// Win32's own name rules, whatever the filesystem: no DOS device name
    /// (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`, also with
    /// an extension) and no name ending in a dot or a space, which Win32
    /// strips (so `a.` would silently be `a`). Windows only.
    #[serde(default)]
    pub win32_names: bool,
    /// The name limit counts UTF-16 code units, not bytes (NTFS, ReFS and
    /// exFAT under Windows: 255 units).
    #[serde(default)]
    pub name_limit_utf16: bool,
}

impl FsRules {
    /// A POSIX filesystem that takes any name (ext4, btrfs, tmpfs).
    pub fn permissive() -> Self {
        FsRules {
            case_insensitive: false,
            normalization_insensitive: false,
            forbidden: vec![],
            control_chars_forbidden: false,
            max_name_bytes: 255,
            win32_names: false,
            name_limit_utf16: false,
        }
    }

    /// FAT-style rules, as on Android's shared storage.
    pub fn fat() -> Self {
        FsRules {
            case_insensitive: true,
            normalization_insensitive: true,
            forbidden: PROBED_CHARS.to_vec(),
            control_chars_forbidden: true,
            max_name_bytes: 255,
            win32_names: false,
            name_limit_utf16: false,
        }
    }

    /// What Windows holds on NTFS: case-insensitive (but case-preserving),
    /// the Win32 characters, device names and trailing dots and spaces
    /// refused, 255 UTF-16 units a name.
    pub fn windows() -> Self {
        FsRules {
            case_insensitive: true,
            normalization_insensitive: false,
            forbidden: PROBED_CHARS.to_vec(),
            control_chars_forbidden: true,
            max_name_bytes: 255,
            win32_names: true,
            name_limit_utf16: true,
        }
    }

    /// Whether two different paths can name one file here, so a case (or
    /// normalisation) collision guard is needed.
    pub fn folds(&self) -> bool {
        self.case_insensitive || self.normalization_insensitive
    }

    /// The key under which this filesystem finds `path`: JavaScript
    /// lower-casing where it folds case, NFC where it folds Unicode
    /// normalisation (APFS, HFS+), the path itself where it folds neither.
    /// Two paths with one key name one file here.
    pub fn fold_key(&self, path: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        let cased = if self.case_insensitive {
            livesync_model::path::js_to_lower_case(path)
        } else {
            path.to_string()
        };
        if self.normalization_insensitive {
            cased.nfc().collect()
        } else {
            cased
        }
    }

    /// Whether `a` and `b` name the same file on this filesystem.
    pub fn same_name(&self, a: &str, b: &str) -> bool {
        a == b || (self.folds() && self.fold_key(a) == self.fold_key(b))
    }

    /// Measure the rules in a hidden scratch directory under `root`.
    pub fn probe(root: &Path) -> io::Result<FsRules> {
        let dir = root.join(format!(".lsync-probe-{:08x}", rand::random::<u32>()));
        fs::create_dir_all(&dir)?;
        let r = probe_in(&dir);
        let _ = fs::remove_dir_all(&dir);
        r
    }

    /// Why `rel` cannot be created here, checked without touching the disk.
    pub fn unwritable_reason(&self, rel: &str) -> Option<String> {
        let mut bad: Vec<char> = Vec::new();
        for c in rel.chars() {
            let refused =
                self.forbidden.contains(&c) || (self.control_chars_forbidden && ((c as u32) < 0x20 || c == '\u{7f}'));
            if refused && !bad.contains(&c) {
                bad.push(c);
            }
        }
        if !bad.is_empty() {
            let list: Vec<String> = bad.iter().map(|c| format!("{c:?}")).collect();
            return Some(format!("contains {} (not allowed on this filesystem)", list.join(" ")));
        }
        let len = |s: &str| {
            if self.name_limit_utf16 {
                s.encode_utf16().count()
            } else {
                s.len()
            }
        };
        if let Some(seg) = rel.split('/').find(|s| len(s) > self.max_name_bytes) {
            let unit = if self.name_limit_utf16 { "UTF-16 units" } else { "bytes" };
            return Some(format!(
                "name {:?}… is {} {unit} (this filesystem allows {})",
                seg.chars().take(20).collect::<String>(),
                len(seg),
                self.max_name_bytes
            ));
        }
        if self.win32_names {
            for seg in rel.split('/') {
                if let Some(dev) = win32_device_name(seg) {
                    return Some(format!("name {seg:?} is the device name {dev}, which Windows reserves"));
                }
                if seg.ends_with('.') || seg.ends_with(' ') {
                    return Some(format!(
                        "name {seg:?} ends in a dot or a space, which Windows drops from a name"
                    ));
                }
            }
        }
        None
    }
}

/// The DOS device name `seg` stands for on Windows, if any: the part before
/// the first dot (trailing spaces ignored), case-insensitively, is one of
/// `CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9` (also with a
/// superscript 1, 2 or 3, which Windows treats as a digit there).
pub fn win32_device_name(seg: &str) -> Option<String> {
    let stem = seg.split('.').next().unwrap_or(seg).trim_end_matches(' ');
    let up = stem.to_ascii_uppercase();
    let mut chars = up.chars();
    let head: String = chars.by_ref().take(3).collect();
    let tail: String = chars.collect();
    let reserved = match head.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => tail.is_empty(),
        "COM" | "LPT" => {
            let mut t = tail.chars();
            matches!(
                (t.next(), t.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        }
        _ => false,
    };
    reserved.then_some(up)
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

fn probe_in(dir: &Path) -> io::Result<FsRules> {
    fs::write(dir.join("case-probe.txt"), b"x")?;
    let case_insensitive = exists(&dir.join("CASE-PROBE.txt"));
    // NFD on disk, looked up as NFC.
    fs::write(dir.join("nfd-e\u{301}.txt"), b"x")?;
    let normalization_insensitive = exists(&dir.join("nfd-\u{e9}.txt"));
    let mut forbidden = Vec::new();
    for c in PROBED_CHARS {
        // Taken only when the name comes back as written: on Windows
        // `c:c.txt` succeeds but writes the stream `c.txt` of a file `c`.
        let name = format!("c{c}c.txt");
        if fs::write(dir.join(&name), b"x").is_err() || !listed(dir, &name) {
            forbidden.push(c);
        }
    }
    let control_chars_forbidden = ['\u{1}', '\u{1f}', '\u{7f}']
        .iter()
        .any(|c| fs::write(dir.join(format!("k{c}k.txt")), b"x").is_err());
    let mut max_name_bytes = 0;
    for n in [255usize, 143, 128, 100, 64] {
        if fs::write(dir.join("n".repeat(n)), b"x").is_ok() {
            max_name_bytes = n;
            break;
        }
    }
    Ok(FsRules {
        case_insensitive,
        normalization_insensitive,
        forbidden,
        control_chars_forbidden,
        max_name_bytes: max_name_bytes.max(64),
        // Win32's rules hold on every filesystem under Windows, and are not
        // probed: writing `CON` opens the console.
        win32_names: cfg!(windows),
        name_limit_utf16: cfg!(windows),
    })
}

/// Whether `dir` lists an entry named exactly `name`.
fn listed(dir: &Path, name: &str) -> bool {
    fs::read_dir(dir)
        .map(|rd| rd.flatten().any(|e| e.file_name() == std::ffi::OsStr::new(name)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_on_the_test_filesystem() {
        let d = tempfile::tempdir().unwrap();
        let r = FsRules::probe(d.path()).unwrap();
        // The probe agrees with a direct look at the same filesystem.
        fs::write(d.path().join("Fold.txt"), b"x").unwrap();
        assert_eq!(r.case_insensitive, exists(&d.path().join("fold.txt")));
        fs::remove_file(d.path().join("Fold.txt")).unwrap();
        if cfg!(windows) {
            // NTFS under Win32: every probed character refused (':' too,
            // which would make a stream), Win32's names, 255 UTF-16 units.
            assert_eq!(r, FsRules::windows());
        } else {
            // Linux (tmpfs/ext4/btrfs) and macOS (APFS) take every probed character.
            assert!(r.forbidden.is_empty());
            assert!(r.max_name_bytes >= 255);
        }
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0, "scratch removed");
    }

    #[test]
    fn reasons() {
        let fat = FsRules::fat();
        assert!(fat.unwritable_reason("a/b:c.md").unwrap().contains("':'"));
        assert!(fat.unwritable_reason("x\u{1}.md").is_some());
        assert!(fat.unwritable_reason("Notes/æøå [x] (y) #z.md").is_none());
        let p = FsRules::permissive();
        assert!(p.unwritable_reason("a:b.md").is_none());
        assert!(p.unwritable_reason(&"x".repeat(300)).is_some());
        assert!(fat.folds() && !p.folds());
    }

    /// The probe's verdict on NFD and NFC agrees with the filesystem the
    /// tests run on (Linux: two names; APFS and HFS+: one file).
    #[test]
    fn the_probe_sees_how_this_filesystem_treats_nfd_names() {
        let d = tempfile::tempdir().unwrap();
        let r = FsRules::probe(d.path()).unwrap();
        for (nfc, nfd) in [
            ("\u{e5}.md", "a\u{30a}.md"),
            ("\u{e9}.md", "e\u{301}.md"),
            ("\u{fc}.md", "u\u{308}.md"),
        ] {
            fs::write(d.path().join(nfd), b"x").unwrap();
            assert_eq!(r.normalization_insensitive, exists(&d.path().join(nfc)), "{nfc}");
            fs::remove_file(d.path().join(nfd)).unwrap();
        }
    }

    #[test]
    fn windows_names() {
        let w = FsRules::windows();
        for bad in [
            "CON",
            "con.md",
            "Notes/nul.txt",
            "a/AUX/b.md",
            "COM1.md",
            "lpt9",
            "COM\u{b9}.md",
            "CON .md",
            "dot.",
            "a/trailing /b.md",
            "space .md ",
        ] {
            assert!(w.unwritable_reason(bad).is_some(), "{bad}");
        }
        for ok in [
            "CONSOLE.md",
            "com10.md",
            "nul-check.md",
            "a.b.md",
            ".hidden",
            "Notes/#tag.md",
            "x/LPT.md",
        ] {
            assert!(w.unwritable_reason(ok).is_none(), "{ok}");
        }
        assert!(w.unwritable_reason("a:b.md").unwrap().contains("':'"));
        assert!(
            w.unwritable_reason("a\\b.md").is_some(),
            "a backslash is a separator on Windows"
        );
        // 255 UTF-16 units a name: 200 CJK characters (600 bytes) fit.
        assert!(w.unwritable_reason(&"\u{6f22}".repeat(200)).is_none());
        assert!(w.unwritable_reason(&"x".repeat(256)).is_some());
        // Elsewhere device names are ordinary names.
        assert!(FsRules::permissive().unwritable_reason("CON.md").is_none());
        assert!(FsRules::fat().unwritable_reason("nul.md").is_none());
        assert!(FsRules::fat().unwritable_reason("dot.").is_none());
    }

    /// Rules recorded in an index before these fields existed read back
    /// without them.
    #[test]
    fn older_recorded_rules_still_read() {
        let old = r#"{"case_insensitive":true,"normalization_insensitive":true,"forbidden":[":"],"control_chars_forbidden":true,"max_name_bytes":255}"#;
        let r: FsRules = serde_json::from_str(old).unwrap();
        assert!(!r.win32_names && !r.name_limit_utf16);
    }

    #[test]
    fn fold_keys_follow_the_probed_rules() {
        let (nfc, nfd) = ("Caf\u{e9}/\u{c5}r.md", "Cafe\u{301}/A\u{30a}r.md");
        // APFS (default) and HFS+: case and normalisation fold.
        let apfs = FsRules {
            case_insensitive: true,
            normalization_insensitive: true,
            ..FsRules::permissive()
        };
        assert!(apfs.same_name(nfc, nfd));
        assert!(apfs.same_name(nfc, &nfd.to_lowercase()));
        // Case-sensitive APFS: normalisation folds, case does not.
        let apfs_cs = FsRules {
            normalization_insensitive: true,
            ..FsRules::permissive()
        };
        assert!(apfs_cs.same_name(nfc, nfd));
        assert!(!apfs_cs.same_name("Note.md", "note.md"));
        assert_eq!(apfs_cs.fold_key(nfd), nfc);
        // ext4: every spelling is its own file.
        let ext4 = FsRules::permissive();
        assert!(!ext4.same_name(nfc, nfd));
        assert!(ext4.same_name(nfc, nfc));
        // A filesystem that folds case only (some FUSE and network mounts).
        let ci = FsRules {
            case_insensitive: true,
            ..FsRules::permissive()
        };
        assert!(ci.same_name("Note.md", "note.md"));
        assert!(!ci.same_name(nfc, nfd));
    }
}
