#!/usr/bin/env python3
"""Starts a Nostr relay, MGs that advertise on it and the devmon dashboard, and
keeps them running until Ctrl-C. A development tool.

Usage: crates/devmon/run_env.py   (in the dev shell)

The relay is leased from defe, the test harness of this repository: the script
starts itself again under `defe exec defe-cli --request-relay`, which sets
DEV_DEFE_NOSTR_RELAY_URL. No bitcoind is needed: an MG advertises without one, and
starts its fedimintd only when a seat forms.

Env:
  MG_COUNT   number of MGs (default 3)
  DASH_PORT  port of the dashboard (default 7777)
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

BINARIES = ("defe", "defe-cli", "fleet-manager", "fman-cli", "devmon", "manifold-test-issuer")
BUILD = "cargo build -p defe -p defe-client -p mg -p mg-cli -p devmon --bins"
# The public test secret 3: what the development profile has by default, and not
# the key of the development issuer.
SETUP_PAYMENT_PUBLISHER = "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9"


def number(name: str, default: int) -> int:
    value = os.environ.get(name) or str(default)
    if not value.isdecimal():
        sys.exit(f"error: {name} is not a number: {value}")
    return int(value)


def output(program: str | Path, *args: str) -> str:
    """What a program that has to succeed prints."""
    result = subprocess.run([str(program), *args], check=False, stdout=subprocess.PIPE, text=True)
    if result.returncode != 0:
        sys.exit(f"error: {Path(program).name} failed with status {result.returncode}: {' '.join(args)}")
    return result.stdout


def binaries() -> Path:
    """The folder where cargo builds. Only cargo knows it: a dev shell may set
    CARGO_BUILD_TARGET_DIR, which CARGO_TARGET_DIR overrides."""
    manifest = Path(__file__).resolve().parent / "Cargo.toml"
    metadata = ("metadata", "--locked", "--format-version", "1", "--no-deps", "--manifest-path", str(manifest))
    folder = Path(json.loads(output("cargo", *metadata))["target_directory"], "debug")
    missing = [name for name in BINARIES if not os.access(folder / name, os.X_OK)]
    if missing:
        sys.exit(f"error: {', '.join(missing)} missing in {folder}, run: {BUILD}")
    return folder


def start_mg(bin_dir: Path, index: int, relay: str, data_dir: Path) -> subprocess.Popen[bytes]:
    data_dir.mkdir()
    command = [str(bin_dir / "fleet-manager"), "serve", "--data-dir", str(data_dir)]
    command += ["--manifold-environment", "development", "--bitcoind-url", "http://127.0.0.1:18443"]
    command += ["--bitcoind-username", "devmon", "--bitcoind-password", "devmon"]
    # An MG takes the ports of its seats from here on, 4 for each, so MGs on one
    # host must not share a range.
    command += ["--first-port-base", str(30000 + (index - 1) * 4000)]
    relays = {"MANIFOLD_DEV_NOSTR_RELAYS": relay, "MANIFOLD_DEV_SETUP_PAYMENT_PUBLISHER": SETUP_PAYMENT_PUBLISHER}
    with (data_dir / "mg.log").open("wb") as log:
        return subprocess.Popen(command, env={**os.environ, **relays}, stdout=log, stderr=subprocess.STDOUT)


def onboard(bin_dir: Path, index: int, relay: str, data_dir: Path, mg: subprocess.Popen[bytes]) -> None:
    """Takes the MG through the steps that an operator does in the dashboard."""
    log = data_dir / "mg.log"
    fman = (str(bin_dir / "fman-cli"), "--data-dir", str(data_dir))
    new = [*fman, "onboard", "new", "--if-needed"]
    for _ in range(200):
        if mg.poll() is not None:
            sys.exit(f"error: mg{index} exited before onboarding:\n{log.read_text(errors='replace')[-2000:]}")
        if subprocess.run(new, check=False, capture_output=True).returncode == 0:
            break
        time.sleep(0.05)
    else:
        sys.exit(f"error: mg{index} did not accept onboarding:\n{log.read_text(errors='replace')[-2000:]}")

    pubkey = json.loads(output(*fman, "onboarding"))["service_nostr_pubkey"]
    issuer = (bin_dir / "manifold-test-issuer", "--environment", "development", "--relay", relay)
    request = json.dumps({"subject_pubkey": pubkey})
    output(*issuer, "--authorization-request", request, "--publish-mg-authorization")
    output(*fman, "refresh-holder-authorizations")
    output(*fman, "onboard", "offer", "--max-seats", str(index + 1), "--monthly-data", "unlimited")


def run(
    bin_dir: Path, relay: str, mg_count: int, port: int, run_dir: Path, running: list[subprocess.Popen[bytes]]
) -> None:
    print(f"run dir:   {run_dir}\nrelay:     {relay} (defe lease)", flush=True)
    for index in range(1, mg_count + 1):
        data_dir = run_dir / f"mg{index}"
        mg = start_mg(bin_dir, index, relay, data_dir)
        running.append(mg)
        onboard(bin_dir, index, relay, data_dir, mg)
        print(f"mg{index}      capacity={index + 1}  log: {data_dir / 'mg.log'}", flush=True)
    running.append(subprocess.Popen([str(bin_dir / "devmon"), "--relay", relay, "--port", str(port)]))
    print(f"\ndashboard  http://127.0.0.1:{port}", flush=True)
    print("MGs publish on startup and republish hourly. Ctrl-C to stop.", flush=True)
    for process in running:
        process.wait()


def stop(running: list[subprocess.Popen[bytes]]) -> None:
    # A second Ctrl-C must not leave an MG behind.
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    print("\nshutting down…", flush=True)
    for process in running:
        process.terminate()
    for process in running:
        process.wait()


def main() -> None:
    mg_count, port = number("MG_COUNT", 3), number("DASH_PORT", 7777)
    bin_dir = binaries()
    relay = os.environ.get("DEV_DEFE_NOSTR_RELAY_URL")
    if not relay:
        # defe finds nostr-rs-relay on PATH. defe-cli holds the lease until we exit.
        defe = [str(bin_dir / "defe"), "--binary-path", str(bin_dir), "exec", str(bin_dir / "defe-cli")]
        os.execv(defe[0], [*defe, "--request-relay=shared", "--", str(Path(__file__).resolve())])

    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    running: list[subprocess.Popen[bytes]] = []
    # Below /tmp, because the path of a socket in it must be short.
    with tempfile.TemporaryDirectory(prefix="devmon-env.", dir="/tmp") as run_dir:
        try:
            run(bin_dir, relay, mg_count, port, Path(run_dir), running)
        except KeyboardInterrupt:
            pass
        finally:
            stop(running)


if __name__ == "__main__":
    main()
