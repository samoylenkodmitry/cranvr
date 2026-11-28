#!/usr/bin/env python3
"""Tells how much small text changes between captures of the test pattern in a row (issue #222).

Usage: scripts/sharpness/flicker.py JSON...   the files of measure.swift --json, in the order of the
                                              captures

For each capture after the first it prints how far the four colored squares moved in the picture since
the capture before, and for the rows of 12 and 16 point text the mean change of the luma along the row
on the pattern's grid, as a share of the range from ink to paper. A panel or a head that moves by a
part of a headset pixel shifts the compositor's samples on the picture. Text whose look changes with
that shift flickers while the head moves. A pair whose squares moved less than a tenth of a pixel says
little: the samples stayed where they were.
"""
import json
import math
import sys

SIZES = (12.0, 16.0)


def rows(numbers):
    found = {}
    for polarity in ("black_on_white", "white_on_black"):
        block = numbers[polarity]
        span = max(abs(block["paper"] - block["ink"]), 1.0)
        for row in block["rows"]:
            if row["size"] in SIZES and "profile" in row:
                found[(row["size"], row["color"])] = (row["profile"], span)
    return found


def main():
    paths = sys.argv[1:]
    if len(paths) < 2:
        print(__doc__)
        return 2
    captures = [json.load(open(path)) for path in paths]
    for before, after, name in zip(captures, captures[1:], paths[1:]):
        moved = [math.dist(a, b) for a, b in zip(before["markers"], after["markers"])]
        changes = []
        old, new = rows(before), rows(after)
        for key in sorted(old):
            if key not in new:
                continue
            (a, span), (b, _) = old[key], new[key]
            count = min(len(a), len(b))
            change = sum(abs(x - y) for x, y in zip(a[:count], b[:count])) / max(count, 1) / span
            changes.append("%s %.0f pt %.1f %%" % (key[1], key[0], 100 * change))
        print("%s: the squares moved %.2f to %.2f px; %s" % (name, min(moved), max(moved), ", ".join(changes)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
