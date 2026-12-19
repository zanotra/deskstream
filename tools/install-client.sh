#!/bin/sh
# Builds deskstream.app, the client that shows a PC or another Mac, signs it and installs it in
# ~/Applications. Run it on the Mac. tools/mac-app.sh explains the signing and the environment
# it reads.
#
# A session opened through the app, with open, asks macOS for the app's own Local Network,
# Accessibility and Microphone grants; one run from a terminal uses the terminal's.
#
# Usage: tools/install-client.sh [install-dir]   (default ~/Applications)
set -eu

tool=install-client
app_name=deskstream
bundle_id=com.zanotra.deskstream.client
executable=deskstream
package=deskstream-client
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
	<string>$executable</string>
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
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSLocalNetworkUsageDescription</key>
	<string>deskstream connects to the computers running deskstream Host on your network.</string>
	<key>NSMicrophoneUsageDescription</key>
	<string>deskstream sends your microphone to the computer you are connected to, when you turn it on.</string>
</dict>
</plist>
PLIST
sign_app
install_app
echo "$tool: open a session with: open -a \"$dest/$app_name.app\" --args connect <host>"
