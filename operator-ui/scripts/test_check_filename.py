from __future__ import annotations

import unittest

from check_filename import filename_problem


class FilenameProblem(unittest.TestCase):
    def test_accepts(self) -> None:
        for path in (
            "apps/mg/src/features/seats/components/seat-table/SeatTable.tsx",
            "apps/mg/src/features/seats/__tests__/SeatTable.test.tsx",
            "packages/shared-ui/src/hooks/useCheckout.ts",
            "packages/shared-ui/src/hooks/useCheckout.tsx",
            "src/app/[seatId]/(group)/@slot/page.tsx",
            "src/index.ts",
            "apps/mg/vite.config.ts",
            "src/Weird_Folder/types.d.ts",
            "e2e/mg/live-writes.spec.ts",
            "src/checkout-with-valid-cart.e2e.ts",
            "docs/Some_Notes.md",
        ):
            with self.subTest(path):
                self.assertIsNone(filename_problem(path))

    def test_rejects_with_a_better_name(self) -> None:
        for path, better in {
            "src/seat-table.tsx": "PascalCase: SeatTable.tsx",
            "src/useful_thing.test.tsx": "PascalCase: UsefulThing.tsx",
            "src/seat-price.ts": "camelCase: seatPrice.ts",
            "src/SeatPrice.test.ts": "camelCase: seatPrice.ts",
            "src/SeatTable/SeatTable.tsx": "folder 'SeatTable' must be kebab-case: seat-table",
            "src/seat_table/price.ts": "folder 'seat_table' must be kebab-case: seat-table",
            "e2e/liveWrites.spec.ts": "e2e specs are kebab-case",
        }.items():
            with self.subTest(path):
                self.assertIn(better, filename_problem(path) or "")


if __name__ == "__main__":
    unittest.main()
