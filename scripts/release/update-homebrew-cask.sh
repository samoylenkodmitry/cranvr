#!/usr/bin/env bash
# Updates Casks/cranvr.rb in the Homebrew tap repository for a published release.
# Usage: update-homebrew-cask.sh [--dry-run] <version> <dmg-path>
#
# Environment:
#   CRANVR_HOMEBREW_TAP_REPO     Git URL of the tap (default: git@github.com:samoylenkodmitry/homebrew-cranvr.git)
#   CRANVR_HOMEBREW_TAP_SSH_KEY  Optional path to an SSH deploy key with write access to the tap
set -euo pipefail

dry_run=false
if [[ ${1:-} == --dry-run ]]; then
  dry_run=true
  shift
fi

if [[ $# -ne 2 ]]; then
  echo "Usage: update-homebrew-cask.sh [--dry-run] <version> <dmg-path>" >&2
  exit 2
fi

version=${1#v}
dmg_path=$2

if [[ ! ${version} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Version \"${version}\" is not MAJOR.MINOR.PATCH" >&2
  exit 1
fi
if [[ ! -f ${dmg_path} ]]; then
  echo "Disk image not found: ${dmg_path}" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256=$(sha256sum "${dmg_path}" | awk '{print $1}')
else
  sha256=$(shasum -a 256 "${dmg_path}" | awk '{print $1}')
fi

tap_repo=${CRANVR_HOMEBREW_TAP_REPO:-git@github.com:samoylenkodmitry/homebrew-cranvr.git}
workdir=$(mktemp -d "${RUNNER_TEMP:-/tmp}/cranvr-homebrew-tap.XXXXXX")
trap 'rm -rf "${workdir}"' EXIT

if [[ -n ${CRANVR_HOMEBREW_TAP_SSH_KEY:-} ]]; then
  chmod 600 "${CRANVR_HOMEBREW_TAP_SSH_KEY}"
  printf -v quoted_key '%q' "${CRANVR_HOMEBREW_TAP_SSH_KEY}"
  export GIT_SSH_COMMAND="ssh -i ${quoted_key} -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new"
fi

git clone --depth 1 "${tap_repo}" "${workdir}/tap"
cask="${workdir}/tap/Casks/cranvr.rb"
if [[ ! -f ${cask} ]]; then
  echo "Cask file not found in tap: Casks/cranvr.rb" >&2
  exit 1
fi

python3 - "${cask}" "${version}" "${sha256}" <<'PY'
import pathlib, re, sys

path = pathlib.Path(sys.argv[1])
version, sha = sys.argv[2], sys.argv[3]
text = path.read_text(encoding="utf-8")

text, n_ver = re.subn(r'(^\s*version\s+)"[^"]+"', rf'\1"{version}"', text, count=1, flags=re.M)
text, n_sha = re.subn(r'(^\s*sha256\s+)"[^"]+"', rf'\1"{sha}"', text, count=1, flags=re.M)
if n_ver != 1 or n_sha != 1:
    raise SystemExit(f"Expected 1 version and 1 sha256 stanza in {path} (matched {n_ver}, {n_sha})")

path.write_text(text, encoding="utf-8")
PY

cd "${workdir}/tap"
if git diff --quiet -- Casks/cranvr.rb; then
  echo "Homebrew cask is already at cranvr ${version} (${sha256})"
  exit 0
fi

git diff -- Casks/cranvr.rb
if ${dry_run}; then
  echo "Dry run complete; skipping commit and push"
  exit 0
fi

git config user.name "github-actions[bot]"
git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
git add Casks/cranvr.rb
git commit -m "Update cranvr to ${version}"
git push origin HEAD:main
echo "Updated Homebrew tap to cranvr ${version} (${sha256})"
