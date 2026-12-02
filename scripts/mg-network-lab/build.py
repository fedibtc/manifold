#!/usr/bin/env python3
"""Build a lab MG binary for one release commit.

LAB ONLY. Checks out the release in a detached worktree, copies the release's
Nix-provided Fedimint source, adds `lab_metrics.rs` (P2P frame kinds and QUIC
counters), adds the `mg-net-lab` config generator to the MG binary, and builds
`fleet-manager`. Nothing here changes the release's network behaviour: the
hooks only count.

Usage (from the repository root, in the dev shell):
    scripts/mg-network-lab/build.py <release-commit> <work-dir>
Prints the path of the built binary on its last line.
"""

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def run(cmd, cwd):
    print("+", cmd, flush=True)
    subprocess.run(cmd, cwd=cwd, shell=True, check=True)


def edit(path: Path, old: str, new: str, count: int = 1):
    text = path.read_text()
    if new in text:
        return
    assert text.count(old) >= count, f"{path}: anchor not found: {old!r}"
    path.write_text(text.replace(old, new, count))


def patch_fedimint(src: Path):
    server = src / "fedimint-server" / "src"
    shutil.copy(HERE / "lab_metrics.rs", server / "lab_metrics.rs")
    if (server / "consensus" / "aleph_bft" / "data_provider.rs").read_text().count("quiescence") > 0:
        patch_data_provider(server)
    edit(server / "lib.rs", "pub mod metrics;\n", "pub mod metrics;\npub mod lab_metrics;\n")
    endpoint = server / "net" / "p2p_connector" / "iroh" / "endpoint.rs"
    text = endpoint.read_text()
    if "lab_metrics::ack_frequency" not in text:
        anchor = "        .build();\n"
        index = text.index(anchor, text.index("let transport_config = QuicTransportConfig::builder()"))
        text = (text[:index] + "        .ack_frequency_config(crate::lab_metrics::ack_frequency())\n"
                + text[index:])
        endpoint.write_text(text)
    conn = server / "net" / "p2p_connection.rs"
    text = conn.read_text()
    if "lab_metrics::" in text:
        return
    v1 = text.index("Implementations of the P2P traits for Iroh 1.0")
    head, tail = text[:v1], text[v1:]
    read = "let bytes = self.read_to_end(MAX_P2P_MESSAGE_SIZE).await?;\n"
    assert tail.count(read) == 1, "iroh 1.0 read_to_end anchor"
    tail = tail.replace(
        read, read + '        crate::lab_metrics::record_frame("incoming", &bytes);\n'
    )
    send = "bincode::serialize_into(&mut bytes, &message)?;\n"
    assert tail.count(send) == 1, "iroh 1.0 send anchor"
    tail = tail.replace(
        send, send + '        crate::lab_metrics::record_frame("outgoing", &bytes);\n'
    )
    stats = "let stats = IrohV1Connection::stats(self);\n"
    assert tail.count(stats) == 1, "iroh 1.0 transport_stats anchor"
    tail = tail.replace(stats, "crate::lab_metrics::record_quic(self);\n        " + stats)
    conn.write_text(head + tail)


def patch_data_provider(server: Path):
    """Count why the data provider creates a unit without the idle delay."""
    path = server / "consensus" / "aleph_bft" / "data_provider.rs"
    text = path.read_text()
    if "lab_metrics::record_data_provider" in text:
        return
    rec = 'crate::lab_metrics::record_data_provider'
    reps = [
        ("            let Some(idle_round_delay) = *self.quiescence.borrow_and_update() else {\n"
         "                return self.unit(None);\n",
         "            let Some(idle_round_delay) = *self.quiescence.borrow_and_update() else {\n"
         f"                {rec}(\"quiescence_off\");\n"
         "                return self.unit(None);\n"),
        ("            if !self.pending_changes.borrow_and_update().idle()\n",
         "            {\n"
         "                let state = self.pending_changes.borrow();\n"
         f"                {rec}(if state.ours > 0 {{ \"busy_ours\" }} else if !state.peers.is_empty() {{ \"busy_peers\" }} else {{ \"idle_state\" }});\n"
         "            }\n"
         "            if !self.pending_changes.borrow_and_update().idle()\n"),
        ("                return self.unit(Some(UnitData::Batch(bytes)));\n",
         f"                {rec}(\"batch\");\n                return self.unit(Some(UnitData::Batch(bytes)));\n"),
        ("                            if self.is_new(&item) {\n",
         f"                            {rec}(\"wake_item\");\n                            if self.is_new(&item) {{\n"),
        ("                _ = self.pending_changes.changed() => {}\n",
         f"                _ = self.pending_changes.changed() => {{ {rec}(\"wake_peer_work\"); }}\n"),
        ("                () = tokio::time::sleep_until((self.last_unit + idle_round_delay).into()) => {\n",
         "                () = tokio::time::sleep_until((self.last_unit + idle_round_delay).into()) => {\n"
         f"                    {rec}(\"idle_timer\");\n"),
    ]
    for old, new in reps:
        assert text.count(old) == 1, old
        text = text.replace(old, new)
    path.write_text(text)


def patch_iroh(tree: Path, iroh: Path):
    """Build against an iroh 1.x checkout, such as a fork branch."""
    cargo = tree / "Cargo.toml"
    text = cargo.read_text()
    old = 'git = "https://github.com/fedibtc/iroh", rev = "ba77618cdf93ad7930fa934d5279ec556c46ef5d"'
    assert old in text, "iroh 1.x patch anchor"
    for crate in ("iroh", "iroh-base", "iroh-dns", "iroh-relay"):
        text = text.replace(f'{old}, package = "{crate}"', f'path = "{iroh / crate}", package = "{crate}"')
    cargo.write_text(text)


def patch_mg(tree: Path):
    # Start from the release's files so a changed lab patch applies cleanly.
    run("git checkout -- crates/mg/bin/src/main.rs crates/mg/bin/Cargo.toml Cargo.toml Cargo.lock", tree)
    bin_src = tree / "crates" / "mg" / "bin" / "src"
    shutil.copy(HERE / "net_lab.rs", bin_src / "net_lab.rs")
    # 0.12 setup codes carry the version as a String, 0.13 as a DkgVersion.
    fm = (tree / ".nix-deps" / "fedimint" / "fedimint-core" / "src" / "setup_code.rs").read_text()
    version_expr = (
        "fedimint_core::version::DkgVersion::parse(&args.code_version)?"
        if "fedimint_version: DkgVersion" in fm
        else "args.code_version.clone()"
    )
    lab = (bin_src / "net_lab.rs").read_text().replace("LAB_SETUP_CODE_VERSION", version_expr)
    (bin_src / "net_lab.rs").write_text(lab)
    main = bin_src / "main.rs"
    edit(main, "mod seat_readiness;\n", "mod net_lab;\nmod seat_readiness;\n")
    edit(
        main,
        "async fn run() -> anyhow::Result<()> {\n",
        "async fn run() -> anyhow::Result<()> {\n"
        "    if net_lab::is_net_lab() {\n"
        "        return net_lab::run(&manifold_modules()).await;\n"
        "    }\n",
    )
    cargo = tree / "crates" / "mg" / "bin" / "Cargo.toml"
    text = cargo.read_text()
    if "iroh-base-035" not in text:
        text = re.sub(
            r"(\[dependencies\]\n)",
            r'\1iroh-base-035 = { package = "iroh-base", version = "0.35" }\n',
            text,
            count=1,
        )
        cargo.write_text(text)


def main():
    commit, work = sys.argv[1], Path(sys.argv[2]).resolve()
    # Optionally build against a fedimint checkout, such as a fork branch,
    # instead of the release's pinned fedimint: <fedimint-dir> <variant-name>.
    fedimint_src = Path(sys.argv[3]).resolve() if len(sys.argv) > 3 else None
    variant = sys.argv[4] if len(sys.argv) > 4 else commit
    repo = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
    tree = work / f"tree-{commit}"
    if not tree.exists():
        run(f"git worktree add --detach {tree} {commit}", repo)
    # Entering the release's dev shell links .nix-deps to its pinned sources.
    run("nix develop -c true", tree)
    store_src = Path(os.path.realpath(tree / ".nix-deps" / "fedimint"))
    fm_copy = work / f"fedimint-{variant}"
    if fedimint_src:
        # copy fresh on every build so that edits to the checkout are picked up
        run(f"rsync -a --delete --exclude .git --exclude target --exclude .nix-deps "
            f"{fedimint_src}/ {fm_copy}/", work)
    elif not fm_copy.exists():
        shutil.copytree(store_src, fm_copy, symlinks=True)
        run(f"chmod -R u+w {fm_copy}", work)
    patch_fedimint(fm_copy)
    # The dev shell relinks .nix-deps on entry, so relink inside the build shell.
    target = work / f"target-{commit}"
    build = (
        f"ln -sfn {fm_copy} .nix-deps/fedimint && "
        f"CARGO_TARGET_DIR={target} cargo build --release -p mg --bin fleet-manager"
    )
    link = tree / ".nix-deps" / "fedimint"
    link.unlink()
    link.symlink_to(fm_copy)
    patch_mg(tree)
    if os.environ.get("LAB_IROH"):
        patch_iroh(tree, Path(os.environ["LAB_IROH"]).resolve())
    if os.environ.get("LAB_IROH035"):
        # Build against an iroh-fedimint 0.35 checkout, such as a fork branch.
        cargo = tree / "Cargo.toml"
        iroh035 = Path(os.environ["LAB_IROH035"]).resolve()
        text = cargo.read_text()
        old = 'git = "https://github.com/fedibtc/iroh", branch = "roboman/iroh-fedimint-0.35-rtt-actor-leak"'
        for crate, path in (("iroh-base", "iroh-base"), ("iroh-fedimint", "iroh"), ("iroh-relay", "iroh-relay")):
            line = f"{crate} = {{ {old} }}"
            assert line in text, line
            text = text.replace(line, f'{crate} = {{ path = "{iroh035 / path}" }}')
        cargo.write_text(text)
    if os.environ.get("LAB_NOQ_PROTO"):
        # Build against a noq-proto checkout, such as one with a changed ACK policy.
        cargo = tree / "Cargo.toml"
        noq = Path(os.environ["LAB_NOQ_PROTO"]).resolve()
        cargo.write_text(cargo.read_text().replace(
            "[patch.crates-io]\n", f'[patch.crates-io]\nnoq-proto = {{ path = "{noq}" }}\n', 1))
    run(f"nix develop -c bash -c '{build}'", tree)
    out = work / f"fleet-manager-{variant}"
    tmp = out.with_suffix(".tmp")
    shutil.copy(target / "release" / "fleet-manager", tmp)
    tmp.replace(out)
    print(out)


if __name__ == "__main__":
    main()
