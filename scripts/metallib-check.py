#!/usr/bin/env python3
"""Checks standalone and embedded Apple Metal libraries (MTLB) against target OS and Metal version ceilings."""

from __future__ import annotations

import argparse
import os
import struct
import sys
from dataclasses import dataclass
from typing import Iterable

MTLB_MAGIC = b"MTLB"
HEADER_STRUCT = struct.Struct("<4sHHHBBHHQQQQQQQQQ")
HEADER_SIZE = HEADER_STRUCT.size  # 88 bytes
PLATFORM_MACOS_MASK = 0x7FFF
PLATFORM_MACOS = 0x0001
OS_MACOS = 0x81
VERS_STRUCT = struct.Struct("<HHHH")


@dataclass(frozen=True)
class MetalLibInfo:
    offset: int
    file_size: int
    format_version: tuple[int, int]
    os_version: tuple[int, int]
    function_count: int
    max_air_version: tuple[int, int]
    max_language_version: tuple[int, int]


def parse_version(text: str) -> tuple[int, int]:
    parts = text.split(".")
    if len(parts) != 2 or not all(p.isdigit() for p in parts):
        raise argparse.ArgumentTypeError(f"expected MAJOR.MINOR, got {text!r}")
    return (int(parts[0]), int(parts[1]))


def format_version(ver: tuple[int, int]) -> str:
    return f"{ver[0]}.{ver[1]}"


def parse_metallib_at(data: bytes, offset: int) -> MetalLibInfo | None:
    if offset + HEADER_SIZE > len(data):
        return None
    (
        magic,
        platform,
        ver_major,
        ver_minor,
        _file_type,
        os_id,
        os_major,
        os_minor,
        file_size,
        fn_list_offset,
        fn_list_size,
        _pub_off,
        _pub_size,
        _priv_off,
        _priv_size,
        bitcode_offset,
        bitcode_size,
    ) = HEADER_STRUCT.unpack_from(data, offset)

    if magic != MTLB_MAGIC:
        return None
    if (platform & PLATFORM_MACOS_MASK) != PLATFORM_MACOS and os_id != OS_MACOS:
        return None
    if file_size < HEADER_SIZE or offset + file_size > len(data):
        return None
    if fn_list_offset < HEADER_SIZE or fn_list_offset + 4 + fn_list_size > file_size:
        return None
    if bitcode_offset + bitcode_size > file_size:
        return None

    fn_count_pos = offset + fn_list_offset
    (fn_count,) = struct.unpack_from("<I", data, fn_count_pos)
    pos = fn_count_pos + 4
    fn_end = pos + fn_list_size

    max_air = (0, 0)
    max_lang = (0, 0)
    parsed_fns = 0

    for _ in range(fn_count):
        if pos + 4 > fn_end:
            return None
        (record_size,) = struct.unpack_from("<I", data, pos)
        if record_size < 8 or pos + record_size > fn_end:
            return None
        tpos = pos + 4
        rec_end = pos + record_size
        saw_endt = False
        while tpos + 4 <= rec_end:
            tag = data[tpos : tpos + 4]
            tpos += 4
            if tag == b"ENDT":
                saw_endt = True
                break
            if tpos + 2 > rec_end:
                return None
            (tag_size,) = struct.unpack_from("<H", data, tpos)
            tpos += 2
            if tpos + tag_size > rec_end:
                return None
            if tag == b"VERS" and tag_size == 8:
                air_maj, air_min, lang_maj, lang_min = VERS_STRUCT.unpack_from(data, tpos)
                if (air_maj, air_min) > max_air:
                    max_air = (air_maj, air_min)
                if (lang_maj, lang_min) > max_lang:
                    max_lang = (lang_maj, lang_min)
            tpos += tag_size
        if not saw_endt:
            return None
        parsed_fns += 1
        pos = tpos

    if parsed_fns != fn_count or max_lang == (0, 0):
        return None

    return MetalLibInfo(
        offset=offset,
        file_size=file_size,
        format_version=(ver_major, ver_minor),
        os_version=(os_major, os_minor),
        function_count=fn_count,
        max_air_version=max_air,
        max_language_version=max_lang,
    )


def scan_bytes(data: bytes) -> list[MetalLibInfo]:
    results: list[MetalLibInfo] = []
    pos = 0
    while True:
        idx = data.find(MTLB_MAGIC, pos)
        if idx < 0:
            break
        info = parse_metallib_at(data, idx)
        if info is not None:
            results.append(info)
            pos = idx + info.file_size
        else:
            pos = idx + 4
    return results


def iter_files(paths: Iterable[str]) -> Iterable[str]:
    for path in paths:
        if os.path.isdir(path):
            for dirpath, _dirnames, filenames in os.walk(path):
                for name in sorted(filenames):
                    full = os.path.join(dirpath, name)
                    if not os.path.islink(full) and os.path.isfile(full):
                        yield full
        else:
            yield path


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify that standalone and embedded Metal libraries stay within macOS and Metal version limits."
    )
    parser.add_argument(
        "--max-os",
        type=parse_version,
        default=(14, 0),
        help="Maximum allowed MTLB macOS version (default: 14.0).",
    )
    parser.add_argument(
        "--max-metal",
        type=parse_version,
        default=(3, 1),
        help="Maximum allowed Metal language version (default: 3.1).",
    )
    parser.add_argument(
        "--require-embedded",
        action="store_true",
        help="Fail if any given file contains zero Metal libraries.",
    )
    parser.add_argument("paths", nargs="+", help="Files or directories to scan.")
    args = parser.parse_args(argv)

    failures: list[str] = []
    total_libs = 0

    for path in iter_files(args.paths):
        try:
            with open(path, "rb") as f:
                data = f.read()
        except OSError as exc:
            failures.append(f"{path}: cannot read ({exc})")
            continue

        libs = scan_bytes(data)
        if args.require_embedded and not libs:
            failures.append(f"{path}: contains no valid MTLB library")
            continue

        for lib in libs:
            total_libs += 1
            if lib.os_version > args.max_os:
                failures.append(
                    f"{path} (offset {lib.offset}): MTLB macOS version {format_version(lib.os_version)} "
                    f"exceeds {format_version(args.max_os)}"
                )
            if lib.max_language_version > args.max_metal:
                failures.append(
                    f"{path} (offset {lib.offset}): Metal language version "
                    f"{format_version(lib.max_language_version)} exceeds {format_version(args.max_metal)}"
                )

    if failures:
        for line in failures:
            print(f"FAIL: {line}", file=sys.stderr)
        return 1

    print(
        f"OK: checked {total_libs} Metal library(ies) "
        f"(<= macOS {format_version(args.max_os)}, Metal {format_version(args.max_metal)})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
