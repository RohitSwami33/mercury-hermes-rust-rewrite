#!/bin/sh
# Check the App Store Connect notarization key before a signed macOS release build, so a revoked
# key, an unsigned agreement or a malformed .p8 fails in seconds instead of after compiling and
# signing. Reads NOTARY_KEY (the .p8 path), NOTARY_KEY_ID and NOTARY_ISSUER, as package-macos.sh does.
#
# Exit 1 when the credentials are malformed or Apple rejects them. A timeout, a network error or a
# server error only warns: notarization later retries on its own, so a blip must not stop a release.
# The diagnostic names the setting to check and never repeats notarytool's output or the key.
#
# Usage: scripts/notary-preflight.sh [timeout-seconds]   (default 30)
set -eu
timeout=${1:-30}

fail() { printf 'notary preflight: %s\n' "$1" >&2; exit 1; }
warn() { printf 'warning: notary preflight: %s; continuing to the build\n' "$1" >&2; exit 0; }

missing=
for name in NOTARY_KEY NOTARY_KEY_ID NOTARY_ISSUER; do
    eval "value=\${$name:-}"
    [ -n "$value" ] || missing="$missing $name"
done
[ -z "$missing" ] || fail "notarization settings are unset:$missing"
[ -f "$NOTARY_KEY" ] || fail "the NOTARY_KEY file does not exist"
[ -r "$NOTARY_KEY" ] || fail "the NOTARY_KEY file cannot be read"

# One PKCS#8 block holding an EC P-256 key (App Store Connect's ES256 key).
begin='-----BEGIN PRIVATE KEY-----'
end='-----END PRIVATE KEY-----'
key=$(tr -d '\r' < "$NOTARY_KEY" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//' | grep -v '^$' || true)
[ -n "$key" ] || fail "the NOTARY_KEY file is empty"
[ "$(printf '%s\n' "$key" | grep -c -x -e "$begin")" = 1 ] && [ "$(printf '%s\n' "$key" | grep -c -x -e "$end")" = 1 ] ||
    fail "the NOTARY_KEY file must hold exactly one PKCS#8 block ($begin)"
body=$(printf '%s\n' "$key" | sed -n "/^$begin\$/,/^$end\$/p" | sed '1d;$d')
[ -n "$body" ] || fail "the NOTARY_KEY file has an empty PKCS#8 block"
case $body in *-----*) fail "the NOTARY_KEY file has nested PEM markers" ;; esac
printf '%s' "$body" | tr -d '\n' | grep -q -x -E '[A-Za-z0-9+/]+={0,2}' || fail "the NOTARY_KEY file is not valid base64"
der=$(printf '%s' "$body" | tr -d '\n' | base64 -d | od -An -v -tx1 | tr -d ' \n')
algorithm=020100301306072a8648ce3d020106082a8648ce3d03010704
case $der in
    30??"$algorithm"* | 3081??"$algorithm"*) ;;
    *) fail "the NOTARY_KEY file does not hold an EC P-256 private key" ;;
esac

# The curve header alone cannot show that the private-key payload is intact.
command -v openssl >/dev/null 2>&1 || fail "openssl is required to validate NOTARY_KEY"
openssl pkcs8 -nocrypt -in "$NOTARY_KEY" >/dev/null 2>&1 ||
    fail "the NOTARY_KEY file holds a malformed PKCS#8 private key"

# A read-only call that needs valid credentials, stopped after $timeout seconds.
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
xcrun notarytool history --key "$NOTARY_KEY" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER" \
    --output-format json </dev/null >"$scratch/output" 2>&1 &
probe=$!
(sleep "$timeout"; : >"$scratch/timed-out"; kill "$probe") >/dev/null 2>&1 &
watchdog=$!
if wait "$probe"; then status=0; else status=$?; fi
kill "$watchdog" 2>/dev/null || true
[ ! -e "$scratch/timed-out" ] || warn "notarytool did not answer within ${timeout}s"
if [ "$status" = 0 ]; then
    printf 'notary preflight: App Store Connect accepted the notarization key\n'
    exit 0
fi

output=$scratch/output
http=$(grep -o -i -E '(HTTP status code|"?statusCode"?)[[:space:]]*:[[:space:]]*(Optional\()?[0-9]{3}' "$output" |
    head -n 1 | grep -o -E '[0-9]{3}$' || true)
case $http in
    401) fail "Apple rejected the notarization key (HTTP 401): check that the key is active and matches NOTARY_KEY_ID and NOTARY_ISSUER" ;;
    403) fail "Apple refused the notarization key (HTTP 403): check the key's role and any pending Apple Developer agreements" ;;
    ?*) warn "Apple answered HTTP $http" ;;
esac
if grep -q -i -E 'NSURLErrorDomain|kCFStreamErrorDomain|request timed out|network connection was lost|cannot find host|cannot connect to host|appears to be offline' "$output"; then
    warn "notarytool hit a network error"
fi
if grep -q -i -E "is invalid for '--(key|key-id|issuer)|Invalid option:|private key|invalid PEM|ASN\.?1|CryptoKit|couldn.t be opened|Unauthenticated|Invalid credentials|agreement is missing or has expired|signed the necessary legal agreements" "$output"; then
    fail "notarytool rejected the notarization settings: check NOTARY_KEY, NOTARY_KEY_ID and NOTARY_ISSUER"
fi
warn "notarytool exited with status $status without an authentication error"
