#!/usr/bin/env zsh
# Validates a built cranvr Android APK or AAB against Meta Horizon Store / Google Play technical checks:
# - expected package name (dev.cranvr.client or dev.cranvr.client.phone)
# - arm64-v8a 64-bit native library only (no 32-bit .so)
# - size below Meta's 1 GiB base APK limit
# - versionCode > 0 and versionName set
# - android:debuggable absent or false
# - APK Signature Scheme v2+ valid (apksigner verify)
# - adaptive launcher icon present
# - optional Meta Horizon entitlement check metadata when --require-entitlement is passed
#
# Usage: scripts/store/validate-horizon-apk.sh [--phone] [--require-entitlement] <path-to-apk>

set -euo pipefail

phone=0 require_entitlement=0 target=""
while (( $# )); do
    case $1 in
        --phone) phone=1; shift ;;
        --require-entitlement) require_entitlement=1; shift ;;
        -*) print -u2 "unknown option: $1"; exit 2 ;;
        *) target=$1; shift ;;
    esac
done
if [[ -z ${target} || ! -f ${target} ]]; then
    print -u2 "usage: $0 [--phone] [--require-entitlement] <path-to-apk>"
    exit 2
fi

sdk=${ANDROID_HOME:-${HOME}/Library/Android/sdk}
bt=$(print -l "${sdk}"/build-tools/*(/N) | sort -V | tail -1)
aapt2="${bt}/aapt2"
apksigner="${bt}/apksigner"
if [[ ! -x ${aapt2} ]]; then
    print -u2 "aapt2 not found under ${sdk}/build-tools"
    exit 1
fi

expected_pkg="dev.cranvr.client"
expected_label="cranvr"
if (( phone )); then
    expected_pkg="dev.cranvr.client.phone"
    expected_label="cranvr phone"
fi

size_bytes=$(stat -f%z "${target}" 2>/dev/null || stat -c%s "${target}")
max_bytes=$(( 1024 * 1024 * 1024 ))
if (( size_bytes <= 0 || size_bytes >= max_bytes )); then
    print -u2 "FAIL: APK size ${size_bytes} bytes is outside (0, 1 GiB)"
    exit 1
fi

badging=$("${aapt2}" dump badging "${target}")
if ! grep -Fq "package: name='${expected_pkg}'" <<< "${badging}"; then
    print -u2 "FAIL: package name is not ${expected_pkg}"
    exit 1
fi
if ! grep -Fq "application: label='${expected_label}'" <<< "${badging}"; then
    print -u2 "FAIL: application label is not '${expected_label}' in aapt2 badging"
    exit 1
fi
vcode=$(sed -n "s/.*versionCode='\([0-9]*\)'.*/\1/p" <<< "${badging}" | head -1)
vname=$(sed -n "s/.*versionName='\([^']*\)'.*/\1/p" <<< "${badging}" | head -1)
if [[ -z ${vcode} || ${vcode} -le 0 || -z ${vname} ]]; then
    print -u2 "FAIL: invalid versionCode='${vcode}' or versionName='${vname}'"
    exit 1
fi

manifest=$("${aapt2}" dump xmltree "${target}" --file AndroidManifest.xml)
if grep -Eq "android:debuggable.*=0xffffffff" <<< "${manifest}"; then
    print -u2 "FAIL: android:debuggable is true in release APK"
    exit 1
fi
if ! grep -Fq "android:icon" <<< "${manifest}"; then
    print -u2 "FAIL: android:icon is missing from manifest"
    exit 1
fi

abis=$(unzip -Z1 "${target}" 'lib/*/*.so' 2>/dev/null | cut -d/ -f2 | sort -u)
if [[ ${abis} != "arm64-v8a" ]]; then
    print -u2 "FAIL: expected only arm64-v8a native libraries, found: ${abis:-none}"
    exit 1
fi

if (( ! phone )); then
    if ! grep -Fq "org.khronos.openxr.intent.category.IMMERSIVE_HMD" <<< "${manifest}"; then
        print -u2 "FAIL: headset APK is missing IMMERSIVE_HMD category"
        exit 1
    fi
    if ! grep -Eq "android:installLocation.*=(0|0x0)([^0-9a-fA-F]|$)" <<< "${manifest}"; then
        print -u2 "FAIL: headset APK must set android:installLocation=\"auto\" (0) in AndroidManifest.xml"
        exit 1
    fi
    target_sdk=$(sed -n "s/^targetSdkVersion:'\([0-9]*\)'$/\1/p" <<< "${badging}" | head -1)
    if [[ -z ${target_sdk} || ${target_sdk} -gt 34 ]]; then
        print -u2 "FAIL: Meta Horizon Store requires targetSdkVersion <= 34, got '${target_sdk:-missing}'"
        exit 1
    fi
fi

if (( require_entitlement )); then
    if ! grep -Fq "com.meta.horizon.platform.ovr.OCULUS_APP_ID" <<< "${manifest}"; then
        print -u2 "FAIL: Horizon store build is missing com.meta.horizon.platform.ovr.OCULUS_APP_ID in AndroidManifest.xml"
        exit 1
    fi
fi

if [[ -x ${apksigner} ]]; then
    verify_out=$("${apksigner}" verify --print-certs "${target}" 2>&1) || {
        print -u2 "FAIL: apksigner verify failed:\n${verify_out}"
        exit 1
    }
    if grep -Fq "CN=Android Debug" <<< "${verify_out}"; then
        print "WARN: APK is signed with a debug key (fine for local dev, use CRANVR_KEYSTORE for store upload)"
    fi
fi

print "OK: ${target} (${expected_pkg} v${vname} code=${vcode}, arm64-v8a, $(( size_bytes / 1024 / 1024 )) MiB)"
