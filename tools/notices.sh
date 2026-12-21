#!/usr/bin/env bash
# Generate the combined Windows and macOS notices on the Linux build runner.
set -euo pipefail
cd "$(dirname "$(realpath "$0")")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

archive=cargo-about-0.9.3-x86_64-unknown-linux-musl
digest=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4
curl -fsSL --retry 3 "https://github.com/EmbarkStudios/cargo-about/releases/download/0.9.3/$archive.tar.gz" -o "$tmp/about.tar.gz"
echo "$digest  $tmp/about.tar.gz" | sha256sum --check --status
tar -xzf "$tmp/about.tar.gz" -C "$tmp" --strip-components=1 "$archive/cargo-about"

cargo fetch --locked
"$tmp/cargo-about" generate --locked --offline --workspace --fail --config tools/about.toml \
    --format json --output-file "$tmp/licenses.json"

# shellcheck source-path=tools
. tools/toolchain.env
printf '\nx264 (macOS)\nCopyright (C) 2003-2025 x264 project\nGNU GPL version 2 or later\nSource: %s\n' "$X264_URL"

for file in crates/audio/LICENSE-opus crates/launcher/ui/{Lucide-LICENSE,Syne-OFL}.txt; do
    printf '\n%s\n\n' "$file"
    cat "$file"
done
jq -er '.licenses[] | select(.id != "GPL-3.0-or-later") |
    "\n\(.name)\n", (.used_by[].crate | "\(.name) \(.version)"), "\n", .text' "$tmp/licenses.json"

# These crates combine multiple licenses. Include their original copyright
# notices as well as the standard SPDX text selected by cargo-about.
jq -er '[.licenses[].used_by[].crate |
    select(.name == "aws-lc-rs" or .name == "aws-lc-sys" or .name == "curve25519-dalek") |
    .manifest_path] | unique[]' "$tmp/licenses.json" |
while IFS= read -r manifest; do
    dir=$(dirname "$manifest")
    printf '\n%s\n\n' "$(basename "$dir")"
    cat "$dir/LICENSE"
done
