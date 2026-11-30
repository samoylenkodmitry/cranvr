#!/bin/zsh
# Tests scripts/client-start.zsh under `set -euo pipefail` with an empty host log and stubbed adb.
set -euo pipefail

root=${0:A:h:h:h}
tmp=$(mktemp -d)
trap 'rm -rf "${tmp}"' EXIT

# Fast sleep stub so the loop timing stays well under a second.
sleep() { :; }

fake_adb() {
    case "${1:-}" in
        get-state)
            print "device"
            ;;
        shell)
            shift
            case "${1:-}" in
                date)
                    print "11-30 08:00:00.000"
                    ;;
                am)
                    if [[ -n ${STUB_WRITE_CONNECT:-} ]]; then
                        print "2026-11-30 08:00:01.000 [INFO] Headset connected" >> "${host_log}"
                    fi
                    print "Starting: Intent { cmp=dev.cranvr.client/dev.cranvr.client.AdbStart }"
                    ;;
                pidof)
                    if [[ -n ${STUB_WRITE_DISCONNECT:-} ]]; then
                        print "2026-11-30 08:00:02.000 [INFO] Headset disconnected" >> "${host_log}"
                        STUB_WRITE_DISCONNECT=""
                    fi
                    if [[ -n ${STUB_PID:-} ]]; then
                        print "${STUB_PID}"
                    else
                        return 1
                    fi
                    ;;
                *)
                    return 0
                    ;;
            esac
            ;;
        logcat)
            return 0
            ;;
        *)
            return 0
            ;;
    esac
}

adb_cmd=(fake_adb)
source "${root}/scripts/client-start.zsh"

# 1. Empty host log -> client links and stays alive with zero disconnects.
host_log="${tmp}/fresh-alive.log"
: > "${host_log}"
STUB_WRITE_CONNECT=1 STUB_WRITE_DISCONNECT="" STUB_PID=4242 CLIENT_LINK_WAIT=2 CLIENT_HOLD=1 \
    client_start "${host_log}" --es host 127.0.0.1:9961
[[ ${client_result} == alive ]] || { print -u2 "expected alive, got ${client_result}"; exit 1; }
[[ ${client_linked} == 08:00:01.000 ]] || { print -u2 "expected client_linked 08:00:01.000, got ${client_linked}"; exit 1; }

# 2. Empty host log -> client never links and no crash log exists.
host_log="${tmp}/fresh-unlinked.log"
: > "${host_log}"
STUB_WRITE_CONNECT="" STUB_WRITE_DISCONNECT="" STUB_PID="" CLIENT_LINK_WAIT=1 CLIENT_HOLD=1 \
    client_start "${host_log}"
[[ ${client_result} == unlinked ]] || { print -u2 "expected unlinked, got ${client_result}"; exit 1; }
[[ -z ${client_crash} ]] || { print -u2 "expected empty client_crash, got ${client_crash}"; exit 1; }

# 3. Empty host log -> client links then disconnects before hold finishes.
host_log="${tmp}/fresh-ended.log"
: > "${host_log}"
STUB_WRITE_CONNECT=1 STUB_WRITE_DISCONNECT=1 STUB_PID=4242 CLIENT_LINK_WAIT=1 CLIENT_HOLD=1 \
    client_start "${host_log}"
[[ ${client_result} == ended ]] || { print -u2 "expected ended, got ${client_result}"; exit 1; }

# 4. head_pose on empty logcat prints diagnostic with 0 counts and returns 1 without aborting.
if out=$(head_pose); then
    print -u2 "expected head_pose to fail on empty logcat"
    exit 1
fi
[[ ${out} == *"logged a dark room 0 times"* && ${out} == *"head tracker 0 times"* ]] || {
    print -u2 "unexpected head_pose output: ${out}"
    exit 1
}

# 5. client_pid returns empty string and status 0 when pidof exits 1.
pid_empty=$(STUB_PID="" client_pid)
[[ -z ${pid_empty} ]] || { print -u2 "expected empty pid, got ${pid_empty}"; exit 1; }

print "test_client_start.zsh: PASS"
