#!/bin/bash
# Build and sign desktop-mcp.
#
# WHY THIS EXISTS, WHEN `cargo build --release` IS RIGHT THERE
#
# Signing is not cosmetic. macOS records the Screen Recording grant against the
# code's designated requirement, and for an unsigned binary that requirement is
# its cdhash — a hash of the build. Rebuild, and the grant silently stops
# matching while System Settings still shows the switch as on. The symptom is
# nasty: capture keeps "succeeding" and returns a picture of the wallpaper.
# Signing with a certificate makes the requirement "identifier X, signed by
# certificate leaf Y", which survives rebuilds. See scripts/setup-signing.sh.
#
#   ./scripts/build.sh                 build and sign in place
#   ./scripts/build.sh --adhoc         sign ad-hoc: no keychain needed, but the
#                                      grant binds to this build's cdhash and
#                                      must be re-granted after every rebuild
#   ./scripts/build.sh --service       also install as a LaunchAgent running the
#                                      HTTP transport, and restart it
#   ./scripts/build.sh --no-sign       build only, for a throwaway test
#
# Environment:
#   SIGNING_IDENTITY   code-signing identity name      (default desktop-mcp-dev)
#   SIGNING_KEYCHAIN   keychain holding that identity  (default desktop-mcp-signing)
#   APP_ID             the identifier TCC records      (default au.com.scottellis.desktopmcp)
#   AGENT_LABEL        LaunchAgent label for --service (default com.sje397.desktop-mcp)
set -euo pipefail

cd "$(dirname "$0")/.."

# cargo lives in ~/.cargo/bin, which only an interactive login shell puts on
# PATH. A non-login caller (launchd, cron, a build runner) sees "command not
# found", which reads like a broken toolchain rather than a missing PATH entry.
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    PATH="$HOME/.cargo/bin:$PATH"
fi

# A DEDICATED IDENTITY, NOT THE SHARED clint-dev ONE (Scott, 2026-12-05).
#
# TCC grants anchor on the designated requirement: identifier AND certificate
# leaf. Two apps on one certificate hold separate grants today, but the moment
# either build loses its identifier the requirement collapses to the leaf
# alone and every binary carrying that leaf satisfies both apps' grants — the
# permissions merge. A dedicated leaf removes that class structurally, and
# keeps this app's permission set visibly its own in System Settings.
#
# Cost, once: the existing grants for this app are anchored to the old leaf,
# so after the switch macOS sees a new app and Screen Recording and
# Accessibility must be granted again. clint keeps its own grants untouched.
IDENTITY="${SIGNING_IDENTITY:-desktop-mcp-dev}"
KEYCHAIN="${SIGNING_KEYCHAIN:-$HOME/Library/Keychains/desktop-mcp-signing.keychain-db}"
PASSWORD_FILE="${SIGNING_DIR:-$HOME/Library/Application Support/desktop-mcp/signing}/keychain-password"
APP_ID="${APP_ID:-au.com.scottellis.desktopmcp}"
AGENT_LABEL="${AGENT_LABEL:-com.sje397.desktop-mcp}"
BIN="target/release/desktop-mcp"

SIGN=1
USE_CERT=1
SERVICE=0
for arg in "$@"; do
    case "$arg" in
        --no-sign) SIGN=0 ;;
        --adhoc)   USE_CERT=0 ;;
        --service) SERVICE=1 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

if [ "$SIGN" = 1 ] && [ "$USE_CERT" = 1 ]; then
    if [ ! -f "$PASSWORD_FILE" ]; then
        echo "no signing password at $PASSWORD_FILE" >&2
        echo "run ./scripts/setup-signing.sh first, or build with --adhoc" >&2
        exit 1
    fi
    # The signing keychain locks after a reboot, and codesign cannot prompt for
    # it here: a locked keychain fails with "User interaction is not allowed",
    # which reads like a permissions problem and is not one. Unlock first, so
    # any failure after this point is about trust rather than lock state.
    if [ -f "$KEYCHAIN" ]; then
        security unlock-keychain -p "$(cat "$PASSWORD_FILE")" "$KEYCHAIN" || {
            echo "could not unlock $KEYCHAIN" >&2
            exit 1
        }
    fi
fi

cargo build --release

if [ "$SIGN" = 0 ]; then
    echo "built $BIN (unsigned)"
    exit 0
fi

# The identifier is not cosmetic: it is the name the privacy grant is recorded
# under, alongside the certificate. Changing it makes the app a stranger to
# every grant it already holds.
sign() {
    local id="$1"
    shift
    if [ "$USE_CERT" = 1 ]; then
        codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" \
            --timestamp=none --identifier "$id" "$@"
    else
        codesign --force --sign - --timestamp=none --identifier "$id" "$@"
    fi
}

sign "$APP_ID" "$BIN" || {
    echo "signing failed. 'no identity found' means the certificate is not" >&2
    echo "trusted yet: ./scripts/setup-signing.sh --grant-trust" >&2
    exit 1
}

# Read the signature back. A build reported as signed that does not carry the
# requirement its mode promises is exactly the failure this script exists to
# prevent, so each mode asserts the one it actually produces.
requirement="$(codesign -d -r- "$BIN" 2>&1)"
if [ "$USE_CERT" = 1 ]; then
    echo "$requirement" | grep -q "certificate leaf" || {
        echo "signed, but the designated requirement is not certificate-based:" >&2
        echo "$requirement" >&2
        echo "that grant will not survive a rebuild." >&2
        exit 1
    }
else
    # An identifier-only requirement is stable across rebuilds but TCC will not
    # RECORD a grant on it — the dialog appears, System Settings opens, no row
    # is written. A requirement that matches any binary claiming the name gives
    # TCC nothing to anchor to. So ad-hoc must stay cdhash-anchored and own the
    # cost: a fresh grant per rebuild.
    echo "$requirement" | grep -q 'cdhash H' || {
        echo "ad-hoc signed, but the requirement has no cdhash anchor:" >&2
        echo "$requirement" >&2
        echo "TCC cannot record a grant for that; use plain --sign -." >&2
        exit 1
    }
    echo "  ad-hoc signature: cdhash-anchored, so this build needs a fresh"
    echo "  Screen Recording grant before capture works."
fi
codesign --verify --strict --verbose=1 "$BIN" 2>&1 | sed 's/^/  /'

echo "built $BIN"
echo "  signed with $([ "$USE_CERT" = 1 ] && echo "$IDENTITY" || echo "ad-hoc")"
echo "  $requirement"

if [ "$SERVICE" = 0 ]; then
    exit 0
fi

# --- optional: run it as a LaunchAgent -------------------------------------
#
# The HTTP transport exists because a stdio child of a LaunchDaemon lives
# outside the user's GUI session, where macOS will not return other
# applications' window content to a capture no matter what is granted. A
# LaunchAgent in gui/<uid> is inside the session, so it can.
INSTALL_DIR="$HOME/Applications/desktop-mcp"
PLIST="$HOME/Library/LaunchAgents/$AGENT_LABEL.plist"
LOG_DIR="$HOME/Library/Logs"

mkdir -p "$INSTALL_DIR" "$LOG_DIR"
cp "$BIN" "$INSTALL_DIR/desktop-mcp"
# Sign the installed copy too. The copy is what runs, and it has to be the code
# that holds the grant, not the one left behind in target/.
sign "$APP_ID" "$INSTALL_DIR/desktop-mcp"

cat > "$PLIST" <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$AGENT_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$INSTALL_DIR/desktop-mcp</string>
    <string>--http</string>
    <string>127.0.0.1:8777</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>$LOG_DIR/desktop-mcp.log</string>
  <key>StandardErrorPath</key>
  <string>$LOG_DIR/desktop-mcp.log</string>
</dict>
</plist>
PLIST_END

# bootout/bootstrap rather than kickstart: the job's program changed, and
# launchd keeps the definition it was bootstrapped with.
launchctl bootout "gui/$(id -u)/$AGENT_LABEL" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$PLIST"
sleep 1
launchctl print "gui/$(id -u)/$AGENT_LABEL" >/dev/null 2>&1 || {
    echo "the agent did not load; check $LOG_DIR/desktop-mcp.log" >&2
    exit 1
}

echo "installed $INSTALL_DIR and started $AGENT_LABEL on http://127.0.0.1:8777/mcp"
