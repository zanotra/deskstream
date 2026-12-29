# Releasing DeskStream

GitHub Actions builds, verifies and publishes release assets through
[`.github/workflows/release.yml`](../.github/workflows/release.yml).

## Release assets

Each new release publishes seven files.

- `deskstream-<version>-macos-arm64.dmg`: Apple Silicon macOS drag-to-Applications disk image
  containing `deskstream.app`.
- `deskstream-<version>-macos-arm64.zip`: the same `deskstream.app`, which installed Macs
  [download to update](architecture.md#updates).
- `deskstream-<version>-windows-x86_64.exe`: single-file portable Windows binary with a statically
  linked CRT and embedded FFmpeg DLLs and license texts, smoke-tested on `windows-latest`.
- `LICENSE.txt` contains the GPLv3 license.
- `THIRD-PARTY-NOTICES.txt` contains [dependency notices](third-party.md) for both builds.
- `SHA256SUMS.txt` covers the three downloads and both license files.
- `SHA256SUMS.txt.minisig` is the minisign signature of `SHA256SUMS.txt` that installed copies
  check before they offer or install an update.

## Write the release notes

Write `docs/releases/v<version>.md` alongside the version bump. Use [v0.3.0](releases/v0.3.0.md)
as a model. The filename includes the full tag, including any prerelease suffix.
The workflow checks for a nonempty file before building a tagged release. Creating
or updating a release publishes that file as the release body. Keep edits in the file
so a rerun preserves them. Artifact-only builds do not require notes.

- Lead with the version, the most useful changes and direct download links.
- Write the product's name as DeskStream; the notes for v0.3.0 and earlier predate it.
- Put breaking changes or changed defaults before the update steps. Mention pairing
  and platform requirements when relevant.
- Show how to use the highlights. Use sample data for screenshots and link to
  images and documentation at the release tag. State what any measurements cover.
- Group the remaining changes by category with links to merged pull requests.
  Credit first-time contributors when applicable and close with a comparison link
  from the previous release. Omit empty sections.

## Cut a release

1. Bump `version` under `[workspace.package]` in [`Cargo.toml`](../Cargo.toml), then refresh
   `Cargo.lock` so `--locked` builds pass:

   ```sh
   cargo update --workspace
   ```

2. Commit the version bump, push a pull request, and merge it to `main` after `CI result` passes.
3. Pull `main`, create an annotated tag matching `Cargo.toml` (with a leading `v`), and push it:

   ```sh
   git switch main
   git pull --ff-only
   git tag -a v0.3.0 -m "DeskStream v0.3.0"
   git push origin v0.3.0
   ```

   Tags containing a hyphen (for example, `v0.3.0-rc.1`) are automatically marked as prereleases.
   If the tag does not match `Cargo.toml`'s workspace version, the `Verify version` job fails
   immediately before building.
4. Approve the release: the **Release** run's macOS build and then its `Publish release` job each
   wait on the `signing` environment until the maintainer opens the run and chooses
   **Review deployments > Approve and deploy**. Once the Windows
   cross-build, Windows smoke test, and macOS build finish, the `Publish release` job generates and signs `SHA256SUMS.txt`
   and creates the GitHub Release with the reviewed release notes.
5. Verify the published GitHub Release page lists all seven assets. Installed copies see a stable
   release as soon as it is published; a prerelease is never offered.
6. After publishing a stable release, update the version badge, download URLs and alt text in [the README](../README.md) and verify both links.

## Test and draft builds (`workflow_dispatch`)

You can run the **Release** workflow manually from the Actions tab or with `gh workflow run`.
Only a run of a `v*` tag can sign, so a run from a branch is always an artifact-only test whose
Mac app is signed ad hoc, and a draft or published release runs from its pushed tag:
`gh workflow run release.yml --ref v0.4.0 -f tag=v0.4.0` (add `-f publish=true` to publish).

- **Artifact-only test run** (default: leave `tag` empty and `publish` unchecked): builds both
  platforms, runs the smoke tests and signature checks, generates `SHA256SUMS.txt`, and uploads
  `deskstream-release-<version>` as a workflow artifact without creating a GitHub Release.
- **Draft release** (set `tag` matching `Cargo.toml`, e.g. `v0.1.0`, leave `publish` unchecked):
  creates or updates a draft GitHub Release with all seven assets.
- **Published release** (set `tag` matching `Cargo.toml` and check `publish`): creates or updates
  a published GitHub Release for that tag.

## Release secrets

The signing secrets live in the `signing` environment (**Settings > Environments > signing**).
GitHub enforces its rules whatever a workflow file says: only a job running for a `v*` tag can use
it, and each such job waits until the maintainer approves it. A ruleset lets only repository
admins create, move or delete `v*` tags. Keep no copies of these secrets under
**Settings > Secrets and variables > Actions**, where every workflow run in the repository could
read them.

The macOS build runs on a [Blacksmith](https://docs.blacksmith.sh/blacksmith-runners/overview) runner,
so approving it hands the certificate and any Apple secrets to that machine. `Publish release`, which
holds the update signing key, runs on GitHub's.

## Update signing key

Installed copies update only to a release whose `SHA256SUMS.txt` verifies against
[`crates/update/release-key.pub`](../crates/update/release-key.pub), so the release workflow signs
it with the matching secret key from the `UPDATE_SIGNING_KEY` secret. A tagged or
draft release fails without it; an artifact-only test run leaves the sums unsigned.

- Store the whole secret key file (both lines, unencrypted, since CI cannot answer a password
  prompt) as `UPDATE_SIGNING_KEY` in the `signing` environment, and keep
  an offline copy, such as in a password manager. Delete any other copy.
- Anyone with the key can make installed copies download their build. Windows copies would run
  it; Macs still refuse a bundle that is not signed by the running copy's certificate. Revoke a
  leaked key by publishing, while the old key still signs, a release whose app carries the new
  public key, then switch the secret. The workflow checks the signature against the committed
  public key, so for that one release point its `minisign -V` step at the old key.
- A lost key cannot be replaced for copies already installed: they stop finding updates, and
  their users have to download the next release by hand. Rotate keys the same way as after a leak,
  before the old key is gone.
- To make a key pair, run `minisign -G -W -p release-key.pub -s deskstream-release.key` outside
  the repository and commit only the public key.

Check a signature by hand with `minisign -V -H -p crates/update/release-key.pub -m SHA256SUMS.txt`.

## macOS signing in CI

`tools/mac-bundle.sh` and `tools/package-mac.sh` preserve the interactive local keychain workflow
on a developer Mac while supporting headless CI signing through environment variables
(`DESKSTREAM_SIGN_KEYCHAIN`, `DESKSTREAM_SIGN_IDENTITY`, `DESKSTREAM_ADHOC_SIGN`,
`DESKSTREAM_HARDENED_RUNTIME`).

The release workflow selects one of three macOS signing modes from the `signing` environment's
secrets:

| Mode | Required secrets | Behavior |
| --- | --- | --- |
| Ad-hoc | None | Sets `DESKSTREAM_ADHOC_SIGN=1`. Builds succeed without secrets, but macOS resets Screen Recording, Accessibility and Local Network permissions on every update because the code hash changes. |
| Shared certificate | `MACOS_CERT_P12`, `MACOS_CERT_PASSWORD` (optional `MACOS_SIGN_IDENTITY`) | Imports the `.p12` into a temporary CI keychain and signs `deskstream.app` with that certificate. Using the same `deskstream local signing` certificate keeps macOS privacy grants across updates. |
| Developer ID + notarization | Above plus `APPLE_ID`, `APPLE_APP_PASSWORD`, `APPLE_TEAM_ID` | Adds `--options runtime --timestamp`, signs the `.dmg`, submits it to `xcrun notarytool submit --wait`, and staples the ticket with `xcrun stapler staple` so Gatekeeper opens it without warnings. |

The temporary keychain and decoded `.p12` file are always deleted in an `if: always()` cleanup
step.

Installed Macs accept an update only if it meets their own signature's designated requirement.
Keep every release on the same mode and certificate: an ad-hoc copy cannot update itself at all,
and moving from the shared certificate to a Developer ID, or to another certificate, means each
Mac downloads that release by hand once.

### Export `deskstream local signing` into GitHub Secrets

On the Mac where `tools/install-mac.sh` or `tools/package-mac.sh` created the signing keychain
(`~/Library/Keychains/deskstream-signing.keychain-db`):

```sh
# 1. Unlock the local signing keychain (prompts for its password).
security unlock-keychain ~/Library/Keychains/deskstream-signing.keychain-db

# 2. Export the certificate and private key as a password-protected PKCS#12 bundle.
security export \
  -k ~/Library/Keychains/deskstream-signing.keychain-db \
  -t identities \
  -f pkcs12 \
  -P "<choose-a-strong-export-password>" \
  -o /tmp/deskstream-signing.p12

# 3. Base64-encode the bundle and copy it to the clipboard for MACOS_CERT_P12.
base64 -i /tmp/deskstream-signing.p12 | pbcopy

# 4. Delete the temporary file and lock the keychain again.
rm -f /tmp/deskstream-signing.p12
security lock-keychain ~/Library/Keychains/deskstream-signing.keychain-db
```

Add the secrets to the `signing` environment under **Settings > Environments > signing** in
GitHub:

- `MACOS_CERT_P12`: the base64 output copied in step 3.
- `MACOS_CERT_PASSWORD`: the `<choose-a-strong-export-password>` passed to `-P` in step 2.
- `MACOS_SIGN_IDENTITY` (optional): exact certificate common name, such as
  `deskstream local signing` or `Developer ID Application: Your Name (TEAMID)`. When omitted, the
  workflow auto-detects the identity from the imported `.p12`.

Treat `MACOS_CERT_P12` and `MACOS_CERT_PASSWORD` as sensitive credentials: anything signed with
that certificate inherits DeskStream's granted macOS privacy permissions on Macs that already
trust it.

### Enable Apple Developer ID notarization (optional)

To distribute `.dmg` releases that pass Gatekeeper on any Mac:

1. Export your **Developer ID Application** certificate and private key as a `.p12` (via Keychain
   Access or `security export`) and store it in `MACOS_CERT_P12` and `MACOS_CERT_PASSWORD`
   (optionally setting `MACOS_SIGN_IDENTITY` to its full `Developer ID Application: ...` name).
2. Add the three Apple notarization secrets to the `signing` environment:
   - `APPLE_ID`: your Apple Account email.
   - `APPLE_APP_PASSWORD`: an app-specific password created at
     [appleid.apple.com](https://appleid.apple.com).
   - `APPLE_TEAM_ID`: your 10-character Apple Developer Team ID.

When all three notarization secrets are present alongside `MACOS_CERT_P12` and
`MACOS_CERT_PASSWORD`, the workflow automatically enables hardened runtime, notarizes the `.dmg`,
and staples the notarization ticket.
