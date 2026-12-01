#!/usr/bin/env bash
# One release target through one phase. The release tasks run every target through
# build, then files, then manifest, so a failed upload leaves the previous release live.
#   release-target.sh expand [target...]   print the full target list (every target when empty)
#   release-target.sh build|files|manifest <target>
# Targets: mac, linux-cli, linux-desktop, windows, each optionally -arm64 or -x64.
# SUPLEX_RELEASE_CHANNEL=dev builds and publishes against the dev/ feed folders instead of stable/.
set -euo pipefail
cd "$(dirname "$0")/.."
all="mac-arm64 mac-x64 linux-cli-arm64 linux-cli-x64 linux-desktop-arm64 linux-desktop-x64 windows-arm64 windows-x64"
phase="${1:?phase: expand, build, files, or manifest}"
shift

expand() {
  # A target name has no quotes or blanks. A caller can send an empty list as '' or "",
  # or a list as one quoted word, so quotes separate names like blanks do.
  local list out=" " name names n
  list="$(printf '%s ' "$@" | tr "'\"" '  ')"
  set -f
  # shellcheck disable=SC2086 # split the list into names
  set -- $list
  set +f
  [[ $# -gt 0 ]] || { echo "$all"; return; }
  for name in "$@"; do
    case "$name" in
      mac|linux-cli|linux-desktop|windows) names="$name-arm64 $name-x64" ;;
      *) names="$name" ;;
    esac
    for n in $names; do
      [[ " $all " == *" $n "* ]] || { echo "Unknown release target $name. Targets: $all" >&2; return 1; }
      [[ "$out" == *" $n "* ]] || out+="$n "
    done
  done
  out="${out# }"
  echo "${out% }"
}

if [[ "$phase" == expand ]]; then
  expand "$@"
  exit
fi
target="${1:?target}"
[[ " $all " == *" $target "* ]] || { echo "Unknown release target $target. Targets: $all" >&2; exit 1; }
platform="${target%-*}"
arch="${target##*-}"
source scripts/onepassword.sh
onepassword_setup_service_account
export SUPLEX_DESKTOP_REUSE=1
# The build phase runs the publisher as a dry run, which checks every publish phase.
[[ "$phase" == build ]] || export SUPLEX_PUBLISH_PHASE="$phase"
export SUPLEX_RELEASE_CHANNEL="${SUPLEX_RELEASE_CHANNEL:-stable}"
case "$SUPLEX_RELEASE_CHANNEL" in stable|dev) ;; *) echo "SUPLEX_RELEASE_CHANNEL must be stable or dev" >&2; exit 1 ;; esac
# The env files name the stable Apple silicon feed; another channel uses its own folder beside it,
# so the apps it builds update from that folder and the publishers write only there.
channel_env() {
  op run --env-file "$1" -- bash -c 'export SUPLEX_DESKTOP_UPDATE_URL="$(printf %s "${SUPLEX_DESKTOP_UPDATE_URL:-}" | sed "s#/stable/#/$SUPLEX_RELEASE_CHANNEL/#")"; exec "$@"' _ "${@:2}"
}
signed() { channel_env apps/desktop/signing.env "$@"; }
published() { channel_env apps/desktop/release.env "$@"; }
case "$phase:$platform" in
  build:mac) SUPLEX_DESKTOP_ARCH=$arch pnpm run desktop:dist:signed ;;
  build:linux-cli) SUPLEX_LINUX_ARCH=$arch signed sh scripts/build-linux.sh ;;
  build:linux-desktop) SUPLEX_LINUX_ARCHES=$arch signed sh scripts/build-desktop-linux.sh ;;
  build:windows)
    # Optional Authenticode signing; without the item the installers show an unknown publisher.
    for name in AZURE_TENANT_ID AZURE_CLIENT_ID AZURE_CLIENT_SECRET AZURE_SIGNING_ENDPOINT AZURE_SIGNING_ACCOUNT AZURE_CERTIFICATE_PROFILE; do
      value="$(op read "op://Suplex/Azure Trusted Signing/$name" 2>/dev/null)" && export "$name=$value"
    done
    SUPLEX_WINDOWS_ARCHES=$arch signed bash scripts/build-desktop-windows.sh ;;
  files:mac|manifest:mac) SUPLEX_DESKTOP_ARCH=$arch published pnpm run desktop:publish ;;
  files:linux-cli|manifest:linux-cli) SUPLEX_LINUX_ARCH=$arch published bash scripts/publish-linux-release.sh ;;
  files:linux-desktop|manifest:linux-desktop) SUPLEX_DESKTOP_PLATFORM=linux SUPLEX_DESKTOP_ARCH=$arch published bash scripts/publish-desktop-platform-release.sh ;;
  files:windows|manifest:windows) SUPLEX_DESKTOP_PLATFORM=windows SUPLEX_DESKTOP_ARCH=$arch published bash scripts/publish-desktop-platform-release.sh ;;
  *) echo "Unknown phase $phase. Phases: expand, build, files, manifest" >&2; exit 1 ;;
esac
