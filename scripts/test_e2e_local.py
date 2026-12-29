import unittest

from e2e_local import cargo_profile


class CargoProfile(unittest.TestCase):
    def test_the_default_builds_into_debug(self) -> None:
        for name in ("", "dev", "debug"):
            self.assertEqual(cargo_profile(name), ([], [], "debug"))

    def test_another_profile_is_cargos_and_not_nextests(self) -> None:
        # .config/nextest.toml has only the default profile.
        self.assertEqual(cargo_profile("ci"), (["--profile", "ci"], ["--cargo-profile", "ci"], "ci"))


if __name__ == "__main__":
    unittest.main()
