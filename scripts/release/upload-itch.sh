#!/usr/bin/env bash
# Pushes the release Mac DMG and Quest APK to itch.io with butler.
# Usage: upload-itch.sh <version> <dmg-path> <apk-path>
#
# Environment:
#   BUTLER_API_KEY      itch.io API key (required)
#   CRANVR_ITCH_TARGET  itch.io user/project (default: samoylenkodmitry/cranvr)
#   BUTLER_BIN          Optional path to butler binary
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "Usage: upload-itch.sh <version> <dmg-path> <apk-path>" >&2
  exit 2
fi

version=${1#v}
dmg_path=$2
apk_path=$3

if [[ ! ${version} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Version \"${version}\" is not MAJOR.MINOR.PATCH" >&2
  exit 1
fi
if [[ ! -f ${dmg_path} ]]; then
  echo "Disk image not found: ${dmg_path}" >&2
  exit 1
fi
if [[ ! -f ${apk_path} ]]; then
  echo "APK not found: ${apk_path}" >&2
  exit 1
fi

: "${BUTLER_API_KEY:?Missing BUTLER_API_KEY}"
target=${CRANVR_ITCH_TARGET:-samoylenkodmitry/cranvr}

workdir=""
cleanup() {
  [[ -n ${workdir} ]] && rm -rf "${workdir}"
}
trap cleanup EXIT

find_butler() {
  if [[ -n ${BUTLER_BIN:-} && -x ${BUTLER_BIN} ]]; then
    printf '%s\n' "${BUTLER_BIN}"
    return 0
  fi
  if command -v butler >/dev/null 2>&1; then
    command -v butler
    return 0
  fi
  if [[ -x "${HOME}/.local/bin/butler" ]]; then
    printf '%s\n' "${HOME}/.local/bin/butler"
    return 0
  fi
  return 1
}

if ! butler=$(find_butler); then
  case "$(uname -s)" in
    Linux) broth_platform=linux-amd64 ;;
    Darwin) broth_platform=darwin-amd64 ;;
    *) echo "Unsupported OS for automatic butler download: $(uname -s)" >&2; exit 1 ;;
  esac
  workdir=$(mktemp -d "${RUNNER_TEMP:-/tmp}/cranvr-butler.XXXXXX")
  curl --proto '=https' --tlsv1.2 --retry 5 --retry-connrefused \
    --location --silent --show-error --fail \
    --output "${workdir}/butler.zip" \
    "https://broth.itch.zone/butler/${broth_platform}/LATEST/archive/default"
  unzip -q -o "${workdir}/butler.zip" -d "${workdir}/bin"
  chmod +x "${workdir}/bin/butler"
  butler="${workdir}/bin/butler"
fi

echo "Pushing cranvr ${version} to itch.io (${target})"
"${butler}" push --if-changed "${dmg_path}" "${target}:macos-arm64" --userversion "${version}"
"${butler}" push --if-changed "${apk_path}" "${target}:quest-android" --userversion "${version}"
