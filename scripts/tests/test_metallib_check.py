#!/usr/bin/env python3
"""Integration tests for scripts/metallib-check.py."""

import importlib.util
import io
import os
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

SCRIPT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "metallib-check.py"))
SPEC = importlib.util.spec_from_file_location("metallib_check", SCRIPT)
METALLIB_CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(METALLIB_CHECK)

SAMPLE_SHADER = """
#include <metal_stdlib>
using namespace metal;
kernel void noop(device uint* out [[buffer(0)]], uint id [[thread_position_in_grid]]) {
    out[id] = id;
}
"""


def compile_metallib(tmpdir: str, name: str, metal_args: list[str]) -> bytes:
    src = os.path.join(tmpdir, f"{name}.metal")
    air = os.path.join(tmpdir, f"{name}.air")
    lib = os.path.join(tmpdir, f"{name}.metallib")
    with open(src, "w", encoding="utf-8") as f:
        f.write(SAMPLE_SHADER)
    subprocess.run(
        ["xcrun", "-sdk", "macosx", "metal", *metal_args, "-c", src, "-o", air],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        ["xcrun", "-sdk", "macosx", "metallib", air, "-o", lib],
        check=True,
        capture_output=True,
    )
    with open(lib, "rb") as f:
        return f.read()


class MetallibCheckTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()

    def tearDown(self):
        self.tmp.cleanup()

    def test_accepts_metal31_macos14_embedded_in_binary(self):
        lib_bytes = compile_metallib(
            self.tmp.name, "ok", ["-std=metal3.1", "--target=air64-apple-macos14.0"]
        )
        fake_dll = os.path.join(self.tmp.name, "d3d11.dll")
        # Include a decoy "MTLB" ASCII marker before the real library to verify false-positive rejection.
        with open(fake_dll, "wb") as f:
            f.write(b"MZ\x90\x00MTLBnot-a-library" + b"\x00" * 64 + lib_bytes + b"\x00" * 32)

        out = io.StringIO()
        err = io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = METALLIB_CHECK.main(["--require-embedded", fake_dll])
        self.assertEqual(rc, 0, err.getvalue())
        self.assertIn("checked 1 Metal library", out.getvalue())

    def test_rejects_newer_metal_language_and_os_version(self):
        lib_bytes = compile_metallib(
            self.tmp.name, "too_new", ["-std=metal3.2", "--target=air64-apple-macos15.0"]
        )
        fake_dll = os.path.join(self.tmp.name, "d3d11.dll")
        with open(fake_dll, "wb") as f:
            f.write(b"\x00" * 128 + lib_bytes)

        out = io.StringIO()
        err = io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = METALLIB_CHECK.main(["--require-embedded", fake_dll])
        self.assertEqual(rc, 1)
        self.assertIn("macOS version 15.0 exceeds 14.0", err.getvalue())
        self.assertIn("Metal language version 3.2 exceeds 3.1", err.getvalue())

    def test_require_embedded_fails_when_missing(self):
        empty = os.path.join(self.tmp.name, "empty.dll")
        with open(empty, "wb") as f:
            f.write(b"MZ" + b"MTLB" + b"\x00" * 256)

        err = io.StringIO()
        with redirect_stderr(err):
            rc = METALLIB_CHECK.main(["--require-embedded", empty])
        self.assertEqual(rc, 1)
        self.assertIn("contains no valid MTLB library", err.getvalue())


if __name__ == "__main__":
    unittest.main()
