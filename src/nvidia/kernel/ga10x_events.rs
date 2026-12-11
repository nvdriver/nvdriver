//! RM events from the engines' non-stall interrupts, for GA10x GPUs and for nvdriver's GV100.
//!
//! libcuda waits for GPU work on RM events: an OS-event file it registered for a subdevice notifier (GR0, a copy
//! engine) gets a dataless event when the engine's non-stall interrupt fires (NVIDIA: `kgraphicsServiceNotification
//! Interrupt`, `kceNonstallIntrService` -> `engineNonStallIntrNotify` -> `nv_post_event`). Without it, blocking-sync
//! waits end only at libcuda's 100 ms fallback.
//!
//! GA10x: NVIDIA's kernel side clears the engine's LEAF bit (`intrClearLeafVector`:
//! `NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_LEAF(v / 32)` = bit v % 32, write 1 to clear), re-arms the top level
//! (`intrRetriggerTopLevel`: the subtree's TOP_EN cleared and set again, so whatever is still pending re-asserts),
//! and on Turing–Ada single-MSI writes `NV_PCFG + NV_XVE_CYA_2` (`0x0008_8704 = 0`, `kbifRearmMSI_GM107` /
//! `unix_intr.c:586-596`) to release the XVE MSI latch. The handler uses up to eight MSI-X vectors, falling back
//! to MSI and then INTx. The GR0 / CE non-stall vectors come from GSP-RM's kernel interrupt table.
//!
//! GV100: the engines' non-stall interrupts are the PMC non-stall tree (`NV_PMC_INTR(1)` 0x104, enables set 0x164 /
//! clear 0x184), one bit per engine as `NV_PTOP_DEVICE_INFO` gives it (nouveau `gk104_top_parse`). Sources: GR
//! 0x400120 bit 1, each copy engine's `CE_INTR_STATUS` 0x104410 + 0x80 i bit 1 (write 1 to clear). The MSI re-arms by
//! `NV_XVE` 0x88704 = 0 (nouveau `gp100_pci_msi_rearm`). The callbacks wrap nvdriver's own (`LIVE_IRQ_OPS`) on the
//! GPU's one MSI when `live_pci_irq` is on, or run alone on its cold IRQ owner when it is off.
//!
//! The top halves only read and clear interrupt registers; the posting runs in the IRQ thread, where it tries the
//! RM API node's lock (rmapi_node.c `nv_rs_rmapi_engine_events`) and never waits for it. When the node stays busy
//! past the thread's tries, a deferred work item (rmapi_node.c `nv_rs_rmapi_engine_events_later`) posts what is
//! still pending once the lock is free ([`retry`]), so delivery never waits for another interrupt.
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{self, EINVAL, ENODEV};
use crate::irq::{IrqCallbacks, HANDLED, INTX, MSI, MSIX, NONE, WAKE_THREAD};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::bar0_poll;
use nv_rs_core::gpu::chip_arch::{
    execute_ga10x_top, BootId, Ga10xTopBus, Ga10xTopConfig, GspSingleMsiPolicy, Leaf0Masks,
};
use nv_rs_core::gpu::ga10x_gsp as fw;
use nv_rs_core::gpu::nvdisp_v0300;
use nv_rs_core::gpu::registers::RegisterIo;
use nv_rs_core::gpu::stage::GPU_IS_LOST;

unsafe extern "C" {
    fn nv_rs_irq_prepare(
        pci: *mut c_void,
        allowed: u32,
        max_vectors: u32,
        ops: *const IrqCallbacks,
        ctx: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_bind(irq: *mut c_void, ops: *const IrqCallbacks, ctx: *mut c_void) -> i32;
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close_lost(irq: *mut c_void) -> i32;
    fn nv_rs_irq_mode(irq: *const c_void) -> u32;
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_rmapi_engine_events(gpu: u32, mask: u32) -> i32;
    fn nv_rs_rmapi_engine_events_later();
    fn nv_rs_ga10x_events_enabled() -> bool;
}

#[cfg(not(nv_rs_edu_guest))]
fn fast_post_nonstall(gpu: u32, mask: u32) -> u32 {
    unsafe extern "C" {
        fn nv_rs_rmapi_fast_post_nonstall(gpu: u32, mask: u32) -> u32;
    }
    unsafe { nv_rs_rmapi_fast_post_nonstall(gpu, mask) }
}

#[cfg(nv_rs_edu_guest)]
fn fast_post_nonstall(_gpu: u32, mask: u32) -> u32 {
    mask
}

/// Event slots (fit in `u32` pending bitmask; REA-verified against 580.196.07 `nv-kernel.o_binary`
/// `gkflcnServiceNotificationInterrupt_IMPL` `0x1be430`, `ksec2ServiceNotificationInterrupt_IMPL` `0x2bd2d0`,
/// and `eventGetEngineTypeFromSubNotifyIndex` `0x329820`):
/// - `0` = GR0 (`MC_ENGINE_IDX_GR0` `0x54` / `NV2080_NOTIFIERS_GR0` `0x0c`)
/// - `1..=10` = CE0..9 (`MC_ENGINE_IDX_CE0..9` `0x0f..=0x18` / `NV2080_NOTIFIERS_CE0..9` `0x17..=0x20`)
/// - `11` = GSP stall (`MC_ENGINE_IDX_GSP` `0x32`, MSGQ async events)
/// - `12` = Display stall (`MC_ENGINE_IDX_DISP` `0x02` / `DISP_LOW` `0xb1` on R580, `0xb5` on GMCAPI/R620, head VBLANK timing)
/// - `13..=20` = NVDEC0..7 (`MC_ENGINE_IDX_NVDEC0..7` `0x41..=0x48` / `NV2080_NOTIFIERS_NVDEC0..7` `0x0e..=0x15`)
/// - `21..=24` = NVENC0..3 (`MC_ENGINE_IDX_MSENC0..3` `0x26..=0x29` / `NV2080_NOTIFIERS_MSENC0..2` `0x26..=0x28`, `MSENC3` `0xb7`)
/// - `25` = NVJPG0 (`MC_ENGINE_IDX_NVJPG0` `0x33` / `NV2080_NOTIFIERS_NVJPG0` `0x7e`)
/// - `26` = OFA0 (`MC_ENGINE_IDX_OFA0` `0x51` / `NV2080_NOTIFIERS_OFA0` `0x99`)
/// - `27` = SEC2 (`MC_ENGINE_IDX_SEC2` `0x2f` / `NV2080_NOTIFIERS_SEC2` `0x73`)
/// - `28` = FIFO/HOST (`MC_ENGINE_IDX_FIFO` `0x04` / `NV2080_NOTIFIERS_FIFO_EVENT_MTHD` `0x23`)
pub(crate) const SLOTS: usize = 29;
pub(crate) const SLOT_GSP: usize = 11;
pub(crate) const SLOT_DISP: usize = 12;
const SLOT_NVDEC0: usize = 13;
const SLOT_NVENC0: usize = 21;
const SLOT_NVJPG0: usize = 25;
const SLOT_OFA0: usize = 26;
const SLOT_SEC2: usize = 27;
const SLOT_FIFO: usize = 28;

/// Snapshot of deferred modeset IRQ work (vblank heads + hotplug masks) for one GPU,
/// collected under `nv_rs_rmapi_lock` and dispatched outside it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct PendingModeset {
    pub gpu_id: u32,
    pub vblank_heads: u32,
    pub plug_mask: u32,
    pub unplug_mask: u32,
}

/// Deferred `NV01_EVENT_KERNEL_CALLBACK` (`0x78`) / `EX` (`0x7e`) invocation decoded from
/// GSP `EVENT_POST_EVENT` (`0x1003`) or GA10x display `AWAKEN`/`WIN_SEM`/`RG_SEM` interrupts
/// under `nv_rs_rmapi_lock` and invoked after lock release.
#[derive(Clone, Copy, Default)]
pub(crate) struct PendingKernelCb {
    pub client: u32,
    pub class: u32,
    pub h_event: u32,
    pub data: u32,
    pub status: u32,
    pub callback_fn: u64,
    pub callback_arg: u64,
    pub ev_data: [u32; 2],
    pub ev_data_words: u8,
}

const KERNEL_CB_RING: usize = 512;

fn rd(pci: *mut c_void, a: u32) -> u32 {
    let mut v = u32::MAX;
    unsafe { nv_rs_pci_read32_irq(pci, u64::from(a), &mut v) };
    v
}

fn wr(pci: *mut c_void, a: u32, v: u32) {
    unsafe { nv_rs_pci_write32_irq(pci, u64::from(a), v) };
}

fn wr_checked(pci: *mut c_void, a: u32, v: u32) -> i32 {
    if pci.is_null() {
        return ENODEV;
    }
    unsafe { nv_rs_pci_write32_irq(pci, u64::from(a), v) }
}

/// Invokes a decoded `NV01_EVENT_KERNEL_CALLBACK` (`0x78`) or `EX` (`0x7e`) strictly outside RM
/// locks. Shared by GA10x GSP/display events and GV100 display AWAKEN events.
#[inline(never)]
unsafe fn invoke_kernel_cb(cb: PendingKernelCb) {
    if cb.callback_fn == 0 {
        return;
    }
    unsafe {
        if cb.class == nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK {
            let f: extern "C" fn(*mut c_void) = core::mem::transmute(cb.callback_fn as usize);
            f(cb.callback_arg as usize as *mut c_void);
        } else if cb.class == nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK_EX {
            let f: extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32) =
                core::mem::transmute(cb.callback_fn as usize);
            let mut ev_buf = cb.ev_data;
            let ev_ptr = if cb.ev_data_words != 0 {
                ev_buf.as_mut_ptr().cast::<c_void>()
            } else {
                core::ptr::null_mut()
            };
            f(
                cb.callback_arg as usize as *mut c_void,
                ev_ptr,
                cb.h_event,
                cb.data,
                cb.status,
            );
        }
    }
}

/// Lockless `RegisterIo` wrapper over hard-IRQ PCI BAR0 helpers (`nv_rs_pci_{read,write}32_irq`),
/// mapping PCIe bus-loss / PRI error readbacks (`bar0_poll::is_pri_fault_word`) to `GPU_IS_LOST`.
struct IrqRegIo(*mut c_void);

impl RegisterIo for IrqRegIo {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut v = u32::MAX;
        if self.0.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        if unsafe { nv_rs_pci_read32_irq(self.0, u64::from(offset), &mut v) } != 0 {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        if bar0_poll::is_pri_fault_word(v) {
            return Err(GPU_IS_LOST);
        }
        Ok(v)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if self.0.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        if unsafe { nv_rs_pci_write32_irq(self.0, u64::from(offset), value) } != 0 {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        Ok(())
    }
}

/// Posts the event slots in `pending` of nvdriver's GPU `gpu` from the IRQ thread: the RM API node's lock is only
/// tried, about every 50-100 us while `on`, for up to about 200 ms (the thread also runs nvdriver's own stall service
/// on a V100); slots not posted stay pending, and the deferred retry ([`retry`]) is scheduled for them.
fn post(gpu: u32, pending: &AtomicU32, on: &AtomicBool, posts: &AtomicU64, busy: &AtomicU64) {
    let mut tries = 0u32;
    loop {
        let p = pending.swap(0, Ordering::AcqRel);
        if p == 0 {
            return;
        }
        let n = unsafe { nv_rs_rmapi_engine_events(gpu, p) };
        if n >= 0 {
            posts.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        pending.fetch_or(p, Ordering::AcqRel);
        busy.fetch_add(1, Ordering::Relaxed);
        tries += 1;
        if !on.load(Ordering::Acquire) {
            return;
        }
        if tries > 2000 {
            unsafe { nv_rs_rmapi_engine_events_later() };
            return;
        }
        ga10x_gsp::sleep_us(75);
    }
}

// ---- GA10x ----

/// A GA10x GPU's events. Valid all-zero.
pub(crate) struct Events {
    pci: *mut c_void,
    irq: AtomicPtr<c_void>,
    /// Interrupt vector of each slot (non-stall for 0..11, stall for GSP/DISP), `u32::MAX` = none.
    vec: [u32; SLOTS],
    leaf: [u32; SLOTS],
    nleaf: usize,
    /// TOP_EN bits of the subtrees holding our leaves.
    top: u32,
    /// Precomputed leaf-0 (`INTR_LEAF(0)`) masks for the hardirq fast path.
    leaf0: Leaf0Masks,
    /// Architecture-gated single-MSI XVE rearm (`0x0008_8704 = 0`) and GA100+ GSP retrigger policy.
    msi_policy: GspSingleMsiPolicy,
    gpu: AtomicU32,
    on: AtomicBool,
    armed: AtomicBool,
    pending: AtomicU32,
    /// Bit `head` (0..4) set in hard IRQ when `NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING(head)` VBLANK fires.
    vblank_pending: AtomicU32,
    /// Bit `i` (0..32) set in hard IRQ from `NV_PDISP_FE_EVT_STAT_AWAKEN_WIN` (`0x611858`).
    awaken_win_pending: AtomicU32,
    /// Bit 0 set in hard IRQ from `NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER` (`0x61185c`, Core channel).
    awaken_core_pending: AtomicU32,
    /// Bitmask set in hard IRQ from `NV_PDISP_FE_EVT_STAT_WIN_SEM` (`0x611868`).
    win_sem_pending: AtomicU32,
    /// Per-head RG_SEM[0..5] bitmask set in hard IRQ from `0x611c00 + 4*head` bits 16..21.
    rg_sem_pending: [AtomicU32; 4],
    /// Hotplug/unplug displayId masks queued from GSP `EVENT_POST_EVENT` (`0x1003`) under `nv_rs_rmapi_lock`.
    hotplug_plug_pending: AtomicU32,
    hotplug_unplug_pending: AtomicU32,
    /// Serialized ring of deferred `0x78`/`0x7e` kernel event callbacks (producer: `nv_rs_gpu_events`
    /// under `nv_rs_rmapi_lock`; consumer: `ga10x_thread` / deferred retry outside all RM locks).
    kcb_ring: [core::cell::UnsafeCell<PendingKernelCb>; KERNEL_CB_RING],
    kcb_head: AtomicU32,
    kcb_tail: AtomicU32,
    kcb_lock: AtomicBool,
    kcb_draining: AtomicBool,
    kcb_stopped: AtomicBool,
    kcb_exec_active: AtomicBool,
    kcb_exec_client: AtomicU32,
    kcb_exec_handle: AtomicU32,
    irqs: AtomicU64,
    seen: [AtomicU64; SLOTS],
    posts: AtomicU64,
    busy: AtomicU64,
    /// Consecutive level-triggered stall fires without hardware source ack; masks slot at 8 to prevent IRQ storms.
    unhandled_gsp: AtomicU32,
    unhandled_disp: AtomicU32,
}

const INTR: u32 = 0xb8_0000;
/// `DEVICE_BASE(NV_PCFG) + NV_XVE_CYA_2` (`0x88000 + 0x704 = 0x0008_8704`).
/// Single-MSI EOI/rearm register on Maxwell–Ada (`ogkm-580.178.04` `kernel_bif_gm107.c:136-151`,
/// `g_kernel_bif_nvoc.c:261-271, 597-599`, `unix_intr.c:586-596`).
const MSI_REARM: u32 = 0x0008_8704;
/// `NV_PGSP_FALCON_IRQSCLR` (`0x110004`), `IRQSTAT` (`0x110008`), `INTR_RETRIGGER` (`0x1103e8`).
/// `INTR_RETRIGGER` is GA100+ only (`ogkm-580.178.04` `g_kernel_falcon_nvoc.c:645-649`,
/// `kernel_falcon_ga100.c:37-45`; no-op stub `kflcnIntrRetrigger_b3696a` on `TU102..TU117`).
const GSP_IRQSCLR: u32 = 0x11_0004;
const GSP_IRQSTAT: u32 = 0x11_0008;
const GSP_INTR_RETRIGGER: u32 = 0x11_03e8;
/// NVDisplay v04_01 low-latency interrupt registers (GA102, verified in 580.178.04 `nv-kernel.o_binary`):
/// - `0x611800 + 4*head`: `NV_PDISP_FE_EVT_STAT_HEAD_TIMING(head)` (W1C clear; `kheadResetPendingLastData_v03_00`,
///   `kheadResetRgLineIntrMask_v03_00`, `kheadHandleRgSemIntr_v04_01`).
/// - `0x611858`: `NV_PDISP_FE_EVT_STAT_AWAKEN_WIN` (read + W1C; `kdispReadAwakenChannelNumMask_v03_00`).
/// - `0x61185c`: `NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER` bit 0 = Core (read + W1C; `_kdispHandleAwakenChnMask`).
/// - `0x611868`: `NV_PDISP_FE_EVT_STAT_WIN_SEM` (read + W1C; `kdispHandleWinSemEvt_v04_01`).
/// - `0x611a00`: `NV_PDISP_FE_EVT_EN_OTHER` bit 26 (`0x0400_0000`) enables `WIN_SEM`.
/// - `0x611c00 + 4*head`: `NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING(head)` (read-only masked status;
///   bit 1 = `LAST_DATA` VBLANK, bit 2 = `RG_VBLANK`, bits 5..6 = `RG_LINE_A/B`, bits 16..21 = `RG_SEM[0..5]`).
/// - `0x611c30`: `NV_PDISP_FE_EVT_DISPATCH` (bit 8 = `AWAKEN`, bit 9 = `WIN_SEM`).
/// - `0x611d80 + 4*head`: `NV_PDISP_FE_EVT_EN_HEAD_TIMING(head)` (`kheadWriteVblankIntrEnable_KERNEL_v04_00`).
const PDISP_HEAD_TIMING_EVT_STAT_BASE: u32 = 0x61_1800;
const PDISP_EVT_STAT_AWAKEN_WIN: u32 = 0x61_1858;
const PDISP_EVT_STAT_AWAKEN_OTHER: u32 = 0x61_185c;
const PDISP_EVT_STAT_WIN_SEM: u32 = 0x61_1868;
const PDISP_EVT_EN_OTHER: u32 = 0x61_1a00;
const PDISP_EVT_EN_OTHER_WIN_SEM_BIT: u32 = 0x0400_0000;
const PDISP_HEAD_TIMING_STAT_BASE: u32 = 0x61_1c00;
const PDISP_EVT_DISPATCH: u32 = 0x61_1c30;
const PDISP_EVT_DISPATCH_AWAKEN_BIT: u32 = 1 << 8;
const PDISP_EVT_DISPATCH_WIN_SEM_BIT: u32 = 1 << 9;
const PDISP_HEAD_TIMING_EN_BASE: u32 = 0x61_1d80;
const PDISP_HEAD_TIMING_VBLANK_BIT: u32 = 0x2;
const PDISP_HEAD_TIMING_RG_VBLANK_BIT: u32 = 0x4;
const PDISP_HEAD_TIMING_RG_LINE_MASK: u32 = 0x60;
const PDISP_HEAD_TIMING_RG_SEM_MASK: u32 = 0x003f_0000;
const MAX_DISP_HEADS: u32 = 4;

impl Events {
    fn leaf_bits(&self, leaf: u32) -> u32 {
        let mut en = 0u32;
        for &v in self.vec.iter() {
            if v != u32::MAX && v / 32 == leaf {
                en |= 1 << (v % 32);
            }
        }
        en
    }

    fn mask_slot(&self, slot: usize) {
        let v = self.vec[slot];
        if v != u32::MAX {
            wr(self.pci, INTR + 0x1400 + 4 * (v / 32), 1 << (v % 32));
        }
    }

    fn unmask_slot(&self, slot: usize) {
        let v = self.vec[slot];
        if v != u32::MAX {
            wr(self.pci, INTR + 0x1000 + 4 * (v / 32), 1 << (v % 32));
            wr(self.pci, INTR + 0x1200 + 4 * (v / 32), 1 << (v % 32));
        }
    }

    /// Recomputes unique `leaf[..nleaf]`, `top` subtree mask, and `leaf0` fast-path masks from `vec`.
    fn recompute_leaves(&mut self) {
        self.nleaf = 0;
        for &v in self.vec.iter() {
            if v == u32::MAX {
                continue;
            }
            if !self.leaf[..self.nleaf].contains(&(v / 32)) {
                self.leaf[self.nleaf] = v / 32;
                self.nleaf += 1;
            }
        }
        self.top = 0;
        for &leaf in self.leaf[..self.nleaf].iter() {
            self.top |= 1 << (leaf / 2);
        }
        self.leaf0 = Leaf0Masks::from_vecs(&self.vec, SLOT_GSP, SLOT_DISP);
    }

    /// Queues display hotplug/unplug masks decoded from GSP `EVENT_POST_EVENT` (`0x1003`)
    /// so they are dispatched outside `nv_rs_rmapi_lock`.
    pub(crate) fn queue_hotplug(&self, plug_mask: u32, unplug_mask: u32) {
        if plug_mask != 0 {
            self.hotplug_plug_pending
                .fetch_or(plug_mask, Ordering::AcqRel);
        }
        if unplug_mask != 0 {
            self.hotplug_unplug_pending
                .fetch_or(unplug_mask, Ordering::AcqRel);
        }
    }

    /// Atomically steals pending modeset IRQ state for this GPU.
    pub(crate) fn take_pending_modeset(&self) -> PendingModeset {
        PendingModeset {
            gpu_id: self.gpu.load(Ordering::Relaxed),
            vblank_heads: self.vblank_pending.swap(0, Ordering::AcqRel),
            plug_mask: self.hotplug_plug_pending.swap(0, Ordering::AcqRel),
            unplug_mask: self.hotplug_unplug_pending.swap(0, Ordering::AcqRel),
        }
    }

    pub(crate) fn take_awaken_win(&self) -> u32 {
        self.awaken_win_pending.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn requeue_awaken_win(&self, bits: u32) {
        if bits != 0 {
            self.awaken_win_pending.fetch_or(bits, Ordering::AcqRel);
        }
    }

    pub(crate) fn take_awaken_core(&self) -> u32 {
        self.awaken_core_pending.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn requeue_awaken_core(&self, bits: u32) {
        if bits != 0 {
            self.awaken_core_pending.fetch_or(bits, Ordering::AcqRel);
        }
    }

    pub(crate) fn take_win_sem(&self) -> u32 {
        self.win_sem_pending.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn requeue_win_sem(&self, bits: u32) {
        if bits != 0 {
            self.win_sem_pending.fetch_or(bits, Ordering::AcqRel);
        }
    }

    pub(crate) fn take_rg_sem(&self, head: usize) -> u32 {
        if head < self.rg_sem_pending.len() {
            self.rg_sem_pending[head].swap(0, Ordering::AcqRel)
        } else {
            0
        }
    }

    pub(crate) fn requeue_rg_sem(&self, head: usize, bits: u32) {
        if head < self.rg_sem_pending.len() && bits != 0 {
            self.rg_sem_pending[head].fetch_or(bits, Ordering::AcqRel);
        }
    }

    pub(crate) fn requeue_pending(&self, mask: u32) {
        if mask != 0 {
            self.pending.fetch_or(mask, Ordering::AcqRel);
        }
    }

    #[inline(always)]
    fn lock_kcb(&self) {
        while self
            .kcb_lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    #[inline(always)]
    fn unlock_kcb(&self) {
        self.kcb_lock.store(false, Ordering::Release);
    }

    /// Remaining free slots in the deferred `0x78`/`0x7e` kernel callback ring.
    pub(crate) fn kcb_free_slots(&self) -> usize {
        if self.kcb_stopped.load(Ordering::Acquire) {
            return 0;
        }
        let tail = self.kcb_tail.load(Ordering::Acquire);
        let head = self.kcb_head.load(Ordering::Acquire);
        let used = tail.wrapping_sub(head) as usize;
        KERNEL_CB_RING.saturating_sub(used)
    }

    /// Queues a `0x78`/`0x7e` kernel callback from GSP `EVENT_POST_EVENT` for post-lock delivery.
    pub(crate) fn queue_kernel_cb(&self, cb: PendingKernelCb) -> bool {
        self.lock_kcb();
        if self.kcb_stopped.load(Ordering::Acquire) {
            self.unlock_kcb();
            return false;
        }
        let tail = self.kcb_tail.load(Ordering::Relaxed);
        let head = self.kcb_head.load(Ordering::Relaxed);
        if tail.wrapping_sub(head) >= KERNEL_CB_RING as u32 {
            self.unlock_kcb();
            return false;
        }
        unsafe {
            *self.kcb_ring[(tail as usize) % KERNEL_CB_RING].get() = cb;
        }
        self.kcb_tail.store(tail.wrapping_add(1), Ordering::Release);
        self.unlock_kcb();
        true
    }

    /// Cancels all queued `0x78`/`0x7e` callbacks for `(client, h_event)` (or all callbacks for
    /// `client` when `h_event == 0`) and waits until any currently executing matching callback
    /// returns so the caller can safely free callback state.
    #[inline(never)]
    pub(crate) fn cancel_kernel_cb(&self, client: u32, h_event: u32) {
        self.lock_kcb();
        let head = self.kcb_head.load(Ordering::Relaxed);
        let tail = self.kcb_tail.load(Ordering::Relaxed);
        let mut idx = head;
        while idx != tail {
            let entry = unsafe { &mut *self.kcb_ring[(idx as usize) % KERNEL_CB_RING].get() };
            if entry.client == client && (h_event == 0 || entry.h_event == h_event) {
                entry.callback_fn = 0;
            }
            idx = idx.wrapping_add(1);
        }
        let mut wait = self.kcb_exec_active.load(Ordering::Acquire)
            && self.kcb_exec_client.load(Ordering::Relaxed) == client
            && (h_event == 0 || self.kcb_exec_handle.load(Ordering::Relaxed) == h_event);
        self.unlock_kcb();
        while wait {
            core::hint::spin_loop();
            self.lock_kcb();
            wait = self.kcb_exec_active.load(Ordering::Acquire)
                && self.kcb_exec_client.load(Ordering::Relaxed) == client
                && (h_event == 0 || self.kcb_exec_handle.load(Ordering::Relaxed) == h_event);
            self.unlock_kcb();
        }
    }

    pub(crate) fn has_pending_kcb(&self) -> bool {
        !self.kcb_stopped.load(Ordering::Acquire)
            && self.kcb_head.load(Ordering::Acquire) != self.kcb_tail.load(Ordering::Acquire)
    }

    /// Invokes any queued `0x78`/`0x7e` kernel callbacks strictly outside RM locks.
    /// Matches `osEventNotificationWithInfo` (`0x10d130`) in 580.178.04 `nv-kernel.o_binary`.
    #[inline(never)]
    pub(crate) fn dispatch_kernel_cbs(&self) {
        loop {
            if self.kcb_stopped.load(Ordering::Acquire) {
                return;
            }
            if self.kcb_draining.swap(true, Ordering::AcqRel) {
                return;
            }
            loop {
                self.lock_kcb();
                if self.kcb_stopped.load(Ordering::Acquire) {
                    let tail = self.kcb_tail.load(Ordering::Relaxed);
                    self.kcb_head.store(tail, Ordering::Release);
                    self.unlock_kcb();
                    break;
                }
                let head = self.kcb_head.load(Ordering::Relaxed);
                let tail = self.kcb_tail.load(Ordering::Relaxed);
                if head == tail {
                    self.unlock_kcb();
                    break;
                }
                let cb = unsafe { *self.kcb_ring[(head as usize) % KERNEL_CB_RING].get() };
                self.kcb_head.store(head.wrapping_add(1), Ordering::Release);
                if cb.callback_fn == 0 {
                    self.unlock_kcb();
                    continue;
                }
                self.kcb_exec_client.store(cb.client, Ordering::Relaxed);
                self.kcb_exec_handle.store(cb.h_event, Ordering::Relaxed);
                self.kcb_exec_active.store(true, Ordering::Release);
                self.unlock_kcb();
                unsafe { invoke_kernel_cb(cb) };
                self.kcb_exec_active.store(false, Ordering::Release);
            }
            self.kcb_draining.store(false, Ordering::Release);
            // Re-check after releasing `kcb_draining` to eliminate the 2-CPU lost-wakeup race
            // when a producer queues into `kcb_ring` right before `kcb_draining` clears.
            if !self.has_pending_kcb() {
                return;
            }
        }
    }

    /// Dispatches any pending VBLANK, hotplug, and kernel-callback events outside RM locks.
    ///
    /// # Safety
    /// Caller MUST NOT hold `nv_rs_rmapi_lock` or `nv_rs_rm_api_lock` (strict lock order).
    #[inline(never)]
    pub(crate) fn dispatch_modeset_pending(&self) {
        let pm = self.take_pending_modeset();
        dispatch_one_modeset(pm);
        self.dispatch_kernel_cbs();
    }
}

/// Dispatches one GPU's snapshotted VBLANK and hotplug masks to `modeset_ffi` outside all RM locks,
/// plus any queued `0x78`/`0x7e` kernel callbacks for that GPU.
#[inline(never)]
pub(crate) fn dispatch_one_modeset(pm: PendingModeset) {
    if pm.vblank_heads != 0 {
        for head in 0..MAX_DISP_HEADS {
            if pm.vblank_heads & (1 << head) != 0 {
                unsafe {
                    crate::modeset_ffi::nv_rs_modeset_dispatch_irq(2, pm.gpu_id, head, 0);
                }
            }
        }
    }
    if pm.plug_mask != 0 || pm.unplug_mask != 0 {
        unsafe {
            crate::modeset_ffi::nv_rs_modeset_dispatch_irq(
                1,
                pm.gpu_id,
                pm.plug_mask,
                pm.unplug_mask,
            );
        }
    }
    let dp_irq = gv100_take_dp_irq(pm.gpu_id);
    if dp_irq != 0 {
        unsafe {
            crate::modeset_ffi::dispatch_dp_hpd_irq(pm.gpu_id, dp_irq);
        }
    }
    if let Some(g) = crate::ga10x::get(pm.gpu_id) {
        g.ev.dispatch_kernel_cbs();
    } else {
        gv100_dispatch_kcbs(pm.gpu_id);
    }
}

struct EventsTopBus<'a> {
    e: &'a Events,
}

impl Ga10xTopBus for EventsTopBus<'_> {
    #[inline(always)]
    fn rd32(&mut self, addr: u32) -> u32 {
        rd(self.e.pci, addr)
    }

    #[inline(always)]
    fn wr32(&mut self, addr: u32, val: u32) {
        wr(self.e.pci, addr, val);
    }

    #[inline(always)]
    fn record_seen(&mut self, slot: usize) {
        self.e.seen[slot].fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    fn fast_post_nonstall(&mut self, engine_slots: u32) -> u32 {
        let rem = fast_post_nonstall(self.e.gpu.load(Ordering::Acquire), engine_slots);
        if rem != engine_slots {
            self.e.posts.fetch_add(1, Ordering::Relaxed);
        }
        rem
    }

    #[inline(always)]
    fn queue_pending(&mut self, rm_slots: u32) {
        self.e.pending.fetch_or(rm_slots, Ordering::AcqRel);
    }

    #[inline(always)]
    fn service_fault(&mut self) -> u32 {
        NONE
    }

    #[inline(always)]
    fn ack_gsp(&mut self) {
        // Acknowledge GSP Falcon SWGEN0/HALT stall interrupt (`kgspService_TU102`;
        // `kflcnIntrRetrigger_GA100` on Ampere+, no-op on Turing per `g_kernel_falcon_nvoc.c:645-649`).
        let stat = rd(self.e.pci, GSP_IRQSTAT);
        if stat != u32::MAX {
            let ack = stat & 0x50; // SWGEN0 (0x40) | HALT (0x10)
            if ack != 0 {
                self.e.unhandled_gsp.store(0, Ordering::Relaxed);
                wr(self.e.pci, GSP_IRQSCLR, ack);
                if self.e.msi_policy.should_retrigger_gsp(ack) {
                    wr(self.e.pci, GSP_INTR_RETRIGGER, 1);
                }
            } else if self.e.unhandled_gsp.fetch_add(1, Ordering::Relaxed) >= 7 {
                self.e.mask_slot(SLOT_GSP);
            }
        }
    }

    #[inline(always)]
    fn ack_disp(&mut self) -> (bool, bool) {
        // Acknowledge NVDisplay low-latency interrupts (`kdispServiceLowLatencyIntrs_KERNEL`):
        // AWAKEN (flip completion), WIN_SEM, RG_LINE, RG_SEM, and HEAD_TIMING VBLANK.
        // Note: read masked status from `0x611c00 + 4*head`, W1C clear in `0x611800 + 4*head`.
        let mut vblank_heads = 0u32;
        let mut disp_rm_events = false;
        let mut handled_disp = false;
        let disp_evt = rd(self.e.pci, PDISP_EVT_DISPATCH);
        if disp_evt != u32::MAX {
            if (disp_evt & PDISP_EVT_DISPATCH_AWAKEN_BIT) != 0 {
                let win = rd(self.e.pci, PDISP_EVT_STAT_AWAKEN_WIN);
                if win != 0 && win != u32::MAX {
                    wr(self.e.pci, PDISP_EVT_STAT_AWAKEN_WIN, win);
                    self.e.awaken_win_pending.fetch_or(win, Ordering::AcqRel);
                    handled_disp = true;
                    disp_rm_events = true;
                }
                let other = rd(self.e.pci, PDISP_EVT_STAT_AWAKEN_OTHER);
                if other != u32::MAX && (other & 1) != 0 {
                    wr(self.e.pci, PDISP_EVT_STAT_AWAKEN_OTHER, 1);
                    self.e.awaken_core_pending.fetch_or(1, Ordering::AcqRel);
                    handled_disp = true;
                    disp_rm_events = true;
                }
            }
            if (disp_evt & PDISP_EVT_DISPATCH_WIN_SEM_BIT) != 0 {
                let en_other = rd(self.e.pci, PDISP_EVT_EN_OTHER);
                if en_other != u32::MAX && (en_other & PDISP_EVT_EN_OTHER_WIN_SEM_BIT) != 0 {
                    let wsem = rd(self.e.pci, PDISP_EVT_STAT_WIN_SEM);
                    if wsem != 0 && wsem != u32::MAX {
                        wr(self.e.pci, PDISP_EVT_STAT_WIN_SEM, wsem);
                        self.e.win_sem_pending.fetch_or(wsem, Ordering::AcqRel);
                        handled_disp = true;
                        disp_rm_events = true;
                    }
                }
            }
        }
        for head in 0..MAX_DISP_HEADS {
            let s = rd(self.e.pci, PDISP_HEAD_TIMING_STAT_BASE + 4 * head);
            if s == 0 || s == u32::MAX {
                continue;
            }
            let mut clr = 0u32;
            let vb_last = s & PDISP_HEAD_TIMING_VBLANK_BIT;
            if vb_last != 0 {
                clr |= vb_last;
                vblank_heads |= 1 << head;
            }
            let vb_rg = s & PDISP_HEAD_TIMING_RG_VBLANK_BIT;
            if vb_rg != 0 {
                clr |= vb_rg;
            }
            let rgl = s & PDISP_HEAD_TIMING_RG_LINE_MASK;
            if rgl != 0 {
                clr |= rgl;
            }
            let rgs = s & PDISP_HEAD_TIMING_RG_SEM_MASK;
            if rgs != 0 {
                clr |= rgs;
                self.e.rg_sem_pending[head as usize]
                    .fetch_or((rgs >> 16) & 0x3f, Ordering::AcqRel);
                disp_rm_events = true;
            }
            if clr != 0 {
                wr(self.e.pci, PDISP_HEAD_TIMING_EVT_STAT_BASE + 4 * head, clr);
                handled_disp = true;
            }
        }
        if vblank_heads != 0 {
            self.e.vblank_pending.fetch_or(vblank_heads, Ordering::AcqRel);
        }
        if handled_disp {
            self.e.unhandled_disp.store(0, Ordering::Relaxed);
        } else if self.e.unhandled_disp.fetch_add(1, Ordering::Relaxed) >= 7 {
            // Unacknowledged level-triggered display vector: mask its leaf bit so it cannot storm.
            self.e.mask_slot(SLOT_DISP);
        }
        (vblank_heads != 0, disp_rm_events)
    }
}

unsafe extern "C" fn ga10x_top(ctx: *mut c_void, _vector: u32) -> u32 {
    let e = unsafe { &*ctx.cast::<Events>() };
    e.irqs.fetch_add(1, Ordering::Relaxed);
    let cfg = Ga10xTopConfig {
        vecs: &e.vec,
        leaves: &e.leaf[..e.nleaf],
        top_mask: e.top,
        leaf0: e.leaf0,
        msi_policy: e.msi_policy,
        fault_attached: false,
        fault_top_bit: 0,
        slot_gsp: SLOT_GSP,
        slot_disp: SLOT_DISP,
    };
    let mut bus = EventsTopBus { e };
    execute_ga10x_top(&mut bus, &cfg)
}

unsafe extern "C" fn ga10x_thread(ctx: *mut c_void, _vector: u32) {
    unsafe {
        let e = &*ctx.cast::<Events>();
        if e.on.load(Ordering::Acquire) {
            post(
                e.gpu.load(Ordering::Relaxed),
                &e.pending,
                &e.on,
                &e.posts,
                &e.busy,
            );
            // `post()` has released `nv_rs_rmapi_lock`; safe to dispatch modeset VBLANK/hotplug callbacks.
            e.dispatch_modeset_pending();
        }
    }
}

unsafe extern "C" fn ga10x_mask(ctx: *mut c_void) -> i32 {
    unsafe {
        let e = &*ctx.cast::<Events>();
        wr(e.pci, INTR + 0x1610, e.top); // TOP_EN_CLEAR
        for &leaf in e.leaf[..e.nleaf].iter() {
            wr(e.pci, INTR + 0x1400 + 4 * leaf, e.leaf_bits(leaf)); // LEAF_EN_CLEAR
        }
        0
    }
}

unsafe extern "C" fn ga10x_unmask(ctx: *mut c_void) -> i32 {
    unsafe {
        let e = &*ctx.cast::<Events>();
        for &leaf in e.leaf[..e.nleaf].iter() {
            let en = e.leaf_bits(leaf);
            wr(e.pci, INTR + 0x1000 + 4 * leaf, en); // stale ones cleared
            wr(e.pci, INTR + 0x1200 + 4 * leaf, en); // LEAF_EN_SET
        }
        wr(e.pci, INTR + 0x1608, e.top); // TOP_EN_SET
        if e.msi_policy.should_rearm_msi_on_unmask() {
            wr(e.pci, MSI_REARM, 0);
        }
        0
    }
}

static GA10X_OPS: IrqCallbacks = IrqCallbacks {
    mask: ga10x_mask,
    unmask: ga10x_unmask,
    top: ga10x_top,
    thread: ga10x_thread,
};

/// At boot: GSP-RM's kernel interrupt table (`NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE` 0x20800a5c, 0x840
/// bytes on R580/615 and 0x850 bytes on 620/621: tableLen, table[128] of { u16 engineIdx; u32 pmcIntrMask,
/// vectorStall, vectorNonStall }), the GR0 (`MC_ENGINE_IDX_GR0` 84) and CE0..9 (15..24) non-stall vectors,
/// then prepare the PCI IRQs for our handler. The IRQs are armed when the first event is registered ([`arm`]).
#[inline(never)]
pub(crate) fn setup(g: &mut Ga10xGpu) -> Result<(), i32> {
    let msi_policy = GspSingleMsiPolicy::for_boot_id(&g.boot_id());
    let e = &mut g.ev;
    e.pci = g.pci;
    e.msi_policy = GspSingleMsiPolicy::default();
    e.gpu.store(g.gpu_id, Ordering::Relaxed);
    e.pending.store(0, Ordering::Release);
    for v in e.vec.iter_mut() {
        *v = u32::MAX;
    }
    if !unsafe { nv_rs_ga10x_events_enabled() } {
        return Ok(());
    }
    let gmc = g.gmc();
    let table_bytes = fw::intr_kernel_table_param_size(gmc);
    let mut p = crate::ga10x_mem::params(table_bytes)?;
    let (c, s) = (g.mem.info.client, g.mem.info.subdevice);
    let st = g.rm_control(
        c,
        s,
        fw::CMD_INTERNAL_INTR_GET_KERNEL_TABLE,
        &mut p.get()[..table_bytes],
    )?;
    if st != 0 {
        return Err(crate::ga10x::status_to_errno(st));
    }
    let b = &p.get()[..table_bytes];
    let e = &mut g.ev;
    let n = fw::rd32(b, 0).unwrap_or(0).min(128) as usize;
    for i in 0..n {
        let r = 4 + 16 * i;
        let idx = fw::rd16(b, r).unwrap_or(0);
        let stall = fw::rd32(b, r + 8).unwrap_or(u32::MAX);
        let nonstall = fw::rd32(b, r + 12).unwrap_or(u32::MAX);
        match idx {
            // GR0 & CE0..9 use non-stall vectors (+12).
            84 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[0] = nonstall;
                }
            }
            15..=24 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[1 + usize::from(idx - 15)] = nonstall;
                }
            }
            // NVDEC0..7 (`MC_ENGINE_IDX_NVDEC0..7` 0x41..=0x48), NVENC0..3 (0x26..=0x29),
            // NVJPG0 (0x33), OFA0 (0x51), SEC2 (0x2f) use non-stall vectors (+12).
            0x41..=0x48 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_NVDEC0 + usize::from(idx - 0x41)] = nonstall;
                }
            }
            0x26..=0x29 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_NVENC0 + usize::from(idx - 0x26)] = nonstall;
                }
            }
            0x33 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_NVJPG0] = nonstall;
                }
            }
            0x51 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_OFA0] = nonstall;
                }
            }
            0x2f => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_SEC2] = nonstall;
                }
            }
            // MC_ENGINE_IDX_FIFO (0x04) non-stall vector (`intrServiceNonStall_TU102` 0x22996c).
            0x04 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_FIFO] = nonstall;
                }
            }
            // MC_ENGINE_IDX_GSP (0x32) uses stall vector (+8) for async MSGQ events.
            0x32 => {
                if stall != u32::MAX && stall < 32 * 64 {
                    e.vec[SLOT_GSP] = stall;
                }
            }
            _ => {}
        }
    }
    // MC_ENGINE_IDX_DISP (0x02) on Ampere/Turing and MC_ENGINE_IDX_DISP_LOW (0xb1 on R580,
    // 0xb5 on GMCAPI/R620+, engine_idx.h:163 / :168) on Ada/Hopper+.
    e.vec[SLOT_DISP] = fw::resolve_disp_stall_vector(b, gmc);
    e.recompute_leaves();
    ga10x_gsp::note(
        g.pci,
        b"events: GR0, CE2, CE3 non-stall vectors, leaf registers\0",
        u64::from(e.vec[0]),
        u64::from(e.vec[3]),
        u64::from(e.vec[4]),
        e.nleaf as u64,
    );
    ga10x_gsp::note(
        g.pci,
        b"events: GSP, DISP_LOW stall vectors\0",
        u64::from(e.vec[SLOT_GSP]),
        u64::from(e.vec[SLOT_DISP]),
        0,
        0,
    );
    if e.nleaf == 0 {
        return Err(ENODEV);
    }
    let mut irq = core::ptr::null_mut();
    let ctx = (e as *mut Events).cast::<c_void>();
    let rc = unsafe { nv_rs_irq_prepare(g.pci, MSIX | MSI | INTX, 8, &GA10X_OPS, ctx, &mut irq) };
    if rc != 0 {
        return Err(rc);
    }
    e.msi_policy = msi_policy.with_single_msi(unsafe { nv_rs_irq_mode(irq) } == MSI);
    e.irq.store(irq, Ordering::Release);
    Ok(())
}

/// A non-stall event was registered on a subdevice of the GPU: the interrupts go on (once).
#[inline(never)]
pub(crate) fn arm(g: &mut Ga10xGpu) {
    let e = &g.ev;
    let irq = e.irq.load(Ordering::Acquire);
    if irq.is_null() || e.armed.load(Ordering::Acquire) {
        return;
    }
    e.gpu.store(g.gpu_id, Ordering::Relaxed);
    e.kcb_stopped.store(false, Ordering::Release);
    e.on.store(true, Ordering::Release);
    let rc = unsafe { nv_rs_irq_arm(irq) };
    if rc == 0 {
        e.armed.store(true, Ordering::Release);
    } else {
        e.on.store(false, Ordering::Release);
    }
    ga10x_gsp::note(
        g.pci,
        b"events: on (rc, GPU, TOP_EN)\0",
        rc as u64,
        u64::from(g.gpu_id),
        u64::from(rd(g.pci, INTR + 0x1608)),
        0,
    );
}

/// At teardown: the enables off, the handler and the vector freed.
#[inline(never)]
pub(crate) fn stop(g: &mut Ga10xGpu, hardware_live: bool) {
    let e = &g.ev;
    e.on.store(false, Ordering::Release);
    e.kcb_stopped.store(true, Ordering::Release);
    e.pending.store(0, Ordering::Release);
    let mut closed = true;
    let irq = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !irq.is_null() {
        let close_rc = unsafe {
            if hardware_live {
                nv_rs_irq_close(irq)
            } else {
                nv_rs_irq_close_lost(irq)
            }
        };
        if close_rc != 0 {
            // Preserve the handle so a subsequent stop/teardown can retry instead of leaking
            // a registered IRQ owner.
            e.irq.store(irq, Ordering::Release);
            closed = false;
            ga10x_gsp::note(
                g.pci,
                b"events: irq close failed (rc, GPU)\0",
                close_rc as u64,
                u64::from(g.gpu_id),
                0,
                0,
            );
        } else {
            ga10x_gsp::note(
                g.pci,
                b"events: stopped (interrupts, GR0 seen, posts, busy retries)\0",
                e.irqs.load(Ordering::Relaxed),
                e.seen[0].load(Ordering::Relaxed),
                e.posts.load(Ordering::Relaxed),
                e.busy.load(Ordering::Relaxed),
            );
            ga10x_gsp::note(
                g.pci,
                b"events: stopped (GSP seen, DISP seen, unhandled GSP, unhandled DISP)\0",
                e.seen[SLOT_GSP].load(Ordering::Relaxed),
                e.seen[SLOT_DISP].load(Ordering::Relaxed),
                u64::from(e.unhandled_gsp.load(Ordering::Relaxed)),
                u64::from(e.unhandled_disp.load(Ordering::Relaxed)),
            );
        }
    }
    e.lock_kcb();
    let tail = e.kcb_tail.load(Ordering::Relaxed);
    e.kcb_head.store(tail, Ordering::Release);
    e.unlock_kcb();
    while e.kcb_draining.load(Ordering::Acquire) || e.kcb_exec_active.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    if closed {
        e.armed.store(false, Ordering::Release);
    }
}

/// Enables or disables hardware head VBLANK timing interrupts (`NV_PDISP_FE_EVT_EN_HEAD_TIMING`,
/// `kheadWriteVblankIntrEnable_KERNEL_v04_00`) for `head` (0..4) on a GA10x GPU.
#[inline(never)]
pub(crate) fn set_vblank_intr(g: &mut Ga10xGpu, head: u32, enable: bool) {
    if head >= MAX_DISP_HEADS || g.ev.pci.is_null() {
        return;
    }
    let en_reg = PDISP_HEAD_TIMING_EN_BASE + 4 * head;
    let cur = rd(g.ev.pci, en_reg);
    if cur == u32::MAX {
        return;
    }
    if enable {
        // Clear stale VBLANK status in W1C `NV_PDISP_FE_EVT_STAT_HEAD_TIMING(head)` (`0x611800 + 4*head`,
        // matching `kheadWriteVblankIntrEnable_KERNEL_v04_00` -> `kheadResetPendingLastData_v03_00`).
        wr(
            g.ev.pci,
            PDISP_HEAD_TIMING_EVT_STAT_BASE + 4 * head,
            PDISP_HEAD_TIMING_VBLANK_BIT,
        );
        wr(g.ev.pci, en_reg, cur | PDISP_HEAD_TIMING_VBLANK_BIT);
        g.ev.unhandled_disp.store(0, Ordering::Relaxed);
        if g.ev.armed.load(Ordering::Acquire) {
            g.ev.unmask_slot(SLOT_DISP);
        }
    } else {
        wr(g.ev.pci, en_reg, cur & !PDISP_HEAD_TIMING_VBLANK_BIT);
    }
}

/// The deferred retry (rmapi_node.c's work item, under the RM API node's lock): every slot still pending on a GA10x
/// GPU or a V100 whose events are on is posted through `post_now(gpu, slots)`. Returns the number of GA10x GPUs
/// with snapshotted modeset IRQ work written into `modeset_out` for dispatch after `nv_rs_rmapi_lock` is released.
pub(crate) fn retry(
    mut post_now: impl FnMut(u32, u32),
    modeset_out: &mut [PendingModeset],
) -> usize {
    let mut modeset_n = 0usize;
    crate::ga10x::each_active(|g| {
        let e = &g.ev;
        if e.on.load(Ordering::Acquire) {
            let mut p = e.pending.swap(0, Ordering::AcqRel);
            if g.has_posted_events()
                || g.has_pending_gsp_msgq()
                || crate::gsp_route::has_deferred_kcbs(g.gpu_id)
            {
                p |= 1 << SLOT_GSP;
            }
            if p != 0 {
                post_now(e.gpu.load(Ordering::Relaxed), p);
                e.posts.fetch_add(1, Ordering::Relaxed);
            }
            let pm = e.take_pending_modeset();
            if (pm.vblank_heads != 0
                || pm.plug_mask != 0
                || pm.unplug_mask != 0
                || e.has_pending_kcb())
                && modeset_n < modeset_out.len()
            {
                modeset_out[modeset_n] = pm;
                modeset_n += 1;
            }
        } else if e.has_pending_kcb() && modeset_n < modeset_out.len() {
            modeset_out[modeset_n] = PendingModeset {
                gpu_id: g.gpu_id,
                vblank_heads: 0,
                plug_mask: 0,
                unplug_mask: 0,
            };
            modeset_n += 1;
        }
    });
    for (idx, cell) in GSP_EVENTS.0.iter().enumerate() {
        let mut cur = GSP_EVENT_STATE[idx].load(Ordering::Acquire);
        let entered = loop {
            if (cur >> GSP_SLOT_STATE_SHIFT) != GSP_SLOT_ACTIVE {
                break false;
            }
            if (cur & GSP_SLOT_READER_MASK) == GSP_SLOT_READER_MASK {
                break false;
            }
            match GSP_EVENT_STATE[idx].compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(_) => break true,
                Err(next) => cur = next,
            }
        };
        if !entered {
            continue;
        }
        let (gpu, p) = {
            let e = unsafe { &*cell.get() };
            if e.on.load(Ordering::Acquire) {
                let gpu = e.gpu.load(Ordering::Relaxed);
                let p = e.pending.swap(0, Ordering::AcqRel);
                if p != 0 {
                    e.posts.fetch_add(1, Ordering::Relaxed);
                }
                (gpu, p)
            } else {
                (0, 0)
            }
        };
        // Release the reader refcount before `post_now` so `stop_gsp_slot` never blocks
        // waiting on a callback while the caller may hold RMAPI locks. If `stop_gsp_slot`
        // already closed the IRQ and handed off reclamation (`GSP_SLOT_STOPPING_IRQ_CLOSED`),
        // the last exiting reader owns resetting slot storage and freeing the slot.
        let prev = GSP_EVENT_STATE[idx].fetch_sub(1, Ordering::AcqRel);
        if (prev >> GSP_SLOT_STATE_SHIFT) == GSP_SLOT_STOPPING_IRQ_CLOSED
            && (prev & GSP_SLOT_READER_MASK) == 1
        {
            core::sync::atomic::fence(Ordering::Acquire);
            unsafe { clear_gsp_slot_storage(idx) };
            GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        }
        if p != 0 {
            post_now(gpu, p);
        }
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null() || !e.on.load(Ordering::Acquire) {
            continue;
        }
        let p = e.pending.swap(0, Ordering::AcqRel);
        if p != 0 {
            post_now(e.gpu.load(Ordering::Acquire), p);
            e.posts.fetch_add(1, Ordering::Relaxed);
        }
        if e.disp_enabled.load(Ordering::Acquire) && modeset_n < modeset_out.len() {
            let pm = e.take_pending_modeset();
            if pm.vblank_heads != 0
                || pm.plug_mask != 0
                || pm.unplug_mask != 0
                || e.has_pending_dp_irq()
                || e.has_pending_kcb()
            {
                modeset_out[modeset_n] = pm;
                modeset_n += 1;
            }
        }
    }
    modeset_n
}

const MAX_GSP_EVENT_SLOTS: usize = 8;

struct GspEventsTable([core::cell::UnsafeCell<Events>; MAX_GSP_EVENT_SLOTS]);
unsafe impl Sync for GspEventsTable {}

#[allow(clippy::declare_interior_mutable_const)]
const GSP_EVENT_EMPTY: core::cell::UnsafeCell<Events> = core::cell::UnsafeCell::new(Events {
    pci: core::ptr::null_mut(),
    irq: AtomicPtr::new(core::ptr::null_mut()),
    vec: [u32::MAX; SLOTS],
    leaf: [0; SLOTS],
    nleaf: 0,
    top: 0,
    leaf0: Leaf0Masks {
        nonstall_bits: 0,
        other_bits: 0,
    },
    msi_policy: GspSingleMsiPolicy {
        rearm_msi: false,
        gsp_retrigger: false,
    },
    gpu: AtomicU32::new(0),
    on: AtomicBool::new(false),
    armed: AtomicBool::new(false),
    pending: AtomicU32::new(0),
    vblank_pending: AtomicU32::new(0),
    awaken_win_pending: AtomicU32::new(0),
    awaken_core_pending: AtomicU32::new(0),
    win_sem_pending: AtomicU32::new(0),
    rg_sem_pending: [const { AtomicU32::new(0) }; 4],
    hotplug_plug_pending: AtomicU32::new(0),
    hotplug_unplug_pending: AtomicU32::new(0),
    kcb_ring: [const {
        core::cell::UnsafeCell::new(PendingKernelCb {
            client: 0,
            class: 0,
            h_event: 0,
            data: 0,
            status: 0,
            callback_fn: 0,
            callback_arg: 0,
            ev_data: [0; 2],
            ev_data_words: 0,
        })
    }; KERNEL_CB_RING],
    kcb_head: AtomicU32::new(0),
    kcb_tail: AtomicU32::new(0),
    kcb_lock: AtomicBool::new(false),
    kcb_draining: AtomicBool::new(false),
    kcb_stopped: AtomicBool::new(false),
    kcb_exec_active: AtomicBool::new(false),
    kcb_exec_client: AtomicU32::new(0),
    kcb_exec_handle: AtomicU32::new(0),
    irqs: AtomicU64::new(0),
    seen: [const { AtomicU64::new(0) }; SLOTS],
    posts: AtomicU64::new(0),
    busy: AtomicU64::new(0),
    unhandled_gsp: AtomicU32::new(0),
    unhandled_disp: AtomicU32::new(0),
});
const GSP_SLOT_FREE: u32 = 0;
const GSP_SLOT_INIT: u32 = 1;
const GSP_SLOT_ACTIVE: u32 = 2;
const GSP_SLOT_STOPPING: u32 = 3;
const GSP_SLOT_STOPPING_IRQ_CLOSED: u32 = 4;
const GSP_SLOT_STATE_SHIFT: u32 = 28;
const GSP_SLOT_READER_MASK: u32 = (1u32 << GSP_SLOT_STATE_SHIFT) - 1;

static GSP_EVENTS: GspEventsTable = GspEventsTable([GSP_EVENT_EMPTY; MAX_GSP_EVENT_SLOTS]);
/// Packed `(state << GSP_SLOT_STATE_SHIFT) | retry_reader_count` per GSP event slot.
static GSP_EVENT_STATE: [AtomicU32; MAX_GSP_EVENT_SLOTS] =
    [const { AtomicU32::new(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT) }; MAX_GSP_EVENT_SLOTS];

/// Clears a closed, reader-free GSP event slot's fields before transitioning it back to
/// `GSP_SLOT_FREE`.
///
/// # Safety
/// Caller must hold exclusive ownership of `slot_idx`: its IRQ handler is closed, its
/// state prevents concurrent `retry()` / `setup_and_arm_gsp()` / `stop_gsp_slot()` access,
/// and all prior `retry()` readers have exited with Acquire visibility.
unsafe fn clear_gsp_slot_storage(slot_idx: usize) {
    let e = unsafe { &mut *GSP_EVENTS.0[slot_idx].get() };
    e.armed.store(false, Ordering::Release);
    e.msi_policy = GspSingleMsiPolicy::default();
    e.pci = core::ptr::null_mut();
}

/// Prepares and arms non-stall GR0/CE interrupt delivery for a live `gsp_bringup` session
/// using the `NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE` (`0x2080_0a5c`) reply.
/// Returns the allocated static slot index on success.
#[allow(dead_code)]
#[inline(never)]
pub(crate) fn setup_and_arm_gsp(
    pci: *mut c_void,
    gpu_id: u32,
    table_bytes: &[u8],
) -> Result<usize, i32> {
    if !unsafe { nv_rs_ga10x_events_enabled() } || pci.is_null() {
        return Err(ENODEV);
    }
    let mut slot_idx = None;
    for (idx, state) in GSP_EVENT_STATE.iter().enumerate() {
        if state
            .compare_exchange(
                GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT,
                GSP_SLOT_INIT << GSP_SLOT_STATE_SHIFT,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            slot_idx = Some(idx);
            break;
        }
    }
    let Some(idx) = slot_idx else {
        return Err(EINVAL);
    };
    let ptr = GSP_EVENTS.0[idx].get();
    let boot_id = BootId::from_pmc_boot(rd(pci, 0), rd(pci, 0xa00));
    let msi_policy = GspSingleMsiPolicy::for_boot_id(&boot_id);
    let nleaf = {
        // Exclusive access while slot is in `GSP_SLOT_INIT` (`FREE` guarantees 0 readers,
        // `retry` and `stop_gsp_slot` ignore non-ACTIVE slots, and no IRQ handler exists yet).
        let e = unsafe { &mut *ptr };
        e.pci = pci;
        e.msi_policy = GspSingleMsiPolicy::default();
        e.on.store(false, Ordering::Release);
        e.armed.store(false, Ordering::Release);
        e.pending.store(0, Ordering::Release);
        e.irqs.store(0, Ordering::Relaxed);
        e.posts.store(0, Ordering::Relaxed);
        e.busy.store(0, Ordering::Relaxed);
        for s in e.seen.iter() {
            s.store(0, Ordering::Relaxed);
        }
        for v in e.vec.iter_mut() {
            *v = u32::MAX;
        }
        let n = fw::rd32(table_bytes, 0).unwrap_or(0).min(128) as usize;
        for i in 0..n {
            let r = 4 + 16 * i;
            if r + 16 > table_bytes.len() {
                break;
            }
            let idx_eng = fw::rd16(table_bytes, r).unwrap_or(0);
            let nonstall = fw::rd32(table_bytes, r + 12).unwrap_or(u32::MAX);
            let slot = match idx_eng {
                84 => 0,
                15..=24 => 1 + usize::from(idx_eng - 15),
                _ => continue,
            };
            if nonstall != u32::MAX && nonstall < 32 * 64 {
                e.vec[slot] = nonstall;
            }
        }
        e.nleaf = 0;
        for slot in 0..SLOTS {
            let v = e.vec[slot];
            if v == u32::MAX {
                continue;
            }
            if !e.leaf[..e.nleaf].contains(&(v / 32)) {
                e.leaf[e.nleaf] = v / 32;
                e.nleaf += 1;
            }
        }
        e.top = 0;
        for &leaf in e.leaf[..e.nleaf].iter() {
            e.top |= 1 << (leaf / 2);
        }
        ga10x_gsp::note(
            pci,
            b"events: GR0, CE2, CE3 non-stall vectors, leaf registers\0",
            u64::from(e.vec[0]),
            u64::from(e.vec[3]),
            u64::from(e.vec[4]),
            e.nleaf as u64,
        );
        if e.nleaf == 0 {
            e.pci = core::ptr::null_mut();
        }
        e.nleaf
    };
    if nleaf == 0 {
        GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        return Err(ENODEV);
    }
    let mut irq = core::ptr::null_mut();
    let ctx = ptr.cast::<c_void>();
    let rc = unsafe { nv_rs_irq_prepare(pci, MSIX | MSI | INTX, 8, &GA10X_OPS, ctx, &mut irq) };
    if rc != 0 {
        unsafe { (*ptr).pci = core::ptr::null_mut() };
        GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        return Err(rc);
    }
    {
        let e = unsafe { &mut *ptr };
        e.msi_policy = msi_policy.with_single_msi(unsafe { nv_rs_irq_mode(irq) } == MSI);
        e.irq.store(irq, Ordering::Release);
        e.gpu.store(gpu_id, Ordering::Release);
        e.on.store(true, Ordering::Release);
    }
    let arm_rc = unsafe { nv_rs_irq_arm(irq) };
    if arm_rc != 0 {
        let closed = {
            let e = unsafe { &*ptr };
            e.on.store(false, Ordering::Release);
            e.pending.store(0, Ordering::Release);
            let old = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
            if !old.is_null() && unsafe { nv_rs_irq_close(old) } != 0 {
                e.irq.store(old, Ordering::Release);
                false
            } else {
                true
            }
        };
        if closed {
            unsafe { clear_gsp_slot_storage(idx) };
            GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        } else {
            GSP_EVENT_STATE[idx]
                .store(GSP_SLOT_STOPPING << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        }
        return Err(arm_rc);
    }
    let e = unsafe { &*ptr };
    e.armed.store(true, Ordering::Release);
    GSP_EVENT_STATE[idx].store(GSP_SLOT_ACTIVE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
    core::sync::atomic::fence(Ordering::SeqCst);
    if e.pending.load(Ordering::Relaxed) != 0 {
        unsafe { nv_rs_rmapi_engine_events_later() };
    }
    ga10x_gsp::note(
        pci,
        b"events: on (rc, GPU, TOP_EN)\0",
        arm_rc as u64,
        u64::from(gpu_id),
        u64::from(rd(pci, INTR + 0x1608)),
        0,
    );
    Ok(idx)
}

/// Stops and releases a `gsp_bringup` non-stall MSI slot during teardown.
#[allow(dead_code)]
#[inline(never)]
pub(crate) fn stop_gsp_slot(slot_idx: usize) {
    if slot_idx >= MAX_GSP_EVENT_SLOTS {
        return;
    }
    let mut cur = GSP_EVENT_STATE[slot_idx].load(Ordering::Acquire);
    loop {
        if (cur >> GSP_SLOT_STATE_SHIFT) != GSP_SLOT_ACTIVE {
            return;
        }
        let stopping = (GSP_SLOT_STOPPING << GSP_SLOT_STATE_SHIFT) | (cur & GSP_SLOT_READER_MASK);
        match GSP_EVENT_STATE[slot_idx].compare_exchange_weak(
            cur,
            stopping,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
    let ptr = GSP_EVENTS.0[slot_idx].get();
    let closed = {
        let e = unsafe { &*ptr };
        e.on.store(false, Ordering::Release);
        e.pending.store(0, Ordering::Release);
        let mut closed = true;
        let irq = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !irq.is_null() {
            let close_rc = unsafe { nv_rs_irq_close(irq) };
            if close_rc != 0 {
                e.irq.store(irq, Ordering::Release);
                closed = false;
                if !e.pci.is_null() {
                    ga10x_gsp::note(
                        e.pci,
                        b"events: irq close failed (rc, GPU)\0",
                        close_rc as u64,
                        u64::from(e.gpu.load(Ordering::Relaxed)),
                        0,
                        0,
                    );
                }
            } else if !e.pci.is_null() {
                ga10x_gsp::note(
                    e.pci,
                    b"events: stopped (interrupts, GR0 seen, posts, busy retries)\0",
                    e.irqs.load(Ordering::Relaxed),
                    e.seen[0].load(Ordering::Relaxed),
                    e.posts.load(Ordering::Relaxed),
                    e.busy.load(Ordering::Relaxed),
                );
            }
        }
        closed
    };
    if !closed {
        // Keep the IRQ-active slot quarantined in `GSP_SLOT_STOPPING` (preserving any
        // reader bits) so neither `retry()` nor `setup_and_arm_gsp()` touches it.
        return;
    }
    let mut cur = GSP_EVENT_STATE[slot_idx].load(Ordering::Acquire);
    for _ in 0..1_000_000u32 {
        if (cur & GSP_SLOT_READER_MASK) == 0 {
            break;
        }
        core::hint::spin_loop();
        cur = GSP_EVENT_STATE[slot_idx].load(Ordering::Acquire);
    }
    loop {
        if (cur & GSP_SLOT_READER_MASK) == 0 {
            // IRQ handler is closed and all `retry()` readers have exited; exclusive access
            // is guaranteed.
            core::sync::atomic::fence(Ordering::Acquire);
            unsafe { clear_gsp_slot_storage(slot_idx) };
            GSP_EVENT_STATE[slot_idx]
                .store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
            return;
        }
        let handoff =
            (GSP_SLOT_STOPPING_IRQ_CLOSED << GSP_SLOT_STATE_SHIFT) | (cur & GSP_SLOT_READER_MASK);
        match GSP_EVENT_STATE[slot_idx].compare_exchange_weak(
            cur,
            handoff,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // Readers remain active past the drain budget; the last exiting `retry()`
                // reader will clear slot storage and transition the slot back to `GSP_SLOT_FREE`.
                return;
            }
            Err(next) => cur = next,
        }
    }
}

/// The non-stall notifier index of an event slot's engine (subdevice notifiers), or None.
/// Matches `eventGetEngineTypeFromSubNotifyIndex` (`0x329820`) in 580.196.07 `nv-kernel.o_binary`.
pub(crate) fn slot_of_notifier(index: u32) -> Option<u32> {
    match index {
        0x0c => Some(0),                                        // GR0
        0x17..=0x20 => Some(1 + index - 0x17),                  // CE0..9
        0x0e..=0x15 => Some(SLOT_NVDEC0 as u32 + index - 0x0e), // NVDEC0..7
        0x26..=0x28 => Some(SLOT_NVENC0 as u32 + index - 0x26), // NVENC0..2
        0xb7 => Some(SLOT_NVENC0 as u32 + 3),                   // NVENC3
        0x7e => Some(SLOT_NVJPG0 as u32),                       // NVJPG0
        0x99 => Some(SLOT_OFA0 as u32),                         // OFA0
        0x73 => Some(SLOT_SEC2 as u32),                         // SEC2
        _ => None,
    }
}

// ---- GV100 ----

const MAX_GV100: usize = 8;
const GV100_KCB_RING: usize = 16;
const GV100_EXC_SLOTS: usize = 81;

#[inline]
fn gv100_exc_chn_from_mask_bit(kind: u8, bit: u32) -> Option<usize> {
    match kind {
        0 if bit < 32 => Some(1 + bit as usize),
        1 if bit < 32 => Some(33 + bit as usize),
        2 if bit == 0 => Some(0),
        2 if (16..20).contains(&bit) => Some(73 + (bit - 16) as usize),
        _ => None,
    }
}

#[inline]
fn gv100_exc_mask_bit_for_chn(chn: usize) -> Option<(u8, u32)> {
    match chn {
        0 => Some((2, 1)),
        1..=32 => Some((0, 1u32 << (chn - 1))),
        33..=64 => Some((1, 1u32 << (chn - 33))),
        73..=76 => Some((2, 1u32 << (16 + (chn - 73)))),
        _ => None,
    }
}

/// Deferred GV100 PDISP/PMGR interrupt work stolen atomically by the RMAPI worker.
#[derive(Clone, Copy, Default)]
pub(crate) struct Gv100DispWork {
    pub sv_mask: u8,
    pub exc_win: u32,
    pub exc_winim: u32,
    pub exc_other: u32,
    pub retry_exc_restarts: bool,
    pub awaken_win: u32,
    pub awaken_other: u32,
    pub awaken_resume_idx: u32,
    pub has_more_awaken: bool,
    pub aux_plug: u8,
    pub aux_unplug: u8,
    pub aux_unplug_epochs: [u32; 4],
    pub aux_irq: u8,
}

#[cfg(not(test))]
#[inline]
fn current_kcb_thread_id() -> u64 {
    crate::thread::current().ok().map(|c| c.thread_id).unwrap_or(0)
}

#[cfg(test)]
fn current_kcb_thread_id() -> u64 {
    extern crate std;
    static NEXT_TEST_TID: AtomicU64 = AtomicU64::new(1);
    std::thread_local! {
        static TEST_TID: u64 = NEXT_TEST_TID.fetch_add(1, Ordering::Relaxed);
    }
    TEST_TID.with(|id| *id)
}

/// One V100's events. Valid all-zero.
struct Gv100 {
    pci: AtomicPtr<c_void>,
    owner: *mut c_void,
    /// nvdriver's own callbacks and their context (`live_pci_irq` on); `inner_ctx` null = ours alone.
    inner: Option<IrqCallbacks>,
    inner_ctx: *mut c_void,
    inner_woke: AtomicBool,
    gpu: AtomicU32,
    mask: AtomicU32,
    gr_bit: u32,
    ce_bit: [u32; 9],
    pending: AtomicU32,
    on: AtomicBool,
    stuck: AtomicU32,
    irqs: AtomicU64,
    posts: AtomicU64,
    busy: AtomicU64,
    /// Display-equipped Volta GV100 (`Quadro GV100` / `TITAN V`) PDISP + PMGR IRQ state.
    /// Remains `false` on headless Tesla V100 so headless IRQ paths stay 100% unchanged.
    disp_enabled: AtomicBool,
    /// Set `true` ONLY after `NV_PMC_INTR_EN_SET_0` display arming write succeeded (cleared on
    /// mask, teardown, or PDISP fault containment), distinct from requested `disp_enabled`.
    disp_armed: AtomicBool,
    disp_heads: AtomicU32,
    aux_port_mask: AtomicU32,
    vblank_pending: AtomicU32,
    vblank_count: [AtomicU32; 4],
    sv_pending: AtomicU32,
    exc_win_pending: AtomicU32,
    exc_winim_pending: AtomicU32,
    exc_other_pending: AtomicU32,
    /// Monotonic channel-retirement sequence counter + per-slot parity generations
    /// (even = retired/inactive, odd = active allocation) so hard-IRQ exception latching and
    /// deferred delivery never attribute an old channel's acknowledged exception to a replacement
    /// allocation occupying the same slot.
    exc_seq: AtomicU32,
    exc_chn_gen: [AtomicU32; GV100_EXC_SLOTS],
    exc_chn_retired_at: [AtomicU32; GV100_EXC_SLOTS],
    exc_latched_gen: [AtomicU32; GV100_EXC_SLOTS],
    restart_retry_pending: AtomicBool,
    awaken_win_pending: AtomicU32,
    awaken_other_pending: AtomicU32,
    /// Per-registration resumption state when `kcb_ring` fills mid-pass during AWAKEN dispatch,
    /// so retries continue at the rejected listener instead of restarting from slot 0.
    awaken_resume_active: AtomicBool,
    awaken_resume_idx: AtomicU32,
    awaken_resume_win: AtomicU32,
    awaken_resume_other: AtomicU32,
    aux_plug_pending: AtomicU32,
    aux_unplug_pending: AtomicU32,
    /// Monotonic per-AUX-port unplug counter incremented in hard IRQ before latching
    /// `aux_unplug_pending`, so SCDC tracking distinguishes replacement sinks from post-unplug
    /// SCDC writes.
    aux_unplug_epoch: [AtomicU32; 4],
    aux_irq_pending: AtomicU32,
    hotplug_plug_pending: AtomicU32,
    hotplug_unplug_pending: AtomicU32,
    hotplug_irq_pending: AtomicU32,
    /// Separate consecutive fault budgets for PDISP (bit 26) and PMGR (bit 21) so PMGR AUX
    /// acknowledgments never clear PDISP fault history.
    unhandled_disp: AtomicU32,
    unhandled_pmgr: AtomicU32,
    /// Compact lock-protected ring and in-flight execution tracker for deferred `0x78`/`0x7e`
    /// display AWAKEN kernel callbacks.
    kcb_lock: AtomicBool,
    kcb_draining: AtomicBool,
    kcb_head: AtomicU32,
    kcb_tail: AtomicU32,
    kcb_exec_active: AtomicBool,
    kcb_exec_client: AtomicU32,
    kcb_exec_handle: AtomicU32,
    kcb_exec_seq: AtomicU32,
    kcb_exec_tid: AtomicU64,
    kcb_cancel_wait_seq: AtomicU32,
    kcb_ring: [core::cell::UnsafeCell<PendingKernelCb>; GV100_KCB_RING],
}

struct Gv100Table([core::cell::UnsafeCell<Gv100>; MAX_GV100]);
unsafe impl Sync for Gv100Table {}

#[allow(clippy::declare_interior_mutable_const)]
const GV100_EMPTY: core::cell::UnsafeCell<Gv100> = core::cell::UnsafeCell::new(Gv100 {
    pci: AtomicPtr::new(core::ptr::null_mut()),
    owner: core::ptr::null_mut(),
    inner: None,
    inner_ctx: core::ptr::null_mut(),
    inner_woke: AtomicBool::new(false),
    gpu: AtomicU32::new(0),
    mask: AtomicU32::new(0),
    gr_bit: u32::MAX,
    ce_bit: [u32::MAX; 9],
    pending: AtomicU32::new(0),
    on: AtomicBool::new(false),
    stuck: AtomicU32::new(0),
    irqs: AtomicU64::new(0),
    posts: AtomicU64::new(0),
    busy: AtomicU64::new(0),
    disp_enabled: AtomicBool::new(false),
    disp_armed: AtomicBool::new(false),
    disp_heads: AtomicU32::new(0),
    aux_port_mask: AtomicU32::new(0),
    vblank_pending: AtomicU32::new(0),
    vblank_count: [const { AtomicU32::new(0) }; 4],
    sv_pending: AtomicU32::new(0),
    exc_win_pending: AtomicU32::new(0),
    exc_winim_pending: AtomicU32::new(0),
    exc_other_pending: AtomicU32::new(0),
    exc_seq: AtomicU32::new(1),
    exc_chn_gen: [const { AtomicU32::new(0) }; GV100_EXC_SLOTS],
    exc_chn_retired_at: [const { AtomicU32::new(0) }; GV100_EXC_SLOTS],
    exc_latched_gen: [const { AtomicU32::new(0) }; GV100_EXC_SLOTS],
    restart_retry_pending: AtomicBool::new(false),
    awaken_win_pending: AtomicU32::new(0),
    awaken_other_pending: AtomicU32::new(0),
    awaken_resume_active: AtomicBool::new(false),
    awaken_resume_idx: AtomicU32::new(0),
    awaken_resume_win: AtomicU32::new(0),
    awaken_resume_other: AtomicU32::new(0),
    aux_plug_pending: AtomicU32::new(0),
    aux_unplug_pending: AtomicU32::new(0),
    aux_unplug_epoch: [const { AtomicU32::new(0) }; 4],
    aux_irq_pending: AtomicU32::new(0),
    hotplug_plug_pending: AtomicU32::new(0),
    hotplug_unplug_pending: AtomicU32::new(0),
    hotplug_irq_pending: AtomicU32::new(0),
    unhandled_disp: AtomicU32::new(0),
    unhandled_pmgr: AtomicU32::new(0),
    kcb_lock: AtomicBool::new(false),
    kcb_draining: AtomicBool::new(false),
    kcb_head: AtomicU32::new(0),
    kcb_tail: AtomicU32::new(0),
    kcb_exec_active: AtomicBool::new(false),
    kcb_exec_client: AtomicU32::new(0),
    kcb_exec_handle: AtomicU32::new(0),
    kcb_exec_seq: AtomicU32::new(0),
    kcb_exec_tid: AtomicU64::new(0),
    kcb_cancel_wait_seq: AtomicU32::new(0),
    kcb_ring: [const {
        core::cell::UnsafeCell::new(PendingKernelCb {
            client: 0,
            class: 0,
            h_event: 0,
            data: 0,
            status: 0,
            callback_fn: 0,
            callback_arg: 0,
            ev_data: [0, 0],
            ev_data_words: 0,
        })
    }; GV100_KCB_RING],
});
static GV100: Gv100Table = Gv100Table([GV100_EMPTY; MAX_GV100]);

const PMC_INTR_NONSTALL: u32 = 0x104;
const PMC_INTR_EN_SET_NONSTALL: u32 = 0x164;
const PMC_INTR_EN_CLEAR_NONSTALL: u32 = 0x184;

impl Gv100 {
    /// `NV_PTOP_DEVICE_INFO`: the PMC non-stall bits of GR and the copy engines (LCE).
    fn ptop(&mut self) {
        let pci = self.pci.load(Ordering::Relaxed);
        self.gr_bit = u32::MAX;
        self.ce_bit = [u32::MAX; 9];
        let (mut kind, mut inst, mut intr) = (u32::MAX, 0u32, u32::MAX);
        for i in 0..64 {
            let d = rd(pci, 0x2_2700 + 4 * i);
            match d & 3 {
                0 => continue,
                1 => inst = (d >> 26) & 0xf,
                2 => {
                    if d & 8 != 0 {
                        intr = (d >> 15) & 0x1f;
                    }
                }
                _ => kind = (d >> 2) & 0x1fff_ffff,
            }
            if d & 0x8000_0000 != 0 {
                continue; // chained: the record goes on
            }
            if kind == 0 && intr < 32 {
                self.gr_bit = intr;
            } else if kind == 0x13 && inst < 9 && intr < 32 {
                self.ce_bit[inst as usize] = intr;
            }
            kind = u32::MAX;
            inst = 0;
            intr = u32::MAX;
        }
        let mut m = if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        };
        for &b in self.ce_bit.iter() {
            if b < 32 {
                m |= 1 << b;
            }
        }
        self.mask
            .store(m & !self.stuck.load(Ordering::Relaxed), Ordering::Release);
    }

    #[inline]
    fn lock_kcb(&self) {
        while self
            .kcb_lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    #[inline]
    fn unlock_kcb(&self) {
        self.kcb_lock.store(false, Ordering::Release);
    }

    fn has_pending_kcb(&self) -> bool {
        self.kcb_head.load(Ordering::Acquire) != self.kcb_tail.load(Ordering::Acquire)
    }

    fn clear_kcbs(&self) {
        self.lock_kcb();
        let tail = self.kcb_tail.load(Ordering::Relaxed);
        self.kcb_head.store(tail, Ordering::Release);
        if self.kcb_exec_active.load(Ordering::Acquire) {
            let seq = self.kcb_exec_seq.load(Ordering::Relaxed);
            self.kcb_cancel_wait_seq.store(seq, Ordering::Release);
        }
        self.unlock_kcb();
    }

    fn queue_kcb(&self, cb: PendingKernelCb) -> bool {
        self.lock_kcb();
        let head = self.kcb_head.load(Ordering::Relaxed);
        let tail = self.kcb_tail.load(Ordering::Relaxed);
        if tail.wrapping_sub(head) >= GV100_KCB_RING as u32 {
            self.unlock_kcb();
            return false;
        }
        unsafe {
            *self.kcb_ring[(tail as usize) % GV100_KCB_RING].get() = cb;
        }
        self.kcb_tail.store(tail.wrapping_add(1), Ordering::Release);
        self.unlock_kcb();
        true
    }

    #[inline(never)]
    fn dispatch_kcbs(&self) {
        loop {
            if self.kcb_draining.swap(true, Ordering::AcqRel) {
                return;
            }
            loop {
                self.lock_kcb();
                let head = self.kcb_head.load(Ordering::Relaxed);
                let tail = self.kcb_tail.load(Ordering::Relaxed);
                if head == tail {
                    self.unlock_kcb();
                    break;
                }
                let cb = unsafe { *self.kcb_ring[(head as usize) % GV100_KCB_RING].get() };
                if cb.callback_fn != 0 {
                    // Record in-flight execution BEFORE advancing `kcb_head` so cancellation
                    // under `nv_rs_rmapi_lock` can never miss a callback between dequeue and invoke.
                    let next_seq = match self.kcb_exec_seq.load(Ordering::Relaxed).wrapping_add(1) {
                        0 => 1,
                        s => s,
                    };
                    self.kcb_exec_client.store(cb.client, Ordering::Relaxed);
                    self.kcb_exec_handle.store(cb.h_event, Ordering::Relaxed);
                    self.kcb_exec_seq.store(next_seq, Ordering::Relaxed);
                    self.kcb_exec_tid
                        .store(current_kcb_thread_id(), Ordering::Relaxed);
                    self.kcb_exec_active.store(true, Ordering::Release);
                }
                self.kcb_head.store(head.wrapping_add(1), Ordering::Release);
                self.unlock_kcb();
                if cb.callback_fn != 0 {
                    unsafe { invoke_kernel_cb(cb) };
                    self.lock_kcb();
                    self.kcb_exec_active.store(false, Ordering::Release);
                    self.kcb_exec_client.store(0, Ordering::Relaxed);
                    self.kcb_exec_handle.store(0, Ordering::Relaxed);
                    self.kcb_exec_tid.store(0, Ordering::Relaxed);
                    self.unlock_kcb();
                }
            }
            self.kcb_draining.store(false, Ordering::Release);
            if !self.has_pending_kcb() {
                return;
            }
        }
    }

    /// Bounded consecutive-fault containment for PMC-confirmed PDISP/PMGR display interrupts:
    /// maintains separate per-source budgets (`unhandled_disp` for PDISP, `unhandled_pmgr` for
    /// PMGR) allowing retries up to 8 consecutive faults while owning the IRQ (so MSI is rearmed),
    /// then masks `pmc_bit` and clears `disp_armed` when PDISP is masked.
    #[inline]
    fn record_disp_fault(&self, pci: *mut c_void, pmc_bit: u32) {
        let is_pdisp = (pmc_bit & nvdisp_v0300::NV_PMC_INTR_PDISP) != 0;
        let counter = if is_pdisp {
            &self.unhandled_disp
        } else {
            &self.unhandled_pmgr
        };
        if counter.fetch_add(1, Ordering::Relaxed) >= 7 {
            wr(pci, nvdisp_v0300::NV_PMC_INTR_EN_CLEAR_0, pmc_bit);
            if is_pdisp {
                self.disp_armed.store(false, Ordering::Release);
            }
        }
    }

    /// Arms PMC display interrupt enables (`PDISP` and, if AUX ports exist, `PMGR`) and updates
    /// `disp_armed` ONLY if the BAR0 write succeeds.
    #[inline]
    fn arm_disp_pmc(&self, pci: *mut c_void) -> i32 {
        let mut en0 = nvdisp_v0300::NV_PMC_INTR_PDISP;
        if self.aux_port_mask.load(Ordering::Relaxed) != 0 {
            en0 |= nvdisp_v0300::NV_PMC_INTR_PMGR;
        }
        let rc = wr_checked(pci, nvdisp_v0300::NV_PMC_INTR_EN_SET_0, en0);
        self.disp_armed.store(rc == 0, Ordering::Release);
        rc
    }

    #[inline(never)]
    fn clear_exc_pending_bit(&self, chn: usize) {
        if let Some((kind, bit)) = gv100_exc_mask_bit_for_chn(chn) {
            match kind {
                0 => {
                    self.exc_win_pending.fetch_and(!bit, Ordering::AcqRel);
                }
                1 => {
                    self.exc_winim_pending.fetch_and(!bit, Ordering::AcqRel);
                }
                _ => {
                    self.exc_other_pending.fetch_and(!bit, Ordering::AcqRel);
                }
            }
        }
    }

    #[inline(never)]
    fn latch_exc_mask(&self, pre_seq: u32, kind: u8, mut raw_mask: u32) -> u32 {
        let mut accepted = 0u32;
        while raw_mask != 0 {
            let bit = raw_mask.trailing_zeros();
            raw_mask &= raw_mask - 1;
            let Some(chn) = gv100_exc_chn_from_mask_bit(kind, bit) else {
                continue;
            };
            let cur_gen = self.exc_chn_gen[chn].load(Ordering::Acquire);
            let retired_at = self.exc_chn_retired_at[chn].load(Ordering::Acquire);
            if (retired_at.wrapping_sub(pre_seq) as i32) <= 0 && (cur_gen & 1) != 0 {
                self.exc_latched_gen[chn].store(cur_gen, Ordering::Release);
                accepted |= 1u32 << bit;
            }
        }
        accepted
    }

    #[inline(never)]
    fn filter_live_exc_mask(&self, kind: u8, mut raw_mask: u32) -> u32 {
        let mut live = 0u32;
        while raw_mask != 0 {
            let bit = raw_mask.trailing_zeros();
            raw_mask &= raw_mask - 1;
            let Some(chn) = gv100_exc_chn_from_mask_bit(kind, bit) else {
                continue;
            };
            let cur_gen = self.exc_chn_gen[chn].load(Ordering::Acquire);
            let latched = self.exc_latched_gen[chn].load(Ordering::Acquire);
            if (cur_gen & 1) != 0 && latched == cur_gen {
                live |= 1u32 << bit;
            }
        }
        live
    }

    /// Hard IRQ display service for display-equipped Volta GV100 (`NV_PMC_INTR(0)` bit 26 `PDISP`
    /// and bit 21 `PMGR`). Uses `nvdisp_v0300` `v03_00`-safe helpers (NEVER touches GA102+ `0x611868`).
    #[inline(never)]
    fn top_disp(&self, pci: *mut c_void) -> bool {
        let pmc0 = rd(pci, nvdisp_v0300::NV_PMC_INTR_0);
        let en0 = rd(pci, nvdisp_v0300::NV_PMC_INTR_EN_0);
        if bar0_poll::is_pri_fault_word(pmc0) || bar0_poll::is_pri_fault_word(en0) {
            return false;
        }
        let active0 = pmc0 & en0;
        let disp_mask = nvdisp_v0300::NV_PMC_INTR_PDISP | nvdisp_v0300::NV_PMC_INTR_PMGR;
        if (active0 & disp_mask) == 0 {
            return false;
        }
        let mut disp_io = IrqRegIo(pci);
        let mut handled = false;
        if (active0 & nvdisp_v0300::NV_PMC_INTR_PDISP) != 0 {
            let heads = self.disp_heads.load(Ordering::Relaxed) as u8;
            let pre_exc_seq = self.exc_seq.load(Ordering::Acquire);
            match nvdisp_v0300::read_and_ack_pdisp_intr(&mut disp_io, heads) {
                Ok(st) => {
                    if st.vblank_head_mask != 0 {
                        self.vblank_pending
                            .fetch_or(u32::from(st.vblank_head_mask), Ordering::AcqRel);
                        let mut h = 0usize;
                        while h < 4 {
                            if ((st.vblank_head_mask >> h) & 1) != 0 {
                                self.vblank_count[h].fetch_add(1, Ordering::Relaxed);
                            }
                            h += 1;
                        }
                    }
                    if st.sv_mask != 0 {
                        self.sv_pending
                            .fetch_or(u32::from(st.sv_mask), Ordering::AcqRel);
                    }
                    let latched_exc_win = if st.exc_win != 0 {
                        let m = self.latch_exc_mask(pre_exc_seq, 0, st.exc_win);
                        if m != 0 {
                            self.exc_win_pending.fetch_or(m, Ordering::AcqRel);
                        }
                        m
                    } else {
                        0
                    };
                    let latched_exc_winim = if st.exc_winim != 0 {
                        let m = self.latch_exc_mask(pre_exc_seq, 1, st.exc_winim);
                        if m != 0 {
                            self.exc_winim_pending.fetch_or(m, Ordering::AcqRel);
                        }
                        m
                    } else {
                        0
                    };
                    let latched_exc_other = if st.exc_other != 0 {
                        let m = self.latch_exc_mask(pre_exc_seq, 2, st.exc_other);
                        if m != 0 {
                            self.exc_other_pending.fetch_or(m, Ordering::AcqRel);
                        }
                        m
                    } else {
                        0
                    };
                    if st.awaken_win != 0 {
                        self.awaken_win_pending
                            .fetch_or(st.awaken_win, Ordering::AcqRel);
                    }
                    if st.awaken_other != 0 {
                        self.awaken_other_pending
                            .fetch_or(st.awaken_other, Ordering::AcqRel);
                    }
                    if st.sv_mask != 0
                        || (latched_exc_win | latched_exc_winim | latched_exc_other) != 0
                        || (st.awaken_win | st.awaken_other) != 0
                    {
                        self.pending.fetch_or(1 << SLOT_DISP, Ordering::AcqRel);
                    }
                    if st.any_acked && st.partial_error.is_none() {
                        self.unhandled_disp.store(0, Ordering::Relaxed);
                    } else {
                        // PMC confirmed enabled PDISP is pending, but either nothing was acked
                        // or a later leaf read failed after a partial ack: own the IRQ so MSI is
                        // rearmed and mask PDISP after bounded consecutive retries.
                        self.record_disp_fault(pci, nvdisp_v0300::NV_PMC_INTR_PDISP);
                    }
                    handled = true;
                }
                Err(_) => {
                    // PMC confirmed enabled PDISP is pending, but leaf read failed before acking:
                    // distinguish from an unowned IRQ so `gv100_top` still rearms MSI within a
                    // bounded fault budget and masks PDISP + marks unready if faults persist.
                    self.record_disp_fault(pci, nvdisp_v0300::NV_PMC_INTR_PDISP);
                    handled = true;
                }
            }
        }
        if (active0 & nvdisp_v0300::NV_PMC_INTR_PMGR) != 0 {
            match nvdisp_v0300::read_and_ack_pmgr_aux_intr(&mut disp_io) {
                Ok(aux) => {
                    if aux.raw != 0 {
                        if aux.plug_mask != 0 {
                            self.aux_plug_pending
                                .fetch_or(u32::from(aux.plug_mask), Ordering::AcqRel);
                        }
                        if aux.unplug_mask != 0 {
                            for p in 0..4usize {
                                if ((aux.unplug_mask >> p) & 1) != 0 {
                                    self.aux_unplug_epoch[p].fetch_add(1, Ordering::AcqRel);
                                }
                            }
                            self.aux_unplug_pending
                                .fetch_or(u32::from(aux.unplug_mask), Ordering::AcqRel);
                        }
                        if aux.irq_mask != 0 {
                            self.aux_irq_pending
                                .fetch_or(u32::from(aux.irq_mask), Ordering::AcqRel);
                        }
                        if (aux.plug_mask | aux.unplug_mask | aux.irq_mask) != 0 {
                            self.pending.fetch_or(1 << SLOT_DISP, Ordering::AcqRel);
                        }
                        self.unhandled_pmgr.store(0, Ordering::Relaxed);
                        handled = true;
                    }
                }
                Err(_) => {
                    self.record_disp_fault(pci, nvdisp_v0300::NV_PMC_INTR_PMGR);
                    handled = true;
                }
            }
        }
        handled
    }

    fn has_pending_dp_irq(&self) -> bool {
        self.hotplug_irq_pending.load(Ordering::Acquire) != 0
    }

    fn has_modeset_pending(&self) -> bool {
        self.disp_enabled.load(Ordering::Acquire)
            && (self.vblank_pending.load(Ordering::Acquire) != 0
                || self.hotplug_plug_pending.load(Ordering::Acquire) != 0
                || self.hotplug_unplug_pending.load(Ordering::Acquire) != 0
                || self.has_pending_dp_irq()
                || self.has_pending_kcb())
    }

    fn take_pending_modeset(&self) -> PendingModeset {
        PendingModeset {
            gpu_id: self.gpu.load(Ordering::Acquire),
            vblank_heads: self.vblank_pending.swap(0, Ordering::AcqRel),
            plug_mask: self.hotplug_plug_pending.swap(0, Ordering::AcqRel),
            unplug_mask: self.hotplug_unplug_pending.swap(0, Ordering::AcqRel),
        }
    }

    fn reset_disp_counters(&self) {
        self.vblank_pending.store(0, Ordering::Relaxed);
        for c in self.vblank_count.iter() {
            c.store(0, Ordering::Relaxed);
        }
        self.sv_pending.store(0, Ordering::Relaxed);
        self.exc_win_pending.store(0, Ordering::Relaxed);
        self.exc_winim_pending.store(0, Ordering::Relaxed);
        self.exc_other_pending.store(0, Ordering::Relaxed);
        self.exc_seq.store(1, Ordering::Relaxed);
        for i in 0..GV100_EXC_SLOTS {
            self.exc_chn_gen[i].store(0, Ordering::Relaxed);
            self.exc_chn_retired_at[i].store(0, Ordering::Relaxed);
            self.exc_latched_gen[i].store(0, Ordering::Relaxed);
        }
        self.restart_retry_pending.store(false, Ordering::Relaxed);
        self.awaken_win_pending.store(0, Ordering::Relaxed);
        self.awaken_other_pending.store(0, Ordering::Relaxed);
        self.awaken_resume_active.store(false, Ordering::Relaxed);
        self.awaken_resume_idx.store(0, Ordering::Relaxed);
        self.awaken_resume_win.store(0, Ordering::Relaxed);
        self.awaken_resume_other.store(0, Ordering::Relaxed);
        self.aux_plug_pending.store(0, Ordering::Relaxed);
        self.aux_unplug_pending.store(0, Ordering::Relaxed);
        for ep in self.aux_unplug_epoch.iter() {
            ep.store(0, Ordering::Relaxed);
        }
        self.aux_irq_pending.store(0, Ordering::Relaxed);
        self.hotplug_plug_pending.store(0, Ordering::Relaxed);
        self.hotplug_unplug_pending.store(0, Ordering::Relaxed);
        self.hotplug_irq_pending.store(0, Ordering::Relaxed);
        self.unhandled_disp.store(0, Ordering::Relaxed);
        self.unhandled_pmgr.store(0, Ordering::Relaxed);
        self.clear_kcbs();
    }

    fn clear_disp_state(&self) {
        self.disp_enabled.store(false, Ordering::Release);
        self.disp_armed.store(false, Ordering::Release);
        self.disp_heads.store(0, Ordering::Relaxed);
        self.aux_port_mask.store(0, Ordering::Relaxed);
        self.reset_disp_counters();
    }

    /// Hard IRQ: clears our sources, posts nothing; `got` slots into `pending`. A pending bit whose source we cannot
    /// find would send the MSI again at once: that engine's events stay off.
    fn top(&self) -> bool {
        let pci = self.pci.load(Ordering::Relaxed);
        self.irqs.fetch_add(1, Ordering::Relaxed);
        let disp_handled = if self.disp_enabled.load(Ordering::Acquire) {
            self.top_disp(pci)
        } else {
            false
        };
        let raw = rd(pci, PMC_INTR_NONSTALL);
        let mask = self.mask.load(Ordering::Acquire);
        let p = raw & mask;
        if p == 0 || raw == u32::MAX {
            return disp_handled;
        }
        let (mut got, mut stuck) = (0u32, 0u32);
        if self.gr_bit < 32 && p & (1 << self.gr_bit) != 0 {
            let s = rd(pci, 0x40_0120);
            if s != u32::MAX && s & 2 != 0 {
                wr(pci, 0x40_0120, 2);
                got |= 1;
            } else {
                stuck |= 1 << self.gr_bit;
            }
        }
        for (i, &b) in self.ce_bit.iter().enumerate() {
            if b >= 32 || p & (1 << b) == 0 {
                continue;
            }
            let r = 0x10_4410 + 0x80 * i as u32;
            let s = rd(pci, r);
            if s != u32::MAX && s & 2 != 0 {
                wr(pci, r, 2);
                got |= 1 << (1 + i);
            } else {
                stuck |= 1 << b;
            }
        }
        if stuck != 0 {
            wr(pci, PMC_INTR_EN_CLEAR_NONSTALL, stuck);
            self.mask.fetch_and(!stuck, Ordering::AcqRel);
            self.stuck.fetch_or(stuck, Ordering::AcqRel);
        }
        if got != 0 {
            self.pending.fetch_or(got, Ordering::AcqRel);
        }
        true
    }

    fn mask_hw(&self) {
        self.on.store(false, Ordering::Release);
        self.disp_armed.store(false, Ordering::Release);
        let pci = self.pci.load(Ordering::Relaxed);
        wr(
            pci,
            PMC_INTR_EN_CLEAR_NONSTALL,
            self.mask.load(Ordering::Relaxed) | self.stuck.load(Ordering::Relaxed),
        );
        if self.disp_enabled.load(Ordering::Acquire) {
            wr(
                pci,
                nvdisp_v0300::NV_PMC_INTR_EN_CLEAR_0,
                nvdisp_v0300::NV_PMC_INTR_PDISP | nvdisp_v0300::NV_PMC_INTR_PMGR,
            );
        }
    }

    fn unmask_hw(&self) -> i32 {
        let m = self.mask.load(Ordering::Acquire);
        let disp_on = self.disp_enabled.load(Ordering::Acquire);
        if m == 0 && !disp_on {
            return ENODEV;
        }
        self.on.store(true, Ordering::Release);
        let pci = self.pci.load(Ordering::Relaxed);
        wr(pci, MSI_REARM, 0);
        if m != 0 {
            wr(pci, PMC_INTR_EN_SET_NONSTALL, m);
        }
        if disp_on {
            let rc = self.arm_disp_pmc(pci);
            if rc != 0 {
                self.mask_hw();
                return rc;
            }
        }
        0
    }

    /// Enabled stall interrupts still pending (`NV_PMC_INTR(0)` & `NV_PMC_INTR_EN(0)`) owned by
    /// the inner handler (excluding PDISP/PMGR while GV100 display service owns them); 0 when gone.
    fn stall_left(&self) -> u32 {
        let pci = self.pci.load(Ordering::Relaxed);
        let raw = rd(pci, 0x100);
        let en = rd(pci, 0x140);
        if raw == u32::MAX || en == u32::MAX {
            0
        } else {
            let mut left = raw & en;
            if self.disp_enabled.load(Ordering::Acquire) {
                left &= !(nvdisp_v0300::NV_PMC_INTR_PDISP | nvdisp_v0300::NV_PMC_INTR_PMGR);
            }
            left
        }
    }
}

unsafe extern "C" fn gv100_top(ctx: *mut c_void, _vector: u32) -> u32 {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        if !e.top() {
            return NONE;
        }
        wr(e.pci.load(Ordering::Relaxed), MSI_REARM, 0);
        if e.pending.load(Ordering::Acquire) != 0 || e.has_modeset_pending() {
            WAKE_THREAD
        } else {
            HANDLED
        }
    }
}

unsafe extern "C" fn gv100_thread(ctx: *mut c_void, _vector: u32) {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        if e.on.load(Ordering::Acquire) {
            post(
                e.gpu.load(Ordering::Acquire),
                &e.pending,
                &e.on,
                &e.posts,
                &e.busy,
            );
            if e.disp_enabled.load(Ordering::Acquire) {
                let pm = e.take_pending_modeset();
                if pm.vblank_heads != 0
                    || pm.plug_mask != 0
                    || pm.unplug_mask != 0
                    || e.has_pending_dp_irq()
                    || e.has_pending_kcb()
                {
                    dispatch_one_modeset(pm);
                }
            }
        }
    }
}

unsafe extern "C" fn gv100_mask(ctx: *mut c_void) -> i32 {
    unsafe {
        (*ctx.cast::<Gv100>()).mask_hw();
        0
    }
}

unsafe extern "C" fn gv100_unmask(ctx: *mut c_void) -> i32 {
    unsafe { (*ctx.cast::<Gv100>()).unmask_hw() }
}

static GV100_OPS: IrqCallbacks = IrqCallbacks {
    mask: gv100_mask,
    unmask: gv100_unmask,
    top: gv100_top,
    thread: gv100_thread,
};

// nvdriver's callbacks and ours on the one MSI. nvdriver's top half goes first: it masks its pending stall bits
// before ours re-arms the MSI. The GPU sends no MSI until the last one is re-armed (0x88704 = 0), and an MSI for a
// stall interrupt nvdriver's top half leaves alone ended with no re-arm (every later RM event of the GPU then
// waited for libcuda's poll). So the MSI is re-armed after nvdriver's thread, and at the end of each top half that
// does not wake it; an enabled stall interrupt still pending there gets a second look from nvdriver's top half and
// is masked if nvdriver leaves it again (it would send the MSI again at once; nvdriver's storm breaker masks such
// bits too, and its next unmask enables them again).

unsafe extern "C" fn chain_mask(ctx: *mut c_void) -> i32 {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let r = match e.inner {
            Some(inner) => (inner.mask)(e.inner_ctx),
            None => 0,
        };
        e.mask_hw();
        r
    }
}

unsafe extern "C" fn chain_unmask(ctx: *mut c_void) -> i32 {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let r = match e.inner {
            Some(inner) => (inner.unmask)(e.inner_ctx),
            None => 0,
        };
        if r == 0 && (e.mask.load(Ordering::Acquire) != 0 || e.disp_enabled.load(Ordering::Acquire)) {
            let rc = e.unmask_hw();
            if rc != 0 {
                if let Some(inner) = e.inner {
                    let _ = (inner.mask)(e.inner_ctx);
                }
                return rc;
            }
        }
        r
    }
}

unsafe extern "C" fn chain_top(ctx: *mut c_void, vector: u32) -> u32 {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let Some(inner) = e.inner else {
            return gv100_top(ctx, vector);
        };
        let mut a = (inner.top)(e.inner_ctx, vector);
        let ours = e.top();
        if a != WAKE_THREAD && e.stall_left() != 0 {
            a = (inner.top)(e.inner_ctx, vector);
        }
        let pending = e.pending.load(Ordering::Acquire) != 0 || e.has_modeset_pending();
        if a == WAKE_THREAD {
            e.inner_woke.store(true, Ordering::Release);
            return WAKE_THREAD; // re-armed after the thread
        }
        let pci = e.pci.load(Ordering::Relaxed);
        let left = e.stall_left();
        if left != 0 {
            wr(pci, 0x180, left);
        }
        wr(pci, MSI_REARM, 0);
        if pending {
            WAKE_THREAD
        } else if a == HANDLED || ours || left != 0 {
            HANDLED
        } else {
            NONE
        }
    }
}

unsafe extern "C" fn chain_thread(ctx: *mut c_void, vector: u32) {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        if e.inner_woke.swap(false, Ordering::AcqRel) {
            if let Some(inner) = e.inner {
                (inner.thread)(e.inner_ctx, vector);
            }
            wr(e.pci.load(Ordering::Relaxed), MSI_REARM, 0);
        }
        if e.on.load(Ordering::Acquire) {
            post(
                e.gpu.load(Ordering::Acquire),
                &e.pending,
                &e.on,
                &e.posts,
                &e.busy,
            );
            if e.disp_enabled.load(Ordering::Acquire) {
                let pm = e.take_pending_modeset();
                if pm.vblank_heads != 0
                    || pm.plug_mask != 0
                    || pm.unplug_mask != 0
                    || e.has_pending_dp_irq()
                    || e.has_pending_kcb()
                {
                    dispatch_one_modeset(pm);
                }
            }
        }
    }
}

static CHAIN_OPS: IrqCallbacks = IrqCallbacks {
    mask: chain_mask,
    unmask: chain_unmask,
    top: chain_top,
    thread: chain_thread,
};

/// The V100 at `pci`'s entry (made when new), its non-stall bits read again.
#[inline(never)]
fn gv100_entry(pci: *mut c_void, gpu: u32) -> Option<&'static mut Gv100> {
    for cell in GV100.0.iter() {
        let e = unsafe { &mut *cell.get() };
        if e.pci.load(Ordering::Acquire) == pci {
            e.gpu.store(gpu, Ordering::Release);
            e.ptop();
            return Some(e);
        }
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &mut *cell.get() };
        if e.pci
            .compare_exchange(
                core::ptr::null_mut(),
                pci,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            e.gpu.store(gpu, Ordering::Release);
            e.ptop();
            return Some(e);
        }
    }
    None
}

/// The IRQ owner `owner` was closed: its handlers are freed, so nothing reaches the V100 entries bound to it any more,
/// and they are free again (a GPU removed and probed again gets a new owner and a new entry). Ordinary deactivation
/// only quiesces the owner and keeps the entry.
pub(crate) fn gv100_owner_closed(owner: *mut c_void) {
    if owner.is_null() {
        return;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &mut *cell.get() };
        let pci = e.pci.load(Ordering::Acquire);
        if e.owner != owner || pci.is_null() {
            continue;
        }
        e.on.store(false, Ordering::Release);
        e.pending.store(0, Ordering::Release);
        // no device name: the PCI token may be gone with the owner's reference
        ga10x_gsp::note(
            core::ptr::null_mut(),
            b"gv100 events: entry freed, its IRQ owner closed (GPU, interrupts, posts, busy retries)\0",
            u64::from(e.gpu.load(Ordering::Relaxed)),
            e.irqs.load(Ordering::Relaxed),
            e.posts.load(Ordering::Relaxed),
            e.busy.load(Ordering::Relaxed),
        );
        e.owner = core::ptr::null_mut();
        e.inner = None;
        e.inner_ctx = core::ptr::null_mut();
        e.inner_woke.store(false, Ordering::Relaxed);
        e.gpu.store(0, Ordering::Relaxed);
        e.mask.store(0, Ordering::Relaxed);
        e.stuck.store(0, Ordering::Relaxed);
        e.irqs.store(0, Ordering::Relaxed);
        e.posts.store(0, Ordering::Relaxed);
        e.busy.store(0, Ordering::Relaxed);
        e.clear_disp_state();
        e.gr_bit = u32::MAX;
        e.ce_bit = [u32::MAX; 9];
        e.pci.store(core::ptr::null_mut(), Ordering::Release);
    }
}

/// `LiveEngine::arm_pgraph_irq` with `live_pci_irq` on, in place of its `nv_rs_irq_bind(owner, inner, inner_ctx)`:
/// binds our callbacks around nvdriver's. Returns what `nv_rs_irq_bind` returns; the caller arms. Without events
/// nvdriver's callbacks are bound alone.
#[inline(never)]
pub(crate) unsafe fn gv100_chain(
    owner: *mut c_void,
    pci: *mut c_void,
    gpu: u32,
    inner: &'static IrqCallbacks,
    inner_ctx: *mut c_void,
) -> i32 {
    unsafe {
        if !nv_rs_ga10x_events_enabled() || pci.is_null() || owner.is_null() {
            return nv_rs_irq_bind(owner, inner, inner_ctx);
        }
        let Some(e) = gv100_entry(pci, gpu) else {
            return nv_rs_irq_bind(owner, inner, inner_ctx);
        };
        e.owner = owner;
        e.inner = Some(*inner);
        e.inner_ctx = inner_ctx;
        let rc = nv_rs_irq_bind(owner, &CHAIN_OPS, (e as *mut Gv100).cast());
        ga10x_gsp::note(
            pci,
            b"gv100 events: with nvdriver's interrupt service (rc, GPU, non-stall mask)\0",
            rc as u64,
            u64::from(gpu),
            u64::from(e.mask.load(Ordering::Relaxed)),
            0,
        );
        rc
    }
}

/// `LiveEngine::arm_pgraph_irq` with `live_pci_irq` off: our callbacks alone on the GPU's cold IRQ owner, armed.
#[inline(never)]
pub(crate) unsafe fn gv100_alone(owner: *mut c_void, pci: *mut c_void, gpu: u32) -> i32 {
    unsafe {
        if !nv_rs_ga10x_events_enabled() || pci.is_null() || owner.is_null() {
            return EINVAL;
        }
        let Some(e) = gv100_entry(pci, gpu) else {
            return EINVAL;
        };
        e.owner = owner;
        e.inner = None;
        e.inner_ctx = core::ptr::null_mut();
        let mut rc = nv_rs_irq_bind(owner, &GV100_OPS, (e as *mut Gv100).cast());
        if rc == 0 || rc == -16 {
            rc = nv_rs_irq_arm(owner);
        }
        ga10x_gsp::note(
            pci,
            b"gv100 events: alone (rc, GPU, non-stall mask)\0",
            rc as u64,
            u64::from(gpu),
            u64::from(e.mask.load(Ordering::Relaxed)),
            0,
        );
        rc
    }
}

/// Enables or disables GV100 hardware `PDISP` (PMC0 bit 26) + `PMGR` (PMC0 bit 21) IRQ
/// servicing on the matching `Gv100` slot. Returns `Err(INVALID_STATE)` when the IRQ owner is
/// already armed (`on == true`) and late PMC display-enable arming fails; preserves deferred
/// arming (`Ok(())`) while `on == false`. No-op on headless Tesla V100 where never enabled.
#[inline(never)]
pub(crate) fn gv100_set_display_enabled(
    pci: *mut c_void,
    gpu: u32,
    enabled: bool,
    num_heads: u8,
    aux_port_mask: u8,
) -> Result<(), nv_rs_abi::NvStatus> {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        let epci = e.pci.load(Ordering::Acquire);
        let matches_slot = (!pci.is_null() && epci == pci)
            || (!epci.is_null() && e.gpu.load(Ordering::Acquire) == gpu);
        if !matches_slot {
            continue;
        }
        if enabled {
            // Volta GV100 hardware PMGR AUX interrupt registers expose 4 AUX ports (`0..4`).
            let aux_mask = aux_port_mask & 0x0f;
            e.disp_heads
                .store(u32::from(num_heads).min(MAX_DISP_HEADS), Ordering::Relaxed);
            e.aux_port_mask
                .store(u32::from(aux_mask), Ordering::Relaxed);
            // Reset all pending display counters/masks (including `vblank_count`) BEFORE
            // publishing `disp_enabled = true` so no late IRQ from a previous session leaks.
            e.disp_armed.store(false, Ordering::Release);
            e.reset_disp_counters();
            e.disp_enabled.store(true, Ordering::Release);
            if e.on.load(Ordering::Acquire) && !epci.is_null() && e.arm_disp_pmc(epci) != 0 {
                e.clear_disp_state();
                return Err(nv_rs_core::rmapi::status::INVALID_STATE);
            }
        } else {
            e.clear_disp_state();
            if !epci.is_null() {
                wr(
                    epci,
                    nvdisp_v0300::NV_PMC_INTR_EN_CLEAR_0,
                    nvdisp_v0300::NV_PMC_INTR_PDISP | nvdisp_v0300::NV_PMC_INTR_PMGR,
                );
            }
        }
        return Ok(());
    }
    Ok(())
}

/// Returns `true` when `gpu` has an armed GV100 IRQ handler (`GV100_OPS` or `CHAIN_OPS`)
/// servicing PDISP/PMGR display interrupts (`on && disp_enabled && disp_armed`). Returns `false`
/// when `ga10x_events=0`, IRQ binding failed, PMC display arming failed, or fault containment
/// masked PDISP, so modeset never accepts unserviceable listeners.
pub(crate) fn gv100_display_irq_ready(gpu: u32) -> bool {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if !e.pci.load(Ordering::Acquire).is_null()
            && e.gpu.load(Ordering::Acquire) == gpu
            && e.on.load(Ordering::Acquire)
            && e.disp_enabled.load(Ordering::Acquire)
            && e.disp_armed.load(Ordering::Acquire)
        {
            return true;
        }
    }
    false
}

/// Test helper: updates `aux_unplug_epoch[aux_port]` on the dedicated test slot (`MAX_GV100 - 2`)
/// while inside `test_with_aux_unplug_epoch`, simulating a concurrent hot-unplug IRQ mid-operation.
#[cfg(test)]
pub(crate) fn test_set_aux_unplug_epoch(gpu: u32, aux_port: u8, epoch: u32) {
    let e = unsafe { &*GV100.0[MAX_GV100 - 2].get() };
    if !e.pci.load(Ordering::Acquire).is_null()
        && e.gpu.load(Ordering::Acquire) == gpu
        && (aux_port as usize) < 4
    {
        e.aux_unplug_epoch[usize::from(aux_port)].store(epoch, Ordering::Release);
    }
}

/// Test helper: returns `true` when channel `chn_num` (`0..81`) currently has a live (odd)
/// exception parity generation on the dedicated test slot (`MAX_GV100 - 2`).
#[cfg(test)]
pub(crate) fn test_channel_exc_live(gpu: u32, chn_num: u8) -> bool {
    let chn = usize::from(chn_num);
    if chn >= GV100_EXC_SLOTS {
        return false;
    }
    let e = unsafe { &*GV100.0[MAX_GV100 - 2].get() };
    !e.pci.load(Ordering::Acquire).is_null()
        && e.gpu.load(Ordering::Acquire) == gpu
        && (e.exc_chn_gen[chn].load(Ordering::Acquire) & 1) != 0
}

/// Test helper: publishes a temporary GV100 display IRQ slot with `aux_unplug_epoch[aux_port]`
/// set to `epoch` while running `f`, using a dedicated non-overlapping slot (`MAX_GV100 - 2`).
#[cfg(test)]
pub(crate) fn test_with_aux_unplug_epoch<R>(
    gpu: u32,
    aux_port: u8,
    epoch: u32,
    f: impl FnOnce() -> R,
) -> R {
    let e = unsafe { &*GV100.0[MAX_GV100 - 2].get() };
    e.pci.store(0x2000usize as *mut c_void, Ordering::Release);
    e.gpu.store(gpu, Ordering::Release);
    e.disp_enabled.store(true, Ordering::Release);
    if (aux_port as usize) < 4 {
        e.aux_unplug_epoch[usize::from(aux_port)].store(epoch, Ordering::Release);
    }
    let out = f();
    e.clear_disp_state();
    e.gpu.store(0, Ordering::Release);
    e.pci.store(core::ptr::null_mut(), Ordering::Release);
    out
}

/// Returns the current monotonic AUX unplug epoch for `(gpu, aux_port)` (`0..4`).
pub(crate) fn gv100_aux_unplug_epoch(gpu: u32, aux_port: u8) -> u32 {
    if aux_port >= 4 {
        return 0;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if !e.pci.load(Ordering::Acquire).is_null()
            && e.disp_enabled.load(Ordering::Acquire)
            && e.gpu.load(Ordering::Acquire) == gpu
        {
            return e.aux_unplug_epoch[usize::from(aux_port)].load(Ordering::Acquire);
        }
    }
    0
}

/// Atomically steals deferred GV100 PDISP/PMGR interrupt work captured in hard IRQ for `gpu`.
pub(crate) fn gv100_take_disp_work(gpu: u32) -> Gv100DispWork {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        let aux_unplug = e.aux_unplug_pending.swap(0, Ordering::AcqRel) as u8;
        let aux_unplug_epochs = [
            e.aux_unplug_epoch[0].load(Ordering::Acquire),
            e.aux_unplug_epoch[1].load(Ordering::Acquire),
            e.aux_unplug_epoch[2].load(Ordering::Acquire),
            e.aux_unplug_epoch[3].load(Ordering::Acquire),
        ];
        let (awaken_win, awaken_other, awaken_resume_idx, has_more_awaken) =
            if e.awaken_resume_active.swap(false, Ordering::AcqRel) {
                let idx = e.awaken_resume_idx.swap(0, Ordering::AcqRel);
                let win = e.awaken_resume_win.swap(0, Ordering::AcqRel);
                let other = e.awaken_resume_other.swap(0, Ordering::AcqRel);
                let more = (e.awaken_win_pending.load(Ordering::Acquire)
                    | e.awaken_other_pending.load(Ordering::Acquire))
                    != 0;
                (win, other, idx, more)
            } else {
                (
                    e.awaken_win_pending.swap(0, Ordering::AcqRel),
                    e.awaken_other_pending.swap(0, Ordering::AcqRel),
                    0,
                    false,
                )
            };
        let raw_exc_win = e.exc_win_pending.swap(0, Ordering::AcqRel);
        let raw_exc_winim = e.exc_winim_pending.swap(0, Ordering::AcqRel);
        let raw_exc_other = e.exc_other_pending.swap(0, Ordering::AcqRel);
        return Gv100DispWork {
            sv_mask: e.sv_pending.swap(0, Ordering::AcqRel) as u8,
            exc_win: e.filter_live_exc_mask(0, raw_exc_win),
            exc_winim: e.filter_live_exc_mask(1, raw_exc_winim),
            exc_other: e.filter_live_exc_mask(2, raw_exc_other),
            retry_exc_restarts: e.restart_retry_pending.swap(false, Ordering::AcqRel),
            awaken_win,
            awaken_other,
            awaken_resume_idx,
            has_more_awaken,
            aux_plug: e.aux_plug_pending.swap(0, Ordering::AcqRel) as u8,
            aux_unplug,
            aux_unplug_epochs,
            aux_irq: e.aux_irq_pending.swap(0, Ordering::AcqRel) as u8,
        };
    }
    Gv100DispWork::default()
}

/// Marks hardware display channel slot `chn_num` (`0..81`) active for exception delivery on `gpu`
/// by advancing its parity generation to the next strictly larger odd value and clearing any stale
/// pending bit. Caller must hold `nv_rs_rmapi_lock`.
#[inline(never)]
pub(crate) fn gv100_activate_channel_exc(gpu: u32, chn_num: u8) {
    let chn = usize::from(chn_num);
    if chn >= GV100_EXC_SLOTS {
        return;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        e.clear_exc_pending_bit(chn);
        e.exc_latched_gen[chn].store(0, Ordering::Release);
        let cur = e.exc_chn_gen[chn].load(Ordering::Relaxed);
        let next = if (cur & 1) == 0 {
            cur.wrapping_add(1)
        } else {
            cur.wrapping_add(2)
        };
        e.exc_chn_gen[chn].store(next, Ordering::Release);
        return;
    }
}

/// Retires hardware display channel slot `chn_num` (`0..81`) from exception delivery on `gpu`:
/// advances its parity generation to the next even (inactive) value, stamps `exc_chn_retired_at`
/// with a strictly newer `exc_seq`, and clears any queued exception bit so stale acknowledged
/// exceptions can never be serviced against a replacement allocation in that slot.
/// Caller must hold `nv_rs_rmapi_lock`.
#[inline(never)]
pub(crate) fn gv100_retire_channel_exc(gpu: u32, chn_num: u8) {
    let chn = usize::from(chn_num);
    if chn >= GV100_EXC_SLOTS {
        return;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        let cur = e.exc_chn_gen[chn].load(Ordering::Relaxed);
        let next = if (cur & 1) == 1 {
            cur.wrapping_add(1)
        } else {
            cur.wrapping_add(2)
        };
        e.exc_chn_gen[chn].store(next, Ordering::Release);
        let seq = e.exc_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        e.exc_chn_retired_at[chn].store(seq, Ordering::Release);
        e.exc_latched_gen[chn].store(0, Ordering::Release);
        e.clear_exc_pending_bit(chn);
        return;
    }
}

/// Saves per-registration AWAKEN resume progress when `kcb_ring` filled mid-pass, so the next
/// deferred `SLOT_DISP` pass resumes at `next_idx` instead of re-notifying earlier listeners.
pub(crate) fn gv100_save_awaken_resume(
    gpu: u32,
    next_idx: u32,
    awaken_win: u32,
    awaken_other: u32,
) {
    if (awaken_win | awaken_other) == 0 {
        return;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        e.awaken_resume_idx.store(next_idx, Ordering::Release);
        e.awaken_resume_win.store(awaken_win, Ordering::Release);
        e.awaken_resume_other.store(awaken_other, Ordering::Release);
        e.awaken_resume_active.store(true, Ordering::Release);
        e.pending.fetch_or(1 << SLOT_DISP, Ordering::AcqRel);
        return;
    }
}

/// Re-queues unfinished GV100 supervisor, exception, exception-restart, or follow-up AWAKEN work
/// for bounded deferred retry on `gpu`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gv100_requeue_disp_work(
    gpu: u32,
    sv_mask: u8,
    exc_win: u32,
    exc_winim: u32,
    exc_other: u32,
    retry_exc_restarts: bool,
    kick_slot_disp: bool,
) {
    if sv_mask == 0
        && (exc_win | exc_winim | exc_other) == 0
        && !retry_exc_restarts
        && !kick_slot_disp
    {
        return;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        if sv_mask != 0 {
            e.sv_pending.fetch_or(u32::from(sv_mask), Ordering::AcqRel);
        }
        if exc_win != 0 {
            e.exc_win_pending.fetch_or(exc_win, Ordering::AcqRel);
        }
        if exc_winim != 0 {
            e.exc_winim_pending.fetch_or(exc_winim, Ordering::AcqRel);
        }
        if exc_other != 0 {
            e.exc_other_pending.fetch_or(exc_other, Ordering::AcqRel);
        }
        if retry_exc_restarts {
            e.restart_retry_pending.store(true, Ordering::Release);
        }
        e.pending.fetch_or(1 << SLOT_DISP, Ordering::AcqRel);
        return;
    }
}

/// Queues a GV100 display AWAKEN kernel callback (`0x78`/`0x7e`) for post-lock delivery.
pub(crate) fn gv100_queue_kcb(gpu: u32, cb: PendingKernelCb) -> bool {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if !e.pci.load(Ordering::Acquire).is_null()
            && e.disp_enabled.load(Ordering::Acquire)
            && e.gpu.load(Ordering::Acquire) == gpu
        {
            return e.queue_kcb(cb);
        }
    }
    false
}

/// Dispatches any queued GV100 display AWAKEN kernel callbacks for `gpu` outside RM locks.
pub(crate) fn gv100_dispatch_kcbs(gpu: u32) {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if !e.pci.load(Ordering::Acquire).is_null()
            && e.gpu.load(Ordering::Acquire) == gpu
            && e.has_pending_kcb()
        {
            e.dispatch_kcbs();
            return;
        }
    }
}

/// Dispatches any queued GV100 display AWAKEN kernel callbacks across all active GV100 GPUs.
pub(crate) fn gv100_dispatch_all_kcbs() {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if !e.pci.load(Ordering::Acquire).is_null() && e.has_pending_kcb() {
            e.dispatch_kcbs();
        }
    }
}

/// Cancels any queued GV100 display AWAKEN kernel callbacks matching `(client, h_event)` (or all
/// for `client` when `h_event == 0`) when an RM event object or client is destroyed. If a matching
/// callback was already dequeued and is currently executing, records its sequence number so the
/// caller's post-unlock [`gv100_wait_cancelled_kcbs`] synchronizes with completion WITHOUT
/// spinning while holding `nv_rs_rmapi_lock` or `nv_rs_rm_api_lock`.
pub(crate) fn gv100_cancel_kcb(client: u32, h_event: u32) {
    if client == 0 {
        return;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null() {
            continue;
        }
        e.lock_kcb();
        let mut idx = e.kcb_head.load(Ordering::Relaxed);
        let tail = e.kcb_tail.load(Ordering::Relaxed);
        while idx != tail {
            let entry = unsafe { &mut *e.kcb_ring[(idx as usize) % GV100_KCB_RING].get() };
            if entry.client == client && (h_event == 0 || entry.h_event == h_event) {
                entry.callback_fn = 0;
            }
            idx = idx.wrapping_add(1);
        }
        if e.kcb_exec_active.load(Ordering::Acquire)
            && e.kcb_exec_client.load(Ordering::Relaxed) == client
            && (h_event == 0 || e.kcb_exec_handle.load(Ordering::Relaxed) == h_event)
        {
            let seq = e.kcb_exec_seq.load(Ordering::Relaxed);
            e.kcb_cancel_wait_seq.store(seq, Ordering::Release);
        }
        e.unlock_kcb();
    }
}

/// Waits for any in-flight GV100 AWAKEN kernel callback whose event/client was cancelled under
/// `nv_rs_rmapi_lock`. MUST be called strictly outside `nv_rs_rmapi_lock` and `nv_rs_rm_api_lock`
/// so an in-flight callback that acquires RM locks cannot deadlock.
#[inline(never)]
pub(crate) fn gv100_wait_cancelled_kcbs() {
    let self_tid = current_kcb_thread_id();
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        let wait_seq = e.kcb_cancel_wait_seq.load(Ordering::Acquire);
        if wait_seq == 0 {
            continue;
        }
        loop {
            e.lock_kcb();
            let still_running = e.kcb_exec_active.load(Ordering::Acquire)
                && e.kcb_exec_seq.load(Ordering::Relaxed) == wait_seq;
            if !still_running {
                let _ = e.kcb_cancel_wait_seq.compare_exchange(
                    wait_seq,
                    0,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
                e.unlock_kcb();
                break;
            }
            if self_tid != 0 && e.kcb_exec_tid.load(Ordering::Relaxed) == self_tid {
                // Re-entrant RM call from inside the executing callback itself: never spin
                // waiting for our own frame to return; external destroyers still wait on `wait_seq`.
                e.unlock_kcb();
                break;
            }
            e.unlock_kcb();
            core::hint::spin_loop();
        }
    }
}

/// Atomically takes any queued GV100 DP HPD IRQ display mask for post-lock delivery.
fn gv100_take_dp_irq(gpu: u32) -> u32 {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        return e.hotplug_irq_pending.swap(0, Ordering::AcqRel);
    }
    0
}

/// Queues resolved GV100 displayId hotplug/unplug and separate DP HPD IRQ masks for post-lock
/// dispatch to `modeset_ffi`.
pub(crate) fn gv100_queue_hotplug(
    gpu: u32,
    plug_mask: u32,
    unplug_mask: u32,
    dp_irq_mask: u32,
) {
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null()
            || !e.disp_enabled.load(Ordering::Acquire)
            || e.gpu.load(Ordering::Acquire) != gpu
        {
            continue;
        }
        if plug_mask != 0 {
            e.hotplug_plug_pending.fetch_or(plug_mask, Ordering::AcqRel);
        }
        if unplug_mask != 0 {
            e.hotplug_unplug_pending
                .fetch_or(unplug_mask, Ordering::AcqRel);
        }
        if dp_irq_mask != 0 {
            e.hotplug_irq_pending
                .fetch_or(dp_irq_mask, Ordering::AcqRel);
        }
        return;
    }
}

/// Returns the hardware VBLANK counter recorded in hard IRQ for GV100 `gpu` head `head`.
pub(crate) fn gv100_vblank_count(gpu: u32, head: usize) -> u32 {
    if head >= 4 {
        return 0;
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if !e.pci.load(Ordering::Acquire).is_null()
            && e.disp_enabled.load(Ordering::Acquire)
            && e.gpu.load(Ordering::Acquire) == gpu
        {
            return e.vblank_count[head].load(Ordering::Relaxed);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    static TEST_GV100_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn gv100_awaken_resume_preserves_slot_index_and_follow_up_events() {
        let _guard = TEST_GV100_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = 0x00fa_0001u32;
        let fake_pci = 0xdead_0001usize as *mut c_void;
        let e = unsafe { &*GV100.0[MAX_GV100 - 1].get() };
        e.pci.store(fake_pci, Ordering::Release);
        e.gpu.store(gpu, Ordering::Release);
        e.disp_enabled.store(true, Ordering::Release);
        e.reset_disp_counters();

        // Simulate ring full on the 17th listener (slot index 16) while a new Window 2 AWAKEN
        // simultaneously arrives in `awaken_win_pending`.
        gv100_save_awaken_resume(gpu, 16, 0, 1);
        e.awaken_win_pending.fetch_or(1 << 2, Ordering::AcqRel);

        let w1 = gv100_take_disp_work(gpu);
        assert_eq!(w1.awaken_resume_idx, 16);
        assert_eq!(w1.awaken_other, 1);
        assert_eq!(w1.awaken_win, 0);
        assert!(w1.has_more_awaken);

        // Next pass starts at slot index 0 and picks up the newly arrived Window 2 AWAKEN.
        let w2 = gv100_take_disp_work(gpu);
        assert_eq!(w2.awaken_resume_idx, 0);
        assert_eq!(w2.awaken_win, 1 << 2);
        assert_eq!(w2.awaken_other, 0);
        assert!(!w2.has_more_awaken);

        e.clear_disp_state();
        e.pci.store(core::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn gv100_cancel_kcb_synchronizes_in_flight_callback_outside_rm_lock() {
        use std::sync::Arc;
        let _guard = TEST_GV100_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = 0x00fa_0002u32;
        let fake_pci = 0xdead_0002usize as *mut c_void;
        let e = unsafe { &*GV100.0[MAX_GV100 - 1].get() };
        e.pci.store(fake_pci, Ordering::Release);
        e.gpu.store(gpu, Ordering::Release);
        e.disp_enabled.store(true, Ordering::Release);
        e.reset_disp_counters();

        struct CbSync {
            entered: AtomicBool,
            release: AtomicBool,
            finished: AtomicBool,
            reentrant_ok: AtomicBool,
        }
        extern "C" fn test_cb(arg: *mut c_void, _data: *mut c_void, _h: u32, _d: u32, _st: u32) {
            let sync = unsafe { &*(arg as *const CbSync) };
            sync.entered.store(true, Ordering::Release);
            while !sync.release.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            // Re-entrant wait from the executing callback's own thread must NOT self-deadlock.
            gv100_wait_cancelled_kcbs();
            sync.reentrant_ok.store(true, Ordering::Release);
            sync.finished.store(true, Ordering::Release);
        }

        let sync = Arc::new(CbSync {
            entered: AtomicBool::new(false),
            release: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            reentrant_ok: AtomicBool::new(false),
        });
        let cb = PendingKernelCb {
            client: 0xc1d0_0042,
            class: 0x7e,
            h_event: 0x9001,
            data: 0,
            status: 0,
            callback_fn: test_cb as *const () as usize as u64,
            callback_arg: Arc::as_ptr(&sync) as usize as u64,
            ev_data: [0, 0],
            ev_data_words: 0,
        };
        assert!(gv100_queue_kcb(gpu, cb));

        let dispatcher = std::thread::spawn(move || {
            gv100_dispatch_kcbs(gpu);
        });
        while !sync.entered.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }

        // Cancel returns immediately (safe under RM lock) while recording the in-flight seq.
        gv100_cancel_kcb(0xc1d0_0042, 0x9001);
        assert_ne!(e.kcb_cancel_wait_seq.load(Ordering::Acquire), 0);

        // External destroyer waits post-unlock until callback finishes.
        let waiter_done = Arc::new(AtomicBool::new(false));
        let wd = Arc::clone(&waiter_done);
        let waiter = std::thread::spawn(move || {
            gv100_wait_cancelled_kcbs();
            wd.store(true, Ordering::Release);
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(!waiter_done.load(Ordering::Acquire));

        sync.release.store(true, Ordering::Release);
        dispatcher.join().unwrap();
        waiter.join().unwrap();
        assert!(sync.reentrant_ok.load(Ordering::Acquire));
        assert!(sync.finished.load(Ordering::Acquire));
        assert!(waiter_done.load(Ordering::Acquire));
        assert_eq!(e.kcb_cancel_wait_seq.load(Ordering::Acquire), 0);

        e.clear_disp_state();
        e.pci.store(core::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn gv100_retire_channel_exc_invalidates_queued_and_racing_exceptions_for_replacement_slot() {
        let _guard = TEST_GV100_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = 0x00fa_0003u32;
        let fake_pci = 0xdead_0003usize as *mut c_void;
        let e = unsafe { &*GV100.0[MAX_GV100 - 1].get() };
        e.pci.store(fake_pci, Ordering::Release);
        e.gpu.store(gpu, Ordering::Release);
        e.disp_enabled.store(true, Ordering::Release);
        e.reset_disp_counters();

        // Activate Window 0 (chn = 1): hard-IRQ latched exception for gen 1 is delivered.
        gv100_activate_channel_exc(gpu, 1);
        let pre1 = e.exc_seq.load(Ordering::Acquire);
        let m1 = e.latch_exc_mask(pre1, 0, 1);
        assert_eq!(m1, 1);
        e.exc_win_pending.fetch_or(m1, Ordering::AcqRel);
        let w1 = gv100_take_disp_work(gpu);
        assert_eq!(w1.exc_win, 1);

        // Case A: exception queued for gen 1, then slot retires AND a replacement allocation
        // activates on the same slot (gen 3) before worker consumes -> stale bit MUST be cleared.
        let pre_stale = e.exc_seq.load(Ordering::Acquire);
        let m2 = e.latch_exc_mask(pre_stale, 0, 1);
        assert_eq!(m2, 1);
        e.exc_win_pending.fetch_or(m2, Ordering::AcqRel);
        gv100_retire_channel_exc(gpu, 1);
        gv100_activate_channel_exc(gpu, 1);
        assert_eq!(gv100_take_disp_work(gpu).exc_win, 0);

        // Case B: racing hard IRQ read EVT_STAT before retirement (`pre_stale`), then slot
        // retired and reallocated to gen 3 before `latch_exc_mask` ran -> MUST be rejected.
        assert_eq!(e.latch_exc_mask(pre_stale, 0, 1), 0);

        // Case C: stale `exc_win_pending` bit whose `exc_latched_gen` still holds old gen 1
        // while `exc_chn_gen` is now gen 3 -> `filter_live_exc_mask` rejects it.
        e.exc_latched_gen[1].store(1, Ordering::Release);
        e.exc_win_pending.fetch_or(1, Ordering::AcqRel);
        assert_eq!(gv100_take_disp_work(gpu).exc_win, 0);

        // Case D: fresh exception on the replacement channel (post-retirement `pre_new`) succeeds.
        let pre_new = e.exc_seq.load(Ordering::Acquire);
        let m3 = e.latch_exc_mask(pre_new, 0, 1);
        assert_eq!(m3, 1);
        e.exc_win_pending.fetch_or(m3, Ordering::AcqRel);
        assert_eq!(gv100_take_disp_work(gpu).exc_win, 1);

        e.clear_disp_state();
        e.pci.store(core::ptr::null_mut(), Ordering::Release);
    }
}
