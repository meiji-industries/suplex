#!/bin/sh
# Verifies that macOS codesign can sign with APPLE_SIGNING_IDENTITY before bumping versions or building.
# Catches locked keychains and non-GUI session ACL errors (errSecInternalComponent) in milliseconds.
set -eu

[ "$(uname -s)" = Darwin ] || exit 0

identity="${APPLE_SIGNING_IDENTITY:-Developer ID Application}"
probe_source="${SUPLEX_MACOS_SIGNING_PROBE_BIN:-/usr/bin/true}"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cp "$probe_source" "$tmp/probe"

if output="$(codesign --force --sign "$identity" "$tmp/probe" 2>&1)"; then
  exit 0
fi

case "$output" in
  *errSecInternalComponent*|*errSecInteractionNotAllowed*|*"User interaction is not allowed"*)
    login_keychain="$(security login-keychain 2>/dev/null | tr -d '[:space:]"')"
    [ -n "$login_keychain" ] || login_keychain="$HOME/Library/Keychains/login.keychain-db"
    session="$(launchctl managername 2>/dev/null || echo unknown)"
    if security show-keychain-info "$login_keychain" >/dev/null 2>&1; then
      cat >&2 <<EOF
macOS codesign failed for "$identity" even though "$login_keychain" is unlocked (session: $session):
$output

Allow codesign to use the signing key without a GUI prompt:
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s "$login_keychain"

Or run the release from a macOS GUI terminal.
EOF
    else
      cat >&2 <<EOF
macOS codesign failed for "$identity":
$output

The login keychain is locked or cannot prompt in this session ($session).
Unlock it, then rerun:
  security unlock-keychain "$login_keychain"

If codesign still fails in a non-GUI session (such as Herdr or SSH), allow codesign to use the signing key without a prompt:
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s "$login_keychain"
EOF
    fi
    ;;
  *)
    cat >&2 <<EOF
macOS codesign failed for "$identity":
$output

Install the Developer ID Application certificate in the login keychain or set APPLE_SIGNING_IDENTITY (see docs/updates.md).
EOF
    ;;
esac

exit 1
