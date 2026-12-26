//! The BAR2 window of a Turing GPU run by GSP-RM (`gsp_bar2_window=1`): set up and checked at boot, taken back before
//! GSP-RM stops, used for nothing. With the parameter off nothing here touches the GPU or sends an RPC.
//! The tables and the check are [`gsp_bar2`].

use core::ffi::c_void;

use nv_rs_core::gpu::chip_arch::ArchFamily;
use nv_rs_core::gpu::ga10x_gsp::VfTlbInvalidate;
use nv_rs_core::mmu::gsp_bar2::{self, Step};

use crate::bar2_io;
use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{error, note};

const EIO: i32 = -5;

unsafe extern "C" {
    fn nv_rs_gsp_bar2_window_enabled() -> bool;
    fn nv_rs_pci_bar2_map(pci: *mut c_void, bytes: u64) -> i32;
    fn nv_rs_pci_bar2_unmap(pci: *mut c_void);
}

struct Bar2<'a>(&'a mut Ga10xGpu);

impl gsp_bar2::Io for Bar2<'_> {
    fn write_table(&mut self, pa: u64, entry: u64) -> Result<(), i32> {
        self.0.mem.try_wr64(pa, entry).map_err(|_| EIO)
    }
    fn flush(&mut self) -> Result<(), i32> {
        self.0.mem.fb_flush()
    }
    fn update_root(&mut self, entry: u64) -> Result<(), i32> {
        self.0.update_bar2_root(entry)
    }
    fn read_root(&mut self) -> u64 {
        self.0.mem.rd64(self.0.mem.info.bar2_pde)
    }
    fn invalidate(&mut self) -> Result<(), i32> {
        let mem = &self.0.mem;
        VfTlbInvalidate::TuringBar2(mem.info.bar2_pde).issue(
            || mem.invalidate_wait(),
            |reg, value| mem.regs.wr(reg, value),
        )
    }
    fn map_bar2(&mut self) -> Result<(), i32> {
        // SAFETY: `pci` is the GPU's live adapter handle.
        match unsafe { nv_rs_pci_bar2_map(self.0.pci, gsp_bar2::WINDOW_BYTES) } {
            0 => Ok(()),
            e => Err(e),
        }
    }
    fn unmap_bar2(&mut self) {
        // SAFETY: `pci` is the GPU's live adapter handle; the mapping is the one `map_bar2` made.
        unsafe { nv_rs_pci_bar2_unmap(self.0.pci) }
    }
    fn read_bar2(&mut self, offset: u32) -> Result<u32, i32> {
        bar2_io::read32(self.0.pci, offset).map_err(|_| EIO)
    }
    fn write_bar2(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        bar2_io::write32(self.0.pci, offset, value).map_err(|_| EIO)
    }
    fn read_bar0(&mut self, pa: u64) -> Result<u32, i32> {
        self.0.mem.try_rd32(pa)
    }
    fn write_bar0(&mut self, pa: u64, value: u32) -> Result<(), i32> {
        self.0.mem.try_wr32(pa, value)
    }
}

/// Sets the window up and logs one line with the result. A failure leaves the GPU as without the parameter.
#[inline(never)]
pub(crate) fn open(g: &mut Ga10xGpu) {
    // SAFETY: reads a module parameter.
    if !unsafe { nv_rs_gsp_bar2_window_enabled() }
        || g.boot_id().arch_family() != Some(ArchFamily::Turing)
    {
        return;
    }
    let pci = g.pci;
    let block = g.mem.alloc_top(gsp_bar2::BLOCK_BYTES, 0x1000).unwrap_or(0);
    let window = gsp_bar2::window_base(g.mem.int_floor, g.mem.int_top).filter(|&w| block >= w);
    let (Some(window), true) = (window, g.mem.info.bar2_pde != 0) else {
        if block != 0 {
            g.mem.free(block, gsp_bar2::BLOCK_BYTES);
        }
        error(
            pci,
            b"BAR2 window: disabled, no room or no BAR2 root (tables, pool from, pool to, root)\0",
            block,
            g.mem.int_floor,
            g.mem.int_top,
            g.mem.info.bar2_pde,
        );
        return;
    };
    g.bar2_tables = block;
    match gsp_bar2::install(&mut Bar2(g), window, block) {
        Ok(entry) => note(
            pci,
            b"BAR2 window: check passed, not used (video memory, bytes, tables, root entry)\0",
            window,
            gsp_bar2::WINDOW_BYTES,
            block,
            entry,
        ),
        Err(f) => {
            // tables the hardware may still reach stay allocated; `close` tries again
            if f.withdrawn {
                g.mem.free(block, gsp_bar2::BLOCK_BYTES);
                g.bar2_tables = 0;
            }
            let what: &'static [u8] = match f.step {
                Step::Tables => b"BAR2 window: disabled, table write failed (error, words, root entry, withdrawn)\0",
                Step::UpdateRoot => b"BAR2 window: disabled, UPDATE_BAR_PDE failed (error or RM status, words, root entry, withdrawn)\0",
                Step::Invalidate => b"BAR2 window: disabled, TLB invalidate failed (error, words, root entry, withdrawn)\0",
                Step::RootEntry => b"BAR2 window: disabled, GSP-RM's root lacks the entry (error, words, root entry, withdrawn)\0",
                Step::Map => b"BAR2 window: disabled, BAR2 not mapped (error, words, root entry, withdrawn)\0",
                Step::Check => b"BAR2 window: disabled, check failed (error, words, root entry, withdrawn)\0",
            };
            error(
                pci,
                what,
                f.error as u64,
                f.words,
                f.root_entry,
                u64::from(f.withdrawn),
            );
        }
    }
}

/// Takes the root entry back while GSP-RM still runs. The caller drops the pool and stops GSP-RM next, so a failure is
/// only logged. The RPC waits up to 10 s for a stuck GSP-RM. It is not sent if an RPC timed out and none was answered
/// since, or if one more timeout would make GSP-RM fatal and cost it the unload request: that leaves the entry in place,
/// as a timeout here would, and nothing accesses BAR2 any more. After an `open` that got no reply for another reason,
/// this sends the first withdrawal.
#[inline(never)]
pub(crate) fn close(g: &mut Ga10xGpu) {
    let block = core::mem::take(&mut g.bar2_tables);
    if block == 0 {
        return;
    }
    if !g.transport_answers() || !g.mem.bar1_hw_live() {
        note(
            g.pci,
            b"BAR2 window: not taken back, GSP-RM or the GPU does not answer (tables)\0",
            block,
            0,
            0,
            0,
        );
        return;
    }
    let taken_back = gsp_bar2::withdraw(&mut Bar2(g));
    g.keep_transport_for_unload();
    match taken_back {
        Ok(()) => {
            g.mem.free(block, gsp_bar2::BLOCK_BYTES);
            note(g.pci, b"BAR2 window: taken back (tables)\0", block, 0, 0, 0);
        }
        Err(e) => error(
            g.pci,
            b"BAR2 window: not taken back before GSP-RM stops (error or RM status, tables)\0",
            e as u64,
            block,
            0,
            0,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ga10x::{get, with_test_control_gpu};
    use crate::ga10x_gsp::{
        with_test_malformed_reply_transport, with_test_rm_replies, with_test_running_no_send_transport,
    };
    use nv_rs_core::gpu::ga10x_gsp::StaticInfo;
    use nv_rs_core::gpu::gsp_rpc::func::UPDATE_BAR_PDE;

    unsafe extern "C" {
        fn fixture_gsp_bar2_window(on: bool);
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
    }

    /// The kernel-unit adapter aborts on a register access, so reaching the end proves there was none.
    #[test]
    fn off_or_not_turing_touches_nothing() {
        const TU104: u32 = 0x1640_0000;
        const AD102: u32 = 0x1920_0000;
        let gpu = 0x7777_0041;
        for (on, boot42) in [(false, TU104), (true, AD102)] {
            // asserts that no RPC was sent
            with_test_running_no_send_transport(|gsp| {
                gsp.set_test_boot42(boot42);
                with_test_control_gpu(gpu, gsp, || {
                    let g = get(gpu).expect("test gpu");
                    // a pool with room for the window, and a BAR2 root: only the gate can stop `open`
                    // SAFETY: the fixture's handle is owned here until the close below.
                    let pci = unsafe { fixture_pci_create() };
                    g.sys.open(pci, 0x1000).unwrap();
                    let info = StaticInfo {
                        bar2_pde: 0x1_0000,
                        ..StaticInfo::default()
                    };
                    g.mem
                        .init_zero_fb(pci, info, false, false, &mut g.sys)
                        .unwrap();
                    // SAFETY: sets a flag of the single-threaded test adapter.
                    unsafe { fixture_gsp_bar2_window(on) };
                    open(g);
                    unsafe { fixture_gsp_bar2_window(false) };
                    assert_eq!((g.bar2_tables, g.mem.int_used), (0, 0));
                    close(g);
                    g.mem.fini();
                    g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                    assert!(g.sys.close());
                    // SAFETY: the pool is gone and the handle is still owned here.
                    assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
                });
            });
        }
    }

    #[test]
    fn a_full_queue_counts_as_a_timeout_for_rpc_too() {
        with_test_running_no_send_transport(|gsp| {
            gsp.set_test_cmdq_full(true);
            assert_eq!(gsp.rpc(UPDATE_BAR_PDE, &[0; 24], &mut [0; 24]), Err(crate::ga10x_gsp::ETIMEDOUT));
            assert!(gsp.rpc_timed_out);
        });
    }

    /// Suspend and unload must not wait for a stuck GSP-RM once more than the RPCs before did.
    #[test]
    fn close_sends_nothing_after_an_rpc_that_timed_out() {
        // asserts that no RPC was sent
        with_test_running_no_send_transport(|gsp| {
            gsp.set_test_cmdq_full(true);
            with_test_control_gpu(0x7777_0045, gsp, || {
                let g = get(0x7777_0045).expect("test gpu");
                assert!(g.transport_answers());
                assert_eq!(g.update_bar2_root(0), Err(crate::ga10x_gsp::ETIMEDOUT));
                assert!(g.transport_running() && !g.transport_answers());
            });
            // room again: an RPC would be sent now
            gsp.set_test_cmdq_full(false);
            // an RPC refused before it is sent says nothing about GSP-RM: the timeout still counts
            let mut large = std::vec![0u8; 8 << 20];
            let len = large.len();
            assert_eq!(gsp.rpc_inplace(UPDATE_BAR_PDE, &mut large, len), Err(crate::ga10x_gsp::E2BIG));
            with_test_control_gpu(0x7777_0045, gsp, || {
                let g = get(0x7777_0045).expect("test gpu");
                // SAFETY: the fixture's handle is owned here until the close below.
                let pci = unsafe { fixture_pci_create() };
                g.sys.open(pci, 0x1000).unwrap();
                g.mem
                    .init_zero_fb(pci, StaticInfo::default(), false, false, &mut g.sys)
                    .unwrap();
                assert!(g.mem.bar1_hw_live());
                g.bar2_tables = g.mem.alloc_top(gsp_bar2::BLOCK_BYTES, 0x1000).unwrap();
                close(g);
                assert_eq!((g.bar2_tables, g.mem.int_used), (0, gsp_bar2::BLOCK_BYTES));
                g.mem.fini();
                g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                assert!(g.sys.close());
                // SAFETY: the pool is gone and the handle is still owned here.
                assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
            });
        });
    }

    /// The reply to the withdrawal has a header that can be neither read nor skipped, which stops the transport.
    #[test]
    fn a_malformed_withdrawal_reply_leaves_the_transport_up_for_the_unload_request() {
        with_test_malformed_reply_transport(|gsp| {
            with_test_control_gpu(0x7777_0046, gsp, || {
                let g = get(0x7777_0046).expect("test gpu");
                // SAFETY: the fixture's handle is owned here until the close below.
                let pci = unsafe { fixture_pci_create() };
                g.sys.open(pci, 0x1000).unwrap();
                g.mem
                    .init_zero_fb(pci, StaticInfo::default(), false, false, &mut g.sys)
                    .unwrap();
                g.bar2_tables = g.mem.alloc_top(gsp_bar2::BLOCK_BYTES, 0x1000).unwrap();
                close(g);
                // not taken back: the tables stay allocated
                assert_eq!((g.bar2_tables, g.mem.int_used), (0, gsp_bar2::BLOCK_BYTES));
                assert!(g.transport_running());
                g.mem.fini();
                g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                assert!(g.sys.close());
                // SAFETY: the pool is gone and the handle is still owned here.
                assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
            });
        });
    }

    #[test]
    fn the_root_entry_goes_out_in_update_bar_pde() {
        with_test_rm_replies(
            &[(UPDATE_BAR_PDE, &[0; 24]), (UPDATE_BAR_PDE, &[0; 24])],
            |gsp| {
                with_test_control_gpu(0x7777_0042, gsp, || {
                    let g = get(0x7777_0042).expect("test gpu");
                    assert_eq!(g.update_bar2_root(0x006f_f402), Ok(()));
                    assert_eq!(g.update_bar2_root(0), Ok(()));
                });
                for (page, entry) in [(0, 0x006f_f402), (1, 0)] {
                    assert_eq!(
                        gsp.test_cmdq_payload(page, 24),
                        gsp_bar2::update_bar_pde(entry)
                    );
                }
            },
        );
    }
}
