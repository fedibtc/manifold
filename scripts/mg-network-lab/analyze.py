#!/usr/bin/env python3
"""Turn `lab.py` scrapes into per-seat P2P rates and a byte breakdown.

LAB ONLY. Usage:
    scripts/mg-network-lab/analyze.py <run-dir> [--warmup-min 20] [--json]

Per seat it reports `fm_peer_transport_bytes_total` (what production's
telemetry reports), message and session rates, and RTTs. The breakdown
splits the same transport bytes, averaged per seat, into:
- application payload by P2P message kind (bincode `P2PMessage` frames),
- QUIC packet overhead, estimated as 27 bytes per datagram (1-byte short
  header flags, 8-byte connection id as noq generates, 2-byte packet number,
  16-byte AEAD tag) and 6 bytes of STREAM frame header per message,
- the rest: ACK, PING, flow-control and path frames and padding.
"""

import argparse
import collections
import json
import re
import statistics
import sys

LINE = re.compile(r'([a-zA-Z_:][\w:]*)(\{[^}]*\})?\s+(\S+)')
LABEL = re.compile(r'(\w+)="([^"]*)"')
PACKET_OVERHEAD = 27
SIZE_RULE = re.compile(r'counter packets (\d+) bytes (\d+) comment "(tx|rx) (\d+)-(\d+)"')
STREAM_HEADER = 6


def parse(text):
    for line in text.splitlines():
        if not line or line[0] == "#":
            continue
        m = LINE.match(line)
        if m:
            yield m.group(1), dict(LABEL.findall(m.group(2) or "")), float(m.group(3))


def seat_counters(text):
    """Cumulative counters of one seat's scrape, keyed for subtraction."""
    c = collections.Counter()
    rtt = []
    for name, labels, value in parse(text):
        if name == "fm_peer_transport_bytes_total":
            c["transport", labels["direction"]] += value
        elif name == "fm_peer_messages_total":
            c["messages", labels["direction"]] += value
        elif name == "fm_consensus_sessions_completed_total":
            c["sessions"] += value
        elif name == "fm_consensus_items_processed_total":
            c["items"] += value
        elif name == "fm_peer_connect_total":
            c["connects"] += value
        elif name == "fm_peer_transport_rtt_seconds":
            rtt.append(value)
        elif name == "fm_lab_p2p_frames_total":
            d = labels["direction"]
            c["frame_bytes", d, labels["kind"]] += value * int(labels["size"])
            c["frames", d] += value
        elif name == "fm_lab_quic" and labels["path"] == "all":
            d = "outgoing" if labels["dir"] == "tx" else "incoming"
            c["quic", d, labels["stat"]] += value
        elif name == "fm_lab_quic" and labels["stat"] == "udp_bytes":
            d = "outgoing" if labels["dir"] == "tx" else "incoming"
            c["path_bytes", d, labels["path"].split("-")[0]] += value
    return c, rtt


def sizes(text):
    """Cumulative (direction, lo, hi) -> [packets, bytes] of a host's `ip sizes` table."""
    out = {}
    for m in SIZE_RULE.finditer(text or ""):
        out[m.group(3), int(m.group(4)), int(m.group(5))] = [int(m.group(1)), int(m.group(2))]
    return out


def load(run, warmup_min):
    recs = [json.loads(line) for line in open(f"{run}/scrape.jsonl")]
    t0 = recs[0]["t"] + warmup_min * 60
    window = [r for r in recs if r["t"] >= t0]
    if len(window) < 2:
        sys.exit(f"{run}: not enough scrapes after a {warmup_min} min warmup")
    first, last = window[0], window[-1]
    hours = (last["t"] - first["t"]) / 3600
    seats = []
    for a, b in zip(first["seats"], last["seats"]):
        if not a["metrics"] or not b["metrics"]:
            continue
        ca, _ = seat_counters(a["metrics"])
        cb, rtt = seat_counters(b["metrics"])
        delta = {k: (cb[k] - ca.get(k, 0)) / hours for k in cb}
        seats.append(dict(federation=b["federation"], peer=b["peer"], host=b["host"],
                          rates=delta, rtt_ms=statistics.median(rtt) * 1000 if rtt else None))
    hosts = []
    for a, b in zip(first["hosts"], last["hosts"]):
        def tot(dev):
            rx = tx = 0
            for line in dev.splitlines()[2:]:
                name, counters = line.split(":", 1)
                if name.strip() == "lo":
                    continue
                f = counters.split()
                rx += int(f[0]); tx += int(f[8])
            return rx, tx
        (rxa, txa), (rxb, txb) = tot(a["dev"]), tot(b["dev"])
        sa, sb = sizes(a.get("sizes")), sizes(b.get("sizes"))
        hist = {k: [(v[0] - sa.get(k, [0, 0])[0]) / hours, (v[1] - sa.get(k, [0, 0])[1]) / hours]
                for k, v in sb.items()}
        hosts.append(dict(host=b["host"], rx_MBh=(rxb - rxa) / hours / 1e6,
                          tx_MBh=(txb - txa) / hours / 1e6, sizes=hist))
    return dict(hours=hours, seats=seats, hosts=hosts,
                destinations=destinations(run, first, last, hours))


def mean(xs):
    xs = list(xs)
    return sum(xs) / len(xs) if xs else 0.0


def breakdown(seats, direction):
    """Mean per-seat MB/h of each component of the transport bytes."""
    r = [s["rates"] for s in seats]
    transport = mean(x.get(("transport", direction), 0) for x in r)
    kinds = collections.Counter()
    for x in r:
        for k, v in x.items():
            if k[0] == "frame_bytes" and k[1] == direction:
                kinds[k[2]] += v / len(r)
    datagrams = mean(x.get(("quic", direction, "udp_datagrams"), 0) for x in r)
    streams = mean(x.get(("quic", direction, "f_stream"), 0) for x in r)
    parts = {f"payload:{k}": v for k, v in kinds.items()}
    parts["quic:packet headers+AEAD"] = datagrams * PACKET_OVERHEAD
    parts["quic:STREAM frame headers"] = streams * STREAM_HEADER
    parts["quic:ACK/PING/flow-control/path frames, padding"] = (
        transport - sum(parts.values()))
    counts = {stat: mean(x.get(("quic", direction, stat), 0) for x in r)
              for stat in ("udp_datagrams", "f_stream", "f_acks", "f_path_acks", "f_ping",
                           "f_max_streams_uni", "f_path_challenge", "f_path_response",
                           "f_immediate_ack", "f_ack_frequency", "f_new_connection_id",
                           "f_path_new_connection_id", "f_observed_addr")}
    paths = collections.Counter()
    for x in r:
        for k, v in x.items():
            if k[0] == "path_bytes" and k[1] == direction:
                paths[k[2]] += v / len(r)
    return transport, parts, counts, dict(paths)


def dns_names(run):
    """Address to name, from the lab resolver's query log."""
    names = {}
    try:
        log = open(f"{run}/logs/dnsmasq.log", errors="replace").read()
    except OSError:
        return names
    for m in re.finditer(r"reply (\S+) is (\d+\.\d+\.\d+\.\d+)", log):
        names.setdefault(m.group(2), m.group(1))
    return names


SEAT_PORT_ROLES = {0: "p2p", 1: "api-0.35", 11: "api-1.x"}


def port_role(port):
    """The seat endpoint bound to a lab port, or `client` for any other port."""
    if 20000 <= port < 21000:
        return SEAT_PORT_ROLES.get((port - 20000) % 20, f"seat+{(port - 20000) % 20}")
    return "client"


def classify(proto, ip, rport, lport, names):
    """The traffic class of a lab host's packet, by its remote and local end."""
    local = port_role(lport) if proto == "udp" else None
    if ip == "10.77.0.1":
        if rport == 18443:
            return "bitcoind RPC"
        if rport == 53:
            return "DNS"
        return "lab: metrics scrape (not in prod)"
    if ip.startswith("10.77.1."):
        return f"peer direct UDP: {local} -> {port_role(rport)}"
    name = names.get(ip, "")
    if proto == "udp" and rport == 7842:
        return f"QAD UDP 7842 [{local}]"
    if rport == 53:
        return "DNS"
    if "relay" in name:
        return f"relay {proto}:{rport}" + (f" [{local}]" if local else "")
    if name.startswith("dns.iroh.link") or "pkarr" in name:
        return f"pkarr/discovery {proto}:{rport}"
    if proto == "udp":
        return f"UDP to public addresses (NAT path) [{local}]"
    if name:
        return f"HTTPS: {'.'.join(name.split('.')[-2:])}"
    return f"unknown {proto}:{rport}"


def dest_counters(text):
    """(direction, proto, ip, remote port, local port) -> [packets, bytes], plus totals."""
    out = {}
    if not text:
        return out
    for item in json.loads(text)["nftables"]:
        if "set" in item:
            d = item["set"]["name"]
            for e in item["set"].get("elem", []):
                proto, ip, rport, lport = e["elem"]["val"]["concat"]
                c = e["elem"]["counter"]
                out[d, proto, ip, rport, lport] = [c["packets"], c["bytes"]]
        elif "rule" in item and item["rule"].get("comment", "").endswith(" all"):
            for x in item["rule"]["expr"]:
                if "counter" in x:
                    out[item["rule"]["comment"].split()[0], "all", "", 0, 0] = [
                        x["counter"]["packets"], x["counter"]["bytes"]]
    return out


def destinations(run, first, last, hours):
    """Per-host MB/h and packets/h by traffic class, averaged over hosts."""
    names = dns_names(run)
    classes = collections.defaultdict(lambda: [0.0, 0.0])
    n = 0
    for a, b in zip(first["hosts"], last["hosts"]):
        da, db = dest_counters(a.get("dest")), dest_counters(b.get("dest"))
        if not db:
            continue
        n += 1
        for k, (pk, by) in db.items():
            pa, ba = da.get(k, [0, 0])
            d, proto, ip, rport, lport = k
            cls = "TOTAL" if proto == "all" else classify(proto, ip, rport, lport, names)
            classes[d, cls][0] += (pk - pa) / hours
            classes[d, cls][1] += (by - ba) / hours
    if not n:
        return None
    return {k: [v[0] / n, v[1] / n] for k, v in classes.items()}


def packet_sizes(hosts, seats_per_host):
    """Per-seat packets/h and bytes/h of direct-path P2P UDP by IP packet length.

    Counted by nftables on each lab host for UDP to or from P2P ports of
    other lab hosts, so relay-path traffic is not included. Lengths are IP
    total length: UDP payload + 28.
    """
    if not any(h["sizes"] for h in hosts):
        return None
    out = {}
    for d in ("tx", "rx"):
        buckets = sorted({k[1:] for h in hosts for k in h["sizes"] if k[0] == d})
        rows = []
        for lo, hi in buckets:
            pk = mean(h["sizes"].get((d, lo, hi), [0, 0])[0] for h in hosts) / seats_per_host
            by = mean(h["sizes"].get((d, lo, hi), [0, 0])[1] for h in hosts) / seats_per_host
            rows.append(dict(bucket=f"{lo}-{hi}", packets_h=pk, MBh=by / 1e6))
        total_pk = sum(r["packets_h"] for r in rows)
        total_by = sum(r["MBh"] for r in rows)
        for r in rows:
            r["packet_share"] = r["packets_h"] / total_pk if total_pk else 0
            r["byte_share"] = r["MBh"] / total_by if total_by else 0
        out[d] = dict(packets_h=total_pk, MBh=total_by,
                      ip_udp_header_MBh=total_pk * 28 / 1e6, buckets=rows)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("run")
    ap.add_argument("--warmup-min", type=float, default=20)
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()
    data = load(args.run, args.warmup_min)
    seats = data["seats"]
    run = json.load(open(f"{args.run}/run.json"))
    out = dict(label=run["label"], features=run["features"], hours=data["hours"],
               peers=run["peers"], federations=run["federations"], delays_ms=run["delays_ms"])
    per_seat = []
    for s in seats:
        x = s["rates"]
        per_seat.append(dict(f=s["federation"], p=s["peer"],
                             in_MBh=x.get(("transport", "incoming"), 0) / 1e6,
                             out_MBh=x.get(("transport", "outgoing"), 0) / 1e6,
                             msgs_in_h=x.get(("messages", "incoming"), 0),
                             sessions_h=x.get("sessions", 0), items_h=x.get("items", 0),
                             connects_h=x.get("connects", 0), rtt_ms=s["rtt_ms"]))
    out["per_seat"] = per_seat
    out["median"] = {k: statistics.median(p[k] for p in per_seat if p[k] is not None)
                     for k in ("in_MBh", "out_MBh", "msgs_in_h", "sessions_h", "items_h",
                               "connects_h", "rtt_ms")}
    out["hosts"] = [{k: v for k, v in h.items() if k != "sizes"} for h in data["hosts"]]
    out["packet_sizes"] = packet_sizes(data["hosts"], run["federations"])
    out["destinations_per_host"] = data["destinations"] and {
        f"{d} {c}": dict(packets_h=v[0], MBh=v[1] / 1e6) for (d, c), v in data["destinations"].items()}
    out["breakdown"] = {}
    for d in ("incoming", "outgoing"):
        transport, parts, counts, paths = breakdown(seats, d)
        out["breakdown"][d] = dict(transport_MBh=transport / 1e6,
                                   parts_MBh={k: v / 1e6 for k, v in sorted(parts.items(), key=lambda kv: -kv[1])},
                                   per_hour_counts=counts, path_MBh={k: v / 1e6 for k, v in paths.items()})
    if args.json:
        print(json.dumps(out, indent=1))
        return
    print(f"{out['label']} features={out['features'] or '-'} window={out['hours']:.2f} h "
          f"federations={out['federations']}x{out['peers']} delays={out['delays_ms']}")
    m = out["median"]
    print(f"median per seat: in {m['in_MBh']:.1f} MB/h, out {m['out_MBh']:.1f} MB/h, "
          f"msgs in {m['msgs_in_h']:.0f}/h, sessions {m['sessions_h']:.2f}/h, items {m['items_h']:.0f}/h, "
          f"connects {m['connects_h']:.2f}/h, rtt {m['rtt_ms']:.0f} ms")
    for d, b in out["breakdown"].items():
        print(f"\n{d}: {b['transport_MBh']:.2f} MB/h per seat (mean); paths {b['path_MBh']}")
        for k, v in b["parts_MBh"].items():
            print(f"  {k:55s} {v:8.2f} MB/h {100 * v / b['transport_MBh']:5.1f}%")
        print("  counts/h:", {k: round(v) for k, v in b["per_hour_counts"].items()})
    if out["packet_sizes"]:
        for d, s in out["packet_sizes"].items():
            print(f"\ndirect-path P2P UDP {d} per seat: {s['packets_h']:.0f} packets/h, "
                  f"{s['MBh']:.2f} MB/h at IP level ({s['ip_udp_header_MBh']:.2f} MB/h IP+UDP headers)")
            for r in s["buckets"]:
                print(f"  IP length {r['bucket']:>11s}: {r['packets_h']:9.0f}/h {100 * r['packet_share']:5.1f}% "
                      f"of packets, {r['MBh']:6.2f} MB/h {100 * r['byte_share']:5.1f}% of bytes")
    if out["destinations_per_host"]:
        print(f"\nper host netns by destination (IP bytes; {out['federations']} seat(s) per host):")
        for d in ("out", "in"):
            rows = sorted(((k, v) for k, v in out["destinations_per_host"].items() if k.startswith(d + " ")),
                          key=lambda kv: -kv[1]["MBh"])
            for k, v in rows:
                print(f"  {k:60s} {v['MBh']:9.3f} MB/h {v['packets_h']:9.0f} pkt/h")
    print("\nhost netns totals (all traffic, MB/h):",
          [(h["host"], round(h["rx_MBh"], 1), round(h["tx_MBh"], 1)) for h in out["hosts"]])


if __name__ == "__main__":
    main()
