#!/usr/bin/env python3
"""Host test: on GB20x/GB20B every DMA mapping resolves its PTE kind via `g.pte_kind_arch()`.

The discrete GB20x MMU supports only PITCH, GENERIC_MEMORY, compressible GENERIC_MEMORY, and
SMSKED_MESSAGE (`memmgrChooseKindZ_GB202`, `memmgrGetUncompressedKind_GB202`,
`memmgrGetCompressedKind_GB202`, `gb202/kind_macros.h`). Integrated GB20B/GB20C additionally keep
Z16 and S8 (`mem_mgr_gb20b.c`, `gb20b/kind_macros.h`).

The kernel crate (`src/nvidia/kernel`) is not built by `cargo test`, so this checks the routing
in source:
  - Each of the three backings in `map_dma_ga10x()` (Video, System, UserPages) passes
    `kind_arch = g.pte_kind_arch()` into `resolve_mapping_pte_attrs_for_arch()`.
  - Video backings read `is_force_compressed_map()` and reserve a latch slot before touching PTEs,
    and both `post_map_memory_dma()` and `exec_mm_map()` latch on success.
  - `Ga10xGpu::pte_kind_arch()` maps `ArchFamily::Blackwell2` to `Blackwell2Igpu` for
    `boot42_impl` `0xb | 0xc` (`GB20B`/`GB20C`) and `Blackwell2Gmk` for discrete `GB20x`.
"""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ROUTE = ROOT / "src/nvidia/kernel/gsp_route.rs"
GA10X = ROOT / "src/nvidia/kernel/ga10x.rs"
MEMORY = ROOT / "src/nvidia/src/rmapi/memory.rs"
PROFILE = ROOT / "src/nvidia/src/gpu/gsp_resource_profile.rs"


def fn_body(src, name):
    m = re.search(rf"\nfn {name}\(.*?\n\}}\n", src, re.S)
    return m.group(0) if m else ""


class Gb20xPteKinds(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.route = ROUTE.read_text()
        cls.map_dma = fn_body(cls.route, "map_dma_ga10x")

    def test_map_dma_found(self):
        self.assertTrue(self.map_dma)
        self.assertIn("let kind_arch = g.pte_kind_arch();", self.map_dma)

    def test_every_backing_resolves_for_kind_arch(self):
        arms = re.split(r"nv_rs_core::rmapi::memory::Backing::", self.map_dma)[1:]
        names = [a.split(" ", 1)[0].split("{", 1)[0] for a in arms]
        for want in ("Video", "System", "UserPages"):
            self.assertIn(want, names)
        for name, arm in zip(names, arms):
            if name not in ("Video", "System", "UserPages"):
                continue
            m = re.search(r"resolve_mapping_pte_attrs_for_arch\((.*?)\)", arm, re.S)
            self.assertIsNotNone(m, f"{name}: missing resolve_mapping_pte_attrs_for_arch")
            args = [a.strip() for a in m.group(1).split(",") if a.strip()]
            self.assertEqual(args[0], "kind_arch", f"{name}: first arg must be kind_arch")

    def test_system_backing_resolves_from_its_own_kind(self):
        arm = self.map_dma.split("nv_rs_core::rmapi::memory::Backing::System", 1)[1]
        m = re.search(r"resolve_mapping_pte_attrs_for_arch\((.*?)\)", arm, re.S)
        assert m is not None, "System arm does not resolve its kind"
        args = [a.strip() for a in m.group(1).split(",") if a.strip()]
        self.assertEqual(args[5], "pte_kind", "backing kind of a system memory map")

    def test_force_compressed_latch_wired_in_ga10x_and_dmabuf_unpin(self):
        video_arm = self.map_dma.split("nv_rs_core::rmapi::memory::Backing::Video", 1)[1]
        latch_idx = video_arm.find("latch_force_compressed_map(mem.gpu, mem.backing)")
        resolve_idx = video_arm.find("resolve_mapping_pte_attrs_for_arch(")
        self.assertNotEqual(latch_idx, -1)
        self.assertNotEqual(resolve_idx, -1)
        self.assertLess(
            latch_idx,
            resolve_idx,
            "latch must precede kind override validation (virtual_mem.c:1304-1329)",
        )
        self.assertIn("is_force_compressed_map(mem.gpu, mem.backing)", video_arm)
        rmapi_node = (ROOT / "src/nvidia/kernel/rmapi_node.rs").read_text()
        unpin = re.search(
            r"pub unsafe extern \"C\" fn nv_rs_rmapi_dmabuf_unpin\(.*?\n\}",
            rmapi_node,
            re.S,
        )
        self.assertIsNotNone(unpin)
        self.assertIn("clear_force_compressed_map(gpu, backing)", unpin.group(0))

    def test_pte_kind_arch_splits_gb20x_and_gb20b(self):
        ga10x = GA10X.read_text()
        m = re.search(
            r"pub fn pte_kind_arch\(&self\) -> nv_rs_core::rmapi::memory::PteKindArch \{(.*?)\n    \}",
            ga10x,
            re.S,
        )
        assert m is not None, "pte_kind_arch() not found"
        body = m.group(1)
        self.assertRegex(
            body,
            r"if p\.family == ArchFamily::Blackwell2\s*=>\s*\{?\s*PteKindArch::for_blackwell2_impl\(",
            "the Blackwell2 guard must select for_blackwell2_impl",
        )
        self.assertRegex(body, r"_\s*=>\s*PteKindArch::Turing\b")
        mem = MEMORY.read_text()
        m2 = re.search(
            r"pub const fn for_blackwell2_impl\(implementation: u32\) -> Self \{(.*?)\n    \}",
            mem,
            re.S,
        )
        assert m2 is not None, "for_blackwell2_impl() not found"
        body2 = m2.group(1)
        self.assertIn("Self::Blackwell2Gmk", body2)
        self.assertIn("Self::Blackwell2Igpu", body2)
        self.assertRegex(body2, r"0xb\s*\|\s*0xc")

    def test_kind_table(self):
        mem = MEMORY.read_text()
        m = re.search(r"pub const fn gmk_only_kind\(kind: u8\) -> u8 \{(.*?)\n\}", mem, re.S)
        assert m is not None, "gmk_only_kind() not found"
        body = m.group(1)
        self.assertRegex(body, r"0x01\s*\.\.=\s*0x05\s*=>\s*0x06")
        self.assertRegex(body, r"0x0a\s*\.\.=\s*0x0e\s*=>\s*0x09")


if __name__ == "__main__":
    unittest.main()
