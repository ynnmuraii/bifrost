#!/usr/bin/env python3
"""Join the transport-share breakdown with the observer class split (offline, read-only).

Reads two JSON files produced by the other bench_b scripts and prints the two tables
behind the head-of-line-blocking decision. No fixture, no sockets, no measurement: the
inputs are `breakdown.py --json` and the `reanalyze` class split, both aggregate
durations and counts only.
"""
import argparse
import json


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("breakdown", help="breakdown.json from breakdown.py")
    parser.add_argument("reanalysis", help="reanalysis.json from the observer re-analysis")
    args = parser.parse_args()

    with open(args.breakdown, encoding="utf-8") as stream:
        b = json.load(stream)
    with open(args.reanalysis, encoding="utf-8") as stream:
        r = json.load(stream)

    print("== TCP-vs-application share of the tail (loss 5%, default profile cohorts)")
    for k in sorted(b):
        if "-motion_only" in k or "-sparse_motion" in k:
            continue
        if "-l5-" not in k:
            continue
        row = b[k]
        allp = r[k]["pub_to_apply"]["p99_ms"]
        print("%-42s overall_p99=%8.2f ack_rtt_p99=%8.3f c2w_p99=%6.3f app_p99=%6.3f tcp_share=%.4f over50=%s stall_s=%s" % (
            k, allp, row["source_inject_ack_rtt_p99_ms"], row["source_capture_to_write_p99_ms"],
            row["receiver_application_p99_ms"], row["tcp_share_of_ack_rtt_p99"],
            row["source_inject_ack_rtt_over_50ms"], row["source_inject_ack_rtt_stall_total_s"]))

    print()
    print("== what a motion-only side channel would remove (class split)")
    for k in sorted(r):
        if "-l5-" not in k or "-sparse_motion" in k:
            continue
        row = r[k]
        cls = row["pub_to_apply_by_batch_class"]
        mo, dm = cls["motion_only"], cls["discrete_mixed"]
        t50 = row["tail_over_50ms_by_batch_class"]
        tot = t50["motion_only"] + t50["discrete_mixed"]
        share = 100.0 * t50["motion_only"] / tot if tot else 0.0
        print("%-42s all_p99=%8.2f  motion_only_p99=%8.2f (n=%5d)  discrete_mixed_p99=%8.2f (n=%4d)  "
              "tail>50ms motion/discrete=%d/%d (%.1f%% motion)" % (
                  k, row["pub_to_apply"]["p99_ms"], mo["p99_ms"] or 0, mo["count"],
                  dm["p99_ms"] or 0, dm["count"], t50["motion_only"], t50["discrete_mixed"], share))


if __name__ == "__main__":
    main()
