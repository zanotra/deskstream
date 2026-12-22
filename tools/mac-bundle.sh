# shellcheck shell=sh
# Shared macOS bundle, Info.plist and code-signing helpers for install-mac.sh and package-mac.sh.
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

app_name=deskstream
# What Finder, the Dock and Launchpad show; the bundle file stays $app_name.app.
display_name=DeskStream
bundle_id=com.zanotra.deskstream
executable=deskstream
package=deskstream-launcher
default_identity_name="deskstream local signing"
# The system LibreSSL writes PKCS#12 files the security tool imports; OpenSSL 3's defaults it cannot.
openssl=/usr/bin/openssl

tool=${tool:-mac-bundle}
repo=${repo:-}
version=${version:-}
identity_name=${identity_name:-}
keychain=${keychain:-}
ci_keychain=0
keychain_locked_by_us=0
target_dir=${target_dir:-}
stage=${stage:-}
app=${app:-}
search_list=${search_list:-}
requirement=${requirement:-}

fail() {
	echo "$tool: $*" >&2
	exit 1
}

read_workspace_version() {
	awk '
		/^\[workspace\.package\]/ { in_section=1; next }
		/^\[/ { in_section=0 }
		in_section && /^version = "/ {
			sub(/^version = "/, "")
			sub(/"$/, "")
			print
			exit
		}
	' "$repo/Cargo.toml"
}

mac_bundle_init() {
	tool=$1
	repo=$2
	stage_prefix=$3

	[ -n "$repo" ] || fail "missing repository path"
	[ "$(uname -s)" = Darwin ] || fail "run this on the Mac"
	version=$(read_workspace_version)
	[ -n "$version" ] || fail "cannot read the version from $repo/Cargo.toml"

	if [ "${DESKSTREAM_ADHOC_SIGN:-0}" = "1" ]; then
		if [ -n "${DESKSTREAM_SIGN_IDENTITY:-}" ] && [ "$DESKSTREAM_SIGN_IDENTITY" != "-" ]; then
			fail "DESKSTREAM_ADHOC_SIGN=1 cannot be combined with DESKSTREAM_SIGN_IDENTITY=$DESKSTREAM_SIGN_IDENTITY"
		fi
		identity_name="-"
	else
		identity_name=${DESKSTREAM_SIGN_IDENTITY:-$default_identity_name}
	fi

	if [ "$identity_name" = "-" ] && [ "${DESKSTREAM_HARDENED_RUNTIME:-0}" = "1" ]; then
		fail "DESKSTREAM_HARDENED_RUNTIME=1 requires a signing certificate, not ad-hoc signing"
	fi

	ci_keychain=0
	keychain_locked_by_us=0
	if [ "$identity_name" = "-" ]; then
		keychain=
	elif [ -n "${DESKSTREAM_SIGN_KEYCHAIN:-}" ]; then
		ci_keychain=1
		keychain=$DESKSTREAM_SIGN_KEYCHAIN
		[ -f "$keychain" ] || fail "signing keychain does not exist: $keychain"
	else
		if [ -z "${DESKSTREAM_SIGNING_PASSWORD:-}" ] && ! (exec </dev/tty) 2>/dev/null; then
			fail "run this in a terminal, which asks for the signing keychain's password, or set DESKSTREAM_SIGNING_PASSWORD"
		fi
		# Kept out of the app's data folder, which the app creates and moves on its first start.
		keychain=${DESKSTREAM_SIGNING_KEYCHAIN:-$HOME/Library/Keychains/deskstream-signing.keychain-db}
	fi

	target_dir=${CARGO_TARGET_DIR:-$repo/target}
	stage=$(mktemp -d -t "$stage_prefix")
	trap 'rm -rf "$stage"' EXIT
	app="$stage/$app_name.app"
}

build_app() {
	echo "$tool: building $package $version"
	(cd "$repo" && cargo build --release --locked -p "$package")
	mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
	(cd "$repo" && cargo run --locked --release -p deskstream-app-icon -- "$app/Contents/Resources/deskstream.icns")
	cp "$target_dir/release/$executable" "$app/Contents/MacOS/$executable"
	cp "$repo/LICENSE" "$repo/crates/audio/LICENSE-opus" "$repo/crates/launcher/ui/Lucide-LICENSE.txt" "$repo/crates/launcher/ui/Syne-OFL.txt" "$app/Contents/Resources/"
}

write_info_plist() {
	cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>$display_name</string>
	<key>CFBundleExecutable</key>
	<string>$executable</string>
	<key>CFBundleIconFile</key>
	<string>deskstream.icns</string>
	<key>CFBundleIdentifier</key>
	<string>$bundle_id</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>$display_name</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSHasLocalizedDisplayName</key>
	<true/>
	<key>LSMinimumSystemVersion</key>
	<string>14.2</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSAudioCaptureUsageDescription</key>
	<string>$display_name sends this Mac's sound to the device you are connected from.</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSLocalNetworkUsageDescription</key>
	<string>$display_name connects to computers running $display_name on your network.</string>
	<key>NSMicrophoneUsageDescription</key>
	<string>$display_name sends your microphone to the computer you are connected to, when you turn it on.</string>
</dict>
</plist>
PLIST
	# With LSHasLocalizedDisplayName, Finder takes the name from here rather than the file name.
	mkdir -p "$app/Contents/Resources/en.lproj"
	cat >"$app/Contents/Resources/en.lproj/InfoPlist.strings" <<STRINGS
CFBundleDisplayName = "$display_name";
CFBundleName = "$display_name";
STRINGS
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
# Each step runs even when the other fails, and a failure fails the run.
close_keychain() {
	closed=0
	if ! eval "security list-keychains -d user -s $search_list"; then
		echo "$tool: could not restore the keychain search list" >&2
		closed=1
	fi
	if [ "$keychain_locked_by_us" = "1" ] && [ -f "$keychain" ] && ! security lock-keychain "$keychain"; then
		echo "$tool: could not lock $keychain" >&2
		closed=1
	fi
	return "$closed"
}

sign_app() {
	if [ "$identity_name" = "-" ]; then
		echo "$tool: ad-hoc signing $app"
		codesign --force --sign - --identifier "$bundle_id" --timestamp=none "$app" ||
			fail "codesign could not ad-hoc sign $app"
		codesign --verify --deep --strict "$app" || fail "the signature of $app does not verify"
		requirement=$(codesign -d -r - "$app" 2>&1)
		return 0
	fi

	# Checked before anything changes: restoring an empty list would drop the login keychain.
	search_list=$(security list-keychains -d user) || fail "could not read the keychain search list"
	[ -n "$search_list" ] || fail "the keychain search list is empty"
	search_list=$(printf '%s\n' "$search_list" | tr '\n' ' ')
	trap 'close_keychain || true; rm -rf "$stage"' EXIT
	trap 'exit 130' INT TERM HUP
	if [ "$ci_keychain" = "1" ]; then
		if [ -n "${DESKSTREAM_SIGNING_PASSWORD:-}" ]; then
			keychain_locked_by_us=1
			keychain_security unlock-keychain "$keychain" || fail "could not unlock $keychain"
		fi
	else
		keychain_locked_by_us=1
		if [ -f "$keychain" ]; then
			keychain_security unlock-keychain "$keychain" || fail "could not unlock $keychain"
		else
			create_identity
		fi
	fi
	eval "security list-keychains -d user -s $search_list \"\$keychain\""
	if [ "${DESKSTREAM_HARDENED_RUNTIME:-0}" = "1" ]; then
		codesign --force --sign "$identity_name" --keychain "$keychain" --identifier "$bundle_id" \
			--options runtime --timestamp "$app" || fail "codesign could not sign $app"
	else
		codesign --force --sign "$identity_name" --keychain "$keychain" --identifier "$bundle_id" \
			--timestamp=none "$app" || fail "codesign could not sign $app"
	fi
	close_keychain || fail "the signing keychain was left open; see above"
	trap 'rm -rf "$stage"' EXIT
	codesign --verify --deep --strict "$app" || fail "the signature of $app does not verify"
	requirement=$(codesign -d -r - "$app" 2>&1)
	case $requirement in
	*"certificate leaf"*) ;;
	*) fail "the designated requirement does not pin the certificate: $requirement" ;;
	esac
}

build_signed_app() {
	build_app
	write_info_plist
	sign_app
}

print_designated_requirement() {
	echo "$tool: $requirement" | sed -n "s/.*designated => /$tool: designated requirement: /p"
}
