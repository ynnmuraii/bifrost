#!/usr/bin/env python3
"""Counterfactual quantiles from retained observer streams (offline, read-only).

Answers "what would the measured p99 be if the reliable stream carried only one class
of frame", using the same observed per-class latencies. It is a counterfactual on
recorded samples, not a measurement of a datagram channel: it cannot model UDP loss,
reordering, AEAD, replay windows or a new receive path, and it assumes the surviving
class's delivery time is unchanged.
"""
import argparse
import glob
import json
import math
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from observe import analyze  # noqa: E402


def quantile(values, percentile):
    if not values:
        return None
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * percentile / 100) - 1)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root")
    parser.add_argument("--json", required=True)
    args = parser.parse_args()
    out = {}
    for directory in sorted(glob.glob(os.path.join(args.root, "after-matrix-*"))):
        name = os.path.basename(directory)
        window = json.load(open(os.path.join(directory, "window.json")))
        result = analyze(os.path.join(directory, "source.obs"),
                         os.path.join(directory, "receiver.obs"),
                         window["measured_start_ns"], window["measured_end_ns"],
                         final_source_before_ns=window["delivery_drain_end_ns"],
                         raw_class_latencies=True)
        raw = result["raw_class_latencies_ms"]
        motion, mixed = raw["motion_only"], raw["discrete_mixed"]
        row = {
            "all_p99_ms": result["pub_to_apply"]["p99_ms"],
            "all_p95_ms": result["pub_to_apply"]["p95_ms"],
            "all_count": result["pub_to_apply"]["count"],
            "motion_only_p99_ms": quantile(motion, 99),
            "motion_only_p95_ms": quantile(motion, 95),
            "motion_only_count": len(motion),
            "discrete_mixed_p99_ms": quantile(mixed, 99),
            "discrete_mixed_p95_ms": quantile(mixed, 95),
            "discrete_mixed_count": len(mixed),
            "counterfactual_reliable_stream_without_motion_p99_ms": quantile(mixed, 99),
            "counterfactual_reliable_stream_without_motion_p95_ms": quantile(mixed, 95),
            "counterfactual_reliable_stream_without_motion_count": len(mixed),
            "discrete_mixed_over_50ms": sum(1 for value in mixed if value > 50.0),
            "motion_only_over_50ms": sum(1 for value in motion if value > 50.0),
        }
        if row["all_p99_ms"] and row["discrete_mixed_p99_ms"] is not None:
            row["p99_reduction_if_motion_left_stream_pct"] = round(
                100.0 * (1.0 - row["discrete_mixed_p99_ms"] / row["all_p99_ms"]), 1)
        out[name] = row
        print(name)
        for key, value in row.items():
            print(f"    {key} = {value}")
    with open(args.json, "w", encoding="utf-8") as stream:
        json.dump(out, stream, indent=1, sort_keys=True)


if __name__ == "__main__":
    main()
