#!/bin/zsh
# Builds patched DXVK v3.2.1 (d3d11.dll and dxgi.dll for x64 and x32) with
# D3D11_RESOURCE_MISC_SHARED ID3D11Buffer support and null-safe DxvkKeyedMutex
# handling required by SteamVR's vrcompositor.exe on Mesa Venus.
#
# Usage: scripts/build-dxvk-venus.sh [OUT_DIR] [STOCK_DXVK_DIR]
#   OUT_DIR        Output directory (default: target/dxvk-3.2.1-venus)
#   STOCK_DXVK_DIR Optional unpacked upstream dxvk-3.2.1 tarball whose untouched
#                  DLLs (d3d9.dll, d3d10core.dll, d3d8.dll) are copied alongside
#                  the rebuilt d3d11.dll and dxgi.dll.
#
# Needs: mingw-w64 (x86_64 and i686), meson, ninja, glslangValidator, git.

set -euo pipefail

cranvr=${0:A:h:h}
out=${1:-${cranvr}/target/dxvk-3.2.1-venus}
out=${out:A}
stock=${2:-}
patch_file=${cranvr}/nvenc-host/dxvk/dxvk-3.2.1-venus-shared-buffer.patch
dxvk_tag=v3.2.1
dxvk_url=https://github.com/doitsujin/dxvk.git

for tool in x86_64-w64-mingw32-g++ i686-w64-mingw32-g++ meson ninja glslangValidator git; do
    if ! command -v "${tool}" >/dev/null; then
        print -u2 "Missing ${tool}"
        exit 1
    fi
done

if [[ ! -f ${patch_file} ]]; then
    print -u2 "Missing patch: ${patch_file}"
    exit 1
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/cranvr-dxvk-venus.XXXXXX")
trap 'rm -rf "${work}"' EXIT

src=${work}/dxvk
git clone --depth 1 --branch "${dxvk_tag}" --recurse-submodules --shallow-submodules "${dxvk_url}" "${src}"
git -C "${src}" apply --check "${patch_file}"
git -C "${src}" apply "${patch_file}"

if [[ -n ${stock} ]]; then
    stock=${stock:A}
    mkdir -p "${out}/x64" "${out}/x32"
    cp -a "${stock}/x64/." "${out}/x64/"
    cp -a "${stock}/x32/." "${out}/x32/"
else
    mkdir -p "${out}/x64" "${out}/x32"
fi

for pair in "x64:build-win64.txt" "x32:build-win32.txt"; do
    arch=${pair%%:*}
    cross=${pair#*:}
    build=${work}/build-${arch}
    meson setup --cross-file "${src}/${cross}" --buildtype release --strip "${build}" "${src}"
    ninja -C "${build}" src/dxgi/dxgi.dll src/d3d11/d3d11.dll
    cp "${build}/src/dxgi/dxgi.dll" "${out}/${arch}/dxgi.dll"
    cp "${build}/src/d3d11/d3d11.dll" "${out}/${arch}/d3d11.dll"
done

print "Patched DXVK ${dxvk_tag} (Venus shared-buffer): ${out}"
