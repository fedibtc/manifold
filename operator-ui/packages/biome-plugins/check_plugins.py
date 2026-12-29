#!/usr/bin/env python3
"""Tests the GritQL plugins in this folder with the real biome.

Usage: pnpm plugin:test   (after `pnpm install`; takes the arguments of unittest)

Not named test_*.py: CI runs those without node_modules.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PLUGINS = Path(__file__).resolve().parent
OPERATOR_UI = PLUGINS.parents[1]
FIXTURES = PLUGINS / "__fixtures__"
LOCAL_BIOME = OPERATOR_UI / "node_modules" / ".bin" / "biome"
BIOME = str(LOCAL_BIOME) if LOCAL_BIOME.exists() else shutil.which("biome")


class PluginTest(unittest.TestCase):
    """Runs biome in an empty folder, with nothing but one plugin."""

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.sandbox = Path(folder.name)

    def write_config(self, config: dict) -> None:
        (self.sandbox / "biome.json").write_text(json.dumps(config))

    def biome(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        assert BIOME is not None
        return subprocess.run(
            [BIOME, *arguments], cwd=self.sandbox, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True
        )


class SiblingBlankLine(PluginTest):
    def configure(self, **formatter: str) -> None:
        name = "jsx-sibling-blank-line.grit"
        shutil.copy(PLUGINS / name, self.sandbox)
        self.write_config(
            {
                "formatter": {"indentStyle": "space", "indentWidth": 2, "lineWidth": 100, **formatter},
                "javascript": {"formatter": {"quoteStyle": "single", "trailingCommas": "none"}},
                "plugins": [{"path": f"./{name}", "includes": ["**/*.jsx", "**/*.tsx"]}],
            }
        )

    def check_fix(self, before: bytes, expected: bytes) -> None:
        file = self.sandbox / "case.tsx"
        file.write_bytes(before)
        self.biome("check", "--write", file.name)
        self.assertEqual(file.read_bytes().decode(), expected.decode())
        again = self.biome("check", file.name)
        self.assertEqual(again.returncode, 0, f"findings remain after the fix:\n{again.stdout}")

    def test_fixtures(self) -> None:
        self.configure()
        inputs = sorted(FIXTURES.glob("*.input.tsx"))
        self.assertTrue(inputs)
        for before in inputs:
            with self.subTest(before.name):
                expected = before.with_name(before.name.replace(".input.", ".expected."))
                self.check_fix(before.read_bytes(), expected.read_bytes())

    def test_crlf(self) -> None:
        # Not a fixture, because Git would change its line ends. Without lineEnding
        # the formatter would do the same and hide what the plugin wrote.
        self.configure(lineEnding="crlf")
        start = b"export const Crlf = () => (\r\n  <div>\r\n    <span>One</span>\r\n"
        end = b"    <span>Two</span>\r\n  </div>\r\n);\r\n"
        self.check_fix(start + end, start + b"\r\n" + end)


class ScreenQueryDisposition(PluginTest):
    """What matters is where the rule fires, so the same fixture goes to several paths."""

    def setUp(self) -> None:
        super().setUp()
        # With the `includes` of the real biome.json: a glob that starts at `apps/`
        # instead of `**/apps/` matches no file, and a copy here would hide that.
        config = json.loads((OPERATOR_UI / "biome.json").read_text())
        name = "screen-query-disposition.grit"
        plugin = next(entry for entry in config["plugins"] if isinstance(entry, dict) and entry["path"].endswith(name))
        target = self.sandbox / plugin["path"]
        target.parent.mkdir(parents=True)
        shutil.copy(PLUGINS / name, target)
        # No formatter and no other rules, so that every diagnostic is the plugin's.
        self.write_config(
            {
                "formatter": {"enabled": False},
                "linter": {"enabled": True, "rules": {"recommended": False}},
                "plugins": [plugin],
            }
        )

    def check(self, fixture: str, path: str, findings: int) -> None:
        file = self.sandbox / path
        file.parent.mkdir(parents=True)
        shutil.copy(FIXTURES / "screen-disposition" / fixture, file)
        result = self.biome("check", path)
        self.assertEqual(result.stdout.count("may not branch"), findings, result.stdout)
        self.assertEqual(result.returncode, 1 if findings else 0, result.stdout)
        if findings:
            self.assertIn(path, result.stdout)

    def test_screen_gated_on_is_error(self) -> None:
        self.check("gated-page.tsx", "apps/manifold-guardian/src/pages/gated/GatedPage.tsx", 1)

    def test_screen_rendering_through_the_surface(self) -> None:
        self.check("disposed-page.tsx", "apps/manifold-guardian/src/pages/disposed/DisposedPage.tsx", 0)

    def test_unit_test_of_a_screen(self) -> None:
        self.check("gated-page.tsx", "apps/manifold-guardian/src/pages/gated/__tests__/GatedPage.test.tsx", 0)

    def test_mutation_error_in_a_feature_component(self) -> None:
        path = "apps/manifold-guardian/src/features/offer/components/save-action/SaveAction.tsx"
        self.check("save-action.tsx", path, 0)

    def test_same_violation_in_a_feature_component(self) -> None:
        path = "apps/manifold-guardian/src/features/seats/components/seat-table/SeatTable.tsx"
        self.check("gated-page.tsx", path, 0)

    def test_screen_of_the_other_app_which_has_no_primitive(self) -> None:
        self.check("gated-page.tsx", "apps/liquidity-provider/src/pages/funds/FundsPage.tsx", 0)


if __name__ == "__main__":
    if BIOME is None:
        sys.exit("error: biome not found; run `pnpm install`")
    unittest.main()
