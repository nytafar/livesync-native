#!/bin/sh
# Pack an lsync binary as a release archive:
#   OUTDIR/lsync-VERSION-TARGET.tar.gz, holding lsync-VERSION-TARGET/ with
#   lsync, README.md, LICENSE-MIT, LICENSE-APACHE and NOTICE.
# install.sh, the AUR package, the Homebrew formula and the Docker build all
# expect this layout.
#
# A Windows target (*-windows-*) is packed as OUTDIR/lsync-VERSION-TARGET.zip
# instead, with lsync.exe in the same folder (unpacked by hand: README,
# "Windows"). Zipped with Python's zipfile, which every runner has.
#
#   scripts/ci/pack-cli.sh BIN TARGET VERSION OUTDIR
set -eu
[ "$#" -eq 4 ] || { echo "usage: $0 BIN TARGET VERSION OUTDIR" >&2; exit 1; }
bin=$1 target=$2 version=$3 out=$4
root=$(cd "$(dirname "$0")/../.." && pwd)
name=lsync-$version-$target
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/$name" "$out"
out=$(cd "$out" && pwd)
case "$target" in
*-windows-*) exe=lsync.exe ;;
*) exe=lsync ;;
esac
cp "$bin" "$work/$name/$exe"
chmod 755 "$work/$name/$exe"
for f in README.md LICENSE-MIT LICENSE-APACHE NOTICE; do
	cp "$root/$f" "$work/$name/"
done
case "$target" in
*-windows-*)
	# The first Python that runs (on Windows "python3" may be the Store's
	# placeholder, which only says how to install it).
	py=
	for c in python3 python py; do
		if "$c" -c '' >/dev/null 2>&1; then py=$c; break; fi
	done
	[ -n "$py" ] || { echo "$0: python is needed to zip" >&2; exit 1; }
	rm -f "$out/$name.zip"
	(cd "$work" && "$py" -m zipfile -c "$out/$name.zip" "$name")
	echo "$out/$name.zip"
	;;
*)
	tar -C "$work" -czf "$out/$name.tar.gz" "$name"
	echo "$out/$name.tar.gz"
	;;
esac
