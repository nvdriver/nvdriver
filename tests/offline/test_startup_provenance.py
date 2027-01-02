"""Synthetic log fixtures, not physical GPU observations."""
import sys
from pathlib import Path
import unittest
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from parse_startup_provenance import parse

PREFIX = "[ 42.5] nvidia_rs 0000:0d:00.0: "
D = "ab" * 32

def lines(gmc=0):
    version = "620.73.04" if gmc else "580.178.04"
    records = ["provenance v1 begin attempt=10 generation=7",
               f"provenance v1 staged attempt=10 role=0 version={version} size=256 sha256={D}"]
    if gmc:
        records.append(f"provenance v1 staged attempt=10 role=1 version=620.73.04 size=64 sha256={D}")
    records += [
        "ga10x: provenance v1 identity (attempt, chip, product, subsystem) a 193 10de2705 10de0000",
        f"ga10x: provenance v1 revisions (attempt, boot42 revisions, pci rev, gmc) a 101 a1 {gmc}",
        "ga10x: provenance v1 engine report (attempt, caps0, caps1, caps2) a 400 0 1",
        "ga10x: provenance v1 memory (attempt, fb bytes, heap base, heap limit) a 400000000 10000 3ffffff00",
        "ga10x: provenance v1 bars (attempt, bar0 bytes, bar1 bytes, bar2 bytes) a 1000000 10000000 2000000",
        "ga10x: provenance v1 limits (attempt, pma bytes, max user va, split vas) a 0 ffffffff 1"]
    return [PREFIX + x for x in records]

def lines_v2(fmc=False):
    records = [x.replace("provenance v1", "provenance v2") for x in lines(1)]
    roles = [0] if fmc else list(range(4))
    aux = [PREFIX + f"provenance v2 auxiliary attempt=10 role={r} source={2 if r == 3 else 0} size=128 sha256={D}" for r in roles]
    return [records[0], *aux, *records[1:3],
            PREFIX + f"ga10x: provenance v2 auxiliary set (attempt, required roles, reserved, reserved) a {1 if fmc else 15:x} 0 0", *records[3:]]

def lines_v3():
    records = [x.replace("provenance v2", "provenance v3") for x in lines_v2()]
    i = next(i for i, x in enumerate(records) if "identity (attempt" in x)
    records.insert(i, PREFIX + f"provenance v3 catalog attempt=10 sha256={D}")
    records.append(PREFIX + "ga10x: provenance v3 power limit (attempt, policy, mw, reserved) a 8 34750 0")
    for first in range(0, 64, 8):
        records.append(PREFIX + f"ga10x: provenance v3 runlists (attempt, first engine, valid mask, values) a {first:x} 1 2")
    records += [PREFIX + "ga10x: provenance v3 policy (attempt, stubbed ce, class db, display fused off) a 0 1 0",
                PREFIX + "ga10x: provenance v3 telemetry (attempt, channels, slowdown c, shutdown c) a 3 55 64"]
    return records

def lines_v4(tu=False):
    records = [x.replace("provenance v3", "provenance v4") for x in lines_v3()]
    i = next(i for i,x in enumerate(records) if "auxiliary set" in x)
    roles = [4,5,6] if tu else [4,5]
    records[i:i] = [PREFIX + f"provenance v4 auxiliary attempt=10 role={r} source={0 if r == 6 else 2} size=128 sha256={D}" for r in roles]
    records[i+len(roles)] = records[i+len(roles)].replace("a f 0 0", "a 7f 0 0" if tu else "a 3f 0 0")
    i = next(i for i,x in enumerate(records) if "power limit" in x)
    records[i:i] = [
        PREFIX + f"ga10x: provenance v4 security (attempt, descriptor version, rom offset, generic loader) a {2 if tu else 3} 100 {int(tu)}",
        PREFIX + "ga10x: provenance v4 carveout fb (attempt, fb size, vga addr, vga size) a 400000000 3fff00000 100000",
        PREFIX + "ga10x: provenance v4 carveout frts (attempt, frts addr, frts size, reserved) a 3ffe00000 100000 0",
        PREFIX + "ga10x: provenance v4 carveout wpr (attempt, wpr addr, wpr size, reserved) a 3f0000000 e00000 0",
        PREFIX + "ga10x: provenance v4 carveout heap (attempt, heap addr, heap size, reserved) a 3f0100000 800000 0",
    ]
    return records

def lines_v5(tu=False):
    records = [x.replace("provenance v4", "provenance v5") for x in lines_v4(tu)]
    i = next(i for i,x in enumerate(records) if "power limit" in x)
    records.insert(i, PREFIX + "ga10x: provenance v5 prestart (attempt, policy version, selection bits, reserved) a 1 a 0")
    records.append(PREFIX + "ga10x: provenance v5 poststart (attempt, reserved, reserved, reserved) a 0 0 0")
    return records

class ProvenanceTests(unittest.TestCase):
    def test_legacy_and_gmc_roles(self):
        for gmc in [0, 1]:
            row, = parse("\n".join(lines(gmc)))
            self.assertTrue(row["capture_complete"])
            self.assertEqual(row["attempt"], 10)
            self.assertEqual(row["facts"]["identity"][0], 0x193)
            self.assertEqual(len(row["firmware"]), 1 + gmc)
            self.assertNotIn("board_limits_digest", row)

    def test_incomplete_digest_and_auxiliary(self):
        records = lines(1)
        records.pop(2)
        records[1] = records[1].replace("sha256=" + D, "digest_error=-12")
        row, = parse("\n".join(records))
        self.assertFalse(row["capture_complete"])
        self.assertEqual(set(row["missing_or_inconsistent"]), {"firmware role 1", "firmware role 0 digest"})

    def test_missing_begin_and_duplicate_records(self):
        for records in [lines()[1:], lines()+lines()[:1], lines()+lines()[-1:]]:
            with self.assertRaises(ValueError):
                parse("\n".join(records))

    def test_duplicate_attempt_across_devices_is_ambiguous(self):
        one = lines()
        other = [x.replace("0d:00.0", "0e:00.0") for x in lines(1)]
        with self.assertRaisesRegex(ValueError, "duplicate attempt"):
            parse("\n".join([one[0], other[0], *other[1:], *one[1:]]))

    def test_interleaved_different_devices(self):
        one = lines()
        two = [x.replace("0d:00.0", "0e:00.0").replace("attempt=10", "attempt=11")
               .replace(") a ", ") b ") for x in lines(1)]
        rows = parse("\n".join([one[0], two[0], *two[1:], *one[1:]]))
        self.assertEqual(len(rows), 2)
        self.assertTrue(all(r["capture_complete"] for r in rows))

    def test_interleaved_attempts_on_same_device_keep_missing_markers_separate(self):
        first = lines()
        second = [line.replace("attempt=10", "attempt=11").replace(") a ", ") b ")
                  for line in lines(1)]
        records = [first[0], second[0], *first[2:], *second[1:]]
        old, new = parse("\n".join(records))
        self.assertEqual((old["bdf"], new["bdf"]), ("0000:0d:00.0", "0000:0d:00.0"))
        self.assertEqual((old["attempt"], new["attempt"]), (10, 11))
        self.assertFalse(old["capture_complete"])
        self.assertEqual(old["missing_or_inconsistent"], ["firmware role 0"])
        self.assertEqual(old["firmware"], {})
        self.assertTrue(new["capture_complete"])
        self.assertEqual(set(new["firmware"]), {"0", "1"})

    def test_v2_duplicate_and_reverse_order_distinct_ids(self):
        first = lines_v2()
        duplicate = [x.replace("0d:00.0", "0e:00.0") for x in first]
        with self.assertRaisesRegex(ValueError, "duplicate attempt"):
            parse("\n".join([duplicate[0], first[0], *first[1:], *duplicate[1:]]))
        distinct = [x.replace("attempt=10", "attempt=11").replace(") a ", ") b ")
                    for x in duplicate]
        rows = parse("\n".join([distinct[0], first[0], *first[1:], *distinct[1:]]))
        self.assertEqual({r["attempt"] for r in rows}, {10, 11})
        self.assertTrue(all(r["capture_complete"] for r in rows))

    def test_bad_values_and_unknown_record(self):
        for records in [
            lines()[:-1] + [lines()[-1].replace(" ffffffff 1", " ffffffff 2")],
            lines() + [PREFIX + "provenance v1 unsupported"],
            lines()[:1] + [lines()[1].replace(D, "0"*64)],
        ]:
            with self.assertRaises(ValueError):
                parse("\n".join(records))

    def test_out_of_order_auxiliary_or_staging_after_facts(self):
        records = lines(1)
        for altered in ([records[0], records[2], records[1], *records[3:]],
                        [records[0], *records[3:], records[1], records[2]]):
            with self.assertRaisesRegex(ValueError, "out-of-order"):
                parse("\n".join(altered))

    def test_unrelated_log_lines_preserve_results_and_error_locations(self):
        noise = ["boot: initializing", PREFIX + "firmware loaded", "unrelated provenance v2"]
        for records in (lines(), lines_v2()):
            self.assertEqual(parse("\n".join(noise + records)), parse("\n".join(records)))
        with self.assertRaisesRegex(ValueError, "line 4: malformed provenance"):
            parse("\n".join(noise + ["nvidia_rs broken: provenance v2 begin"]))

    def test_truncated_record_is_not_silently_ignored(self):
        for tail in (PREFIX + "provenance v1 ", PREFIX + "provenance v1", "nvidia_rs broken: provenance v1 begin"):
            with self.assertRaisesRegex(ValueError, "malformed provenance"):
                parse("\n".join(lines() + [tail]))

    def test_auxiliary_sets_and_missing_hashes(self):
        for fmc in (False, True):
            row, = parse("\n".join(lines_v2(fmc)))
            self.assertTrue(row["capture_complete"])
            self.assertEqual(row["format"], 2)
            self.assertEqual(len(row["auxiliary"]), 1 if fmc else 4)
        records = lines_v2()
        for altered in (records[:1] + records[2:],
                        [x for x in records if "auxiliary set" not in x],
                        [x.replace("sha256="+D, "digest_error=-12") if "auxiliary attempt" in x else x for x in records]):
            row, = parse("\n".join(altered))
            self.assertFalse(row["capture_complete"])

    def test_auxiliary_rejects_wrong_source_and_mixed_versions(self):
        records = lines_v2()
        for altered in ([x.replace("role=3 source=2", "role=3 source=0") for x in records],
                        records + [records[1]], [records[0].replace("v2", "v1"), *records[1:]]):
            with self.assertRaises(ValueError):
                parse("\n".join(altered))

    def test_catalog_and_topology_capture(self):
        records = lines_v3()
        row, = parse("\n".join(records))
        self.assertTrue(row["capture_complete"])
        self.assertEqual(row["catalog"]["sha256"], D)
        self.assertEqual(len(row["extended"]["runlists"]), 8)
        self.assertEqual(row["extended"]["power_limit"], [8, 0x34750, 0])
        # Missing power is an unknown observation, not proof of zero watts.
        row, = parse("\n".join(x for x in records if "power limit" not in x))
        self.assertTrue(row["capture_complete"])
        self.assertNotIn("power_limit", row["extended"])
        with self.assertRaisesRegex(ValueError, "extended facts precede initial observation"):
            parse("\n".join(x for x in records if "catalog attempt" not in x))
        row, = parse("\n".join(x.replace("sha256=" + D, "digest_error=-12") if "catalog attempt" in x else x for x in records))
        self.assertFalse(row["capture_complete"])
        for field in ("first engine, valid mask, values) a 38", "stubbed ce", "slowdown c"):
            with self.subTest(field=field):
                row, = parse("\n".join(x for x in records if field not in x))
                self.assertFalse(row["capture_complete"])

    def test_catalog_and_topology_reject_malformed(self):
        records = lines_v3()
        for altered in (records + [records[-1]],
                        records + [PREFIX + "provenance v6 begin attempt=1 generation=1"],
                        [x.replace("values) a 38 1 2", "values) a 38 0 2") for x in records],
                        [x.replace("display fused off) a 0 1 0", "display fused off) a 0 2 0") for x in records]):
            with self.assertRaises(ValueError):
                parse("\n".join(altered))

    def test_v4_security_regions_and_geometry_required(self):
        for tu in (False, True):
            records = lines_v4(tu)
            if tu:
                records = [x.replace("a 193 ", "a 162 ") for x in records]
            row, = parse("\n".join(records))
            self.assertTrue(row["capture_complete"], row["missing_or_inconsistent"])
            self.assertEqual(len(row["auxiliary"]), 7 if tu else 6)
            for label in ("role=4 ", "role=5 ", "security (", "carveout wpr"):
                row, = parse("\n".join(x for x in records if label not in x))
                self.assertFalse(row["capture_complete"])
        tu_records = [x.replace("a 193 ", "a 162 ") for x in lines_v4(True)]
        row, = parse("\n".join(x for x in tu_records if "role=6 " not in x))
        self.assertFalse(row["capture_complete"])
        self.assertIn("auxiliary role 6", row["missing_or_inconsistent"])
        with self.assertRaisesRegex(ValueError, "invalid auxiliary source"):
            parse("\n".join(x.replace("role=6 source=0","role=6 source=2") for x in lines_v4(True)))

    def test_fwsec_descriptor_must_match_generic_loader(self):
        for capture in (lines_v4, lines_v5):
            for tu, old, new in ((False, "3 100 0", "2 100 0"), (True, "2 100 1", "3 100 1")):
                with self.subTest(capture=capture.__name__, tu=tu):
                    records = [x.replace(old, new) if "security (" in x else x for x in capture(tu)]
                    if tu:
                        records = [x.replace("a 193 ", "a 162 ") for x in records]
                    with self.assertRaisesRegex(ValueError, "invalid FWSEC descriptor selection"):
                        parse("\n".join(records))

    def test_v4_fmc_keeps_only_applicable_auxiliary_inputs(self):
        records = [x.replace("provenance v3", "provenance v4") for x in lines_v3()]
        records = [x for x in records if not any(f"auxiliary attempt=10 role={r} " in x for r in (1,2,3))]
        records = [x.replace("a f 0 0", "a 1 0 0") if "auxiliary set" in x else
                   x.replace("a 193 ", "a 1b2 ") for x in records]
        row, = parse("\n".join(records))
        self.assertTrue(row["capture_complete"], row["missing_or_inconsistent"])
        self.assertEqual(set(row["auxiliary"]), {"0"})
        self.assertNotIn("security", row["extended"])

    def test_policy_v2_ga100_bit_and_old_policy_compatibility(self):
        records = lines_v5()
        def changed(chip, version, bits):
            return [x.replace("a 193 ", f"a {chip:x} ") if "identity (attempt" in x else
                    x.replace("a 1 a 0", f"a {version} {bits:x} 0") if "prestart (" in x else x
                    for x in lines_v5(chip == 0x170 or chip >> 4 == 0x16)]
        old, = parse("\n".join(records))
        new, = parse("\n".join(changed(0x193, 2, 0xa)))
        self.assertTrue(new["capture_complete"])
        self.assertNotEqual(old["prestart_sha256"], new["prestart_sha256"])
        ga100, = parse("\n".join(changed(0x170, 2, 0x1a)))
        self.assertTrue(ga100["capture_complete"])
        self.assertEqual(ga100["prestart"], {"policy_version": 2, "selection_bits": 0x1a})
        for chip, version, bits in [(0x162, 2, 0xe), (0x170, 1, 0xe)]:
            row, = parse("\n".join(changed(chip, version, bits)))
            self.assertTrue(row["capture_complete"])
        for chip,version,bits in [(0x170,2,0x1e),(0x162,2,0xa),(0x170,2,0xa),(0x193,2,0x1a),(0x170,2,0x18),(0x170,1,0x1a),(0x193,2,0x2a)]:
            with self.assertRaises(ValueError):
                parse("\n".join(changed(chip,version,bits)))

    def test_v5_rejects_ada_claiming_fmc(self):
        records = [x.replace("a 3f 0 0", "a 1 0 0") for x in lines_v5()
                   if not any(k in x for k in ("security (", "carveout ", "auxiliary attempt=10 role=1 ",
                                               "role=2 ", "role=3 ", "role=4 ", "role=5 "))]
        row, = parse("\n".join(records))
        self.assertFalse(row["prestart_complete"])
        self.assertFalse(row["capture_complete"])
        self.assertNotIn("prestart_sha256", row)

    def test_v5_separates_prestart_from_poststart(self):
        records = lines_v5()
        full, = parse("\n".join(records))
        self.assertTrue(full["capture_complete"],full["missing_or_inconsistent"])
        no_marker, = parse("\n".join(records[:-1]))
        self.assertTrue(no_marker["prestart_complete"])
        self.assertFalse(no_marker["capture_complete"])
        self.assertTrue(full["prestart_complete"])
        i = next(i for i,x in enumerate(records) if "prestart (" in x)
        partial, = parse("\n".join(records[:i+1]))
        self.assertTrue(partial["prestart_complete"])
        self.assertFalse(partial["capture_complete"])
        self.assertEqual(partial["prestart_sha256"], full["prestart_sha256"])
        changed, = parse("\n".join(x.replace("a 3 55 64","a 3 56 64") if "slowdown c" in x else x for x in records))
        self.assertEqual(changed["prestart_sha256"],full["prestart_sha256"])
        changed, = parse("\n".join(x.replace("a 1 a 0","a 1 b 0") if "prestart (" in x else x for x in records))
        self.assertNotEqual(changed["prestart_sha256"],full["prestart_sha256"])

    def test_v5_rejects_wrong_phase_and_incomplete_selection(self):
        records = lines_v5()
        i = next(i for i,x in enumerate(records) if "prestart (" in x)
        for altered in (records[:i]+records[i+1:], records[:i]+[records[i+1],records[i]]+records[i+2:],
                        records[:i]+[records[i].replace("a 1 a 0","a 1 2 0")]+records[i+1:]):
            with self.assertRaises(ValueError):
                parse("\n".join(altered))
        power = next(x for x in records if "power limit" in x)
        with self.assertRaisesRegex(ValueError, "observation outside its startup phase"):
            parse("\n".join([x for x in records if x != power] + [power]))
        row, = parse("\n".join(x for x in records if "carveout wpr" not in x))
        self.assertFalse(row["prestart_complete"])
        self.assertFalse(row["capture_complete"])
        row, = parse("\n".join(x.replace("a 1 a 0","a 1 8 0") if "prestart (" in x else x for x in records))
        self.assertFalse(row["capture_complete"])

    def test_inconsistent_release(self):
        records = lines(1)
        records[2] = records[2].replace("620.73.04", "620.85.02")
        row, = parse("\n".join(records))
        self.assertFalse(row["capture_complete"])

    def test_digest_error_cannot_be_zero(self):
        for marker in (" staged ", " auxiliary "):
            with self.subTest(record=marker.strip()):
                records = lines_v2()
                index = next(i for i, record in enumerate(records) if marker in record)
                records[index] = records[index].replace("sha256=" + D, "digest_error=-0")
                with self.assertRaisesRegex(ValueError, "unrecognized provenance record"):
                    parse("\n".join(records))

if __name__ == "__main__":
    unittest.main()
