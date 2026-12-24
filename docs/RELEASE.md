# Signed releases

CI builds each release as a **draft**. The maintainer signs the archives on their own PC and publishes by hand.
CI never signs and never publishes.

## One-time setup

1. Create the key pair on the maintainer's PC, outside the repository:

   ```sh
   minisign -G -p ~/penelope-keys/penelope-release.key.pub -s ~/penelope-keys/penelope-release.key
   ```

   The script looks for the public key at the path of the secret key plus `.pub`.
   Keep the secret key and its password offline. Never commit it or put it in CI.
2. Set the repository **variable** (not a secret) `PENELOPE_RELEASE_PUBKEY` to the base64 line of the `.pub`
   file (its second line). CI compiles it into the binary as the built-in release key.

## Each release

1. Bump the version in `cli/Cargo.toml`, merge to `main`, then tag: `git tag vX.Y.Z && git push origin vX.Y.Z`.
2. Wait for the `release` workflow: it creates a draft with the archives, `SHA256SUMS.txt` and an unsigned `stable.json`.
3. Download the draft assets into an empty folder:

   ```sh
   gh release download vX.Y.Z --dir ~/release-vX.Y.Z
   ```

4. Sign and check every archive, and write the signatures into `stable.json`:

   ```sh
   PENELOPE_RELEASE_KEY_FILE=~/penelope-keys/penelope-release.key sh scripts/sign-release.sh ~/release-vX.Y.Z
   ```

   The script asks for the key password and stops when minisign, the key or `stable.json` is missing.
5. Upload the signed manifest over the draft one:

   ```sh
   gh release upload vX.Y.Z ~/release-vX.Y.Z/stable.json --clobber
   ```

6. Check the draft, then publish it: `gh release edit vX.Y.Z --draft=false`.

## How a person checks a download

**GitHub build provenance** shows that this repository's workflow built the archive:

```sh
gh attestation verify penelope-linux-x86_64.tar.gz --repo LaertesAI/Penelope
```

**minisign** shows that the maintainer signed it. The signature text is the `signature` field of your
target in `stable.json`. Save it as a file next to the archive, then check:

```sh
# save the signature field of your target as penelope-linux-x86_64.tar.gz.minisig
minisign -Vm penelope-linux-x86_64.tar.gz -p penelope-release.key.pub
```

The updater runs the same minisign check and compares the signed comment (`penelope VERSION FILE`) with the
release it was offered. A bad, missing or older signature is refused and nothing is installed.
