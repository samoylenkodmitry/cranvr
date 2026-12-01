#!/bin/zsh
# Installs the Windows Steam client into cranvr's Wine prefix and prepares it, so its first start
# only asks for the Steam login. Run scripts/setup-wine.sh first.
#
# Usage: scripts/setup-steam.sh [SteamSetup.exe]
# Without an installer the script downloads SteamSetup.exe from Valve's CDN.
#
# Steps:
#   1. silent install of SteamSetup.exe;
#   2. run Steam through both update stages until the 64-bit client (`steam_client_win64`, PE32+
#      `steam.exe` and `bin/cef/cef.win64/steamwebhelper.exe`) is installed. Valve's installer
#      first updates to the 32-bit client (`steam_client_win32`, `cef.win7x64`), which crashes
#      under Wine 11.10 WoW64 (`wow64cpu.dll`). Starting Steam without `-noverifyfiles` avoids
#      the "Failed to load steamui.dll" dialog on a fresh install and triggers the 64-bit upgrade;
#   3. Steam's 64-bit web helper (`cef.win64/steamwebhelper.exe`) gets BasaltVR's shim. Under Wine
#      on macOS the helper cannot show its GPU surface; the shim starts it with
#      --disable-gpu --in-process-gpu --no-sandbox (the setup CrossOver uses);
#   4. Steam no longer starts with Wine by itself.
#
# Run it again after a Steam update if Steam's window stays black: it puts the shim back.

set -euo pipefail

home=${CRANVR_HOME:-$HOME/Library/Application Support/cranvr}
wine_root=${home}/wine/engine
prefix=${home}/wine/prefix
steam_dir="${prefix}/drive_c/Program Files (x86)/Steam"
helper_path="${steam_dir}/bin/cef/cef.win64/steamwebhelper.exe"
shim=${prefix}/drive_c/basalt/runtime/steamwebhelper_compat.exe
export WINEPREFIX=${prefix} WINEARCH=win64 WINEDEBUG=-all MVK_CONFIG_LOG_LEVEL=0

# True when $1 is a 64-bit Windows PE binary (PE32+, optional header magic 0x020b).
is_pe64() {
    [[ -f $1 ]] || return 1
    python3 -I - "$1" <<'PY'
import struct, sys
try:
    with open(sys.argv[1], "rb") as f:
        dos = f.read(64)
        if len(dos) < 64 or dos[:2] != b"MZ":
            sys.exit(1)
        pe_off, = struct.unpack_from("<I", dos, 60)
        f.seek(pe_off)
        hdr = f.read(26)
        if len(hdr) < 26 or hdr[:4] != b"PE\x00\x00":
            sys.exit(1)
        magic, = struct.unpack_from("<H", hdr, 24)
        sys.exit(0 if magic == 0x020b else 1)
except OSError:
    sys.exit(1)
PY
}

# True when steam.exe from this prefix is running.
steam_running() {
    local pids
    pids=$(pgrep -i -d , -f 'steam\.exe' 2>/dev/null || true)
    [[ -n ${pids} ]] && lsof -a -t -p "${pids}" "${steam_dir}/steam.exe" >/dev/null 2>&1
}

# Ends every Wine process in this prefix and waits until wineserver exits.
stop_wine() {
    "${wine_root}/bin/wineserver" -k 2>/dev/null || true
    "${wine_root}/bin/wineserver" -w 2>/dev/null || true
}

# True when the 64-bit Steam client and its web helper are both on disk and committed.
win64_done() {
    [[ -f ${helper_path} ]] || return 1
    is_pe64 "${steam_dir}/steam.exe" || return 1
    is_pe64 "${steam_dir}/SteamUI.dll" || return 1
    [[ -f ${steam_dir}/package/steam_client_win64.installed || -f ${helper_path:r}.basalt-original.exe ]]
}

if [[ ! -x ${wine_root}/bin/wine ]]; then
    print -u2 "No Wine stack in ${home}/wine. Run scripts/setup-wine.sh first."
    exit 1
fi
if [[ ! -f ${shim} ]]; then
    print -u2 "Missing ${shim}. Run scripts/setup-wine.sh again."
    exit 1
fi
# A crash ends the process without Wine's debugger or crash dialog (both 64-bit and 32-bit programs)
"${wine_root}/bin/wine" reg.exe add 'HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug' /v Debugger /t REG_SZ /d '' /f /reg:64 >/dev/null
"${wine_root}/bin/wine" reg.exe add 'HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug' /v Debugger /t REG_SZ /d '' /f /reg:32 >/dev/null
"${wine_root}/bin/wine" reg.exe add 'HKCU\Software\Wine\WineDbg' /v ShowCrashDialog /t REG_DWORD /d 0 /f >/dev/null

# 1. Install. The installer copies Steam.exe, then may crash under Wine on its last step: wait
# for the file instead of the installer, then end the installer.
if [[ ! -f ${steam_dir}/steam.exe ]]; then
    installer=${1:-}
    if [[ -z ${installer} ]]; then
        download=$(mktemp -d)
        installer=${download}/SteamSetup.exe
        print "Downloading SteamSetup.exe from Valve"
        # Valve replaces SteamSetup.exe at this address with each release, so no SHA-256 can be pinned
        # here. The check is the TLS certificate of Valve's own CDN: HTTPS alone, also after a
        # redirect. Steam then updates itself from the same CDN in the same way. The installer's
        # Authenticode signature is no check on a Mac: macOS has no tool for it, and the signing
        # certificate of Valve's current installer has expired (Windows accepts it by its
        # timestamp). The lines below only catch a file that is no Windows program of Valve's.
        curl --proto '=https' --tlsv1.2 -fsSL -o "${installer}" https://cdn.akamai.steamstatic.com/client/installer/SteamSetup.exe
    fi
    if [[ $(head -c 2 "${installer}") != MZ ]] || ! grep -q "Valve Corp" "${installer}"; then
        print -u2 "${installer} does not look like Valve's signed Steam installer."
        exit 1
    fi
    print "Installing Steam into the Wine prefix"
    "${wine_root}/bin/wine" "${installer}" /S >/dev/null 2>&1 &
    for i in {1..60}; do
        sleep 2
        [[ -f ${steam_dir}/steam.exe ]] && break
    done
    sleep 5
    stop_wine
    wait 2>/dev/null || true
    if [[ ! -f ${steam_dir}/steam.exe ]]; then
        print -u2 "FAIL: the installer finished without steam.exe"
        exit 1
    fi
fi

# 2. Update through Stage 1 (32-bit) and Stage 2 (64-bit). Do not pass -noverifyfiles here:
# without it Steam checks for updates at startup, downloads its client cleanly without a
# "Failed to load steamui.dll" dialog, and upgrades from steam_client_win32 to steam_client_win64.
start_steam() {
    rm -f "${steam_dir}/.crash"
    (cd "${steam_dir}" && "${wine_root}/bin/wine" ./steam.exe -no-cef-sandbox >/dev/null 2>&1 &)
}

if ! win64_done; then
    stop_wine
    if [[ -f ${steam_dir}/package/steam_client_win32.installed ]]; then
        print "Starting Steam's 64-bit update"
    else
        print "Starting Steam once to download its current client"
    fi
    start_steam
    last="" stable=0 idle=0 dead=0 restarts=0
    for i in {1..180}; do
        sleep 5
        # du fails when Steam deletes a file while it counts: keep the last size then
        size=$(du -sk "${steam_dir}" 2>/dev/null | cut -f1) || size=${last}
        size=${size:-0}
        ended=0
        win64_done && ended=1
        if [[ ${ended} == 1 && ${size} == "${last}" ]]; then
            (( stable += 1 ))
            (( stable >= 3 )) && break
        else
            stable=0
        fi
        if [[ ${ended} == 0 && ${size} == "${last}" ]]; then
            (( idle += 1 ))
        else
            idle=0
        fi
        if [[ ${ended} == 0 ]] && ! steam_running; then
            (( dead += 1 ))
        else
            dead=0
        fi
        if (( ended == 0 && restarts < 8 )); then
            if (( dead >= 2 )); then
                print "Steam stopped during its update. Starting it again"
                stop_wine
                start_steam
                (( restarts += 1 ))
                idle=0
                dead=0
            elif (( idle >= 24 )); then
                print "Steam did not finish its download. Starting it again"
                stop_wine
                start_steam
                (( restarts += 1 ))
                idle=0
                dead=0
            fi
        fi
        last=${size}
        (( i % 6 == 0 )) && print "  Steam folder: $(( size / 1024 )) MB"
    done
    if ! win64_done; then
        stop_wine
        print -u2 "FAIL: Steam did not finish its 64-bit update in 15 minutes. Run this script again."
        exit 1
    fi
fi

# 3. The 64-bit web helper shim; the newest original Steam helper stays beside it
stop_wine
helper=${helper_path}
backup=${helper:r}.basalt-original.exe
if ! cmp -s "${helper}" "${shim}"; then
    # Only Valve's helper goes to the backup, which the shim starts. After a rebuild of BasaltVR the
    # installed helper is an older shim: a copy of it over the backup would leave Steam without
    # Valve's helper.
    if LC_ALL=C grep -q -a "Valve Corp" "${helper}"; then
        cp "${helper}" "${backup}"
    elif [[ ! -f ${backup} ]]; then
        print -u2 "FAIL: ${helper:t} is not Valve's helper and no backup of Valve's helper exists."
        print -u2 "      Let Steam repair its files (start it once without the shim), then run this again."
        exit 1
    fi
    cp "${shim}" "${helper}"
    print "Installed the web helper shim in ${helper:h:t}"
fi

# 4. Disable autorun and flush the registry before the app opens Steam
rm -f "${steam_dir}/.crash"
"${wine_root}/bin/wine" reg.exe add 'HKCU\Software\Valve\Steam' /v SuppressAutoRun /t REG_DWORD /d 1 /f >/dev/null
"${wine_root}/bin/wine" reg.exe delete 'HKCU\Software\Microsoft\Windows\CurrentVersion\Run' /v Steam /f >/dev/null 2>&1 || true
"${wine_root}/bin/wineserver" -w 2>/dev/null || true

print "Steam is ready. Open it from the cranvr app, or: scripts/run-game.sh --steam"
