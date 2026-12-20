# AGENTS.md

Build, test and safety rules for this repo. Project docs (spec, research, findings, handoffs) live outside the repo.

## Gate

Everything below must pass before a commit:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

On Windows, clone with `core.autocrlf` off (`git clone -c core.autocrlf=false ...`): the golden vectors and fixtures are compared byte for byte. The gate is the same there; tests of what Windows does not have (the system service, the shell installer, systemd's notification socket) are `cfg(unix)`, each with the reason, and Windows has its own twins (the named pipe, the logon task).

Some tests need what only an ordinary user meets: a folder or file this user is kept out of (`testutil::make_unreadable`, `make_read_only`), and a Recycle Bin that keeps what the shell sends it. Root, and an administrator whose backup and restore privileges are on (GitHub's Windows runners), get past the denials, so each such test first checks that its denial holds. When it does not, the test prints `SKIPPED <test>: <why>` past the harness's capture and passes, unless `LSYNC_TEST_REQUIRE_DENY=1` (or `LSYNC_TEST_REQUIRE_RECYCLE_BIN=1` for the Recycle Bin) is set: then it fails with that reason. Set both when you run the gate as an ordinary user, so those tests run; CI sets neither.

`cargo test` needs no network or database. The engine tests run against an in-process mock CouchDB with revision trees (`crates/livesync-engine/tests/common`). The golden tests read `fixtures/golden/*.json`, including the splitter vectors.

## Golden vectors

`fixtures/golden/` is generated. Don't edit it by hand. To regenerate it from the pinned commonlib (a bump does this itself, below):

```sh
cd tools/golden
npm ci --ignore-scripts          # the commonlib and matcher versions of upstream.env (package.json)
node generate.mjs ../../fixtures/golden   # refuses packages other than the pin
```

`overrides` in `tools/golden/package.json` pins commonlib's matcher dependencies (`minimatch`, `@isaacs/nonrecursive-glob-match`, `brace-expansion`) to what commonlib resolves to in the `package-lock.json` of the pinned release, so the ignore vectors are what that plugin and CLI do. The golden tests compare each fixture's recorded versions with the pin (`livesync_model::upstream`). A bump can change upstream's merge results; the merge corpus test then says which cases differ.

## Bumping upstream

`upstream.env` is the single source of truth for the upstream release lsync is built and tested against: the plugin and CLI release tag (`PLUGIN_RELEASE`), the commonlib that release pins, the octagonal-wheels that commonlib pins and the glob matcher it resolves to. Everything else derives from it or is checked against it:

- Rust reads it at compile time (`crates/livesync-model/build.rs` -> `livesync_model::upstream`): `TESTED_PLUGIN_VERSION`, the version every refusal names, and the golden tests' version checks.
- Scripts ask `scripts/upstream.sh` (`get KEY`, `cli`, `ref`, `ls`): `scripts/interop.sh`, `scripts/testbed/testbed.sh`, `scripts/bench/*` and the weekly workflow run the official CLI of the pinned release, built on first use. `LSYNC_CLI_JS` (a CLI build) or `LSYNC_UPSTREAM_TAG` (another release) override it, and every override is announced in the output.
- `tools/golden/generate.mjs` refuses to generate from packages other than the pin.

To move to a new release (default: the latest; `--dry-run` shows what would change):

```sh
scripts/bump-upstream.sh [TAG]
```

It derives the versions from the release's own `package.json` and `package-lock.json`, writes `upstream.env` and `tools/golden/package.json`, installs (lockfile), regenerates `fixtures/golden`, rewrites the pin markers in the docs, fetches the reference source and builds the CLI, and then gives a verdict and prints what is left: the gate, `scripts/interop.sh` and the notes in `COMPATIBILITY.md`. It is safe to re-run and never commits.

- **The verdict** says whether there is anything to read. A bump is *mechanical* when no fixture's content moved beyond its version stamp and none of the upstream files that define what is stored differs between the two releases (`scripts/upstream-watch.sh OLD NEW`, over the list in `scripts/upstream-watch.paths`: settings and their defaults, tweaks, document types, the feature list, IDs, encryption). Otherwise it *needs reading*, and the output shows what: the moved fixtures and the diffs of the watched files. A `livesync-commonlib` minor version is a change to its TypeScript API, not to what is stored; 1.0.49 to 1.0.53 (commonlib 0.4.3 to 0.8.1) stored nothing differently.
- **A moved fixture** has one of three causes: upstream computes something differently (port it; never edit fixtures), upstream only reports it differently (an error's name: no port), or the generator's stand-ins for upstream's internals no longer fit (fix `tools/golden/*.mjs`). The merge vectors run `ConflictManager` against stubs of its database and managers; when commonlib asks more of them, every merge quietly becomes "no automatic merge". The generator's merge canaries stop that with a message; many results turning `null` at once is the same thing.
- **The watch list** holds declarations only, by their path in the pinned release. When upstream moves a listed file the watch says so (and the bump needs reading); list the new path in the commit that moves the pin. Logic is not listed: the vectors and the interop scenarios cover it.
- **Node.** The vectors are generated with the node at hand (CI: 24.x). Nothing recorded may depend on its version: an error from the runtime's WebCrypto is recorded by name only.

The gate test `crates/livesync-model/tests/upstream_pin.rs` fails, naming the file, when any of these disagree with the pin: `tools/golden/package.json` and its lockfile (as node would resolve each package), the versions recorded in `fixtures/golden/*.json`, the tested-versions table in `COMPATIBILITY.md`, the pin markers in `README.md`, `AGENTS.md` and `COMPATIBILITY.md`, and the scripts and workflow (no version defaults, no unversioned reference checkout, the CLI from `scripts/upstream.sh`).

- **Pins and history.** In the docs a version that states the pin is written after a hidden marker, `<!--pin:KEY-->VALUE`; the bump rewrites those, and the test fails on a version right after "pinned to", "tested against" or "known to work" without one. Every other version is history ("new in 1.0.46", "unchanged since 0.2.1") and stays. Prefer pointing at `upstream.env` to repeating a number.
- **Cite by the pinned version.** Code and docs that describe upstream behaviour cite the release it was read or checked in (the pin at the time), e.g. "commonlib 0.4.3 `isValidChunk`"; read it in the pinned reference source, not in an older checkout.
- **Reference source, one folder per release**, under `~/code/ref` (`LSYNC_REF_DIR` overrides): `obsidian-livesync-<tag>` (the release, with its CLI and the plug-in built), `livesync-commonlib-<version>` (its tag) and `octagonal-wheels-<version>` (the npm package). `scripts/upstream.sh ref` fetches those of the pin. Each is built aside and renamed into place, then never changed, so a bump never touches files another session uses; `scripts/upstream.sh ls` lists them, and old ones are removed by hand. The unversioned `~/code/ref/obsidian-livesync` and `~/code/ref/livesync-commonlib` checkouts are not used by any script.

## Android app (APK)

```sh
scripts/build-apk.sh             # -> dist/livesync-android-<version>.apk + .sha256
```

It builds `livesync-ffi` for `arm64-v8a` (cargo-ndk, API 30) and for the host, generates the Kotlin bindings with the workspace's `uniffi-bindgen` into `android/app/build/generated/` (never committed), then runs Gradle: `testReleaseUnitTest` (including `CoreBindingTest`, which loads the host build of the core through the generated bindings and cannot be skipped here), `lintRelease` (no errors allowed) and `assembleRelease`. That is the Android gate; run it after any change under `android/` or `crates/livesync-ffi`. `--skip-checks` builds only.

- Toolchain: Android SDK at `$ANDROID_HOME` (default `~/Android/Sdk`) with platform 35, build-tools 35.0.0 and NDK r29; JDK 21 from mise (`LIVESYNC_JAVA_HOME` overrides; Gradle 8.14 does not run on JDK 27). Gradle comes from the wrapper (checksum-pinned).
- Signing: the sideload keystore lives in `~/.config/livesync-android/` (`sideload.jks` and `sideload.properties`, both 0600), created by the script on first use. Never commit them; `LIVESYNC_SIGNING` points at another properties file.
- `cargo test -p livesync-ffi` runs the FFI host against the engine's mock CouchDB. The opt-in `devdb` test runs it against the dev container (read-only, asserts `update_seq` did not move): `source scripts/dev-env.sh && cargo test --release -p livesync-ffi --test devdb -- --ignored`.

## Android (Termux) build

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk
# NDK: ~/Android/Sdk/cmdline-tools/latest/bin/sdkmanager "ndk;29.0.14206865"
scripts/build-android.sh         # -> target/aarch64-linux-android/release/lsync
```

The binary links only `libc`, `libm` and `libdl`. TLS is rustls with bundled webpki roots, so it needs no JVM and no platform verifier.

## CI and releasing

`.github/workflows/ci.yml` runs the gate on Linux, macOS and Windows (where it also packs and runs the Windows `.zip`), the Android gate (`scripts/build-apk.sh --unsigned`) and the universal macOS binary (both architectures, `scripts/ci/macos-universal.sh`, then `install.sh` from the built archives) on every push and PR.

`.github/workflows/upstream-interop.yml` runs `scripts/interop.sh` weekly (and by hand: `gh workflow run upstream-interop.yml [-f tag=<release>]`) against the official CLI of the pinned release and, when upstream has a newer one, of that release too (built by `scripts/upstream.sh cli`), on a throwaway CouchDB service container published on 127.0.0.1:8411 and set up by `scripts/ci/couchdb-init.sh`. A newer upstream release alone fails nothing: the bump job then runs `scripts/bump-upstream.sh --check <release>` and `cargo test` in its own checkout, and fails only when the move is not mechanical ("Bumping upstream"), with the moved fixtures and the watched diffs in its summary. So a red run always has something to read, and a green one that notes a newer release means `scripts/bump-upstream.sh` is all it takes. It publishes nothing. To try another release locally: `LSYNC_UPSTREAM_TAG=<tag> scripts/interop.sh` (it builds that release into its own reference folder and says it is not the pin).

A release is a pushed tag; `.github/workflows/release.yml` does the rest:

```sh
git tag -a v0.2.0 -m "v0.2.0" && git push origin v0.2.0
gh run watch "$(gh run list -w Release -L1 --json databaseId -q '.[0].databaseId')"
```

- Tags are `v<major>.<minor>.<patch>[-<pre>]`; a `-<pre>` tag makes a pre-release. The APK's versionName is the tag without `v`; its versionCode is `VERSION_CODE_BASE` (in the workflow) plus the workflow's run number, so it rises with every run. Only ever raise the base; renaming the workflow file resets the run number.
- Assets: `livesync-android-<version>.apk` (signed with the sideload key), `lsync-<version>-<target>.tar.gz` for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`, `x86_64-apple-darwin`, `universal-apple-darwin` (lipo of the two) and `aarch64-linux-android` (Termux), `lsync-<version>-x86_64-pc-windows-msvc.zip` (with `lsync.exe`, its C runtime linked in by `.cargo/config.toml`), `install.sh`, `SHA256SUMS`, notes with the commits since the previous tag. Each archive holds `lsync-<version>-<target>/` with `lsync`, `README.md`, the licences and `NOTICE` (`scripts/ci/pack-cli.sh`); `install.sh`, `pkg/` and the Docker build rely on that layout.
- After a release, the AUR package, the Homebrew formula and the Docker image are published by hand from `pkg/` (`pkg/README.md`): `pkg/fill.sh` fills the templates' version and checksums from the release's `SHA256SUMS`. `crates/lsync/tests/packaging.rs` runs `install.sh` and `fill.sh` on a fake release in the gate.
- Signing comes from repository secrets `SIDELOAD_KEYSTORE_BASE64`, `SIDELOAD_STORE_PASSWORD`, `SIDELOAD_KEY_PASSWORD` (and optional `SIDELOAD_KEY_ALIAS`, default `livesync`); the optional repository variable `SIDELOAD_CERT_SHA256` pins the signer. A tag push without them fails; it is never released unsigned.
- `gh workflow run release.yml -f version=0.0.0-ci-test` builds the same assets into a draft release (unsigned when the secrets are missing) without creating a tag. Delete it afterwards: `gh release delete v0.0.0-ci-test --yes`.
- A hand build with `scripts/build-apk.sh` uses the commit count as versionCode, which is below every CI release: set `LIVESYNC_VERSION_CODE` above the installed one to install it over a release.

## Dev database: rules

- **Never connect to the real CouchDB (port 8410).** Development uses only the dev container `lsync-dev-couchdb` at `127.0.0.1:8411`. Its credentials are in `~/.config/livesync-android/dev.env`.
- **Writes go to throwaway databases only.** `vault-copy` on the dev container is a copy of the real vault: read it, or copy it for rebuild realism, but never sync two-way against it. The interop script (`scripts/interop.sh`) creates and drops its own `lsync-it-*` databases.
- `source scripts/dev-env.sh` maps the dev credentials to `LSYNC_*` variables and refuses anything on port 8410.
- Credentials never go into the repo, test fixtures or commit messages.
- `lsync pull` and `lsync daemon --pull-only` (`Engine::pull_once`, `Engine::daemon_pull_only`) never write to the remote: no document writes and no milestone registration. The mock-server tests assert it. Writes happen only in `sync`, `fetch` and the two-way `daemon`.
- **The real database and the live desktop vault are used only through the testbed's snapshot** (below). A field check against the real database, when a phase's exit calls for one, is a deliberate step: run the nightly backup first (`systemctl --user start livesync-backup.service`) and check that it verified, then use a scoped vault folder of its own. Never point a test at the live desktop vault itself.

## Desktop testbed

The desktop and server work is built and checked here, on this machine (`scripts/testbed/testbed.sh`):

```sh
scripts/testbed/testbed.sh up                                   # start the dev container (it survives reboots)
scripts/testbed/testbed.sh new t1 --machines a,b                # tb-t1, initialised by the pinned official CLI
scripts/testbed/testbed.sh new big --from snapshot --adopt a    # a clone of the real database (about 70 s for 440k docs);
                                                                # machine a starts from the matching folder
scripts/testbed/testbed.sh run t1 a sync                        # target/release/lsync as machine a
eval "$(scripts/testbed/testbed.sh env t1 b)"                   # this shell as machine b
scripts/testbed/testbed.sh cli t1 ls                            # the official CLI as another node of t1
scripts/testbed/testbed.sh status
scripts/testbed/testbed.sh drop t1
```

- **Machines.** Each has its own vault, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `LSYNC_RUNTIME_DIR` under `~/scratch/lsync-testbed/<name>/<machine>/`, and no `LSYNC_*` variable leaks in. Two machines, and later two `lsync serve`, run side by side without touching any real config or service. `lsync serve` and the control socket must honour `LSYNC_RUNTIME_DIR`.
- **The snapshot.** `real-snap` is a read-only copy of the real database; `~/scratch/lsync-testbed/real-copy` is the matching vault folder (minus the LiveSync plugin's folder, which holds credentials).
  - Clone it with `new … --from snapshot`; never write to `real-snap` itself.
  - `snapshot --force` re-takes both. It is the one command that reads the real server and the desktop vault, and only reads them. Run the nightly backup first.
  - Which folder and database: `~/.config/livesync-android/testbed.env` (`TESTBED_SOURCE_VAULT`, optionally `REAL_DB`), outside the repo.
- **The official CLI** is the pinned release's (`scripts/upstream.sh cli`). A new empty database gets `pathNormalizationVersion` 0 from it, the path identity lsync syncs (a CLI from 1.0.46 on would otherwise set up NFC path identity, which lsync refuses).
- **Limits.** Writes go only to `tb-*` databases on the dev container and only under `~/scratch/lsync-testbed`. Keep vault folders there, never in `/tmp`, which is tmpfs.

## Windows field check

Run on 2026-12-20 on Windows 11 (x86_64, NTFS, a user without admin rights) against a real CouchDB, with oma's lsync (Linux, `main` at 735090d) as the other device. The databases were set up by the official CLI with `pathNormalizationVersion` 0: one plain, one end-to-end encrypted (V2, no path obfuscation). Each Windows "device" had its own `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `LSYNC_RUNTIME_DIR`, as in the testbed. Files were compared by `find . -type f ! -path './.*' -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum` on both sides (`sha256sum -t` in Git Bash, for the same format).

| # | Scenario | Result |
|---|---|---|
| 1 | First push of a 31-file vault (21 notes, 21 of them CRLF) to an empty plain database; oma pulls into an empty folder; a second Windows device pulls too | 21 notes, the same digest on all three; CRLF kept; `.obsidian/` and `.gitignore` stay out |
| 2 | Both ways, with the service running from its logon task: an edit, a new note in a new folder, a delete, a move into a folder; from Windows a 287-character path; from oma `spm?.md`, `a:b.md`, `CON.md`, `punktum.`, `mellomrom.md ` (trailing space), `#tag.md` | All changes on every device, byte for byte; the five names Windows cannot hold are skipped there with their reasons in `lsync status`; `#tag.md` syncs; the long path syncs both ways |
| 3 | Conflicts both ways (one side paused while both edit the same note), and case-only renames both ways | Each side keeps its edit and lists the conflict; a case-only rename is not sent from Windows, and one from oma keeps the old spelling on Windows, as on every case-insensitive volume (README, Windows) |
| 4 | The encrypted database from a Windows device whose password and passphrase are in the Credential Manager: first push, then edits, a new note with ÆØÅ and a delete both ways | The same digest on both sides |
| 5 | The service: `lsync serve` killed (as a crash), then `service uninstall` and `install` | The supervisor started it again after 10 s; uninstall stopped it through its stop event ("a stop request: shutting down") and removed the task; the new install ran at once |
| 6 | `lsync doctor` with the service installed | Every check ok: the config, the file store and the Credential Manager, the vault folder, the task, the running service and its pipe |
| 7 | The mass-delete stop: 21 of 24 notes deleted on a device, then `lsync sync` | Exit 3 with the stop in `status`, nothing deleted on the server; restoring the files cleared it |

Found and fixed on the way: a folder past the Win32 path limit could not be watched (it synced only on the 15-minute rescan; `a92c65b`), and the supervisor's log lines were in local time beside `lsync serve`'s UTC (`789041f`). Not exercised: an actual sign-out and sign-in, since the session running the check could not sign out. The task's logon trigger was registered and the task started as Task Scheduler starts it (`schtasks /Run`), but the trigger was not seen to fire at a sign-in. The stop at sign-out and shutdown was not seen at a real sign-out either. It does not come as the console's logoff event, which Windows withholds from a program that has loaded user32 (lsync has, with shell32): a hidden top-level window of the supervisor and of `lsync serve` gets `WM_ENDSESSION`, sets the stop event and holds the end up to 4 s until the stop is done. A test sends that message to a running `lsync serve`, which then stops cleanly and exits 0.

## Interop check against the official CLI

Not part of the gate (it needs the dev container and node), but run it after any change to the engine:

```sh
scripts/interop.sh                 # every scenario; drops its throwaway database
KEEP=1 ONLY="S4 S6" scripts/interop.sh
```

It creates `lsync-it-<run>` on the dev container, drives the official CLI (run with `node` directly) and `lsync` through the M2 scenarios, and prints PASS/FAIL lines. It refuses any URL other than `127.0.0.1:8411`.

The official CLI is the pinned release's (`upstream.env`), from its reference folder, built on first use by `scripts/upstream.sh cli`. `LSYNC_UPSTREAM_TAG=<tag>` runs another release (built into its own folder) and `LSYNC_CLI_JS=<dist/index.cjs>` a given build; both are announced, and the run's header line says whether the CLI is the pinned release.

## Benchmark against the official clients

Not part of the gate. `scripts/bench/` compares lsync with the official LiveSync CLI and the official plug-in (in a throwaway, headless Obsidian) on clones of one snapshot of the real database, with the phone's folder excludes:

```sh
scripts/bench/snapshot.sh          # once: copy the real `vault` into bench-snap on the dev container
scripts/bench/run.sh --reps 3      # cold sync, catch-up, idle, live latency -> $BENCH_WORK/results.jsonl
python3 scripts/bench/summarise.py "$BENCH_WORK"
```

- `snapshot.sh` is the one script allowed to touch port 8410, and only to read: the dev container replicates from it with `use_checkpoints: false` (nothing is written to the source) and the `_local` LiveSync docs are copied with GETs.
- Every run writes to its own `bench-*` clone on the dev container, re-cloned for each repetition.
- lsync runs as the `lsync-bench` systemd user unit (`scripts/bench/install-unit.sh` installs it, never enables it; profile in `~/.config/lsync/bench.toml`, mode 0600).
- The official CLI and the plug-in contender are the pinned release's (`scripts/upstream.sh cli` builds both into the release's reference folder, which the plug-in driver runs from). The plug-in contender also needs an extracted Obsidian AppImage at `~/scratch/lsync-bench/obsidian/squashfs-root` (`OBSIDIAN_DIR` overrides). It uses its own `--user-data-dir`, HOME and remote-debugging port (9333, never 9222).
- `run.sh` turns on CORS on the dev container (the same origins as the real server), which the plug-in needs.

## End-to-end check against the dev database

```sh
cargo build --release
source scripts/dev-env.sh
export LSYNC_VAULT=/tmp/lsync-e2e/vault LSYNC_STATE_DIR=/tmp/lsync-e2e/state
./target/release/lsync connect
./target/release/lsync pull --json
scripts/verify-against-vault.py /tmp/lsync-e2e/vault --reference <desktop-vault> --index /tmp/lsync-e2e/state/index.sqlite
```

`verify-against-vault.py` only reads the reference vault (`--reference`, required). It explains differences by:

- the reference file changing after the copy time;
- the reference vault's `.gitignore`, which the desktop LiveSync node uses as ignore file;
- symlinks;
- conflicted documents.
