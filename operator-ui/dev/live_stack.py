#!/usr/bin/env python3
"""Runs an operator dashboard against a real daemon on this machine.

Usage, from operator-ui/:
  pnpm flip:live       = dev/live_stack.py flip up
  pnpm flip:live:down  = dev/live_stack.py flip down [--keep-data]
  pnpm mg:live         = dev/live_stack.py mg up
  pnpm mg:live:down    = dev/live_stack.py mg down

`up` starts what the daemon needs (FLIP: the containers in
flip-stack/docker-compose.yml), then the daemon, which it builds if its binary is
missing, then the Vite dev server in the foreground. Ctrl+C stops only the dev
server. `down` stops everything; FLIP's Docker volumes go too, unless --keep-data
is given. The daemon's data dir always stays: delete it for a clean slate.

Env (defaults):
  FLIP_DAEMON_REPO, MG_DAEMON_REPO   checkout to build and run the daemon from (this one)
  FLIP_DATA_DIR                      daemon state (/tmp/flip-dev-data)
  MG_DATA_DIR                        daemon state (/tmp/mg-dev-data)
  FLIP_ADMIN_TOKEN                   token to log in with (flip-local-admin-token)
  MG_ADMIN_PASSWORD                  password to log in with (mg-local-admin-password)
"""

from __future__ import annotations

import argparse
import http.client
import os
import shlex
import shutil
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

DEV_DIR = Path(__file__).resolve().parent
OPERATOR_UI = DEV_DIR.parent
MANIFOLD = OPERATOR_UI.parent
COMPOSE_FILE = DEV_DIR / "flip-stack" / "docker-compose.yml"
# Docker Desktop doesn't always put its CLI on PATH.
DOCKER_APP = "/Applications/Docker.app/Contents/Resources/bin/docker"
FLIP_PUBLIC_ADDRESS = "127.0.0.1:8174"


@dataclass(frozen=True)
class Stack:
    name: str  # also the pnpm filter of its app
    ui_port: int
    admin_port: int
    binary: str
    repo_variable: str
    data_variable: str
    data_default: str
    secret_variable: str
    secret_default: str
    proxy_variable: str  # tells Vite where the daemon is
    # The request that a daemon which is up answers with this status.
    probe: tuple[str, str, str]
    probe_status: int

    @property
    def state_dir(self) -> Path:
        return DEV_DIR / f"{self.name}-stack" / ".state"

    @property
    def pid_file(self) -> Path:
        return self.state_dir / "daemon.pid"

    @property
    def admin_address(self) -> str:
        return f"127.0.0.1:{self.admin_port}"

    @property
    def secret(self) -> str:
        return os.environ.get(self.secret_variable) or self.secret_default


STACKS = {
    "flip": Stack(
        name="flip",
        ui_port=5173,
        admin_port=8173,
        binary="liquidity-manager-daemon",
        repo_variable="FLIP_DAEMON_REPO",
        data_variable="FLIP_DATA_DIR",
        data_default="/tmp/flip-dev-data",
        secret_variable="FLIP_ADMIN_TOKEN",
        secret_default="flip-local-admin-token",
        proxy_variable="FLIP_ADMIN_PROXY_TARGET",
        probe=("GET", "/health", ""),
        probe_status=200,
    ),
    "mg": Stack(
        name="mg",
        ui_port=5174,
        admin_port=8180,
        binary="fleet-manager",
        repo_variable="MG_DAEMON_REPO",
        data_variable="MG_DATA_DIR",
        data_default="/tmp/mg-dev-data",
        secret_variable="MG_ADMIN_PASSWORD",
        secret_default="mg-local-admin-password",
        proxy_variable="MG_ADMIN_PROXY_TARGET",
        # It has no health route. A login with a wrong password is refused.
        probe=("POST", "/api/auth", '{"password": ""}'),
        probe_status=401,
    ),
}


def log(message: str) -> None:
    print(f"\033[1;36m[live]\033[0m {message}", flush=True)


def find_docker() -> str | None:
    return shutil.which("docker") or shutil.which(DOCKER_APP)


def compose(docker: str) -> list[str]:
    return [docker, "compose", "-f", str(COMPOSE_FILE)]


def start_containers() -> None:
    docker = find_docker()
    if docker is None:
        sys.exit("error: docker CLI not found (checked PATH and Docker.app). Is Docker installed?")
    log("starting docker deps (bitcoind + gatewayd + nostr relay)...")
    subprocess.run([*compose(docker), "up", "-d"], check=True)

    log("waiting for gatewayd to report healthy (first start can take ~1 min)...")
    deadline = time.monotonic() + 180
    status = [*compose(docker), "ps", "--format", "{{.Service}} {{.Health}}"]
    while "gatewayd healthy" not in subprocess.run(status, stdout=subprocess.PIPE, text=True).stdout.splitlines():
        if time.monotonic() >= deadline:
            logs = shlex.join([*compose(docker), "logs", "gatewayd"])
            sys.exit(f"error: gatewayd did not become healthy in time; check: {logs}")
        time.sleep(3)


def daemon_answers(stack: Stack) -> bool:
    method, path, body = stack.probe
    connection = http.client.HTTPConnection("127.0.0.1", stack.admin_port, timeout=3)
    try:
        connection.request(method, path, body, {"content-type": "application/json"})
        return connection.getresponse().status == stack.probe_status
    except (OSError, http.client.HTTPException):
        return False
    finally:
        connection.close()


def build_daemon(stack: Stack, repo: Path) -> None:
    log(f"{stack.binary} is not built yet; building...")
    env = os.environ.copy()
    if stack.name == "flip":
        # On macOS a plain nixpkgs toolchain, and HTTPS for Git dependencies that
        # are pinned to an SSH URL: see flip-stack/README.md.
        env["GIT_CONFIG_COUNT"] = "1"
        env["GIT_CONFIG_KEY_0"] = "url.https://github.com/.insteadOf"
        env["GIT_CONFIG_VALUE_0"] = "ssh://git@github.com/"
        env["CARGO_NET_GIT_FETCH_WITH_CLI"] = "true"
        toolchain = [f"nixpkgs#{package}" for package in ("cargo", "rustc", "pkg-config", "cmake", "libiconv")]
        cargo = ["cargo", "build", "-p", "fedi-decentralized-liquidity-manager-daemon", "--bin", stack.binary]
        command = ["nix", "shell", *toolchain, "--command", *cargo]
    else:
        cargo = ["cargo", "build", "-p", "mg", "--bin", stack.binary]
        # The dev shell has the pinned toolchain and the Fedimint build inputs.
        command = cargo if shutil.which("cargo") else ["nix-shell", "--run", shlex.join(cargo)]
    # A dev shell may point Cargo at another directory than the one we start from.
    env["CARGO_TARGET_DIR"] = str(repo / "target")
    subprocess.run(command, cwd=repo, env=env, check=True)


def daemon_arguments(stack: Stack, data_dir: Path) -> list[str]:
    if stack.name == "flip":
        return [
            "run",
            "daemon",
            "--manifold-environment=development",
            f"--data-dir={data_dir}",
            f"--admin-bind-address={stack.admin_address}",
            f"--public-bind-address={FLIP_PUBLIC_ADDRESS}",
            f"--bootstrap-admin-token={stack.secret}",
        ]
    password_file = stack.state_dir / "admin-password"
    password_file.touch(mode=0o600)
    password_file.chmod(0o600)  # an older one too: the daemon refuses any other mode
    password_file.write_text(stack.secret)
    return [
        "serve",
        f"--data-dir={data_dir}",
        "--bitcoind-url=http://127.0.0.1:18443",
        "--bitcoind-username=mg-ui-dev",
        "--bitcoind-password=mg-ui-dev",
        "--manifold-environment=development",
        f"--admin-http-bind={stack.admin_address}",
        "--admin-http-auth=password",
        f"--admin-http-password-file={password_file}",
    ]


def start_daemon(stack: Stack) -> None:
    repo = Path(os.environ.get(stack.repo_variable) or MANIFOLD).resolve()
    if not repo.is_dir():
        sys.exit(f"error: {stack.repo_variable} not found: {repo}")
    binary = repo / "target" / "debug" / stack.binary
    if not os.access(binary, os.X_OK):
        build_daemon(stack, repo)

    data_dir = Path(os.environ.get(stack.data_variable) or stack.data_default).resolve()
    data_dir.mkdir(parents=True, exist_ok=True)
    stack.state_dir.mkdir(parents=True, exist_ok=True)
    log_file = stack.state_dir / "daemon.log"
    log(f"starting daemon (admin={stack.admin_address} data={data_dir})...")
    with log_file.open("wb") as output:
        daemon = subprocess.Popen(
            [str(binary), *daemon_arguments(stack, data_dir)],
            env={**os.environ, "FM_IN_DEVIMINT": "1"},
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=subprocess.STDOUT,
            # Ctrl+C on the dev server must not reach it.
            start_new_session=True,
        )
    stack.pid_file.write_text(f"{daemon.pid}\n")

    deadline = time.monotonic() + 30
    while not daemon_answers(stack):
        if daemon.poll() is not None:
            sys.exit(f"error: the daemon ended with exit code {daemon.returncode}; see {log_file}")
        if time.monotonic() >= deadline:
            sys.exit(f"error: the daemon did not come up in time; see {log_file}")
        time.sleep(1)
    log(f"daemon up (logs: {log_file}).")


def listeners(port: int) -> list[int]:
    if shutil.which("lsof") is None:
        log(f"lsof not found; cannot look for a process on port {port}.")
        return []
    command = ["lsof", "-t", "-i", f"tcp:{port}", "-sTCP:LISTEN"]
    found = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    return [int(pid) for pid in found.stdout.split()]


def stop(pid: int, force: bool = True) -> None:
    try:
        os.kill(pid, signal.SIGTERM)
        for _ in range(20):
            time.sleep(0.5)
            os.kill(pid, 0)
        if force:
            os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def stop_ui(stack: Stack, force: bool = True) -> None:
    pids = listeners(stack.ui_port)
    if pids:
        log(f"stopping the dev server on port {stack.ui_port} (pids: {', '.join(map(str, pids))})...")
    for pid in pids:
        stop(pid, force)


def recorded_daemon(stack: Stack) -> int | None:
    """The daemon that `up` started, if it still runs."""
    try:
        pid = int(stack.pid_file.read_text())
    except (FileNotFoundError, ValueError):
        return None
    # After a restart of the machine, the number can belong to any other process.
    ps = subprocess.run(["ps", "-p", str(pid), "-o", "command="], stdout=subprocess.PIPE, text=True)
    return pid if stack.binary in ps.stdout else None


def up(stack: Stack) -> None:
    if stack.name == "flip":
        start_containers()
    if daemon_answers(stack):
        log(f"daemon already responding on {stack.admin_address}; reusing it.")
    else:
        start_daemon(stack)
    # Vite fails if its port is taken, for example by a dev server left behind. What
    # does not end when asked may be anything else, so it is not killed.
    stop_ui(stack, force=False)

    log(f"starting UI on http://localhost:{stack.ui_port} (proxy -> http://{stack.admin_address})")
    log(f"log in with: {stack.secret}")
    log(f"Ctrl+C stops the UI only; run 'pnpm {stack.name}:live:down' to stop the rest too.")
    os.environ[stack.proxy_variable] = f"http://{stack.admin_address}"
    os.environ["VITE_MOCKS"] = "off"
    os.chdir(OPERATOR_UI)
    os.execvp("pnpm", ["pnpm", "--filter", stack.name, "dev"])


def down(stack: Stack, keep_data: bool) -> None:
    # First the UI: its pnpm is the daemon's parent, and while that runs, a daemon
    # that has ended still counts as a process.
    stop_ui(stack)
    recorded = recorded_daemon(stack)
    # Otherwise one that was started by hand.
    daemons = listeners(stack.admin_port) if recorded is None else [recorded]
    if not daemons:
        log(f"no running daemon found on port {stack.admin_port}.")
    for pid in daemons:
        log(f"stopping daemon (pid {pid})...")
        stop(pid)
    stack.pid_file.unlink(missing_ok=True)

    if stack.name == "flip":
        docker = find_docker()
        if docker is None:
            log("docker CLI not found; the containers were not stopped.")
        else:
            log("stopping docker deps...")
            volumes = [] if keep_data else ["-v"]
            subprocess.run([*compose(docker), "down", "--remove-orphans", *volumes], check=True)
    log("done.")


def main() -> None:
    parser = argparse.ArgumentParser(description="Runs an operator dashboard against a real daemon.")
    parser.add_argument("stack", choices=STACKS)
    parser.add_argument("action", choices=("up", "down"))
    parser.add_argument("--keep-data", action="store_true", help="flip down: keep the Docker volumes")
    args = parser.parse_args()
    if args.keep_data and (args.stack, args.action) != ("flip", "down"):
        parser.error("--keep-data is only for `flip down`")
    stack = STACKS[args.stack]
    try:
        if args.action == "up":
            up(stack)
        else:
            down(stack, args.keep_data)
    except subprocess.CalledProcessError as error:
        sys.exit(f"error: {shlex.join(error.cmd)} failed with exit code {error.returncode}")
    except FileNotFoundError as error:
        sys.exit(f"error: {error.filename} not found")
    except KeyboardInterrupt:
        sys.exit(130)


if __name__ == "__main__":
    main()
