#!/usr/bin/env python3
"""PROTOTYPE measurement harness for MG seat hosting: one process per seat
(the shipped model) versus all seats in one process.

Runs the seats of a `mg-seat-bench gen` directory in one of three modes,
samples every seat process, and prints one JSON result.

  procs         one bundled-fedimintd process per seat, started the way the
                MG starts a formed seat (argv0 `fedimintd`, scrubbed env)
  multi         every seat in one `mg-seat-bench multi` process
  multi-shared  as multi, with one RocksDB for all seats (prefix per seat)

Phases: warmup, idle window, load window. Memory is the mean of the samples
in a window (and the max); CPU is cpu-seconds used in the window divided by
its length. The load is JSON-RPC over the seat's HTTP API: public reads
(session_count, status) at --rps per seat, plus one authenticated meta-module
`submit` per seat every --submit-every seconds, which puts consensus items
and database writes through every guardian.
"""

import argparse
import http.client
import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import time

PASSWORD = "bench-password"
PAGE = os.sysconf("SC_PAGE_SIZE")
TICKS = os.sysconf("SC_CLK_TCK")


def parse_seats(spec):
    out = []
    for part in spec.split(","):
        if "-" in part:
            a, b = part.split("-")
            out.extend(range(int(a), int(b) + 1))
        else:
            out.append(int(part))
    return out


def prepare(gen, seats, run_dir):
    manifest = json.load(open(os.path.join(gen, "manifest.json")))
    if os.path.exists(run_dir):
        shutil.rmtree(run_dir)
    os.makedirs(run_dir)
    for entry in manifest["seats"]:
        if entry["index"] in seats:
            src = os.path.join(gen, f"seat-{entry['index']}")
            dst = os.path.join(run_dir, f"seat-{entry['index']}")
            shutil.copytree(src, dst)
            entry["data_dir"] = os.path.join(dst, "data")
    path = os.path.join(run_dir, "manifest.json")
    json.dump(manifest, open(path, "w"))
    return manifest, path


def base_env(args, manifest):
    return {
        "PATH": "/usr/bin:/bin",
        "FM_PASSWORD_API": PASSWORD,
        "FM_PASSWORD_UI": PASSWORD,
        "FM_IROH_DNS": "https://dns.iroh.link/pkarr",
        "FM_IROH_CONNECT_OVERRIDES_PLAIN": manifest["iroh_overrides"],
        # Deterministic stability-pool oracle instead of public price feeds.
        "MG_E2E_LOCAL_IROH": "1",
        "RUST_LOG": args.rust_log,
    }


def launch(args, manifest, manifest_path, seats, run_dir):
    bindir = os.path.dirname(os.path.abspath(args.bin))
    procs = []
    taskset = [shutil.which("taskset"), "-c", args.cpus] if args.cpus else []
    if args.mode == "procs":
        for entry in manifest["seats"]:
            if entry["index"] not in seats:
                continue
            seat_dir = os.path.dirname(entry["data_dir"])
            env = base_env(args, manifest)
            env.update({
                "MG_SAFE_EVENT_DIR": os.path.join(seat_dir, "safe-events"),
                "FM_BITCOIND_URL": args.bitcoind_url,
                "FM_BITCOIND_USERNAME": args.bitcoind_user,
                "FM_BITCOIND_PASSWORD": args.bitcoind_password,
            })
            cmd = taskset + [
                os.path.join(bindir, "fedimintd"),
                "--data-dir", entry["data_dir"],
                "--bitcoin-network", "regtest",
                "--bind-p2p", f"127.0.0.1:{entry['p2p']}",
                "--bind-api", f"127.0.0.1:{entry['api']}",
                "--bind-ui", f"127.0.0.1:{entry['ui']}",
                "--bind-metrics", f"127.0.0.1:{entry['metrics']}",
                "--enable-iroh=true",
            ]
            log = open(os.path.join(seat_dir, "stderr.log"), "w")
            procs.append(subprocess.Popen(cmd, env=env, stdout=log, stderr=log))
    else:
        env = base_env(args, manifest)
        env["MG_SAFE_EVENT_DIR"] = os.path.join(run_dir, "safe-events")
        first = next(e for e in manifest["seats"] if e["index"] in seats)
        cmd = taskset + [
            os.path.join(bindir, "mg-seat-bench"), "multi",
            "--manifest", manifest_path,
            "--seats", ",".join(map(str, seats)),
            "--bitcoind-url", args.bitcoind_url,
            "--bitcoind-username", args.bitcoind_user,
            "--bitcoind-password", args.bitcoind_password,
            "--bind-metrics", f"127.0.0.1:{first['metrics']}",
        ]
        if args.mode == "multi-shared":
            cmd += ["--shared-db", os.path.join(run_dir, "shared.db")]
        log = open(os.path.join(run_dir, "stderr.log"), "w")
        procs.append(subprocess.Popen(cmd, env=env, stdout=log, stderr=log))
    return procs


def sample(pid):
    out = {}
    try:
        with open(f"/proc/{pid}/smaps_rollup") as f:
            for line in f:
                parts = line.split()
                if len(parts) >= 3 and parts[2] == "kB":
                    out[parts[0].rstrip(":")] = int(parts[1]) * 1024
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("Threads:"):
                    out["Threads"] = int(line.split()[1])
                if line.startswith("RssAnon:"):
                    out["RssAnon"] = int(line.split()[1]) * 1024
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
            out["cpu_s"] = (int(fields[11]) + int(fields[12])) / TICKS
    except (FileNotFoundError, ProcessLookupError):
        return None
    return out


def total(procs):
    agg = {"Rss": 0, "Pss": 0, "Pss_Anon": 0, "RssAnon": 0, "Private": 0, "Threads": 0, "cpu_s": 0.0, "alive": 0}
    for p in procs:
        s = sample(p.pid)
        if s is None:
            continue
        agg["alive"] += 1
        for k in ("Rss", "Pss", "Pss_Anon", "RssAnon", "Threads", "cpu_s"):
            agg[k] += s.get(k, 0)
        agg["Private"] += s.get("Private_Clean", 0) + s.get("Private_Dirty", 0)
    return agg


def rpc(port, method, params=None, auth=None, timeout=10):
    body = json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": method,
        "params": [{"auth": auth, "params": params}],
    })
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request("POST", "/", body, {"Content-Type": "application/json"})
        return json.loads(conn.getresponse().read())
    finally:
        conn.close()


def session_counts(manifest, seats):
    out = {}
    for entry in manifest["seats"]:
        if entry["index"] in seats:
            try:
                out[entry["index"]] = rpc(entry["api"], "session_count").get("result")
            except Exception as err:  # noqa: BLE001
                out[entry["index"]] = f"error: {err}"
    return out


def window(procs, seconds, interval):
    start = time.time()
    first = total(procs)
    samples = [first]
    while time.time() - start < seconds:
        time.sleep(interval)
        samples.append(total(procs))
    last = samples[-1]
    elapsed = time.time() - start
    keys = ("Rss", "Pss", "Pss_Anon", "RssAnon", "Private", "Threads")
    return {
        "seconds": round(elapsed, 1),
        "mean": {k: sum(s[k] for s in samples) / len(samples) for k in keys},
        "max": {k: max(s[k] for s in samples) for k in keys},
        "last": {k: last[k] for k in keys},
        "cpu_cores": (last["cpu_s"] - first["cpu_s"]) / elapsed,
        "alive": min(s["alive"] for s in samples),
    }


def meta_module_id(port):
    consensus = rpc(port, "client_config")["result"]
    for module_id, module in consensus["modules"].items():
        if module.get("kind") == "meta":
            return int(module_id)
    raise RuntimeError("no meta module")


def load(manifest, seats, seconds, rps, submit_every, stats):
    stop = time.time() + seconds
    entries = [e for e in manifest["seats"] if e["index"] in seats]
    meta_id = meta_module_id(entries[0]["api"])

    def reader(entry):
        n = 0
        while time.time() < stop:
            t0 = time.time()
            method = "session_count" if n % 2 == 0 else "status"
            try:
                rpc(entry["api"], method, auth=PASSWORD if method == "status" else None)
                stats["ok"] += 1
            except Exception:  # noqa: BLE001
                stats["err"] += 1
            n += 1
            time.sleep(max(0.0, 1.0 / rps - (time.time() - t0)))

    def submitter(entry):
        n = 0
        while time.time() < stop:
            t0 = time.time()
            value = os.urandom(64).hex()
            try:
                reply = rpc(entry["api"], f"module_{meta_id}_submit",
                            {"key": 0, "value": value}, auth=PASSWORD)
                stats["submit_ok" if "result" in reply else "submit_err"] += 1
                if "error" in reply and stats.get("first_error") is None:
                    stats["first_error"] = reply["error"]
            except Exception as err:  # noqa: BLE001
                stats["submit_err"] += 1
                stats.setdefault("first_error", str(err))
            n += 1
            time.sleep(max(0.0, submit_every - (time.time() - t0)))

    threads = []
    for entry in entries:
        threads.append(threading.Thread(target=reader, args=(entry,), daemon=True))
        threads.append(threading.Thread(target=submitter, args=(entry,), daemon=True))
    for t in threads:
        t.start()
    return threads


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--bin", required=True)
    p.add_argument("--gen", required=True)
    p.add_argument("--mode", choices=["procs", "multi", "multi-shared"], required=True)
    p.add_argument("--seats", required=True)
    p.add_argument("--cpus", default="")
    p.add_argument("--warmup", type=int, default=90)
    p.add_argument("--idle", type=int, default=180)
    p.add_argument("--load", type=int, default=180)
    p.add_argument("--rps", type=float, default=20)
    p.add_argument("--submit-every", type=float, default=2.0)
    p.add_argument("--interval", type=float, default=5)
    p.add_argument("--bitcoind-url", default="http://127.0.0.1:48443")
    p.add_argument("--bitcoind-user", default="bench")
    p.add_argument("--bitcoind-password", default="bench")
    p.add_argument("--rust-log", default="info")
    p.add_argument("--run-dir")
    args = p.parse_args()

    seats = parse_seats(args.seats)
    run_dir = args.run_dir or os.path.join(args.gen, f"run-{args.mode}-{len(seats)}")
    manifest, manifest_path = prepare(args.gen, seats, run_dir)
    procs = launch(args, manifest, manifest_path, seats, run_dir)
    result = {"mode": args.mode, "seats": len(seats), "cpus": args.cpus, "processes": len(procs)}
    try:
        time.sleep(args.warmup)
        result["sessions_after_warmup"] = session_counts(manifest, seats)
        result["idle"] = window(procs, args.idle, args.interval)
        result["sessions_after_idle"] = session_counts(manifest, seats)
        stats = {"ok": 0, "err": 0, "submit_ok": 0, "submit_err": 0}
        load(manifest, seats, args.load, args.rps, args.submit_every, stats)
        result["load"] = window(procs, args.load, args.interval)
        result["load_requests"] = stats
        result["sessions_after_load"] = session_counts(manifest, seats)
    finally:
        for proc in procs:
            proc.send_signal(signal.SIGTERM)
        for proc in procs:
            try:
                proc.wait(timeout=20)
            except subprocess.TimeoutExpired:
                proc.kill()
    print(json.dumps(result))


if __name__ == "__main__":
    main()
