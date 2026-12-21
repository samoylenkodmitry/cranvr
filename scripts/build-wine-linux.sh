#!/usr/bin/env bash
# Builds the cross-platform patched Wine 11.10 DLLs shared between macOS and Linux/CranOS
# directly from cranvr's single source of truth in third_party/wine/patches:
#   - 0001-vkd3d-shader-hlsl-isnan-intrinsic.patch     -> wined3d.dll
#   - 0004-wininet-child-handles-under-the-lock.patch  -> wininet.dll
#   - 0006-wtsapi32-session-of-the-console-is-unlocked -> wtsapi32.dll
#   - 0007-user32-dwmgetdxsharedsurface-for-vrdesktop  -> user32.dll
#   - 0013-opengl32-share-sync-handles.patch           -> opengl32.dll + opengl32.so
#
# Usage: scripts/build-wine-linux.sh [OUT_DIR] [WINE_SRC_DIR]
set -euo pipefail

readonly repo=https://gitlab.winehq.org/wine/wine.git
readonly tag=wine-11.10
readonly commit=2cac6ccf33c0807f374dc96f5a20e35a2da86157

script_dir=$(cd "$(dirname "$0")" && pwd)
cranvr=$(cd "${script_dir}/.." && pwd)
out_dir=${1:-${cranvr}/third_party/wine/build-linux/bin}
src_dir=${2:-${cranvr}/third_party/wine/src-linux}
build_dir="$(dirname "${out_dir}")/wine"
patches_dir="${cranvr}/third_party/wine/patches"

readonly linux_patches=(
    0001-vkd3d-shader-hlsl-isnan-intrinsic.patch
    0004-wininet-child-handles-under-the-lock.patch
    0006-wtsapi32-session-of-the-console-is-unlocked.patch
    0007-user32-dwmgetdxsharedsurface-for-vrdesktop.patch
    0013-opengl32-share-sync-handles.patch
)

for tool in git make flex bison x86_64-w64-mingw32-gcc x86_64-w64-mingw32-strip; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "Missing ${tool}" >&2
        exit 1
    fi
done

if [[ ! -d "${src_dir}/.git" ]]; then
    git clone --depth 1 --branch "${tag}" "${repo}" "${src_dir}"
fi
if [[ "$(git -C "${src_dir}" rev-parse HEAD)" != "${commit}" ]]; then
    git -C "${src_dir}" fetch --depth 1 origin "${commit}"
    git -C "${src_dir}" checkout --quiet "${commit}"
fi

for p in "${linux_patches[@]}"; do
    patch_file="${patches_dir}/${p}"
    if git -C "${src_dir}" apply --reverse --check "${patch_file}" 2>/dev/null; then
        echo "Already applied: ${p}"
    elif git -C "${src_dir}" apply --check "${patch_file}" 2>/dev/null; then
        git -C "${src_dir}" apply "${patch_file}"
        echo "Applied: ${p}"
    else
        echo "FAIL: ${p} does not apply cleanly" >&2
        exit 1
    fi
done

mkdir -p "${build_dir}" "${out_dir}"
configure_args=(
    --enable-win64 --with-mingw
    --without-x --without-freetype --without-gnutls --without-sdl
    --without-pulse --without-alsa --without-cups --without-gstreamer
    --without-vulkan --without-opencl --without-pcap --without-usb
    --without-v4l2 --without-gphoto --without-sane --without-krb5
    --disable-tests
)
cflags="-O2 -ffile-prefix-map=${src_dir}=wine -ffile-prefix-map=${build_dir}=build"
if [[ ! -f "${build_dir}/Makefile" ]]; then
    (cd "${build_dir}" && CFLAGS="${cflags}" CROSSCFLAGS="${cflags}" "${src_dir}/configure" "${configure_args[@]}")
fi

jobs=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)
(cd "${build_dir}" && make -j"${jobs}" dlls/wined3d/all dlls/wininet/all dlls/wtsapi32/all dlls/user32/all dlls/opengl32/all)

for dll in wined3d wininet wtsapi32 user32 opengl32; do
    x86_64-w64-mingw32-strip -o "${out_dir}/${dll}.dll" "${build_dir}/dlls/${dll}/x86_64-windows/${dll}.dll"
done
if [[ -f "${build_dir}/dlls/opengl32/x86_64-unix/opengl32.so" ]]; then
    cp -f "${build_dir}/dlls/opengl32/x86_64-unix/opengl32.so" "${out_dir}/opengl32.so"
elif [[ -f "${build_dir}/dlls/opengl32/opengl32.so" ]]; then
    cp -f "${build_dir}/dlls/opengl32/opengl32.so" "${out_dir}/opengl32.so"
fi

echo "Built cranvr patched Wine 11.10 Linux/CranOS DLLs in ${out_dir}:"
ls -lh "${out_dir}"
