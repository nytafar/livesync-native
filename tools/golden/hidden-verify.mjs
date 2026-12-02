// Upstream reads what lsync pushed for settings sync. Opt-in, outside the gate:
//
//   LSYNC_HIDDEN_EXPORT=$PWD/target/hidden-export.json \
//     cargo test -p livesync-engine --test settings -- --ignored hidden_export
//   node tools/golden/hidden-verify.mjs target/hidden-export.json
//
// The export holds the `i:` documents lsync wrote on the mock CouchDB (a JSON
// file, a text file, a binary, an update over a document an older plugin
// stored as `plain`, and a deletion) with their chunks. Each is read as the
// plugin's Hidden File Sync reads one: commonlib's `getDBEntryMetaByPath`
// (deleted ones included) and `getDBEntryFromMeta`, then `readContent`
// (CmdHiddenFileSync.ts 2131), and must give the same type, deleted state
// and bytes lsync started from.
import { readFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { setGlobalLogFunction } from "octagonal-wheels/common/logger";

const here = dirname(fileURLToPath(import.meta.url));
const pkgDir = join(here, "node_modules", "@vrtmrz", "livesync-commonlib");
const dist = (p) => import(pathToFileURL(join(pkgDir, "dist", p)).href);
const { getDBEntryMetaByPath, getDBEntryFromMeta } = await dist("managers/EntryManager/EntryManagerImpls.js");
const { readContent } = await dist("common/utils.js");
const { path2id_base, addPrefix } = await dist("string_and_binary/path.js");
const version = JSON.parse(readFileSync(join(pkgDir, "package.json"), "utf8")).version;

setGlobalLogFunction(() => {});
const file = process.argv[2];
if (!file) {
    console.error("usage: node hidden-verify.mjs <export.json>");
    process.exit(2);
}
const x = JSON.parse(readFileSync(file, "utf8"));
console.log(`commonlib ${version}`);

const settings = {
    hashAlg: "xxhash64",
    encrypt: false,
    passphrase: "",
    usePathObfuscation: false,
    handleFilenameCaseSensitive: !x.caseInsensitive,
    syncInternalFiles: true,
    syncIgnoreRegEx: "",
    syncOnlyRegEx: "",
    readChunksOnline: false,
    useOnlyLocalChunk: true,
    pathNormalizationVersion: 0,
};
const host = {
    services: {
        setting: { currentSettings: () => settings },
        path: {
            path2id: async (p, prefix) => await path2id_base(addPrefix(p, prefix ?? ""), false, x.caseInsensitive),
            id2path: (id, entry) => (entry && entry.path ? entry.path : id),
        },
    },
};
const localDatabase = {
    get: async (id) => {
        const d = x.docs[id];
        if (!d) throw Object.assign(new Error("missing"), { status: 404, reason: "missing" });
        return structuredClone(d);
    },
};
const chunkManager = {
    read: async (ids) => ids.map((id) => (id in x.chunks ? { _id: id, data: x.chunks[id], type: "leaf" } : false)),
};
const managers = { localDatabase, chunkManager, log: () => {} };

let failed = 0;
const report = (ok, what, detail = "") => {
    if (!ok) failed++;
    console.log(`${ok ? "PASS" : "FAIL"} ${what}${detail ? ": " + detail : ""}`);
};
for (const e of x.expected) {
    const what = e.path;
    try {
        const meta = await getDBEntryMetaByPath(host, managers, addPrefix(e.path, "i:"), undefined, true);
        if (!meta) {
            report(false, what, "not found");
            continue;
        }
        if (meta.type !== e.type) {
            report(false, what, `type ${meta.type}, expected ${e.type}`);
            continue;
        }
        if (Boolean(meta.deleted) !== e.deleted) {
            report(false, what, `deleted ${meta.deleted}, expected ${e.deleted}`);
            continue;
        }
        if (e.deleted) {
            report(true, `${what} (deleted)`);
            continue;
        }
        const doc = await getDBEntryFromMeta(host, managers, meta);
        const content = readContent(doc);
        const bytes = typeof content === "string" ? Buffer.from(content, "utf8") : Buffer.from(new Uint8Array(content));
        const want = Buffer.from(e.base64, "base64");
        report(bytes.equals(want), `${what} (${e.type}, ${want.length} bytes)`, bytes.equals(want) ? "" : `got ${bytes.length} bytes`);
    } catch (err) {
        report(false, what, String(err));
    }
}
console.log(failed ? `${failed} failed` : "all passed");
process.exit(failed ? 1 : 0);
