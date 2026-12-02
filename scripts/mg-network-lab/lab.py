#!/usr/bin/env python3
"""Run a local Fedimint guardian lab and record its P2P traffic.

LAB ONLY. Runs `--federations` federations of `--peers` real bundled
`fedimintd` seats (built by `build.py`) on `--peers` emulated hosts. Host `h`
runs peer `h` of every federation, so host 0 is one MG-like host with one seat
per federation. Each host is a network namespace behind one bridge, with a
fixed egress delay so peer round trips look like production's. The bridge
namespace also runs a regtest bitcoind (one block per `--block-interval`).

`--net internet` (the default) matches production: `slirp4netns` gives the
bridge an uplink, so seats use the public n0 and Fedimint relays, n0 discovery and the
real stability-pool price sources, as production seats do. `--net isolated`
keeps everything local (a local relay and pkarr server, the mock price
oracle), but iroh 1.x then finds no usable relay over plain HTTP, so P2P
connections have no relay path. Either way it needs no root.

Every `--scrape` seconds it stores each seat's Prometheus text and each host's
interface counters under `--out`. `analyze.py` turns that into tables.

    scripts/mg-network-lab/lab.py --binary <fleet-manager> --label 0.1.21 \
        --features '{"aleph_idle_round_delay_ms":900}' --out /tmp/lab-0.1.21
"""

import argparse
import ctypes
import json
import os
import shutil
import signal
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent

BRIDGE_IP = "10.77.0.1"
RPC_USER, RPC_PASS = "lab", "lab"
API_AUTH = "lab-api-auth"
# One-way egress delay of each host in ms. Pair round trips are the sums,
# median about 260 ms, as production's median guardian RTT (240-290 ms).
DEFAULT_DELAYS = "40,60,80,100,120,140,160,180,200,220"
SEAT_PORT_BASE = 20000
SEAT_PORT_STRIDE = 20


# IP packet length buckets (bytes) for the direct-path P2P size histogram.
SIZE_BUCKETS = [(0, 79), (80, 127), (128, 191), (192, 255), (256, 511), (512, 1023),
                (1024, 1279), (1280, 1399), (1400, 65535)]

def size_counters_nft(p2p_ports):
    """nft rules counting the host's P2P UDP packets by IP length bucket."""
    ports = ", ".join(str(p) for p in p2p_ports)
    lines = ["add table ip sizes",
             "add chain ip sizes o { type filter hook output priority 0 ; }",
             "add chain ip sizes i { type filter hook input priority 0 ; }"]
    for lo, hi in SIZE_BUCKETS:
        lines.append(f"add rule ip sizes o udp sport {{ {ports} }} ip daddr 10.77.0.0/16 meta length {lo}-{hi} counter comment \"tx {lo}-{hi}\"")
        lines.append(f"add rule ip sizes i udp dport {{ {ports} }} ip saddr 10.77.0.0/16 meta length {lo}-{hi} counter comment \"rx {lo}-{hi}\"")
    return "\n".join(lines) + "\n"


# Every packet a lab host sends or receives, by protocol, remote address and
# port, and local port, so that the parts sum to the host's total.
DEST_NFT = """
add table ip dest
add set ip dest out { type inet_proto . ipv4_addr . inet_service . inet_service ; flags dynamic ; counter ; size 262143 ; }
add set ip dest in { type inet_proto . ipv4_addr . inet_service . inet_service ; flags dynamic ; counter ; size 262143 ; }
add chain ip dest o { type filter hook output priority 0 ; }
add chain ip dest i { type filter hook input priority 0 ; }
add rule ip dest o oifname lo accept
add rule ip dest i iifname lo accept
add rule ip dest o counter comment "out all"
add rule ip dest i counter comment "in all"
add rule ip dest o meta l4proto { tcp, udp } add @out { meta l4proto . ip daddr . th dport . th sport }
add rule ip dest i meta l4proto { tcp, udp } add @in { meta l4proto . ip saddr . th sport . th dport }
"""


def die_with_parent():
    """SIGKILL this child when the lab process dies, however it dies."""
    ctypes.CDLL(None, use_errno=True).prctl(1, signal.SIGKILL)  # PR_SET_PDEATHSIG


def sh(cmd, **kw):
    return subprocess.run(cmd, shell=True, check=True, **kw)


def host_ip(h):
    return f"10.77.1.{h + 1}"


class Lab:
    def __init__(self, args):
        self.args = args
        self.out = Path(args.out).resolve()
        self.procs = []
        self.holders = []

    def spawn(self, argv, log, env=None, netns_pid=None, argv0=None):
        if argv0:
            # `exec -a` sets argv[0], which selects the bundled program.
            argv = ["bash", "-c", 'exec -a "$0" "$@"', argv0] + argv
        if netns_pid is not None:
            argv = ["nsenter", f"--net=/proc/{netns_pid}/ns/net", "--"] + argv
        f = open(self.out / "logs" / log, "ab")
        p = subprocess.Popen(argv, stdout=f, stderr=subprocess.STDOUT, env=env,
                             start_new_session=True, preexec_fn=die_with_parent)
        self.procs.append(p)
        return p

    def setup_network(self, hosts, delays):
        sh("ip link set lo up")
        sh(f"ip link add br0 type bridge && ip addr add {BRIDGE_IP}/16 dev br0 && ip link set br0 up")
        if self.args.net == "internet":
            uplink = subprocess.check_output(
                "ip -o route show default | awk '{print $5}'", shell=True, text=True).split()[0]
            sh("sysctl -qw net.ipv4.ip_forward=1")
            sh("nft add table ip lab")
            sh("nft 'add chain ip lab post { type nat hook postrouting priority 100; }'")
            sh(f"nft add rule ip lab post ip saddr 10.77.0.0/16 oifname {uplink} masquerade")
            # A caching resolver on the bridge, as a host's own resolver would
            # be: without it every seat's discovery lookups cross the
            # single-threaded slirp4netns, which drops them under load, and the
            # retries snowball into thousands of queries a second.
            (self.out / "resolv.conf").write_text(f"nameserver {BRIDGE_IP}\n")
            self.spawn([self.args.dnsmasq, "--no-daemon", "--user=root", "--group=root",
                        f"--listen-address={BRIDGE_IP}", "--bind-interfaces", "--no-resolv",
                        "--no-hosts", "--server=1.1.1.1", "--server=8.8.8.8",
                        "--cache-size=10000", "--log-queries=extra"], "dnsmasq.log")
            time.sleep(1)
        for h in range(hosts):
            holder = subprocess.Popen(["unshare", "-n", "sleep", "infinity"], start_new_session=True,
                                      preexec_fn=die_with_parent)
            self.holders.append(holder)
            time.sleep(0.2)
            pid = holder.pid
            # `unshare` execs sleep, so the holder pid is the namespace's.
            sh(f"ip link add v{h} type veth peer name e{h}")
            sh(f"ip link set e{h} netns {pid}")
            sh(f"ip link set v{h} master br0 up")
            ns = f"nsenter --net=/proc/{pid}/ns/net --"
            sh(f"{ns} ip link set lo up")
            sh(f"{ns} ip link set e{h} name eth0")
            sh(f"{ns} ip addr add {host_ip(h)}/16 dev eth0")
            sh(f"{ns} ip link set eth0 up")
            sh(f"{ns} ip route add default via {BRIDGE_IP}")
            if delays[h]:
                sh(f"{ns} tc qdisc add dev eth0 root netem delay {delays[h]}ms limit 100000")
            rules = self.out / f"sizes-{h}.nft"
            rules.write_text(size_counters_nft(
                [SEAT_PORT_BASE + SEAT_PORT_STRIDE * f for f in range(self.args.federations)]))
            sh(f"{ns} nft -f {rules}")
            (self.out / "dest.nft").write_text(DEST_NFT)
            sh(f"{ns} nft -f {self.out / 'dest.nft'}")

    def check_uplink(self):
        """Fail early unless host 0 reaches the n0 pkarr relay by name."""
        ns = f"nsenter --net=/proc/{self.holders[0].pid}/ns/net --"
        probe = (f"{ns} {sys.executable} {HERE / 'dnsprobe.py'} {BRIDGE_IP} && "
                 f"{ns} curl -sS -m 20 -o /dev/null -w %{{http_code}} https://dns.iroh.link/")
        for _ in range(5):
            result = subprocess.run(probe, shell=True, capture_output=True, text=True)
            print("uplink check:", result.stdout, result.stderr, flush=True)
            if result.returncode == 0:
                break
        if result.returncode != 0:
            subprocess.run(f"ip -br addr; ip route; nft list ruleset; sysctl net.ipv4.ip_forward; "
                           f"{ns} ip route; {ns} tc qdisc; {ns} ping -c1 -W2 1.1.1.1; "
                           f"{ns} curl -sS -m 10 -o /dev/null -w %{{http_code}} https://1.1.1.1/",
                           shell=True)
            raise SystemExit("host 0 cannot reach the internet")

    def start_services(self):
        svc = self.out / "svc"
        (svc / "bitcoind").mkdir(parents=True, exist_ok=True)
        self.spawn(["bitcoind", "-regtest", f"-datadir={svc / 'bitcoind'}", "-server",
                    f"-rpcbind={BRIDGE_IP}", "-rpcallowip=10.77.0.0/16", "-listen=0",
                    f"-rpcuser={RPC_USER}", f"-rpcpassword={RPC_PASS}", "-fallbackfee=0.0002",
                    "-txindex=1"], "bitcoind.log")
        if self.args.net == "internet":
            self.wait_bitcoind()
            return
        relay_cfg = svc / "relay.toml"
        relay_cfg.write_text(f'http_bind_addr = "{BRIDGE_IP}:3340"\nenable_quic_addr_discovery = false\n'
                             f'metrics_bind_addr = "{BRIDGE_IP}:9090"\n')
        self.spawn([self.args.iroh_relay, "--dev", "-c", str(relay_cfg)], "relay.log")
        dns_cfg = svc / "dns.toml"
        dns_cfg.write_text(
            'pkarr_put_rate_limit = "disabled"\n'
            f'[http]\nport = 8080\nbind_addr = "{BRIDGE_IP}"\n'
            f'[dns]\nport = 5300\nbind_addr = "{BRIDGE_IP}"\n'
            'default_soa = "dns1.lab hostmaster.lab 0 10800 3600 604800 3600"\n'
            'default_ttl = 30\norigins = ["lab.", "."]\n'
            f'rr_a = "{BRIDGE_IP}"\nrr_ns = "ns1.lab."\n'
            '[mainline]\nenabled = false\n')
        self.spawn([self.args.iroh_dns_server, "-c", str(dns_cfg)], "dns.log",
                   env={**os.environ, "IROH_DNS_DATA_DIR": str(svc / "dns-data")})
        self.wait_bitcoind()

    def wait_bitcoind(self):
        for _ in range(60):
            if self.cli("getblockchaininfo", check=False, capture_output=True).returncode == 0:
                break
            time.sleep(1)
        self.cli("createwallet lab", check=False, capture_output=True)
        self.addr = self.cli("getnewaddress", capture_output=True, text=True).stdout.strip()
        self.cli(f"generatetoaddress 101 {self.addr}", capture_output=True)

    def cli(self, args, check=True, **kw):
        return subprocess.run(
            f"bitcoin-cli -regtest -rpcconnect={BRIDGE_IP} -rpcuser={RPC_USER} "
            f"-rpcpassword={RPC_PASS} {args}", shell=True, check=check, **kw)

    def gen(self):
        cfg = self.out / "cfg"
        if not (cfg / "manifest.json").exists():
            subprocess.run(["bash", "-c", 'exec -a mg-net-lab "$0" "$@"', self.args.binary,
                            "gen", "--out", str(cfg), "--federations", str(self.args.federations),
                            "--peers", str(self.args.peers), "--code-version", self.args.code_version],
                           check=True)
        seats = json.loads((cfg / "manifest.json").read_text())["seats"]
        if self.args.round_delay_ms is not None:
            # A guardian's own setting: the minimum delay between its units.
            for seat in seats:
                local = Path(seat["data_dir"]) / "local.json"
                config = json.loads(local.read_text())
                config["broadcast_round_delay_ms"] = self.args.round_delay_ms
                local.write_text(json.dumps(config))
        return seats

    def start_seats(self, seats):
        self.seats = []
        for seat in seats:
            f, p = seat["federation"], seat["peer"]
            base = SEAT_PORT_BASE + SEAT_PORT_STRIDE * f
            ip = host_ip(p)
            env = {
                # MG's child contract (crates/mg/core/src/seat_process.rs).
                "FM_PASSWORD_API": API_AUTH,
                "FM_PASSWORD_UI": API_AUTH,
                "FM_BITCOIND_URL": f"http://{BRIDGE_IP}:18443",
                "FM_BITCOIND_USERNAME": RPC_USER,
                "FM_BITCOIND_PASSWORD": RPC_PASS,
                # MG's default `--iroh-dns`.
                "FM_IROH_DNS": "https://dns.iroh.link/pkarr",
                "RUST_LOG": os.environ.get("LAB_RUST_LOG", "info"),
                "PATH": os.environ["PATH"],
            }
            if self.args.net == "isolated":
                env.update({
                    "FM_IROH_DNS": f"http://{BRIDGE_IP}:8080/pkarr",
                    "FM_IROH_RELAY": f"http://{BRIDGE_IP}:3340",
                    "FM_IROH_N0_DISCOVERY_ENABLE": "false",
                    # The stability pool's deterministic oracle.
                    "MG_E2E_LOCAL_IROH": "1",
                })
            if self.args.features:
                env["FM_FEATURES"] = self.args.features
            for item in self.args.seat_env:
                key, value = item.split("=", 1)
                env[key] = value
            argv = [self.args.binary, "--data-dir", seat["data_dir"], "--bitcoin-network", "regtest",
                    "--bind-p2p", f"0.0.0.0:{base}", "--bind-api", f"0.0.0.0:{base + 1}",
                    "--bind-ui", f"127.0.0.1:{base + 2}", "--bind-metrics", f"{ip}:{base + 3}",
                    "--enable-iroh=true"]
            if self.args.net == "internet":
                # A private mount namespace points the seat at pasta's DNS forwarder.
                argv = ["unshare", "-m", "--propagation", "private", "bash", "-c",
                        f'mount --bind {self.out / "resolv.conf"} /etc/resolv.conf && exec -a "$0" "$@"',
                        "fedimintd"] + argv
                self.spawn(argv, f"seat-f{f}-p{p}.log", env=env, netns_pid=self.holders[p].pid)
            else:
                self.spawn(argv, f"seat-f{f}-p{p}.log", env=env, netns_pid=self.holders[p].pid,
                           argv0="fedimintd")
            self.seats.append(dict(federation=f, peer=p, host=p, metrics=f"http://{ip}:{base + 3}/metrics"))

    def scrape(self, path):
        now = time.time()
        rec = {"t": now, "seats": [], "hosts": []}
        for seat in self.seats:
            try:
                text = urllib.request.urlopen(seat["metrics"], timeout=10).read().decode()
            except Exception as e:  # noqa: BLE001
                text = None
            rec["seats"].append({**seat, "metrics": text})
        for h, holder in enumerate(self.holders):
            try:
                sizes = subprocess.run(
                    ["nsenter", f"--net=/proc/{holder.pid}/ns/net", "--", "nft", "list", "table", "ip", "sizes"],
                    capture_output=True, text=True).stdout
                dest = subprocess.run(
                    ["nsenter", f"--net=/proc/{holder.pid}/ns/net", "--", "nft", "-j", "list", "table", "ip", "dest"],
                    capture_output=True, text=True).stdout
                rec["hosts"].append({"host": h, "dev": Path(f"/proc/{holder.pid}/net/dev").read_text(),
                                     "sizes": sizes, "dest": dest})
            except OSError:
                pass
        with open(path, "a") as f:
            f.write(json.dumps(rec) + "\n")

    def stop(self, *_):
        for p in self.procs + self.holders:
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        time.sleep(3)
        for p in self.procs + self.holders:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

    def run(self):
        a = self.args
        (self.out / "logs").mkdir(parents=True, exist_ok=True)
        delays = [int(x) for x in a.delays.split(",")][: a.peers]
        assert len(delays) == a.peers, "need one delay per host"
        (self.out / "run.json").write_text(json.dumps({**vars(a), "delays_ms": delays,
                                                       "started": time.time()}, indent=1))
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
        try:
            self.setup_network(a.peers, delays)
            if a.net == "internet":
                self.check_uplink()
            self.start_services()
            self.start_seats(self.gen())
            end = time.time() + a.minutes * 60
            next_block = time.time() + a.block_interval
            while time.time() < end:
                self.scrape(self.out / "scrape.jsonl")
                if time.time() >= next_block:
                    self.cli(f"generatetoaddress 1 {self.addr}", capture_output=True)
                    next_block += a.block_interval
                time.sleep(a.scrape)
            self.scrape(self.out / "scrape.jsonl")
        finally:
            self.stop()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", required=True)
    ap.add_argument("--label", required=True)
    ap.add_argument("--code-version", required=True, help="e.g. 0.13.1+fedi")
    ap.add_argument("--features", default="", help="FM_FEATURES JSON, as MG sends it")
    ap.add_argument("--seat-env", action="append", default=[],
                    help="extra KEY=VALUE for every seat, such as LAB_ACK_FREQ=10:200")
    ap.add_argument("--round-delay-ms", type=int,
                    help="override every guardian's broadcast_round_delay_ms (default 50)")
    ap.add_argument("--federations", type=int, default=1)
    ap.add_argument("--peers", type=int, default=10)
    ap.add_argument("--delays", default=DEFAULT_DELAYS)
    ap.add_argument("--minutes", type=float, default=150)
    ap.add_argument("--scrape", type=float, default=60)
    ap.add_argument("--block-interval", type=float, default=600)
    ap.add_argument("--net", choices=["internet", "isolated"], default="internet")
    ap.add_argument("--slirp4netns", default="slirp4netns")
    ap.add_argument("--dnsmasq", default="dnsmasq")
    ap.add_argument("--iroh-relay", default="iroh-relay")
    ap.add_argument("--iroh-dns-server", default="iroh-dns-server")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    for name in ("binary", "iroh_relay", "iroh_dns_server", "slirp4netns", "dnsmasq"):
        setattr(args, name, shutil.which(getattr(args, name)) or getattr(args, name))
    if os.environ.get("MG_NETWORK_LAB_NS") != "1":
        # Re-enter as root of a fresh user and network namespace.
        inner = ["unshare", "-Urn", "--kill-child", "--", "env", "MG_NETWORK_LAB_NS=1",
                 sys.executable, *sys.argv]
        if args.net == "isolated":
            os.execvp(inner[0], inner)
        # unshare(2) moves the unshare process itself into the new namespaces,
        # so slirp4netns attaches to its pid.
        lab = subprocess.Popen(inner)
        time.sleep(1)
        slirp = subprocess.Popen([args.slirp4netns, "--configure", "--mtu=65520",
                                  "--disable-host-loopback", str(lab.pid), "tap0"],
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        signal.signal(signal.SIGTERM, lambda *_: lab.terminate())
        try:
            sys.exit(lab.wait())
        finally:
            slirp.terminate()
    if args.net == "internet":
        for _ in range(100):
            if subprocess.run("ip -br addr show tap0 | grep -q 10.0.2", shell=True).returncode == 0:
                break
            time.sleep(0.1)
    Lab(args).run()


if __name__ == "__main__":
    main()
