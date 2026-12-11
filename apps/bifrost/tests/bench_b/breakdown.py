#!/usr/bin/env python3
"""Extract the per-profile TCP-vs-application breakdown from retained bench artifacts.

Read-only post-processing of `input-metrics.log` / `*.core.log` / `*.agent.log`; it
runs no fixture and opens no socket. Every value is an aggregate duration or count:
no coordinates, keys, tokens or event contents are read or emitted.
"""
import argparse
import glob
import json
import os
import re

SNAPSHOT = re.compile(
    r"lifetime=DurationSnapshot \{ count: (\d+), unknown_count: (\d+), sum_us: (\d+), "
    r"p50_us: (\S+), p95_us: (\S+), p99_us: (\S+), max_us: (\S+), over_50ms: (\d+), "
    r"stall_total_us: (\d+)")
INJECT = re.compile(
    r'stage="inject_local_us" scope="lifetime".*?count=(\d+).*?p50_us=(\S+) '
    r"p95_us=(\S+) p99_us=(\S+) max_us=(\S+) over_50ms=(\d+)")
STAGE = re.compile(r'stage=("?)([A-Za-z_]+)\1')


def snapshot(text):
    """Last lifetime snapshot per stage; the final publication wins over window rows."""
    result = {}
    for line in text.splitlines():
        if "input duration metrics" not in line:
            continue
        stage = STAGE.search(line)
        if not stage:
            continue
        name = stage.group(2)
        if name == "inject_local_us":
            found = INJECT.search(line)
            if found:
                result[name] = {
                    "count": int(found.group(1)), "p50_us": found.group(2),
                    "p95_us": found.group(3), "p99_us": found.group(4),
                    "max_us": found.group(5), "over_50ms": int(found.group(6)),
                }
            continue
        found = SNAPSHOT.search(line)
        if found:
            result[name] = {
                "count": int(found.group(1)), "unknown_count": int(found.group(2)),
                "sum_us": int(found.group(3)), "p50_us": found.group(4),
                "p95_us": found.group(5), "p99_us": found.group(6),
                "max_us": found.group(7), "over_50ms": int(found.group(8)),
                "stall_total_us": int(found.group(9)),
            }
    return result


def ms(value):
    if value in (None, "None"):
        return None
    return round(int(value.strip("Some()")) / 1000.0, 3)


def profile(directory):
    def read(name):
        path = os.path.join(directory, name)
        if not os.path.exists(path):
            return {}
        with open(path, errors="replace") as stream:
            return snapshot(stream.read())

    return {"source_core": read("source.core.log"),
            "receiver_core": read("receiver.core.log"),
            "receiver_agent": read("receiver.agent.log")}


def summarize(measured):
    def at(where, stage, key="p99_us"):
        return ms(measured[where].get(stage, {}).get(key))

    # Send->read is the transport share of the round trip: the receiver's own TLS write
    # plus inbound dispatch and the adapter are application work.
    ack = at("source_core", "InjectAckRtt")
    capture_to_write = at("source_core", "CaptureToWrite")
    inbound = at("receiver_core", "InboundDispatch")
    adapter = at("receiver_agent", "inject_local_us")
    receiver_tls = at("receiver_core", "TlsWrite")
    return {
        "source_capture_to_enqueue_p99_ms": at("source_core", "CaptureToEnqueue"),
        "source_enqueue_to_write_p99_ms": at("source_core", "EnqueueToWrite"),
        "source_capture_to_write_p99_ms": capture_to_write,
        "source_tls_write_p99_ms": at("source_core", "TlsWrite"),
        "source_inject_ack_rtt_p99_ms": ack,
        "source_capture_to_ack_p99_ms": at("source_core", "CaptureToAck"),
        "receiver_inbound_dispatch_p99_ms": inbound,
        "receiver_tls_write_p99_ms": receiver_tls,
        "receiver_inject_local_p99_ms": adapter,
        "receiver_application_p99_ms": (None if inbound is None or adapter is None
                                        else round(inbound + adapter, 3)),
        "tcp_share_of_ack_rtt_p99": (None if ack in (None, 0) or inbound is None
                                     or adapter is None or receiver_tls is None
                                     else round(max(0.0, ack - inbound - adapter - receiver_tls) / ack, 4)),
        "source_inject_ack_rtt_over_50ms": measured["source_core"].get("InjectAckRtt", {}).get("over_50ms"),
        "source_inject_ack_rtt_stall_total_s": round(
            measured["source_core"].get("InjectAckRtt", {}).get("stall_total_us", 0) / 1e6, 3),
        "source_capture_to_write_over_50ms": measured["source_core"].get("CaptureToWrite", {}).get("over_50ms"),
        "receiver_inbound_dispatch_over_50ms": measured["receiver_core"].get("InboundDispatch", {}).get("over_50ms"),
        "receiver_inject_local_over_50ms": measured["receiver_agent"].get("inject_local_us", {}).get("over_50ms"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", help="bench results directory holding after-matrix-* artifacts")
    parser.add_argument("--json", required=True)
    args = parser.parse_args()
    result = {}
    for directory in sorted(glob.glob(os.path.join(args.root, "after-matrix-*"))):
        name = os.path.basename(directory)
        result[name] = summarize(profile(directory))
    with open(args.json, "w", encoding="utf-8") as stream:
        json.dump(result, stream, indent=1, sort_keys=True)
    for name, row in result.items():
        print(name)
        for key, value in row.items():
            print(f"    {key} = {value}")


if __name__ == "__main__":
    main()
