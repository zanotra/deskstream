#!/bin/sh
# Builds deskstream.app, signs it and packages it as a drag-to-Applications .dmg in dist/, and as
# the .zip the app's updater installs from. Run it on the Mac; it does not stop or modify any
# installed copy of DeskStream.
#
# Uses the shared signing keychain from tools/mac-bundle.sh so macOS keeps permissions across
# builds signed with the same certificate.
#
# Usage: tools/package-mac.sh [out-dir]   (default dist/)
# Environment:
#   DESKSTREAM_SIGNING_PASSWORD  the keychain's password, instead of asking. It is visible to
#                               other processes while the script runs.
#   DESKSTREAM_SIGNING_KEYCHAIN  the local signing keychain (default
#                               ~/Library/Keychains/deskstream-signing.keychain-db)
#   DESKSTREAM_SIGN_KEYCHAIN     an existing signing keychain (such as a temporary CI keychain)
#   DESKSTREAM_SIGN_IDENTITY     signing certificate identity (default "deskstream local signing",
#                               or "-" when DESKSTREAM_ADHOC_SIGN=1)
#   DESKSTREAM_ADHOC_SIGN        set to 1 for ad-hoc signing without a keychain
#   DESKSTREAM_HARDENED_RUNTIME  set to 1 to pass --options runtime --timestamp for notarization
set -eu

case "${1:-}" in
-h | --help)
	echo "usage: $(basename "$0") [out-dir]"
	exit 0
	;;
--*)
	echo "usage: $(basename "$0") [out-dir]" >&2
	exit 2
	;;
esac

if [ $# -gt 1 ]; then
	echo "usage: $(basename "$0") [out-dir]" >&2
	exit 2
fi

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
# shellcheck source-path=SCRIPTDIR source=mac-bundle.sh
. "$here/mac-bundle.sh"

out_dir=${1:-$repo/dist}
mac_bundle_init package-mac "$repo" deskstream-package
build_signed_app

arch=$(uname -m)
case "$arch" in
aarch64) arch=arm64 ;;
esac

dmg_name="$app_name-$version-macos-$arch.dmg"
dmg_root="$stage/dmg"
dmg_stage="$stage/$dmg_name"

mkdir -p "$dmg_root"
ditto "$app" "$dmg_root/$app_name.app"
ln -s /Applications "$dmg_root/Applications"

echo "$tool: creating $dmg_name"
hdiutil create \
	-volname "$display_name $version" \
	-srcfolder "$dmg_root" \
	-ov \
	-format ULMO \
	"$dmg_stage" >/dev/null || fail "hdiutil create failed for $dmg_name"
hdiutil verify "$dmg_stage" >/dev/null || fail "hdiutil verify failed for $dmg_name"

zip_name="$app_name-$version-macos-$arch.zip"
echo "$tool: creating $zip_name"
# ditto keeps the bundle's signature, symlinks and extended attributes, which zip would not.
ditto -c -k --sequesterRsrc --keepParent "$app" "$stage/$zip_name" ||
	fail "ditto failed for $zip_name"

mkdir -p "$out_dir"
mv -f "$dmg_stage" "$out_dir/$dmg_name"
mv -f "$stage/$zip_name" "$out_dir/$zip_name"
echo "$tool: packaged $out_dir/$dmg_name and $out_dir/$zip_name"
print_designated_requirement
