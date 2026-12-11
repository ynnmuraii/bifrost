#!/usr/bin/env python3
"""Offline frame-class accounting of the reliable stream, from retained observer files.

Aggregates only: frame counts and byte totals per class. No event contents, coordinates
or identifiers are printed. This quantifies what share of the single TCP stream a
motion-only side channel would drain.
"""
import argparse
import glob
import json
import os
import struct
from pathlib import Path

import observe


def frames(path):
    """Yield (tag, direction, body_bytes) for every observer record."""
    with Path(path).open("rb") as stream:
        while True:
            raw = stream.read(observe.HEADER.size)
            if not raw or len(raw) != observe.HEADER.size:
                return
            magic, direction, tag, reserved, ns, seq, pid, size = observe.HEADER.unpack(raw)
            if magic != b"BBO1":
                raise ValueError("invalid observer record")
            body = stream.read(size)
            if len(body) != size:
                raise ValueError("truncated observer payload")
            yield tag, direction, body


def classify(body, events_field):
    kinds = [kind for kind, _ in observe.events(observe.fields(body), events_field)]
    if not kinds:
        return "empty"
    return "motion_only" if all(kind == "pointer" for kind in kinds) else "discrete_mixed"


def account(path, tag, direction, events_field):
    result = {"motion_only": [0, 0], "discrete_mixed": [0, 0], "empty": [0, 0]}
    for record_tag, record_direction, body in frames(path):
        if record_tag != tag or record_direction != direction:
            continue
        name = classify(body, events_field)
        result[name][0] += 1
        result[name][1] += len(body)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root")
    parser.add_argument("--json", required=True)
    args = parser.parse_args()
    out = {}
    for directory in sorted(glob.glob(os.path.join(args.root, "after-matrix-*"))):
        name = os.path.basename(directory)
        source = account(os.path.join(directory, "source.obs"), 42, 1, 1)
        receiver = account(os.path.join(directory, "receiver.obs"), 14, 0, 3)
        out[name] = {"source_captured_batches": source, "receiver_inject_frames": receiver}
    with open(args.json, "w", encoding="utf-8") as stream:
        json.dump(out, stream, indent=1, sort_keys=True)
    for name, row in out.items():
        for side, table in row.items():
            total_frames = sum(value[0] for value in table.values())
            total_bytes = sum(value[1] for value in table.values())
            motion_frames = table["motion_only"][0]
            motion_bytes = table["motion_only"][1]
            print(f"{name:44s} {side:24s} frames={total_frames:6d} motion_frames={motion_frames:6d} "
                  f"({100.0 * motion_frames / total_frames if total_frames else 0:5.1f}%) "
                  f"bytes={total_bytes:8d} motion_bytes={motion_bytes:8d} "
                  f"({100.0 * motion_bytes / total_bytes if total_bytes else 0:5.1f}%)")


if __name__ == "__main__":
    main()
