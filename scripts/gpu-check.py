#!/usr/bin/env python3
"""Gates rate-sensitive e2e runs against external GPU load on this Mac (#174).

Usage:
  gpu-check.py --pre-run [--host-log PATH] [--max-gpu-ms MS] [--max-gpu-pct PCT] [--allow]
  gpu-check.py --post-run HOST_OUT [--max-gpu-ms MS] [--allow]

The load average misses GPU contention: a busy GPU can raise cranvr-host's render GPU time
from 1.3-1.8 ms to 4.6-5.5 ms while `uptime` reads 4. This script checks:
- --pre-run: the running host's recent GPU time in host.log (when active and fresh) and
  Apple Silicon IOAccelerator utilization.
- --post-run: the median steady render_gpu_ms from an e2e run's host.out.

When GPU load exceeds the limit, the script samples AGXDeviceUserClient to name the
process(es) holding the GPU and exits 2 (void run, not a test failure). Set
CRANVR_ALLOW_GPU_LOAD=1 or pass --allow to warn and continue (exit 0).
"""

import argparse
import json
import os
import plistlib
import re
import statistics
import subprocess
import sys
import time

DEFAULT_MAX_GPU_MS = 3.5
DEFAULT_MAX_GPU_PCT = 85
DEFAULT_MAX_AGE_S = 30.0
DEFAULT_SAMPLE_S = 0.35
TAIL_BYTES = 65536

GPU_LINE_RE = re.compile(r"render\s+[0-9.]+\s+ms\s+\(GPU\s+([0-9.]+)\s+ms\)")
CREATOR_RE = re.compile(r"pid\s+(\d+),\s*(.+)")
STREAM_BREAK_MARKERS = (
    "Headset disconnected",
    "Headset focus: the stream is paused",
    "The stream sent ",
)
SELF_PROCS = {"cranvr-host", "cranvr"}


def env_float(name, default):
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        return float(raw)
    except ValueError:
        return default


def env_int(name, default):
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        return int(raw)
    except ValueError:
        return default


def active_host_log_gpu_ms(path, max_age_s=DEFAULT_MAX_AGE_S, now=None, limit=3):
    """Recent GPU execution times (ms) from an active, fresh host.log, newest first."""
    if not path or not os.path.isfile(path):
        return []
    try:
        st = os.stat(path)
    except OSError:
        return []
    now = time.time() if now is None else now
    if now - st.st_mtime > max_age_s:
        return []
    try:
        with open(path, "rb") as f:
            if st.st_size > TAIL_BYTES:
                f.seek(-TAIL_BYTES, os.SEEK_END)
            tail = f.read().decode("utf-8", errors="replace")
    except OSError:
        return []
    readings = []
    for line in reversed(tail.splitlines()):
        if any(marker in line for marker in STREAM_BREAK_MARKERS):
            break
        match = GPU_LINE_RE.search(line)
        if match:
            readings.append(float(match.group(1)))
            if len(readings) >= limit:
                break
    return readings


def run_host_out_gpu_ms(path):
    """Steady-window GPU execution times (ms) from one e2e run's host.out."""
    connected = False
    json_values = []
    log_values = []
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            for raw in f:
                if raw.startswith("@cranvr "):
                    try:
                        msg = json.loads(raw[len("@cranvr "):])
                    except json.JSONDecodeError:
                        continue
                    kind = msg.get("type")
                    if kind == "headset":
                        connected = bool(msg.get("connected", False))
                    elif kind == "stats" and connected:
                        gpu = msg.get("render_gpu_ms")
                        if isinstance(gpu, (int, float)) and gpu > 0.0 and not msg.get("paused") and not msg.get("stopped"):
                            json_values.append(float(gpu))
                elif connected:
                    match = GPU_LINE_RE.search(raw)
                    if match:
                        gpu = float(match.group(1))
                        if gpu > 0.0:
                            log_values.append(gpu)
    except OSError:
        return []
    values = json_values if json_values else log_values
    # Match e2e-report.py: skip the first warmup window when later windows exist.
    return values[1:] if len(values) > 1 else values


def accelerator_utilization():
    """Returns (device_pct, renderer_pct) from IOAccelerator, or (None, None)."""
    try:
        raw = subprocess.check_output(
            ["ioreg", "-r", "-d", "1", "-c", "IOAccelerator", "-a"],
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        items = plistlib.loads(raw)
    except Exception:
        return None, None
    device = None
    renderer = None
    for item in items:
        stats = item.get("PerformanceStatistics")
        if not isinstance(stats, dict):
            continue
        if "Device Utilization %" in stats:
            val = int(stats["Device Utilization %"])
            device = val if device is None else max(device, val)
        if "Renderer Utilization %" in stats:
            val = int(stats["Renderer Utilization %"])
            renderer = val if renderer is None else max(renderer, val)
    return device, renderer


def agx_client_gpu_ns():
    """Returns {(pid, short_name): accumulated_gpu_ns} from AGXDeviceUserClient."""
    try:
        raw = subprocess.check_output(
            ["ioreg", "-r", "-c", "AGXDeviceUserClient", "-a"],
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        items = plistlib.loads(raw)
    except Exception:
        return {}
    totals = {}
    for item in items:
        creator = item.get("IOUserClientCreator", "")
        match = CREATOR_RE.match(creator)
        if not match:
            continue
        key = (int(match.group(1)), match.group(2).strip())
        gpu_ns = 0
        for entry in item.get("AppUsage", ()):
            if isinstance(entry, dict):
                gpu_ns += int(entry.get("accumulatedGPUTime", 0))
        totals[key] = totals.get(key, 0) + gpu_ns
    return totals


def process_basename(pid, fallback):
    """Full executable basename for pid (never a directory path), or fallback."""
    try:
        out = subprocess.check_output(
            ["ps", "-p", str(pid), "-o", "comm="],
            stderr=subprocess.DEVNULL,
            timeout=2,
        ).decode("utf-8", errors="replace").strip()
        if out:
            return os.path.basename(out)
    except Exception:
        pass
    return fallback


def sample_gpu_holders(sample_s=DEFAULT_SAMPLE_S, exclude_self=True, max_holders=3):
    """Returns up to max_holders [(name, pid, ms_per_s)] sorted by GPU time descending."""
    t0 = time.monotonic()
    before = agx_client_gpu_ns()
    if not before:
        return []
    time.sleep(sample_s)
    after = agx_client_gpu_ns()
    dt = max(time.monotonic() - t0, 1e-3)
    deltas = []
    for key in set(before) | set(after):
        delta_ns = after.get(key, 0) - before.get(key, 0)
        if delta_ns <= 0:
            continue
        ms_per_s = delta_ns / 1e6 / dt
        if ms_per_s < 5.0:
            continue
        pid, short_name = key
        name = process_basename(pid, short_name)
        deltas.append((ms_per_s, name, pid))
    deltas.sort(reverse=True)
    filtered = [d for d in deltas if d[1] not in SELF_PROCS] if exclude_self else deltas
    chosen = filtered if filtered else deltas
    return [(name, pid, round(ms_per_s, 1)) for ms_per_s, name, pid in chosen[:max_holders]]


def format_holders(holders):
    if not holders:
        return "unknown process"
    return ", ".join(f"{name} (pid {pid}, {ms:.0f} ms/s)" for name, pid, ms in holders)


def report_busy(reason, allow, use_ioreg=True):
    holders = sample_gpu_holders() if use_ioreg else []
    holder_text = format_holders(holders)
    if allow:
        print(
            f"GPU gate: warning: {reason}; GPU held by {holder_text} "
            "(continuing because CRANVR_ALLOW_GPU_LOAD=1)",
            file=sys.stderr,
        )
        return 0
    print(
        f"GPU gate: void run: {reason}; GPU held by {holder_text}. "
        "Set CRANVR_ALLOW_GPU_LOAD=1 to run anyway.",
        file=sys.stderr,
    )
    return 2


def pre_run(host_log, max_gpu_ms, max_gpu_pct, allow, max_age_s, use_ioreg=True):
    readings = active_host_log_gpu_ms(host_log, max_age_s=max_age_s)
    device_pct, renderer_pct = accelerator_utilization() if use_ioreg else (None, None)
    pct_values = [p for p in (device_pct, renderer_pct) if p is not None]
    peak_pct = max(pct_values) if pct_values else None

    if readings:
        med = statistics.median(readings)
        if med > max_gpu_ms:
            return report_busy(
                f"host.log GPU time is {med:.2f} ms (limit {max_gpu_ms:.1f} ms)",
                allow,
                use_ioreg=use_ioreg,
            )
        pct_note = f", Device {device_pct}%" if device_pct is not None else ""
        print(f"GPU check: quiet (host.log GPU {med:.2f} ms{pct_note})")
        return 0

    if peak_pct is not None and peak_pct >= max_gpu_pct:
        return report_busy(
            f"GPU utilization is {peak_pct}% (limit {max_gpu_pct}%)",
            allow,
            use_ioreg=use_ioreg,
        )

    pct_note = f"Device {device_pct}%, " if device_pct is not None else ""
    print(f"GPU check: quiet ({pct_note}host.log idle)")
    return 0


def post_run(host_out, max_gpu_ms, allow, use_ioreg=True):
    values = run_host_out_gpu_ms(host_out)
    if not values:
        return 0
    med = statistics.median(values)
    worst = max(values)
    if med > max_gpu_ms:
        return report_busy(
            f"this run's host GPU time was {med:.2f} ms median (worst {worst:.2f} ms, limit {max_gpu_ms:.1f} ms)",
            allow,
            use_ioreg=use_ioreg,
        )
    return 0


def main(argv=None):
    default_log = os.environ.get(
        "CRANVR_HOST_LOG",
        os.path.expanduser("~/Library/Application Support/cranvr/host.log"),
    )
    parser = argparse.ArgumentParser(description="Check GPU load before or after an e2e run.")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--pre-run", action="store_true", help="Check running host.log and IOAccelerator before a run.")
    mode.add_argument("--post-run", metavar="HOST_OUT", help="Check steady render_gpu_ms in an e2e host.out after a rate failure.")
    parser.add_argument("--host-log", default=default_log, help="Path to the running cranvr host.log.")
    parser.add_argument("--max-gpu-ms", type=float, default=env_float("CRANVR_MAX_GPU_MS", DEFAULT_MAX_GPU_MS))
    parser.add_argument("--max-gpu-pct", type=int, default=env_int("CRANVR_MAX_GPU_PCT", DEFAULT_MAX_GPU_PCT))
    parser.add_argument("--max-age-s", type=float, default=DEFAULT_MAX_AGE_S)
    parser.add_argument("--allow", action="store_true", default=os.environ.get("CRANVR_ALLOW_GPU_LOAD") == "1")
    parser.add_argument("--no-ioreg", action="store_true", help="Skip ioreg queries (for deterministic unit tests).")
    args = parser.parse_args(argv)

    use_ioreg = not args.no_ioreg
    if args.pre_run:
        return pre_run(args.host_log, args.max_gpu_ms, args.max_gpu_pct, args.allow, args.max_age_s, use_ioreg=use_ioreg)
    return post_run(args.post_run, args.max_gpu_ms, args.allow, use_ioreg=use_ioreg)


if __name__ == "__main__":
    sys.exit(main())
