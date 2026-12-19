#!/bin/sh
# Builds deskstream.app, signs it and installs it in ~/Applications. Run it on the Mac.
#
# macOS remembers privacy grants (Screen Recording, Accessibility, Local Network) by the app's
# designated requirement. An ad-hoc signature's requirement is its code hash, which changes with
# every build, so each rebuild would need the permissions granted again. Signing with a
# certificate instead gives a requirement that names the certificate and the bundle identifier,
# which stay the same across builds. The certificate is self-signed and lives in a keychain of
# its own, created on first run; nothing else trusts it, and it signs nothing but this app.
#
# Anyone who can use that key can sign code that inherits the app's grants, so its password is
# never stored: the script asks for it on every run, unlocks the keychain only to sign and locks
# it again straight after, even on failure.
#
# Usage: tools/install-mac.sh [install-dir]   (default ~/Applications)
# Environment:
#   DESKSTREAM_SIGNING_PASSWORD  the keychain's password, instead of asking. It is visible to
#                               other processes while the script runs.
#   DESKSTREAM_SIGNING_KEYCHAIN  the signing keychain (default
#                               ~/Library/Keychains/deskstream-signing.keychain-db)
set -eu

tool=install-mac
app_name=deskstream
bundle_id=com.zanotra.deskstream
executable=deskstream
package=deskstream-launcher

repo=$(cd "$(dirname "$0")/.." && pwd)
identity_name="deskstream local signing"
# Kept out of the app's data folder, which the app creates and moves on its first start.
keychain=${DESKSTREAM_SIGNING_KEYCHAIN:-$HOME/Library/Keychains/deskstream-signing.keychain-db}
dest=${1:-$HOME/Applications}
target_dir=${CARGO_TARGET_DIR:-$repo/target}
# The system LibreSSL writes PKCS#12 files the security tool imports; OpenSSL 3's defaults it cannot.
openssl=/usr/bin/openssl

fail() {
	echo "$tool: $*" >&2
	exit 1
}

[ "$(uname -s)" = Darwin ] || fail "run this on the Mac"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
[ -n "$version" ] || fail "cannot read the version from $repo/Cargo.toml"

if [ -z "${DESKSTREAM_SIGNING_PASSWORD:-}" ] && ! (exec </dev/tty) 2>/dev/null; then
	fail "run this in a terminal, which asks for the signing keychain's password, or set DESKSTREAM_SIGNING_PASSWORD"
fi

stage=$(mktemp -d -t deskstream-install)
trap 'rm -rf "$stage"' EXIT
app="$stage/$app_name.app"

build_app() {
	echo "$tool: building $package $version"
	(cd "$repo" && cargo build --release --locked -p "$package")
	mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
	(cd "$repo" && cargo run --locked --release -p deskstream-app-icon -- "$app/Contents/Resources/deskstream.icns")
	cp "$target_dir/release/$executable" "$app/Contents/MacOS/$executable"
}

# Without DESKSTREAM_SIGNING_PASSWORD, security asks on the terminal itself, which keeps the
# password out of the process list.
keychain_security() {
	action=$1
	shift
	if [ -n "${DESKSTREAM_SIGNING_PASSWORD:-}" ]; then
		security "$action" -p "$DESKSTREAM_SIGNING_PASSWORD" "$@"
	else
		security "$action" "$@"
	fi
}

create_identity() {
	echo "$tool: creating the signing identity in $keychain; choose a password for it"
	if [ ! -d "$(dirname "$keychain")" ]; then
		mkdir -p "$(dirname "$keychain")"
		chmod 700 "$(dirname "$keychain")"
	fi
	export_password=$("$openssl" rand -hex 16)
	"$openssl" req -x509 -newkey rsa:2048 -nodes -days 7300 -sha256 \
		-subj "/CN=$identity_name" \
		-addext "keyUsage=critical,digitalSignature" \
		-addext "extendedKeyUsage=critical,codeSigning" \
		-keyout "$stage/key.pem" -out "$stage/cert.pem" 2>/dev/null ||
		fail "openssl could not create the certificate"
	"$openssl" pkcs12 -export -inkey "$stage/key.pem" -in "$stage/cert.pem" \
		-name "$identity_name" -out "$stage/identity.p12" -passout "pass:$export_password" ||
		fail "openssl could not package the certificate"
	keychain_security create-keychain "$keychain" || fail "could not create $keychain"
	security import "$stage/identity.p12" -k "$keychain" -P "$export_password" -T /usr/bin/codesign >/dev/null
	# Lets codesign use the key without a GUI prompt, which SSH sessions cannot answer.
	if [ -n "${DESKSTREAM_SIGNING_PASSWORD:-}" ]; then
		security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
			-k "$DESKSTREAM_SIGNING_PASSWORD" "$keychain" >/dev/null
	else
		echo "$tool: enter the password again to let codesign use the key"
		security set-key-partition-list -S apple-tool:,apple:,codesign: -s "$keychain" >/dev/null
	fi
	rm -f "$stage/key.pem" "$stage/identity.p12"
}

# codesign finds identities only in keychains on the user's search list, and creating a keychain
# adds it there, so the list is put back as it was on any exit, with the keychain locked.
# Each step runs even when the other fails, and a failure fails the install.
close_keychain() {
	closed=0
	if ! eval "security list-keychains -d user -s $search_list"; then
		echo "$tool: could not restore the keychain search list" >&2
		closed=1
	fi
	if [ -f "$keychain" ] && ! security lock-keychain "$keychain"; then
		echo "$tool: could not lock $keychain" >&2
		closed=1
	fi
	return "$closed"
}

sign_app() {
	# Checked before anything changes: restoring an empty list would drop the login keychain.
	search_list=$(security list-keychains -d user) || fail "could not read the keychain search list"
	[ -n "$search_list" ] || fail "the keychain search list is empty"
	search_list=$(printf '%s\n' "$search_list" | tr '\n' ' ')
	trap 'close_keychain || true; rm -rf "$stage"' EXIT
	trap 'exit 130' INT TERM HUP
	if [ -f "$keychain" ]; then
		keychain_security unlock-keychain "$keychain" || fail "could not unlock $keychain"
	else
		create_identity
	fi
	eval "security list-keychains -d user -s $search_list \"\$keychain\""
	codesign --force --sign "$identity_name" --keychain "$keychain" --identifier "$bundle_id" \
		--timestamp=none "$app" || fail "codesign could not sign $app"
	close_keychain || fail "the signing keychain was left open; see above"
	trap 'rm -rf "$stage"' EXIT
	codesign --verify --strict "$app" || fail "the signature of $app does not verify"
	requirement=$(codesign -d -r - "$app" 2>&1)
	case $requirement in
	*"certificate leaf"*) ;;
	*) fail "the designated requirement does not pin the certificate: $requirement" ;;
	esac
}

install_app() {
	mkdir -p "$dest"
	rm -rf "${dest:?}/$app_name.app"
	ditto "$app" "$dest/$app_name.app"
	echo "$tool: installed $dest/$app_name.app"
	echo "$tool: $requirement" | sed -n "s/.*designated => /$tool: designated requirement: /p"
}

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
	<key>LSMinimumSystemVersion</key>
	<string>14.2</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSAudioCaptureUsageDescription</key>
	<string>deskstream sends this Mac's sound to the device you are connected from.</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSLocalNetworkUsageDescription</key>
	<string>deskstream connects to computers running deskstream on your network.</string>
	<key>NSMicrophoneUsageDescription</key>
	<string>deskstream sends your microphone to the computer you are connected to, when you turn it on.</string>
</dict>
</plist>
PLIST
sign_app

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

install_app
echo "$tool: start it with: open \"$dest/$app_name.app\""
