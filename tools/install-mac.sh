#!/bin/sh
# Builds deskstream.app, signs it and installs it in ~/Applications. Run it on the Mac.
#
# Uses the shared signing keychain from tools/mac-bundle.sh so macOS keeps Screen Recording,
# Accessibility, Local Network and Microphone permissions across rebuilds.
#
# Usage: tools/install-mac.sh [install-dir]   (default ~/Applications)
# Environment:
#   DESKSTREAM_SIGNING_PASSWORD  the keychain's password, instead of asking. It is visible to
#                               other processes while the script runs.
#   DESKSTREAM_SIGNING_KEYCHAIN  the signing keychain (default
#                               ~/Library/Keychains/deskstream-signing.keychain-db)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
# shellcheck source-path=SCRIPTDIR source=mac-bundle.sh
. "$here/mac-bundle.sh"

dest=${1:-$HOME/Applications}
mac_bundle_init install-mac "$repo" deskstream-install
build_signed_app

# Any deskstream (or replaced deskstream Host) running from the install directory holds the
# instance socket, control socket or UDP port, so stop it before replacing the bundle. Copies
# running from anywhere else are left alone.
pids_of_replaced() {
	[ -d "$dest" ] || return 0
	dest_real="$(cd "$dest" && pwd -P)"
	replaced="$dest_real/$app_name.app/Contents/MacOS/$executable"
	legacy="$dest_real/deskstream Host.app/Contents/MacOS/deskstream-host"
	ps -axo pid=,comm= | while read -r pid path; do
		if [ "$path" = "$replaced" ] || [ "$path" = "$legacy" ]; then echo "$pid"; fi
	done
}

pids=$(pids_of_replaced)
if [ -n "$pids" ]; then
	echo "$tool: stopping deskstream running from $dest"
	# shellcheck disable=SC2086 # one argument per process id
	kill $pids 2>/dev/null || true
	for _ in 1 2 3 4 5 6 7 8 9 10; do
		[ -n "$(pids_of_replaced)" ] || break
		sleep 0.5
	done
	[ -z "$(pids_of_replaced)" ] || fail "deskstream running from $dest did not stop; quit it and try again"
fi

# Remove the old separate host bundle from the same install directory if present.
if [ -d "$dest/deskstream Host.app" ]; then
	rm -rf "${dest:?}/deskstream Host.app"
	echo "$tool: removed replaced $dest/deskstream Host.app"
fi

mkdir -p "$dest"
rm -rf "${dest:?}/$app_name.app"
ditto "$app" "$dest/$app_name.app"
echo "$tool: installed $dest/$app_name.app"
print_designated_requirement
echo "$tool: start it with: open \"$dest/$app_name.app\""
