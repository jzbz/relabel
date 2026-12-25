#!/bin/sh
# Sign, notarise and staple relabel.app on the macOS machine holding the
# Developer ID Application signing key.
#
# CI builds the universal relabel.app and uploads it unsigned as a workflow
# artifact. The Developer ID key never goes near CI.
#
#   ./packaging/macos-sign.sh relabel-v0.1.0-macos-universal.zip
#
# Run with --setup for one-time keychain and notarytool instructions.
set -eu

PROFILE="${RELABEL_NOTARY_PROFILE:-relabel-notary}"

die() { printf '\nerror: %s\n' "$*" >&2; exit 1; }
step() { printf '\n== %s\n' "$*"; }

run() {
    _out=$("$@" 2>&1); _rc=$?
    [ -n "$_out" ] && printf '%s\n' "$_out" | sed 's/^/  /'
    return $_rc
}

if [ "${1:-}" = "--setup" ]; then
    cat <<'SETUP'
One-time setup on the signing Mac
---------------------------------

1. Developer ID Application certificate in this Mac's keychain:

       security find-identity -v -p codesigning

   If multiple unexpired certificates share the same name, pick the newer by
   its 40-character SHA-1 hash:

       RELABEL_SIGN_IDENTITY=<SHA-1> ./packaging/macos-sign.sh <zip>

2. App Store Connect API key stored as a notarytool profile:

       xcrun notarytool store-credentials relabel-notary \
         --key ~/path/to/AuthKey_XXXXXXXXXX.p8 \
         --key-id XXXXXXXXXX \
         --issuer aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee

3. No entitlements file is needed: NSBluetoothAlwaysUsageDescription is an
   Info.plist TCC usage description rather than a hardened-runtime entitlement.
SETUP
    exit 0
fi

INPUT="${1:-}"
[ -n "$INPUT" ] || die "usage: $0 <unsigned .zip | relabel.app>   (or --setup)"
[ -e "$INPUT" ] || die "no such file: $INPUT"

command -v xcrun >/dev/null 2>&1 || die "xcrun not found — run this on macOS with Command Line Tools installed"

step "Preflight"

IDENTITIES=$(security find-identity -v -p codesigning 2>&1) \
    || die "security find-identity failed:
$(printf '%s\n' "$IDENTITIES" | sed 's/^/    /')"
DEVIDS=$(printf '%s\n' "$IDENTITIES" \
    | sed -n 's/^ *[0-9][0-9]*) \([0-9A-Fa-f]\{40\}\) "\(Developer ID Application: .*\)"$/\1 \2/p' \
    | awk '{ print toupper(substr($0, 1, 40)) substr($0, 41) }' | sort -u)

WANT="${RELABEL_SIGN_IDENTITY:-}"
HEX=$(printf '%s' "$WANT" | tr -d ' :')
if [ -z "$WANT" ]; then
    MATCHES=$DEVIDS
elif [ ${#HEX} -eq 40 ] && [ -z "$(printf '%s' "$HEX" | tr -d '0-9A-Fa-f')" ]; then
    WANT=$(printf '%s' "$HEX" | tr 'a-f' 'A-F')
    MATCHES=$(printf '%s\n' "$DEVIDS" \
        | WANT="$WANT" awk 'substr($0, 1, 40) == ENVIRON["WANT"]')
else
    MATCHES=$(printf '%s\n' "$DEVIDS" \
        | WANT="$WANT" awk 'substr($0, 42) == ENVIRON["WANT"]')
fi

case $(printf '%s' "$MATCHES" | awk 'END { print NR }') in
    1)
        IDENTITY=${MATCHES%% *}
        IDENTITY_NAME=${MATCHES#* }
        ;;
    0)
        die "no matching 'Developer ID Application' identity found. Run '$0 --setup'."
        ;;
    *)
        die "multiple Developer ID Application identities found:
$(printf '%s\n' "$MATCHES" | sed 's/^/    /')
  Set RELABEL_SIGN_IDENTITY=<SHA-1> and re-run."
        ;;
esac
echo "  identity:  $IDENTITY_NAME"
echo "             SHA-1 $IDENTITY"

xcrun notarytool history --keychain-profile "$PROFILE" >/dev/null 2>&1 \
    || die "notarytool profile '$PROFILE' failed; run '$0 --setup' or set RELABEL_NOTARY_PROFILE."
echo "  notary:    profile '$PROFILE' authenticates"

if ! security show-keychain-info 2>&1 | grep -qi "no-timeout\|timeout"; then
    die "login keychain is locked; run 'security unlock-keychain' first."
fi
echo "  keychain:  unlocked"

WORK=$(mktemp -d) || die "could not create temporary directory"
PARTIAL=
trap 'rm -rf "$WORK"; [ -z "$PARTIAL" ] || rm -f "$PARTIAL"' EXIT

case "$INPUT" in
    *.zip)
        step "Unpacking $INPUT"
        ditto -x -k "$INPUT" "$WORK" || die "could not unpack $INPUT"
        APP=$(find "$WORK" -maxdepth 1 -name '*.app' | head -1)
        [ -n "$APP" ] || die "no .app inside $INPUT"
        OUTDIR=$(cd "$(dirname "$INPUT")" && pwd)
        BASE=$(basename "$INPUT" .zip)
        ;;
    *.app)
        APP="$WORK/$(basename "$INPUT")"
        cp -R "$INPUT" "$APP" || die "could not copy $INPUT"
        OUTDIR=$(cd "$(dirname "$INPUT")" && pwd)
        BASE=$(basename "$INPUT" .app)
        ;;
    *) die "expected a .zip or a .app, got: $INPUT" ;;
esac
echo "  bundle:    $(basename "$APP")"
echo "  arches:    $(lipo -archs "$APP/Contents/MacOS/relabel" 2>/dev/null || echo '?')"

xattr -cr "$APP"

step "Signing"
run codesign --sign "$IDENTITY" \
             --force --timestamp --options runtime \
             --verbose "$APP" \
    || die "codesign failed"

run codesign --verify --deep --strict --verbose=2 "$APP" \
    || die "signature verification failed immediately after signing"

step "Notarising"
SUBMIT="$WORK/submit.zip"
ditto -c -k --keepParent "$APP" "$SUBMIT"

set +e
OUT=$(xcrun notarytool submit "$SUBMIT" --keychain-profile "$PROFILE" --wait 2>&1)
RC=$?
set -e
echo "$OUT" | sed 's/^/  /'

ID=$(echo "$OUT" | sed -n 's/.*id: \([0-9a-f-][0-9a-f-]*\).*/\1/p' | head -1)
if [ $RC -ne 0 ] || ! echo "$OUT" | grep -q "status: Accepted"; then
    if [ -n "$ID" ]; then
        step "Notarisation log for $ID"
        xcrun notarytool log "$ID" --keychain-profile "$PROFILE" 2>&1 | sed 's/^/  /'
    fi
    die "notarisation did not return Accepted"
fi

step "Stapling"
run xcrun stapler staple "$APP" || die "stapling failed"

step "Re-packing"
FINAL="$OUTDIR/$BASE.zip"
PARTIAL="$OUTDIR/.$BASE.zip.partial"
rm -f "$PARTIAL"
ditto -c -k --keepParent "$APP" "$PARTIAL" || die "could not write $PARTIAL"

step "Verifying the zip that will ship"
mkdir "$WORK/check"
ditto -x -k "$PARTIAL" "$WORK/check" || die "could not unpack $PARTIAL"
SHIP="$WORK/check/$(basename "$APP")"
[ -d "$SHIP" ] || die "$PARTIAL does not contain $(basename "$APP")"

run xcrun stapler validate "$SHIP" || die "stapled ticket invalid"
run codesign --verify --deep --strict --verbose=2 "$SHIP" || die "codesign verify failed"
run spctl -a -vvv -t exec "$SHIP" || die "Gatekeeper rejected the bundle"
case "$_out" in
    *"source=Notarized Developer ID"*) ;;
    *) die "Gatekeeper did not report Notarized Developer ID" ;;
esac

mv -f "$PARTIAL" "$FINAL" || die "could not move $PARTIAL to $FINAL"
PARTIAL=

printf '\ndone: %s\n  shasum: %s\n' "$FINAL" "$(shasum -a 256 "$FINAL" | awk '{print $1}')"
