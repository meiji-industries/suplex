#!/usr/bin/env bash
# Regression tests for `scripts/release-target.sh expand`.
# A release Move sends an empty target value as '' or "", and a list as one quoted word.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="$ROOT_DIR/scripts/release-target.sh"
ALL="mac-arm64 mac-x64 linux-cli-arm64 linux-cli-x64 linux-desktop-arm64 linux-desktop-x64 windows-arm64 windows-x64"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# expect_targets <expected> [args...]
expect_targets() {
  local expected="$1" actual
  shift
  actual="$(bash "$SCRIPT" expand "$@")" || fail "expand $* exited non-zero"
  [ "$actual" = "$expected" ] || fail "expand $*: expected '$expected', got '$actual'"
}

expect_targets "$ALL"
expect_targets "$ALL" ""
expect_targets "$ALL" "''"
expect_targets "$ALL" '""'
expect_targets "$ALL" " "
expect_targets "$ALL" "	"
expect_targets "$ALL" "" "  " "''"
expect_targets "linux-cli-x64" "" linux-cli-x64
expect_targets "linux-cli-x64" "'linux-cli-x64'"
expect_targets "mac-arm64 mac-x64" mac
expect_targets "mac-arm64 mac-x64 linux-cli-arm64 linux-cli-x64" "'mac" "linux-cli'"
expect_targets "mac-arm64 mac-x64 linux-cli-arm64 linux-cli-x64" "mac linux-cli"
expect_targets "windows-x64" windows-x64
expect_targets "mac-arm64 mac-x64 windows-x64" mac mac-x64 windows-x64 mac-arm64 windows-x64

# A glob must not expand to file names.
for unknown in nope "''nope''" mac-riscv '*'; do
  if output="$(bash "$SCRIPT" expand "$unknown" 2>&1)"; then
    fail "expand $unknown succeeded with '$output'"
  fi
  case "$output" in
    *"Unknown release target"*) ;;
    *) fail "expand $unknown: missing 'Unknown release target' in '$output'" ;;
  esac
done

echo "release-target tests passed"
