#!/usr/bin/env python3
"""Tests for scripts/gpu-check.py."""

import importlib.util
import io
import json
import os
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

SCRIPT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "gpu-check.py"))
SPEC = importlib.util.spec_from_file_location("gpu_check", SCRIPT)
GPU_CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GPU_CHECK)


class GpuCheckTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, name, content, age_s=0.0):
        path = os.path.join(self.tmp.name, name)
        with open(path, "w", encoding="utf-8") as f:
            f.write(content)
        if age_s:
            ts = time.time() - age_s
            os.utime(path, (ts, ts))
        return path

    def test_pre_run_aborts_on_active_high_host_log_gpu_time(self):
        log = self.write(
            "host.log",
            "10.0 [INFO] 106.0 fps (0 game frames), render 5.40 ms (GPU 4.70 ms), encode 4.0 ms\n"
            "15.0 [INFO] 104.2 fps (0 game frames), render 5.60 ms (GPU 5.10 ms), encode 4.1 ms\n",
        )
        err = io.StringIO()
        with mock.patch.object(GPU_CHECK, "accelerator_utilization", return_value=(72, 70)), \
             mock.patch.object(GPU_CHECK, "sample_gpu_holders", return_value=[("SimMetalHost", 4242, 410.0)]), \
             redirect_stderr(err):
            rc = GPU_CHECK.main(["--pre-run", "--host-log", log])
        self.assertEqual(rc, 2)
        self.assertIn("void run", err.getvalue())
        self.assertIn("4.90 ms", err.getvalue())
        self.assertIn("SimMetalHost (pid 4242, 410 ms/s)", err.getvalue())
        self.assertIn("CRANVR_ALLOW_GPU_LOAD=1", err.getvalue())

    def test_pre_run_allows_with_override(self):
        log = self.write(
            "host.log",
            "10.0 [INFO] 106.0 fps (0 game frames), render 5.40 ms (GPU 4.70 ms), encode 4.0 ms\n",
        )
        err = io.StringIO()
        with mock.patch.object(GPU_CHECK, "accelerator_utilization", return_value=(72, 70)), \
             mock.patch.object(GPU_CHECK, "sample_gpu_holders", return_value=[("SimMetalHost", 4242, 410.0)]), \
             redirect_stderr(err):
            rc = GPU_CHECK.main(["--pre-run", "--host-log", log, "--allow"])
        self.assertEqual(rc, 0)
        self.assertIn("warning:", err.getvalue())

    def test_pre_run_ignores_disconnected_and_stale_host_log(self):
        disconnected = self.write(
            "disconnected.log",
            "10.0 [INFO] 106.0 fps (0 game frames), render 5.40 ms (GPU 4.70 ms), encode 4.0 ms\n"
            "15.0 [INFO] Headset disconnected\n",
        )
        stale = self.write(
            "stale.log",
            "10.0 [INFO] 106.0 fps (0 game frames), render 5.40 ms (GPU 4.70 ms), encode 4.0 ms\n",
            age_s=120.0,
        )
        for path in (disconnected, stale):
            out = io.StringIO()
            with mock.patch.object(GPU_CHECK, "accelerator_utilization", return_value=(20, 20)), redirect_stdout(out):
                rc = GPU_CHECK.main(["--pre-run", "--host-log", path])
            self.assertEqual(rc, 0)
            self.assertIn("host.log idle", out.getvalue())

    def test_pre_run_aborts_on_high_utilization_when_host_log_idle(self):
        missing = os.path.join(self.tmp.name, "missing.log")
        err = io.StringIO()
        with mock.patch.object(GPU_CHECK, "accelerator_utilization", return_value=(93, 91)), \
             mock.patch.object(GPU_CHECK, "sample_gpu_holders", return_value=[("Blender", 9001, 880.0)]), \
             redirect_stderr(err):
            rc = GPU_CHECK.main(["--pre-run", "--host-log", missing])
        self.assertEqual(rc, 2)
        self.assertIn("93%", err.getvalue())
        self.assertIn("Blender (pid 9001, 880 ms/s)", err.getvalue())

    def test_post_run_skips_first_window_and_voids_on_high_render_gpu_ms(self):
        lines = [
            "@cranvr " + json.dumps({"type": "headset", "connected": True}),
            # First warmup window is high, steady windows are normal -> exit 0
            "@cranvr " + json.dumps({"type": "stats", "fps": 115.0, "render_ms": 5.5, "render_gpu_ms": 4.9}),
            "@cranvr " + json.dumps({"type": "stats", "fps": 120.0, "render_ms": 1.9, "render_gpu_ms": 1.6}),
            "@cranvr " + json.dumps({"type": "stats", "fps": 120.0, "render_ms": 1.9, "render_gpu_ms": 1.7}),
        ]
        ok_path = self.write("ok.out", "\n".join(lines) + "\n")
        self.assertEqual(GPU_CHECK.main(["--post-run", ok_path, "--no-ioreg"]), 0)

        bad_lines = [
            "@cranvr " + json.dumps({"type": "headset", "connected": True}),
            "@cranvr " + json.dumps({"type": "stats", "fps": 115.0, "render_ms": 2.1, "render_gpu_ms": 1.7}),
            "@cranvr " + json.dumps({"type": "stats", "fps": 62.0, "render_ms": 6.1, "render_gpu_ms": 4.8}),
            "@cranvr " + json.dumps({"type": "stats", "fps": 58.8, "render_ms": 6.4, "render_gpu_ms": 5.2}),
        ]
        bad_path = self.write("bad.out", "\n".join(bad_lines) + "\n")
        err = io.StringIO()
        with mock.patch.object(GPU_CHECK, "sample_gpu_holders", return_value=[("SimMetalHost", 123, 620.0)]), \
             redirect_stderr(err):
            rc = GPU_CHECK.main(["--post-run", bad_path])
        self.assertEqual(rc, 2)
        self.assertIn("5.00 ms median", err.getvalue())
        self.assertIn("SimMetalHost (pid 123, 620 ms/s)", err.getvalue())


if __name__ == "__main__":
    unittest.main()
