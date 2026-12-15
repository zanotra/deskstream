#!/bin/sh
# Builds macstream Host.app, signs it and installs it in ~/Applications. Run it on the Mac.
#
# macOS remembers Screen Recording and Accessibility grants by the app's designated
# requirement. An ad-hoc signature's requirement is its code hash, which changes with every
# build, so each rebuild would need the permissions granted again. Signing with a certificate
# instead gives a requirement that names the certificate, which stays the same across builds.
# The certificate is self-signed and lives in a keychain of its own, created on first run;
# nothing else trusts it, and it signs nothing but this app.
#
# Anyone who can use that key can sign code that inherits the host's Screen Recording and
# Accessibility grants, so its password is never stored: the script asks for it on every run,
# unlocks the keychain only to sign and locks it again straight after, even on failure.
#
# Usage: tools/install-host.sh [install-dir]   (default ~/Applications)
# Environment:
#   MACSTREAM_SIGNING_PASSWORD  the keychain's password, instead of asking. It is visible to
#                               other processes while the script runs.
#   MACSTREAM_SIGNING_KEYCHAIN  the signing keychain (default under
#                               ~/Library/Application Support/com.zanotra.macstream/signing)
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
app_name="macstream Host"
bundle_id=com.zanotra.macstream.host
identity_name="macstream local signing"
keychain=${MACSTREAM_SIGNING_KEYCHAIN:-$HOME/Library/Application Support/com.zanotra.macstream/signing/signing.keychain-db}
dest=${1:-$HOME/Applications}
target_dir=${CARGO_TARGET_DIR:-$repo/target}
# The system LibreSSL writes PKCS#12 files the security tool imports; OpenSSL 3's defaults it cannot.
openssl=/usr/bin/openssl

fail() {
	echo "install-host: $*" >&2
	exit 1
}

[ "$(uname -s)" = Darwin ] || fail "run this on the Mac"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
[ -n "$version" ] || fail "cannot read the version from $repo/Cargo.toml"

if [ -z "${MACSTREAM_SIGNING_PASSWORD:-}" ] && ! (exec </dev/tty) 2>/dev/null; then
	fail "run this in a terminal, which asks for the signing keychain's password, or set MACSTREAM_SIGNING_PASSWORD"
fi

stage=$(mktemp -d -t macstream-install)
trap 'rm -rf "$stage"' EXIT

echo "install-host: building macstream-host $version"
(cd "$repo" && cargo build --release --locked -p macstream-host)

app="$stage/$app_name.app"
mkdir -p "$app/Contents/MacOS"
cp "$target_dir/release/macstream-host" "$app/Contents/MacOS/macstream-host"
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
	<string>macstream-host</string>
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
	<string>macstream Host sends the Mac's sound to the PC you are connected from.</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
PLIST

# Without MACSTREAM_SIGNING_PASSWORD, security asks on the terminal itself, which keeps the
# password out of the process list.
keychain_security() {
	action=$1
	shift
	if [ -n "${MACSTREAM_SIGNING_PASSWORD:-}" ]; then
		security "$action" -p "$MACSTREAM_SIGNING_PASSWORD" "$@"
	else
		security "$action" "$@"
	fi
}

create_identity() {
	echo "install-host: creating the signing identity in $keychain; choose a password for it"
	mkdir -p "$(dirname "$keychain")"
	chmod 700 "$(dirname "$keychain")"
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
	if [ -n "${MACSTREAM_SIGNING_PASSWORD:-}" ]; then
		security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
			-k "$MACSTREAM_SIGNING_PASSWORD" "$keychain" >/dev/null
	else
		echo "install-host: enter the password again to let codesign use the key"
		security set-key-partition-list -S apple-tool:,apple:,codesign: -s "$keychain" >/dev/null
	fi
	rm -f "$stage/key.pem" "$stage/identity.p12"
}

# codesign finds identities only in keychains on the user's search list, and creating a keychain
# adds it there, so the list is put back as it was on any exit, with the keychain locked.
search_list=$(security list-keychains -d user | tr '\n' ' ')
# Each step runs even when the other fails, and a failure fails the install.
close_keychain() {
	closed=0
	if ! eval "security list-keychains -d user -s $search_list"; then
		echo "install-host: could not restore the keychain search list" >&2
		closed=1
	fi
	if [ -f "$keychain" ] && ! security lock-keychain "$keychain"; then
		echo "install-host: could not lock $keychain" >&2
		closed=1
	fi
	return "$closed"
}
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

# Replace a running copy: it holds the control socket and the UDP port.
if pgrep -x macstream-host >/dev/null; then
	echo "install-host: stopping the running host"
	pkill -x macstream-host || true
	for _ in 1 2 3 4 5 6 7 8 9 10; do
		pgrep -x macstream-host >/dev/null || break
		sleep 0.5
	done
fi

mkdir -p "$dest"
rm -rf "${dest:?}/$app_name.app"
ditto "$app" "$dest/$app_name.app"
echo "install-host: installed $dest/$app_name.app"
echo "install-host: $requirement" | sed -n 's/.*designated => /install-host: designated requirement: /p'
echo "install-host: start it with: open \"$dest/$app_name.app\""
