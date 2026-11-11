// Setup URIs as upstream's encodeSettingsToSetupURI makes them (the
// "persistent" mode: the passphrase itself is the key's source), for
// `lsync admin vault setup-uri` (crates/lsync/src/admin/setup_uri.rs).
//
// WebCrypto's random salts and IV come from a seeded generator while each
// URI is made, and are written beside it, so the Rust encoder given the same
// bytes must produce the same URI. Each URI is also decoded again with
// upstream's decodeSettingsFromSetupURI, which must give back the settings.
import { webcrypto } from "node:crypto";
import { decryptWithEphemeralSalt } from "octagonal-wheels/encryption/hkdf";
import {
    encodeSettingsToSetupURI,
    decodeSettingsFromSetupURI,
} from "@vrtmrz/livesync-commonlib/compat/API/processSetting";

function seeded(seed) {
    return (arr) => {
        const u8 = new Uint8Array(arr.buffer, arr.byteOffset, arr.byteLength);
        for (let i = 0; i < u8.length; i++) {
            seed ^= seed << 13;
            seed >>>= 0;
            seed ^= seed >>> 17;
            seed ^= seed << 5;
            seed >>>= 0;
            u8[i] = seed & 0xff;
        }
        return arr;
    };
}

const hex = (u8) => Buffer.from(u8).toString("hex");

// The settings `lsync admin vault setup-uri` puts in a URI: the connection
// and the vault's PREFERRED tweaks (synthetic values).
const settings = (password) => ({
    couchDB_URI: "https://couch.example.invalid",
    couchDB_USER: "alice",
    couchDB_PASSWORD: password,
    couchDB_DBNAME: "notes-alice",
    remoteType: "",
    encrypt: false,
    passphrase: "",
    usePathObfuscation: false,
    pathNormalizationVersion: 0,
    customChunkSize: 0,
    hashAlg: "xxhash64",
    chunkSplitterVersion: "v3-rabin-karp",
    handleFilenameCaseSensitive: false,
    encryptedCouchDBConnection: "",
    encryptedPassphrase: "",
    configPassphraseStore: "",
    encryptedIdDerivationKey: "",
});

export async function generateSetupURIs() {
    const cases = [
        { name: "ascii", passphrase: "correct horse battery staple", settings: settings("synthetic-password-1"), seed: 0x1234567 },
        { name: "unicode", passphrase: "pässphrase 😀", settings: settings("pä😀ss"), seed: 0x7654321 },
        { name: "no-password", passphrase: "x", settings: settings(""), seed: 0x0badf00d },
    ];
    const out = [];
    const real = webcrypto.getRandomValues.bind(webcrypto);
    for (const c of cases) {
        globalThis.crypto.getRandomValues = seeded(c.seed);
        let uri;
        try {
            // The PBKDF2 salt is drawn once per session (and kept), the HKDF
            // salt and the IV for every URI; all of them are read back below.
            uri = await encodeSettingsToSetupURI(c.settings, c.passphrase);
        } finally {
            globalThis.crypto.getRandomValues = real;
        }
        const payload = Buffer.from(decodeURIComponent(uri.trim().slice("obsidian://setuplivesync?settings=".length)).slice(2), "base64");
        const decoded = await decodeSettingsFromSetupURI(uri, c.passphrase);
        for (const [k, v] of Object.entries(c.settings)) {
            if (decoded[k] !== v) throw new Error(`${c.name}: ${k} did not survive the round trip`);
        }
        out.push({
            name: c.name,
            passphrase: c.passphrase,
            // What was encrypted: the settings as the encoder serialised them.
            json: await decryptWithEphemeralSalt(decodeURIComponent(uri.trim().slice("obsidian://setuplivesync?settings=".length)), c.passphrase),
            pbkdf2_salt: hex(payload.subarray(0, 32)),
            iv: hex(payload.subarray(32, 44)),
            hkdf_salt: hex(payload.subarray(44, 76)),
            uri,
        });
    }
    return out;
}
