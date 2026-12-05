#!/bin/zsh
# Builds the Wine stack that runs Windows OpenXR games for cranvr-host:
#   - Wine 11.10 (Gcenx build), cloned from a BasaltVR checkout
#   - the BasaltVR DXMT fork, which shares each game image with the host as an IOSurface
#   - the BasaltVR OpenXR runtime (C:\basalt\runtime), registered as the active runtime
#   - OpenComposite (C:\opencomposite), which turns a game's OpenVR calls into OpenXR calls to that
#     runtime, and cranvr's SteamVR driver (C:\cranvr\steamvr, scripts/build-steamvr-driver.sh), which runs
#     a game in SteamVR for Windows from the prefix's Steam library. A game finds either one through the
#     prefix's OpenVR path file, which names a game's runtime while the game runs (see scripts/run-game.sh and
#     app/src/openvr.rs); this script writes no such file.
#   - Wine's files with cranvr's patches (scripts/build-wine.sh): wined3d.dll, whose HLSL compiler
#     (vkd3d-shader) a game that compiles its shaders at run time uses through d3dcompiler_47.dll;
#     winemac.so, opengl32.dll and opengl32.so, which give OpenGL games a core context, compile legacy GLSL,
#     share GLsync handles across contexts and bind IOSurfaces to OpenGL textures; wininet.dll, whose handles a game with requests on several
#     threads closed in a race; ntdll.so, which gives a program with high-entropy addresses its memory above
#     4 GB as Windows does, so MonoMod's detours in Unity mods find free pages near their code; wtsapi32.dll,
#     which reports the session as unlocked, so SteamVR's compositor shows the picture; user32.dll, which exports
#     the function that SteamVR's dashboard needs to start; winecoreaudio.so, which gives games the capture
#     device "cranvr microphone" (the headset's microphone, a Mac input device or silence, as cranvr's
#     microphone.txt says); winevulkan.so, which lets the runtime put a Vulkan game's swapchain images on
#     IOSurfaces; wow64cpu.dll, which switches 32-bit/64-bit modes with lcall and lretq under Rosetta 2
#
# The BasaltVR checkout must have run, in this order:
#   runtime/scripts/test-dxmt.zsh          (downloads Wine 11.10 and stock DXMT)
#   runtime/scripts/build-dxmt-fork.zsh    (builds the fork)
#   cmake -S runtime --preset mingw-release && cmake --build runtime/build
#
# The OpenComposite build (scripts/build-opencomposite.sh) is optional for BASALTVR_DIR: without it the
# stack has no OpenVR support. $CRANVR_OPENCOMPOSITE_DIR names another build folder than
# third_party/opencomposite/build. The Wine build (scripts/build-wine.sh) is optional the same way:
# without it Wine's HLSL compiler lacks isnan() (a game whose shader calls it shows a black picture) and
# an OpenGL game that asks for the compatibility profile gets no context.
# $CRANVR_WINE_DIR names another build folder than third_party/wine/build.
#
# Usage: scripts/setup-wine.sh BASALTVR_DIR
#        scripts/setup-wine.sh GAME_SUPPORT_DIR   (an unpacked archive from package-game-support.sh)
# The stack goes to $CRANVR_HOME/wine (default: ~/Library/Application Support/cranvr/wine).
# Run it again to update the stack; the prefix and its installed games stay.
#
# At the end it stamps the stack's version into $CRANVR_HOME/wine/game-support-version.txt. The
# version comes from the archive's VERSION file, or from scripts/game-support-version.txt when the
# stack is built from a BasaltVR checkout. An archive without VERSION (a release before the stamp)
# removes the stamp, so the app sees an old stack. The cranvr app compares the stamp with the
# version that it expects.

set -euo pipefail

fail() {
    print -u2 "FAIL: $1"
    exit 1
}

# Runs a command with a timeout in seconds, writing stdout and stderr to `log`.
# Returns 124 on timeout, otherwise the command's exit status.
run_with_timeout() {
    local limit=$1 log=$2
    shift 2
    "$@" >"${log}" 2>&1 &
    local pid=$!
    local elapsed=0
    while kill -0 "${pid}" 2>/dev/null; do
        if (( elapsed >= limit )); then
            kill -TERM "${pid}" 2>/dev/null || true
            sleep 1
            kill -KILL "${pid}" 2>/dev/null || true
            wait "${pid}" 2>/dev/null || true
            return 124
        fi
        sleep 1
        (( elapsed += 1 ))
    done
    local rc=0
    wait "${pid}" || rc=$?
    return ${rc}
}

# Prints non-empty log output to stdout so the app's Log tab keeps it.
log_file_output() {
    if [[ -s $1 ]]; then
        cat "$1"
    fi
}

# Another Wine install or tool may export these; keep cranvr's setup isolated.
unset WINE WINELOADER WINESERVER WINEDLLPATH WINEDLLOVERRIDES WINEESYNC WINEFSYNC \
      DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH DYLD_INSERT_LIBRARIES

if (( $# != 1 )); then
    print -u2 "usage: scripts/setup-wine.sh BASALTVR_DIR|GAME_SUPPORT_DIR"
    exit 2
fi
home=${CRANVR_HOME:-$HOME/Library/Application Support/cranvr}
stack=${home}/wine
if [[ -x ${1:A}/engine/bin/wine && -f ${1:A}/runtime/basalt_openxr.dll ]]; then
    # An unpacked game support archive: Wine with DXMT in place, DXMT's DLLs, the runtime
    source_wine=${1:A}/engine
    fork=${1:A}/dxmt
    runtime_bin=${1:A}/runtime
    opencomposite_bin=${1:A}/opencomposite
    steamvr_driver=${1:A}/steamvr-driver
    wine_bin=${1:A}/wine-patched
    version_file=${1:A}/VERSION
else
    basalt=${1:A}/runtime
    source_wine="${basalt}/build/dxmt/toolchain/wine-11.10/Wine Devel.app/Contents/Resources/wine"
    fork=${basalt}/build/dxmt/fork-install
    runtime_bin=${basalt}/build/bin
    opencomposite_bin=${CRANVR_OPENCOMPOSITE_DIR:-${0:A:h:h}/third_party/opencomposite/build}/bin
    steamvr_driver=${CRANVR_STEAMVR_DRIVER_DIR:-${0:A:h:h}/target/steamvr-driver/cranvr}
    wine_bin=${CRANVR_WINE_DIR:-${0:A:h:h}/third_party/wine/build}/bin
    version_file=${0:A:h}/game-support-version.txt
fi

for f in "${source_wine}/bin/wine" "${fork}/x86_64-windows/d3d11.dll" "${fork}/x86_64-unix/winemetal.so" \
         "${runtime_bin}/basalt_openxr.dll" "${runtime_bin}/loader_smoke.exe"; do
    if [[ ! -e ${f} ]]; then
        fail "Missing ${f}. Build BasaltVR first (see the top of this script)."
    fi
done
if ! arch -x86_64 /usr/bin/true 2>/dev/null; then
    fail "Rosetta 2 is missing: softwareupdate --install-rosetta"
fi

mkdir -p "${stack}" || fail "could not create ${stack}."
# An update that stops halfway leaves no stamp, so the app offers the update again
rm -f "${stack}/game-support-version.txt"
wine_root=${stack}/engine
prefix=${stack}/prefix

# End running Wine processes in this prefix before replacing engine binaries so upgrades
# never leave orphaned tray or device processes mapped to stale libraries.
if [[ -x ${wine_root}/bin/wineserver && -d ${prefix} ]]; then
    WINEPREFIX=${prefix} "${wine_root}/bin/wineserver" -k 2>/dev/null || true
    sleep 1
fi

# The engine: an APFS clone of the pinned Wine when possible, falling back to a plain copy on non-APFS or cross-volume destinations.
if [[ ! -x ${wine_root}/bin/wine ]]; then
    print "Cloning Wine 11.10 into ${wine_root}"
    rm -rf "${wine_root}"
    if ! cp -cR "${source_wine}" "${wine_root}" 2>/dev/null; then
        rm -rf "${wine_root}"
        cp -R "${source_wine}" "${wine_root}" || fail "could not copy Wine 11.10 into ${wine_root}."
    fi
fi
for dll in d3d10core.dll d3d11.dll dxgi.dll winemetal.dll; do
    cp "${fork}/x86_64-windows/${dll}" "${wine_root}/lib/wine/x86_64-windows/${dll}" || fail "could not copy ${dll} into Wine."
done
cp "${fork}/x86_64-unix/winemetal.so" "${wine_root}/lib/wine/x86_64-unix/winemetal.so" || fail "could not copy winemetal.so into Wine."
# Refresh patched Wine engine libraries before wineboot so upgrades never run an older ntdll.so.
if [[ -f ${wine_bin}/wined3d.dll ]]; then
    for dll in wined3d.dll wininet.dll wtsapi32.dll user32.dll opengl32.dll wow64cpu.dll; do
        cp "${wine_bin}/${dll}" "${wine_root}/lib/wine/x86_64-windows/${dll}" || fail "could not copy patched ${dll} into Wine."
    done
    for lib in winemac.so opengl32.so ntdll.so winecoreaudio.so winevulkan.so; do
        cp "${wine_bin}/${lib}" "${wine_root}/lib/wine/x86_64-unix/${lib}" || fail "could not copy patched ${lib} into Wine."
    done
fi

export WINEPREFIX=${prefix} WINEARCH=win64 WINEDEBUG=-all MVK_CONFIG_LOG_LEVEL=0
if [[ ! -d ${prefix}/drive_c/windows/system32 || ! -f ${prefix}/system.reg ]]; then
    fresh_prefix=0
    [[ ! -e ${prefix} ]] && fresh_prefix=1
    print "Creating the Wine prefix ${prefix}"
    boot_timeout=${CRANVR_WINEBOOT_TIMEOUT:-120}
    wait_timeout=${CRANVR_WINESERVER_WAIT_TIMEOUT:-60}
    boot_log=$(mktemp)
    boot_rc=0
    # Disable Wine Gecko and the macOS driver during prefix creation so wineboot registers bundled Wine Mono offline with no windows.
    run_with_timeout "${boot_timeout}" "${boot_log}" env WINEDLLOVERRIDES="mshtml=;winemac.drv=" "${wine_root}/bin/wineboot" -u || boot_rc=$?
    log_file_output "${boot_log}"
    rm -f "${boot_log}"
    if (( boot_rc == 124 )); then
        "${wine_root}/bin/wineserver" -k 2>/dev/null || true
        if (( fresh_prefix )); then rm -rf "${prefix}"; else rm -f "${prefix}/system.reg"; fi
        fail "creating the Wine prefix timed out after ${boot_timeout} seconds."
    fi
    if (( boot_rc != 0 )); then
        "${wine_root}/bin/wineserver" -k 2>/dev/null || true
        if (( fresh_prefix )); then rm -rf "${prefix}"; else rm -f "${prefix}/system.reg"; fi
        fail "creating the Wine prefix failed (wineboot exited with ${boot_rc})."
    fi
    # wineboot -u can return while wineserver still flushes system.reg to disk; wait only while
    # system32 or system.reg is still missing and wineserver is still running.
    wait_elapsed=0
    while [[ ! -d ${prefix}/drive_c/windows/system32 || ! -f ${prefix}/system.reg ]]; do
        wait_log=$(mktemp)
        wait_rc=0
        run_with_timeout 1 "${wait_log}" "${wine_root}/bin/wineserver" -w || wait_rc=$?
        log_file_output "${wait_log}"
        rm -f "${wait_log}"
        if [[ -d ${prefix}/drive_c/windows/system32 && -f ${prefix}/system.reg ]]; then
            break
        fi
        if (( wait_rc != 124 )); then
            fail "the Wine prefix is incomplete: system32 or system.reg is missing after wineboot."
        fi
        (( wait_elapsed += 1 ))
        if (( wait_elapsed >= wait_timeout )); then
            "${wine_root}/bin/wineserver" -k 2>/dev/null || true
            fail "Wine's background service did not finish creating the prefix in ${wait_timeout} seconds."
        fi
    done
fi
# wineboot copies DLLs into system32 only when it creates the prefix; refresh them every run
for dll in d3d10core.dll d3d11.dll dxgi.dll winemetal.dll; do
    cp "${fork}/x86_64-windows/${dll}" "${prefix}/drive_c/windows/system32/${dll}" || fail "could not install ${dll} into the Wine prefix."
done

# Refresh patched Windows DLLs and check programs into the prefix (engine copies were already
# installed above before wineboot ran).
if [[ -f ${wine_bin}/wined3d.dll ]]; then
    for dll in wined3d.dll wininet.dll wtsapi32.dll user32.dll opengl32.dll wow64cpu.dll; do
        cp "${wine_bin}/${dll}" "${prefix}/drive_c/windows/system32/${dll}" || fail "could not install patched ${dll} into the Wine prefix."
    done
    mkdir -p "${prefix}/drive_c/wine-patched" || fail "could not create ${prefix}/drive_c/wine-patched."
    cp "${wine_bin}/hlsl_compile.exe" "${wine_bin}/isnan.hlsl" "${wine_bin}/gl_compat_check.exe" \
        "${wine_bin}/far_jump_check.exe" "${wine_bin}/stack_sample_check.exe" "${wine_bin}/session_check.exe" \
        "${wine_bin}/microphone_check.exe" "${wine_bin}/metal_texture_check.exe" \
        "${wine_bin}/wow64cpu_smc_check.exe" "${prefix}/drive_c/wine-patched/" \
        || fail "could not copy Wine check programs into the prefix."
else
    print "No patched Wine files in ${wine_bin}: Wine's HLSL compiler lacks isnan, OpenGL games get no compatibility profile, and MonoMod's far detours can miss."
fi

# Register bundled Wine Mono offline for existing prefixes created before Mono registration ran at wineboot.
if [[ -d ${wine_root}/share/wine/mono ]] && \
   [[ ! -f ${prefix}/drive_c/windows/Microsoft.NET/Framework/v4.0.30319/mscorlib.dll || \
      ! -f ${prefix}/drive_c/windows/Microsoft.NET/Framework64/v4.0.30319/mscorlib.dll ]]; then
    print "Registering bundled Wine Mono in ${prefix}"
    mono_timeout=${CRANVR_WINEBOOT_TIMEOUT:-120}
    for regsvr_cmd in regsvr32 'C:\windows\syswow64\regsvr32.exe'; do
        mono_log=$(mktemp)
        mono_rc=0
        run_with_timeout "${mono_timeout}" "${mono_log}" env WINEDLLOVERRIDES="mshtml=;winemac.drv=" \
            "${wine_root}/bin/wine" "${regsvr_cmd}" /s mscoree.dll || mono_rc=$?
        log_file_output "${mono_log}"
        rm -f "${mono_log}"
        if (( mono_rc == 124 )); then
            "${wine_root}/bin/wineserver" -k 2>/dev/null || true
            fail "registering Wine Mono timed out after ${mono_timeout} seconds."
        fi
        if (( mono_rc != 0 )); then
            fail "registering Wine Mono failed (${regsvr_cmd} exited with ${mono_rc})."
        fi
    done
    if [[ ! -f ${prefix}/drive_c/windows/Microsoft.NET/Framework/v4.0.30319/mscorlib.dll || \
          ! -f ${prefix}/drive_c/windows/Microsoft.NET/Framework64/v4.0.30319/mscorlib.dll ]]; then
        fail "Wine Mono registration finished without Framework mscorlib.dll."
    fi
fi

runtime_dir=${prefix}/drive_c/basalt/runtime
mkdir -p "${runtime_dir}" || fail "could not create ${runtime_dir}."
cp "${runtime_bin}/basalt_openxr.dll" "${runtime_bin}/basalt_openxr.json" "${runtime_bin}/loader_smoke.exe" "${runtime_dir}/" \
    || fail "could not install the OpenXR runtime into the Wine prefix."
for extra in d3d11_runtime_smoke.exe tracking_smoke.exe hand_interaction_smoke.exe vulkan_runtime_smoke.exe swapchain_churn.exe \
    shared_churn.exe steamwebhelper_compat.exe; do
    if [[ -e ${runtime_bin}/${extra} ]]; then
        cp "${runtime_bin}/${extra}" "${runtime_dir}/" || fail "could not install ${extra} into the Wine prefix."
    fi
done
reg_rc=0
reg_out=$("${wine_root}/bin/wine" reg.exe add 'HKLM\Software\Khronos\OpenXR\1' \
    /v ActiveRuntime /t REG_SZ /d 'C:\basalt\runtime\basalt_openxr.json' /f 2>&1) || reg_rc=$?
if (( reg_rc != 0 )); then
    [[ -n ${reg_out} ]] && print -r -- "${reg_out}"
    fail "could not register the OpenXR runtime in the Wine registry (reg.exe exited with ${reg_rc})."
fi

# OpenComposite: vrclient_x64.dll in bin, where an OpenVR loader looks for it, and its test next to it.
# bin/version.txt keeps Steam from rewriting the OpenVR path file of a runtime that has none.
oc_dir=${prefix}/drive_c/opencomposite
if [[ -f ${opencomposite_bin}/vrclient_x64.dll ]]; then
    mkdir -p "${oc_dir}/bin" || fail "could not create ${oc_dir}/bin."
    cp "${opencomposite_bin}/vrclient_x64.dll" "${opencomposite_bin}/version.txt" "${oc_dir}/bin/" \
        || fail "could not install OpenComposite into the Wine prefix."
    cp "${opencomposite_bin}/openvr_smoke.exe" "${oc_dir}/" \
        || fail "could not install openvr_smoke.exe into the Wine prefix."
else
    print "No OpenComposite in ${opencomposite_bin}: this stack runs OpenXR games only."
fi

# cranvr's SteamVR driver, in the folder that the OpenVR path file names for SteamVR (app/src/openvr.rs). The
# folder is replaced as a whole, so no file of an older driver stays.
driver_dir=${prefix}/drive_c/cranvr/steamvr
if [[ -f ${steamvr_driver}/bin/win64/driver_cranvr.dll ]]; then
    rm -rf "${driver_dir}"
    mkdir -p "${driver_dir:h}" || fail "could not create ${driver_dir:h}."
    cp -R "${steamvr_driver}" "${driver_dir}" || fail "could not install the SteamVR driver into the Wine prefix."
else
    print "No SteamVR driver in ${steamvr_driver}: games run without SteamVR (scripts/build-steamvr-driver.sh builds it)."
fi

# A crash ends the process without Wine's debugger or crash dialog (both 64-bit and 32-bit programs)
set_crash_reg() {
    local rc=0 out=""
    out=$("${wine_root}/bin/wine" reg.exe add "$@" 2>&1) || rc=$?
    if (( rc != 0 )); then
        [[ -n ${out} ]] && print -r -- "${out}"
        fail "could not configure Wine crash handling in the registry (reg.exe exited with ${rc})."
    fi
}
set_crash_reg 'HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug' /v Debugger /t REG_SZ /d '' /f /reg:64
set_crash_reg 'HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug' /v Debugger /t REG_SZ /d '' /f /reg:32
set_crash_reg 'HKCU\Software\Wine\WineDbg' /v ShowCrashDialog /t REG_DWORD /d 0 /f

print "Checking the OpenXR runtime through the Khronos loader"
loader_rc=0
loader_out=$(cd "${runtime_dir}" && DXMT_BASALT_IOSURFACE=1 BASALT_EXPECT_D3D11_EXTENSION=1 "${wine_root}/bin/wine" ./loader_smoke.exe 2>&1) || loader_rc=$?
if (( loader_rc != 0 )); then
    [[ -n ${loader_out} ]] && print -r -- "${loader_out}"
    fail "OpenXR runtime check (loader_smoke.exe) failed with exit ${loader_rc}."
fi
if [[ -f ${oc_dir}/bin/vrclient_x64.dll ]]; then
    print "Checking that OpenComposite loads"
    oc_rc=0
    oc_out=$(cd "${oc_dir}" && DXMT_BASALT_IOSURFACE=1 "${wine_root}/bin/wine" ./openvr_smoke.exe --load-only --runtime 'C:\opencomposite' 2>&1) || oc_rc=$?
    if (( oc_rc != 0 )); then
        [[ -n ${oc_out} ]] && print -r -- "${oc_out}"
        fail "OpenComposite load check (openvr_smoke.exe --load-only) failed with exit ${oc_rc}."
    fi
    # Steam starts OpenVR as its watchdog when SteamVR is installed. A message box of OpenComposite for that type
    # stopped Steam (OpenComposite patch 0011). The program ends itself 10 s after a call that does not return.
    print "Checking that OpenComposite refuses Steam's watchdog with an error and no message box"
    watchdog_rc=0
    watchdog_out=$(cd "${oc_dir}" && "${wine_root}/bin/wine" ./openvr_smoke.exe --app-type watchdog --runtime 'C:\opencomposite' 2>&1) || watchdog_rc=$?
    if (( watchdog_rc != 0 )); then
        [[ -n ${watchdog_out} ]] && print -r -- "${watchdog_out}"
        fail "OpenComposite watchdog check (openvr_smoke.exe --app-type watchdog) failed with exit ${watchdog_rc}."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/hlsl_compile.exe ]]; then
    print "Checking that Wine's HLSL compiler knows isnan"
    hlsl_out=$(cd "${prefix}/drive_c/wine-patched" && "${wine_root}/bin/wine" ./hlsl_compile.exe isnan.hlsl 2>&1 || true)
    if [[ ${hlsl_out} != *"hlsl_compile: PASS"* ]]; then
        [[ -n ${hlsl_out} ]] && print -r -- "${hlsl_out}"
        fail "Wine HLSL check (hlsl_compile.exe isnan.hlsl) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/gl_compat_check.exe ]]; then
    print "Checking that OpenGL uses core 4.1 by default and keeps legacy 2.1 when CRANVR_GL_LEGACY=1 is set"
    gl_out=$(cd "${prefix}/drive_c/wine-patched" && MVK_CONFIG_LOG_LEVEL=0 "${wine_root}/bin/wine" ./gl_compat_check.exe 2>&1 || true)
    if [[ ${gl_out} != *"gl_compat_check: PASS"* ]] || [[ ${gl_out} != *"Legacy OpenGL (2.1)"* ]]; then
        [[ -n ${gl_out} ]] && print -r -- "${gl_out}"
        fail "Wine OpenGL check (gl_compat_check.exe) failed."
    fi
    gl_legacy_out=$(cd "${prefix}/drive_c/wine-patched" && CRANVR_GL_LEGACY=1 MVK_CONFIG_LOG_LEVEL=0 "${wine_root}/bin/wine" ./gl_compat_check.exe --legacy 2>&1 || true)
    if [[ ${gl_legacy_out} != *"gl_compat_check: PASS"* ]]; then
        [[ -n ${gl_legacy_out} ]] && print -r -- "${gl_legacy_out}"
        fail "Wine legacy OpenGL check (gl_compat_check.exe --legacy) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/far_jump_check.exe ]]; then
    print "Checking that a program with high-entropy addresses gets them above 4 GB (MonoMod's far jump)"
    far_out=$(cd "${prefix}/drive_c/wine-patched" && "${wine_root}/bin/wine" ./far_jump_check.exe 2>&1 || true)
    if [[ ${far_out} != *"far_jump_check: PASS"* ]]; then
        [[ -n ${far_out} ]] && print -r -- "${far_out}"
        fail "Wine high-entropy address check (far_jump_check.exe) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/stack_sample_check.exe ]]; then
    print "Checking that a profiler's copy of a suspended thread's stack stays readable"
    sample_out=$(cd "${prefix}/drive_c/wine-patched" && "${wine_root}/bin/wine" ./stack_sample_check.exe 2>&1 || true)
    if [[ ${sample_out} != *"stack_sample_check: PASS"* ]]; then
        [[ -n ${sample_out} ]] && print -r -- "${sample_out}"
        fail "Wine stack check (stack_sample_check.exe) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/session_check.exe ]]; then
    print "Checking that the session counts as unlocked, as SteamVR asks"
    session_out=$(cd "${prefix}/drive_c/wine-patched" && "${wine_root}/bin/wine" ./session_check.exe 2>&1 || true)
    if [[ ${session_out} != *"session_check: PASS"* ]]; then
        [[ -n ${session_out} ]] && print -r -- "${session_out}"
        fail "Wine session check (session_check.exe) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/microphone_check.exe ]]; then
    print "Checking that games record from the device \"cranvr microphone\""
    mic_home=$(mktemp -d)
    print off > "${mic_home}/microphone.txt"
    mic_out=$(cd "${prefix}/drive_c/wine-patched" && CRANVR_HOME=${mic_home} "${wine_root}/bin/wine" ./microphone_check.exe --list 2>&1 || true)
    rm -rf "${mic_home}"
    if [[ ${mic_out} != *"default capture device: Microphone (cranvr microphone)"* ]]; then
        [[ -n ${mic_out} ]] && print -r -- "${mic_out}"
        fail "Wine microphone check (microphone_check.exe --list) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/metal_texture_check.exe ]]; then
    print "Checking that a Vulkan image can lie on a Metal texture of an IOSurface"
    metal_out=$(cd "${prefix}/drive_c/wine-patched" && MVK_CONFIG_LOG_LEVEL=0 "${wine_root}/bin/wine" ./metal_texture_check.exe 2>&1 || true)
    if [[ ${metal_out} != *"metal_texture_check: PASS"* ]]; then
        [[ -n ${metal_out} ]] && print -r -- "${metal_out}"
        fail "Wine Vulkan-Metal check (metal_texture_check.exe) failed."
    fi
fi
if [[ -f ${prefix}/drive_c/wine-patched/wow64cpu_smc_check.exe ]]; then
    print "Checking 32-bit WoW64 transitions with self-modifying code and thread suspension"
    wow64_out=$(cd "${prefix}/drive_c/wine-patched" && "${wine_root}/bin/wine" ./wow64cpu_smc_check.exe 2>&1 || true)
    if [[ ${wow64_out} != *"wow64cpu_smc_check: PASS"* ]]; then
        [[ -n ${wow64_out} ]] && print -r -- "${wow64_out}"
        fail "Wine 32-bit WoW64 check (wow64cpu_smc_check.exe) failed."
    fi
fi
# The stamp comes last: a stack that failed a step above has none
if [[ -f ${version_file} ]]; then
    tr -d '[:space:]' < "${version_file}" > "${stack}/game-support-version.txt" \
        || fail "could not write ${stack}/game-support-version.txt."
    print "Game support version $(<"${stack}/game-support-version.txt")"
fi
print "Wine stack ready: ${stack}"
print "Install games into the prefix, then start them with scripts/run-game.sh"
