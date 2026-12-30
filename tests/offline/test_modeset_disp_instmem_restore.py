"""Offline verification that a display session restores the instance memory pointer teardown cleared."""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
EXPORTS_C = ROOT / "kernel-open/nvidia/modeset_iface_exports.c"
PCI_DRIVER_C = ROOT / "kernel-open/nvidia/pci_driver.c"


def extract_function(source: str, signature_prefix: str) -> str:
    pattern = re.compile(
        rf"(?m)^{re.escape(signature_prefix)}[^\n]*\n\{{[\s\S]*?\n\}}$"
    )
    match = pattern.search(source)
    if match is None:
        raise AssertionError(f"function not found: {signature_prefix}")
    return match.group(0)


class ModesetDispInstmemRestoreTests(unittest.TestCase):
    def setUp(self) -> None:
        self.source = MODESET_C.read_text(encoding="utf-8")

    def teardown_slice(self) -> str:
        # This branch splits the heavy teardown out of kms_put_device_locked
        # (kms_teardown_display_hw_locked); the FE save/clear, the channel
        # detach and free, and the client free live there, not inline in the
        # put.  The signature spans two lines, and other retained-session
        # helpers follow the function, so the slice is brace-balanced from
        # the definition itself.
        source = self.source
        start = -1
        where = 0
        # Skip the forward declaration near the removal callback: the
        # definition's signature is followed by an opening brace.
        while True:
            start = source.find("static void kms_teardown_display_hw_locked(", where)
            if start < 0:
                break
            sig_end = source.find(")", start)
            if source[sig_end + 1:sig_end + 3] == "\n{":
                break
            where = start + 1
        self.assertGreater(start, 0, "teardown function not found")
        i = source.find("{", start)
        depth, k = 0, i
        while k < len(source):
            if source[k] == "{":
                depth += 1
            elif source[k] == "}":
                depth -= 1
                if depth == 0:
                    return source[start:k + 1]
            k += 1
        self.fail("teardown function does not balance")
        return ""

    def test_teardown_saves_before_clearing(self) -> None:
        put_fn = self.teardown_slice()
        save_pos = put_fn.find("kms_save_disp_instmem(dev->gpu_id, cfg_before, addr_before)")
        clear_pos = put_fn.find("writel(0U, dev->disp_fe + 0x10010U)")
        self.assertGreater(save_pos, 0, "teardown must keep the pointer it is about to clear")
        self.assertGreater(clear_pos, save_pos, "the pointer is kept before the FE registers are cleared")

    def test_session_restores_before_any_rm_display_object(self) -> None:
        init_fn = extract_function(self.source, "static void kms_init_rm_display_session(")
        restore_pos = init_fn.find("kms_restore_disp_instmem(dev);")
        core_alloc_pos = init_fn.find("dev->caps.core_channel_class,\n\t\t\t\t\t\t&ch_p")
        root_client_pos = init_fn.find("Root client (NV01_ROOT_CLIENT")
        self.assertGreater(restore_pos, 0)
        self.assertGreater(root_client_pos, restore_pos, "restore precedes the session's first RM object")
        self.assertGreater(core_alloc_pos, restore_pos, "restore precedes the core channel alloc")

    def test_restore_only_over_cleared_registers_and_address_first(self) -> None:
        fn = extract_function(self.source, "static void kms_restore_disp_instmem(")
        guard = fn.find("readl(dev->disp_fe + 0x10010U) != 0U || readl(dev->disp_fe + 0x10014U) != 0U")
        addr_write = fn.find("writel(saved.addr, dev->disp_fe + 0x10014U)")
        cfg_write = fn.find("writel(saved.cfg, dev->disp_fe + 0x10010U)")
        self.assertGreater(guard, 0, "a pointer RM wrote is never overwritten")
        self.assertGreater(addr_write, guard)
        self.assertGreater(cfg_write, addr_write, "address before the enable bit")

    def test_save_ignores_a_disabled_pointer(self) -> None:
        fn = extract_function(self.source, "static void kms_save_disp_instmem(")
        self.assertIn("if (cfg == 0U)\n\t\treturn;", fn)

    def test_teardown_clears_fe_after_rm_free_and_before_dma_free(self) -> None:
        put_fn = self.teardown_slice()
        detach_pos = put_fn.find("nv_rs_modeset_gsp_detach_pushbuf(")
        rm_free_pos = put_fn.find("kms_rm_free_status(h_client, 0, h_client)")
        save_pos = put_fn.find("kms_save_disp_instmem(dev->gpu_id, cfg_before, addr_before)")
        clear_pos = put_fn.find("writel(0U, dev->disp_fe + 0x10010U)")
        dma_free_pos = put_fn.find("nv_rs_modeset_dma_free(&dev->core_pb)")
        self.assertGreater(detach_pos, 0)
        self.assertGreater(rm_free_pos, detach_pos)
        self.assertGreater(save_pos, rm_free_pos, "FE_PBCLIENT must stay live through detach and RmFree")
        self.assertGreater(clear_pos, save_pos)
        self.assertGreater(dma_free_pos, clear_pos, "FE_PBCLIENT must stop before pushbuffer DMA is freed")

    def test_retained_records_carry_the_live_client_identity(self) -> None:
        # A record published by final close after removal must store the
        # preserved effective identity: dev->h_client is already 0 on that
        # path, and identity 0 can never be confirmed by RM (the core
        # release-by-client scan ignores client zero), so the record would
        # wait for a GPU-stop verdict instead of a client confirmation.
        put_fn = self.teardown_slice()
        # The effective identity is computed under nv_rs_kms_lock now: a later
        # retirement of the removal-time record clears the field through the
        # record's back-link under that lock.
        effective_pos = put_fn.find("effective_client = h_client ? h_client : dev->unconfirmed_client_on_remove;")
        assign_pos = put_fn.find("ret->h_client = effective_client;")
        self.assertGreater(effective_pos, 0, "effective identity computation not found in teardown")
        self.assertGreater(assign_pos, effective_pos, "the retained record must store the effective identity")
        self.assertNotIn("ret->h_client = h_client;", put_fn,
                         "the record must never store the cleared dev->h_client")

    def test_notifier_parks_before_the_retained_record_publishes(self) -> None:
        # The notify_pb park must precede the record's publication: an opener
        # racing past the removal mark can confirm the client and release the
        # record at any moment after publication, and its release-by-client
        # scan must find the notifier already parked or the notifier outlives
        # the only record that can free it. The park must also follow the
        # retained-session retry, whose confirmation decides park-vs-free.
        put_fn = self.teardown_slice()
        retry_pos = put_fn.find("root_freed = kms_retire_retained_sessions(dev->gpu_id, true,")
        park_pos = put_fn.find("kms_dma_release(&dev->notify_pb, dev->gpu_id, effective_client, root_freed)")
        publish_pos = put_fn.find("list_add_tail(&ret->link, &nv_rs_retained_session_list)")
        self.assertGreater(retry_pos, 0, "retained-session retry not found in teardown")
        self.assertGreater(park_pos, retry_pos, "the park must reflect the post-retry confirmation state")
        self.assertGreater(publish_pos, 0, "record publication not found in teardown")
        self.assertLess(park_pos, publish_pos, "the notifier must park before the record is published")
        self.assertNotIn("kms_dma_release(&dev->notify_pb, dev->gpu_id, client_h, client_freed)", put_fn,
                         "the park must not use the stale pre-retry snapshot")

    def test_saved_pointer_persists_in_core_module_across_modeset_reload(self) -> None:
        exports = EXPORTS_C.read_text(encoding="utf-8")
        pci = PCI_DRIVER_C.read_text(encoding="utf-8")
        save_fn = extract_function(self.source, "static void kms_save_disp_instmem(")
        restore_fn = extract_function(self.source, "static void kms_restore_disp_instmem(")
        self.assertIn("nv_rs_modeset_save_disp_instmem(gpu_id, cfg, addr)", save_fn)
        self.assertIn("nv_rs_modeset_get_disp_instmem(dev->gpu_id, &saved.cfg, &saved.addr)", restore_fn)
        self.assertIn("EXPORT_SYMBOL(nv_rs_modeset_save_disp_instmem);", exports)
        self.assertIn("EXPORT_SYMBOL(nv_rs_modeset_get_disp_instmem);", exports)
        self.assertIn("void nv_rs_modeset_clear_disp_instmem(u32 gpu_id)", exports)
        # Cleared on GPU remove, PM suspend teardown, and FLR so a fresh GSP boot never restores stale state.
        self.assertGreaterEqual(pci.count("nv_rs_modeset_clear_disp_instmem("), 3)


if __name__ == "__main__":
    unittest.main()
