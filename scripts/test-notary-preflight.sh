#!/bin/sh
# Drive scripts/notary-preflight.sh and its place in package-macos.sh with a fake xcrun and cargo
# and a throwaway P-256 key. Runs anywhere with sh, openssl and base64.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
failures=0

# The fake xcrun answers as $XCRUN_REPLY says and logs that it ran.
cat >"$work/bin/xcrun" <<'EOF'
#!/bin/sh
echo xcrun >>"$CALLS"
case $XCRUN_REPLY in
    ok) echo '{"history":[]}' ;;
    401) echo 'private output from the probe'; echo 'Error: HTTP status code: 401. Unable to authenticate. Unauthenticated' >&2; exit 1 ;;
    503) echo 'Error: HTTP status code: 503. Service Unavailable' >&2; exit 1 ;;
    offline) echo 'Error: The Internet connection appears to be offline. (NSURLErrorDomain -1009)' >&2; exit 1 ;;
    hang) exec sleep 10 ;;
esac
EOF
cat >"$work/bin/cargo" <<'EOF'
#!/bin/sh
echo cargo >>"$CALLS"
exit 1
EOF
chmod +x "$work/bin/xcrun" "$work/bin/cargo"
for curve in P-256 P-384; do
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:$curve -pkeyopt ec_param_enc:named_curve -out "$work/$curve.p8"
done
mv "$work/P-256.p8" "$work/key.p8"
mv "$work/P-384.p8" "$work/wrong-curve.p8"
printf -- '-----BEGIN PRIVATE KEY-----\nnot base64!\n-----END PRIVATE KEY-----\n' >"$work/garbled.p8"
openssl pkcs8 -topk8 -nocrypt -in "$work/key.p8" -outform DER -out "$work/key.der"
write_truncated_key() {
    head -n 1 "$work/key.p8"
    head -c "$1" "$work/key.der" | base64
    tail -n 1 "$work/key.p8"
}
write_truncated_key 1 >"$work/lone-tag.p8"
# Keep the P-256 algorithm header, then stop at the private-key field.
write_truncated_key 28 >"$work/truncated.p8"

# check <name> <expected exit> <expected text> <expected xcrun calls> [VAR=value ...] -- command...
check() {
    name=$1 want_status=$2 want_text=$3 want_calls=$4
    shift 4
    : >"$work/calls"
    if env PATH="$work/bin:$PATH" CALLS="$work/calls" XCRUN_REPLY=ok \
        NOTARY_KEY="$work/key.p8" NOTARY_KEY_ID=DUMMYKEY01 NOTARY_ISSUER=00000000-0000-0000-0000-000000000000 \
        "$@" >"$work/out" 2>&1; then status=0; else status=$?; fi
    calls=$(tr '\n' ' ' <"$work/calls" | sed 's/ $//')
    if [ "$status" != "$want_status" ] || { [ -n "$want_text" ] && ! grep -q -e "$want_text" "$work/out"; } || [ "$calls" != "$want_calls" ]; then
        printf 'FAIL %s: exit %s (want %s), calls "%s" (want "%s"), output:\n' "$name" "$status" "$want_status" "$calls" "$want_calls"
        sed 's/^/    /' "$work/out"
        failures=$((failures + 1))
    else
        printf 'ok   %s\n' "$name"
    fi
}

preflight=scripts/notary-preflight.sh
check "accepted credentials pass" 0 "accepted the notarization key" xcrun $preflight
check "a rejected key fails" 1 "HTTP 401" xcrun XCRUN_REPLY=401 $preflight
check "a server error only warns" 0 "warning:.*HTTP 503" xcrun XCRUN_REPLY=503 $preflight
check "a network error only warns" 0 "warning:.*network error" xcrun XCRUN_REPLY=offline $preflight
check "a hung check times out and warns" 0 "warning:.*within 1s" xcrun XCRUN_REPLY=hang $preflight 1
check "an unset setting fails before asking Apple" 1 "unset: NOTARY_ISSUER" "" NOTARY_ISSUER= $preflight
check "a missing key file fails" 1 "does not exist" "" NOTARY_KEY="$work/absent.p8" $preflight
check "garbled base64 fails" 1 "not valid base64" "" NOTARY_KEY="$work/garbled.p8" $preflight
check "a key on another curve fails" 1 "EC P-256" "" NOTARY_KEY="$work/wrong-curve.p8" $preflight
check "a lone DER tag fails" 1 "EC P-256" "" NOTARY_KEY="$work/lone-tag.p8" $preflight
check "a truncated P-256 key fails before the network probe" 1 "malformed PKCS#8" "" NOTARY_KEY="$work/truncated.p8" XCRUN_REPLY=offline $preflight
check "the diagnostic never repeats notarytool's output" 1 "NOTARY_KEY_ID" xcrun XCRUN_REPLY=401 $preflight
if grep -q -e 'Unable to authenticate' -e 'private output from the probe' "$work/out"; then
    echo "FAIL the 401 diagnostic repeated notarytool's output"; failures=$((failures + 1))
fi

# In package-macos.sh the check runs before any build, and only for a signed, notarized build.
package="PYO3_CONFIG_FILE=/dev/null scripts/package-macos.sh $work/Mercury.app"
check "a signed build checks before compiling" 1 "HTTP 401" xcrun XCRUN_REPLY=401 CODESIGN_IDENTITY=Dummy sh -c "$package"
check "a signed build compiles after a passing check" 1 "" "xcrun cargo" CODESIGN_IDENTITY=Dummy sh -c "$package"
check "an unsigned build skips the check" 1 "" cargo CODESIGN_IDENTITY= sh -c "$package"
check "a build without a notary key skips the check" 1 "" cargo CODESIGN_IDENTITY=Dummy NOTARY_KEY= sh -c "$package"

[ "$failures" = 0 ] || { echo "$failures notary preflight check(s) failed"; exit 1; }
