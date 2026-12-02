#!/usr/bin/env bash
# Did upstream change what is stored, between two releases?
#
#   scripts/upstream-watch.sh OLD_TAG NEW_TAG
#
# Compares the files listed in scripts/upstream-watch.paths (the
# declarations of the stored format: settings and their defaults, tweaks,
# document types, the feature list, IDs, encryption) between two releases of
# Self-hosted LiveSync, each with the livesync-commonlib its package-lock.json
# pins. Prints the differences.
#
# Exit status: 0 nothing listed differs; 10 something does (read the diff
# before a bump); anything else is a failure of the watch itself (a listed
# path the old release does not have, a release without its commonlib tag).
#
# It reads upstream's history only (a blobless clone into a temporary
# folder, or $LSYNC_WATCH_CLONES when set, which is kept); it runs no
# upstream code.
set -euo pipefail
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
LIST=$REPO/scripts/upstream-watch.paths

say() { echo "watch: $*" >&2; }
die() { say "$*"; exit 1; }

[[ $# == 2 ]] || die "usage: upstream-watch.sh OLD_TAG NEW_TAG"
OLD=$1 NEW=$2
for t in "$OLD" "$NEW"; do
  [[ "$t" =~ ^[0-9A-Za-z._-]+$ ]] || die "odd release tag: $t"
done

if [[ -n "${LSYNC_WATCH_CLONES:-}" ]]; then
  WORK=$LSYNC_WATCH_CLONES
  mkdir -p "$WORK"
else
  WORK=$(mktemp -d)
  trap 'rm -rf -- "$WORK"' EXIT
fi

# clone NAME: a blobless bare clone of github.com/vrtmrz/NAME with its tags.
clone() {
  local dir=$WORK/$1.git
  if [[ -d "$dir" ]]; then
    git -C "$dir" fetch --quiet --tags origin
  else
    git clone --quiet --bare --filter=blob:none "https://github.com/vrtmrz/$1.git" "$dir"
  fi
}
clone obsidian-livesync
clone livesync-commonlib
PLUGIN=$WORK/obsidian-livesync.git
LIB=$WORK/livesync-commonlib.git

for t in "$OLD" "$NEW"; do
  git -C "$PLUGIN" rev-parse --quiet --verify "refs/tags/$t^{commit}" >/dev/null || die "upstream has no release tag $t"
done

# The commonlib a release's package-lock.json pins.
commonlib_of() {
  local v
  v=$(git -C "$PLUGIN" show "$1:package-lock.json" |
    node -e 'let s="";process.stdin.on("data",(d)=>s+=d).on("end",()=>{
      const p=JSON.parse(s).packages["node_modules/@vrtmrz/livesync-commonlib"];
      process.stdout.write(p?p.version:"");})')
  [[ "$v" =~ ^[0-9A-Za-z._-]+$ ]] || die "release $1 pins no livesync-commonlib"
  git -C "$LIB" rev-parse --quiet --verify "refs/tags/$v^{commit}" >/dev/null ||
    die "livesync-commonlib has no tag $v (the commonlib of release $1)"
  printf '%s\n' "$v"
}
OLD_LIB=$(commonlib_of "$OLD")
NEW_LIB=$(commonlib_of "$NEW")

echo "watch: Self-hosted LiveSync $OLD -> $NEW, livesync-commonlib $OLD_LIB -> $NEW_LIB"
differs=0
listed=0
while read -r which path rest; do
  [[ -z "$which" || "$which" == \#* ]] && continue
  [[ -z "$rest" && -n "$path" ]] || die "$LIST: not '<commonlib|plugin> <path>': $which $path $rest"
  case $which in
    commonlib) dir=$LIB a=$OLD_LIB b=$NEW_LIB ;;
    plugin) dir=$PLUGIN a=$OLD b=$NEW ;;
    *) die "$LIST: unknown repository '$which'" ;;
  esac
  listed=$((listed + 1))
  old_blob=$(git -C "$dir" rev-parse --quiet --verify "$a:$path" 2>/dev/null) ||
    die "$which $a has no $path: correct scripts/upstream-watch.paths (paths are those of the pinned release)"
  if ! new_blob=$(git -C "$dir" rev-parse --quiet --verify "$b:$path" 2>/dev/null); then
    differs=1
    moved=$(git -C "$dir" ls-tree -r "$b" | awk -v h="$old_blob" '$3 == h { print $4 }' | head -n1)
    if [[ -n "$moved" ]]; then
      echo "  MOVED    $which $path -> $moved (unchanged; list the new path once the pin is at $NEW)"
    else
      echo "  GONE     $which $path (not in $b: find where its content went)"
    fi
    continue
  fi
  if [[ "$old_blob" == "$new_blob" ]]; then
    echo "  same     $which $path"
  else
    differs=1
    echo "  DIFFERS  $which $path"
    git -C "$dir" --no-pager diff --no-color "$a" "$b" -- "$path" | sed 's/^/      /'
  fi
done < "$LIST"
[[ $listed -gt 0 ]] || die "$LIST lists nothing"

if [[ $differs == 1 ]]; then
  echo "watch: upstream changed a file that defines what is stored: read the differences above"
  exit 10
fi
echo "watch: none of the $listed listed files differs"
