//! Setup URIs for the Self-hosted LiveSync plugin and its official CLI:
//! `obsidian://setuplivesync?settings=` and the settings JSON, encrypted
//! with a passphrase the way upstream's `encodeSettingsToSetupURI` does in
//! its "persistent" mode (`octagonal-wheels` `encryptWithEphemeralSalt`):
//!
//! `"%$" + base64( pbkdf2Salt(32) | iv(12) | hkdfSalt(32) | AES-256-GCM(json) )`,
//! the key being HKDF-SHA256(salt = hkdfSalt, no info) of
//! PBKDF2-SHA256(passphrase, pbkdf2Salt, 310000 rounds). The decoder tries
//! this and the week-bound "ephemeral" key, and takes the one that opens it.
//! `fixtures/golden/setup_uri.json` holds upstream's own output for fixed
//! salts and IV, which [`encode`] must match byte for byte.

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use ring::{aead, hkdf, pbkdf2};
use std::num::NonZeroU32;

pub const URI_BASE: &str = "obsidian://setuplivesync?settings=";
const PREFIX: &str = "%$";
const PBKDF2_ROUNDS: u32 = 310_000;

/// What JavaScript's `encodeURIComponent` leaves alone.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// The random parts of one encryption.
pub struct Randoms {
    pub pbkdf2_salt: [u8; 32],
    pub iv: [u8; 12],
    pub hkdf_salt: [u8; 32],
}

impl Randoms {
    pub fn new() -> Randoms {
        use rand::RngCore;
        let mut r = Randoms {
            pbkdf2_salt: [0; 32],
            iv: [0; 12],
            hkdf_salt: [0; 32],
        };
        let mut rng = rand::rngs::OsRng;
        rng.fill_bytes(&mut r.pbkdf2_salt);
        rng.fill_bytes(&mut r.iv);
        rng.fill_bytes(&mut r.hkdf_salt);
        r
    }
}

struct Len32;

impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn key(passphrase: &str, pbkdf2_salt: &[u8], hkdf_salt: &[u8]) -> Result<aead::LessSafeKey> {
    let mut master = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ROUNDS).expect("not zero"),
        pbkdf2_salt,
        passphrase.as_bytes(),
        &mut master,
    );
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, hkdf_salt).extract(&master);
    let mut k = [0u8; 32];
    prk.expand(&[&[]], Len32)
        .and_then(|okm| okm.fill(&mut k))
        .map_err(|_| anyhow!("HKDF failed"))?;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &k).map_err(|_| anyhow!("bad AES key"))?;
    Ok(aead::LessSafeKey::new(unbound))
}

/// The settings JSON, encrypted (`%$...`).
pub fn encrypt(plain: &str, passphrase: &str, r: &Randoms) -> Result<String> {
    let k = key(passphrase, &r.pbkdf2_salt, &r.hkdf_salt)?;
    let mut data = plain.as_bytes().to_vec();
    k.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(r.iv), aead::Aad::empty(), &mut data)
        .map_err(|_| anyhow!("AES-GCM failed"))?;
    let mut out = Vec::with_capacity(76 + data.len());
    out.extend_from_slice(&r.pbkdf2_salt);
    out.extend_from_slice(&r.iv);
    out.extend_from_slice(&r.hkdf_salt);
    out.extend_from_slice(&data);
    Ok(format!(
        "{PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(out)
    ))
}

/// The reverse of [`encrypt`] (persistent mode only); for the tests, which
/// also include this file in `tests/admin.rs`.
#[allow(dead_code)]
pub fn decrypt(enc: &str, passphrase: &str) -> Result<String> {
    let Some(b64) = enc.strip_prefix(PREFIX) else {
        bail!("not a %$ setup URI payload");
    };
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| anyhow!("not base64: {e}"))?;
    if raw.len() < 32 + 12 + 32 + 16 {
        bail!("too short");
    }
    let (salt, rest) = raw.split_at(32);
    let (iv, rest) = rest.split_at(12);
    let (hkdf_salt, ct) = rest.split_at(32);
    let k = key(passphrase, salt, hkdf_salt)?;
    let mut data = ct.to_vec();
    let iv: [u8; 12] = iv.try_into().expect("12 bytes");
    let plain = k
        .open_in_place(aead::Nonce::assume_unique_for_key(iv), aead::Aad::empty(), &mut data)
        .map_err(|_| anyhow!("the passphrase does not open it"))?;
    Ok(String::from_utf8(plain.to_vec())?)
}

/// The whole URI. Upstream appends a space, which both decoders trim; it
/// is left out here.
pub fn encode(settings_json: &str, passphrase: &str, r: &Randoms) -> Result<String> {
    let enc = encrypt(settings_json, passphrase, r)?;
    Ok(format!("{URI_BASE}{}", utf8_percent_encode(&enc, URI_COMPONENT)))
}

/// The settings JSON of a URI made by [`encode`] (or upstream, persistent).
#[allow(dead_code)]
pub fn decode(uri: &str, passphrase: &str) -> Result<String> {
    let Some(enc) = uri.trim().strip_prefix(URI_BASE) else {
        bail!("not a setup URI");
    };
    let enc = percent_encoding::percent_decode_str(enc).decode_utf8()?;
    decrypt(&enc, passphrase)
}

/// A random secret of `n` letters and digits.
pub fn random_secret(n: usize) -> String {
    use rand::distributions::{Alphanumeric, DistString};
    Alphanumeric.sample_string(&mut rand::rngs::OsRng, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let r = Randoms::new();
        let uri = encode(r#"{"couchDB_DBNAME":"notes","x":"æ😀"}"#, "pass phrase", &r).unwrap();
        assert!(uri.starts_with("obsidian://setuplivesync?settings=%25%24"), "{uri}");
        assert_eq!(
            decode(&uri, "pass phrase").unwrap(),
            r#"{"couchDB_DBNAME":"notes","x":"æ😀"}"#
        );
        assert!(decode(&uri, "another").is_err());
        assert_eq!(random_secret(24).len(), 24);
    }

    fn unhex<const N: usize>(s: &str) -> [u8; N] {
        let v: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect();
        v.try_into().unwrap()
    }

    /// Upstream's `encodeSettingsToSetupURI`, given these salts and this IV,
    /// made exactly these URIs (`tools/golden/setup_uri.mjs`): ours must be
    /// the same, byte for byte, and open theirs.
    #[test]
    fn golden_upstream_uris() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/golden/setup_uri.json");
        let f: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let cases = f["cases"].as_array().unwrap();
        assert!(cases.len() >= 3);
        for c in cases {
            let s = |k: &str| c[k].as_str().unwrap();
            let r = Randoms {
                pbkdf2_salt: unhex(s("pbkdf2_salt")),
                iv: unhex(s("iv")),
                hkdf_salt: unhex(s("hkdf_salt")),
            };
            let ours = encode(s("json"), s("passphrase"), &r).unwrap();
            assert_eq!(ours, s("uri").trim_end(), "{}", s("name"));
            assert_eq!(decode(s("uri"), s("passphrase")).unwrap(), s("json"), "{}", s("name"));
        }
    }
}
