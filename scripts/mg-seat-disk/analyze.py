#!/usr/bin/env python3
"""PROTOTYPE: summarise mg-seat-disk VM runs. Usage: analyze.py RUN_DIR...

Per window (idle, load) and layer: GB written per seat per hour and write
IOs per seat per hour. Layers: process write_bytes (what the seats asked the
kernel to write back), filesystem counters (ext4 lifetime_write_kbytes, ZFS
objset nwritten = logical bytes written into the dataset), guest block device
(/proc/diskstats sectors written, write IOs, flushes), and host (QEMU
query-blockstats on the data drive: what reached the image file).
"""
import json
import os
import sys


def interp(rows, t, key):
    for a, b in zip(rows, rows[1:]):
        if a["t"] <= t <= b["t"]:
            return a[key] + (b[key] - a[key]) * (t - a["t"]) / (b["t"] - a["t"])
    return None


def summarise(run):
    out_dir = os.path.join(run, "share", "out")
    result = json.load(open(os.path.join(out_dir, "result.json")))
    params = dict(l.strip().split("=", 1) for l in open(os.path.join(run, "share", "params.env")) if "=" in l)
    host = [json.loads(l) for l in open(os.path.join(run, "host-qmp.jsonl"))] if os.path.exists(os.path.join(run, "host-qmp.jsonl")) else []
    seats = result["seats"]
    rows = []
    for window in ("idle", "load"):
        w = result[window]
        hours = w["seconds"] / 3600
        per = lambda v: v / seats / hours
        d = w["storage_delta"]
        row = {
            "fs": params["FS"], "mode": result["mode"], "window": window, "minutes": round(w["seconds"] / 60, 1),
            "proc_GB": per(w["process_write_bytes"]) / 1e9,
            "disk_GB": per(d["disk_sectors_written"] * 512) / 1e9,
            "disk_wIO_k": per(d["disk_writes"]) / 1e3,
            "disk_flush_k": per(d["disk_flushes"]) / 1e3,
            "avg_write_KiB": d["disk_sectors_written"] * 512 / max(1, d["disk_writes"]) / 1024,
            "cpu_cores": w["cpu_cores"],
            "fs_used_growth_MB": per(d["fs_used_bytes"]) / 1e6,
        }
        if "ext4_lifetime_write_bytes" in d:
            row["fs_GB"] = per(d["ext4_lifetime_write_bytes"]) / 1e9
        if "zfs_nwritten" in d:
            row["fs_GB"] = per(d["zfs_nwritten"]) / 1e9
        if "btrfs_commits" in d:
            row["btrfs_commits_per_h"] = d["btrfs_commits"] / hours
        a, b = interp(host, w["t_start"], "wr_bytes"), interp(host, w["t_end"], "wr_bytes")
        if a is not None and b is not None:
            row["host_GB"] = per(b - a) / 1e9
            row["host_wIO_k"] = per(interp(host, w["t_end"], "wr_operations") - interp(host, w["t_start"], "wr_operations")) / 1e3
        sessions = result.get(f"sessions_after_{window}", {})
        before = result.get("sessions_after_warmup" if window == "idle" else "sessions_after_idle", {})
        try:
            row["sessions"] = min(sessions[k] - before[k] for k in sessions)
        except (TypeError, KeyError, ValueError):
            row["sessions"] = None
        rows.append(row)
    return rows


if __name__ == "__main__":
    for run in sys.argv[1:]:
        for row in summarise(run):
            print(json.dumps({k: (round(v, 3) if isinstance(v, float) else v) for k, v in row.items()}))
