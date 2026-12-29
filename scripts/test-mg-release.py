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
2. Local regtest (defe bitcoind, local Iroh, coins mined locally):
   - `stored-data`: seats, wallet and an unfinished payout of the previous
     release live on in the new one;
   - the `release_upgrade_mixed_restart_and_payments_under_defe` E2E test:
     upgrade, partial-upgrade, mixed and restart, each with payments, one
     federation at a time.

Before these, always:
- `image-amd64`, `image-arm64`: the published image against the previous one:
  version label, environment, volumes, size and number of layers.
- `in-place`: the previous image's fleet-manager, then the new one, on the data
  directory of an MG that is not set up yet: login, migrations, log warnings,
  and whether the previous one still starts afterwards.

Prints one summary table and exits non-zero unless every row passed.

With `--only-stored-data` it runs nothing but `stored-data`, and the images may be
of any two releases, not only of this checkout's version.
"""
import argparse, concurrent.futures as cf, hashlib, itertools, json, os, re, secrets, shutil, signal
import socket, sqlite3, subprocess, sys, tarfile, tempfile, threading, time
import tomllib  # type: ignore[import-not-found]  # newer than the Python that pyproject.toml names
import urllib.error, urllib.request
from pathlib import Path
from typing import Any

IMAGE_REPO = "fedibtc/manifold-fman"
ROOT = Path(__file__).resolve().parent.parent
REGTEST_TEST = "release_qualification::release_upgrade_mixed_restart_and_payments_under_defe"
STORED_DATA_TEST = "mg_upgrades_existing_guardians_wallet_and_pending_payout_under_defe"
REGTEST_ROWS = ("upgrade", "restart", "partial-upgrade", "mixed")
# Staging MGs take a 100-port block each above the ephemeral port range
# (32768-60999) and devimint's ports (10000-32000), which other test runs on
# the same host use. MGs run one federation at a time, so blocks are reused.
STAGING_PORT_BASE = 61000
PORT_BLOCKS = 45
PORTS = itertools.cycle(range(PORT_BLOCKS))
# An image that grows by more than this carries something it should not, such
# as the crate sources.
MAX_IMAGE_GROWTH = 1.25
# Image config that only changes on purpose. The entrypoint is a store path,
# and store paths within these values change with every rebuild.
IMAGE_CONFIG = ("Env", "Volumes", "WorkingDir", "User", "ExposedPorts")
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


def registry():
    """Returns get(path), which reads the image repository at GHCR."""
    token_url = f"https://ghcr.io/token?scope=repository:{IMAGE_REPO}:pull"
    tok = retry(lambda: json.load(urllib.request.urlopen(token_url, timeout=60))["token"], 300, 10)
    accept = ",".join("application/vnd." + t for t in (
        "docker.distribution.manifest.list.v2+json", "oci.image.index.v1+json",
        "docker.distribution.manifest.v2+json", "oci.image.manifest.v1+json"))

    def get(path):
        headers = {"Authorization": f"Bearer {tok}"} | ({"Accept": accept} if path.startswith("manifests/") else {})
        url = f"https://ghcr.io/v2/{IMAGE_REPO}/{path}"
        return retry(lambda: urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=600), 300, 10)
    return get


def fetch_image(commit):
    """The image's index digest and, per architecture, its manifest and config."""
    get = registry()
    raw = get(f"manifests/{commit}").read()
    arches = {}
    for m in json.loads(raw)["manifests"]:
        manifest = json.load(get(f"manifests/{m['digest']}"))
        config = json.load(get(f"blobs/{manifest['config']['digest']}"))["config"]
        arches[m["platform"]["architecture"]] = {"manifest": manifest, "config": config}
    return {"digest": "sha256:" + hashlib.sha256(raw).hexdigest(), "arches": arches}


def compare_images(new, previous, version):
    rows = {}
    for arch in ("amd64", "arm64"):
        row: dict[str, Any] = {"ok": False}
        rows[f"image-{arch}"] = row
        if arch not in new["arches"] or arch not in previous["arches"]:
            row["error"] = f"no {arch} in the {'previous' if arch in new['arches'] else 'new'} image"
            continue
        now, before = new["arches"][arch], previous["arches"][arch]
        labels = now["config"]["Labels"]
        row["version"] = labels["org.opencontainers.image.version"]
        row["fedimint"] = labels["org.fedi.fedimintd.release"]
        same = lambda c, k: re.sub(r"/nix/store/[^/\"]+", "/nix/store/*", json.dumps(c["config"].get(k), sort_keys=True))
        errors = [f"{k} was {same(before, k)}, is {same(now, k)}"
                  for k in IMAGE_CONFIG if same(before, k) != same(now, k)]
        if row["version"] != version:
            errors.append(f"this checkout is version {version}")
        for name, unit, size in (("mb", 1e6, lambda m: sum(x["size"] for x in m["layers"])),
                                 ("layers", 1, lambda m: len(m["layers"]))):
            old, cur = size(before["manifest"]), size(now["manifest"])
            row[name] = [round(old / unit), round(cur / unit)]
            if cur > old * MAX_IMAGE_GROWTH:
                errors.append(f"{name} grew by {100 * (cur / old - 1):.1f}%")
        if errors:
            row["error"] = "; ".join(errors)
        row["ok"] = not errors
    return rows


def extract_image(commit, image, out):
    """Copy fleet-manager and fman-cli out of the amd64 image."""
    out.mkdir(parents=True)
    get = registry()
    manifest = image["arches"]["amd64"]["manifest"]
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
                        files[path] = t.extractfile(m).read()  # type: ignore[union-attr]  # it is a file
    for n in names:
        (out / n).write_bytes(files[links[n]])
        (out / n).chmod(0o755)
    run([out / "fleet-manager", "--help"])  # fails early if this host cannot run it
    log(f"image {commit[:12]}: {links['fleet-manager'].split('/')[2]}")
    return out


class MG:
    def __init__(self, root, name, bins):
        self.dir, self.log, self.bins = root / name, root / f"{name}.log", bins
        self.proc: Any = None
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


def in_place_update(new_bins, prev_bins, root):
    """previous, new, previous on the data directory of an MG that is not set up."""
    data, password_file = root / "data", root / "password"
    data.mkdir(mode=0o700, parents=True)
    password = secrets.token_hex(16)
    password_file.touch(mode=0o600)
    password_file.write_text(password + "\n")
    port_base = STAGING_PORT_BASE + next(PORTS) * 100

    def serve(name, bins):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]

        def login(pw):
            request = urllib.request.Request(f"http://127.0.0.1:{port}/api/auth",
                                             data=json.dumps({"password": pw}).encode(),
                                             headers={"content-type": "application/json"})
            try:
                return urllib.request.urlopen(request, timeout=5).status
            except urllib.error.HTTPError as e:
                return e.code
            except OSError:
                return None

        log_file = root / f"{name}.log"
        with open(log_file, "w") as f:
            proc = subprocess.Popen(
                [bins / "fleet-manager", "serve", "--data-dir", data, "--manifold-environment", "staging",
                 "--first-port-base", str(port_base), "--admin-http-bind", f"127.0.0.1:{port}",
                 "--admin-http-auth", "password", "--admin-http-password-file", password_file],
                stdout=f, stderr=subprocess.STDOUT, start_new_session=True,
                env=os.environ | {"RUST_LOG": "info", "NO_COLOR": "1"})
        with LOCK:
            LIVE.add(proc)
        try:
            right, end = None, time.monotonic() + 60
            while right is None and proc.poll() is None and time.monotonic() < end:
                time.sleep(1)
                right = login(password)
            logins = [login("wrong"), right]
            if right:
                time.sleep(15)  # let background work start and log
            started = right is not None and proc.poll() is None
        finally:
            proc.terminate()
            try:
                proc.wait(20)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            with LOCK:
                LIVE.discard(proc)
        with sqlite3.connect(data / "fleet-manager.sqlite") as db:
            applied = dict(db.execute("SELECT version, success FROM _sqlx_migrations"))
        text = log_file.read_text(errors="replace")
        return started, logins, applied, len(re.findall(r" (?:WARN|ERROR) ", text)), text.strip()[-200:]

    before = serve("previous", prev_bins)
    after = serve("new", new_bins)
    back = serve("previous-again", prev_bins)
    row = {"migrations": sorted(after[2].keys() - before[2].keys()), "warnings": after[3], "can_go_back": back[0]}
    errors = []
    for name, (started, logins, _, _, tail) in (("previous", before), ("new", after)):
        if not started:
            errors.append(f"the {name} release did not start: {tail}")
        elif logins != [401, 204]:
            errors.append(f"the {name} release answered a wrong and the right password with {logins}")
    expected = {int(f.name.split("_")[0]) for f in (ROOT / "crates/mg/core/migrations").glob("*.sql")}
    missing = sorted(expected - {version for version, success in after[2].items() if success})
    if missing:
        errors.append(f"migrations not applied: {missing}")
    if after[3]:
        errors.append(f"warnings in {root / 'new.log'}")
    if errors:
        row["error"] = "; ".join(errors)
    return row | {"ok": not errors}


def staging_formation(args, bins, fa_cli, root):
    root.mkdir(parents=True)
    mgs = [MG(root, f"mg-{i}", bins) for i in range(args.guardians)]
    row: dict[str, Any] = {"formed": False}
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
    """Run the regtest E2E tests under defe."""
    bin_dir = Path(json.loads(run(["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"],
                                  cwd=ROOT))["target_directory"]) / "debug"
    run(["cargo", "build", "--locked", "-p", "defe", "-p", "mg-cli", "-p", "devmon", "--bin", "defe",
         "--bin", "fman-cli", "--bin", "manifold-test-issuer"], timeout=3600, cwd=ROOT)
    # The harness runs its test issuer from beside each MG binary.
    for bins in (new_bins, prev_bins):
        (bins / "manifold-test-issuer").symlink_to(bin_dir / "manifold-test-issuer")
    # The monorepo's shell gives Manifold's Fedimint in variables; on PATH is fedi's.
    tool = lambda name, var="": os.environ.get(var) or shutil.which(name) or sys.exit(
        f"{name} not on PATH; run inside nix-shell")
    fedimint_cli = tool("fedimint-cli", "MG_E2E_FEDIMINT_CLI_BIN")
    gatewayd = tool("gatewayd", "FLIP_E2E_GATEWAYD_BIN")
    gateway_cli = tool("gateway-cli", "FLIP_E2E_GATEWAY_CLI_BIN")
    env = os.environ | {
        "MG_E2E": "1", "MG_E2E_LOCAL_IROH": "1", "FMAN_E2E_LOCAL_IROH": "1", "MG_E2E_LOG_FILES": "1",
        # Local Iroh routes only; DHT bootstrap would wait on public DNS.
        "FM_IROH_ENABLE_DHT": "false",
        "MG_RELEASE_GUARDIANS": str(args.guardians),
        "MG_UPGRADE_FROM_BIN": str(prev_bins / "fleet-manager"),
        "MG_E2E_MANIFOLD_GUARDIAN_BIN": str(new_bins / "fleet-manager"),
        "MG_E2E_FA_CLI_BIN": str(bin_dir / "fa-cli"),
        "MG_E2E_MG_CLI_BIN": str(bin_dir / "fman-cli"),
        "MG_E2E_FEDIMINT_CLI_BIN": fedimint_cli,
        "MG_E2E_BITCOIN_CLI_BIN": tool("bitcoin-cli"),
        "FLIP_E2E_GATEWAY_CLI_BIN": gateway_cli,
    }

    def defe_test(test, out):
        with open(out, "w") as f:
            return subprocess.run(
                [bin_dir / "defe", "--binary-path", bin_dir, "--gatewayd-bin", gatewayd,
                 "--gateway-cli-bin", gateway_cli, "exec",
                 "cargo", "test", "--locked", "-p", "tests-e2e", "--test", "manifold_guardian_0_1_formation",
                 test, "--", "--ignored", "--exact", "--nocapture"],
                cwd=ROOT, env=env, stdout=f, stderr=subprocess.STDOUT, timeout=3600)

    rows: dict[str, dict[str, Any]] = {}
    out = work / "stored-data.log"
    p = defe_test(STORED_DATA_TEST, out)
    rows["stored-data"] = {"ok": p.returncode == 0 and "1 passed" in out.read_text(errors="replace")}
    if not rows["stored-data"]["ok"]:
        rows["stored-data"]["error"] = f"test exited {p.returncode}; see {out}"
    log(f"stored-data: {json.dumps(rows['stored-data'])}")
    if args.only_stored_data:
        return rows
    out = work / "regtest.log"
    p = defe_test(REGTEST_TEST, out)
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
    ap.add_argument("--only-stored-data", action="store_true")
    ap.add_argument("--work-dir", type=Path)
    args = ap.parse_args()
    if args.only_stored_data:
        if args.skip_regtest:
            ap.error("--only-stored-data is a part of what --skip-regtest skips")
        args.skip_staging = True
    for c in (args.new_commit, args.previous_commit):
        if not re.fullmatch(r"[0-9a-f]{40}", c):
            ap.error(f"not a full commit sha: {c}")
    if args.new_commit == args.previous_commit:
        ap.error("new and previous commits are the same; the checks need two releases")
    if not args.skip_staging and args.rounds < 1:
        ap.error("--rounds must be at least 1")
    if not 4 <= args.guardians <= PORT_BLOCKS:
        ap.error(f"--guardians must be 4 to {PORT_BLOCKS}")

    # Turn SIGTERM into an exit so the cleanup below still kills every MG.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    started = time.time()
    work = (args.work_dir or Path(tempfile.mkdtemp(prefix="mg-release-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    log(f"work dir {work}")
    new_image, prev_image = fetch_image(args.new_commit), fetch_image(args.previous_commit)
    pin = f"ghcr.io/{IMAGE_REPO}:{args.new_commit}@{new_image['digest']}"
    log(f"checking {pin}")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    rows = {} if args.only_stored_data else compare_images(new_image, prev_image, version)
    for name, row in rows.items():
        log(f"{name}: {json.dumps(row)}")
    new_bins = extract_image(args.new_commit, new_image, work / "new")
    prev_bins = extract_image(args.previous_commit, prev_image, work / "previous")
    if not (args.skip_staging and args.skip_regtest):
        run(["cargo", "build", "--locked", "-p", "fa-cli"], timeout=3600, cwd=ROOT)
        target = json.loads(run(["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT))
        fa_cli = Path(target["target_directory"]) / "debug" / "fa-cli"

    try:
        if not args.only_stored_data:
            rows["in-place"] = in_place_update(new_bins, prev_bins, work / "in-place")
            log(f"in-place: {json.dumps(rows['in-place'])}")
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
            log("regtest: stored-data" + ("" if args.only_stored_data else ", upgrade, partial-upgrade, mixed, restart"))
            rows |= regtest(args, new_bins, prev_bins, work)
    finally:
        with LOCK:
            for p in list(LIVE):
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    cols = ["version", "fedimint", "mb", "layers", "migrations", "warnings", "can_go_back", "formed", "form_s", "grant_retries", "dkg_restarts", "idle_timeouts", "session_s", "upgraded", "after_upgrade_s",
            "after_restart_s", "previous_release_mgs_behind", "deposit_s", "ecash_s", "withdraw_s",
            "withdrawn_sat", "error"]
    # stored-data has its own number of guardians.
    size = "" if args.only_stored_data else f", {args.guardians} guardians per federation"
    print(f"\nMG release QA: new {args.new_commit[:12]}, previous {args.previous_commit[:12]}{size}\nimage {pin}")
    print(f"{'check':<16} {'result':<6} details")
    for name, row in rows.items():
        details = " ".join(f"{c}={json.dumps(row[c])}" for c in cols if c in row)
        print(f"{name:<16} {'PASS' if row['ok'] else 'FAIL':<6} {details}")
    ok = bool(rows) and all(r["ok"] for r in rows.values())
    print(f"total {round(time.time() - started)}s: {'PASS' if ok else 'FAIL'}; logs in {work}")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
