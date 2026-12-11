import json

FILES = {
    "baseline": "/results/slice-m-0.5.2-after.jsonl",
    "floor": "/results/slice-m-0.5.2-floor-loss0.jsonl",
    "motion_only": "/results/slice-m-0.5.2-motion-only.jsonl",
    "sparse": "/results/slice-m-0.5.2-sparse-motion.jsonl",
    "repeat": "/results/slice-m-0.5.2-repeat-loss5.jsonl",
}
rows = {}
for tag, path in FILES.items():
    for line in open(path):
        row = json.loads(line)
        rows[(tag, row["loss_pct"], row["seed"])] = row

re_ = json.load(open("/results/reanalysis.json"))
bd = json.load(open("/results/breakdown.json"))


def dir_name(tag, loss, seed):
    base = f"after-matrix-l{loss}-d0-j0-s{seed}"
    if tag == "motion_only":
        return base + "-motion_only"
    if tag == "sparse":
        return base + "-sparse_motion"
    if tag == "repeat":
        return base + "-repeat"
    return base


print("### per-profile table")
header = ("cohort", "loss", "seed", "status", "p50", "p95", "p99", "n", "stalls",
          "stall_excess", "maxgap", "wrong_click", "wrong_order", "cross_lease", "final")
print(" | ".join(header))
for key in sorted(rows, key=lambda k: (FILES and list(FILES).index(k[0]), k[1], k[2])):
    tag, loss, seed = key
    row = rows[key]
    age = row["pub_to_apply"]
    print(" | ".join([
        tag, str(loss), str(seed), row["status"],
        f"{age['p50_ms']:.2f}" if age["p50_ms"] else "-",
        f"{age['p95_ms']:.2f}" if age["p95_ms"] else "-",
        f"{age['p99_ms']:.2f}" if age["p99_ms"] else "-",
        str(age["count"]),
        str(row["stalls_over_50ms_count"]),
        f"{row['stall_excess_ms']:.1f}",
        f"{row['max_active_gap_ms']:.1f}",
        str(row["wrong_click_count"]), str(row["wrong_order_count"]),
        str(row["lease_leak_count"]), str(row["final_position_delivered"]),
    ]))

print()
print("### tcp/qdisc counters")
for key in sorted(rows, key=lambda k: (list(FILES).index(k[0]), k[1], k[2])):
    tag, loss, seed = key
    row = rows[key]
    tcp = row["tcp_counters"]
    qd = row["netem_counters"]
    print(f"{tag:12s} loss={loss} seed={seed} in={tcp['Tcp.InSegs']} out={tcp['Tcp.OutSegs']} "
          f"retrans={tcp['Tcp.RetransSegs']} fast={tcp['TcpExt.TCPFastRetrans']} "
          f"rto={tcp['TcpExt.TCPTimeouts']} probes={tcp['TcpExt.TCPLossProbes']} "
          f"qdisc_pkts={qd['packets']} drops={qd['drops']} bytes={qd['bytes']}")

print()
print("### breakdown (ms, p99 of the product's own bounded histograms)")
for name in sorted(bd):
    row = bd[name]
    print(f"{name}: c2e={row['source_capture_to_enqueue_p99_ms']} "
          f"e2w={row['source_enqueue_to_write_p99_ms']} "
          f"c2w={row['source_capture_to_write_p99_ms']} "
          f"src_tls={row['source_tls_write_p99_ms']} "
          f"ack_rtt={row['source_inject_ack_rtt_p99_ms']} "
          f"c2ack={row['source_capture_to_ack_p99_ms']} "
          f"inbound={row['receiver_inbound_dispatch_p99_ms']} "
          f"rcv_tls={row['receiver_tls_write_p99_ms']} "
          f"inject_local={row['receiver_inject_local_p99_ms']} "
          f"app={row['receiver_application_p99_ms']} "
          f"ack_over50={row['source_inject_ack_rtt_over_50ms']} "
          f"ack_stall_s={row['source_inject_ack_rtt_stall_total_s']}")

print()
print("### class split (observer re-analysis)")
for name in sorted(re_):
    row = re_[name]
    cls = row["pub_to_apply_by_batch_class"]
    print(f"{name}: all_p99={row['pub_to_apply']['p99_ms']} "
          f"motion_p99={row['pub_to_apply_motion']['p99_ms']} "
          f"disc_p99={row['pub_to_apply_discrete']['p99_ms']} "
          f"motion_only_p99={cls['motion_only']['p99_ms']} "
          f"discrete_mixed_p99={cls['discrete_mixed']['p99_ms']} "
          f"tail50={row['tail_over_50ms_by_batch_class']}")
