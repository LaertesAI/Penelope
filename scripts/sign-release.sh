#!/bin/sh
# Signs every release archive in DIR with minisign, checks each signature with the public key and writes the
# signature text into the matching target of DIR/stable.json. Run on the maintainer's own PC, never in CI.
#
#   PENELOPE_RELEASE_KEY_FILE=/path/to/penelope-release.key sh scripts/sign-release.sh DIR
#
# The public key is read from the same path with .pub appended (docs/RELEASE.md creates the pair with these names).
# The secret key is never printed.
set -eu

die() {
    echo "sign-release: $*" >&2
    exit 1
}

[ "$#" -eq 1 ] || die "usage: PENELOPE_RELEASE_KEY_FILE=KEY sh scripts/sign-release.sh DIR"
DIR=$1
[ -d "$DIR" ] || die "the folder $DIR does not exist"

command -v minisign >/dev/null 2>&1 || die "minisign is not installed. Install it first, for example from your package manager."
command -v python3 >/dev/null 2>&1 || die "python3 is needed to update stable.json."

KEY=${PENELOPE_RELEASE_KEY_FILE:-}
[ -n "$KEY" ] || die "set PENELOPE_RELEASE_KEY_FILE to the path of the secret key."
[ -f "$KEY" ] || die "the secret key file named in PENELOPE_RELEASE_KEY_FILE is missing."
PUB="$KEY.pub"
[ -f "$PUB" ] || die "the public key file $PUB is missing (docs/RELEASE.md shows how to create the pair)."

MANIFEST="$DIR/stable.json"
[ -f "$MANIFEST" ] || die "$MANIFEST is missing. Run the release workflow first and download its stable.json."

VERSION=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1], encoding="utf-8"))["version"])' "$MANIFEST") || die "$MANIFEST names no version."

TMP=$(mktemp -d "${TMPDIR:-/tmp}/penelope-sign.XXXXXX")
trap 'rm -rf "$TMP"' EXIT INT TERM

count=0
for archive in "$DIR"/penelope-*.tar.gz "$DIR"/penelope-*.zip; do
    [ -f "$archive" ] || continue
    name=$(basename "$archive")
    sig="$TMP/$name.minisig"

    # The updater compares this signed comment with the version and the file it was offered.
    minisign -S -s "$KEY" -m "$archive" -x "$sig" -t "penelope $VERSION $name" || die "signing $name failed."
    minisign -V -q -p "$PUB" -m "$archive" -x "$sig" >/dev/null || die "the new signature of $name does not check with the public key."

    python3 -I - "$MANIFEST" "$name" "$sig" <<'PY' || die "no target of $MANIFEST points to $name. Nothing was written for it."
import json, sys
path, name, sig_path = sys.argv[1], sys.argv[2], sys.argv[3]
with open(path, encoding="utf-8") as f:
    manifest = json.load(f)
with open(sig_path, encoding="utf-8") as f:
    signature = f.read()
hit = 0
for target in (manifest.get("targets") or {}).values():
    if str(target.get("url", "")).endswith("/" + name):
        target["signature"] = signature
        hit += 1
if hit == 0:
    sys.exit(1)
tmp_path = path + ".tmp"
with open(tmp_path, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
import os
os.replace(tmp_path, path)
PY
    count=$((count + 1))
    echo "signed and checked: $name"
done

[ "$count" -gt 0 ] || die "no penelope-*.tar.gz or penelope-*.zip archive found in $DIR."
echo "done: $count archive(s) signed in $MANIFEST. Upload the archives and stable.json to the draft release."
