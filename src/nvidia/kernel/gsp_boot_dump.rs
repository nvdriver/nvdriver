//! `gsp_boot_dump=1`: the GMCAPI (driver profile) boot inputs as `NVRS-OURDUMP` lines in the kernel log, the
//! counterparts of the `NVRS-STOCKDUMP` lines of the instrumented stock driver (`stock620-bootdump`), compared by
//! `tools/bootdump_diff.py`. Off by default, and then no behaviour change.
//!
//! A child module of `ga10x_gsp` (see `mod gsp_boot_dump` there), so it reads the private state of [`Ga10xGsp`].

use core::ffi::{c_char, CStr};

use super::{flcn_off, fw, now_ns, DmaBuf, Ga10xGsp, GSP, GSP_PAGE, NS_PER_S};
use crate::dma::LinuxDma;

// SAFETY: these are the printers of kernel-open/nvidia/ga10x_adapter.c with these exact C signatures. They only read
// their arguments for the duration of the call: `tag` a NUL-terminated string, `buf` `size` readable bytes.
unsafe extern "C" {
    fn nv_rs_gsp_boot_dump_enabled() -> bool;
    fn nv_rs_boot_dump_scalar(tag: *const c_char, value: u64);
    fn nv_rs_boot_dump_bytes(tag: *const c_char, buf: *const u8, size: u32);
    fn nv_rs_boot_dump_read_error(tag: *const c_char, off: u64, err: i32);
    fn nv_rs_boot_dump_liboslog(idx: u32, id8: u64, size: u64, pa: u64);
}

/// The `gsp_boot_dump` module parameter; read once, when the boot starts ([`Ga10xGsp::boot_dump`]).
pub(super) fn param_enabled() -> bool {
    // SAFETY: no arguments; reads a module parameter.
    unsafe { nv_rs_gsp_boot_dump_enabled() }
}

fn dump_scalar(tag: &CStr, value: u64) {
    // SAFETY: `tag` is NUL-terminated (`CStr`) and outlives the call.
    unsafe { nv_rs_boot_dump_scalar(tag.as_ptr(), value) };
}

/// The two INITDONE reports: while the status queue is not linked yet (once a second), and once it is.
#[derive(Clone, Copy)]
pub(super) enum InitDone {
    Waiting,
    Linked,
}

fn dump_bytes(tag: &CStr, buf: &[u8]) {
    if !buf.is_empty() {
        // SAFETY: `tag` is NUL-terminated (`CStr`); `buf` is `buf.len()` readable bytes (at most the element
        // scratch, `MAX_ELEMENT_BYTES`, so the length fits `u32`), borrowed for the call.
        unsafe { nv_rs_boot_dump_bytes(tag.as_ptr(), buf.as_ptr(), buf.len() as u32) };
    }
}

/// `buf` zeroed and filled from `region` at `off`; on failure a `<tag>.read_error` / `<tag>.read_error_offset`
/// pair instead, so a failed read is not taken for a missing line. True when the read succeeded.
fn read_region(dma: &mut LinuxDma, region: &DmaBuf, off: u64, tag: &CStr, buf: &mut [u8]) -> bool {
    fw::zero(buf);
    match region.read(dma, off, buf) {
        Ok(()) => true,
        Err(err) => {
            // SAFETY: `tag` is NUL-terminated (`CStr`) and outlives the call.
            unsafe { nv_rs_boot_dump_read_error(tag.as_ptr(), off, err) };
            false
        }
    }
}

/// [`read_region`], dumped as `tag` when the read succeeds.
fn dump_region(dma: &mut LinuxDma, region: &DmaBuf, off: u64, tag: &CStr, buf: &mut [u8]) {
    if read_region(dma, region, off, tag, buf) {
        dump_bytes(tag, buf);
    }
}

pub(super) enum BooterPhase {
    Cold,
    Resume,
}

impl Ga10xGsp {
    pub(super) fn boot_dump_scalar(&self, tag: &CStr, value: u64) {
        if self.boot_dump {
            dump_scalar(tag, value);
        }
    }

    /// The first record of each boot attempt, Booter or FMC, so `tools/bootdump_diff.py` splits a capture of
    /// several boots without inferring it.
    pub(super) fn boot_dump_start(&self) {
        self.boot_dump_scalar(c"BOOT.start_ns", now_ns());
    }

    /// Pre-Booter Load dumps matching stock `NVRS-STOCKDUMP` tags (BRIEF8 / stock620-bootdump). `SYSINFO` and
    /// `REGISTRY` (and their `.count` / `.size`) have no counterpart: GMCAPI folds both into `GSP_INIT`.
    /// Uses `self.elem` scratch so the frame stays under the 1 KiB module-gate limit.
    #[inline(never)]
    pub(super) fn boot_dump_pre_booter(&mut self, meta_dma: u64) {
        if !self.boot_dump {
            return;
        }
        // SAFETY: `self.elem` is the boot's element scratch, a live `MAX_ELEMENT_BYTES` allocation owned by
        // `self` and not otherwise borrowed while this `&mut self` method runs.
        let elem = unsafe { core::slice::from_raw_parts_mut(self.elem, fw::MAX_ELEMENT_BYTES) };
        dump_region(&mut self.dma, &self.wpr_meta, 0, c"WPRMETA", &mut elem[..256]);
        let args = nv_rs_core::profile::current().layout.rm_args.bytes as usize;
        dump_region(&mut self.dma, &self.rmargs, 0, c"GSPARGS", &mut elem[..args]);
        // LIBOSARGS until its zero terminator
        let page = &mut elem[..GSP_PAGE as usize];
        if read_region(&mut self.dma, &self.libos, 0, c"LIBOSARGS", page) {
            let count = fw::libos_arg_count(page);
            self.boot_dump_scalar(c"LIBOSARGS.count", count as u64);
            dump_bytes(c"LIBOSARGS", &page[..count * fw::LIBOS_ARG_BYTES]);
        }
        for (i, (name, size)) in self.logs_gmc().iter().enumerate() {
            if !self.logs[i].live {
                continue;
            }
            // SAFETY: plain values; the printer reads nothing else.
            unsafe {
                nv_rs_boot_dump_liboslog(i as u32, fw::libos_id8(name), *size, self.logs[i].addr());
            }
        }
        let (cmd, stat) = Self::stat_queue_offset_gmc();
        dump_region(&mut self.dma, &self.shm, cmd, c"MSGQ.cmd", &mut elem[..256]);
        dump_region(&mut self.dma, &self.shm, stat, c"MSGQ.stat", &mut elem[..256]);

        self.boot_dump_scalar(c"BOOTERLOAD.sysmemAddrOfData", meta_dma);
        self.boot_dump_scalar(c"BOOTERLOAD.mailbox0", meta_dma as u32 as u64);
        self.boot_dump_scalar(c"BOOTERLOAD.mailbox1", meta_dma >> 32);
        self.boot_dump_scalar(c"BOOTERLOAD.frtsOffset", self.wpr.frts_offset);
        self.boot_dump_scalar(c"BOOTERLOAD.frtsSize", self.wpr.frts_size);

        let wpr2_lo = self.rd(nv_rs_core::gpu::gsp_boot::riscv_reg::NV_PFB_PRI_MMU_WPR2_ADDR_LO);
        let wpr2_hi = self.rd(nv_rs_core::gpu::gsp_boot::riscv_reg::NV_PFB_PRI_MMU_WPR2_ADDR_HI);
        self.boot_dump_scalar(c"WPR2.ADDR_LO", u64::from(wpr2_lo));
        self.boot_dump_scalar(c"WPR2.ADDR_HI", u64::from(wpr2_hi));
        self.boot_dump_scalar(c"WPR2.lo_val", u64::from(wpr2_lo >> 4));
        self.boot_dump_scalar(c"WPR2.hi_val", u64::from(wpr2_hi >> 4));
        self.boot_dump_scalar(c"WPR2.frtsOffset", self.wpr.frts_offset);
        self.boot_dump_scalar(c"WPR2.frtsSize", self.wpr.frts_size);
        self.boot_dump_scalar(c"WPR2.gspFwWprStart", self.wpr.gsp_fw_wpr_start);
        self.boot_dump_scalar(c"WPR2.gspFwWprEnd", self.wpr.gsp_fw_wpr_end);
        self.boot_dump_scalar(c"BOOTERLOAD.t0_ns", now_ns());
    }

    /// Booter Load ran to its halt, with SEC2 mailbox0/1 `m0`/`m1`. `.status` is what stock's
    /// `s_executeBooterUcode_TU102` returns for them: `NV_OK`, or `NV_ERR_GENERIC` when mailbox0 is not 0. Stock's
    /// dump prints `.status` only after `NV_OK` (it returns before the dump otherwise); this one also prints a
    /// rejected boot, whose mailboxes are what a failed boot needs.
    pub(super) fn boot_dump_booter_result(&self, phase: BooterPhase, m0: u32, m1: u32) {
        let status = if m0 == 0 { 0 } else { nv_rs_core::gpu::display::display_channels::NV_ERR_GENERIC };
        let (mailbox0, mailbox1, result) = match phase {
            BooterPhase::Cold => (
                c"BOOTERLOAD_RESULT.mailbox0",
                c"BOOTERLOAD_RESULT.mailbox1",
                c"BOOTERLOAD_RESULT.status",
            ),
            BooterPhase::Resume => (
                c"RESUME_BOOTERLOAD_RESULT.mailbox0",
                c"RESUME_BOOTERLOAD_RESULT.mailbox1",
                c"RESUME_BOOTERLOAD_RESULT.status",
            ),
        };
        self.boot_dump_scalar(mailbox0, u64::from(m0));
        self.boot_dump_scalar(mailbox1, u64::from(m1));
        self.boot_dump_scalar(result, u64::from(status));
    }

    /// GSP mailbox0 and DEBUGINFO, and the time since `t0`: in seconds while waiting for the status queue, in
    /// nanoseconds when it is linked. The wait loop prints `INITDONE.t0_ns` before polling. `t0` is taken before the scrubber and
    /// FRTS, so it is an earlier epoch than `BOOTERLOAD.t0_ns` (taken as the Booter starts): subtract the two before
    /// comparing either with stock's.
    pub(super) fn boot_dump_initdone(&self, t0: u64, which: InitDone) {
        if !self.boot_dump {
            return;
        }
        let mb0 = self.frd(GSP, 0x040);
        let dbg = self.frd(GSP, flcn_off::DEBUGINFO);
        let dt = now_ns() - t0;
        let (dt_tag, dt, mb0_tag, dbg_tag): (&CStr, u64, &CStr, &CStr) = match which {
            InitDone::Waiting => (
                c"INITDONE.wait_s",
                dt / NS_PER_S,
                c"INITDONE.wait_mailbox0",
                c"INITDONE.wait_DEBUGINFO",
            ),
            InitDone::Linked => (
                c"INITDONE.dt_ns",
                dt,
                c"INITDONE.mailbox0",
                c"INITDONE.DEBUGINFO",
            ),
        };
        self.boot_dump_scalar(dt_tag, dt);
        self.boot_dump_scalar(mb0_tag, u64::from(mb0));
        self.boot_dump_scalar(dbg_tag, u64::from(dbg));
    }
}
