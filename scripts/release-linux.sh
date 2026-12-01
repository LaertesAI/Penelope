#!/bin/sh
# Builds the Linux release binary and packs it for the hosted servers of Laertes.
#
#   scripts/release-linux.sh [OUTDIR]        OUTDIR defaults to dist
#
# Writes OUTDIR/penelope-linux-x86_64.tar.gz (the binary `penelope` at the root of the archive) and
# OUTDIR/penelope-linux-x86_64.tar.gz.sha256 (`HASH  FILENAME`, readable by `sha256sum -c`). The backend setting
# PENELOPE_RELEASE_SHA256 is the first word of the .sha256 file.
set -eu

if [ "$(uname -s)-$(uname -m)" != "Linux-x86_64" ]; then
    echo "release-linux.sh builds the Linux x86_64 archive and runs on Linux x86_64 only." >&2
    exit 2
fi

cd "$(dirname "$0")/.."
out="${1:-dist}"
name=penelope-linux-x86_64.tar.gz

cargo build --release --locked -p penelope-cli

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
install -m 0755 target/release/penelope "$stage/penelope"

mkdir -p "$out"
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$out/$name" penelope
(cd "$out" && sha256sum "$name" > "$name.sha256")

echo "wrote $out/$name"
echo "wrote $out/$name.sha256: $(cut -d' ' -f1 "$out/$name.sha256")"
