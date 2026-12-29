#!/usr/bin/env python3
"""Tests what entrypoint.sh passes to the daemon, with a stub in the daemon's place.

Usage: packages/fleet-manager/test_entrypoint.py
"""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ENTRYPOINT = Path(__file__).resolve().parent / "entrypoint.sh"
STUB = """#!/usr/bin/env bash
printf '%s\\n' "$@"
"""
CORE = {
    "FLEET_MANAGER_BITCOIND_URL": "http://bitcoin:8332",
    "FLEET_MANAGER_BITCOIND_USERNAME": "operator",
    "FLEET_MANAGER_BITCOIND_PASSWORD": "test-password",
}
ESPLORA = "https://mempool.space/api"


def start(**settings: str) -> subprocess.CompletedProcess[str]:
    """Runs the entrypoint with these settings only; stdout is the daemon's
    arguments, one per line."""
    env = {name: value for name, value in os.environ.items() if not name.startswith("FLEET_MANAGER_")}
    with tempfile.TemporaryDirectory() as folder:
        stub = Path(folder, "fleet-manager")
        stub.write_text(STUB)
        stub.chmod(0o755)
        env.update(settings, PATH=f"{folder}:{env['PATH']}")
        return subprocess.run([str(ENTRYPOINT)], env=env, check=False, capture_output=True, text=True)


class Entrypoint(unittest.TestCase):
    def arguments(self, **settings: str) -> list[str]:
        result = start(**settings)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_production_has_core_and_no_esplora(self) -> None:
        arguments = self.arguments(FLEET_MANAGER_MANIFOLD_ENVIRONMENT="production", **CORE)
        self.assertEqual(
            arguments,
            [
                "serve",
                *("--data-dir", "/data"),
                *("--manifold-environment", "production"),
                *("--bitcoind-url", "http://bitcoin:8332"),
                *("--bitcoind-username", "operator"),
                "--bitcoind-password=test-password",
            ],
        )

    def test_password_may_begin_with_a_hyphen(self) -> None:
        # clap takes a value like this only in the form --option=value.
        settings = {**CORE, "FLEET_MANAGER_BITCOIND_PASSWORD": "-leading-hyphen-password"}
        arguments = self.arguments(FLEET_MANAGER_MANIFOLD_ENVIRONMENT="development", **settings)
        self.assertIn("--bitcoind-password=-leading-hyphen-password", arguments)

    def test_esplora_comes_on_top_of_core(self) -> None:
        core = self.arguments(FLEET_MANAGER_MANIFOLD_ENVIRONMENT="production", **CORE)
        both = self.arguments(
            FLEET_MANAGER_MANIFOLD_ENVIRONMENT="production", FLEET_MANAGER_ESPLORA_URL=ESPLORA, **CORE
        )
        self.assertEqual(both, [*core, "--esplora-url", ESPLORA])

    def test_esplora_does_not_replace_core(self) -> None:
        result = start(FLEET_MANAGER_MANIFOLD_ENVIRONMENT="production", FLEET_MANAGER_ESPLORA_URL=ESPLORA)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FLEET_MANAGER_BITCOIND_URL", result.stderr)
        self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
