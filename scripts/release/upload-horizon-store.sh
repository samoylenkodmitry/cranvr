#!/usr/bin/env bash
# Uploads a validated Meta Horizon Store APK with Meta's ovr-platform-util CLI.
# Usage: upload-horizon-store.sh [--validate-only] <apk-path> <version>
#
# Environment:
#   CRANVR_META_APP_ID           Numeric Meta Horizon App ID (required)
#   CRANVR_META_APP_SECRET       Meta Horizon App Secret (required)
#   CRANVR_META_RELEASE_CHANNEL  Target release channel (default: ALPHA)
#   CRANVR_META_AGE_GROUP        Age group (default: TEENS_AND_ADULTS)
#   CRANVR_META_DRAFT            Set to "true" to pass --draft (default: false)
#   OVR_PLATFORM_UTIL            Optional path to ovr-platform-util binary
set -euo pipefail

validate_only=false
if [[ ${1:-} == --validate-only ]]; then
  validate_only=true
  shift
fi

if [[ $# -ne 2 ]]; then
  echo "Usage: upload-horizon-store.sh [--validate-only] <apk-path> <version>" >&2
  exit 2
fi

apk_path=$1
version=${2#v}

if [[ ! -f ${apk_path} ]]; then
  echo "Horizon Store APK not found: ${apk_path}" >&2
  exit 1
fi
if [[ ! ${version} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Version \"${version}\" is not MAJOR.MINOR.PATCH" >&2
  exit 1
fi

: "${CRANVR_META_APP_ID:?Missing CRANVR_META_APP_ID}"
: "${CRANVR_META_APP_SECRET:?Missing CRANVR_META_APP_SECRET}"

channel=${CRANVR_META_RELEASE_CHANNEL:-ALPHA}
age_group=${CRANVR_META_AGE_GROUP:-TEENS_AND_ADULTS}
draft=${CRANVR_META_DRAFT:-false}

find_util() {
  if [[ -n ${OVR_PLATFORM_UTIL:-} && -x ${OVR_PLATFORM_UTIL} ]]; then
    printf '%s\n' "${OVR_PLATFORM_UTIL}"
    return 0
  fi
  if command -v ovr-platform-util >/dev/null 2>&1; then
    command -v ovr-platform-util
    return 0
  fi
  local candidates=(
    "${HOME}/.local/share/metavr/tools/platform-utils/ovr-platform-util"
    "${HOME}/Library/Application Support/metavr/tools/platform-utils/ovr-platform-util"
  )
  local candidate
  for candidate in "${candidates[@]}"; do
    if [[ -x ${candidate} ]]; then
      printf '%s\n' "${candidate}"
      return 0
    fi
  done
  return 1
}

if ! util=$(find_util); then
  metavr_bin=$(command -v metavr 2>/dev/null || printf '%s' "${HOME}/.metavr/bin/metavr")
  if [[ -x ${metavr_bin} ]]; then
    "${metavr_bin}" tools install platform-utils
    util=$(find_util)
  else
    echo "ovr-platform-util not found. Install it with metavr tools install platform-utils." >&2
    exit 1
  fi
fi

args=(
  upload-quest-build
  --app-id "${CRANVR_META_APP_ID}"
  --app-secret "${CRANVR_META_APP_SECRET}"
  --apk "${apk_path}"
  --channel "${channel}"
  --age-group "${age_group}"
  --notes "cranvr ${version}"
  --disable-progress-bar
)

if [[ ${draft} == true ]]; then
  args+=(--draft)
fi

if ${validate_only}; then
  args+=(--validate)
else
  args+=(--wait-for-postprocessing)
fi

echo "Running Meta Horizon Store upload for cranvr ${version} to channel ${channel}"
"${util}" "${args[@]}"
