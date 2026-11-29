#!/bin/zsh
# Installs cranvr's game support (Wine with DXMT and the OpenXR runtime) from a packed archive,
# without building anything: the cranvr app's "Set up game support" step runs this.
#
# Usage: scripts/install-game-support.sh [ARCHIVE]
#   Without an argument it downloads the release that game-support-version.txt names from
#   https://github.com/samoylenkodmitry/cranvr-game-support/releases and checks the archive against
#   the SHA-256 in game-support-sha256.txt. Both files sit beside this script, in the repository and
#   in the app, so the app installs only the archive that its own build names. An ARCHIVE from
#   scripts/package-game-support.sh is checked against the .sha256 beside it.
#
# It unpacks the archive and installs the stack with setup-wine.sh into $CRANVR_HOME/wine
# (default: ~/Library/Application Support/cranvr/wine).
# Rosetta 2 must be installed: softwareupdate --install-rosetta --agree-to-license

set -euo pipefail

fail() {
    print -u2 "FAIL: $1"
    exit 1
}

scripts=${0:A:h}
home=${CRANVR_HOME:-$HOME/Library/Application Support/cranvr}
version=$(tr -d '[:space:]' < "${scripts}/game-support-version.txt") || fail "could not read game-support-version.txt."
pinned=$(tr -d '[:space:]' < "${scripts}/game-support-sha256.txt") || fail "could not read game-support-sha256.txt."
release=https://github.com/samoylenkodmitry/cranvr-game-support/releases/download/v${version}/cranvr-game-support-macos.tar.xz

if ! arch -x86_64 /usr/bin/true 2>/dev/null; then
    fail "Rosetta 2 is missing. Install it first: softwareupdate --install-rosetta --agree-to-license"
fi

work=${home}/game-support-download
mkdir -p "${work}" || fail "could not create ${work}."
archive=${work}/cranvr-game-support-macos.tar.xz
if (( $# )); then
    cp "$1" "${archive}" || fail "could not copy the game support archive $1."
    if [[ -f $1.sha256 ]]; then
        expected=$(awk '{print $1}' "$1.sha256")
    else
        expected=""
    fi
else
    print "Downloading the game support ${version} (about 320 MB) from ${release%/*}"
    # HTTPS alone, also after a redirect, so nobody on the way can swap the archive's address
    curl_rc=0
    curl --proto '=https' --tlsv1.2 -fL --retry 3 --progress-bar -o "${archive}" "${release}" || curl_rc=$?
    if (( curl_rc != 0 )); then
        case ${curl_rc} in
            6|7|28) fail "The download did not reach its server. Check this Mac's internet connection." ;;
            *) fail "Downloading the game support archive failed (curl exit ${curl_rc})." ;;
        esac
    fi
    expected=${pinned}
fi

if [[ -n ${expected} ]]; then
    actual=$(shasum -a 256 "${archive}" | awk '{print $1}') || fail "could not check the archive's SHA-256."
    if [[ ${expected} != "${actual}" ]]; then
        fail "the archive's SHA-256 is ${actual}, cranvr expects ${expected}."
    fi
    print "Checked the archive's SHA-256"
fi

print "Unpacking"
unpacked=${work}/unpacked
rm -rf "${unpacked}"
mkdir -p "${unpacked}" || fail "could not create ${unpacked}."
tar -xf "${archive}" -C "${unpacked}" || fail "could not unpack the game support archive."
if [[ ! -d ${unpacked}/cranvr-game-support ]]; then
    fail "the game support archive did not contain cranvr-game-support."
fi

"${scripts}/setup-wine.sh" "${unpacked}/cranvr-game-support"

rm -rf "${work}"
print "Game support is installed."
