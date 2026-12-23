//! A kernel-internal GM200 GR channel that loads a copy of the golden context
//! and proves GR ran with it: SET_OBJECT MAXWELL_B, a GR semaphore release
//! (3D `SET_REPORT_SEMAPHORE`, executed by GR) and a host semaphore release.
//!
//! RAMFC from 580 `_nv028300rm` with the GM200 bodies of its KernelChannel
//! slots (setter `_nv005971rm`, chip word 0x1a). Shared with GV100
//! (`fifo::initialize_ramfc`): GPFIFO 0x48/0x4c, 0x10 = 0xface, 0x84 =
//! 0x20400000, 0x94 = 0x30000000 | device mask, 0x30 acquire, 0xf8 =
//! 0x10003080, 0xe8 = chid, 0xe4 = privileged. GM200 differences:
//! * +0x458 `_nv028000rm`: 0x9c = 0x100 (GV100 empty);
//! * +0x530 `_nv028016rm`: only 0xfc bit 0 (no VEID in 0xfc/0x218); the bit
//!   comes from slot +0x1c0 of the `gpu+0x22d0` object, not traced, written 0
//!   here (nouveau gk104 also leaves it clear);
//! * +0x560, +0x590, +0x5a0, +0x5b0, +0x5b8 empty: no 0xf4 flags, no method
//!   buffer (0x220/0x224), no 0xac CE-valid bit.
//!
//! USERD words (OBJFIFO +0x3a0, GM200 `_nv027748rm`) encode as on GV100
//! (`fifo::userd_words`). The instance block is MMU v1
//! (`pmu_vaspace_v1::Space`) with the engine pointer at 0x210/0x214.
//!
//! The space maps the context copy and the golden global buffers in the
//! golden order, so every VA the saved image holds stays valid, then one work
//! area: GPFIFO at +0, pushbuffer at +0x1000, semaphores at +0x2000.
//!
//! USERD through BAR1. A Maxwell host only binds a channel when 0x2254 (the
//! BAR1 address of the USERD area) is enabled: without it the bind fails
//! with code 2 in 0x252c (SNOOP_WITHOUT_BAR1, seen on the M40), and the host
//! learns of GP_PUT updates by snooping BAR1 writes to that area. 580 does
//! this in KernelFifo PostLoad (`_nv040427rm`: channels * 0x200 bytes of
//! USERD mapped in BAR1, 0x2254 = offset >> 12 | 1 << 28 through
//! `_nv040417rm`, `fifo::load::set_bar1_userd_base`). The legacy Maxwell path
//! has no BAR1 space, so the test channel builds a temporary one: an MMU v1
//! space (`pmu_vaspace_v1::Space`) mapping a USERD block of (chid + 1) *
//! 0x200 bytes, bound at 0x1704 as KernelBus `_nv039290rm` does (0x8000_0000
//! | target << 28 | inst >> 12, then 0x1710 & 3 polled to 0). The channel
//! USERD is block + chid * 0x200 and GP_PUT is written through PCI BAR1.
//! Teardown restores 0x2254 and 0x1704 to the values read before.
//!
//! Context header. After copying the golden image, 580 `_nv033190rm` (the
//! per-channel golden load) rewrites the header of the copy through GR slots
//! whose GM200 bodies are: 0x10f0 `_nv033191rm` (0xf4 = 0xf8 = 0), 0xde8
//! `_nv031765rm` (0x20 = zcull VA shifted right by 8), 0xdf0 `_nv031758rm`
//! (0x2c = PM VA shifted the same way), `_nv033828rm` (0x28 bit 3), 0xe40
//! `_nv033720rm` (0x28 bit 6); 0x1190,
//! 0x1198, 0xe08 and 0xe10 return 0. The function itself writes 0x14/0x18
//! (patch buffer VA), 0x10 (patch count), 0x1c (zcull mode 0/1/2) and 0x28
//! (PM mode). Field names from nvgpu gm20b `ctxsw_prog`; nouveau gf100 writes
//! the same offsets. Here: no zcull and no PM buffer, a zeroed patch buffer
//! of one page with count 0, and 0x1c = 1 (no zcull ctxsw, the value the
//! golden header gets before the save). Not traced: the default zcull mode of
//! 580's context object (+0x48).
//! Deviation, declared: 580 maps USERD from the top of BAR1 (flags 0x4a4,
//! downward); here it sits at the first address of the space.
use super::golden_channel_gm200::{engine_pointer, Backings, ENGINE_PTR_HI, ENGINE_PTR_LO};
use super::golden_run_gm200::Vram;
use super::golden_run_gm200::{checked_topology, KEYS};
use super::gr_golden::{is_pri_error, Io, GR_STATUS};
use super::gr_golden_gm200::{commit_global_buffers, Buffers, Sizes};
use super::legacy_hal::fifo as lfifo;
use super::legacy_hal::MmioOp;
use super::pmu_vaspace_v1::{
    directory_bytes, directory_bytes_at, table_bytes, Backing, Layout, Space,
};
use crate::fifo::userd_words;
use crate::mmu::ramin::Aperture;
use nv_rs_abi::NvStatus;

pub const BIG_PAGE_SHIFT: u8 = super::golden_run_gm200::BIG_PAGE_SHIFT;
pub const MAXWELL_B: u32 = 0xb197;
pub const WORK_BYTES: u64 = 0x4000;
pub const GPFIFO_OFFSET: u64 = 0;
pub const GPFIFO_ENTRIES: u32 = 0x200;
pub const PUSH_OFFSET: u64 = 0x1000;
pub const GR_SEM_OFFSET: u64 = 0x2000;
pub const HOST_SEM_OFFSET: u64 = 0x2010;
pub const GR_PAYLOAD: u32 = 0xcafe_0001;
pub const HOST_PAYLOAD: u32 = 0xcafe_0002;
/// The GR runlist.
pub const RUNLIST: u32 = 0;
pub const PFIFO_PREEMPT: u32 = 0x2634;
pub const PFIFO_INTR: u32 = 0x2100;
pub const GR_INTR: u32 = 0x40_0100;
/// FIFO state read after the run attempt, before teardown (diagnostic only):
/// PMC enable, BAR1 block, PBDMA map 0, scheduler disable, 0x2254
/// (host load), bind error code, runlist 0 info, PFIFO intr enable.
pub const FIFO_REGS: [u32; 15] = [
    0x200, BAR1_BLOCK, 0x2390, 0x2630, 0x2254, 0x252c, 0x2284, 0x2140,
    // Bring-up probe: all three PBDMA GET/fetch regs — which PBDMA served the
    // test channel, and did its GET advance past entry 0?
    0x40_0050, 0x42_0050, 0x44_0050, 0x42_0048, 0x42_004c, 0x44_0048, 0x44_004c,
];
/// `FIFO_REGS` values, then the channel CCSR instance word.
pub const FIFO_WORDS: usize = FIFO_REGS.len() + 1;
/// KernelBus `_nv039290rm`: the BAR1 block register.
pub const BAR1_BLOCK: u32 = 0x1704;
/// Polled after the BAR1 bind until bits 0..1 clear.
pub const BAR1_BIND_STATUS: u32 = 0x1710;
/// `fifo::load::BAR1_USERD_BASE`.
pub const BAR1_USERD_BASE: u32 = crate::fifo::load::BAR1_USERD_BASE;
/// USERD bytes per channel (`_nv040366rm`).
pub const USERD_BYTES: u64 = 0x200;

/// The 0x1704 value that binds a BAR1 instance block in video memory.
pub const fn bar1_block(inst: u64) -> u32 {
    0x8000_0000 | ((inst >> 12) as u32 & 0x0fff_ffff)
}

/// The 0x2254 value for a USERD area at `bar1_offset`, enabled (what
/// `fifo::load::set_bar1_userd_base(io, 1, bar1_offset)` writes).
pub const fn userd_base_word(bar1_offset: u64) -> u32 {
    ((bar1_offset >> 12) as u32 & 0x0fff_ffff) | 1 << 28
}

/// Bytes of the USERD block that holds `chid`, rounded up to a page.
pub const fn userd_block_bytes(chid: u32) -> u64 {
    ((chid as u64 + 1) * USERD_BYTES).div_ceil(0x1000) * 0x1000
}

/// CPU access to PCI BAR1.
pub trait Bar1 {
    /// Maps `bytes` of BAR1 from `offset` for the CPU.
    fn bar1_map(&mut self, offset: u64, bytes: u64) -> bool;
    /// Writes a word at `offset` inside the mapping.
    fn bar1_write32(&mut self, offset: u64, value: u32) -> bool;
    fn bar1_unmap(&mut self);
}

/// GR and host error state read with `FIFO_REGS` (diagnostic only): GR
/// exception, FECS host interrupt status, FECS mailboxes 0, 1 and 6 (error
/// code), FECS current and new context, PBDMA 0 interrupts 0 and 1, PFIFO
/// MMU fault id, sched error code, engine 0 status, PBDMA 0 status, MMU fault
/// slot 0 (inst, address low/high, info), PFIFO intr.
pub const ERR_REGS: [u32; 18] = [
    0x40_0108, 0x40_9c18, 0x40_9800, 0x40_9804, 0x40_9818, 0x40_9b00, 0x40_9b04, 0x4_0108,
    0x4_0148, 0x2a00, 0x254c, 0x2640, 0x3080, 0x2800, 0x2804, 0x2808, 0x280c, 0x2100,
];
/// Read before anything is written (PFIFO intr, MMU fault id, GR engine status,
/// sched error), to tell errors left by an earlier open from this run.
pub const ENTRY_REGS: [u32; 4] = [0x2100, 0x2a00, 0x2640, 0x254c];
/// The context header words `_nv033190rm` rewrites, in this order.
pub const HEADER_WORDS: [u64; 9] = [0x10, 0x14, 0x18, 0x1c, 0x20, 0x28, 0x2c, 0xf4, 0xf8];
/// Patch buffer: one zeroed page, count 0.
pub const PATCH_BYTES: u64 = 0x1000;
/// Header +0x1c: zcull mode "no context switch".
pub const ZCULL_MODE_NO_CTXSW: u32 = 1;

/// Diagnostic values the run hands to [`Report`] as it reads them, by index:
/// `ERR_REGS` values from [`REPORT_ERR`], golden header words (at
/// `HEADER_WORDS`, before the rewrite) from [`REPORT_HEADER`]. Kept out of
/// [`Outcome`] so the kernel build moves no large struct (no memcpy).
pub const REPORT_ERR: usize = 0;
pub const REPORT_HEADER: usize = ERR_REGS.len();
pub const REPORT_ENTRY: usize = REPORT_HEADER + HEADER_WORDS.len();
/// Golden header words outside the rewrite (gm20b ctxsw_prog: context count,
/// GPC count, priv ctl, misc options, priv access map, context id, magic
/// 0x600dc0de at 0xfc), read from the golden image and then from the copy.
pub const PROBE_WORDS: [u64; 10] = [0x0, 0x4, 0x8, 0xc, 0x3c, 0xa0, 0xa4, 0xa8, 0xf0, 0xfc];
/// Bytes of the golden image scanned for nonzero words and copy mismatches.
pub const PROBE_SCAN_BYTES: u64 = 0x4000;
pub const REPORT_PROBE: usize = REPORT_ENTRY + ENTRY_REGS.len();
pub const REPORT_COPY: usize = REPORT_PROBE + PROBE_WORDS.len();
/// Nonzero golden words and golden/copy mismatches in the first
/// `PROBE_SCAN_BYTES`, as `nonzero | mismatches << 16`.
pub const REPORT_SCAN: usize = REPORT_COPY + PROBE_WORDS.len();
/// Interrupt status registers acknowledged at entry (PFIFO intr, GR intr, FECS
/// host intr through its clear register 0x409c20), as nouveau's handlers clear
/// them: an earlier run's error left pending (run 9: CTXSW_TIMEOUT sched error)
/// would stop this channel. The interrupt is not serviced while the legacy
/// runtime runs with live_pci_irq=0. Declared deviation: 580 clears these from
/// its interrupt handlers.
pub const ACK_REGS: [(u32, u32); 3] = [
    (0x2100, 0x2100),
    (0x40_0100, 0x40_0100),
    (0x40_9c18, 0x40_9c20),
];
/// Read on failure after `ERR_REGS`: CTXSW mailboxes 2..5 and 7, GR trapped
/// method address/data/code, subchannel 0 class, FECS and GPCCS CPUCTL.
pub const FAIL_REGS: [u32; 11] = [
    0x40_9808, 0x40_980c, 0x40_9810, 0x40_9814, 0x40_981c, 0x40_0704, 0x40_0708, 0x40_0110,
    0x40_4200, 0x40_9100, 0x41_a100,
];
/// `ACK_REGS` status values at entry, then `FAIL_REGS`.
pub const REPORT_ACK: usize = REPORT_SCAN + 1;
pub const REPORT_FAIL: usize = REPORT_ACK + ACK_REGS.len();
/// GR intr and FECS host intr when the host semaphore was seen.
pub const REPORT_AT_HOST: usize = REPORT_FAIL + FAIL_REGS.len();
/// Patch list entries written (0 when the topology check refused).
pub const REPORT_PATCH: usize = REPORT_AT_HOST + 2;
/// The two mark semaphores at the end of the run.
pub const REPORT_MARKS: usize = REPORT_PATCH + 1;
/// Context header magic (gm20b `ctxsw_prog` main and local headers, +0xfc).
pub const CTX_MAGIC: u32 = 0x600d_c0de;
/// Local (FECS and GPC segment) header magic, nvgpu gm20b
/// `ctxsw_prog_local_magic_value`.
pub const CTX_LOCAL_MAGIC: u32 = 0xad0b_ecab;
/// How many magic words the golden image holds, then the offsets of the first
/// `MAGIC_SLOTS` (main header, FECS and GPC local headers expected).
pub const MAGIC_SLOTS: usize = 12;
pub const REPORT_MAGIC: usize = REPORT_MARKS + MARK_PAYLOADS.len();
/// Per-GPC GPCCS state read at entry (GPC g at 0x502000 + g * 0x8000): falcon
/// CPUCTL (+0x100), falcon mailbox0/1 (+0x040/+0x044), CTXSW mailbox 0 and 6
/// (+0x800/+0x818). The golden image has no GPC local headers (run 18), so
/// GPCCS may not have taken part in the save.
pub const GPCCS_REGS: [u32; 5] = [0x100, 0x040, 0x044, 0x800, 0x818];
pub const GPCCS_GPCS: u32 = 6;
pub const REPORT_GPCCS: usize = REPORT_MAGIC + 1 + MAGIC_SLOTS;
/// Nonzero golden words in the first `HEADER_DUMP_BYTES` (main, FECS local and
/// the expected GPC local headers), as offset << 16 | low 16 bits and, next
/// slot, the full value; at most `HEADER_DUMP_SLOTS` pairs.
pub const HEADER_DUMP_BYTES: u64 = 0x800;
pub const HEADER_DUMP_SLOTS: usize = 40;
pub const REPORT_DUMP: usize = REPORT_GPCCS + GPCCS_REGS.len() * GPCCS_GPCS as usize;
/// GPC MMU and FB MMU registers at entry (after the golden run's
/// `init_gpc_mmu`).
pub const MMU_REGS: [u32; 10] = [
    0x41_8880, 0x41_8890, 0x41_8894, 0x41_88b0, 0x41_88b4, 0x41_88b8, 0x10_0c80, 0x10_0cc4,
    0x10_0cc8, 0x10_0ccc,
];
pub const REPORT_MMU: usize = REPORT_DUMP + 2 * HEADER_DUMP_SLOTS;
/// 0x400500 at entry (then set to 0x10001).
pub const REPORT_FIFO_ACCESS: usize = REPORT_MMU + MMU_REGS.len();
pub const GR_FIFO_ACCESS: u32 = 0x40_0500;
pub const REPORT_COUNT: usize = REPORT_FIFO_ACCESS + 1;
/// Probe23: FE/ctxsw state sweep at the end of every run (pass AND wedge), so
/// the hanging state can be diffed against the passing one. FE range + FECS
/// ctxsw mailboxes/current-ctx + object table + MME/memfmt ESRs.
pub const WEDGE_REGS: [u32; 71] = [
    0x40_4154, 0x40_4170, 0x40_4194, 0x40_41c0, 0x40_41c4, 0x40_41d0, 0x40_41d4, 0x40_41d8,
    0x40_41ec, 0x40_41f0, 0x40_4200, 0x40_4204, 0x40_4208, 0x40_420c, 0x40_4210, 0x40_4214,
    0x40_4218, 0x40_421c, 0x40_4220, 0x40_4224, 0x40_4228, 0x40_422c, 0x40_4230, 0x40_4234,
    0x40_4238, 0x40_423c, 0x40_4240, 0x40_4490, 0x40_4600, 0x40_64c8, 0x40_9800, 0x40_9808,
    0x40_980c, 0x40_9810, 0x40_9814, 0x40_9818, 0x40_981c, 0x40_9b04, 0x40_9b08, 0x40_9b0c,
    0x40_9c18, 0x40_9c1c, 0x40_9c20, 0x41_a018,
    0x40_5b60, 0x40_5b64, 0x40_5b68, 0x40_5b6c, 0x40_5b70, 0x40_5b74, 0x40_5b78, 0x40_5b7c,
    0x40_5b80, 0x40_5b84, 0x40_5b88, 0x40_5b8c, 0x40_5b90, 0x40_5b94, 0x40_5b98, 0x40_5b9c,
    0x40_5ba0, 0x40_5ba4, 0x40_5ba8, 0x40_5bac, 0x40_5bb0, 0x40_0088,
    0x40_0704, 0x40_0708, 0x40_060c, 0x40_4488, 0x40_5b00,
];
/// Probe23: ctx-image register-shadow words (region-8 save list mirrors
/// 0x405b00/10/20/60 at image offsets 0x244/0x248/0x24c/0x250), template then
/// slot copy.
pub const SHADOW_OFFSETS: [u64; 4] = [0x244, 0x248, 0x24c, 0x250];
pub const REPORT_WEDGE: usize = REPORT_COUNT + 1;
pub const REPORT_SHADOW: usize = REPORT_WEDGE + WEDGE_REGS.len();
/// Probe53: full test instance block dump (0x0..0x230 step 4) at run end,
/// for word-level diff against the libcuda channel instance.
pub const REPORT_INST: usize = REPORT_SHADOW + 2 * SHADOW_OFFSETS.len();
/// Probe56: FE MME store readbacks (class, method>>2) at end of run:
/// (0xb1c0,0x92) (0xb197,0x92) (0xb1c0,0x80) (0xb197,0x80) (0xb1c0,0x6c0)
/// (0xb197,0x6c0) (0xb1c0,0) (0xb197,0). Index written without trigger bit31;
/// data reg read back. Lives past the 140-word REPORT_INST dump.
pub const REPORT_STORE: usize = REPORT_INST + 140;
/// Probe60: mid-run (post-load, pre-doorbell) full instance dump
/// inst+0x40..0x230 step4 (120 words) for fair-timing diff vs libcuda.
pub const REPORT_MID: usize = REPORT_STORE + 8;
pub const INST_DUMP_WORDS: usize = 0x230 / 4;
/// The TSG holding the test channel. 580 schedules every channel inside a TSG
/// (runlist TSG header, then the channel entries; preempt by TSG).
pub const TSG_ID: u32 = 0;
/// Maxwell 8-byte TSG header runlist entry, as nouveau `gk110_runl_insert_cgrp`
/// and nvgpu gm20b `ram_rl_entry` write it: id, type TSG (bit 13), timeslice
/// scale 3 (bits 14..17), timeout 128 (bits 18..25), channel count (bits 26..31).
/// The GM200 580 writer was not traced (the V100 one uses 16-byte entries with
/// the same scale 3 / timeout 0x80).
pub const fn tsg_header(tsg_id: u32, channels: u32) -> [u32; 2] {
    match lfifo::encode_runlist_tsg_gm200(tsg_id, channels as u8, 3, 128) {
        Some(words) => words,
        // Only evaluated in const context: an out-of-range header fails the build.
        None => panic!("test-channel TSG header out of range"),
    }
}
/// TSG preempt (`0x2634`, type TSG bit 24).
pub const PREEMPT_TSG: u32 = 0x0100_0000;

/// Collects register writes as patch list entries (address, value), the form
/// 580 `_nv033771rm` uses in patch mode for a channel's context (as nvgpu
/// `gr_gk20a_commit_global_ctx_buffers(patch = true)` and nouveau's mmio list).
struct PatchList<'a, E: Vram> {
    e: &'a mut E,
    base: u64,
    count: u32,
}

impl<E: Vram> Io for PatchList<'_, E> {
    fn read32(&mut self, _offset: u32) -> u32 {
        0
    }
    fn write32(&mut self, offset: u32, value: u32) {
        if u64::from(self.count + 1) * 8 <= PATCH_BYTES {
            let at = self.base + u64::from(self.count) * 8;
            Vram::write32(self.e, at, offset);
            Vram::write32(self.e, at + 4, value);
            self.count += 1;
        }
    }
    fn delay_us(&mut self, _microseconds: u32) {}
}

/// The global buffer commit for the channel's own buffer VAs, into the patch
/// buffer at `patch`, with the sizes and geometry the golden run used.
/// Returns the entry count (0 when the topology check refuses).
#[inline(never)]
pub fn write_patch<E: Io + Vram>(e: &mut E, patch: u64, buffers: &Buffers) -> u32 {
    let Ok(topo) = checked_topology(e) else {
        return 0;
    };
    let mut sizes = Sizes::gm200_defaults();
    sizes.clamp(u32::from(KEYS.tpc_per_pes_limit));
    let geometry = topo.geometry(&KEYS);
    let mut list = PatchList {
        e,
        base: patch,
        count: 0,
    };
    if !commit_global_buffers(&mut list, buffers, &sizes, &geometry) {
        return 0;
    }
    list.count
}

/// Receives diagnostic values (see [`REPORT_ERR`]).
pub trait Report {
    fn report(&mut self, index: usize, value: u32);
}

/// The header words written into the context copy, `HEADER_WORDS` order.
pub const fn header_values(patch_va: u64) -> [u32; 9] {
    [
        0,
        patch_va as u32,
        (patch_va >> 32) as u32,
        ZCULL_MODE_NO_CTXSW,
        0,
        0,
        0,
        0,
        0,
    ]
}

/// `ACQUIRE` with no timeout (`fifo` `acquire_word` for 0 ms, disabled).
pub const RAMFC_ACQUIRE: u32 = 0x7fff_f902;
const POLLS: u32 = 200_000;

/// The GM200 RAMFC stores after the zero fill of 0x200 bytes, in 580's
/// slot order.
pub fn ramfc_words(chid: u32, gpfifo_va: u64, userd: u64, pb_variant: u32) -> [(u32, u32); 12] {
    let [userd_lo, userd_hi] = userd_words(userd, Aperture::Video).unwrap_or([0, 0]);
    [
        (0x48, gpfifo_va as u32),
        (
            0x4c,
            ((gpfifo_va >> 32) as u32 & 0xff) | (GPFIFO_ENTRIES.trailing_zeros() << 16),
        ),
        (0x10, 0xface),
        (0x9c, 0x100),
        (0x84, 0x2040_0000),
        (0x94, 0x3000_0001),
        (0x30, RAMFC_ACQUIRE),
        (0xf8, 0x1000_3080),
        (0xe8, chid & 0xfff),
        // Probe33: variant9 sets privileged (libcuda channel e4=0x20).
        (0xe4, if pb_variant == 9 { 0x20 } else { 0 }),
        (0x08, userd_lo),
        (0x0c, userd_hi),
    ]
}

/// Incrementing method header (`SEC_OP_INC_METHOD`).
/// Host SEMAPHORED: release, 4-byte, RELEASE_WFI disabled (bit 20), so the
/// release does not wait for GR to go idle.
pub const HOST_RELEASE: u32 = 0x0110_0002;
/// The same release waiting for idle first.
pub const HOST_RELEASE_WFI: u32 = 0x0100_0002;
/// Pushbuffer words: host release (no WFI), mark 0 (host release with WFI:
/// GR idle with the channel's context, no GR method yet), SET_OBJECT, mark 1
/// (WFI), GR semaphore, mark 2 (WFI).
pub const PUSH_WORDS: usize = 200;
/// Marks 1 and 2 follow the host semaphore at this stride.
pub const MARK_STRIDE: u64 = 0x10;
pub const MARK_PAYLOADS: [u32; 3] = [0xcafe_0003, 0xcafe_0004, 0xcafe_0005];

pub const fn method(subch: u32, mthd: u32, count: u32) -> u32 {
    0x2000_0000 | (count << 16) | (subch << 13) | (mthd >> 2)
}

/// The pushbuffer: host semaphore release (4 bytes), SET_OBJECT, GR semaphore
/// release (one word). The host release comes first so a run tells whether the
/// channel was fetched before any GR method (FECS state at that moment is
/// reported, `REPORT_AT_HOST`).
#[cfg(test)]
pub fn push_words(gr_sem_va: u64, host_sem_va: u64) -> [u32; PUSH_WORDS] {
    push_words_class(gr_sem_va, host_sem_va, MAXWELL_B)
}

/// [`push_words`] binding an arbitrary class (bring-up probe: compute 0xb1c0).
#[cfg(test)]
pub fn push_words_class(gr_sem_va: u64, host_sem_va: u64, class: u32) -> [u32; PUSH_WORDS] {
    let mut words = [0u32; PUSH_WORDS];
    push_words_class_into(&mut words, gr_sem_va, host_sem_va, class);
    words
}

///-push_words_class`] writing into a caller buffer (out of line: the replica
/// body must not grow `run_class`'s stack frame past the kernel bound).
#[inline(never)]
pub fn push_words_class_into(
    words: &mut [u32; PUSH_WORDS],
    gr_sem_va: u64,
    host_sem_va: u64,
    class: u32,
) -> usize {
    let mut at = 0usize;
    build_push_words(gr_sem_va, host_sem_va, class, 0, |w| {
        words[at] = w;
        at += 1;
    });
    at
}

/// Streams the pushbuffer words through `emit` (no caller array — the kernel
/// stack bound forbids an 800-byte local). Returns the word count.
#[inline(never)]
pub fn build_push_words<F: FnMut(u32)>(
    gr_sem_va: u64,
    host_sem_va: u64,
    class: u32,
    pb_variant: u32,
    mut emit: F,
) -> usize {
    let host = |va: u64, payload: u32, release: u32| {
        [
            method(0, 0x10, 4),
            (va >> 32) as u32 & 0xff,
            va as u32,
            payload,
            release,
        ]
    };
    let mark = |n: usize| {
        host(
            host_sem_va + (n as u64 + 1) * MARK_STRIDE,
            MARK_PAYLOADS[n],
            HOST_RELEASE_WFI,
        )
    };
    let mut at = 0;
    let mut put = |chunk: &[u32]| {
        for &w in chunk {
            emit(w);
            at += 1;
        }
    };
    // Bring-up probe: libcuda binds compute on subchannel 1 (PB0 headers
    // 0x20012000 decode subch=1); mirror that for the compute class so the test
    // channel isolates class handling from subchannel choice.
    let subch = if class == 0xb1c0 { 1 } else { 0 };
    // Probe27 (2026-12-23): temporal split across two GPFIFO entries.
    // Variant 6 (entry0): everything up to and including CWD write #1
    // (VEID63 VALUE 832), terminated by a host release. Variant 7 (entry1):
    // the VALUE-changing write #2 (VEID63 VALUE 831), the remaining fresh
    // VEIDs, mark1, GR release, mark2. The driver waits for entry0's host
    // release, delays, then rings PUT=2 — seconds between the two writes
    // to the same VEID. Pass => drain is merely slow; hang => never drains.
    // Probe52: entry1 (second GPFIFO entry after a verified preempt cycle):
    // SET_OBJECT + GR semaphore release to the caller's (alt) semaphore VA.
    if pb_variant == 20 {
        put(&[method(subch, 0, 1), class]);
        put(&[
            method(subch, 0x1b00, 4),
            (gr_sem_va >> 32) as u32 & 0xff,
            gr_sem_va as u32,
            GR_PAYLOAD,
            0x1000_0000,
        ]);
        return at;
    }
    if pb_variant == 6 {
        put(&host(host_sem_va, HOST_PAYLOAD, HOST_RELEASE));
        put(&mark(0));
        put(&[method(subch, 0, 1), class]);
        if class == 0xb1c0 {
            for &(hdr, data) in &[
                (0x2001_2040u32, 0x0000_0000u32),
                (0x2001_2085, 0x0100_0000),
                (0x2001_20c4, 0x0000_0502),
            ] {
                put(&[hdr, data]);
            }
        }
        put(&[method(subch, 0x248, 1), 0x0003_403f]);
        put(&host(host_sem_va, HOST_PAYLOAD, HOST_RELEASE));
        return at;
    }
    if pb_variant == 7 {
        put(&[method(subch, 0x248, 1), 0x0003_3fff]);
        for veid in (0..63u32).rev() {
            put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
        }
        put(&mark(1));
        put(&[
            method(subch, 0x1b00, 4),
            (gr_sem_va >> 32) as u32 & 0xff,
            gr_sem_va as u32,
            GR_PAYLOAD,
            0x1000_0000,
        ]);
        put(&mark(2));
        return at;
    }
    put(&host(host_sem_va, HOST_PAYLOAD, HOST_RELEASE));
    put(&mark(0));
    put(&[method(subch, 0, 1), class]);
    if class == 0xb1c0 {
        // Bisect probe: libcuda's real PB0 method sequence after SET_OBJECT
        // (dumped 2026-12-21, 172 words). Subchannel-1 headers verbatim; the
        // tail semaphore address is patched to the test GR semaphore page.
        // Bisect outcome (Dec 22): countdown, cluster and setup x3 all pass in
        // isolation; the tail semaphore blocked because the replica emitted
        // only 3 of its 4 data words (count=4) — the FE consumed mark1's
        // header as the 4th word and released to a wild VA. Full replica
        // restored with the complete 4-word tail.
        for &(hdr, data) in &[
            (0x2001_2040u32, 0x0000_0000u32),
            (0x2001_2085, 0x0100_0000),
            (0x2001_20c4, 0x0000_0502),
        ] {
            put(&[hdr, data]);
        }
        for &(hdr, data) in &[] as &[(u32, u32)] {
            put(&[hdr, data]);
        }
        put(&[
            0x2004_26c0,
            (gr_sem_va >> 32) as u32 & 0xff,
            gr_sem_va as u32,
            1,
            0,
        ]);
    }
    // Probe23: PB-variant countdown (module param test_pb_variant):
    // 0 = stock 71 descending (VEID 63..0 VALUE 832 + repeats VEID 63..57
    // VALUE 831); 1 = 64 fresh VEIDs only (VALUE 832, passes); 2 = 64 fresh +
    // 6 repeats VEID 63..58 SAME VALUE 832 (variant A, hangs). Word =
    // (VALUE<<8)|VEID.
    match pb_variant {
        8 => {
            // Probe31: variant1 PB shape (64 fresh); replay skipped in run_class.
            for veid in (0..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
        }
        1 | 9 | 10 | 11 | 15 | 17 | 18 | 19 | 22 | 23 => {
            for veid in (0..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
        }
        2 => {
            for veid in (0..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
            for veid in (58..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
        }
        3 => {
            // Probe25: VALUE change at write #2 (VEID63 832 -> 831), then the
            // remaining fresh VEIDs at 832. Hangs => VALUE-change-before-
            // consumed is the hazard per se, independent of slot fill.
            put(&[method(subch, 0x248, 1), 0x0003_403f]);
            put(&[method(subch, 0x248, 1), 0x0003_3fff]);
            for veid in (0..63u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
        }
        4 => {
            // Probe25 control: all 64 writes VALUE 831 (never 832).
            for veid in (0..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_3f00 | veid]);
            }
        }
        5 => {
            // Probe25: 64 fresh VALUE 832 + repeats VEID63..58 at VALUE 830.
            for veid in (0..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
            for veid in (58..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_3e00 | veid]);
            }
        }
        11 | 12 | 13 | 14 => {
            for veid in (0..64u32).rev() {
                put(&[method(subch, 0x248, 1), 0x0003_4000 | veid]);
            }
        }
        _ => {
            for k in 0..71u32 {
                put(&[method(subch, 0x248, 1), 0x0003_403f - k]);
            }
        }
    }
    put(&mark(1));
    put(&[
        method(subch, 0x1b00, 4),
        (gr_sem_va >> 32) as u32 & 0xff,
        gr_sem_va as u32,
        GR_PAYLOAD,
        0x1000_0000,
    ]);
    put(&mark(2));
    at
}

/// Streams the pushbuffer words straight to VRAM (no caller array — the
/// kernel stack bound forbids an 800-byte local). Returns the word count.
#[inline(never)]
pub fn write_push_words<E: Vram>(
    e: &mut E,
    base: u64,
    gr_sem_va: u64,
    host_sem_va: u64,
    class: u32,
    pb_variant: u32,
) -> usize {
    let mut off = 0u64;
    build_push_words(gr_sem_va, host_sem_va, class, pb_variant, |w| {
        Vram::write32(e, base + off, w);
        off += 4;
    });
    (off / 4) as usize
}

/// One GPFIFO entry for `words` 32-bit words at `va`.
pub const fn gpfifo_entry(va: u64, words: u32) -> [u32; 2] {
    [(va as u32) & !3, ((va >> 32) as u32 & 0xff) | (words << 10)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: NvStatus,
    /// 0 prepare, 1 runlist submit, 2 host semaphore, 3 GR semaphore,
    /// 4 teardown, 5 done.
    pub step: u32,
    pub gr_sem: u32,
    pub host_sem: u32,
    pub ccsr: u32,
    pub pfifo_intr: u32,
    pub gr_intr: u32,
    pub gr_status: u32,
    /// `FIFO_REGS` values, then the CCSR instance word.
    pub fifo: [u32; FIFO_WORDS],
    /// 0x1704 and 0x2254 before the run, then GP_PUT read back through
    /// PRAMIN after the BAR1 write (1 when BAR1 reached the USERD block).
    pub bar1: [u32; 3],
    /// False when the channel reached PFIFO and its retirement (TSG preempt and empty
    /// runlist) was not confirmed: the channel stays bound and BAR1 keeps the USERD
    /// space, and the caller must not activate the runtime.
    pub retired: bool,
}

fn exec<I: Io>(io: &mut I, op: MmioOp) -> bool {
    match op {
        MmioOp::Write32 { reg, val } => {
            io.write32(reg, val);
            true
        }
        MmioOp::Read32 { reg } => {
            let _ = io.read32(reg);
            true
        }
        MmioOp::Poll32 { reg, mask, expect } => poll(io, reg, mask, expect),
    }
}

fn poll<I: Io>(io: &mut I, reg: u32, mask: u32, expect: u32) -> bool {
    for _ in 0..POLLS {
        let v = io.read32(reg);
        if is_pri_error(v) {
            return false;
        }
        if v & mask == expect {
            return true;
        }
        io.delay_us(1);
    }
    false
}

fn poll_vram<E: Vram + Io>(e: &mut E, phys: u64, expect: u32) -> (bool, u32) {
    let mut v = 0;
    for _ in 0..POLLS {
        v = Vram::read32(e, phys);
        if v == expect {
            return (true, v);
        }
        Io::delay_us(e, 1);
    }
    (false, v)
}

/// Unmaps the CPU view when this run mapped it, then puts 0x2254 and 0x1704
/// back.
fn bar1_restore<E: Io + Bar1>(e: &mut E, old: [u32; 2], mapped: bool) {
    if mapped {
        e.bar1_unmap();
    }
    Io::write32(e, BAR1_USERD_BASE, old[1]);
    Io::write32(e, BAR1_BLOCK, old[0]);
}

fn alloc_zeroed<V: Vram>(v: &mut V, bytes: u64) -> Option<u64> {
    let phys = v.alloc(bytes, 0x1000)?;
    v.zero(phys, bytes);
    Some(phys)
}

/// Builds the channel on `chid`, runs it and tears it down. `golden` is the
/// golden run's memory; its context is copied, the global buffers are shared.
/// One-shot replay of an (addr, data) FE method-init list via the METHOD
/// trigger (out of line to keep `run_class`'s stack frame bounded).
#[inline(never)]
fn replay_alias_list<E: Io>(e: &mut E, list: &[u8]) {
    if list.is_empty() {
        return;
    }
    let mut last_data = 0u32;
    let mut first = true;
    for chunk in list.as_chunks::<8>().0 {
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if first || data != last_data {
            Io::write32(e, super::gr_golden::FE_METHOD_DATA, data);
            last_data = data;
            first = false;
        }
        Io::write32(e, super::gr_golden::FE_METHOD_ADDR, addr | 0x8000_0000);
    }
}

pub fn run<E: Io + Vram + Bar1 + Report>(
    e: &mut E,
    chid: u32,
    golden: &Backings,
    pb_variant: u32,
    alias_list: &[u8],
) -> Outcome {
    run_class(e, chid, golden, MAXWELL_B, alias_list, pb_variant)
}

/// [`run`] binding an arbitrary class (bring-up probe: compute 0xb1c0).
pub fn run_class<E: Io + Vram + Bar1 + Report>(
    e: &mut E,
    chid: u32,
    golden: &Backings,
    class: u32,
    alias_list: &[u8],
    pb_variant: u32,
) -> Outcome {
    let mut out = Outcome {
        status: NvStatus::OK,
        step: 0,
        gr_sem: 0,
        host_sem: 0,
        ccsr: 0,
        pfifo_intr: 0,
        gr_intr: 0,
        gr_status: 0,
        fifo: [0; FIFO_WORDS],
        bar1: [0; 3],
        retired: true,
    };
    let mem = (|| {
        let inst = alloc_zeroed(e, 0x1000)?;
        // Probe47: variant11 puts the space at PDE960 (libcuda-like); the
        // directory must cover entries up to the limit's PDE.
        let dir_bytes = match pb_variant {
            11 => directory_bytes_at(0xf000_0000, BIG_PAGE_SHIFT),
            12 => directory_bytes_at(0x0800_0000, BIG_PAGE_SHIFT),
            13 => directory_bytes_at(0x4000_0000, BIG_PAGE_SHIFT),
            14 => directory_bytes_at(0x8000_0000, BIG_PAGE_SHIFT),
            15 => directory_bytes_at(0x1_0000_0000, BIG_PAGE_SHIFT),
            _ => directory_bytes(BIG_PAGE_SHIFT),
        };
        let dir = alloc_zeroed(e, dir_bytes)?;
        let table = alloc_zeroed(e, table_bytes(BIG_PAGE_SHIFT))?;
        let ctx = e.alloc(golden.ctx_bytes.div_ceil(0x1000) * 0x1000, 0x1000)?;
        let work = alloc_zeroed(e, WORK_BYTES)?;
        let block = alloc_zeroed(e, userd_block_bytes(chid))?;
        let runlist = alloc_zeroed(e, 0x1000)?;
        let b_inst = alloc_zeroed(e, 0x1000)?;
        let b_dir = alloc_zeroed(e, directory_bytes(BIG_PAGE_SHIFT))?;
        let b_table = alloc_zeroed(e, table_bytes(BIG_PAGE_SHIFT))?;
        let patch = alloc_zeroed(e, PATCH_BYTES)?;
        Some([
            inst, dir, table, ctx, work, block, runlist, b_inst, b_dir, b_table, patch,
        ])
    })();
    let Some([inst, dir, table, ctx, work, block, runlist, b_inst, b_dir, b_table, patch]) = mem
    else {
        out.status = crate::rmapi::status::NO_MEMORY;
        return out;
    };
    let userd = block + u64::from(chid) * USERD_BYTES;
    for (i, &reg) in ENTRY_REGS.iter().enumerate() {
        let value = Io::read32(e, reg);
        e.report(REPORT_ENTRY + i, value);
    }
    for (i, &off) in HEADER_WORDS.iter().enumerate() {
        let value = Vram::read32(e, golden.ctx + off);
        e.report(REPORT_HEADER + i, value);
    }
    for g in 0..GPCCS_GPCS {
        for (i, &reg) in GPCCS_REGS.iter().enumerate() {
            let value = Io::read32(e, 0x50_2000 + g * 0x8000 + reg);
            e.report(REPORT_GPCCS + g as usize * GPCCS_REGS.len() + i, value);
        }
    }
    // GR FIFO access on before the channel runs (gr_load leaves it to here).
    let fifo_access = Io::read32(e, GR_FIFO_ACCESS);
    e.report(REPORT_FIFO_ACCESS, fifo_access);
    Io::write32(e, GR_FIFO_ACCESS, 0x1_0001);
    for (i, &reg) in MMU_REGS.iter().enumerate() {
        let value = Io::read32(e, reg);
        e.report(REPORT_MMU + i, value);
    }
    for (i, &(status, clear)) in ACK_REGS.iter().enumerate() {
        let value = Io::read32(e, status);
        e.report(REPORT_ACK + i, value);
        if value != 0 && value != u32::MAX {
            Io::write32(e, clear, value);
        }
    }
    for (i, &off) in PROBE_WORDS.iter().enumerate() {
        let value = Vram::read32(e, golden.ctx + off);
        e.report(REPORT_PROBE + i, value);
    }
    e.copy(ctx, golden.ctx, golden.ctx_bytes);
    for (i, &off) in PROBE_WORDS.iter().enumerate() {
        let value = Vram::read32(e, ctx + off);
        e.report(REPORT_COPY + i, value);
    }
    // Bring-up probe (theory B): if the copied ctx image carries the graphics
    // class id (0xb197) in a header word, GPCCS/FE may treat the ctx as graphics
    // and stall at SET_OBJECT(0xb1c0). Scan the copy for 0xb197 dwords and, for
    // the compute run, rewrite them to the compute class. Report index 221:
    // match count | first-offset << 16.
    if class == 0xb1c0 {
        let mut hits = 0u32;
        let mut first_off = 0u32;
        let mut off = 0u64;
        while off < golden.ctx_bytes {
            let w = Vram::read32(e, ctx + off);
            if w == MAXWELL_B {
                if hits == 0 {
                    first_off = off as u32;
                }
                hits += 1;
                if hits <= 8 {
                    Vram::write32(e, ctx + off, 0xb1c0);
                }
            }
            off += 4;
        }
        e.report(221, hits | first_off << 16);
        e.flush();
    }
    let (mut nonzero, mut mismatches) = (0u32, 0u32);
    let mut off = 0;
    while off < PROBE_SCAN_BYTES.min(golden.ctx_bytes) {
        let a = Vram::read32(e, golden.ctx + off);
        nonzero += u32::from(a != 0);
        mismatches += u32::from(a != Vram::read32(e, ctx + off));
        off += 4;
    }
    e.report(REPORT_SCAN, nonzero | mismatches << 16);
    let mut found = 0u32;
    let mut off = 0;
    while off < golden.ctx_bytes {
        let word = Vram::read32(e, golden.ctx + off);
        if word == CTX_MAGIC || word == CTX_LOCAL_MAGIC {
            if (found as usize) < MAGIC_SLOTS {
                e.report(REPORT_MAGIC + 1 + found as usize, off as u32);
            }
            found += 1;
        }
        off += 4;
    }
    e.report(REPORT_MAGIC, found);
    let mut slot = 0;
    let mut off = 0;
    while off < HEADER_DUMP_BYTES.min(golden.ctx_bytes) && slot < HEADER_DUMP_SLOTS {
        let word = Vram::read32(e, golden.ctx + off);
        if word != 0 {
            e.report(REPORT_DUMP + 2 * slot, off as u32);
            e.report(REPORT_DUMP + 2 * slot + 1, word);
            slot += 1;
        }
        off += 4;
    }

    let Ok(mut space) = Space::new(Layout {
        big_page_shift: BIG_PAGE_SHIFT,
        va_base: match pb_variant {
            11 => 0xf000_0000,
            12 => 0x0800_0000,
            13 => 0x4000_0000,
            14 => 0x8000_0000,
            15 => 0x1_0000_0000,
            _ => 0,
        },
        instance_block: inst,
        directory: dir,
        table,
    }) else {
        out.status = NvStatus::INVALID_ARGUMENT;
        return out;
    };
    let maps = [
        (ctx, golden.ctx_bytes),
        (golden.bundle, golden.bundle_bytes),
        (golden.pagepool, golden.pagepool_bytes),
        (golden.attrib, golden.attrib_bytes),
        (work, WORK_BYTES),
        (patch, PATCH_BYTES),
    ];
    let mut vas = [0u64; 6];
    // Probe59: variant23 backs the work buffer with sysmem (mapped
    // System like libcuda's GPFIFO/pushbuffer pages). Indexed loop (not
    // zipped iterators) to keep run_class's stack frame bounded.
    for i in 0..6usize {
        let (phys, bytes) = maps[i];
        let backing = if pb_variant == 23 && i == 4 {
            Backing::System
        } else {
            Backing::Video
        };
        match space.map(phys, bytes, backing) {
            Ok(v) => vas[i] = v,
            Err(status) => {
                out.status = status;
                return out;
            }
        }
    }
    let (ctx_va, work_va, patch_va) = (vas[0], vas[4], vas[5]);
    for (&off, value) in HEADER_WORDS.iter().zip(header_values(patch_va)) {
        Vram::write32(e, ctx + off, value);
    }
    let buffers = Buffers {
        pagepool_va: vas[2],
        pagepool_bytes: golden.pagepool_bytes,
        bundle_va: vas[1],
        attrib_va: vas[3],
    };
    let patched = write_patch(e, patch, &buffers);
    e.report(REPORT_PATCH, patched);
    Vram::write32(e, ctx + 0x10, patched);
    if space
        .writes(|phys, value| {
            Vram::write32(e, phys, value);
            Ok(())
        })
        .is_err()
    {
        out.status = NvStatus::INVALID_ARGUMENT;
        return out;
    }
    for (phys, value) in space.instance_words() {
        Vram::write32(e, phys, value);
    }
    let (lo, hi) = engine_pointer(ctx_va);
    Vram::write32(e, inst + ENGINE_PTR_LO, lo);
    Vram::write32(e, inst + ENGINE_PTR_HI, hi);
    for (off, value) in ramfc_words(chid, work_va + GPFIFO_OFFSET, userd, pb_variant) {
        Vram::write32(e, inst + u64::from(off), value);
    }
    // Probe58: variant22 defers PB+entry write until after runlist submit
    // (GPCCS load), mimicking libcuda's write-PB0-after-bind ordering.
    let mut push_len = 0usize;
    if pb_variant != 22 {
        push_len = write_push_words(
            e,
            work + PUSH_OFFSET,
            work_va + GR_SEM_OFFSET,
            work_va + HOST_SEM_OFFSET,
            class,
            pb_variant,
        );
        let entry = gpfifo_entry(work_va + PUSH_OFFSET, push_len as u32);
        Vram::write32(e, work + GPFIFO_OFFSET, entry[0]);
        Vram::write32(e, work + GPFIFO_OFFSET + 4, entry[1]);
    }
    if pb_variant == 6 {
        let push_len1 = write_push_words(
            e,
            work + PUSH_OFFSET + 0x2000,
            work_va + GR_SEM_OFFSET,
            work_va + HOST_SEM_OFFSET,
            class,
            7,
        );
        let entry1 = gpfifo_entry(work_va + PUSH_OFFSET + 0x2000, push_len1 as u32);
        Vram::write32(e, work + GPFIFO_OFFSET + 8, entry1[0]);
        Vram::write32(e, work + GPFIFO_OFFSET + 12, entry1[1]);
    }
    if pb_variant == 19 {
        let push_len1 = write_push_words(
            e,
            work + PUSH_OFFSET + 0x2000,
            work_va + GR_SEM_OFFSET + 0x1000,
            work_va + HOST_SEM_OFFSET,
            class,
            20,
        );
        let entry1 = gpfifo_entry(work_va + PUSH_OFFSET + 0x2000, push_len1 as u32);
        Vram::write32(e, work + GPFIFO_OFFSET + 8, entry1[0]);
        Vram::write32(e, work + GPFIFO_OFFSET + 12, entry1[1]);
    }
    let tsg = const { tsg_header(TSG_ID, 1) };
    let rl = lfifo::encode_runlist_channel_v1([0, 0, (inst as u32) | chid, (inst >> 32) as u32]);
    for (i, w) in [tsg[0], tsg[1], rl[0], rl[1]].into_iter().enumerate() {
        Vram::write32(e, runlist + 4 * i as u64, w);
    }
    e.flush();
    // Maxwell TLB invalidate for the new directory (as in golden_run_gm200); the
    // runlist is not submitted unless it completed.
    if !super::golden_run_gm200::invalidate_tlb(e, dir) {
        out.status = super::gr_golden::TIMEOUT;
        return out;
    }

    // BAR1: a space mapping the USERD block, bound at 0x1704, 0x2254 set,
    // the block mapped for the CPU.
    let Ok(mut bar1) = Space::new(Layout {
        big_page_shift: BIG_PAGE_SHIFT,
        va_base: 0,
        instance_block: b_inst,
        directory: b_dir,
        table: b_table,
    }) else {
        out.status = NvStatus::INVALID_ARGUMENT;
        return out;
    };
    let block_bytes = userd_block_bytes(chid);
    let userd_bar1 = match bar1.map(block, block_bytes, Backing::Video) {
        Ok(va) => va,
        Err(status) => {
            out.status = status;
            return out;
        }
    };
    if bar1
        .writes(|phys, value| {
            Vram::write32(e, phys, value);
            Ok(())
        })
        .is_err()
    {
        out.status = NvStatus::INVALID_ARGUMENT;
        return out;
    }
    for (phys, value) in bar1.instance_words() {
        Vram::write32(e, phys, value);
    }
    e.flush();
    // BAR1 is not bound unless its invalidate completed.
    if !super::golden_run_gm200::invalidate_tlb(e, b_dir) {
        out.status = super::gr_golden::TIMEOUT;
        return out;
    }
    let old = [Io::read32(e, BAR1_BLOCK), Io::read32(e, BAR1_USERD_BASE)];
    out.bar1[0] = old[0];
    out.bar1[1] = old[1];
    Io::write32(e, BAR1_BLOCK, bar1_block(b_inst));
    if !poll(e, BAR1_BIND_STATUS, 0x3, 0) {
        bar1_restore(e, old, false);
        out.status = super::gr_golden::TIMEOUT;
        return out;
    }
    Io::write32(e, BAR1_USERD_BASE, userd_base_word(userd_bar1));
    if !e.bar1_map(userd_bar1, block_bytes) {
        bar1_restore(e, old, false);
        out.status = NvStatus::NOT_SUPPORTED;
        return out;
    }

    // Bind, enable, schedule, kick.
    // `_nv027818rm` (FORCE_CTX_RELOAD, bit 8), then the enable `_nv040207rm`
    // (bit 10). The first run used only the former and the channel stayed
    // disabled.
    exec(e, lfifo::ccsr_bind_mmio(chid, inst, 0));
    let cur = Io::read32(e, lfifo::ccsr_status_reg(chid));
    exec(e, lfifo::ccsr_enable_mmio(chid, cur));
    let cur = Io::read32(e, lfifo::ccsr_status_reg(chid));
    exec(e, lfifo::ccsr_enable_set_mmio(chid, cur));
    // Bring-up probe: force FECS/GPCCS/BE clocks on and LEAVE them on (stock's
    // ctxsw_reset forces then restores; our FE ctxsw user state stays 0, i.e. the
    // ctxsw firmware never engages, possibly leaving the GPC method consumer
    // clock-gated so the FE method queue never drains past ~64 entries).
    for (reg, note_id) in [
        (crate::gpu::gr_golden::FECS_FORCE_CLK, 0x4d58_0bd4u32),
        (crate::gpu::gr_golden::GPCCS_FORCE_CLK, 0x4d58_0bd5u32),
        (crate::gpu::gr_golden::BE_FORCE_CLK, 0x4d58_0bd6u32),
    ] {
        let prev = Io::read32(e, reg);
        e.report(0, prev);
        let _ = note_id;
        Io::write32(e, reg, prev | 0x10);
        let _ = Io::read32(e, reg);
    }
    // Probe37 (2026-12-23): GR interrupt enables (stock first-open block,
    // b3 trace t=217516: 0x40013c=0x3901f3, 0x400140=0x100, 0x400148=0x110).
    // Our bring-up never writes 0x4001xx. If FE trap recovery is interrupt-
    // driven (FECS firmware clears the CWD VALUE-change trap on GR intr),
    // mask=0 wedges the FE forever at the trap. Readbacks reported at
    // REPORT_COUNT / REPORT_PROBE+3 / +4.
    Io::write32(e, 0x40_013c, 0x3901_f3);
    Io::write32(e, 0x40_0140, 0x100);
    Io::write32(e, 0x40_0148, 0x110);
    let en0 = Io::read32(e, 0x40_013c);
    let en1 = Io::read32(e, 0x40_0140);
    let en2 = Io::read32(e, 0x40_0148);
    e.report(REPORT_COUNT, en0);
    e.report(REPORT_PROBE + 3, en1);
    e.report(REPORT_PROBE + 4, en2);
    let mut submitted = true;
    for op in lfifo::encode_runlist_submit_mmio((runlist >> 12) as u32, 0, 2, RUNLIST) {
        submitted &= exec(e, op);
    }
    if submitted {
        out.step = 2;
        // Bring-up probe: replay the aliased compute method-init list with this
        // channel's ctx current (after load, before the doorbell) — if the FE
        // method store is per-context, the compute entries land in this ctx.
        // Probe31: pb_variant 8 = variant1 PBshape but SKIP the pre-doorbell
        // replay. If compute then traps like libcuda (method 0), the FE
        // method store is per-ctx and loaded copies start empty.
        if pb_variant != 8 {
            replay_alias_list(e, alias_list);
        }
        // Probe55: mid-run fetch-state dump (post-load, pre-doorbell) for a
        // fair-timing compare vs libcuda's GPCCS-written inst words
        // (+0x50..+0x74). Reports at REPORT_PROBE+10..19 (+20 = load poll).
        let loaded = poll(e, 0x40_9b00, 0x8000_0000, 0x8000_0000);
        e.report(REPORT_PROBE + 20, u32::from(loaded));
        for i in 0..10u32 {
            let v = Vram::read32(e, inst + 0x50 + 4 * u64::from(i));
            e.report(REPORT_PROBE + 10 + i as usize, v);
        }
        // Probe60: full mid-run inst dump +0x40..0x230 (120 words).
        for i in 0..120u32 {
            let v = Vram::read32(e, inst + 0x40 + 4 * u64::from(i));
            e.report(REPORT_MID + i as usize, v);
        }
        // Probe58: variant22 writes PB+GPFIFO entry only now (post-load),
        // like libcuda (PB0 written after bind-submit load). If GPCCS
        // stamps load state from entry0 at load, this now traps at
        // SET_OBJECT (0x80070000) like libcuda.
        if pb_variant == 22 {
            push_len = write_push_words(
                e,
                work + PUSH_OFFSET,
                work_va + GR_SEM_OFFSET,
                work_va + HOST_SEM_OFFSET,
                class,
                pb_variant,
            );
            let entry = gpfifo_entry(work_va + PUSH_OFFSET, push_len as u32);
            Vram::write32(e, work + GPFIFO_OFFSET, entry[0]);
            Vram::write32(e, work + GPFIFO_OFFSET + 4, entry[1]);
            e.report(REPORT_PROBE + 21, push_len as u32);
            e.flush();
        }
        // Probe44 (2026-12-23): variant10 idles the loaded ctx 5s before the
        // doorbell (libcuda's channel loads at bind, kicks seconds later).
        // If idle preempt/save corrupts FE state, this now traps at SET_OBJECT.
        if pb_variant == 10 {
            for _ in 0..500 {
                Io::delay_us(e, 10_000);
            }
        }
        // Probe49 (2026-12-23): variant17 forces a preempt/save + reload cycle
        // before the doorbell (libcuda's ctx is preempted by other channels
        // between bind-load and kick). If firmware save corrupts FE state in
        // the slot image, this now traps at SET_OBJECT like libcuda.
        if pb_variant == 18 {
            // Probe51: VERIFIED preempt+resubmit cycle (probe49's engagement
            // was unconfirmed). Reports: REPORT_COUNT=preempted,
            // REPORT_PROBE+8=resubmitted, +9=0x409b00 after reload poll.
            Io::write32(e, PFIFO_PREEMPT, PREEMPT_TSG | TSG_ID);
            let preempted = poll(e, PFIFO_PREEMPT, 1 << 20, 0);
            e.report(REPORT_COUNT, u32::from(preempted));
            for _ in 0..100 {
                Io::delay_us(e, 10_000);
            }
            let mut resubmitted = true;
            for op in lfifo::encode_runlist_submit_mmio((runlist >> 12) as u32, 0, 2, RUNLIST) {
                resubmitted &= exec(e, op);
            }
            e.report(REPORT_PROBE + 8, u32::from(resubmitted));
            let _loaded = poll(e, 0x40_9b00, 0x8000_0000, 0x8000_0000);
            let cur_inst = Io::read32(e, 0x40_9b00);
            e.report(REPORT_PROBE + 9, cur_inst);
        }
        let gp_put = u64::from(chid) * USERD_BYTES + u64::from(lfifo::USERD_GP_PUT_OFFSET);
        let _ = e.bar1_write32(gp_put, 1);
        e.flush();
        out.bar1[2] = Vram::read32(e, userd + u64::from(lfifo::USERD_GP_PUT_OFFSET));
        let (ok, v) = poll_vram(e, work + HOST_SEM_OFFSET, HOST_PAYLOAD);
        out.host_sem = v;
        if ok {
            let gr = Io::read32(e, GR_INTR);
            e.report(REPORT_AT_HOST, gr);
            let fecs = Io::read32(e, 0x40_9c18);
            e.report(REPORT_AT_HOST + 1, fecs);
            out.step = 3;
            if pb_variant == 6 {
                // Probe27: let the FE drain entry0's CWD update for a full
                // second before exposing entry1's VALUE-changing write.
                for _ in 0..100 {
                    e.delay_us(10_000);
                }
                let _ = e.bar1_write32(gp_put, 2);
                e.flush();
            }
            let (ok, v) = poll_vram(e, work + GR_SEM_OFFSET, GR_PAYLOAD);
            out.gr_sem = v;
            if ok {
                out.step = 4;
            }
            if ok && pb_variant == 19 {
                // Probe52: entry0 fully executed. Verified preempt/save +
                // reload cycle (firmware saves FE state into the slot image
                // at preempt; restore at resubmit), then entry1 (minimal
                // SET_OBJECT + alt semaphore). SET_OBJECT trap here =>
                // save/restore corruption (the libcuda mechanism candidate).
                Io::write32(e, PFIFO_PREEMPT, PREEMPT_TSG | TSG_ID);
                let preempted = poll(e, PFIFO_PREEMPT, 1 << 20, 0);
                e.report(REPORT_COUNT, u32::from(preempted));
                for _ in 0..100 {
                    e.delay_us(10_000);
                }
                let mut resubmitted = true;
                for op in lfifo::encode_runlist_submit_mmio((runlist >> 12) as u32, 0, 2, RUNLIST) {
                    resubmitted &= exec(e, op);
                }
                e.report(REPORT_PROBE + 8, u32::from(resubmitted));
                let _loaded = poll(e, 0x40_9b00, 1 << 31, 1 << 31);
                let cur9b = Io::read32(e, 0x40_9b00);
                e.report(REPORT_PROBE + 9, cur9b);
                let _ = e.bar1_write32(gp_put, 2);
                e.flush();
                let (ok3, v3) = poll_vram(e, work + GR_SEM_OFFSET + 0x1000, GR_PAYLOAD);
                out.gr_sem = v3;
                e.report(REPORT_PROBE + 5, v3);
                if !ok3 {
                    out.step = 3;
                }
            }
            if out.step != 4 && pb_variant != 18 && pb_variant != 19 {
                // Probe39: wait for the trap latch, then the exact stock
                // sequence (`_nv032696rm` + `_nv033529rm`): FIFO access off
                // (both bits), read trap regs, W1C intr, FIFO on. Loop <=8x.
                // Probe38 serviced before the latch set and cleared only
                // bit16; both fixed here.
                for _ in 0..8 {
                    let mut ta = 0u32;
                    for _ in 0..200_000 {
                        ta = Io::read32(e, 0x40_0704);
                        if ta != 0 {
                            break;
                        }
                        Io::delay_us(e, 10);
                    }
                    if ta == 0 {
                        break;
                    }
                    let cur = Io::read32(e, GR_FIFO_ACCESS);
                    Io::write32(e, GR_FIFO_ACCESS, cur & !0x1_0001);
                    let td = Io::read32(e, 0x40_0708);
                    e.report(REPORT_PROBE + 5, ta);
                    e.report(REPORT_PROBE + 6, td);
                    let intr = Io::read32(e, 0x40_0100);
                    e.report(REPORT_PROBE + 7, intr);
                    if intr != 0 {
                        Io::write32(e, 0x40_0100, intr);
                    }
                    Io::write32(e, GR_FIFO_ACCESS, cur | 0x1_0001);
                    let (ok2, v2) = poll_vram(e, work + GR_SEM_OFFSET, GR_PAYLOAD);
                    out.gr_sem = v2;
                    e.report(REPORT_PROBE + 8, v2);
                    if ok2 {
                        out.step = 4;
                        break;
                    }
                }
            }
        } else {
            out.gr_sem = Vram::read32(e, work + GR_SEM_OFFSET);
        }
    } else {
        out.step = 1;
    }
    out.ccsr = Io::read32(e, lfifo::ccsr_status_reg(chid));
    out.pfifo_intr = Io::read32(e, PFIFO_INTR);
    out.gr_intr = Io::read32(e, GR_INTR);
    out.gr_status = Io::read32(e, GR_STATUS);
    for (slot, &reg) in out.fifo.iter_mut().zip(FIFO_REGS.iter()) {
        *slot = Io::read32(e, reg);
    }
    for (i, &reg) in ERR_REGS.iter().enumerate() {
        let value = Io::read32(e, reg);
        e.report(REPORT_ERR + i, value);
    }
    for (i, &reg) in FAIL_REGS.iter().enumerate() {
        let value = Io::read32(e, reg);
        e.report(REPORT_FAIL + i, value);
    }
    // Probe23: wedge/pass state sweep (live regs + ctx-image shadow words).
    for (i, &reg) in WEDGE_REGS.iter().enumerate() {
        let value = Io::read32(e, reg);
        e.report(REPORT_WEDGE + i, value);
    }
    for (i, &off) in SHADOW_OFFSETS.iter().enumerate() {
        let value = Vram::read32(e, golden.ctx + off);
        e.report(REPORT_SHADOW + i, value);
        let value = Vram::read32(e, ctx + off);
        e.report(REPORT_SHADOW + SHADOW_OFFSETS.len() + i, value);
    }
    // Probe53: dump own instance block (pre-teardown) for diff vs libcuda.
    for i in 0..INST_DUMP_WORDS {
        let value = Vram::read32(e, inst + 4 * i as u64);
        e.report(REPORT_INST + i, value);
    }
    // Probe56: FE MME store readbacks (select index without trigger, read data).
    for (i, &(cls, idx)) in [
        (0xb1c0u32, 0x92u32),
        (0xb197, 0x92),
        (0xb1c0, 0x80),
        (0xb197, 0x80),
        (0xb1c0, 0x6c0),
        (0xb197, 0x6c0),
        (0xb1c0, 0x0),
        (0xb197, 0x0),
    ]
    .iter()
    .enumerate()
    {
        Io::write32(
            e,
            super::gr_golden::FE_METHOD_ADDR,
            (idx << 16) | cls,
        );
        let v = Io::read32(e, super::gr_golden::FE_METHOD_DATA);
        e.report(REPORT_STORE + i, v);
    }
    for i in 0..MARK_PAYLOADS.len() {
        let value = Vram::read32(e, work + HOST_SEM_OFFSET + (i as u64 + 1) * MARK_STRIDE);
        e.report(REPORT_MARKS + i, value);
    }
    out.fifo[FIFO_REGS.len()] = Io::read32(e, lfifo::NV_PCCSR_CHANNEL_INST_BASE + chid * 8);

    // Teardown: disable, preempt, empty runlist, unbind.
    let cur = Io::read32(e, lfifo::ccsr_status_reg(chid));
    exec(e, lfifo::ccsr_disable_mmio(chid, cur));
    Io::write32(e, PFIFO_PREEMPT, PREEMPT_TSG | TSG_ID);
    let preempted = poll(e, PFIFO_PREEMPT, 1 << 20, 0);
    let mut emptied = true;
    for op in lfifo::encode_runlist_submit_mmio((runlist >> 12) as u32, 0, 0, RUNLIST) {
        emptied &= exec(e, op);
    }
    if preempted && emptied {
        exec(e, lfifo::ccsr_unbind_mmio(chid));
        bar1_restore(e, old, true);
    } else {
        out.retired = false;
    }
    if out.step == 4 {
        if preempted && emptied {
            out.step = 5;
        } else {
            out.status = super::gr_golden::TIMEOUT;
        }
    } else {
        out.status = super::gr_golden::TIMEOUT;
    }
    out
}

#[cfg(test)]
#[path = "test_channel_gm200_tests.rs"]
mod tests;
