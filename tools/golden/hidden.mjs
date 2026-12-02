// Hidden File Sync documents (`i:.obsidian/...`), as Self-hosted LiveSync
// 1.0.53 stores them through commonlib, for settings sync
// (crates/livesync-model/tests/golden_hidden.rs).
//
// What is commonlib's and what is the plugin's:
//   - commonlib: the ID (`path2id_base` on the `i:`-prefixed path, as
//     PathService.path2id passes it), `isPlainText`, and the document
//     `putDBEntry` puts (EntryManagerImpls.ts, putDBEntryInternal: the type
//     from the blob, the chunks, the fields of `newDoc`), and the metadata
//     `getDBEntryMetaByPath` reads back (readDBEntryMeta).
//   - the plugin (not in commonlib's npm package), restated here and cited:
//     CmdHiddenFileSync.ts of 1.0.53, loadBaseSaveData (the base of a new
//     file, ctime 0), storeInternalFileToDatabaseCore (the entry it saves),
//     deleteInternalFileOnDatabaseCore (the deletion it puts raw), and
//     loadFileWithInfo/readHiddenFileAuto (text for plain-text names, bytes
//     otherwise; FileAccessBase.adapterReadAuto).
// commonlib's put and get run against stubs of the database and the chunk
// store that record what they are given.
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { path2id_base, isPlainText, addPrefix } from "@vrtmrz/livesync-commonlib/compat/string_and_binary/path";
import { HashManager } from "@vrtmrz/livesync-commonlib/hashing";

const ICHeader = "i:";
// The plugin stamps a deletion with `new Date().getTime()`; fixed here.
export const DELETION_NOW = 1790000000000;
/** The ctime of the stored document an update goes over. */
export const PRIOR_CTIME = 1700000000000;
// The revision the stub database gives what it stores.
const STORED_REV = "1-" + "0".repeat(32);

export async function generateHidden(emit, pkgDir) {
    const dist = (p) => pathToFileURL(join(pkgDir, "dist", p)).href;
    const { putDBEntry, getDBEntryMetaByPath } = await import(dist("managers/EntryManager/EntryManagerImpls.js"));
    const { ContentSplitter } = await import(dist("ContentSplitter/ContentSplitters.js"));
    const { createBlob } = await import(dist("common/utils.js"));

    const cases = [];
    // path, content (text, or bytes), mtime
    const enc = new TextEncoder();
    const pretty = (v) => JSON.stringify(v, null, 2); // as Obsidian writes: two spaces, no newline
    const inputs = [
        [".obsidian/app.json", pretty({ alwaysUpdateLinks: true, promptDelete: false, vimMode: false })],
        [".obsidian/appearance.json", pretty({ theme: "obsidian", cssTheme: "Minimal", enabledCssSnippets: ["wide"] })],
        [".obsidian/community-plugins.json", pretty(["obsidian-livesync", "dataview", "folder-notes"])],
        [".obsidian/core-plugins.json", pretty({ "file-explorer": true, "global-search": true })],
        [".obsidian/Hotkeys.JSON", pretty({})],
        [".obsidian/empty.json", ""],
        [".obsidian/snippets/wide.css", ".markdown-preview-view { max-width: 100%; }\n"],
        [".obsidian/snippets/Æøå snippet.css", "/* æøå */\n"],
        [".obsidian/themes/Minimal/theme.css", "body { --x: 1; }\n".repeat(400)],
        [".obsidian/themes/Minimal/manifest.json", pretty({ name: "Minimal", version: "7.0.0" })],
        [".obsidian/plugins/dataview/main.js", "'use strict';\nmodule.exports = {};\n".repeat(300)],
        [".obsidian/plugins/dataview/manifest.json", pretty({ id: "dataview", name: "Dataview", isDesktopOnly: false })],
        [".obsidian/plugins/dataview/styles.css", ".dataview { color: red; }\n"],
        [".obsidian/plugins/dataview/data.json", pretty({ renderNullAs: "\\-", refreshInterval: 2500 })],
        [".obsidian/plugins/_under/data.json", pretty({ a: 1 })],
        [".obsidian/icon.png", Uint8Array.from({ length: 300 }, (_, i) => (i * 37) & 0xff)],
        [".obsidian/plugins/big/data.json", pretty({ items: Array.from({ length: 2000 }, (_, i) => ({ id: "i" + i, v: i })) })],
    ];

    for (const caseInsensitive of [true, false]) {
        const settings = {
            hashAlg: "xxhash64",
            encrypt: false,
            passphrase: "",
            usePathObfuscation: false,
            idDerivationVersion: 0,
            idDerivationKey: "",
            handleFilenameCaseSensitive: !caseInsensitive,
            syncInternalFiles: true,
            syncIgnoreRegEx: "",
            syncOnlyRegEx: "",
            chunkSplitterVersion: "v3-rabin-karp",
            customChunkSize: 60,
            minimumChunkSize: 20,
            disableWorkerForGeneratingChunks: true,
            pathNormalizationVersion: 0,
        };
        const settingService = { currentSettings: () => settings };
        const hashManager = new HashManager({ settingService });
        await hashManager.initialise();
        const splitter = new ContentSplitter({ settingService });
        const path2id = async (p) => await path2id_base(p, false, caseInsensitive);
        const host = {
            services: {
                setting: settingService,
                path: {
                    // PathService: the prefix is kept, the rest goes through path2id_base.
                    path2id: async (p, prefix) => await path2id(addPrefix(p, prefix ?? "")),
                    id2path: (id, entry) => (entry && entry.path ? entry.path : id),
                },
            },
        };
        const stored = new Map();
        const localDatabase = {
            get: async (id, opt) => {
                const d = stored.get(id);
                if (!d) throw Object.assign(new Error("missing"), { status: 404, reason: "missing" });
                return opt?.conflicts ? { ...d } : { ...d };
            },
            put: async (doc) => {
                const rev = STORED_REV;
                stored.set(doc._id, { ...doc, _rev: rev });
                return { ok: true, id: doc._id, rev };
            },
            allDocs: async () => ({ rows: [] }),
        };
        const chunks = [];
        const chunkManager = {
            transaction: async (f) => await f(),
            getChunkIDFromCache: () => false,
            getCachedChunk: () => undefined,
            write: async (buf) => {
                chunks.push(...buf);
                return { result: true, processed: { written: buf.length, cached: 0, duplicated: 0 } };
            },
        };
        const managers = { localDatabase, chunkManager, hashManager, splitter, log: () => {} };

        for (const [path, content, mtime = 1789000000000] of inputs) {
            stored.clear();
            const prefixed = addPrefix(path, ICHeader);
            const id = await host.services.path.path2id(prefixed, ICHeader);
            // readHiddenFileAuto: a string for plain-text names, bytes otherwise.
            const bytes = typeof content === "string" ? enc.encode(content) : content;
            const body = createBlob(isPlainText(path) ? new TextDecoder().decode(bytes) : bytes.buffer.slice(0));
            // loadBaseSaveData for a file the database does not have (CmdHiddenFileSync.ts 1698-1733).
            const baseData = {
                _id: id,
                data: [],
                path: prefixed,
                mtime: 0,
                ctime: 0,
                datatype: "newnote",
                children: [],
                size: 0,
                deleted: false,
                type: "newnote",
                eden: {},
            };
            // storeInternalFileToDatabaseCore (CmdHiddenFileSync.ts 1806-1814).
            const saveData = {
                ...baseData,
                data: body,
                mtime,
                size: bytes.length,
                children: [],
                deleted: false,
                type: baseData.datatype,
            };
            const ret = await putDBEntry(host, managers, saveData);
            if (!ret || !ret.ok) throw new Error(`putDBEntry refused ${path}`);
            const doc = stored.get(id);
            // deleteInternalFileOnDatabaseCore (CmdHiddenFileSync.ts 1919-1965, the entry at 1957): the
            // metadata read back with conflicts, then put raw with these fields.
            const meta = await getDBEntryMetaByPath(host, managers, prefixed, { conflicts: true }, true);
            if (!meta) throw new Error(`getDBEntryMetaByPath found nothing for ${path}`);
            const deletion = JSON.parse(
                JSON.stringify({
                    ...meta,
                    mtime: DELETION_NOW,
                    size: 0,
                    children: [],
                    deleted: true,
                    type: meta.datatype,
                })
            );
            // An update over a stored document of the other type with its own
            // ctime, as an older plugin left it: loadBaseSaveData returns the
            // stored entry (getDBEntry: its fields, datatype = its type), and
            // storeInternalFileToDatabaseCore spreads it (CmdHiddenFileSync.ts
            // 1806-1814); putDBEntry sets the type from the content blob and
            // keeps the ctime (EntryManagerImpls.ts 342-371).
            const priorType = doc.type === "plain" ? "newnote" : "plain";
            const prior = { ...doc, type: priorType, ctime: PRIOR_CTIME, _rev: STORED_REV };
            stored.set(id, prior);
            const baseU = { ...prior, data: [], datatype: prior.type };
            const saveU = {
                ...baseU,
                data: createBlob(isPlainText(path) ? new TextDecoder().decode(bytes) : bytes.buffer.slice(0)),
                mtime: mtime + 1000,
                size: bytes.length,
                children: [],
                deleted: false,
                type: baseU.datatype,
            };
            const retU = await putDBEntry(host, managers, saveU);
            if (!retU || !retU.ok) throw new Error(`putDBEntry refused the update of ${path}`);
            const updated = stored.get(id);
            cases.push({
                path,
                caseInsensitive,
                plainText: isPlainText(path),
                content: isPlainText(path) ? { text: new TextDecoder().decode(bytes) } : { base64: Buffer.from(bytes).toString("base64") },
                mtime,
                // As put (the stub's revision left out).
                doc: JSON.parse(JSON.stringify({ ...doc, _rev: undefined })),
                // `_rev` is the revision deleted (the stub's STORED_REV).
                deletion,
                // The update: over `{...doc, type: priorType, ctime: priorCtime}`.
                update: {
                    priorType,
                    priorCtime: PRIOR_CTIME,
                    mtime: mtime + 1000,
                    doc: JSON.parse(JSON.stringify({ ...updated, _rev: undefined })),
                },
            });
        }
    }
    emit("hidden_docs.json", cases, { deletionNow: DELETION_NOW, storedRev: STORED_REV, priorCtime: PRIOR_CTIME });
}
