#!/usr/bin/env python3
"""Release QA for a published Manifold Guardian image.

Usage, from a checkout of the release commit:
  pin=$(nix-instantiate --eval --raw -E '(import ./npins).nixpkgs')
  nix-shell --pure -I "nixpkgs=$pin" --run 'unset NIX_SSL_CERT_FILE; TMPDIR=/tmp scripts/test-mg-release.py NEW_SHA PREVIOUS_SHA'

Replace NEW_SHA and PREVIOUS_SHA with full commit hashes of published
ghcr.io/fedibtc/manifold-fman images; fleet-manager
and fman-cli are copied out of them through the registry API (no Docker
needed). fa-cli is not in the image and is built from this checkout.

1. Staging formations (real Iroh relays, no funds): `--rounds` federations of
   `--guardians` fresh MGs from the new image form one after another with
   fa-cli against the staging Manifold environment; each is torn down before
   the next starts (see docs/mg-release-checks.md for why not in parallel). A round passes when it forms
   within `--formation-timeout` with no DKG restart and no Iroh idle timeout
   in any MG log.
2. Local regtest (defe bitcoind, local Iroh, coins mined locally), the
   `release_upgrade_mixed_restart_and_payments_under_defe` E2E test:
   upgrade, partial-upgrade, mixed and restart, each with payments, one
   federation at a time.

Prints one summary table and exits non-zero unless every row passed.
"""
import argparse, concurrent.futures as cf, itertools, json, os, re, shutil, signal, subprocess
import sys, tarfile, tempfile, threading, time, urllib.request
from pathlib import Path

IMAGE_REPO = "fedibtc/manifold-fman"
ROOT = Path(__file__).resolve().parent.parent
REGTEST_TEST = "release_qualification::release_upgrade_mixed_restart_and_payments_under_defe"
REGTEST_ROWS = ("upgrade", "restart", "partial-upgrade", "mixed")
# Staging MGs take a 100-port block each below the ephemeral port range.
STAGING_PORT_BASE = 25000
PORTS = itertools.count(0)
LOCK = threading.Lock()
LIVE = set()
# Any secp256k1 point works: the FA account only receives a fee share.
FA_ACCOUNT = {"acc_type": "BtcDepositor", "threshold": 1,
              "pub_keys": ["0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"]}


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, file=sys.stderr, flush=True)


def run(cmd, timeout=120, **kw):
    p = subprocess.run([str(c) for c in cmd], capture_output=True, text=True, timeout=timeout, **kw)
    if p.returncode:
        raise RuntimeError(f"{Path(str(cmd[0])).name} {' '.join(map(str, cmd[1:4]))}: {(p.stderr or p.stdout)[-600:]}")
    return p.stdout


def retry(f, timeout, every=1.0):
    end = time.time() + timeout
    while True:
        try:
            return f()
        except Exception:
            if time.time() > end:
                raise
            time.sleep(every)


def extract_image(commit, out):
    """Copy fleet-manager and fman-cli out of the amd64 image."""
    out.mkdir(parents=True)
    token_url = f"https://ghcr.io/token?scope=repository:{IMAGE_REPO}:pull"
    tok = retry(lambda: json.load(urllib.request.urlopen(token_url, timeout=60))["token"], 300, 10)
    accept = ",".join("application/vnd." + t for t in (
        "docker.distribution.manifest.list.v2+json", "oci.image.index.v1+json",
        "docker.distribution.manifest.v2+json", "oci.image.manifest.v1+json"))

    def get(path, accept=None):
        headers = {"Authorization": f"Bearer {tok}"} | ({"Accept": accept} if accept else {})
        url = f"https://ghcr.io/v2/{IMAGE_REPO}/{path}"
        return urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=600)

    manifest = retry(lambda: json.load(get(f"manifests/{commit}", accept)), 300, 10)
    if "manifests" in manifest:
        digest = next(m["digest"] for m in manifest["manifests"] if m["platform"]["architecture"] == "amd64")
        manifest = json.load(get(f"manifests/{digest}", accept))
    names = ("fleet-manager", "fman-cli")
    links, files = {}, {}
    for layer in manifest["layers"]:
        with tarfile.open(fileobj=get(f"blobs/{layer['digest']}"), mode="r|*") as t:
            for m in t:
                path = m.name.lstrip("./")
                for n in names:
                    if path == f"bin/{n}" and m.issym():
                        links[n] = m.linkname.lstrip("/")
                    elif m.isfile() and path.startswith("nix/store/") and path.endswith(f"/bin/{n}"):
                        files[path] = t.extractfile(m).read()
    for n in names:
        (out / n).write_bytes(files[links[n]])
        (out / n).chmod(0o755)
    run([out / "fleet-manager", "--help"])  # fails early if this host cannot run it
    log(f"image {commit[:12]}: {links['fleet-manager'].split('/')[2]}")
    return out


class MG:
    def __init__(self, root, name, bins):
        self.dir, self.log, self.bins, self.proc = root / name, root / f"{name}.log", bins, None
        self.dir.mkdir(mode=0o700, parents=True)
        with LOCK:
            self.port_base = STAGING_PORT_BASE + next(PORTS) * 100

    def fman(self, *a):
        out = run([self.bins / "fman-cli", "--data-dir", self.dir, *a])
        return json.loads(out[out.index("{"):])

    def start(self):
        with open(self.log, "ab") as f:
            self.proc = subprocess.Popen(
                [self.bins / "fleet-manager", "serve", "--data-dir", self.dir, "--manifold-environment", "staging",
                 "--first-port-base", str(self.port_base)],
                stdout=f, stderr=subprocess.STDOUT, start_new_session=True,
                env=os.environ | {"RUST_LOG": "info", "NO_COLOR": "1"})
        with LOCK:
            LIVE.add(self.proc)

    def stop(self):
        try:
            os.killpg(self.proc.pid, signal.SIGTERM)
            self.proc.wait(60)
        except (subprocess.TimeoutExpired, ProcessLookupError):
            pass
        try:  # fedimintd children that outlive fleet-manager
            os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.proc.wait()
        with LOCK:
            LIVE.discard(self.proc)

    def onboard(self):
        retry(lambda: self.fman("onboard", "new", "--if-needed"), 120, 0.5)

        def complete():
            stage = self.fman("onboarding")["stage"]
            if stage == "holder_authorization":
                self.fman("onboard", "skip-holder-authorization")
            elif stage == "initial_offer":
                self.fman("onboard", "offer", "--max-seats", "2", "--price-msats", "0",
                          "--monthly-data", "unlimited")
            if stage != "complete":
                raise RuntimeError(f"onboarding stage {stage}")
        retry(complete, 300)
        return retry(lambda: self.fman("guardian-codes", "create", "--label", self.dir.name), 120)["status"]["uri"]


def staging_formation(args, bins, fa_cli, root):
    root.mkdir(parents=True)
    mgs = [MG(root, f"mg-{i}", bins) for i in range(args.guardians)]
    row = {"formed": False}
    try:
        for m in mgs:
            m.start()
        with cf.ThreadPoolExecutor(len(mgs)) as ex:
            codes = list(ex.map(MG.onboard, mgs))
        account = root / "fa-account.json"
        account.write_text(json.dumps(FA_ACCOUNT))
        run([fa_cli, "--state-dir", root / "fa", "init"])
        cmd = [fa_cli, "--state-dir", root / "fa", "--json", "--manifold-environment", "staging",
               "create-from-codes", "--fa-spv2-account-file", account,
               "--federation-name", f"release check {root.name}"]
        for code in codes:
            cmd += ["--guardian-code", code]
        t0 = time.monotonic()
        deadline = t0 + args.formation_timeout
        for attempt in range(4):
            left = max(1, round(deadline - time.monotonic()))
            p = subprocess.run([str(c) for c in cmd + ["--poll-timeout-secs", left]],
                               capture_output=True, text=True, timeout=left + 120,
                               env=os.environ | {"RUST_LOG": "warn", "NO_COLOR": "1"})
            # A just-started MG may not be reachable over Iroh yet; fa-cli then
            # refuses the codes before any DKG starts, so asking again is safe.
            unreachable = p.returncode and "SeatGrantFailure" in p.stderr and "Unreachable" in p.stderr
            if not unreachable or attempt == 3 or time.monotonic() + 15 >= deadline:
                break
            row["grant_retries"] = attempt + 1
            time.sleep(15)
        elapsed = time.monotonic() - t0
        row["form_s"] = round(elapsed)
        (root / "fa.out").write_text(p.stdout)
        (root / "fa.err").write_text(p.stderr)
        row["formed"] = p.returncode == 0 and "federation_invite" in p.stdout
        if row["formed"] and elapsed > args.formation_timeout:
            row["formed"] = False
            row["error"] = f"formed after {round(elapsed)}s, over --formation-timeout"
        elif not row["formed"]:
            row["error"] = f"not formed: {p.stderr.strip()[-200:]}"
        else:
            time.sleep(10)  # let late DKG log lines land
    except Exception as e:
        row["error"] = str(e)[-300:]
    finally:
        for m in mgs:
            m.stop()
    text = "".join(m.log.read_text(errors="replace") for m in mgs)
    starts = text.count("driven DKG start was observed")
    row["dkg_restarts"] = max(text.count("DKG failed"), starts - len(mgs))
    row["idle_timeouts"] = len(re.findall(r"idle.?timeout", text, re.I))
    row["ok"] = row["formed"] and row["dkg_restarts"] == 0 and row["idle_timeouts"] == 0
    return row


def regtest(args, new_bins, prev_bins, work):
    """Run the regtest E2E under defe, as scripts/test-mg-upgrade.sh does."""
    bin_dir = Path(json.loads(run(["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"],
                                  cwd=ROOT))["target_directory"]) / "debug"
    run(["cargo", "build", "--locked", "-p", "defe", "-p", "mg-cli", "-p", "devmon", "--bin", "defe",
         "--bin", "fman-cli", "--bin", "manifold-test-issuer"], timeout=3600, cwd=ROOT)
    # The harness runs its test issuer from beside each MG binary.
    (new_bins / "manifold-test-issuer").symlink_to(bin_dir / "manifold-test-issuer")
    tool = lambda name: shutil.which(name) or sys.exit(f"{name} not on PATH; run inside nix-shell")
    env = os.environ | {
        "MG_E2E": "1", "MG_E2E_LOCAL_IROH": "1", "FMAN_E2E_LOCAL_IROH": "1", "MG_E2E_LOG_FILES": "1",
        # Local Iroh routes only; DHT bootstrap would wait on public DNS.
        "FM_IROH_ENABLE_DHT": "false",
        "MG_RELEASE_GUARDIANS": str(args.guardians),
        "MG_UPGRADE_FROM_BIN": str(prev_bins / "fleet-manager"),
        "MG_E2E_MANIFOLD_GUARDIAN_BIN": str(new_bins / "fleet-manager"),
        "MG_E2E_FA_CLI_BIN": str(bin_dir / "fa-cli"),
        "MG_E2E_MG_CLI_BIN": str(bin_dir / "fman-cli"),
        "MG_E2E_FEDIMINT_CLI_BIN": tool("fedimint-cli"),
        "MG_E2E_BITCOIN_CLI_BIN": tool("bitcoin-cli"),
        "FLIP_E2E_GATEWAY_CLI_BIN": tool("gateway-cli"),
    }
    out = work / "regtest.log"
    with open(out, "w") as f:
        p = subprocess.run(
            [bin_dir / "defe", "--binary-path", bin_dir, "--gatewayd-bin", tool("gatewayd"),
             "--gateway-cli-bin", tool("gateway-cli"), "exec",
             "cargo", "test", "--locked", "-p", "tests-e2e", "--test", "manifold_guardian_0_1_formation",
             REGTEST_TEST, "--", "--ignored", "--exact", "--nocapture"],
            cwd=ROOT, env=env, stdout=f, stderr=subprocess.STDOUT, timeout=3600)
    rows = {}
    for line in out.read_text(errors="replace").splitlines():
        if line.startswith("release-qa-row "):
            r = json.loads(line.split(" ", 1)[1])
            rows[r["scenario"]] = r["detail"] | {"ok": "error" not in r["detail"]}
    for name in REGTEST_ROWS:
        rows.setdefault(name, {"ok": False, "error": f"no result; see {out}"})
    if p.returncode:
        rows["regtest-exit"] = {"ok": False, "error": f"test exited {p.returncode}; see {out}"}
    return rows


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("new_commit")
    ap.add_argument("previous_commit")
    ap.add_argument("--rounds", type=int, default=5, help="staging formations of the new image")
    ap.add_argument("--guardians", type=int, default=10, help="MGs per federation")
    ap.add_argument("--formation-timeout", type=int, default=300)
    ap.add_argument("--skip-staging", action="store_true")
    ap.add_argument("--skip-regtest", action="store_true")
    ap.add_argument("--work-dir", type=Path)
    args = ap.parse_args()
    for c in (args.new_commit, args.previous_commit):
        if not re.fullmatch(r"[0-9a-f]{40}", c):
            ap.error(f"not a full commit sha: {c}")
    if not args.skip_regtest and args.new_commit == args.previous_commit:
        ap.error("new and previous commits are the same; the upgrade checks need two releases")
    if not args.skip_staging and args.rounds < 1:
        ap.error("--rounds must be at least 1")
    if args.guardians < 4:
        ap.error("--guardians must be at least 4")

    # Turn SIGTERM into an exit so the cleanup below still kills every MG.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    started = time.time()
    work = (args.work_dir or Path(tempfile.mkdtemp(prefix="mg-release-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    log(f"work dir {work}")
    new_bins = extract_image(args.new_commit, work / "new")
    prev_bins = None if args.skip_regtest else extract_image(args.previous_commit, work / "previous")
    run(["cargo", "build", "--locked", "-p", "fa-cli"], timeout=3600, cwd=ROOT)
    target = json.loads(run(["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT))
    fa_cli = Path(target["target_directory"]) / "debug" / "fa-cli"

    rows = {}
    try:
        if not args.skip_staging:
            log(f"staging: {args.rounds} formations of {args.guardians} MGs")
            # One at a time: a 10-guardian federation's Iroh endpoints open
            # thousands of UDP sockets, and several at once can exhaust the
            # file descriptors of a sandbox's network proxy.
            for i in range(1, args.rounds + 1):
                name = f"formation-{i}"
                rows[name] = staging_formation(args, new_bins, fa_cli, work / name)
                log(f"{name}: {json.dumps(rows[name])}")
        if not args.skip_regtest:
            log("regtest: upgrade, partial-upgrade, mixed, restart")
            rows |= regtest(args, new_bins, prev_bins, work)
    finally:
        with LOCK:
            for p in list(LIVE):
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    cols = ["formed", "form_s", "grant_retries", "dkg_restarts", "idle_timeouts", "session_s", "upgraded", "after_upgrade_s",
            "after_restart_s", "previous_release_mgs_behind", "deposit_s", "ecash_s", "withdraw_s",
            "withdrawn_sat", "error"]
    print(f"\nMG release QA: new {args.new_commit[:12]}, previous {args.previous_commit[:12]}, "
          f"{args.guardians} guardians per federation")
    print(f"{'check':<16} {'result':<6} details")
    for name, row in rows.items():
        details = " ".join(f"{c}={json.dumps(row[c])}" for c in cols if c in row)
        print(f"{name:<16} {'PASS' if row['ok'] else 'FAIL':<6} {details}")
    ok = bool(rows) and all(r["ok"] for r in rows.values())
    print(f"total {round(time.time() - started)}s: {'PASS' if ok else 'FAIL'}; logs in {work}")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
