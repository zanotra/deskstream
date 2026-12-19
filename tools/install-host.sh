#!/bin/sh
# Builds deskstream Host.app, signs it and installs it in ~/Applications. Run it on the Mac.
# tools/mac-app.sh explains the signing and the environment it reads.
#
# Usage: tools/install-host.sh [install-dir]   (default ~/Applications)
set -eu

tool=install-host
app_name="deskstream Host"
bundle_id=com.zanotra.deskstream.host
executable=deskstream-host
package=deskstream-host
. "$(dirname "$0")/mac-app.sh"

build_app
cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>$app_name</string>
	<key>CFBundleExecutable</key>
	<string>deskstream-host</string>
	<key>CFBundleIconFile</key>
	<string>deskstream.icns</string>
	<key>CFBundleIdentifier</key>
	<string>$bundle_id</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>$app_name</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSMinimumSystemVersion</key>
	<string>14.2</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSAudioCaptureUsageDescription</key>
	<string>deskstream Host sends the Mac's sound to the PC you are connected from.</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
PLIST
sign_app

# A host running from the copy this replaces holds the control socket and the UDP port, so it
# stops first. Hosts running from anywhere else are left alone.
pids_of_replaced_host() {
	[ -d "$dest" ] || return 0
	replaced="$(cd "$dest" && pwd -P)/$app_name.app/Contents/MacOS/$executable"
	ps -axo pid=,comm= | while read -r pid path; do
		if [ "$path" = "$replaced" ]; then echo "$pid"; fi
	done
}
pids=$(pids_of_replaced_host)
if [ -n "$pids" ]; then
	echo "install-host: stopping the host running from $dest"
	# shellcheck disable=SC2086 # one argument per process id
	kill $pids 2>/dev/null || true
	for _ in 1 2 3 4 5 6 7 8 9 10; do
		[ -n "$(pids_of_replaced_host)" ] || break
		sleep 0.5
	done
	[ -z "$(pids_of_replaced_host)" ] || fail "the host running from $dest did not stop; quit it and try again"
fi

install_app
echo "install-host: start it with: open \"$dest/$app_name.app\""
