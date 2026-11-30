#!/bin/zsh
# Measures the sharpness of a display's panel in the headset (issue #222). A test host on PORT makes a
# virtual display of 1920 x 1080 points (3840 x 2160 pixels) that only the stream shows. show.swift
# puts the test pattern on it (pattern.swift). For each CASE the client starts in its virtual room
# (`room=scene`) with the display's panel at a known width and distance (`display_place`). The script
# takes one screen capture. measure.swift reads the pattern in the left eye and prints the
# contrast of the lines and the smallest text whose letters stay apart. capture-check.py then keeps the
# capture in CAPTURES or deletes it.
#
# A capture counts only while the headset tracks its head (`head_pose` in scripts/client-start.zsh):
# with no frame of the host in the client's last second the script takes no capture, prints why and
# exits 2.
#
# Usage: scripts/sharpness/headset-check.sh SERIAL WORKDIR CAPTURES CASE...
#   CAPTURES  a folder for the captures that pass capture-check.py, or `-` to delete every capture
#   CASE      WIDTH,DISTANCE in meters, then `:PIXELS` for the widest picture to ask for, then
#             any of `+2x`, `+flat`, `+curve`, `+side`, `+loupe`, `+zoom`, `+hidden`, `+window-base`,
#             `+window`, `+window-crop`, `+window-hidden` in any order: `+2x` draws the pattern at
#             macOS 2x HiDPI scale (`pattern.swift --scale 2`); `+flat`/`+curve` force a flat quad
#             or a curved cylinder; `+side` measures the side of the panel at u = 0.90
#             (`pattern.swift --side`, `display_look_u=0.9`); `+loupe` or `+zoom` turns on the
#             magnifying loupe or zoom in place (at u = 0.9 with `+side`, else at the middle);
#             `+hidden` launches with no display shown to check hidden cost; `+window-*` tests a
#             1600 x 1000 window unlifted, lifted (shared swapchain), lifted with parent display
#             hidden (standalone crop stream) or lifted and hidden (zero cost). Optional `@`
#             followed by compositor filters (`display_filters`, client/src/display_filter.rs), such
#             as 1.6,1.5 (the panel's default size and distance), 1.6,1.5+2x, 1.6,1.5+loupe,
#             1.6,1.5+window, 3.0,1.5+curve+side, 3.0,1.5+curve+side+loupe, 3.0,1.5+curve+zoom,
#             3.0,1.5:2560 or 1.6,1.5@pentagon. A filter is `none` or the words `pentagon`, `normal`
#             and `quality` joined by `+`. Several filters joined by `/` show in turn in one start
#             of the client, 6 s each after a first step of the first filter, such as
#             1.6,1.5@none/normal/quality/none.
#             The first step gives the decoder and the compositor their first pictures while the
#             script waits for the client's start to hold. Each capture of the case then has the same
#             head pose. A list that starts and ends with the same filter gives the noise of the
#             measure. The script prints the compositor's time of each step from the VrApi lines
#             (scripts/vrapi-summary.py). A capture of the Quest 3 takes about 2.5 s, so a step
#             lasts 6 s. scripts/sharpness/flicker.py compares the captures of a case in a row.
# Environment: CRANVR_SHARPNESS_PORT (9961 by default). CRANVR_SHARPNESS_SHOW names another picture of
# the pattern's size to show, such as the pattern after sharpen.swift, while the measure reads the
# plain pattern. CRANVR_SHARPNESS_CROPS names a folder for the pattern cut out of each capture
# (crop.swift), which holds no pixel of the room, for a later run of the measure without the headset.
# `cargo build --release -p cranvr-host` must have built the host. The client must be a build of
# scripts/build-client.sh from this tree. Hold the Quest lock. At the end the script puts the user's
# client back on 9950 (scripts/give-back.sh), also after a failure. CRANVR_GIVE_BACK_APK names a build
# that give-back.sh installs first.
set -u
zmodload zsh/datetime
serial=$1 work=$2 captures=$3
shift 3
cases=("$@")
root=${0:A:h:h:h}
here=${0:A:h}
port=${CRANVR_SHARPNESS_PORT:-9961}
adb_cmd=(adb -s ${serial})
source ${root}/scripts/client-start.zsh
export CLIENT_LINK_WAIT=${CLIENT_LINK_WAIT:-40}
mkdir -p ${work}/host ${work}/bin
host_log=${work}/host.out
host="" show=""
finish() {
    (( ZSH_SUBSHELL == 0 )) || return 0
    ${adb_cmd} shell am force-stop ${CLIENT_PACKAGE}
    [[ -n ${show} ]] && kill ${show} 2> /dev/null
    [[ -n ${host} ]] && kill ${host} 2> /dev/null
    wait 2> /dev/null
    ${adb_cmd} reverse --remove tcp:${port} > /dev/null 2>&1
    print "cut ends at the give-back $(date +%T)"
    ${root}/scripts/give-back.sh ${serial} ${CRANVR_GIVE_BACK_APK:-}
}
trap finish EXIT
trap 'exit 130' INT TERM

swift ${here}/pattern.swift ${work}/pattern > /dev/null || exit 1
need_2x_pattern=0 need_loupe_pattern=0 need_side_pattern=0 need_window_pattern=0
for case in ${cases}; do
    case_spec=+${case%%@*}+
    [[ ${case_spec} == *+2x+* ]] && need_2x_pattern=1
    if [[ ${case_spec} == *+side+* ]]; then
        need_side_pattern=1
    elif [[ ${case_spec} == *+loupe+* || ${case_spec} == *+zoom+* ]]; then
        need_loupe_pattern=1
    fi
    [[ ${case_spec} == *+window+* || ${case_spec} == *+window-base+* || ${case_spec} == *+window-crop+* || ${case_spec} == *+window-hidden+* ]] && need_window_pattern=1
done
if (( need_2x_pattern )); then
    swift ${here}/pattern.swift ${work}/pattern-2x --scale 2 > /dev/null || exit 1
fi
if (( need_loupe_pattern )); then
    swift ${here}/pattern.swift ${work}/pattern-loupe --loupe > /dev/null || exit 1
fi
if (( need_side_pattern )); then
    swift ${here}/pattern.swift ${work}/pattern-side --side > /dev/null || exit 1
fi
if (( need_window_pattern )); then
    swift ${here}/pattern.swift ${work}/pattern-window --window > /dev/null || exit 1
fi
for tool in show measure crop; do
    swiftc -O ${here}/${tool}.swift -o ${work}/bin/${tool} || exit 1
done
CRANVR_POINTER_DRY_RUN=1 CRANVR_DESKTOP_CURSOR_IN_VIDEO=0 ${root}/target/release/cranvr-host --status --fps 120 --mbps 200 \
    --native-port ${port} --config-dir ${work}/host --trust-all --tcp --loopback --foveation off --no-game-audio \
    --desktop --virtual-display 1920x1080 > ${host_log} 2>&1 &
host=$!
display=""
for i in {1..40}; do
    display=$(sed -nE 's/.*Virtual display ([0-9]+):.*/\1/p' ${host_log} | head -1)
    [[ -n ${display} ]] && break
    sleep 0.25
done
[[ -n ${display} ]] || { print -u2 "the host made no virtual display"; exit 1 }
grep -E "Virtual display [0-9]+:" ${host_log} | head -1 | sed -E 's/.*Virtual display/virtual display/'
shown_pattern=""
show_for() {
    local want=${1}
    [[ ${shown_pattern} == ${want} ]] && return
    if [[ -n ${show} ]]; then
        kill ${show} 2> /dev/null
        wait ${show} 2> /dev/null
        show=""
    fi
    ${work}/bin/show ${CRANVR_SHARPNESS_SHOW:-${want}/pattern.png} ${display} > ${work}/show.out 2>&1 &
    show=$!
    shown_pattern=${want}
    sleep 0.5
}
show_for ${work}/pattern

# The headset changes its USB functions about 25 s after the client's first start, which ends the
# test port's link and drops its `adb reverse` (#227): the measured starts wait until 32 s after it
lan=$(ipconfig getifaddr en0 || ipconfig getifaddr en1)
forget=127.0.0.1:${port}${lan:+,${lan}:${port}}
common=(--es host 127.0.0.1:${port} --ez connect true --ez usb_network false --es room scene --ez save_choices false
    --ez default_places true --ez console false --es forget_host_key ${forget})
print "cut starts $(date +%T)"
${adb_cmd} reverse tcp:${port} tcp:${port} > /dev/null 2>&1
${adb_cmd} shell am force-stop ${CLIENT_PACKAGE}
${adb_cmd} shell am broadcast -a com.oculus.vrpowermanager.prox_close > /dev/null
${adb_cmd} logcat -c
client_start ${host_log} ${common} --es shown display1
warm=${EPOCHSECONDS}
print "warm start: ${client_result}"
# A headset with no head pose shows no capture of the app: the run ends here
sleep 3
head_pose || exit 2
while (( EPOCHSECONDS < warm + 32 )); do
    sleep 1
done

void=0
# Takes the capture $1 (a name without .png) while the headset has a head pose
shoot() {
    head_pose || return 1
    ${adb_cmd} exec-out screencap -p > ${work}/$1.png
    print "$1: captured at $(date +%T), the client received ${client_fps} frames a second"
    # The compositor's layers of the frame and how many ask for its filters
    ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "the frame has [0-9]+ layers" | tail -1 | sed -E 's/.*cranpose xr: /  client: /'
}
# Prints the numbers of the capture $1 against pattern $2 and keeps or deletes it
measure() {
    local pat=${2:-${work}/pattern}
    [[ -f ${work}/$1.png ]] || return
    print "$1:"
    ${work}/bin/measure ${work}/$1.png ${pat} --eye left --json ${work}/$1.json | sed 's/^/  /'
    # The status of the measure, not of sed: a capture with no pattern writes no JSON
    if (( pipestatus[1] )); then
        print "  void: the capture holds no pattern"
        void=1
    elif [[ -n ${CRANVR_SHARPNESS_CROPS:-} ]]; then
        mkdir -p ${CRANVR_SHARPNESS_CROPS}
        ${work}/bin/crop ${work}/$1.png ${work}/$1.json ${CRANVR_SHARPNESS_CROPS}/$1.png | sed 's/^/  /'
    fi
    python3 -I ${root}/scripts/capture-check.py ${work}/$1.png ${captures:#-} | sed 's/^/  /'
}

for case in ${cases}; do
    spec=${case%%@*}
    filters=(); [[ ${case} == *@* ]] && filters=(${(s:/:)${case##*@}})
    parts=(${(s:+:)spec})
    base=${parts[1]}
    hidpi="" loupe_mode="" curve_mode="" window_mode="" side_mode=0 hidden_mode=0
    tags=()
    for mod in ${parts[2,-1]}; do
        case ${mod} in
            2x) hidpi=2x; tags+=(2x) ;;
            loupe|zoom) loupe_mode=${mod}; tags+=(${mod}) ;;
            flat) curve_mode=off; tags+=(flat) ;;
            curve) curve_mode=on; tags+=(curve) ;;
            side) side_mode=1; tags+=(side) ;;
            hidden) hidden_mode=1; tags+=(hidden) ;;
            window-base|window|window-crop|window-hidden) window_mode=${mod}; tags+=(${mod}) ;;
            *) print -u2 "unknown modifier +${mod} in case ${case}"; exit 2 ;;
        esac
    done
    place=${base%%:*}
    limit=(); [[ ${base} == *:* ]] && limit=(--ei desktop_width ${base##*:})
    tag_suffix=${(j:-:)tags}
    name=${${base//,/x}//:/-}${tag_suffix:+-${tag_suffix}}
    pat_dir=${work}/pattern
    [[ -n ${hidpi} ]] && pat_dir=${work}/pattern-2x
    shown_panels=display1
    extras=()
    [[ -n ${curve_mode} ]] && extras+=(--es display_curve ${curve_mode})
    gaze_u=0.5
    if (( side_mode )); then
        pat_dir=${work}/pattern-side
        gaze_u=0.9
        extras+=(--es display_look_u ${gaze_u})
    fi
    if [[ ${loupe_mode} == loupe ]]; then
        (( side_mode )) || pat_dir=${work}/pattern-loupe
        extras+=(--es loupe on --es loupe_gaze ${gaze_u},0.5)
    elif [[ ${loupe_mode} == zoom ]]; then
        (( side_mode )) || pat_dir=${work}/pattern-loupe
        extras+=(--es loupe zoom --es loupe_gaze ${gaze_u},0.5)
    elif [[ ${window_mode} == window-base ]]; then
        pat_dir=${work}/pattern-window
    elif [[ ${window_mode} == window ]]; then
        pat_dir=${work}/pattern-window
        extras+=(--es lift_window 0.5,0.5)
    elif [[ ${window_mode} == window-crop ]]; then
        pat_dir=${work}/pattern-window
        shown_panels=none
        extras+=(--es lift_window 0.5,0.5)
    elif [[ ${window_mode} == window-hidden ]]; then
        pat_dir=${work}/pattern-window
        shown_panels=none
        extras+=(--es lift_window 0.5,0.5 --es lifted_window_mode hidden)
    fi
    if (( hidden_mode )); then
        shown_panels=none
    else
        show_for ${pat_dir}
    fi
    if (( ${#filters} > 1 )); then
        extras+=(--es display_filters ${filters[1]},${(j:,:)filters} --ei display_filter_seconds 6)
    elif (( ${#filters} )); then
        extras+=(--es display_filters ${filters[1]})
    fi
    ${adb_cmd} shell am force-stop ${CLIENT_PACKAGE}
    quest_ready
    ${adb_cmd} reverse tcp:${port} tcp:${port} > /dev/null 2>&1
    ${adb_cmd} logcat -c
    client_start ${host_log} ${common} --es shown ${shown_panels} --es display_place ${place} ${limit} ${extras}
    [[ ${client_result} == alive ]] || { print "${case}: the client did not start (${client_result})"; void=1; continue }
    if (( hidden_mode )); then
        sleep 3
        head_pose || void=1
        print "${name}: hidden check at $(date +%T), the client received ${client_fps} frames a second"
        vrapi_summary=$(${adb_cmd} logcat -d -s VrApi 2> /dev/null | grep "FPS=" | tail -n 5 | python3 -I ${root}/scripts/vrapi-summary.py)
        print "  vrapi:${vrapi_summary}"
        ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "the frame has [0-9]+ layers" | tail -1 | sed -E 's/.*cranpose xr: /  client: /'
        ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "displays: [0-9]+ wished" | tail -1 | sed -E 's/.*cranvr_client::displays: /  client: /'
        composed_displays=$(${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -c "display 1: ")
        print "  client: display 1 composed ${composed_displays} time(s)"
        continue
    fi
    if (( ${#filters} > 1 )); then
        # Each step starts at its line in the client's log. The capture waits 1.5 s for the
        # compositor and the display's refresh 250 ms after its pictures. A capture counts only
        # while its step still holds after it. Its measure runs beside the next step, so the
        # capture is gone a few seconds after it was taken.
        shots=() measures=()
        for i in {1..${#filters}}; do
            for wait in {1..60}; do
                ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -q "display filter step $(( i + 1 )) of" && break
                sleep 0.25
            done
            sleep 1.5
            shot=${name}-${i}-${filters[i]}
            shoot ${shot} || { void=1; continue }
            if ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep "display filter step" | tail -1 | grep -q "step $(( i + 1 )) of"; then
                shots+=(${shot})
                measure ${shot} ${pat_dir} > ${work}/${shot}.txt 2>&1 &
                measures+=($!)
            else
                print "  void: the next step began during the capture"
                rm ${work}/${shot}.png
                void=1
            fi
        done
        grep -E "Native display 1: capturing" ${host_log} | tail -1 | sed -E 's/.*capturing/  host: capturing/'
        ${adb_cmd} logcat -d -v time -s VrApi Cranpose > ${work}/${name}-logcat.txt
        grep -E "display 1: " ${work}/${name}-logcat.txt | tail -1 | sed -E 's/.*cranvr_client::display_panel: /  client: /'
        if [[ ${loupe_mode} == loupe ]]; then
            loupe_comps=$(grep -c "loupe: composed" ${work}/${name}-logcat.txt)
            print "  client: loupe composed ${loupe_comps} time(s)"
        fi
        (( ${#measures} )) && wait ${measures}
        for shot in ${shots}; do
            cat ${work}/${shot}.txt
            grep -q "  void:" ${work}/${shot}.txt && void=1
        done
        for i in {1..${#filters}}; do
            print "${filters[i]}, the compositor's time from the VrApi lines of its step:"
            # The log's ring may have dropped the first lines: the step comes from each line's number
            awk '/display filter step [0-9]+ of/ { match($0, /step [0-9]+ of/); n = substr($0, RSTART + 5, RLENGTH - 8) + 0 }
                n == step && /VrApi.*FPS=/' step=$(( i + 1 )) ${work}/${name}-logcat.txt | python3 -I ${root}/scripts/vrapi-summary.py
        done
        continue
    fi
    # Wait for the expected stream/panel state before capturing
    if [[ ${window_mode} == window-hidden ]]; then
        for i in {1..20}; do
            ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -q "launch extra lift_window:" && break
            sleep 0.5
        done
        sleep 6
        vrapi_summary=$(${adb_cmd} logcat -d -s VrApi 2> /dev/null | grep "FPS=" | tail -n 5 | python3 -I ${root}/scripts/vrapi-summary.py)
        print "${name}: hidden lifted window cost check"
        ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "the frame has [0-9]+ layers" | tail -1 | sed -E 's/.*cranpose xr: /  client: /'
        ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "layers composed by the app:" | tail -1 | sed -E 's/.*cranvr_client::ui: /  client: /'
        print "  vrapi:${vrapi_summary}"
        ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "displays: [0-9]+ wished" | tail -1 | sed -E 's/.*cranvr_client::displays: /  client: /'
        grep -E "Native displays:" ${host_log} | tail -1 | sed -E 's/.*Native displays:/  host: Native displays:/'
        continue
    elif [[ ${window_mode} == window ]]; then
        for i in {1..30}; do
            log_now=$(${adb_cmd} logcat -d -s Cranpose 2> /dev/null)
            print -r -- "${log_now}" | grep -q "window panel .*shared swapchain" \
                && print -r -- "${log_now}" | grep -qE "displays: 1 wished; in the last 5 s: [1-9]" && break
            sleep 0.5
        done
    elif [[ ${window_mode} == window-crop ]]; then
        for i in {1..30}; do
            log_now=$(${adb_cmd} logcat -d -s Cranpose 2> /dev/null)
            print -r -- "${log_now}" | grep -q "window panel .*standalone crop stream" \
                && print -r -- "${log_now}" | grep -qE "displays: 1 wished; in the last 5 s: [1-9]" && break
            sleep 0.5
        done
    else
        for i in {1..20}; do
            ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -qE "displays: 1 wished; in the last 5 s: [1-9]" && break
            sleep 0.5
        done
    fi
    sleep 2
    shot=${name}${filters:+-${filters[1]}}
    vrapi_summary=$(${adb_cmd} logcat -d -s VrApi 2> /dev/null | grep "FPS=" | tail -n 5 | python3 -I ${root}/scripts/vrapi-summary.py)
    shoot ${shot} || void=1
    print "  vrapi:${vrapi_summary}"
    ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "display 1: " | tail -1 | sed -E 's/.*cranvr_client::display_panel: /  client: /'
    ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "displays: [0-9]+ wished" | tail -1 | sed -E 's/.*cranvr_client::displays: /  client: /'
    ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "layers composed by the app:" | tail -1 | sed -E 's/.*cranvr_client::ui: /  client: /'
    if [[ -n ${window_mode} ]]; then
        ${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -E "window panel [0-9]+ " | tail -1 | sed -E 's/.*window_panel: /  client: /'
        grep -E "Native window [0-9]+ " ${host_log} | tail -2 | sed -E 's/.*Native window/  host: Native window/'
    fi
    if [[ ${loupe_mode} == loupe ]]; then
        loupe_comps=$(${adb_cmd} logcat -d -s Cranpose 2> /dev/null | grep -c "loupe: composed")
        print "  client: loupe composed ${loupe_comps} time(s)"
    fi
    measure ${shot} ${pat_dir}
    grep -E "Native display 1: capturing" ${host_log} | tail -1 | sed -E 's/.*capturing/  host: capturing/'
    grep -E "Native displays:" ${host_log} | tail -1 | sed -E 's/.*Native displays:/  host: Native displays:/'
done
exit $(( void ? 2 : 0 ))
