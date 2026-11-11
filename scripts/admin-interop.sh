#!/usr/bin/env bash
# `lsync admin` against the dev CouchDB container (127.0.0.1:8411, never
# 8410), with the official LiveSync CLI as the other client. Every user and
# database it makes is named lsync-adm-<run>-* and removed at the end.
#
#   scripts/admin-interop.sh           # build lsync, run every check, clean up
#   KEEP=1 scripts/admin-interop.sh    # keep the users, the vault and the work folder
#
# Needs: node, the official CLI at $LSYNC_CLI_JS (default
# ~/code/ref/obsidian-livesync/src/apps/cli/dist/index.cjs; a 1.0.46 or later
# build also checks the path identity rules), python3, curl, and
# ~/.config/livesync-android/dev.env (see scripts/dev-env.sh). The dev
# credentials are a server admin's; they become LSYNC_ADMIN_* here.
#
# Checks:
#   A1  doctor reads the server; create, its repeat (unchanged) and another
#       owner (exit 7); the vault is closed and lsync's gate takes it
#   A2  a file goes from lsync to the official CLI (set up from the vault's
#       setup URI) and back; the database keeps generation 12, no features
#   A3  the official CLI from its own defaults (path identity 1 from 1.0.46)
#       fetching the vault adopts path identity 0; set to 1 by hand, it is
#       refused and claims nothing
#   A4  a second user cannot open the vault before `share`, can after, and
#       cannot again after `unshare`
#   A5  `user rm` refuses the owner; `vault rm` and `user rm` clean up
set -euo pipefail
cd "$(dirname "$0")/.."
REPO=$PWD
# shellcheck source=/dev/null
source scripts/dev-env.sh
case "$LSYNC_URL" in
  http://127.0.0.1:8411 | http://127.0.0.1:8411/ | http://localhost:8411 | http://localhost:8411/) ;;
  *) echo "refusing: admin-interop runs only against the dev container on 127.0.0.1:8411" >&2; exit 1 ;;
esac
CLI_JS=${LSYNC_CLI_JS:-$HOME/code/ref/obsidian-livesync/src/apps/cli/dist/index.cjs}
[[ -f "$CLI_JS" ]] || { echo "official CLI not found at $CLI_JS" >&2; exit 1; }
cargo build --release -q -p lsync
BIN=$REPO/target/release/lsync

URL=${LSYNC_URL%/}
export LSYNC_ADMIN_URL=$URL LSYNC_ADMIN_USER=$LSYNC_USER LSYNC_ADMIN_PASSWORD=$LSYNC_PASSWORD
# Nothing of the dev vault's sync settings reaches lsync below but what each call gives.
unset LSYNC_URL LSYNC_DB LSYNC_USER LSYNC_PASSWORD LSYNC_IGNORE_REGEX

RUN="$(date +%s)-$RANDOM"
P="lsync-adm-$RUN"
DB=$P
UA=$P-a
UB=$P-b
W=$(mktemp -d /tmp/lsync-adm.XXXXXX)
export LSYNC_RUNTIME_DIR="$W/run"
RESULTS="$W/results.txt"
PASS=0
FAIL=0

adm() { "$BIN" admin "$@"; }
log() { echo "$*" | tee -a "$RESULTS"; }
ok() { PASS=$((PASS + 1)); log "  PASS $*"; }
bad() { FAIL=$((FAIL + 1)); log "  FAIL $*"; }
check() { local what=$1; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
jfield() { python3 -c 'import json,sys; d=json.load(sys.stdin); print(json.dumps(eval("d"+sys.argv[1])))' "$1"; }
# A Python expression over the JSON document `d` on stdin.
jexpr() { python3 -c 'import json,sys; d=json.load(sys.stdin); print(json.dumps(eval(sys.argv[1])))' "$@"; }
couch() { curl -sS -u "$LSYNC_ADMIN_USER:$LSYNC_ADMIN_PASSWORD" "$@"; }
status_as() { curl -sS -o /dev/null -w '%{http_code}' -u "$1:$2" "$URL/$DB"; }

cleanup() {
  local rc=$?
  echo
  echo "passed $PASS, failed $FAIL (prefix $P, work folder $W)" | tee -a "$RESULTS"
  if [[ "${KEEP:-0}" != 1 ]]; then
    adm vault rm "$DB" --yes "$DB" >/dev/null 2>&1 || true
    adm user rm "$UB" --yes "$UB" >/dev/null 2>&1 || true
    adm user rm "$UA" --yes "$UA" >/dev/null 2>&1 || true
    # Whatever a failed run left under the prefix.
    for d in $(couch "$URL/_all_dbs" | python3 -c 'import json,sys; print(" ".join(d for d in json.load(sys.stdin) if d.startswith(sys.argv[1])))' "$P"); do
      couch -X DELETE "$URL/$d" >/dev/null || true
    done
    [[ "$W" == /tmp/lsync-adm.* ]] && rm -rf -- "$W"
  fi
  exit $rc
}
trap cleanup EXIT

# lsync as a user of the vault, in its own folder, config and state.
ls_as() { # ls_as <tag> <user> <password> ARGS...
  local tag=$1 user=$2 pw=$3 rc=0; shift 3
  LSYNC_URL=$URL LSYNC_DB=$DB LSYNC_USER=$user LSYNC_PASSWORD=$pw LSYNC_VAULT=$W/vault-$tag \
    LSYNC_STATE_DIR=$W/state-$tag LSYNC_CONFIG=$W/$tag.toml LSYNC_DEVICE_NAME=admin-it-$tag \
    "$BIN" "$@" >>"$W/lsync-$tag.out" 2>>"$W/lsync-$tag.log" || rc=$?
  [[ $rc == 0 || $rc == 3 ]] || return $rc
}
# The official CLI on its own PouchDB and settings.
cli() { local n=$1; shift; node "$CLI_JS" "$W/cli-$n/db" --settings "$W/cli-$n/settings.json" --vault "$W/cli-$n/vault" "$@" 2>>"$W/cli-$n.log"; }
cli_cat() { cli "$1" cat "$2" | sed '/^\[CLIWatchAdapter\]/d'; }
version_doc() { couch "$URL/$DB/obsydian_livesync_version"; }
gen12_no_features() { [[ "$(version_doc | jexpr '[d.get("version"), "used_features" in d]')" == "[12, false]" ]]; }
file_is() { [[ -f "$1" && "$(cat "$1")" == "$2" ]]; }

CLI_VERSION=$(node -p 'require(process.argv[1]).version' "$(dirname "$CLI_JS")/../package.json" 2>/dev/null || echo '?')
log "== admin interop $RUN: lsync $(git rev-parse --short HEAD) vs official CLI $CLI_VERSION, prefix $P"

# --- A1 ------------------------------------------------------------------------
log "A1 doctor, users, create"
rc=0; adm doctor --json >"$W/doctor.json" || rc=$?
check "doctor reads the server (exit $rc: 0 all good, 3 something to fix)" test "$rc" -eq 0 -o "$rc" -eq 3
log "    doctor: $(jfield '["wrong"]' <"$W/doctor.json") setting(s) wrong"
PW_A=$(adm user add "$UA" --json | jfield '["password"]' | tr -d '"')
check "user add generated a password" test "${#PW_A}" -eq 24
PW_B="b-$RANDOM-$RANDOM-pw"
printf '%s\n' "$PW_B" | adm user add "$UB" --password-stdin >/dev/null
check "user add again is unchanged" test "$(adm user add "$UA" --json | jfield '["result"]')" == '"unchanged"'
check "vault create --dry-run sends nothing" bash -c "'$BIN' admin vault create '$DB' --owner '$UA' --dry-run >/dev/null && [[ \$(curl -sS -o /dev/null -w '%{http_code}' -u '$LSYNC_ADMIN_USER:$LSYNC_ADMIN_PASSWORD' '$URL/$DB') == 404 ]]"
check "vault create" test "$(adm vault create "$DB" --owner "$UA" --json | jfield '["result"]')" == '"created"'
check "vault create again is unchanged" test "$(adm vault create "$DB" --owner "$UA" --json | jfield '["result"]')" == '"unchanged"'
rc=0; adm vault create "$DB" --owner "$UB" >/dev/null 2>&1 || rc=$?
check "vault create with another owner exits 7" test "$rc" -eq 7
ls_line=$(adm vault ls --json | python3 -c 'import json,sys; print(json.dumps([v for v in json.load(sys.stdin)["vaults"] if v["name"]==sys.argv[1]][0]))' "$DB")
check "vault ls: owner, members, closed, a LiveSync database lsync takes" \
  test "$(jexpr '[d["owner"], d["members"], d["open"], d["lsync"]]' <<<"$ls_line")" == "[\"$UA\", [\"$UA\"], false, \"yes\"]"
check "lsync's gate takes it, as its owner" ls_as a "$UA" "$PW_A" connect

# --- A2 ------------------------------------------------------------------------
log "A2 lsync -> the official CLI (from the setup URI) -> lsync"
mkdir -p "$W/vault-a/notes"
printf 'from lsync æøå\n' >"$W/vault-a/notes/from-lsync.md"
check "lsync syncs the new vault" ls_as a "$UA" "$PW_A" sync
SETUP=$(PW_A=$PW_A adm vault setup-uri "$DB" --for "$UA" --password-env PW_A --json)
URI=$(jfield '["uri"]' <<<"$SETUP" | tr -d '"')
PASSPHRASE=$(jfield '["passphrase"]' <<<"$SETUP" | tr -d '"')
check "setup-uri includes the password" test "$(jfield '["password_included"]' <<<"$SETUP")" == true
mkdir -p "$W/cli-1/db" "$W/cli-1/vault"
node "$CLI_JS" init-settings --force "$W/cli-1/settings.json" >>"$W/cli-1.log" 2>&1
check "the official CLI takes the setup URI" bash -c "printf '%s\n' '$PASSPHRASE' | node '$CLI_JS' '$W/cli-1/db' --settings '$W/cli-1/settings.json' --vault '$W/cli-1/vault' setup '$URI' >>'$W/cli-1.log' 2>&1"
# (The CLI keeps the connection encrypted in its settings; the transfers
# below show it is this vault's.)
check "  ... with path identity 0" test "$(jexpr 'd.get("pathNormalizationVersion", 0)' <"$W/cli-1/settings.json")" == 0
SETTINGS=$W/cli-1/settings.json node -e '
const fs = require("fs"); const p = process.env.SETTINGS; const d = JSON.parse(fs.readFileSync(p, "utf8"));
Object.assign(d, { liveSync: false, syncOnStart: false, syncOnSave: false });
fs.writeFileSync(p, JSON.stringify(d, null, 2), { mode: 0o600 });'
cli 1 sync >/dev/null || true
check "lsync's file arrives in the official CLI" test "$(cli_cat 1 notes/from-lsync.md)" == "from lsync æøå"
printf 'from the official CLI\n' | cli 1 put notes/from-cli.md >/dev/null
cli 1 sync >/dev/null || true
ls_as a "$UA" "$PW_A" sync >/dev/null || true
check "the official CLI's file arrives in lsync" file_is "$W/vault-a/notes/from-cli.md" "from the official CLI"
check "the database is still generation 12, no features" gen12_no_features
check "the milestone keeps path identity 0" test \
  "$(couch "$URL/$DB/_local/obsydian_livesync_milestone" | jfield '["tweak_values"]["PREFERRED"]["pathNormalizationVersion"]')" == 0

# --- A3 ------------------------------------------------------------------------
log "A3 the official CLI from its own defaults"
mkdir -p "$W/cli-2/db" "$W/cli-2/vault" "$W/cli-3/db" "$W/cli-3/vault"
node "$CLI_JS" init-settings --force "$W/cli-defaults.json" >>"$W/cli-2.log" 2>&1
default_pnv=$(jfield '.get("pathNormalizationVersion", 0)' <"$W/cli-defaults.json")
log "    its default path identity: $default_pnv"
with_conn() { # with_conn <dst> <isConfigured> [JSON of more]
  local more=${3:-}; [[ -n "$more" ]] || more='{}'
  SRC="$W/cli-defaults.json" DST="$1" CONF="$2" MORE="$more" URL="$URL" DBN="$DB" U="$UA" PW="$PW_A" node -e '
const fs = require("fs"); const d = JSON.parse(fs.readFileSync(process.env.SRC, "utf8"));
Object.assign(d, { couchDB_URI: process.env.URL, couchDB_USER: process.env.U, couchDB_PASSWORD: process.env.PW,
  couchDB_DBNAME: process.env.DBN, remoteType: "", isConfigured: process.env.CONF === "true",
  liveSync: false, syncOnStart: false, syncOnSave: false }, JSON.parse(process.env.MORE));
fs.writeFileSync(process.env.DST, JSON.stringify(d, null, 2), { mode: 0o600 });'
}
with_conn "$W/cli-2/settings.json" false
cli 2 fetch --force >/dev/null || true
check "its first fetch adopts the vault's path identity 0" test "$(jfield '.get("pathNormalizationVersion", 0)' <"$W/cli-2/settings.json")" == 0
check "  ... and has the files" file_is "$W/cli-2/vault/notes/from-cli.md" "from the official CLI"
check "  ... and the database is still generation 12, no features" gen12_no_features
if [[ "$default_pnv" == 1 ]]; then
  with_conn "$W/cli-3/settings.json" true '{"pathNormalizationVersion": 1}'
  cli 3 sync >/dev/null || true
  check "set to path identity 1 by hand, it claims nothing: still generation 12, no features" gen12_no_features
  check "  ... and lsync still syncs it" ls_as a "$UA" "$PW_A" sync
else
  log "    (this CLI has no path identity 1; skipped)"
fi

# --- A4 ------------------------------------------------------------------------
log "A4 share and unshare"
check "a second user cannot open it before share (HTTP $(status_as "$UB" "$PW_B"))" test "$(status_as "$UB" "$PW_B")" == 403
rc=0; ls_as b "$UB" "$PW_B" pull >/dev/null || rc=$?
check "  ... nor pull it with lsync (exit $rc)" test "$rc" -ne 0
rc=0; adm vault setup-uri "$DB" --for "$UB" >/dev/null 2>&1 || rc=$?
check "  ... and gets no setup URI (exit $rc)" test "$rc" -eq 2
check "share" test "$(adm vault share "$DB" --with "$UB" --json | jfield '["result"]')" == '"shared"'
check "share again is unchanged" test "$(adm vault share "$DB" --with "$UB" --json | jfield '["result"]')" == '"unchanged"'
check "the second user can open it after share" test "$(status_as "$UB" "$PW_B")" == 200
check "  ... and pull it with lsync" ls_as b "$UB" "$PW_B" pull
check "  ... with the files" file_is "$W/vault-b/notes/from-lsync.md" "from lsync æøå"
rc=0; adm vault unshare "$DB" --from "$UA" >/dev/null 2>&1 || rc=$?
check "unshare refuses the owner (exit $rc)" test "$rc" -eq 2
check "unshare" test "$(adm vault unshare "$DB" --from "$UB" --json | jfield '["result"]')" == '"unshared"'
check "the second user cannot open it after unshare" test "$(status_as "$UB" "$PW_B")" == 403
rc=0; ls_as b "$UB" "$PW_B" pull >/dev/null || rc=$?
check "  ... nor pull it with lsync (exit $rc)" test "$rc" -ne 0

# --- A5 ------------------------------------------------------------------------
log "A5 removal"
rc=0; adm user rm "$UA" --yes "$UA" >/dev/null 2>&1 || rc=$?
check "user rm refuses the owner (exit $rc)" test "$rc" -eq 2
if [[ "${KEEP:-0}" != 1 ]]; then
  check "vault rm" test "$(adm vault rm "$DB" --yes "$DB" --json | jfield '["result"]')" == '"removed"'
  check "  ... the database is gone" test "$(couch -o /dev/null -w '%{http_code}' "$URL/$DB")" == 404
  check "user rm (second user)" test "$(adm user rm "$UB" --yes "$UB" --json | jfield '["result"]')" == '"removed"'
  check "user rm (owner, now without a vault)" test "$(adm user rm "$UA" --yes "$UA" --json | jfield '["result"]')" == '"removed"'
  check "nothing under the prefix is left" test -z "$(adm user ls --json | python3 -c 'import json,sys; print(" ".join(u["name"] for u in json.load(sys.stdin)["users"] if u["name"].startswith(sys.argv[1])))' "$P")"
fi

[[ $FAIL -eq 0 ]]
