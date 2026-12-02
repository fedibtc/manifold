#!/usr/bin/env python3
"""Measure the network bytes of one idle seat iroh endpoint.

LAB ONLY. Runs `mg-net-lab idle-endpoint --stack <stack>` (see net_lab.rs) in
its own user, network and mount namespace with a slirp4netns uplink, so the
namespace's interface counters hold only that endpoint's traffic: relay
connection and keep-alives, net reports and QUIC address discovery, and
discovery publishing. `--stack none` measures the empty namespace.

    scripts/mg-network-lab/idle_endpoint.py --binary <fleet-manager> --stack v1 \
        --minutes 60 --slirp4netns <path> > v1.jsonl
"""

import argparse
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ap = argparse.ArgumentParser()
ap.add_argument("--binary", required=True)
ap.add_argument("--stack", required=True, choices=["none", "v035", "v1"])
ap.add_argument("--minutes", type=int, default=60)
ap.add_argument("--slirp4netns", default="slirp4netns")
args = ap.parse_args()

resolv = Path(tempfile.mkdtemp()) / "resolv.conf"
resolv.write_text("nameserver 1.1.1.1\nnameserver 8.8.8.8\n")
# Count bytes per remote address and port, so the total splits by destination
# (relays, DNS, pkarr). Dumped to stderr at the end.
NFT = """
add table ip idle
add set ip idle out { type inet_proto . ipv4_addr . inet_service ; flags dynamic ; counter ; size 65535 ; }
add set ip idle in { type inet_proto . ipv4_addr . inet_service ; flags dynamic ; counter ; size 65535 ; }
add chain ip idle o { type filter hook output priority 0 ; }
add chain ip idle i { type filter hook input priority 0 ; }
add rule ip idle o meta l4proto { tcp, udp } add @out { meta l4proto . ip daddr . th dport }
add rule ip idle i meta l4proto { tcp, udp } add @in { meta l4proto . ip saddr . th sport }
"""
nft_file = resolv.with_name("idle.nft")
nft_file.write_text(NFT)
inner = (
    "while ! ip -br addr show tap0 2>/dev/null | grep -q 10.0.2; do sleep 0.1; done; "
    f"nft -f {nft_file} && mount --bind {resolv} /etc/resolv.conf && "
    f"(exec -a mg-net-lab {args.binary} idle-endpoint --stack {args.stack} --minutes {args.minutes}); "
    "nft list set ip idle out >&2; nft list set ip idle in >&2"
)
proc = subprocess.Popen(["unshare", "-Urnm", "--propagation", "private", "--kill-child", "--",
                         "bash", "-c", inner])
time.sleep(1)
slirp = subprocess.Popen([shutil.which(args.slirp4netns) or args.slirp4netns, "--configure",
                          "--mtu=65520", "--disable-host-loopback", str(proc.pid), "tap0"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
try:
    sys.exit(proc.wait())
finally:
    slirp.terminate()
