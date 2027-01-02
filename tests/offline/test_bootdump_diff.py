"""tools/bootdump_diff.py on synthetic captures (no hardware, no real dmesg).

Two captures that differ in one size field (WPRMETA sizeOfRadix3Elf) and one address
field (WPRMETA sysmemAddrOfRadix3Elf, GSPARGS sharedMemPhysAddr, LIBOSARGS pa): the diff
must mark the address fields as `addr` without counting them, and report the size field
as DIFF.
"""
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parents[2] / "tools" / "bootdump_diff.py"
sys.path.insert(0, str(TOOL.parent))
import bootdump_diff  # noqa: E402


def put(buf, off, value, size=8):
    buf[off:off + size] = value.to_bytes(size, "little")


def wprmeta(radix3_addr, radix3_size):
    b = bytearray(256)
    put(b, 0, 0xdc3aae21371a60b3)
    put(b, 8, 1)
    put(b, 16, radix3_addr)
    put(b, 24, radix3_size)
    put(b, 160, 0x100000)
    return b


def gspargs(shared_pa):
    b = bytearray(200)
    put(b, 0, 0x4d, 4)
    put(b, 4, 200, 2)
    put(b, 16 + 8, shared_pa)
    put(b, 16 + 16, 0x1000)
    put(b, 16 + 24, 0x41000)
    put(b, 16 + 52, 0x40, 4)
    return b


def id8(name):
    """The LibOS id as the driver packs it (ga10x_gsp.rs `libos_id8`): ASCII big-endian in an integer."""
    return int.from_bytes(name, "big")


def libosargs(pa):
    b = bytearray(32 * 3)  # two entries and the zero terminator
    put(b, 0, id8(b"LOGINIT"))
    put(b, 8, pa)
    put(b, 16, 0x10000)
    b[24] = 1
    b[25] = 2
    put(b, 32, id8(b"LOGINTR"))
    put(b, 40, pa + 0x10000)
    put(b, 48, 0x10000)
    return b


def blob_lines(prefix, tag, data, stamp):
    return ["[%9.6f] %s %s %d %s" % (stamp + i / 1e6, prefix, tag, off,
                                     " ".join("%02x" % v for v in data[off:off + 16]))
            for i, off in enumerate(range(0, len(data), 16))]


def padded_blob_lines(prefix, tag, data, stamp):
    """As the stock printer: every line has 16 bytes, the last one zero-padded."""
    return blob_lines(prefix, tag, bytes(data) + bytes(-len(data) % 16), stamp)


def capture(prefix, radix3_addr, radix3_size, shared_pa, libos_pa):
    lines = ["[    0.000001] unrelated kernel line"]
    lines += blob_lines(prefix, "WPRMETA", wprmeta(radix3_addr, radix3_size), 10.0)
    lines += blob_lines(prefix, "GSPARGS", gspargs(shared_pa), 10.1)
    lines += ["[   10.200000] %s LIBOSARGS.count = 0x2" % prefix]
    lines += blob_lines(prefix, "LIBOSARGS", libosargs(libos_pa), 10.21)
    lines += ["[   10.300001] %s LIBOSLOG idx=0 id8=0x0 size=0x10 pa=0x0" % prefix]
    return "\n".join(lines) + "\n"


class BootdumpDiffTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.stock = Path(self.tmp.name) / "stock.txt"
        self.ours = Path(self.tmp.name) / "ours.txt"
        self.stock.write_text(capture("NVRS-STOCKDUMP", 0x1000, 0x2000, 0xaa000, 0xbb000))
        self.ours.write_text(capture("NVRS-OURDUMP", 0x9000, 0x2400, 0xcc000, 0xdd000))

    def run_tool(self, *args):
        return subprocess.run([sys.executable, str(TOOL), *args],
                              capture_output=True, text=True, timeout=60)

    def line(self, out, name):
        hits = [ln for ln in out.splitlines() if " %s " % name in ln]
        self.assertTrue(hits, "no line for %s in:\n%s" % (name, out))
        return hits[0]

    def test_marks_addr_and_reports_size_mismatch(self):
        r = self.run_tool(str(self.stock), str(self.ours))
        self.assertEqual(r.returncode, 0, r.stderr)
        out = r.stdout
        addr = self.line(out, "sysmemAddrOfRadix3Elf")
        self.assertIn("addr (differs, expected)", addr)
        self.assertIn("0x0000000000001000", addr)
        self.assertIn("0x0000000000009000", addr)
        size = self.line(out, "sizeOfRadix3Elf")
        self.assertIn("DIFF", size)
        self.assertIn("0x0000000000002000", size)
        self.assertIn("0x0000000000002400", size)
        self.assertIn("addr (differs, expected)", self.line(out, "msgq.sharedMemPhysAddr"))
        self.assertIn("match", self.line(out, "frtsSize"))
        self.assertIn("match", self.line(out, "msgq.pageTableEntryCount"))
        # Both LIBOS entries are found, the pa differs as an address, ids are shown as text.
        self.assertIn("entry count: 2 (match)", out)
        self.assertIn('"LOGINIT"', out)
        self.assertIn("summary: ", out)
        self.assertIn("1 DIFF", out)
        self.assertIn("0 missing", out)

    def test_identical_captures_have_no_diff(self):
        self.ours.write_text(capture("NVRS-OURDUMP", 0x1000, 0x2000, 0xaa000, 0xbb000))
        r = self.run_tool(str(self.stock), str(self.ours), "--scalars")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("0 addr differences (expected), 0 DIFF, 0 missing", r.stdout)
        self.assertIn("LIBOSARGS.count", r.stdout)

    def test_custom_prefix_and_missing_tag(self):
        text = self.ours.read_text().replace("NVRS-OURDUMP", "X-DUMP")
        text = "\n".join(ln for ln in text.splitlines() if " GSPARGS " not in ln) + "\n"
        self.ours.write_text(text)
        r = self.run_tool(str(self.stock), str(self.ours), "--prefix-ours", "X-DUMP")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("ours: tag GSPARGS not found", r.stdout)
        self.assertIn("MISSING", r.stdout)

    def test_padded_and_short_last_lines_are_the_same_structure(self):
        # GSPARGS is 200 bytes: stock prints 13 lines, the last one padded to 16 bytes; ours stops at the 8th byte
        stock = (padded_blob_lines("NVRS-STOCKDUMP", "WPRMETA", wprmeta(0x1000, 0x2000), 10.0)
                 + padded_blob_lines("NVRS-STOCKDUMP", "GSPARGS", gspargs(0xaa000), 10.1))
        ours = (blob_lines("NVRS-OURDUMP", "WPRMETA", wprmeta(0x9000, 0x2000), 10.0)
                + blob_lines("NVRS-OURDUMP", "GSPARGS", gspargs(0xcc000), 10.1))
        self.assertEqual(len(stock[-1].split()), 4 + 16)
        self.assertEqual(len(ours[-1].split()), 4 + 8)
        self.stock.write_text("\n".join(stock) + "\n")
        self.ours.write_text("\n".join(ours) + "\n")
        out = self.run_tool(str(self.stock), str(self.ours)).stdout
        self.assertNotIn("reassembled", out)
        self.assertIn("2 addr differences (expected), 0 DIFF", out)
        # a pad that is not zero is not padding
        dump = bootdump_diff.parse_dump(blob_lines("P", "GSPARGS", gspargs(1) + b"\0" * 7 + b"\x01", 1.0), "P")
        self.assertEqual(len(bootdump_diff.without_line_padding(dump.blob("GSPARGS"), 200)), 208)
        ours[-1] = blob_lines("NVRS-OURDUMP", "GSPARGS", gspargs(0xcc000) + b"\0" * 7 + b"\x01", 10.1)[-1]
        self.ours.write_text("\n".join(ours) + "\n")
        out = self.run_tool(str(self.stock), str(self.ours)).stdout
        self.assertIn("ours: 208 bytes reassembled (expected 200)", out)
        self.assertIn("2 addr differences (expected), 1 DIFF", out)
        # nor is a zero in our dump, whose printer does not pad
        ours[-1] = blob_lines("NVRS-OURDUMP", "GSPARGS", gspargs(0xcc000) + b"\0" * 8, 10.1)[-1]
        self.ours.write_text("\n".join(ours) + "\n")
        out = self.run_tool(str(self.stock), str(self.ours)).stdout
        self.assertIn("ours: 208 bytes reassembled (expected 200)", out)

    def test_layout_comes_from_the_release_facts(self):
        wpr, wpr_size = bootdump_diff.wprmeta_table(bootdump_diff.load_facts("620.73.04"))
        args, args_size = bootdump_diff.gspargs_table(bootdump_diff.load_facts("620.73.04"))
        old, old_size = bootdump_diff.gspargs_table(bootdump_diff.load_facts("615.71.09"))
        for fields, size in ((wpr, wpr_size), (args, args_size), (old, old_size)):
            pos = 0
            for off, _, width, _ in fields:  # every byte is in exactly one field
                self.assertEqual(off, pos)
                pos += width
            self.assertEqual(pos, size)
        self.assertEqual((wpr_size, args_size, old_size), (256, 200, 184))
        self.assertIn((184, "ctxswDumpArgs.radix3", 8, True), args)
        self.assertFalse([f for f in old if f[1].startswith("ctxswDumpArgs")])
        self.assertIn((160, "frtsSize", 8, False), wpr)

    def test_stock_only_scalars_are_not_comparable(self):
        text = self.stock.read_text() + "[   10.4] NVRS-STOCKDUMP SYSINFO.count = 0x5\n"
        self.stock.write_text(text)
        out = self.run_tool(str(self.stock), str(self.ours), "--scalars").stdout
        self.assertIn("not comparable on GMCAPI", self.line(out, "SYSINFO.count"))

    def test_bad_arguments_and_unreadable_file(self):
        self.assertEqual(self.run_tool(str(self.stock)).returncode, 2)
        r = self.run_tool(str(self.stock), str(Path(self.tmp.name) / "nope.txt"))
        self.assertEqual(r.returncode, 2)
        r = self.run_tool(str(self.stock), str(self.ours), "--release", "580.178.04")
        self.assertEqual(r.returncode, 2)
        self.assertIn("no layout facts of release 580.178.04", r.stderr)

    def test_last_dump_of_a_tag_wins(self):
        first = blob_lines("P", "WPRMETA", wprmeta(0x1, 0x2), 1.0)
        second = blob_lines("P", "WPRMETA", wprmeta(0x5, 0x6), 2.0)
        dump = bootdump_diff.parse_dump(first + second, "P")
        data = dump.blob("WPRMETA")
        self.assertEqual(len(data), 256)
        self.assertEqual(bootdump_diff.render(data[24:32]), "0x0000000000000006")

    def test_only_the_last_boot_attempt_is_compared(self):
        """An earlier attempt's GSPARGS does not fill in for a later attempt that printed none."""
        first = capture("P", 0x1, 0x2, 0xaa000, 0xbb000).splitlines()
        first += ["[ 10.5] P BOOTERLOAD.t0_ns = 0x5", "[ 10.6] P BOOTERLOAD_RESULT.status = 0x0",
                  "[ 11.6] P INITDONE.wait_s = 0x1", "[ 12.6] P INITDONE.wait_s = 0x2"]
        second = [ln for ln in capture("P", 0x5, 0x6, 0xcc000, 0xdd000).splitlines() if " GSPARGS " not in ln]
        dump = bootdump_diff.parse_dump(first + second, "P")
        self.assertEqual(dump.attempts, 2)
        self.assertIsNone(dump.blob("GSPARGS"))
        self.assertEqual(bootdump_diff.render(dump.blob("WPRMETA")[24:32]), "0x0000000000000006")
        one = bootdump_diff.parse_dump(first, "P")
        self.assertEqual((one.attempts, one.scalars["INITDONE.wait_s"]), (1, 2))
        report, _ = bootdump_diff.build_report(dump, one)
        self.assertIn("stock: 2 boot attempts in the capture, the last one compared (inferred: it has no "
                      "BOOT.start_ns record)", report)

    def test_an_interrupted_attempt_does_not_lend_its_blobs(self):
        """A boot cut off before BOOTERLOAD.t0_ns and the retry: the repeated WPRMETA starts the retry, whose
        GSPARGS is then missing rather than the interrupted one's."""
        lines = ["P WPRMETA 0 01", "P GSPARGS 0 02", "P WPRMETA 0 03", "P BOOTERLOAD.t0_ns = 4"]
        dump = bootdump_diff.parse_dump(lines, "P")
        self.assertEqual((dump.attempts, dump.inferred), (2, True))
        self.assertEqual(dump.blob("WPRMETA"), [3])
        self.assertIsNone(dump.blob("GSPARGS"))

    def test_a_retry_without_its_first_blob_line_is_still_a_retry(self):
        lines = ["P WPRMETA 0 01", "P WPRMETA 1 02", "P GSPARGS 0 03", "P WPRMETA 1 04"]
        dump = bootdump_diff.parse_dump(lines, "P")
        self.assertEqual((dump.attempts, dump.blob("WPRMETA")), (2, [None, 4]))
        self.assertIsNone(dump.blob("GSPARGS"))
        self.assertEqual(bootdump_diff.parse_dump(lines[:3], "P").attempts, 1)

    def test_a_retry_whose_bytes_do_not_overlap_is_still_a_retry(self):
        """Both attempts lost lines: the first has only the start of WPRMETA, the retry only its end."""
        lines = ["P WPRMETA 0 01", "P GSPARGS 0 03", "P WPRMETA 1 04", "P WPRMETA 2 05"]
        dump = bootdump_diff.parse_dump(lines, "P")
        self.assertEqual((dump.attempts, dump.blob("WPRMETA")), (2, [None, 4, 5]))
        self.assertIsNone(dump.blob("GSPARGS"))

    def test_a_record_that_goes_back_in_the_print_order_starts_a_retry(self):
        """The first attempt lost its WPRMETA, so the retry's repeats nothing; the arguments before it are not its."""
        dump = bootdump_diff.parse_dump(["P GSPARGS 0 02", "P LIBOSARGS 0 03", "P WPRMETA 0 01"], "P")
        self.assertEqual((dump.attempts, dump.blob("WPRMETA")), (2, [1]))
        self.assertIsNone(dump.blob("GSPARGS"))
        self.assertIsNone(dump.blob("LIBOSARGS"))

    def test_a_garbled_offset_still_starts_the_retry(self):
        dump = bootdump_diff.parse_dump(["P WPRMETA 0 01", "P BOOTERLOAD.t0_ns = 1", "P WPRMETA 0x10000000 03"], "P")
        self.assertEqual(dump.attempts, 2)
        self.assertIsNone(dump.blob("WPRMETA"))

    def test_zero_padded_numbers_are_decimal(self):
        dump = bootdump_diff.parse_dump(["P WPRMETA 0016 01", "P INITDONE.wait_s = 01"], "P")
        self.assertEqual((dump.blob("WPRMETA")[16], dump.scalars["INITDONE.wait_s"]), (1, 1))

    def test_a_start_record_cut_off_after_its_tag_ends_the_attempt(self):
        for cut in ("P BOOT.start_ns", "P BOOT.start_ns ="):
            dump = bootdump_diff.parse_dump(["P BOOT.start_ns = 1", "P WPRMETA 0 01", cut], "P")
            self.assertEqual((dump.attempts, dump.blob("WPRMETA")), (2, None), cut)

    def test_fmc_boots_count_as_attempts(self):
        """An FMC boot prints INITDONE.* alone: each is an attempt, and one after a Booter boot inherits nothing."""
        two = bootdump_diff.parse_dump(["P INITDONE.dt_ns = 5", "P INITDONE.dt_ns = 6"], "P")
        self.assertEqual((two.attempts, two.scalars["INITDONE.dt_ns"]), (2, 6))
        booter = capture("P", 0x1, 0x2, 0xaa000, 0xbb000).splitlines()
        booter += ["P BOOTERLOAD.t0_ns = 0x5", "P INITDONE.wait_s = 0x1", "P INITDONE.wait_s = 0x2",
                   "P INITDONE.dt_ns = 0x10"]
        mixed = bootdump_diff.parse_dump(booter + ["P INITDONE.dt_ns = 0x20"], "P")
        self.assertEqual(mixed.attempts, 2)
        self.assertIsNone(mixed.blob("WPRMETA"))
        self.assertEqual(bootdump_diff.parse_dump(booter, "P").attempts, 1)  # wait_s repeats within its attempt

    def test_boot_start_records_split_the_capture(self):
        """A BOOT.start_ns record always starts an attempt, so a retry that repeats nothing still
        starts afresh, and nothing is inferred."""
        lines = ["P BOOT.start_ns = 0x1", "P WPRMETA 0 01", "P GSPARGS 0 02",
                 "P BOOT.start_ns = 0x2", "P INITDONE.dt_ns = 0x10"]
        dump = bootdump_diff.parse_dump(lines, "P")
        self.assertEqual((dump.attempts, dump.inferred), (2, False))
        self.assertIsNone(dump.blob("WPRMETA"))
        self.assertEqual(dump.scalars["INITDONE.dt_ns"], 0x10)

    def test_a_cut_off_start_record_still_splits_the_capture(self):
        first = ["P BOOT.start_ns = 5", "P WPRMETA 0 01", "P LIBOSARGS 0 02"]
        for cut in ("P BOOT.start_ns =", "P BOOT.start_ns = 0x"):
            dump = bootdump_diff.parse_dump(first + [cut], "P")
            self.assertEqual((dump.attempts, dump.blobs, dump.scalars), (2, {}, {}), cut)
            dump = bootdump_diff.parse_dump(first + [cut, "P WPRMETA 0 03"], "P")
            self.assertEqual((dump.attempts, dump.blobs), (2, {"WPRMETA": {0: 3}}), cut)

    def test_a_lost_start_record_does_not_lend_the_earlier_blobs(self):
        first = ["P BOOT.start_ns = 1", "P WPRMETA 0 01", "P GSPARGS 0 02", "P BOOTERLOAD.t0_ns = 3"]
        dump = bootdump_diff.parse_dump(first + ["P WPRMETA 0 04"], "P")
        self.assertEqual((dump.attempts, dump.inferred, dump.blobs), (2, True, {"WPRMETA": {0: 4}}))
        resumed = bootdump_diff.parse_dump(first + ["P RESUME_BOOTERLOAD_RESULT.status = 0"], "P")
        self.assertEqual((resumed.attempts, resumed.inferred), (1, False))

    def test_a_region_is_read_or_failed_within_an_attempt_never_both(self):
        read = ["P WPRMETA 0 01"]
        failed = ["P WPRMETA.read_error_offset = 0x0", "P WPRMETA.read_error = 0x5"]
        rest = ["P GSPARGS 0 02"]
        start = ["P BOOT.start_ns = 0x1"]
        dump = bootdump_diff.parse_dump(start + read + failed + rest, "P")
        self.assertEqual((dump.attempts, dump.inferred, dump.blobs), (2, True, {"GSPARGS": {0: 2}}))
        dump = bootdump_diff.parse_dump(start + failed + read + rest, "P")
        self.assertEqual((dump.attempts, dump.inferred, dump.scalars), (2, True, {}))
        self.assertEqual(dump.blobs, {"WPRMETA": {0: 1}, "GSPARGS": {0: 2}})
        self.assertEqual(bootdump_diff.parse_dump(start + failed + rest, "P").attempts, 1)

    def test_either_read_error_record_alone_marks_the_failed_read(self):
        for error in ("read_error_offset = 0x0", "read_error = 0x5"):
            for retry in ("P LIBOSARGS 0 02", "P LIBOSARGS.count = 1"):
                dump = bootdump_diff.parse_dump(["P WPRMETA 0 01", "P LIBOSARGS." + error, retry], "P")
                self.assertEqual((dump.attempts, dump.blob("WPRMETA")), (2, None), (error, retry))

    def test_a_queue_record_before_the_booter_counts_in_the_print_order(self):
        """Only the first attempt's WPRMETA and MSGQ.cmd and the retry's arguments survived."""
        dump = bootdump_diff.parse_dump(["P BOOT.start_ns = 1", "P WPRMETA 0 01", "P MSGQ.cmd 0 02",
                                         "P GSPARGS 0 03", "P LIBOSARGS 0 04"], "P")
        self.assertEqual((dump.attempts, dump.inferred), (2, True))
        self.assertEqual(dump.blobs, {"GSPARGS": {0: 3}, "LIBOSARGS": {0: 4}})

    def test_any_record_that_goes_back_starts_a_retry(self):
        """Every ordered pair of records: forwards is one attempt, backwards or twice is two."""
        order = bootdump_diff.RECORD_ORDER
        blobs = ("WPRMETA", "GSPARGS", "LIBOSARGS", "MSGQ.cmd", "MSGQ.stat", "SYSINFO", "REGISTRY")
        booter = order.index(bootdump_diff.BOOTER_START)

        def line(tag):
            tag = "INITDONE.wait_s" if tag == bootdump_diff.REPEATED_TAGS else tag
            return "P %s 0 01" % tag if tag in blobs else "P %s = 1" % tag
        for i, first in enumerate(order):
            for j, second in enumerate(order):
                want = 1 if i < j else 2
                if i == j and first == bootdump_diff.REPEATED_TAGS:
                    want = 1
                if i >= booter and second.startswith("MSGQ."):
                    want = 1  # a stock patch may print the queues after the Booter
                region = second.removesuffix(".count")
                if first in (region + ".read_error_offset", region + ".read_error") and ".read_error" not in second:
                    want = 2  # a region is read or failed
                self.assertEqual(bootdump_diff.parse_dump([line(first), line(second)], "P").attempts, want,
                                 (first, second))

    def test_the_record_order_is_the_drivers(self):
        source = (TOOL.parents[1] / "src/nvidia/kernel/gsp_boot_dump.rs").read_text()
        body = source.split("fn boot_dump_pre_booter(", 1)[1].split("\n    }\n", 1)[0]
        printed = [tag for tag in re.findall(r'(?:dump_region|dump_bytes|boot_dump_scalar)\([^;]*?c"([^"]+)"', body)]
        self.assertEqual(len(printed), body.count('c"') - 1)  # LIBOSARGS is named twice, read and printed
        self.assertEqual(printed, [tag for tag in bootdump_diff.RECORD_ORDER if tag in printed])

    def test_the_report_says_when_a_single_attempt_was_inferred(self):
        def notes(*lines):
            dump = bootdump_diff.parse_dump(lines, "P")
            return [line for line in bootdump_diff.build_report(dump, dump)[0] if "boot attempt" in line]
        self.assertEqual(notes("P WPRMETA 0 01")[0],
                         "stock: 1 boot attempt in the capture, the last one compared (inferred: it has no "
                         "BOOT.start_ns record)")
        self.assertEqual((notes("P BOOT.start_ns = 1", "P WPRMETA 0 01"), notes()), ([], []))

    def test_a_garbled_offset_does_not_make_a_huge_blob(self):
        dump = bootdump_diff.parse_dump(["P WPRMETA 0 01 02", "P WPRMETA 0x10000000 03"], "P")
        self.assertEqual((dump.attempts, dump.blob("WPRMETA")), (1, [1, 2]))

    def test_a_cut_off_libos_entry_is_missing_evidence(self):
        """A capture that lost the last 16-byte line of its second LibOS entry has one complete entry, like a
        capture of one entry, but the cut entry and the declared count are reported and counted as missing."""
        whole = libosargs(0xbb000)
        cut = bootdump_diff.parse_dump(["P LIBOSARGS.count = 0x2"]
                                       + blob_lines("P", "LIBOSARGS", whole[:48], 1.0), "P")
        one = bootdump_diff.parse_dump(["P LIBOSARGS.count = 0x1"]
                                       + blob_lines("P", "LIBOSARGS", whole[:32], 1.0), "P")
        self.assertEqual(bootdump_diff.libos_entries(cut.blob("LIBOSARGS")), ([list(whole[:32])], 16))
        out = []
        tally = bootdump_diff.section_libos(out, one, cut)
        self.assertIn("  ours: last entry incomplete (16 of 32 bytes) MISSING", out)
        self.assertIn("  ours: LIBOSARGS.count = 2 but 1 entries reassembled MISSING", out)
        self.assertEqual(tally.missing, 2)
        full = bootdump_diff.parse_dump(["P LIBOSARGS.count = 0x2"]
                                        + blob_lines("P", "LIBOSARGS", whole, 1.0), "P")
        out = []
        tally = bootdump_diff.section_libos(out, full, cut)
        self.assertIn("  entry count: stock=2 ours=1 MISSING", out)
        self.assertEqual(tally.diff, 0)
        self.assertEqual(bootdump_diff.section_libos([], full, one).diff, 1)

    def test_libos_blob_of_one_side_only_counts_as_missing(self):
        """A table that is all terminator has no field to count, so the absent table itself must."""
        empty = bootdump_diff.parse_dump(blob_lines("P", "LIBOSARGS", bytes(32), 1.0), "P")
        none = bootdump_diff.parse_dump([], "P")
        for stock, ours in ((empty, none), (none, empty)):
            out = []
            self.assertEqual(bootdump_diff.section_libos(out, stock, ours).missing, 1)
            self.assertIn("  entry count: stock=0 ours=0 MISSING", out)

    def test_a_failed_read_is_not_reported_as_missing_lines(self):
        failed = []
        for tag in ("WPRMETA", "LIBOSARGS"):
            failed += ["P %s.read_error_offset = 0x40" % tag, "P %s.read_error = 22" % tag]
        ours = bootdump_diff.parse_dump(failed, "P")
        report, total = bootdump_diff.build_report(bootdump_diff.parse_dump([], "P"), ours)
        for tag in ("WPRMETA", "LIBOSARGS"):
            self.assertIn("  ours: %s could not be read (errno 22 at offset 0x40)" % tag, report)
            self.assertIn("  stock: tag %s not found" % tag, report)
        self.assertIn("  ours: tag GSPARGS not found", report)
        self.assertEqual(total.missing, 3)
        half = bootdump_diff.parse_dump(failed[:1], "P")
        self.assertEqual(bootdump_diff.absent(half, "WPRMETA"),
                         "WPRMETA could not be read (errno unknown at offset 0x40)")

    def test_driver_dump_sites(self):
        kernel = TOOL.parents[1] / "src/nvidia/kernel"
        driver = (kernel / "ga10x_gsp.rs").read_text()
        sleep = (kernel / "ga10x_gsp/sleep.rs").read_text()
        emitter = (kernel / "gsp_boot_dump.rs").read_text()
        self.assertEqual(driver.count("boot_dump_start();"), 1)
        self.assertLess(driver.index("g.boot_dump = g.gmc"), driver.index("g.boot_dump_start();"))
        self.assertLess(driver.index("g.boot_dump_start();"), driver.index("g.init()"))
        self.assertLess(driver.index('c"INITDONE.t0_ns"'), driver.index("let mut last_wait_dump"))
        self.assertIn("booter_load(meta_dma, gsp_boot_dump::BooterPhase::Cold)", driver)
        self.assertIn("booter_load(meta, gsp_boot_dump::BooterPhase::Resume)", sleep)
        load = driver.split("fn booter_load(", 1)[1]
        self.assertLess(load.index("boot_dump_booter_result(phase, m0, m1)"), load.index("if m0 != 0"))
        for phase, prefix in (("Cold", "BOOTERLOAD_RESULT"), ("Resume", "RESUME_BOOTERLOAD_RESULT")):
            tags = emitter.split(f"BooterPhase::{phase} => (", 1)[1].split(")", 1)[0]
            for field in ("mailbox0", "mailbox1", "status"):
                self.assertIn(f'c"{prefix}.{field}"', tags)

    def test_resume_preserves_cold_boot_and_marker_only_retry(self):
        lines = ["P BOOT.start_ns = 1", "P BOOTERLOAD_RESULT.status = 0",
                 "P RESUME_BOOTERLOAD_RESULT.status = 0xffff"]
        dump = bootdump_diff.parse_dump(lines, "P")
        self.assertEqual(dump.attempts, 1)
        self.assertEqual(dump.scalars["BOOTERLOAD_RESULT.status"], 0)
        retry = bootdump_diff.parse_dump(lines + ["P BOOT.start_ns = 2"], "P")
        self.assertEqual(retry.scalars, {"BOOT.start_ns": 2})

    def test_msgq_after_the_booter_stays_in_its_attempt(self):
        """Stock order: MSGQ.* from the status-queue wait loop after t0 belong to the same boot; the next WPRMETA
        still starts a new attempt."""
        boot = capture("P", 0x1, 0x2, 0xaa000, 0xbb000).splitlines()
        boot += ["[ 10.5] P BOOTERLOAD.t0_ns = 0x5", "[ 10.6] P BOOTERLOAD_RESULT.status = 0x0"]
        boot += blob_lines("P", "MSGQ.cmd", bytes(range(32)), 10.7)
        boot += blob_lines("P", "MSGQ.stat", bytes(range(32)), 10.8)
        boot += ["[ 11.0] P INITDONE.dt_ns = 0x10"]
        dump = bootdump_diff.parse_dump(boot, "P")
        self.assertEqual(dump.attempts, 1)
        self.assertIsNotNone(dump.blob("GSPARGS"))
        self.assertIsNotNone(dump.blob("LIBOSARGS"))
        self.assertEqual(dump.scalars["BOOTERLOAD.t0_ns"], 5)
        self.assertEqual(dump.blob("MSGQ.stat"), list(range(32)))
        again = bootdump_diff.parse_dump(boot + capture("P", 0x5, 0x6, 0xcc000, 0xdd000).splitlines(), "P")
        self.assertEqual(again.attempts, 2)
        self.assertNotIn("MSGQ.stat", again.blobs)

    def test_libos_ids_and_unnamed_bytes(self):
        stock, ours = libosargs(0x1000), libosargs(0x1000)
        ours[30] = 7  # a byte of entry 0 no member names
        report, total = bootdump_diff.build_report(
            bootdump_diff.parse_dump(blob_lines("P", "LIBOSARGS", stock, 1.0), "P"),
            bootdump_diff.parse_dump(blob_lines("P", "LIBOSARGS", ours, 1.0), "P"))
        text = "\n".join(report)
        self.assertIn('["LOGINIT" | "LOGINIT" ]', text)
        self.assertIn('["LOGINTR" | "LOGINTR" ]', text)
        self.assertEqual(total.diff, 1)
        self.assertIn("+26   (gap)", text)

    def test_fb_size_is_a_size(self):
        wpr, _ = bootdump_diff.wprmeta_table(bootdump_diff.load_facts("620.73.04"))
        self.assertIn(("fbSize", False), [(name, is_addr) for _, name, _, is_addr in wpr])
        self.assertIn(("gspFwWprEnd", True), [(name, is_addr) for _, name, _, is_addr in wpr])


if __name__ == "__main__":
    unittest.main()
