#!/bin/bash
# Build a distributable installer package.
#
# A .pkg rather than a .dmg, because this is not an application: there is
# nothing to drag anywhere. The payload is one executable at
# /usr/local/bin/desktop-mcp, a directory every macOS login shell already has on
# PATH, so an install is a single file in a single place and an uninstall is
# `rm` of that file.
#
#   ./scripts/package.sh              signed with the local certificate
#   ./scripts/package.sh --adhoc      signed ad-hoc: no keychain needed, but the
#                                     result needs a fresh permission grant after
#                                     every rebuild
#   ./scripts/package.sh --out <dir>  write the package somewhere other than dist/
set -euo pipefail

cd "$(dirname "$0")/.."

BUILD_ARGS=()
OUT="dist"
while [ $# -gt 0 ]; do
    case "$1" in
        --adhoc) BUILD_ARGS+=(--adhoc); shift ;;
        --out)   OUT="${2:?--out needs a directory}"; shift 2 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[ -n "$VERSION" ] || { echo "could not read the version from Cargo.toml" >&2; exit 1; }

# The identifier macOS records against the package. It must not change between
# versions: a different one is a different package that installs alongside
# rather than over. It is deliberately the same string APP_ID gives TCC, so the
# thing the installer is called and the thing a grant is recorded against cannot
# drift apart.
PKG_ID="${APP_ID:-au.com.scottellis.desktopmcp}"
BIN="target/release/desktop-mcp"
mkdir -p "$OUT"
PKG="$OUT/desktop-mcp-$VERSION.pkg"

# Not `"${BUILD_ARGS[@]}"` unconditionally: macOS ships bash 3.2, where
# expanding an EMPTY array under `set -u` is an unbound-variable error. The
# signed path has no arguments, so that is the branch that would break.
if [ "${#BUILD_ARGS[@]}" -gt 0 ]; then
    ./scripts/build.sh "${BUILD_ARGS[@]}"
else
    ./scripts/build.sh
fi

[ -f "$BIN" ] || { echo "build.sh did not produce $BIN" >&2; exit 1; }

# --- stage -----------------------------------------------------------------
#
# The payload root is the tree as it will land on disk: <root>/usr/local/bin.
# --install-location / then means the file arrives at /usr/local/bin/desktop-mcp
# with nothing to translate.

STAGE="$(mktemp -d)"
WORK="$(mktemp -d)"
cleanup() { rm -rf "$STAGE" "$WORK"; }
trap cleanup EXIT

mkdir -p "$STAGE/usr/local/bin"
cp "$BIN" "$STAGE/usr/local/bin/desktop-mcp"

# cp preserves a Mach-O signature, which is what makes the installed copy the
# same code identity as the one just signed — but "preserves" is the claim that
# matters here, so it is verified rather than assumed, on the staged copy that
# is about to become the payload.
codesign --verify --strict "$STAGE/usr/local/bin/desktop-mcp" || {
    echo "the staged copy does not verify: copying broke the signature" >&2
    exit 1
}

rm -f "$PKG"
pkgbuild --root "$STAGE" \
         --identifier "$PKG_ID" \
         --version "$VERSION" \
         --install-location "/" \
         --ownership recommended \
         "$PKG"

# --- verify the artefact, not the exit status ------------------------------
#
# pkgbuild exits 0 having written a package; whether that package installs the
# right binary where it claims is a separate question with its own answer. Pull
# the payload back out of the finished file and check it three ways: the path,
# the bytes, and that it still runs and answers the protocol.

payload="$(pkgutil --payload-files "$PKG")"
printf '%s\n' "$payload" | grep -qx '\./usr/local/bin/desktop-mcp' || {
    echo "the package payload does not contain ./usr/local/bin/desktop-mcp:" >&2
    printf '%s\n' "$payload" >&2
    exit 1
}
# The RAW listing also shows ./usr/local/bin/._desktop-mcp beside the binary, and
# that is not a stray file waiting to be installed. pkgbuild encodes each entry's
# extended attributes as an AppleDouble member — every file this box creates
# carries com.apple.provenance, which cannot even be removed: `xattr -cr` reports
# success and leaves it — and the extractor merges the member back into the
# file's attributes. The listing cannot tell a sidecar from an installed file, so
# the question is answered by extracting the payload rather than by reading the
# names in it. What lands must be exactly one file.

pkgutil --expand "$PKG" "$WORK/expanded"
mkdir -p "$WORK/landed"
# `pax -r`, not `pax -rz`: -z means "gunzip the input yourself", so pairing it
# with an already-decompressed stream makes pax read nothing and exit 0 having
# extracted an empty tree — which then reads as "the payload lands no files".
( cd "$WORK/landed" && gunzip -c "$WORK/expanded/Payload" | pax -r )
landed="$(cd "$WORK/landed" && find . -type f | sort | tr '\n' ' ')"
[ "$landed" = "./usr/local/bin/desktop-mcp " ] || {
    echo "the payload does not land as exactly one file; it lands as:" >&2
    printf '%s\n' "$landed" >&2
    exit 1
}
EXPANDED="$WORK/landed/usr/local/bin/desktop-mcp"

built_hash="$(shasum -a 256 "$BIN" | cut -d' ' -f1)"
payload_hash="$(shasum -a 256 "$EXPANDED" | cut -d' ' -f1)"
[ "$built_hash" = "$payload_hash" ] || {
    echo "the binary in the package is not the one just built" >&2
    exit 1
}

if ! verify_out="$(codesign --verify --strict "$EXPANDED" 2>&1)"; then
    echo "the binary in the package does not verify: ${verify_out:-no output}" >&2
    exit 1
fi
[ -z "$verify_out" ] || printf '%s\n' "$verify_out" | sed 's/^/  /'
requirement="$(codesign -d -r- "$EXPANDED" 2>&1)"

# Run it. A package that installs a binary which cannot answer an initialize is
# not a working installer, and every other check here would pass: size, path,
# hash and signature all describe a file, not a server.
handshake="$(
    printf '%s\n' \
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"package-check","version":"0"}}}' \
        '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
        '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
    | "$EXPANDED" 2>/dev/null || true
)"
printf '%s' "$handshake" | grep -q 'screen_capture' || {
    echo "the packaged binary did not answer tools/list:" >&2
    printf '%s\n' "$handshake" | head -5 >&2
    exit 1
}
tool_count="$(printf '%s' "$handshake" | grep -o '"name":"[a-z_]*"' | wc -l | tr -d ' ')"

# The signature on the PACKAGE is a separate thing from the signature on the
# binary inside it, and this one is absent: signing a package needs an Installer
# certificate, which is an Apple Developer ID. Reported rather than asserted, so
# the README can say truthfully what a downloader will meet.
pkg_signature="$(pkgutil --check-signature "$PKG" 2>&1 || true)"
pkg_signature_line="$(printf '%s\n' "$pkg_signature" | grep -i 'Status:' | head -1 || true)"

echo
echo "$PKG"
echo "  $(du -h "$PKG" | cut -f1) · sha256 $(shasum -a 256 "$PKG" | cut -d' ' -f1)"
echo "  payload:     /usr/local/bin/desktop-mcp · $tool_count tools answered tools/list"
printf '%s\n' "$requirement" | grep '^designated =>' | sed 's/^designated => /  requirement: /'
echo "  package:     ${pkg_signature_line:-pkgutil --check-signature said nothing}"
case "$requirement" in
    *"certificate leaf"*) ;;
    *) echo "  ad-hoc: every rebuild needs fresh Screen Recording and Accessibility grants" ;;
esac
