"""Offline tests for the data-only GP100 FBPA snapshot validator."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

from gp100_fbpa_snapshot import (  # noqa: E402
    FBPA_AMOUNT_BASE,
    FBPA_DISABLE_MASK,
    FBPA_PER_FBP,
    FBPA_STRIDE,
    FBP_COUNT,
    FBP_DISABLE_MASK,
    LTC_COUNT,
    LTC_DISABLE_BASE,
    SnapshotError,
    compare_and_validate,
    integer,
    load_serial,
    load_snapshot,
    validate,
)


def balanced() -> dict[int, int]:
    registers = {
        FBP_COUNT: 2,
        FBPA_PER_FBP: 2,
        LTC_COUNT: 2,
        FBP_DISABLE_MASK: 0,
        FBPA_DISABLE_MASK: 0,
        LTC_DISABLE_BASE: 0,
        LTC_DISABLE_BASE + 4: 0,
    }
    for fbpa in range(4):
        registers[FBPA_AMOUNT_BASE + fbpa * FBPA_STRIDE] = 4096
    return registers


class Gp100FbpaSnapshotTests(unittest.TestCase):
    def serial(self, blocks=1, mutate=None):
        registers = balanced()
        ordered = list(registers.items())
        notes = [(0x4C470080, len(ordered)), (0x4C470081, len(ordered)), (0x4C470082, 1)]
        notes += [(0x4D000000 | register, value) for register, value in ordered]
        notes += [(0x4E000000 | register, value) for register, value in ordered]
        lines = []
        for block in range(blocks):
            current = list(notes)
            if mutate is not None and block == blocks - 1:
                mutate(current)
            lines.extend(
                f"[ 1.0] nvidia_rs 0000:02:00.0: bringup note {code:08x} {value:08x}"
                for code, value in current
            )
        handle = tempfile.NamedTemporaryFile("w", encoding="utf-8", delete=False)
        handle.write("\n".join(lines))
        handle.close()
        self.addCleanup(Path(handle.name).unlink, missing_ok=True)
        return Path(handle.name)

    def test_matching_snapshots_sum_each_enabled_fbpa(self):
        first = balanced()
        result = compare_and_validate(first, dict(first))
        self.assertEqual(result["total_mib"], 16384)
        self.assertEqual(result["total_bytes"], 16384 << 20)
        self.assertEqual(
            (result["active_fbps"], result["active_fbpas"], result["active_ltcs"]),
            (2, 4, 4),
        )

    def test_disabled_fbp_and_fbpa_are_not_counted(self):
        registers = balanced()
        registers[FBP_DISABLE_MASK] = 1 << 1
        registers[FBPA_DISABLE_MASK] = 1 << 1
        result = validate(registers)
        self.assertEqual(result["total_mib"], 4096)
        self.assertEqual((result["active_fbps"], result["active_fbpas"]), (1, 1))

    def test_mixed_amounts_are_summed_without_assuming_a_sku(self):
        registers = balanced()
        amounts = (3072, 3072, 2048, 2048)
        for fbpa, amount in enumerate(amounts):
            registers[FBPA_AMOUNT_BASE + fbpa * FBPA_STRIDE] = amount
        self.assertEqual(validate(registers)["total_mib"], sum(amounts))

    def test_snapshot_mismatch_is_rejected_before_arithmetic(self):
        first = balanced()
        second = dict(first)
        second[FBPA_AMOUNT_BASE] += 1
        with self.assertRaisesRegex(SnapshotError, "snapshots differ at 0x0090020c"):
            compare_and_validate(first, second)

    def test_missing_or_invalid_required_values_are_rejected(self):
        cases = []
        missing = balanced()
        del missing[LTC_DISABLE_BASE]
        cases.append(missing)
        zero = balanced()
        zero[FBPA_AMOUNT_BASE] = 0
        cases.append(zero)
        all_ones = balanced()
        all_ones[FBPA_PER_FBP] = 0xFFFF_FFFF
        cases.append(all_ones)
        bad = balanced()
        bad[LTC_COUNT] = 0xBAD0_0000
        cases.append(bad)
        for registers in cases:
            with self.subTest(registers=registers), self.assertRaises(SnapshotError):
                validate(registers)

    def test_u32_bitset_geometry_is_enforced(self):
        for register, value in ((FBP_COUNT, 33), (LTC_COUNT, 33), (FBPA_PER_FBP, 17)):
            registers = balanced()
            registers[register] = value
            with self.subTest(register=register), self.assertRaises(SnapshotError):
                validate(registers)

    def test_serial_decodes_and_accepts_exact_duplicate_block(self):
        bdf, first, second = load_serial(self.serial(blocks=2))
        self.assertEqual(bdf, "0000:02:00.0")
        self.assertEqual(first, balanced())
        self.assertEqual(second, balanced())
        self.assertEqual(compare_and_validate(first, second)["total_mib"], 16384)

    def test_serial_fails_closed_on_count_status_truncation_and_changed_duplicate(self):
        mutations = (
            lambda notes: notes.__setitem__(0, (notes[0][0], notes[0][1] + 1)),
            lambda notes: notes.__setitem__(2, (notes[2][0], 0)),
            lambda notes: notes.pop(),
            lambda notes: notes.__setitem__(-1, (notes[-1][0], notes[-1][1] + 1)),
        )
        for mutate in mutations:
            with self.subTest(mutate=mutate), self.assertRaises(SnapshotError):
                load_serial(self.serial(blocks=2, mutate=mutate))

    def test_serial_rejects_mixed_bdf_and_orphaned_status(self):
        path = self.serial()
        text = path.read_text(encoding="utf-8")
        path.write_text(text.replace("0000:02:00.0", "0000:03:00.0", 1), encoding="utf-8")
        with self.assertRaisesRegex(SnapshotError, "multiple BDFs"):
            load_serial(path)

        path = self.serial()
        lines = path.read_text(encoding="utf-8").splitlines()
        path.write_text("\n".join(lines[1:]), encoding="utf-8")
        with self.assertRaisesRegex(SnapshotError, "orphaned"):
            load_serial(path)

    def test_serial_rejects_orphaned_records_and_ignores_unrelated_notes(self):
        path = self.serial(mutate=lambda notes: notes.append((0x4C000000, 0)))
        self.assertEqual(load_serial(path)[1], balanced())
        for record in (0x4D90020C, 0x4E90020C):
            with self.subTest(record=record):
                path = self.serial(mutate=lambda notes: notes.append((record, 0)))
                with self.assertRaisesRegex(SnapshotError, "orphaned serial snapshot record"):
                    load_serial(path)

    def test_json_rejects_duplicate_keys_and_invalid_utf8(self):
        cases = (
            (b'{"registers": {}, "registers": {}}', "duplicate JSON key"),
            (b'{"registers": {"0x022438": 1, "0x022438": 2}}', "duplicate JSON key"),
            (b'{"registers": {"0x022438": 1, "0x22438": 2}}', "duplicate normalized register"),
            (b'{"registers": {}, "note": "\xff"}', "cannot read"),
        )
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "snapshot.json"
            for data, error in cases:
                with self.subTest(data=data):
                    path.write_bytes(data)
                    with self.assertRaisesRegex(SnapshotError, error):
                        load_snapshot(path)

    def test_integer_rejects_float_instead_of_truncating(self):
        for value in (1.0, 1.9):
            with self.subTest(value=value), self.assertRaisesRegex(SnapshotError, "not an integer"):
                integer(value, "value")


if __name__ == "__main__":
    unittest.main()
