# Builds, signs and installs one of deskstream's Mac apps. install-host.sh and install-client.sh
# source it after setting:
#   tool        the name messages start with
#   app_name    the bundle's name, without .app
#   bundle_id   its CFBundleIdentifier, which its signature's identifier repeats
#   executable  the Cargo binary, which becomes the bundle's executable
#   package     the Cargo package that builds it
# and then call build_app, write "$app/Contents/Info.plist", and call sign_app and install_app.
#
# macOS remembers privacy grants (Screen Recording, Accessibility, Local Network) by the app's
# designated requirement. An ad-hoc signature's requirement is its code hash, which changes with
# every build, so each rebuild would need the permissions granted again. Signing with a
# certificate instead gives a requirement that names the certificate and the bundle identifier,
# which stay the same across builds. The certificate is self-signed and lives in a keychain of
# its own, created on first run; nothing else trusts it, and it signs nothing but these apps.
# Since each requirement also names its app's identifier, one app cannot inherit another's grants.
#
# Anyone who can use that key can sign code that inherits the apps' grants, so its password is
# never stored: the script asks for it on every run, unlocks the keychain only to sign and locks
# it again straight after, even on failure.
#
# Usage: tools/install-<app>.sh [install-dir]   (default ~/Applications)
# Environment:
#   DESKSTREAM_SIGNING_PASSWORD  the keychain's password, instead of asking. It is visible to
#                               other processes while the script runs.
#   DESKSTREAM_SIGNING_KEYCHAIN  the signing keychain (default
#                               ~/Library/Keychains/deskstream-signing.keychain-db)

repo=$(cd "$(dirname "$0")/.." && pwd)
identity_name="deskstream local signing"
# Kept out of the apps' data folder, which the apps create and move on their first start.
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

# Builds the executable into a bundle in the staging directory, which still needs its Info.plist.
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

# Signs the staged bundle and checks that its designated requirement pins the certificate.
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

# Replaces any installed copy with the signed bundle.
install_app() {
	mkdir -p "$dest"
	rm -rf "${dest:?}/$app_name.app"
	ditto "$app" "$dest/$app_name.app"
	echo "$tool: installed $dest/$app_name.app"
	echo "$tool: $requirement" | sed -n "s/.*designated => /$tool: designated requirement: /p"
}
