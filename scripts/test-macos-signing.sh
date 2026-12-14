#!/bin/sh
# Regression tests for scripts/check-macos-signing.sh.
set -eu

root_dir="$(cd "$(dirname "$0")/.." && pwd)"
script="$root_dir/scripts/check-macos-signing.sh"

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

write_stub() {
  path="$1"
  cat > "$path"
  chmod +x "$path"
}

printf '#!/bin/sh\nexit 0\n' > "$scratch/probe-src"
chmod +x "$scratch/probe-src"

# Non-macOS skips immediately without invoking codesign.
mkdir -p "$scratch/linux-bin"
write_stub "$scratch/linux-bin/uname" <<'SH'
#!/bin/sh
echo Linux
SH
write_stub "$scratch/linux-bin/codesign" <<'SH'
#!/bin/sh
echo "codesign must not run on Linux" >&2
exit 99
SH
PATH="$scratch/linux-bin:$PATH" SUPLEX_MACOS_SIGNING_PROBE_BIN="$scratch/probe-src" \
  sh "$script" || fail "non-macOS should exit 0"

# macOS stubs shared across scenarios.
mkdir -p "$scratch/mac-bin"
write_stub "$scratch/mac-bin/uname" <<'SH'
#!/bin/sh
echo Darwin
SH
write_stub "$scratch/mac-bin/launchctl" <<'SH'
#!/bin/sh
echo Background
SH

# 1. Successful signing exits 0.
write_stub "$scratch/mac-bin/codesign" <<'SH'
#!/bin/sh
[ "$1" = "--force" ] && [ "$2" = "--sign" ] && [ "$3" = "Developer ID Application" ] || exit 98
[ -f "$4" ] || exit 97
exit 0
SH
PATH="$scratch/mac-bin:$PATH" SUPLEX_MACOS_SIGNING_PROBE_BIN="$scratch/probe-src" \
  APPLE_SIGNING_IDENTITY="" sh "$script" || fail "successful signing should exit 0"

# 2. Locked login keychain reports unlock-keychain guidance.
write_stub "$scratch/mac-bin/codesign" <<'SH'
#!/bin/sh
echo "$4: errSecInternalComponent" >&2
exit 1
SH
write_stub "$scratch/mac-bin/security" <<'SH'
#!/bin/sh
case "$1" in
  login-keychain) echo '    "/Users/test/Library/Keychains/login.keychain-db"' ;;
  show-keychain-info) echo "User interaction is not allowed." >&2; exit 36 ;;
  *) exit 1 ;;
esac
SH
if output="$(PATH="$scratch/mac-bin:$PATH" SUPLEX_MACOS_SIGNING_PROBE_BIN="$scratch/probe-src" sh "$script" 2>&1)"; then
  fail "locked keychain should exit non-zero"
fi
case "$output" in
  *'security unlock-keychain "/Users/test/Library/Keychains/login.keychain-db"'*) ;;
  *) fail "locked keychain output missing unlock-keychain command: $output" ;;
esac
case "$output" in
  *"(Background)"*) ;;
  *) fail "locked keychain output missing launchctl session: $output" ;;
esac

# 3. Unlocked keychain with key ACL refusal reports set-key-partition-list guidance.
write_stub "$scratch/mac-bin/security" <<'SH'
#!/bin/sh
case "$1" in
  login-keychain) echo '    "/Users/test/Library/Keychains/login.keychain-db"' ;;
  show-keychain-info) echo 'Keychain "/Users/test/Library/Keychains/login.keychain-db" no-timeout' ;;
  *) exit 1 ;;
esac
SH
if output="$(PATH="$scratch/mac-bin:$PATH" SUPLEX_MACOS_SIGNING_PROBE_BIN="$scratch/probe-src" sh "$script" 2>&1)"; then
  fail "key ACL refusal should exit non-zero"
fi
case "$output" in
  *'security set-key-partition-list -S apple-tool:,apple:,codesign: -s "/Users/test/Library/Keychains/login.keychain-db"'*) ;;
  *) fail "ACL refusal output missing set-key-partition-list command: $output" ;;
esac

# 4. Missing signing identity reports certificate guidance.
write_stub "$scratch/mac-bin/codesign" <<'SH'
#!/bin/sh
echo "Developer ID Application: no identity found" >&2
exit 1
SH
if output="$(PATH="$scratch/mac-bin:$PATH" SUPLEX_MACOS_SIGNING_PROBE_BIN="$scratch/probe-src" sh "$script" 2>&1)"; then
  fail "missing identity should exit non-zero"
fi
case "$output" in
  *"Install the Developer ID Application certificate"*) ;;
  *) fail "missing identity output missing certificate guidance: $output" ;;
esac

echo "macos-signing checks passed"
