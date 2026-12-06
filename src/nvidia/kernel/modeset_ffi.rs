//! Kernel C-ABI FFI bridge for `nvidia-modeset` (`nv-modeset-interface.h`, 580.178.04).
//!
//! Exposes `nv_rs_modeset_*` entry points backed by `nv_rs_core::gpu::display::ModesetRegistry`,
//! synchronized via `nv_rs_rm_api_lock`/`unlock`. Prefixed `nv_rs_modeset_*` so `nvidia_rs.ko`
//! can coexist with stock `nvidia.ko` during side-by-side Dual-GPU Parity runs without
//! colliding on Linux's global `EXPORT_SYMBOL(nvidia_get_rm_ops)` namespace.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::{ptr, slice};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::display::display_channels::{
    disp_notify_publish, DispIrqEventKind, DispIrqRegistry, DisplayEngineState,
    Nvc370ChannelIdleParams, RmKernelOp, DISP_CHANNEL_GET_OFFSET, DISP_CHANNEL_PB_OFFSET,
    DISP_NOTIFY_SURFACE_OFFSET, DISP_NOTIFY_SURFACE_SIZE, MAX_DISP_CHANNEL_SLOTS,
    MAX_DISP_IRQ_CALLBACKS, NVC370_CTRL_CMD_CHANNEL_IDLE, NV_OK,
};
use nv_rs_core::gpu::display::{
    DisplayProfile, ModesetRegistry, NvGpuInfo, NvGpuPciInfo, NvModesetCallbacks, NvModesetRmOps,
    NvModesetSystemInfo, NV_MAX_GPUS, NV_MODESET_VERSION_STRING,
};

unsafe extern "C" {
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_unlock();
    fn nv_rs_rmapi_node_lock();
    fn nv_rs_rmapi_node_unlock();
    fn nv_rs_rmapi_kernel_open_gpu(gpu_id: u32) -> i32;
    fn nv_rs_rmapi_kernel_close_gpu(gpu_id: u32);
    fn nv_rs_rmapi_os_alloc_pages(
        count: u64,
        page: u64,
        contiguous: bool,
        cache: u32,
        token: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_free_pages(token: u64);
    fn nv_rs_rmapi_os_kernel_map(token: u64, size: u64) -> u32;
    fn nv_rs_rmapi_os_kernel_address(token: u64) -> u64;
    fn nv_rs_rmapi_os_page_dma(gpu_id: u32, token: u64, page_index: u64, dma_out: *mut u64) -> u32;
    fn nv_rs_disp_emu() -> bool;
    fn nv_rs_rmapi_engine_events(gpu: u32, mask: u32) -> i32;
    fn nv_rs_pci_read32_irq(pci: *mut core::ffi::c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut core::ffi::c_void, offset: u64, value: u32) -> i32;
}

/// `disp_emu` module parameter (host only): keep the emulated display path
/// authoritative while GSP-RM is up. The guest edu build has no GSP routing, so
/// the emulation is always its display path (matching pre-gate behavior).
#[inline(always)]
fn display_emu_authoritative() -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        unsafe { nv_rs_disp_emu() }
    }
    #[cfg(nv_rs_edu_guest)]
    {
        true
    }
}

/// Registered `NVOS61` (`0x3d` `Nv04AddVblankCallbackKernel`) callback entry for stock `nvidia-modeset.ko`.
#[derive(Clone, Copy, Default)]
struct Nvos61VblankCb {
    active: bool,
    h_client: u32,
    h_vblank: u32,
    gpu_id: u32,
    head: u32,
    p_proc: usize,
    p_parm1: usize,
    p_parm2: usize,
}

const MAX_NVOS61_VBLANK_CBS: usize = 16;

/// Compact dispatch record for `NVOS61` vblank callbacks (24 bytes each, keeping
/// `[VblankDispatchItem; MAX_NVOS61_VBLANK_CBS]` at 384 bytes on the kernel stack).
#[derive(Clone, Copy, Default)]
struct VblankDispatchItem {
    p_proc: usize,
    p_parm1: usize,
    p_parm2: usize,
}

/// Compact dispatch record for registered `DISP_IRQS` slot callbacks.
#[derive(Clone, Copy, Default)]
struct IrqDispatchItem {
    slot: u8,
    callback_fn: usize,
    user_data: usize,
}

/// Per-slot in-flight callback counters for `DISP_IRQS`.
/// Incremented under `nv_rs_rm_api_lock` when `nv_rs_modeset_dispatch_irq` collects a slot
/// and decremented (`Release`) after its callback returns, so `nv_rs_modeset_unregister_irq_callback`
/// can wait (`Acquire`) outside `nv_rs_rm_api_lock` for any in-flight invocation to finish.
static IRQ_SLOT_INFLIGHT: [AtomicU32; MAX_DISP_IRQ_CALLBACKS] =
    [const { AtomicU32::new(0) }; MAX_DISP_IRQ_CALLBACKS];

/// Per-slot in-flight callback counters for `NVOS61_VBLANK_CBS`.
/// Incremented under `nv_rs_rm_api_lock` when `nv_rs_modeset_dispatch_irq` collects an entry
/// and decremented (`Release`) after its callback returns, so `NVOS61` removal can release
/// `nv_rs_rm_api_lock` and wait (`Acquire`) before returning `NV_OK` or allowing slot reuse.
static NVOS61_VBLANK_INFLIGHT: [AtomicU32; MAX_NVOS61_VBLANK_CBS] =
    [const { AtomicU32::new(0) }; MAX_NVOS61_VBLANK_CBS];

#[inline(always)]
fn arch_family_from_boot0(boot0: u32) -> nv_rs_core::gpu::chip_arch::ArchFamily {
    use nv_rs_core::gpu::chip_arch::ArchFamily;
    match (boot0 >> 20) & 0x1ff {
        0x110..=0x11f => ArchFamily::Maxwell1,
        0x120..=0x12f => ArchFamily::Maxwell2,
        0x130..=0x13f => ArchFamily::Pascal,
        0x140..=0x14f => ArchFamily::Volta,
        0x160..=0x16f => ArchFamily::Turing,
        0x170..=0x17f => ArchFamily::Ampere,
        0x180..=0x18f => ArchFamily::Hopper,
        0x190..=0x19f => ArchFamily::Ada,
        0x1a0..=0x1af => ArchFamily::Blackwell1,
        0x1b0..=0x1bf => ArchFamily::Blackwell2,
        0x1c0..=0x1cf => ArchFamily::Rubin,
        _ => ArchFamily::Volta,
    }
}

static mut MODESET_REG: ModesetRegistry = ModesetRegistry::new();
static mut DISP_IRQS: DispIrqRegistry = DispIrqRegistry::new();
static mut NVOS61_VBLANK_CBS: [Nvos61VblankCb; MAX_NVOS61_VBLANK_CBS] = [Nvos61VblankCb {
    active: false,
    h_client: 0,
    h_vblank: 0,
    gpu_id: 0,
    head: 0,
    p_proc: 0,
    p_parm1: 0,
    p_parm2: 0,
}; MAX_NVOS61_VBLANK_CBS];
static mut DISP_ENGINE: DisplayEngineState = DisplayEngineState::new_headless();
static mut MODESET_VERSION_CSTR: [u8; 64] = [0; 64];
/// GPU id of the last successful `open_gpu`, used to DMA-map display channel
/// backing. The display engine itself holds one GPU's state.
static mut DISP_GPU_ID: u32 = 0;

/// Configures the live `DisplayEngineState` when a GPU's `NV_FUSE_STATUS_OPT_DISPLAY`
/// (`0x21c04`, REA `_nv030372rm`) reports display hardware is NOT fused off (`bit 0 == 0`).
///
/// # Safety
/// Must be called while `nv_rs_rm_api_lock` is already held (identical to `register_live_gpu`).
#[inline(never)]
pub(crate) unsafe fn configure_live_display(boot0: u32, opt_display_fuse: u32) {
    unsafe {
        if (opt_display_fuse & 1) != 0 {
            return;
        }
        let family = arch_family_from_boot0(boot0);
        // Standard 4-head NVDisplay configuration (Titan V / Quadro GV100 / Turing-Blackwell desktop).
        // DIAG: a 1080p60 EDID is supplied until 0x730245 forwards to GSP-RM
        // (edid-plan.md); without any EDID NVKMS creates no modes or CRTCs.
        disp_mut().configure_display(family, 4, 0xff, 0x0f, &DIAG_EDID);
    }
}

/// DIAG: real LG TV SSCR2 EDID (2020, 3840x2160@60, CTA-861) used until
/// `0x730245` forwards to GSP-RM for this unit's own EDID.
static DIAG_EDID: [u8; 256] = [
    0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x1e, 0x6d, 0x01, 0x00, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x1e, 0x01, 0x03, 0x80, 0xa0, 0x5a, 0x78, 0x0a, 0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26,
    0x0f, 0x50, 0x54, 0xa1, 0x08, 0x00, 0x31, 0x40, 0x45, 0x40, 0x61, 0x40, 0x71, 0x40, 0x81, 0x80,
    0xd1, 0xc0, 0x01, 0x01, 0x01, 0x01, 0x08, 0xe8, 0x00, 0x30, 0xf2, 0x70, 0x5a, 0x80, 0xb0, 0x58,
    0x8a, 0x00, 0x40, 0x84, 0x63, 0x00, 0x00, 0x1e, 0x56, 0x5e, 0x00, 0xa0, 0xa0, 0xa0, 0x29, 0x50,
    0x30, 0x20, 0x35, 0x00, 0x40, 0x84, 0x63, 0x00, 0x00, 0x1e, 0x00, 0x00, 0x00, 0xfd, 0x00, 0x18,
    0x78, 0x1e, 0x87, 0x3c, 0x00, 0x0a, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x00, 0x00, 0x00, 0xfc,
    0x00, 0x4c, 0x47, 0x20, 0x54, 0x56, 0x20, 0x53, 0x53, 0x43, 0x52, 0x32, 0x0a, 0x20, 0x01, 0x49,
    0x02, 0x03, 0x49, 0xf1, 0x5a, 0x61, 0x60, 0x10, 0x1f, 0x66, 0x65, 0x04, 0x13, 0x05, 0x14, 0x03,
    0x02, 0x12, 0x20, 0x21, 0x22, 0x15, 0x01, 0x5d, 0x5e, 0x5f, 0x62, 0x63, 0x64, 0x3f, 0x40, 0x23,
    0x09, 0x57, 0x07, 0x6e, 0x03, 0x0c, 0x00, 0x10, 0x00, 0xb8, 0x3c, 0x24, 0x00, 0x80, 0x01, 0x02,
    0x03, 0x04, 0x68, 0xd8, 0x5d, 0xc4, 0x01, 0x78, 0x80, 0x03, 0x02, 0xe2, 0x00, 0xcf, 0xe3, 0x05,
    0xc0, 0x00, 0xe3, 0x06, 0x0d, 0x01, 0xe2, 0x0f, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x9e,
];

struct LockGuard;

impl LockGuard {
    #[inline(always)]
    unsafe fn acquire() -> Self {
        unsafe {
            nv_rs_rm_api_lock();
            Self
        }
    }
}

impl Drop for LockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { nv_rs_rm_api_unlock() };
    }
}

/// RAII guard for `nv_rs_rmapi_lock` (`kernel-open/nvidia/rmapi_node.c`).
///
/// Strict lock order: `nv_rs_rm_api_lock` (`LockGuard`) -> `nv_rs_rmapi_lock`
/// (`RmapiNodeLockGuard`), NEVER reverse. Never call `nv_rs_modeset_dispatch_irq`
/// or external callbacks while holding `RmapiNodeLockGuard`.
pub(crate) struct RmapiNodeLockGuard;

impl RmapiNodeLockGuard {
    #[inline(always)]
    pub(crate) unsafe fn acquire() -> Self {
        unsafe {
            nv_rs_rmapi_node_lock();
            Self
        }
    }
}

impl Drop for RmapiNodeLockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { nv_rs_rmapi_node_unlock() };
    }
}

#[inline(always)]
unsafe fn reg_mut() -> &'static mut ModesetRegistry {
    unsafe { &mut *ptr::addr_of_mut!(MODESET_REG) }
}

#[inline(always)]
unsafe fn irqs_mut() -> &'static mut DispIrqRegistry {
    unsafe { &mut *ptr::addr_of_mut!(DISP_IRQS) }
}

#[inline(always)]
unsafe fn vblank_cbs_mut() -> &'static mut [Nvos61VblankCb; MAX_NVOS61_VBLANK_CBS] {
    unsafe { &mut *ptr::addr_of_mut!(NVOS61_VBLANK_CBS) }
}

unsafe fn any_vblank_listener(gpu_id: u32, head: u32) -> bool {
    unsafe {
        if irqs_mut().has_active(DispIrqEventKind::Vblank, gpu_id, head) {
            return true;
        }
        for cb in vblank_cbs_mut().iter() {
            if cb.active && cb.gpu_id == gpu_id && cb.head == head {
                return true;
            }
        }
        false
    }
}

/// Handles `NVOS61_PARAMETERS` (`op = 0x3d`, `Nv04AddVblankCallbackKernel`, verified at `0x134ee0`).
///
/// Layout at `nvos61` (`ops_cmd + 8`):
/// `+0x00 hClient`, `+0x04 hDevice`, `+0x08 hVblank`, `+0x10 pProc`, `+0x18 LogicalHead`,
/// `+0x20 pParm1`, `+0x28 pParm2`, `+0x30 bAdd`, `+0x34 status`.
/// Takes ownership of `LockGuard` so the removal path can release `nv_rs_rm_api_lock` and wait
/// for any in-flight vblank callback on the removed slot before returning `NV_OK`.
#[inline(never)]
unsafe fn handle_nvos61_vblank_cb(nvos61: *mut u8, guard: LockGuard) {
    unsafe {
        let h_client = ptr::read_unaligned(nvos61.add(0x00) as *const u32);
        let h_device = ptr::read_unaligned(nvos61.add(0x04) as *const u32);
        let h_vblank = ptr::read_unaligned(nvos61.add(0x08) as *const u32);
        let p_proc = ptr::read_unaligned(nvos61.add(0x10) as *const u64) as usize;
        let head = ptr::read_unaligned(nvos61.add(0x18) as *const u32);
        let p_parm1 = ptr::read_unaligned(nvos61.add(0x20) as *const u64) as usize;
        let p_parm2 = ptr::read_unaligned(nvos61.add(0x28) as *const u64) as usize;
        let b_add = ptr::read_unaligned(nvos61.add(0x30) as *const u32);
        let status_ptr = nvos61.add(0x34) as *mut u32;

        let gpu_id_opt = {
            let _node_guard = RmapiNodeLockGuard::acquire();
            crate::rmapi_node::query_object_gpu_id(h_client, h_device)
        };

        if b_add != 0 {
            let Some(gpu_id) = gpu_id_opt else {
                ptr::write_unaligned(
                    status_ptr,
                    nv_rs_core::rmapi::status::INVALID_OBJECT_PARENT.0,
                );
                return;
            };
            if p_proc == 0 || head >= 8 {
                ptr::write_unaligned(status_ptr, 0x1f); // NV_ERR_INVALID_ARGUMENT
                return;
            }
            let cbs = vblank_cbs_mut();
            let mut slot = None;
            for (i, cb) in cbs.iter().enumerate() {
                if !cb.active && NVOS61_VBLANK_INFLIGHT[i].load(Ordering::Acquire) == 0 {
                    slot = Some(i);
                    break;
                }
            }
            let Some(idx) = slot else {
                ptr::write_unaligned(status_ptr, 0x26); // NV_ERR_INSUFFICIENT_RESOURCES
                return;
            };
            cbs[idx] = Nvos61VblankCb {
                active: true,
                h_client,
                h_vblank,
                gpu_id,
                head,
                p_proc,
                p_parm1,
                p_parm2,
            };
            #[cfg(not(nv_rs_edu_guest))]
            {
                let _node_guard = RmapiNodeLockGuard::acquire();
                if let Some(g) = crate::ga10x::get(gpu_id) {
                    crate::ga10x_events::set_vblank_intr(g, head, true);
                    crate::ga10x_events::arm(g);
                }
            }
            ptr::write_unaligned(status_ptr, NV_OK);
        } else {
            let cbs = vblank_cbs_mut();
            let mut removed: Option<(usize, u32, u32)> = None;
            for (i, cb) in cbs.iter_mut().enumerate() {
                if cb.active && cb.h_client == h_client && cb.h_vblank == h_vblank {
                    removed = Some((i, cb.gpu_id, cb.head));
                    cb.active = false;
                    cb.p_proc = 0;
                    break;
                }
            }
            #[cfg(not(nv_rs_edu_guest))]
            if let Some((_, rem_gpu, rem_head)) = removed {
                if !any_vblank_listener(rem_gpu, rem_head) {
                    let _node_guard = RmapiNodeLockGuard::acquire();
                    if let Some(g) = crate::ga10x::get(rem_gpu) {
                        crate::ga10x_events::set_vblank_intr(g, rem_head, false);
                    }
                }
            }
            drop(guard);
            if let Some((idx, _, _)) = removed {
                let inflight = &NVOS61_VBLANK_INFLIGHT[idx];
                while inflight.load(Ordering::Acquire) != 0 {
                    core::hint::spin_loop();
                }
            }
            ptr::write_unaligned(status_ptr, NV_OK);
        }
    }
}

#[inline(always)]
unsafe fn disp_mut() -> &'static mut DisplayEngineState {
    unsafe { &mut *ptr::addr_of_mut!(DISP_ENGINE) }
}

/// Services the emulated display engine: for every display channel with a
/// CPU-mapped page, read the PUT the CPU wrote at `page+0x00` and publish the
/// engine's completion (GET = PUT) at `page+0x04`.
///
/// This is the engine's own completion path. Real NvDisplay fetches the push
/// buffer and writes its GET back into the channel object page; that word is
/// exactly what `_nv002887kms+0x60` (`0x42dc0`) polls for buffer space and what
/// `_nv002891kms+0x52` / the `NVC370_CTRL_CMD_*` idle query compares against
/// `chan+0xf4`. The push-buffer geometry (`0xfd0` usable bytes, end pointer at
/// `base+0xff8`, PUT/GET at page `+0x00`/`+0x04`) is REA-derived in
/// [`nv_rs_core::gpu::display::display_channels`].
///
/// The emulated engine executes synchronously with respect to this call, so the
/// published GET is the PUT it observed and the channel is idle afterwards,
/// matching an engine that has finished the batch it was handed.
///
/// # Safety
/// Must be called with `nv_rs_rm_api_lock` held (the lock that guards every
/// other `DISP_ENGINE` access) and only while each `mem_kva` is still owned by
/// its channel slot.
#[inline(never)]
unsafe fn disp_engine_service() -> bool {
    unsafe {
        let family = disp_mut().family;
        let mut completed = false;
        let mut i = 0usize;
        while i < MAX_DISP_CHANNEL_SLOTS {
            let client = disp_mut().backed_channel_client_at(i);
            let Some(h_object) = disp_mut().backed_channel_handle_at(i) else {
                i += 1;
                continue;
            };
            i += 1;
            let Some(slot) = disp_mut().channel_object_for(client, h_object) else {
                continue;
            };
            let put = ptr::read_volatile(slot.mem_kva as *const u32);
            if put >= nv_rs_core::gpu::display::display_channels::DISP_CHANNEL_PB_SIZE {
                continue;
            }
            // Record the CPU kick before completing it: while a push is
            // outstanding, a completion only advances GET and must not move
            // the pending PUT. Capture the generation with the sample so a
            // retained page value from an earlier lap cannot complete a new
            // kick at the same offset.
            let _ = disp_mut().channel_put_for(client, h_object, put);
            let Some(seq) = disp_mut().kick_generation_for(client, h_object) else {
                continue;
            };
            let Some(get) =
                disp_mut().engine_progress_sampled_for(client, h_object, put, seq)
            else {
                continue;
            };
            let get_ptr = (slot.mem_kva + u64::from(DISP_CHANNEL_GET_OFFSET)) as *mut u32;
            let old_get = ptr::read_volatile(get_ptr);
            if put != old_get {
                completed = true;
                method_log_record(client, h_object, slot.mem_kva, old_get, put);
                let channel_slot = i.saturating_sub(1) as u32;
                let Some((mask, _)) = notify_slot(family, channel_slot) else {
                    // This slot has no defined notification word; do not hand
                    // NVKMS a callback it cannot match.
                    if old_get != get {
                        ptr::write_volatile(get_ptr, get);
                    }
                    continue;
                };
                if slot.mem_size >= DISP_NOTIFY_SURFACE_OFFSET + DISP_NOTIFY_SURFACE_SIZE {
                    let surface = slice::from_raw_parts_mut(
                        (slot.mem_kva + u64::from(DISP_NOTIFY_SURFACE_OFFSET)) as *mut u32,
                        (DISP_NOTIFY_SURFACE_SIZE / 4) as usize,
                    );
                    // Publish only the slot this pass consumed.
                    disp_notify_publish(surface, family, mask);
                }
                // The kernel notifier object is a different mapping from the
                // channel page; publish the same consumed slot into the
                // surfaces of the client that owns the channel.
                let maps = &*ptr::addr_of!(KERNEL_MAPS);
                let map = maps.first_notifier(client);
                if let Some(map) = map {
                    let surface = slice::from_raw_parts_mut(
                        map.va as *mut u32,
                        (nv_rs_core::gpu::display_maps::NOTIFY_SURFACE_BYTES / 4) as usize,
                    );
                    disp_notify_publish(surface, family, mask);
                }
                // One completion edge per consumed push; retries use the
                // generation and the exact mapping identity.
                note_pending_completion(
                    client,
                    h_object,
                    seq,
                    slot.alloc_seq,
                    map.map_or(0, |m| m.owner),
                    map.map_or(0, |m| m.memory),
                    map.map_or(0, |m| m.va),
                    map.map_or(0, |m| m.generation),
                    slot.gpu,
                );
            }
            if old_get != get {
                ptr::write_volatile(get_ptr, get);
            }
        }
        completed
    }
}
/// Posts one display-completion notification per registered `0x7e` event into
/// the GPU's kernel-callback ring. The real RM calls these from its notifier
/// interrupt (`osEventNotificationWithInfo`, 0x10d130); the emulated engine has
/// no such IRQ, so the tick posts after a channel completes and the existing
/// REA-verified `dispatch_kernel_cbs` makes the call.
///
/// The event buffer is `NVOS01_EVENT_DATA` (2 words). `_nv000116kms`
/// (modeset `.text+0x624e0`) reads word0 and hands it to the per-channel
/// completion scan (`_nv000704kms` via `_nv002686kms`), which treats it as a
/// host VA inside one of the channel's armed windows (`va - chan+0x40`
/// arithmetic). A value of 0 matches no window (every VA is above 0), so the
/// sweep returns with no completion and `_nv002687kms` ACKs via control
/// `0x20802802` — harmless, and it proves the whole callback path runs. The
/// real armed semaphore VA comes from `METHOD_LOG` observation of the
/// completed method stream (next round).
///
/// # Safety
/// Takes `nv_rs_rm_api_lock` only for the snapshot; callbacks execute via the
/// ring drain outside every RM lock (`dispatch_kernel_cbs` contract).
#[inline(never)]
unsafe fn post_display_completion_events() {
    unsafe {
        let mut dispatch_ids = [0u32; 8];
        let mut dispatch_ptrs: [*mut crate::ga10x::Ga10xGpu; 8] = [ptr::null_mut(); 8];
        let mut dispatch_gpu_count = 0usize;
        let mut blocked_ids = [0u32; 8];
        let mut blocked_count = 0usize;
        {
            let _guard = LockGuard::acquire();
            // GPU removal takes `nv_rs_rmapi_lock` (node lock), not the rm_api
            // lock. Hold both across lookup, enqueue and pin so teardown
            // cannot free the GPU between `get` and `pin_dispatch`.
            let _node_guard = RmapiNodeLockGuard::acquire();
            let base = ptr::addr_of_mut!(DISP_EVENT_CBS) as *mut DispEventCb;
            let mut i = 0usize;
            while i < PENDING_COMPLETIONS_LEN {
                if !PENDING_ACTIVE[i] {
                    i += 1;
                    continue;
                }
                let client = PENDING_CLIENT[i];
                let handle = PENDING_HANDLE[i];
                let seq = PENDING_SEQ[i];
                let alloc_seq = PENDING_ALLOC[i];
                let mut owner = PENDING_OWNER[i];
                let mut memory = PENDING_MEMORY[i];
                let mut va = PENDING_VA[i];
                let mut map_gen = PENDING_MAP_GEN[i];
                let event_gen = PENDING_EVENT_GEN[i];
                let gpu = PENDING_GPU[i];
                // A full ring on one GPU must not postpone other GPUs. Leave
                // this edge pending and skip the rest of this GPU's entries.
                let mut gpu_blocked = false;
                let mut b = 0usize;
                while b < blocked_count {
                    if blocked_ids[b] == gpu {
                        gpu_blocked = true;
                        break;
                    }
                    b += 1;
                }
                if gpu_blocked {
                    i += 1;
                    continue;
                }
                let Some(g) = crate::ga10x::get(gpu) else {
                    PENDING_ACTIVE[i] = false;
                    continue;
                };
                let mut seen_gpu = false;
                let mut pg = 0usize;
                while pg < dispatch_gpu_count {
                    if dispatch_ids[pg] == gpu {
                        seen_gpu = true;
                        break;
                    }
                    pg += 1;
                }
                if !seen_gpu && dispatch_gpu_count < dispatch_ids.len() {
                    // Pin before dropping the RM lock: teardown sets ENDING
                    // and waits for the pin before freeing this GPU. Pin even
                    // if this pass cannot admit the edge, so an already-full
                    // ring is drained below and the next tick can retry.
                    if g.ev.pin_dispatch() {
                        dispatch_ids[dispatch_gpu_count] = gpu;
                        dispatch_ptrs[dispatch_gpu_count] =
                            g as *mut crate::ga10x::Ga10xGpu;
                        dispatch_gpu_count += 1;
                    }
                }
                // Match the event registration that owned this completion.
                // A replacement registration on the same channel has a new
                // generation and must not receive the older push.
                let mut matched = None;
                let mut j = 0usize;
                while j < DISP_EVENT_CBS_LEN {
                    let cb = ptr::read(base.add(j));
                    if cb.active
                        && !cb.fired
                        && cb.client == client
                        && cb.source == handle
                        && event_gen != NO_EVENT_REGISTRATION
                        && cb.generation == event_gen
                    {
                        matched = Some((j, cb));
                        break;
                    }
                    j += 1;
                }
                let Some((slot, cb)) = matched else {
                    PENDING_ACTIVE[i] = false;
                    continue;
                };
                let Some(chan) = disp_mut().channel_object_for(client, handle) else {
                    PENDING_ACTIVE[i] = false;
                    continue;
                };
                if chan.alloc_seq != alloc_seq {
                    // The handle was recycled for a new channel lifetime.
                    PENDING_ACTIVE[i] = false;
                    continue;
                }
                let mut slot_index = None;
                let mut si = 0usize;
                while si < nv_rs_core::gpu::display::display_channels::MAX_DISP_CHANNEL_SLOTS {
                    if disp_mut().backed_channel_client_at(si) == client
                        && disp_mut().backed_channel_handle_at(si) == Some(handle)
                    {
                        slot_index = Some(si);
                        break;
                    }
                    si += 1;
                }
                let Some(si) = slot_index else {
                    PENDING_ACTIVE[i] = false;
                    continue;
                };
                let family = disp_mut().family;
                let Some((mask, offset)) = notify_slot(family, si as u32) else {
                    PENDING_ACTIVE[i] = false;
                    continue;
                };
                if disp_mut().kick_generation_for(client, handle) != Some(seq) {
                    // The channel advanced since this edge was consumed. Do
                    // not republish DONE for the newer push.
                    PENDING_ACTIVE[i] = false;
                    continue;
                }
                if va == 0 {
                    let Some(live) = (&*ptr::addr_of!(KERNEL_MAPS)).first_notifier(client) else {
                        // No live notifier surface yet: keep this edge for a
                        // later tick, but do not block other clients behind it.
                        i += 1;
                        continue;
                    };
                    let surface = slice::from_raw_parts_mut(
                        live.va as *mut u32,
                        (nv_rs_core::gpu::display_maps::NOTIFY_SURFACE_BYTES / 4) as usize,
                    );
                    disp_notify_publish(surface, family, mask);
                    owner = live.owner;
                    memory = live.memory;
                    va = live.va;
                    map_gen = live.generation;
                    PENDING_OWNER[i] = owner;
                    PENDING_MEMORY[i] = memory;
                    PENDING_VA[i] = va;
                    PENDING_MAP_GEN[i] = map_gen;
                } else if !(&*ptr::addr_of!(KERNEL_MAPS)).is_notifier_generation(
                    owner, client, memory, va, map_gen,
                ) {
                    // The cached surface mapping was retired or replaced.
                    PENDING_ACTIVE[i] = false;
                    continue;
                }
                let armed = va + offset;
                ptr::write_volatile(ptr::addr_of_mut!((*base.add(slot)).armed_va), armed);
                let pending = crate::ga10x_events::PendingKernelCb {
                    client,
                    class: nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK_EX,
                    h_event: cb.handle,
                    data: 0,
                    status: NV_OK,
                    callback_fn: cb.func,
                    callback_arg: cb.arg,
                    ev_data: [armed as u32, (armed >> 32) as u32],
                    ev_data_words: 2,
                    slot: slot as u32,
                    generation: cb.generation,
                };
                let was_busy = DISP_EVENT_BUSY[slot].swap(true, Ordering::AcqRel);
                if !g.ev.queue_kernel_cb(pending) {
                    // Shared ring is full: keep the edge pending, skip this
                    // GPU for the rest of the pass, and keep scanning others.
                    // The GPU is already pinned, so the drain below makes room
                    // for the next tick instead of retrying against a ring no
                    // dispatcher owns.
                    DISP_EVENT_BUSY[slot].store(was_busy, Ordering::Release);
                    if blocked_count < blocked_ids.len() {
                        blocked_ids[blocked_count] = gpu;
                        blocked_count += 1;
                    }
                    i += 1;
                    continue;
                }
                ptr::write_volatile(ptr::addr_of_mut!((*base.add(slot)).fired), true);
                ptr::write_volatile(
                    ptr::addr_of_mut!(EVENT_POSTS),
                    ptr::read_volatile(ptr::addr_of!(EVENT_POSTS)).wrapping_add(1),
                );
                PENDING_ACTIVE[i] = false;
            }
        }
        if dispatch_gpu_count > 0 {
            let mut pg = 0usize;
            while pg < dispatch_gpu_count {
                let g = dispatch_ptrs[pg];
                if !g.is_null() {
                    (*g).ev.dispatch_kernel_cbs();
                    (*g).ev.unpin_dispatch();
                }
                pg += 1;
            }
        }
    }
}

/// Observation ring for completed method streams: the consumed bytes of a
/// channel's push buffer at the moment GET catches up (method words, from the
/// old GET). Read after a flip test to identify the semaphore/notification
/// methods NVKMS pushed, i.e. the host VA the completion event must carry.
#[repr(C)]
#[derive(Clone, Copy)]
struct MethodRec {
    seq: u64,
    client: u32,
    chan: u32,
    from_get: u32,
    to_put: u32,
    /// First 16 words of the channel page (`page+0x00..0x40`): PUT, GET, then
    /// the push-buffer head. Captured verbatim so the next run can tell a wrong
    /// read offset from an empty/misplaced buffer without a rebuild.
    head: [u32; 16],
    words: [u32; 8],
}

const METHOD_LOG_LEN: usize = 16;
static mut METHOD_LOG: [MethodRec; METHOD_LOG_LEN] = [MethodRec {
    seq: 0,
    client: 0,
    chan: 0,
    from_get: 0,
    to_put: 0,
    head: [0; 16],
    words: [0; 8],
}; METHOD_LOG_LEN];
static mut METHOD_SEQ: u64 = 0;
static mut EVENT_POSTS: u64 = 0;
/// Hybrid-bind diagnostics: channels bound on the real front end + last status.
static mut DISP_BINDS: u64 = 0;
static mut DISP_BIND_ST: u32 = 0;
/// gsp-native msgq pump counter (diagnostic).
static mut MSGQ_PUMPS: u64 = 0;

/// Records the first 8 words of the consumed region `[old_get, put)` of a
/// channel push buffer. The method area starts at `mem_kva + 0x08` (page+0 is
/// PUT, page+4 GET).
///
/// # Safety
/// `base` must be the live CPU base of a channel with at least `put` bytes of
/// method area; called under `nv_rs_rm_api_lock` from `disp_engine_service`.
unsafe fn method_log_record(client: u32, chan: u32, base: u64, old_get: u32, put: u32) {
    unsafe {
        METHOD_SEQ = METHOD_SEQ.wrapping_add(1);
        let seq = METHOD_SEQ;
        let slot = &mut *((ptr::addr_of_mut!(METHOD_LOG) as *mut MethodRec)
            .add((seq as usize) % METHOD_LOG_LEN));
        slot.seq = seq;
        slot.client = client;
        slot.chan = chan;
        slot.from_get = old_get;
        slot.to_put = put;
        let mut h = 0usize;
        while h < 16 {
            slot.head[h] = ptr::read_volatile((base + (h as u64) * 4) as *const u32);
            h += 1;
        }
        // Push-buffer method area: `DISP_CHANNEL_PB_OFFSET` (page +0x08 is the
        // first method word; +0x00 PUT, +0x04 GET).
        let mut src = (base + u64::from(DISP_CHANNEL_PB_OFFSET) + u64::from(old_get)) as *const u32;
        let room = u64::from(put.wrapping_sub(old_get));
        let mut j = 0usize;
        while j < 8 {
            if ((j as u64) * 4) >= room {
                slot.words[j] = 0;
            } else {
                slot.words[j] = ptr::read_volatile(src);
            }
            src = src.add(1);
            j += 1;
        }
    }
}

/// Diagnostic: total completion posts and method records.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_diag_events(posts: *mut u64, seq: *mut u64) {
    unsafe {
        if !posts.is_null() {
            *posts = ptr::read_volatile(ptr::addr_of!(EVENT_POSTS))
                | (ptr::read_volatile(ptr::addr_of!(DISP_BINDS)) << 32);
        }
        if !seq.is_null() {
            *seq = ptr::read_volatile(ptr::addr_of!(METHOD_SEQ))
                | ((ptr::read_volatile(ptr::addr_of!(DISP_BIND_ST)) as u64) << 32);
        }
    }
}

/// Diagnostic: read a BAR0 register (`off`) of the display GPU through the
/// IRQ-context PCI accessor. Returns 0 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_peek_bar0(off: u32, value: *mut u32) -> u32 {
    unsafe {
        if value.is_null() {
            return 1;
        }
        // Hold the node lock so the GPU/PCI object cannot be freed between the
        // lookup and the register read.
        let _node_guard = RmapiNodeLockGuard::acquire();
        let gpu_id = ptr::read_volatile(ptr::addr_of!(DISP_GPU_ID));
        let Some(g) = crate::ga10x::get(gpu_id) else {
            return 2;
        };
        let mut v = 0u32;
        let rc = nv_rs_pci_read32_irq(g.pci, u64::from(off), &mut v);
        *value = v;
        if rc < 0 { u32::from_ne_bytes(rc.to_le_bytes()) } else { 0 }
    }
}

/// Diagnostic: write a BAR0 register (`off`) of the display GPU. Returns 0 ok.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_poke_bar0(off: u32, value: u32) -> u32 {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        let gpu_id = ptr::read_volatile(ptr::addr_of!(DISP_GPU_ID));
        let Some(g) = crate::ga10x::get(gpu_id) else {
            return 2;
        };
        let rc = nv_rs_pci_write32_irq(g.pci, u64::from(off), value);
        if rc < 0 { u32::from_ne_bytes(rc.to_le_bytes()) } else { 0 }
    }
}

/// Diagnostic: copy method-log entry `slot` into `out` (30 u32 words:
/// seq_lo, seq_hi, client, chan, from_get, to_put, then 16 raw page words
/// (`page+0x00..0x40`), then 8 method words from the consumed window).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_diag_method(slot: u32, out: *mut u32) -> u32 {
    unsafe {
        if out.is_null() {
            return 1;
        }
        let base = ptr::addr_of!(METHOD_LOG) as *const u32;
        let rec =
            base.add((slot as usize % METHOD_LOG_LEN) * (core::mem::size_of::<MethodRec>() / 4));
        let mut i = 0usize;
        while i < core::mem::size_of::<MethodRec>() / 4 {
            ptr::write_volatile(out.add(i), ptr::read_volatile(rec.add(i)));
            i += 1;
        }
        0
    }
}

/// Diagnostic: copy 32 words from an active channel slot's backing page at
/// byte `off`. Lets a single dump locate the push buffer inside the 0x10000
/// slot mapping without another blind guess about +0x08.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_diag_page(slot_idx: u32, off: u32, out: *mut u32) -> u32 {
    unsafe {
        if out.is_null() {
            return 1;
        }
        // Serialize with the channel FREE path (which holds the RM API lock)
        // and bound the read by the slot's recorded backing size.
        let _guard = LockGuard::acquire();
        let Some((kva, size)) = disp_mut().diag_channel_backing(slot_idx as usize) else {
            return 2;
        };
        if off % 4 != 0 || u64::from(off) + 128 > u64::from(size) {
            return 3;
        }
        let mut i = 0usize;
        while i < 32 {
            ptr::write_volatile(
                out.add(i),
                ptr::read_volatile((kva + u64::from(off) + (i as u64) * 4) as *const u32),
            );
            i += 1;
        }
        0
    }
}

/// Kernel-mapped buffers the RM handed out during the modeset session. NVKMS allocates the
/// display notification surface as a 0x4200-byte buffer, duplicates it per subdevice and
/// maps it with `MAP_MEMORY`; the emulated engine must post completion words into it.
/// Production capacity of the kernel-mapping registry.
pub(crate) const KERNEL_MAP_SLOTS: usize = 128;
/// Kernel mappings of RM memory objects, keyed by object identity (owner, client,
/// handle, VA). A mapping is only a publish candidate when the RM memory object itself
/// is a notification-surface-sized allocation and the mapping covers it — the
/// caller-supplied mapping length never decides that on its own.
static mut KERNEL_MAPS: nv_rs_core::gpu::display_maps::KernelMaps<KERNEL_MAP_SLOTS> =
    nv_rs_core::gpu::display_maps::KernelMaps::new();

/// Records a kernel mapping returned by `NVOS33 MAP_MEMORY` so the engine tick can post
/// display-engine completions into it (see [`KERNEL_MAPS`]).
///
/// `object_len` is the RM memory object's own allocation size (`Memory::Length`), looked
/// up from the node by the caller; `map_len` is what the caller asked to map.
pub(crate) unsafe fn note_kernel_mapping(
    owner: u64,
    client: u32,
    gpu: u32,
    h_memory: u32,
    va: u64,
    map_len: u64,
    object_len: u64,
    notifier: bool,
) {
    if !notifier {
        // The registry exists for completion publication; ordinary kernel
        // mappings must not consume its slots.
        return;
    }
    unsafe {
        let maps = &mut *ptr::addr_of_mut!(KERNEL_MAPS);
        let _ = maps.register(owner, client, gpu, h_memory, va, map_len, object_len, notifier);
    }
}

/// Drops the tracking entries for one object `(owner, client, h_memory)` once the client
/// unmaps or frees it, so the engine tick can never write into an address that is no
/// longer mapped. Equal handle values in other clients are untouched.
/// Drops every kernel mapping created through a file owner when that client
/// session is torn down.
pub(crate) unsafe fn forget_owner_kernel_mappings(owner: u64) {
    unsafe {
        let maps = &mut *ptr::addr_of_mut!(KERNEL_MAPS);
        let _ = maps.retire_owner(owner);
    }
}

/// Drops every kernel mapping owned by a client root.
pub(crate) unsafe fn forget_client_kernel_mappings(client: u32) {
    unsafe {
        let maps = &*ptr::addr_of!(KERNEL_MAPS);
        let mut i = 0usize;
        while i < KERNEL_MAP_SLOTS {
            if let Some(map) = maps.entry(i) {
                if map.client == client {
                    wait_event_cb_mapping_idle(map.va);
                }
            }
            i += 1;
        }
        let maps = &mut *ptr::addr_of_mut!(KERNEL_MAPS);
        let _ = maps.retire_client(client);
    }
}

/// Waits until no in-flight `0x7e` dispatch still holds `va` as its armed
/// notification address. A callback validity check and the actual write are
/// separated; retiring the mapping without this wait leaves a UAF window.
unsafe fn wait_event_cb_mapping_idle(va: u64) {
    unsafe {
        if va == 0 {
            return;
        }
        let base = ptr::addr_of!(DISP_EVENT_CBS) as *const DispEventCb;
        let mut i = 0usize;
        while i < DISP_EVENT_CBS_LEN {
            let cb = ptr::read(base.add(i));
            // `armed_va` is the word inside the notifier surface (base + slot
            // offset), not the surface base. Match the whole surface range.
            // A retired registration can still own a queued/in-flight
            // dispatch; active is already false there. Busy is the truth.
            if cb.armed_va >= va
                && cb.armed_va
                    < va.saturating_add(nv_rs_core::gpu::display_maps::NOTIFY_SURFACE_BYTES)
            {
                while DISP_EVENT_BUSY[i].load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
            }
            i += 1;
        }
    }
}

pub(crate) unsafe fn forget_kernel_mapping_va(
    owner: u64,
    client: u32,
    h_memory: u32,
    va: u64,
) {
    unsafe {
        wait_event_cb_mapping_idle(va);
        let maps = &mut *ptr::addr_of_mut!(KERNEL_MAPS);
        let notifier = maps.is_notifier_va(owner, client, h_memory, va);
        let _ = maps.retire_va(owner, client, h_memory, va);
        if notifier {
            let _ = retire_disp_event_cbs(client, 0, true);
        }
    }
}

pub(crate) unsafe fn forget_kernel_mapping(owner: u64, client: u32, h_memory: u32) {
    unsafe {
        let maps = &*ptr::addr_of!(KERNEL_MAPS);
        let mut i = 0usize;
        while i < KERNEL_MAP_SLOTS {
            if let Some(map) = maps.entry(i) {
                if map.client == client && map.memory == h_memory {
                    wait_event_cb_mapping_idle(map.va);
                }
            }
            i += 1;
        }
        let maps = &mut *ptr::addr_of_mut!(KERNEL_MAPS);
        let notifier = maps.is_notifier_mapping(owner, client, h_memory);
        let _ = maps.retire(owner, client, h_memory);
        if notifier {
            // A queued completion can no longer be delivered to a mapped
            // surface; retire this client's dependent registrations.
            let _ = retire_disp_event_cbs(client, 0, true);
        }
    }
}

/// Collects the indices of kernel mappings whose object handle belongs to
/// `root`'s RM subtree. The mapping table is the only bounded set here; the
/// subtree itself is walked without a handle array or depth limit.
pub(crate) unsafe fn subtree_mapping_indices(
    client: u32,
    mut in_subtree: impl FnMut(u32) -> bool,
    out: &mut [u8; KERNEL_MAP_SLOTS],
) -> usize {
    unsafe {
        let maps = &*ptr::addr_of!(KERNEL_MAPS);
        let mut n = 0usize;
        let mut i = 0usize;
        while i < KERNEL_MAP_SLOTS {
            if let Some(map) = maps.entry(i) {
                if map.client == client && in_subtree(map.memory) {
                    out[n] = i as u8;
                    n += 1;
                }
            }
            i += 1;
        }
        n
    }
}

/// Retires the kernel mapping at `index` and its dependent event
/// registrations if it was a notifier surface. Used after a parent free.
pub(crate) unsafe fn retire_kernel_map_index(index: usize) {
    unsafe {
        let maps = &mut *ptr::addr_of_mut!(KERNEL_MAPS);
        let Some(map) = maps.entry(index) else {
            return;
        };
        wait_event_cb_mapping_idle(map.va);
        let notifier = maps.is_notifier_va(map.owner, map.client, map.memory, map.va);
        let _ = maps.retire_va(map.owner, map.client, map.memory, map.va);
        if notifier {
            let _ = retire_disp_event_cbs(map.client, 0, true);
        }
    }
}

/// Registers a live probed GPU in the `nvidia-modeset` RM registry.
///
/// # Safety
/// Must be called while `nv_rs_rm_api_lock` is already held (e.g., from `activate_runtime`
/// on `nvidia_rs_rt` while the opener thread holds `nv_rs_rm_api_lock`). Re-acquiring the
/// lock here would self-deadlock.
#[inline(never)]
pub(crate) unsafe fn register_live_gpu(gpu_id: u32) {
    unsafe {
        let info = NvGpuInfo {
            gpu_id,
            pci_info: NvGpuPciInfo {
                domain: (gpu_id >> 16) & 0xffff,
                bus: ((gpu_id >> 8) & 0xff) as u8,
                slot: (gpu_id & 0xff) as u8,
                function: 0,
            },
            needs_numa_setup: 0,
            os_device_ptr: 0,
        };
        let _ = reg_mut().register_gpu(info);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_register_gpu(
    gpu_id: u32,
    domain: u32,
    bus: u8,
    slot: u8,
    function: u8,
    os_device_ptr: *mut core::ffi::c_void,
) -> bool {
    unsafe {
        let info = NvGpuInfo {
            gpu_id,
            pci_info: NvGpuPciInfo {
                domain,
                bus,
                slot,
                function,
            },
            needs_numa_setup: 0,
            os_device_ptr: os_device_ptr as usize,
        };
        let (ok, probe_fn) = {
            let _guard = LockGuard::acquire();
            let existed = reg_mut().gpu_info(gpu_id).is_some();
            let ok = reg_mut().register_gpu(info);
            /*
             * Configure display only from an authoritative fuse. Before GSP-RM
             * boots, or before the attach-time fuse is read, presence is
             * unknown: stay headless rather than inventing four heads on a
             * fused-off part. `open_gpu` retries once the runtime exists.
             */
            let display_fuse = {
                let _node_guard = RmapiNodeLockGuard::acquire();
                crate::rmapi_node::query_display_fuse(gpu_id)
            };
            if disp_mut().num_heads == 0 {
                if let Some((boot0, fuse)) = display_fuse {
                    configure_live_display(boot0, fuse);
                }
            }
            let probe_fn = if ok && !existed {
                reg_mut().callbacks().map_or(0, |cb| cb.probe)
            } else {
                0
            };
            (ok, probe_fn)
        };
        if probe_fn != 0 {
            let cb: extern "C" fn(*const NvGpuInfo) = core::mem::transmute(probe_fn);
            cb(&info);
        }
        ok
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_unregister_gpu(gpu_id: u32) -> bool {
    unsafe {
        let (removed, remove_fn) = {
            let _guard = LockGuard::acquire();
            let removed = reg_mut().unregister_gpu(gpu_id);
            let remove_fn = if removed {
                reg_mut().callbacks().map_or(0, |cb| cb.remove)
            } else {
                0
            };
            (removed, remove_fn)
        };
        if remove_fn != 0 {
            let cb: extern "C" fn(u32) = core::mem::transmute(remove_fn);
            cb(gpu_id);
        }
        removed
    }
}

/// Dispatches `nvidia_modeset_callbacks_t::suspend` matching `nv-modeset-interface.c`
/// and marks the GPU suspended in `DISP_IRQS`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_notify_suspend(gpu_id: u32) {
    unsafe {
        let suspend_fn = {
            let _guard = LockGuard::acquire();
            irqs_mut().set_gpu_suspended(gpu_id & 0x1f, true);
            reg_mut().callbacks().map_or(0, |cb| cb.suspend)
        };
        if suspend_fn != 0 {
            let cb: extern "C" fn(u32) = core::mem::transmute(suspend_fn);
            cb(gpu_id);
        }
    }
}

/// Dispatches `nvidia_modeset_callbacks_t::resume` matching `nv-modeset-interface.c`
/// and clears the GPU suspended flag in `DISP_IRQS`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_notify_resume(gpu_id: u32) {
    unsafe {
        let resume_fn = {
            let _guard = LockGuard::acquire();
            irqs_mut().set_gpu_suspended(gpu_id & 0x1f, false);
            reg_mut().callbacks().map_or(0, |cb| cb.resume)
        };
        if resume_fn != 0 {
            let cb: extern "C" fn(u32) = core::mem::transmute(resume_fn);
            cb(gpu_id);
        }
    }
}

/// Registers a hotplug (`1`), vblank (`2`), or RG-line (`3`) display IRQ callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_register_irq_callback(
    kind: u32,
    gpu_id: u32,
    head_or_dpy_mask: u32,
    rg_line_num: u32,
    callback_fn: usize,
    user_data: usize,
) -> i32 {
    unsafe {
        let ev = match kind {
            1 => DispIrqEventKind::Hotplug,
            2 => DispIrqEventKind::Vblank,
            3 => DispIrqEventKind::RgLine,
            _ => return -22,
        };
        let _guard = LockGuard::acquire();
        let slot = match irqs_mut().register(
            ev,
            gpu_id,
            head_or_dpy_mask,
            rg_line_num,
            callback_fn,
            user_data,
        ) {
            Ok(slot) => slot as i32,
            Err(_) => return -22,
        };
        #[cfg(not(nv_rs_edu_guest))]
        if matches!(ev, DispIrqEventKind::Hotplug | DispIrqEventKind::Vblank) {
            // Strict lock order: nv_rs_rm_api_lock (`_guard`) -> nv_rs_rmapi_lock (`_node_guard`).
            let _node_guard = RmapiNodeLockGuard::acquire();
            if let Some(g) = crate::ga10x::get(gpu_id) {
                if ev == DispIrqEventKind::Vblank {
                    crate::ga10x_events::set_vblank_intr(g, head_or_dpy_mask, true);
                }
                crate::ga10x_events::arm(g);
            }
        }
        slot
    }
}

/// Unregisters a display IRQ callback slot and waits (outside `nv_rs_rm_api_lock`) for any
/// already-collected invocation of that slot to complete before returning.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_unregister_irq_callback(slot: u32) -> bool {
    unsafe {
        let removed = {
            let _guard = LockGuard::acquire();
            let info = irqs_mut().slot_info(slot as usize);
            let removed = irqs_mut().unregister(slot as usize);
            #[cfg(not(nv_rs_edu_guest))]
            if removed {
                if let Some(cb) = info {
                    if cb.kind == DispIrqEventKind::Vblank as u32
                        && !any_vblank_listener(cb.gpu_id, cb.head_or_dpy_mask)
                    {
                        let _node_guard = RmapiNodeLockGuard::acquire();
                        if let Some(g) = crate::ga10x::get(cb.gpu_id) {
                            crate::ga10x_events::set_vblank_intr(g, cb.head_or_dpy_mask, false);
                        }
                    }
                }
            }
            #[cfg(nv_rs_edu_guest)]
            let _ = info;
            removed
        };
        if removed && (slot as usize) < MAX_DISP_IRQ_CALLBACKS {
            let inflight = &IRQ_SLOT_INFLIGHT[slot as usize];
            while inflight.load(Ordering::Acquire) != 0 {
                core::hint::spin_loop();
            }
        }
        removed
    }
}

/// Dispatches hotplug (`1`), vblank (`2`), or RG-line (`3`) display IRQ callbacks
/// without holding `nv_rs_rm_api_lock` during callback invocation.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_dispatch_irq(
    kind: u32,
    gpu_id: u32,
    head_or_dpy: u32,
    extra_unplug_mask: u32,
) -> u32 {
    unsafe {
        let ev = match kind {
            1 => DispIrqEventKind::Hotplug,
            2 => DispIrqEventKind::Vblank,
            3 => DispIrqEventKind::RgLine,
            _ => return 0,
        };
        let mut batch = [IrqDispatchItem::default(); 4];
        let mut vb_batch =
            [core::mem::MaybeUninit::<VblankDispatchItem>::uninit(); MAX_NVOS61_VBLANK_CBS];
        let mut vb_slots = [0u8; MAX_NVOS61_VBLANK_CBS];
        let mut count = 0usize;
        let mut vb_count = 0usize;
        {
            let _guard = LockGuard::acquire();
            match ev {
                DispIrqEventKind::Hotplug => {
                    irqs_mut().record_hotplug(head_or_dpy, extra_unplug_mask)
                }
                DispIrqEventKind::Vblank => {
                    let _ = irqs_mut().increment_vblank(head_or_dpy);
                    for (slot, cb) in vblank_cbs_mut().iter().enumerate() {
                        if cb.active
                            && cb.gpu_id == gpu_id
                            && cb.head == head_or_dpy
                            && vb_count < vb_batch.len()
                        {
                            NVOS61_VBLANK_INFLIGHT[slot].fetch_add(1, Ordering::AcqRel);
                            vb_slots[vb_count] = slot as u8;
                            vb_batch[vb_count].write(VblankDispatchItem {
                                p_proc: cb.p_proc,
                                p_parm1: cb.p_parm1,
                                p_parm2: cb.p_parm2,
                            });
                            vb_count += 1;
                        }
                    }
                }
                DispIrqEventKind::RgLine => {}
            }
            let irqs = irqs_mut();
            let mut slot = 0usize;
            while slot < MAX_DISP_IRQ_CALLBACKS && count < batch.len() {
                if let Some(s) = irqs.slot_info(slot) {
                    if s.active && s.kind == ev as u32 && s.gpu_id == gpu_id {
                        let matched = match ev {
                            DispIrqEventKind::Hotplug => {
                                (s.head_or_dpy_mask & (head_or_dpy | extra_unplug_mask)) != 0
                            }
                            DispIrqEventKind::Vblank | DispIrqEventKind::RgLine => {
                                s.head_or_dpy_mask == head_or_dpy
                            }
                        };
                        if matched {
                            IRQ_SLOT_INFLIGHT[slot].fetch_add(1, Ordering::AcqRel);
                            batch[count] = IrqDispatchItem {
                                slot: slot as u8,
                                callback_fn: s.callback_fn,
                                user_data: s.user_data,
                            };
                            count += 1;
                        }
                    }
                }
                slot += 1;
            }
        }
        let mut i = 0;
        while i < count {
            if batch[i].callback_fn != 0 {
                let cb: extern "C" fn(usize, u32) = core::mem::transmute(batch[i].callback_fn);
                cb(batch[i].user_data, head_or_dpy);
            }
            IRQ_SLOT_INFLIGHT[batch[i].slot as usize].fetch_sub(1, Ordering::Release);
            i += 1;
        }
        let mut j = 0;
        while j < vb_count {
            let item = vb_batch[j].assume_init_read();
            if item.p_proc != 0 {
                let cb: extern "C" fn(usize, usize) = core::mem::transmute(item.p_proc);
                cb(item.p_parm1, item.p_parm2);
            }
            NVOS61_VBLANK_INFLIGHT[vb_slots[j] as usize].fetch_sub(1, Ordering::Release);
            j += 1;
        }
        (count + vb_count) as u32
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_alloc_stack(sp: *mut *mut core::ffi::c_void) -> i32 {
    unsafe {
        if !sp.is_null() {
            *sp = ptr::null_mut();
        }
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_free_stack(_sp: *mut core::ffi::c_void) {}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_enumerate_gpus(gpu_info: *mut NvGpuInfo) -> u32 {
    unsafe {
        if gpu_info.is_null() {
            return 0;
        }
        let _guard = LockGuard::acquire();
        let out = slice::from_raw_parts_mut(gpu_info, NV_MAX_GPUS);
        reg_mut().enumerate_gpus(out)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_open_gpu(gpu_id: u32, _sp: *mut core::ffi::c_void) -> i32 {
    unsafe {
        let rc = nv_rs_rmapi_kernel_open_gpu(gpu_id);
        if rc != 0 {
            return rc;
        }
        let open_res = {
            let _guard = LockGuard::acquire();
            reg_mut().open_gpu(gpu_id)
        };
        match open_res {
            Ok(_) => {
                ptr::write_volatile(ptr::addr_of_mut!(DISP_GPU_ID), gpu_id);
                // The runtime now exists (or the attach fuse was read): make a
                // second, authoritative attempt if register-time state was
                // unknown. A fused-off engine stays headless.
                let _guard = LockGuard::acquire();
                let display_fuse = {
                    let _node_guard = RmapiNodeLockGuard::acquire();
                    crate::rmapi_node::query_display_fuse(gpu_id)
                };
                if disp_mut().num_heads == 0 {
                    if let Some((boot0, fuse)) = display_fuse {
                        configure_live_display(boot0, fuse);
                    }
                }
                0
            }
            Err(errno) => {
                nv_rs_rmapi_kernel_close_gpu(gpu_id);
                errno
            }
        }
    }
}

/// Periodic display-engine progress tick, driven by the modeset bridge's
/// workqueue.
///
/// The display engine advances on its own, and NVKMS's push path waits on the
/// channel page's GET word without re-entering the RM: `_nv002887kms` loops on
/// `nvkms_get_usec`/`nvkms_yield` (5 s error window) and `_nv003155kms` loops on
/// the `0xc370_0104` idle query (200 s). The completion therefore has to be
/// published from an independent context, exactly like the engine's own
/// interrupt/completion path, or the wait can never observe progress. Returns
/// `true` while at least one display channel has CPU-mapped backing so the
/// caller keeps the fast cadence, and `false` once the display engine has no
/// channel left, letting it back off.
///
/// # Safety
/// Called in process context (workqueue) with the module resident; it takes
/// `nv_rs_rm_api_lock` itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_display_tick() -> bool {
    unsafe {
        let tick = ptr::read_volatile(ptr::addr_of!(TICK_COUNT)).wrapping_add(1);
        ptr::write_volatile(ptr::addr_of_mut!(TICK_COUNT), tick);
        let mut completed = false;
        let mut backed = false;
        let mut pending = false;
        let mut open_gpus = [0u32; NV_MAX_GPUS];
        let mut open_count = 0usize;
        {
            let _guard = LockGuard::acquire();
            open_count = reg_mut().open_gpus(&mut open_gpus);
            backed = disp_mut().any_backed_channel();
            if backed {
                ptr::write_volatile(
                    ptr::addr_of_mut!(ENGINE_TICKS),
                    ptr::read_volatile(ptr::addr_of!(ENGINE_TICKS)).wrapping_add(1),
                );
                completed = disp_engine_service();
            }
            pending = any_pending_completion();
        }
        // The emulated display engine has no real vblank interrupt, so NVKMS
        // never gets the event that completes a flip ("Flip event timeout on
        // head 0"). Synthesize a 60 Hz vblank from the 2 ms tick.
        let gpu_id = ptr::read_volatile(ptr::addr_of!(DISP_GPU_ID));
        // Any bound display session pumps the event ring: nvidia-drm's flip
        // events are the 0x7e kernel-callback class (NVOS61 vblank interest is
        // NOT registered by the page-flip path, so it cannot gate this).
        let listeners = backed || open_count != 0 || gpu_id != 0;
        if tick % 8 == 0 {
            if gpu_id != 0 {
                nv_rs_modeset_dispatch_irq(2, gpu_id, 0, 0);
            }
            // GSP-native display: no host MSI is raised on this box, so the
            // async EVENT_POST_EVENT ring would never be drained by the IRQ
            // thread. The msgq is a memory ring — poll it from the tick
            // (trylock inside; a busy tick just retries on the next 2 ms) and
            // dispatch any kernel callbacks outside every RM lock.
            // Local display backing must not suppress native message polling
            // once this GPU has a live GSP runtime: a native op can coexist
            // with a mapped local channel.
            let mut index = 0usize;
            while index < open_count {
                let gpu = open_gpus[index];
                index += 1;
                if gpu == 0 {
                    continue;
                }
                // Probe under both locks: GPU removal takes the node lock, so
                // `ga10x::get` must not race the ACTIVE -> ENDING transition.
                let native_runtime = {
                    let _guard = LockGuard::acquire();
                    let _node_guard = RmapiNodeLockGuard::acquire();
                    crate::ga10x::get(gpu).is_some()
                        || crate::gsp_bringup::has_active_session(gpu)
                };
                if backed && !native_runtime {
                    continue;
                }
                ptr::write_volatile(
                    ptr::addr_of_mut!(MSGQ_PUMPS),
                    ptr::read_volatile(ptr::addr_of!(MSGQ_PUMPS)).wrapping_add(1),
                );
                nv_rs_rmapi_engine_events(gpu, 1u32 << crate::ga10x_events::SLOT_GSP);
                // Pin under the RM lock, then dispatch outside it: GPU removal
                // waits for the pin before freeing the event ring.
                let mut ev_gpu: *mut crate::ga10x::Ga10xGpu = ptr::null_mut();
                {
                    let _guard = LockGuard::acquire();
                    let _node_guard = RmapiNodeLockGuard::acquire();
                    if let Some(g) = crate::ga10x::get(gpu) {
                        if g.ev.pin_dispatch() {
                            ev_gpu = g as *mut crate::ga10x::Ga10xGpu;
                        }
                    }
                }
                if !ev_gpu.is_null() {
                    (*ev_gpu).ev.dispatch_kernel_cbs();
                    (*ev_gpu).ev.unpin_dispatch();
                }
            }
        }
        // Completion notifications ride the EDGE (`completed`), not the vblank
        // cadence: NVKMS pushes and then polls without re-entering the RM, so a
        // post deferred to the next 8th tick could miss the waiter's window.
        if completed || pending {
            post_display_completion_events();
        }
        listeners
    }
}

/// Diagnostic counters (read via kcore during bring-up).
static mut TICK_COUNT: u64 = 0;
static mut ENGINE_TICKS: u64 = 0;

/// Bring-up diagnostic: tick/engine counters and how many map entries are live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_diag_counts(
    tick: *mut u64,
    engine: *mut u64,
    maps: *mut u32,
) {
    unsafe {
        if !tick.is_null() {
            *tick = ptr::read_volatile(ptr::addr_of!(TICK_COUNT));
        }
        if !engine.is_null() {
            *engine = ptr::read_volatile(ptr::addr_of!(ENGINE_TICKS));
        }
        if !maps.is_null() {
            *maps = (&*ptr::addr_of!(KERNEL_MAPS)).active_count() as u32;
        }
    }
}

/// Bring-up diagnostic: one active display channel's engine progress.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_diag_chan(
    i: u32,
    h: *mut u32,
    put: *mut u32,
    get: *mut u32,
    size: *mut u32,
    idle: *mut u32,
) -> bool {
    unsafe {
        let d = disp_mut();
        match d.diag_channel(i as usize) {
            Some((hv, putv, getv, sizev)) => {
                if !h.is_null() {
                    *h = hv;
                }
                if !put.is_null() {
                    *put = putv;
                }
                if !get.is_null() {
                    *get = getv;
                }
                if !size.is_null() {
                    *size = sizev;
                }
                if !idle.is_null() {
                    *idle = u32::from(putv == getv);
                }
                true
            }
            None => false,
        }
    }
}

/// Bring-up diagnostic: one live map entry by slot; false when the slot is empty.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_diag_entry(
    i: u32,
    h: *mut u32,
    va: *mut u64,
    len: *mut u64,
) -> bool {
    unsafe {
        let Some(record) = (&*ptr::addr_of!(KERNEL_MAPS)).entry(i as usize) else {
            return false;
        };
        if !h.is_null() {
            *h = record.memory;
        }
        if !va.is_null() {
            *va = record.va;
        }
        if !len.is_null() {
            *len = record.map_len;
        }
        true
    }
}
static mut DIAG_WORD: u32 = 0;
static mut DIAG_VA: u64 = 0;
static mut DIAG_LEN: u64 = 0;
pub(crate) static mut IDLE_QUERIES: u64 = 0;
pub(crate) static mut IDLE_FALSE: u64 = 0;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_close_gpu(gpu_id: u32, _sp: *mut core::ffi::c_void) {
    unsafe {
        // Keep the zero-reference decision and the drain under one lock: a
        // reopen in a dropped-lock gap could allocate display objects that the
        // drain then frees under the new session.
        let mut tokens = [0u64; 4];
        let remaining = {
            let _guard = LockGuard::acquire();
            let remaining = reg_mut().close_gpu(gpu_id);
            if matches!(remaining, Ok(0)) {
                // NVKMS frees its display objects before closing; release
                // anything it left behind so a reload does not leak the
                // channel backing pages. Chunked so the frame stays small (a
                // 64-slot array is 512 B and makes LLVM emit memcpy/memset GOT
                // relocations).
                loop {
                    let n = disp_mut().take_gpu_memory_chunk(gpu_id, &mut tokens);
                    if n == 0 {
                        break;
                    }
                    let mut i = 0usize;
                    while i < n {
                        nv_rs_rmapi_os_free_pages(tokens[i]);
                        i += 1;
                    }
                }
            }
            remaining
        };
        if remaining.is_ok() {
            // One reference per successful open, released on every close; the
            // channel drain above only runs when this was the final close.
            nv_rs_rmapi_kernel_close_gpu(gpu_id);
        }
    }
}

/// Answers the display core channel idle query (`NVC370_CTRL_CMD_*`,
/// `0xc370_0104`).
///
/// `_nv002846kms` (the per-chip display HAL entry installed at
/// `dev+0xc20->+0x108` by `_nv002652kms`) is the only modeset caller: it builds a
/// 0x14-byte block `{subDevice, *(u64 *)(chan+0x8), 0, status}` and sends it to
/// the device handle `dev+0xc0`. `_nv003155kms+0x68` treats `status == 1` as
/// "engine idle" and exits its 200 s wait loop (`0xbebc200` us). Servicing the
/// engine before answering makes that true exactly as the hardware would: every
/// method the CPU put has been consumed.
///
/// Returns `None` for any other command so the RM control table keeps handling
/// it.
#[inline(never)]
unsafe fn try_handle_disp_channel_idle(
    cmd: u32,
    params_ptr: *mut u8,
    params_size: u32,
) -> Option<u32> {
    unsafe {
        const STATUS_OFFSET: usize = core::mem::offset_of!(Nvc370ChannelIdleParams, status);

        if cmd != NVC370_CTRL_CMD_CHANNEL_IDLE {
            return None;
        }
        if params_ptr.is_null()
            || (params_size as usize) < core::mem::size_of::<Nvc370ChannelIdleParams>()
        {
            return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
        }
        disp_engine_service();
        let idle = disp_mut().engine_all_idle();
        ptr::write_volatile(
            ptr::addr_of_mut!(IDLE_QUERIES),
            ptr::read_volatile(ptr::addr_of!(IDLE_QUERIES)).wrapping_add(1),
        );
        if !idle {
            ptr::write_volatile(
                ptr::addr_of_mut!(IDLE_FALSE),
                ptr::read_volatile(ptr::addr_of!(IDLE_FALSE)).wrapping_add(1),
            );
        }
        ptr::write_unaligned(params_ptr.add(STATUS_OFFSET) as *mut u32, u32::from(idle));
        Some(NV_OK)
    }
}

/// True when `handle` names an active local event registration. Used to keep
/// the event namespace and the generic RM object namespace from overlapping.
unsafe fn disp_has_event_handle(client: u32, handle: u32) -> bool {
    unsafe {
        let base = ptr::addr_of!(DISP_EVENT_CBS) as *const DispEventCb;
        let mut i = 0usize;
        while i < DISP_EVENT_CBS_LEN {
            let cb = ptr::read(base.add(i));
            if cb.active && cb.client == client && cb.handle == handle {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// True when this client owns a local display channel or event that the
/// emulated interceptors must service regardless of the GSP liveness gate.
unsafe fn disp_has_local_state_for(client: u32, object: u32) -> bool {
    unsafe {
        let root = object == client;
        if !root && disp_mut().owns_channel_object_for(client, object) {
            return true;
        }
        if root
            && disp_mut()
                .channels
                .iter()
                .any(|s| s.active && s.client == client)
        {
            return true;
        }
        let base = ptr::addr_of!(DISP_EVENT_CBS) as *const DispEventCb;
        let mut i = 0usize;
        while i < DISP_EVENT_CBS_LEN {
            let cb = ptr::read(base.add(i));
            if cb.active
                && cb.client == client
                && (root || cb.handle == object || cb.source == object)
            {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// The local interceptors own objects allocated while the GSP gate was open
/// (or `disp_emu=1`). A later liveness change must not route their map/free
/// through GSP-RM, which never knew the object. New allocations still follow
/// the gate: only an event on an existing local channel is claimed here.
unsafe fn disp_op_owned_locally(op_raw: u32, ops_cmd: *mut u8) -> bool {
    unsafe {
        use nv_rs_core::gpu::display::display_channels::RmKernelOp;
        let nvos = ops_cmd.add(8);
        match RmKernelOp::from_u32(op_raw) {
            Some(RmKernelOp::Free) => {
                let client = *(nvos as *const u32);
                let object = *(nvos.add(0x08) as *const u32);
                disp_has_local_state_for(client, object)
            }
            Some(RmKernelOp::MapMemory) | Some(RmKernelOp::UnmapMemory) => {
                let client = *(nvos as *const u32);
                let memory = *(nvos.add(0x08) as *const u32);
                disp_mut().owns_channel_object_for(client, memory)
            }
            Some(RmKernelOp::Control) => {
                let client = *(nvos as *const u32);
                let object = *(nvos.add(0x04) as *const u32);
                disp_mut().owns_channel_object_for(client, object)
            }
            Some(RmKernelOp::Alloc) => {
                let client = *(nvos as *const u32);
                let parent = *(nvos.add(0x04) as *const u32);
                let class = *(nvos.add(0x0c) as *const u32);
                let handle = *(nvos.add(0x08) as *const u32);
                (class == 0x7e && disp_mut().owns_channel_object_for(client, parent))
                    || disp_has_event_handle(client, handle)
            }
            _ => false,
        }
    }
}

/// Handles `NV0073` (`DispCommon`) RM control commands directly when invoked via
/// `nv_rs_modeset_op` (`RM_CONTROL` = `0x36`), returning `Some(status)` if handled.
#[inline(never)]
unsafe fn try_handle_disp_ctrl(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    unsafe {
        if (cmd >> 16) != 0x0073 {
            return None;
        }
        if params_ptr.is_null() {
            return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
        }
        let buf = slice::from_raw_parts_mut(params_ptr, params_size as usize);
        disp_mut().handle_nv0073_ctrl(cmd, buf, irqs_mut())
    }
}

/// Answers `NV0080_CTRL_CMD_GPU_GET_CLASSLIST` (`0x00800201`) for NVKMS.
///
/// The emulated RM control table answers this on the GV100 path only, so stock
/// `nvidia-modeset` on other chips gets `NOT_SUPPORTED` and aborts `open_gpu`
/// before it ever allocates a display class. NVKMS only uses the list to look
/// up the display/core/window classes, so report the family's display classes
/// plus the base device/subdevice classes.
#[inline(never)]
unsafe fn try_handle_dev_classlist(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    use nv_rs_core::gpu::display::DisplayProfile;

    const CMD_GPU_GET_CLASSLIST: u32 = 0x0080_0201;

    if cmd != CMD_GPU_GET_CLASSLIST {
        return None;
    }
    if params_ptr.is_null() || params_size < 16 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }

    /*
     * NV04_DISPLAY_COMMON plus the per-family NvDisplay classes. NVKMS scans
     * this list for the display class it needs before allocating RM objects.
     */
    let profile = DisplayProfile::for_family(disp_mut().family);
    let classes: [u32; 17] = [
        0x0000_0080, // NV01_DEVICE_0
        0x0000_2080, // NV20_SUBDEVICE_0
        0x0000_0073, // NV04_DISPLAY_COMMON
        profile.disp_class,
        profile.sf_user_class,
        profile.capabilities_class,
        profile.core_channel_class,
        profile.window_channel_class,
        profile.window_imm_channel_class,
        profile.cursor_channel_class,
        // The EVO base/immediate/cursor channel classes. NVKMS scans the class list for
        // 0x927c to pick the base display channel (`_nv003145kms+0x39`); without it the
        // KMS device dies with "Unsupported base display class" even on NvDisplay parts.
        0x0000_927c,
        0x0000_917e,
        0x0000_917b,
        0x0000_917a,
        0x0000_906c, // NV906C_GPFIFO (channel bookkeeping)
        0x0000_90c0, // NV90C0_DMA_COPY
        0x0000_c6b0, // NVDEC / media engine
    ];

    let p = params_ptr;
    let cap = ptr::read_unaligned(p as *const u32) as usize;
    let list_ptr = ptr::read_unaligned(p.add(8) as *const u64) as *mut u32;

    if list_ptr.is_null() {
        ptr::write_unaligned(p as *mut u32, classes.len() as u32);
        return Some(0);
    }

    let n = cap.min(classes.len());
    let mut i = 0usize;
    while i < n {
        // Volatile + black_box keeps LLVM from lowering this to memcpy, which would
        // need a GOT relocation the kernel module loader rejects.
        ptr::write_volatile(list_ptr.add(i), core::hint::black_box(classes[i]));
        i += 1;
    }
    ptr::write_unaligned(p as *mut u32, n as u32);
    Some(0)
}

/// Answers `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2` (`0x20800170`) for NVKMS.
///
/// `providers::kernel_ce` only answers this from a GV100 class database, so on
/// GA10x the control falls through to `NOT_SUPPORTED` and NVKMS finishes
/// `open_gpu` without any engine list — it then registers a DRM device with no
/// CRTCs. The parameter block is `{ u32 count; u32 types[84]; }`.
#[inline(never)]
unsafe fn try_handle_gpu_engines(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    const CMD_GPU_GET_ENGINES_V2: u32 = 0x2080_0170;
    const ENGINES_BYTES: u32 = 340;

    if cmd != CMD_GPU_GET_ENGINES_V2 {
        return None;
    }
    if params_ptr.is_null() || params_size < ENGINES_BYTES {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }

    /*
     * Cover the NV2080 engine-type space: GR0, COPY0..9, NVDEC, NVENC, NVJPG,
     * OFA, SEC2 and the display engine. NVKMS only scans this for the engines
     * it supports, and a short list makes it treat the GPU as display-less.
     */
    let count: u32 = 0x40;
    ptr::write_volatile(params_ptr as *mut u32, core::hint::black_box(count));
    let mut i = 0u32;
    while i < count {
        // DIAG: engine type 1 flips pDevEvo+0x9aa bit0, which makes NVKMS run
        // the LUT-notifier setup we do not implement. Report an unused id there.
        let value = if i == 1 { 0xff } else { i };
        let slot = params_ptr.add(4 + (i as usize) * 4) as *mut u32;
        ptr::write_volatile(slot, core::hint::black_box(value));
        i += 1;
    }
    Some(0)
}

/// Answers the subdevice display query `0x20800301` that NVKMS issues right
/// after allocating the display object. The GV100 REA table hardcodes
/// `INVALID_STATE` (`st0=0x40`) for it, which makes NVKMS tear the display
/// device back down. Zero the payload and report success.
#[inline(never)]
unsafe fn try_handle_disp_probe(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    const CMD_SUBDEV_DISP_PROBE: u32 = 0x2080_0301;

    if cmd != CMD_SUBDEV_DISP_PROBE {
        return None;
    }
    if params_ptr.is_null() || params_size < 20 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    let mut i = 0usize;
    while i < 20 {
        ptr::write_volatile(params_ptr.add(i), core::hint::black_box(0u8));
        i += 1;
    }
    Some(0)
}

/// Answers the subdevice display power control `0x20803d01` (`_nv058354rm`,
/// `0xd764c0`). Stock `nvidia-modeset` sends it per subdevice from `_nv003215kms`
/// (`0x68c30`) while bringing the display device up (`2` = on) and down (`1` =
/// off); the RM tracks a sticky flag and rejects a repeated on/off with
/// `INVALID_ARGUMENT`. Without an answer here the emulated RM falls through to
/// `NOT_SUPPORTED`/`INVALID_ARGUMENT` and NVKMS aborts the KMS device allocation.
#[inline(never)]
unsafe fn try_handle_disp_power(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    const CMD_SUBDEV_DISPLAY_POWER: u32 = 0x2080_3d01;

    if cmd != CMD_SUBDEV_DISPLAY_POWER {
        return None;
    }
    if params_ptr.is_null() || params_size < 4 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    unsafe {
        let value = ptr::read_unaligned(params_ptr as *const u32);
        Some(disp_mut().handle_disp_power_ctrl(value))
    }
}

/// Answers `NV5070_CTRL_CMD 0x0709` (8 B): the stock caller copies a single
/// capability byte from `params[4]` into `dev+0x658` (`_nv002625kms+0x2e0`
/// calls `nvkms_memcpy(dev+0x658, params+4, 1)`). Report "no special display
/// capability" and let the KMS device come up.
#[inline(never)]
unsafe fn try_handle_display_caps(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    const CMD_DISPLAY_CAPS: u32 = 0x5070_0709;

    if cmd != CMD_DISPLAY_CAPS {
        return None;
    }
    if params_ptr.is_null() || params_size < 8 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    let mut i = 0usize;
    while i < 8 {
        ptr::write_volatile(params_ptr.add(i), core::hint::black_box(0u8));
        i += 1;
    }
    // NVKMS reads this byte as a capability mask (`testb $0x10, dev+0x658`;
    // `movzbl 0x658`), so advertise bit 4 rather than "no capabilities".
    ptr::write_volatile(params_ptr.add(4), core::hint::black_box(0x10u8));
    Some(0)
}

/// Answers `NVDisplay 0xc370 class, control 0x0201` (36 B): the base display class the
/// RM wants NVKMS to use. `_nv002818kms+0x292` reads the small index at `params+0x14`
/// (`<= 0xf`) and marks that entry of its base-class table as supported. The table at
/// `.rodata+0x32340` lists `{window, window_imm}` class pairs newest to oldest
/// (cc7e, cb7e, ca7e, c97e, c67e, c57e, c37e); Ampere/GA10x is index 4.
#[inline(never)]
unsafe fn try_handle_base_display_class(
    cmd: u32,
    params_ptr: *mut u8,
    params_size: u32,
) -> Option<u32> {
    const CMD_C370_GET_BASE_CLASS: u32 = 0xc370_0201;

    if cmd != CMD_C370_GET_BASE_CLASS {
        return None;
    }
    if params_ptr.is_null() || params_size < 36 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    let mut i = 0usize;
    while i < 36 {
        ptr::write_volatile(params_ptr.add(i), core::hint::black_box(0u8));
        i += 1;
    }
    ptr::write_volatile(params_ptr.add(0x14), core::hint::black_box(4u8));
    Some(0)
}

/// Answers `NVC372_CTRL_CMD_IS_MODE_POSSIBLE` (`0xc3720101`, 2048 B).
///
/// NVKMS's IMP check (`nvEvoIsModePossibleC3`) treats a missing/failed RM answer
/// as "mode impossible", which surfaced as "ViewPort ... exceeds hardware
/// capabilities" for every mode. Our display engine performs no bandwidth
/// accounting, so report the configuration as possible. `bIsPossible` is the
/// `NvBool` at `+0x770` in `NVC372_CTRL_IS_MODE_POSSIBLE_PARAMS`.
#[inline(never)]
unsafe fn try_handle_imp_is_mode_possible(
    cmd: u32,
    params_ptr: *mut u8,
    params_size: u32,
) -> Option<u32> {
    const CMD_C372_IS_MODE_POSSIBLE: u32 = 0xc372_0101;
    const PARAMS_SIZE: u32 = 2048;
    const B_IS_POSSIBLE_OFF: usize = 0x770;

    if cmd != CMD_C372_IS_MODE_POSSIBLE {
        return None;
    }
    if params_ptr.is_null() || params_size < PARAMS_SIZE {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    ptr::write_volatile(params_ptr.add(B_IS_POSSIBLE_OFF), 1u8);
    Some(0)
}

/// Accepts `NV0002_CTRL_CMD 0x0102` on the context-DMA object (4 B). NVKMS uses it to
/// bind the display engine notify surface descriptor; the GV100 REA table answers
/// `NOT_SUPPORTED`, but NvDisplay bring-up treats that as fatal
/// ("Failed to bind display engine notify surface descriptor"). The descriptor is only
/// consumed by the GPU, which our emulated display engine does not run.
#[inline(never)]
unsafe fn try_handle_ctxdma_notify(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    const CMD_CTXDMA_SET_NOTIFY: u32 = 0x0002_0102;

    if cmd != CMD_CTXDMA_SET_NOTIFY {
        return None;
    }
    if params_ptr.is_null() || params_size < 4 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    Some(0)
}

/// Answers `NV0080_CTRL_CMD 0x1e01` (4 B). Stock `_nv003220kms` writes a mode
/// selector to `params[0]` and returns `status == 0` as "display is available".
/// The emulated RM's GV100-derived handler accepts only mode 3, while GA10x
/// NVKMS sends a different selector, so accept it on the modeset path and leave
/// the RM table faithful to its REA.
#[inline(never)]
unsafe fn try_handle_display_available(
    cmd: u32,
    params_ptr: *mut u8,
    params_size: u32,
) -> Option<u32> {
    const CMD_DEV_DISPLAY_AVAILABLE: u32 = 0x0080_1e01;

    if cmd != CMD_DEV_DISPLAY_AVAILABLE {
        return None;
    }
    if params_ptr.is_null() || params_size < 4 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    Some(0)
}

/// Answers `NV2080_CTRL_CMD_BUS_GET_INFO` (`0x20801802`). NVKMS calls it while
/// building the KMS device; the GA10x emulated RM only implements it in the
/// user GSP route, so answer "no bus topology" instead of failing the probe.
#[inline(never)]
unsafe fn try_handle_bus_info(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    const CMD_BUS_GET_INFO: u32 = 0x2080_1802;

    if cmd != CMD_BUS_GET_INFO {
        return None;
    }
    if params_ptr.is_null() || params_size < 16 {
        return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
    }
    // `_nv003169kms+0x2ce` passes `{ u32 count; u64 entries }` (entries are 8-byte
    // `{ u32 id; u32 flags }`) and folds `entries[i].flags & 1` across the list into
    // `dev+0x9a5..0x9a8`. `_nv003171kms` refuses the display notifier DMA unless
    // `dev+0x9a7` is set, so set flags bit 0 on every entry and keep the count.
    let count = ptr::read_unaligned(params_ptr as *const u32) as usize;
    let entries = ptr::read_unaligned(params_ptr.add(8) as *const u64) as *mut u8;
    if !entries.is_null() && count > 0 && count <= 64 {
        let mut i = 0usize;
        while i < count {
            let flags = entries.add(i * 8 + 4) as *mut u32;
            ptr::write_volatile(flags, core::hint::black_box(1u32));
            i += 1;
        }
    }
    Some(0)
}

/// Allocates the real backing for a display channel object's CPU-mappable region.
///
/// NVKMS maps the *channel object* (not a separate memory object) right after
/// allocating it, to write the push buffer: `_nv000750kms` allocates the channel
/// through `_nv003172kms` (`0x64a1d`) and maps the same handle with
/// `_nv003178kms` (`0x64a53`, length `0x1000`). The stock RM serves that map
/// from the channel's own memory, so the display engine must own a real buffer
/// and hand its kernel linear address back. Returns
/// `(kernel address, bus address, size, allocation token)`.
///
/// The page is allocated uncached: NVKMS writes the push buffer through this
/// address and the display engine fetches it, so a cached copy would need an
/// explicit flush protocol the stock caller does not perform.
#[inline(never)]
unsafe fn display_channel_memory_alloc(
    rm_class: u32,
    window_mask: u32,
    gpu_id: u32,
) -> Result<(u64, u64, u32, u64), u32> {
    unsafe {
        use nv_rs_core::gpu::display::display_channels::{disp_channel_mem_size, NV_ERR_NO_MEMORY};
        let size = disp_channel_mem_size(rm_class);
        if size == 0 {
            return Err(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
        }
        // `nv_rs_rmapi_os_alloc_pages` only accepts the OS page size.
        const PAGE: u64 = 0x1000;
        let pages = (u64::from(size) + PAGE - 1) / PAGE;
        let mut token = 0u64;
        if nv_rs_rmapi_os_alloc_pages(pages, PAGE, false, 1, &mut token) != NV_OK || token == 0 {
            return Err(NV_ERR_NO_MEMORY);
        }
        if nv_rs_rmapi_os_kernel_map(token, u64::from(size)) != NV_OK {
            nv_rs_rmapi_os_free_pages(token);
            return Err(NV_ERR_NO_MEMORY);
        }
        let kva = nv_rs_rmapi_os_kernel_address(token);
        if kva == 0 {
            nv_rs_rmapi_os_free_pages(token);
            return Err(NV_ERR_NO_MEMORY);
        }
        // The Caps classes map a capability-register image, not a channel ring.
        // Fill the class-header defaults so NVKMS sees real SOR/head limits
        // (otherwise every pixel clock validates as "too high, max 0 MHz").
        if nv_rs_core::gpu::display::display_channels::disp_is_caps_class(rm_class) {
            let page = core::slice::from_raw_parts_mut(kva as *mut u8, size as usize);
            let _ = nv_rs_core::gpu::display::display_channels::init_display_caps_page(
                rm_class,
                window_mask,
                page,
            );
        }
        // The bus address is what the display engine will fetch the push buffer
        // from once the channel is programmed; a failed DMA map leaves it 0 and
        // only the CPU half of the mapping is usable.
        let mut bus = 0u64;
        if gpu_id != 0 {
            let _ = nv_rs_rmapi_os_page_dma(gpu_id, token, 0, &mut bus);
        }
        // The notification surface (0x8000 at offset 0x1000) is where the display
        // engine posts completion codes NVKMS polls (`_nv000172kms`, 3 s timeout).
        // A prefill cannot satisfy those waits: NVKMS clears the slot
        // (`_nv000386kms` -> HAL `+0xb8`) immediately before polling it. The
        // completion is republished from `disp_engine_service` instead; the
        // prefill only leaves the unused words in a defined state.
        if u64::from(size) >= 0x1_0000 {
            let mut off = 0x1000u64;
            while off + 4 <= 0x9000u64 {
                ptr::write_volatile((kva + off) as *mut u32, 0xffff_ffffu32);
                off += 4;
            }
        }
        Ok((kva, bus, size, token))
    }
}

/// Handles Display RM class allocation (`DispCommon`, `DispSfUser`, Core/Window/WindowImm/
/// Cursor/Overlay channels) via `nv_rs_modeset_op` (`RM_ALLOC` = `0x15`).
/// One `NV01_EVENT_KERNEL_CALLBACK_EX` registered on a display channel.
#[derive(Clone, Copy)]
struct DispEventCb {
    active: bool,
    /// One-shot completion marker: `post_display_completion_events` posts to
    /// an active callback at most once (per registration) and sets this flag.
    /// A re-registered flip allocates fresh (see `handle_disp_event_alloc`).
    fired: bool,
    client: u32,
    source: u32,
    handle: u32,
    func: u64,
    arg: u64,
    /// Host VA of the consumed submission's armed notification window. Resolved
    /// from the live notifier surface when a completion is posted.
    armed_va: u64,
    /// Monotonic generation; a queued callback is cancelled if this no longer
    /// matches the slot's live generation.
    generation: u32,
}

/// Display-channel completion callbacks. The stock RM calls these from its
/// notifier interrupt; the emulated engine has no such IRQ, so the tick calls
/// them after completing a channel submission.
const DISP_EVENT_CBS_LEN: usize = 8;
static mut DISP_EVENT_CBS: [DispEventCb; DISP_EVENT_CBS_LEN] = [DispEventCb {
    active: false,
    fired: false,
    client: 0,
    source: 0,
    handle: 0,
    func: 0,
    arg: 0,
    armed_va: 0,
    generation: 0,
}; 8];

/// Lock-free cancellation state for callbacks the GPU ring already owns.
static DISP_EVENT_GEN: AtomicU32 = AtomicU32::new(1);
static DISP_EVENT_ACTIVE: [AtomicBool; DISP_EVENT_CBS_LEN] =
    [const { AtomicBool::new(false) }; DISP_EVENT_CBS_LEN];
static DISP_EVENT_SLOT_GEN: [AtomicU32; DISP_EVENT_CBS_LEN] =
    [const { AtomicU32::new(0) }; DISP_EVENT_CBS_LEN];
/// Set while a queued callback still owes delivery; prevents slot reuse.
static DISP_EVENT_BUSY: [AtomicBool; DISP_EVENT_CBS_LEN] =
    [const { AtomicBool::new(false) }; DISP_EVENT_CBS_LEN];

/// True while storage slot `slot` still owns generation `generation`.
/// Marks a queued callback delivered (or cancelled), allowing slot reuse.
pub(crate) fn disp_event_cb_done(slot: u32, generation: u32) {
    let index = slot as usize;
    if index < DISP_EVENT_CBS_LEN
        && generation != 0
        && DISP_EVENT_SLOT_GEN[index].load(Ordering::Acquire) == generation
    {
        DISP_EVENT_BUSY[index].store(false, Ordering::Release);
    }
}

pub(crate) fn disp_event_cb_valid(slot: u32, generation: u32) -> bool {
    let index = slot as usize;
    if index >= DISP_EVENT_CBS_LEN || generation == 0 {
        return false;
    }
    DISP_EVENT_ACTIVE[index].load(Ordering::Acquire)
        && DISP_EVENT_SLOT_GEN[index].load(Ordering::Acquire) == generation
}

/// Records an `NV0005_ALLOC_PARAMETERS` kernel-callback-event allocation whose
/// parent is a display channel. `data` (+0x10 in the params) points at
/// `{ func, arg }` in kernel memory.
#[inline(never)]
unsafe fn handle_disp_event_alloc(nvos21: *mut u8) -> Option<u32> {
    unsafe {
        use nv_rs_core::gpu::display::display_channels::{
            NV_ERR_INVALID_ARGUMENT, NV_ERR_NO_MEMORY,
        };
        let client = *(nvos21 as *const u32);
        let parent = *(nvos21.add(0x04) as *const u32);
        let handle = *(nvos21.add(0x08) as *const u32);
        if !disp_mut().owns_channel_object_for(client, parent) {
            return None;
        }
        // RM handles are one namespace per client: an event may not share a
        // handle with a generic object, a channel object, or another event.
        let generic_duplicate = {
            let _node_guard = RmapiNodeLockGuard::acquire();
            crate::rmapi_node::query_object_gpu_id(client, handle).is_some()
        };
        if generic_duplicate
            || disp_mut().owns_channel_object_for(client, handle)
            || disp_has_event_handle(client, handle)
        {
            return Some(nv_rs_core::rmapi::status::INSERT_DUPLICATE_NAME.0);
        }
        let params = *(nvos21.add(0x10) as *const u64) as *const u8;
        if params.is_null() {
            return Some(NV_ERR_INVALID_ARGUMENT);
        }
        let data = ptr::read_unaligned(params.add(16) as *const u64);
        if data == 0 {
            return Some(NV_ERR_INVALID_ARGUMENT);
        }
        let func = ptr::read_unaligned(data as *const u64);
        let arg = ptr::read_unaligned((data as *const u64).add(1));
        if func == 0 {
            return Some(NV_ERR_INVALID_ARGUMENT);
        }
        let base = ptr::addr_of_mut!(DISP_EVENT_CBS) as *mut DispEventCb;
        let generation = DISP_EVENT_GEN.fetch_add(2, Ordering::AcqRel);
        let fresh = DispEventCb {
            active: true,
            fired: false,
            client,
            source: parent,
            handle,
            func,
            arg,
            armed_va: 0,
            generation,
        };
        let mut i = 0usize;
        while i < DISP_EVENT_CBS_LEN {
            if !ptr::read(base.add(i)).active
                && !DISP_EVENT_BUSY[i].load(Ordering::Acquire)
            {
                DISP_EVENT_SLOT_GEN[i].store(generation, Ordering::Release);
                DISP_EVENT_ACTIVE[i].store(true, Ordering::Release);
                ptr::write(base.add(i), fresh);
                return Some(NV_OK);
            }
            i += 1;
        }
        // No free intercept exists for NV01_EVENT objects, so a callback whose
        // flip already completed (fired) can never be released by NVKMS here.
        // Reclaim the first fired slot: its event was posted, the object is
        // gone in NVKMS's view, and the alternative is NV_ERR_NO_MEMORY after
        // 8 flips. A slot that has not fired is still owed its one event.
        i = 0;
        while i < DISP_EVENT_CBS_LEN {
            if ptr::read(base.add(i)).fired
                && !DISP_EVENT_BUSY[i].load(Ordering::Acquire)
            {
                DISP_EVENT_SLOT_GEN[i].store(generation, Ordering::Release);
                DISP_EVENT_ACTIVE[i].store(true, Ordering::Release);
                ptr::write(base.add(i), fresh);
                return Some(NV_OK);
            }
            i += 1;
        }
        Some(NV_ERR_NO_MEMORY)
    }
}

#[inline(never)]
unsafe fn try_handle_disp_alloc(nvos21: *mut u8) -> Option<u32> {
    unsafe {
        // The kernel RM_ALLOC block is the 0x30-byte NVOS64 layout (`_nv000645rm` ->
        // `_nv014199rm`, which writes its status at +0x28):
        // +0x00 hRoot, +0x04 hObjectParent, +0x08 hObjectNew, +0x0c hClass,
        // +0x10 pAllocParms (u64), +0x28 status (u32)
        let h_client = *(nvos21 as *const u32);
        let h_object_new = *(nvos21.add(0x08) as *const u32);
        let h_class = *(nvos21.add(0x0c) as *const u32);
        if h_class == 0x7e {
            return handle_disp_event_alloc(nvos21);
        }
        if !DisplayProfile::is_display_rm_class(h_class) {
            return None;
        }
        // RM handles are per-client across the whole object namespace. The
        // local display allocator only knows display slots, so reject a
        // display ALLOC whose handle the same client already owns in the
        // generic RM table; otherwise the client would hold two objects under
        // one handle and a later FREE would retire only the display one.
        // Strict lock order: nv_rs_rm_api_lock -> nv_rs_rmapi_lock.
        let h_parent = *(nvos21.add(0x04) as *const u32);
        let (duplicate, channel_gpu) = {
            let _node_guard = RmapiNodeLockGuard::acquire();
            (
                crate::rmapi_node::query_object_gpu_id(h_client, h_object_new).is_some(),
                crate::rmapi_node::query_object_gpu_id(h_client, h_parent)
                    .unwrap_or_else(|| ptr::read_volatile(ptr::addr_of!(DISP_GPU_ID))),
            )
        };
        if duplicate || disp_has_event_handle(h_client, h_object_new) {
            return Some(nv_rs_core::rmapi::status::INSERT_DUPLICATE_NAME.0);
        }
        let alloc_parms = *(nvos21.add(0x10) as *const u64) as *const u32;
        let instance = if alloc_parms.is_null() {
            0
        } else {
            ptr::read_unaligned(alloc_parms)
        };
        let window_mask = disp_mut().window_mask;
        let status = match disp_mut().alloc_object_for(h_client, h_object_new, h_class, instance, 0)
        {
            Ok(_) => {
                let _ = disp_mut().set_channel_gpu_for(
                    h_client,
                    h_object_new,
                    channel_gpu,
                );
                use nv_rs_core::gpu::display::display_channels::disp_channel_mem_size;
                if disp_channel_mem_size(h_class) == 0 {
                    NV_OK
                } else {
                    match display_channel_memory_alloc(h_class, window_mask, channel_gpu) {
                        Ok((kva, bus, size, token)) => {
                            match disp_mut().attach_channel_memory_for(
                                h_client,
                                h_object_new,
                                kva,
                                bus,
                                size,
                                token,
                            ) {
                                Ok(()) => {
                                    // The emulated path never binds the push buffer in
                                    // GSP-RM: the firmware is not the engine that fetches
                                    // it, so there is no firmware reference to release
                                    // when this slot is freed. The production display
                                    // path is GSP-native and does not create local slots.
                                    let _ = alloc_parms;
                                    NV_OK
                                }
                                Err(error) => {
                                    nv_rs_rmapi_os_free_pages(token);
                                    let _ = disp_mut().detach_object_for(h_client, h_object_new);
                                    error
                                }
                            }
                        }
                        // No backing means no valid map can ever be returned, so
                        // the object cannot be created.
                        Err(error) => {
                            let _ = disp_mut().detach_object_for(h_client, h_object_new);
                            error
                        }
                    }
                }
            }
            Err(e) => e,
        };
        Some(status)
    }
}

/// Handles `RM_MAP_MEMORY` (`NV_ESC_RM_MAP_MEMORY`, op `0x21`) for display channel
/// objects, which the display engine owns instead of the RM object table.
///
/// Kernel NVOS33 at `ops_cmd + 8` (`_nv003178kms`): +0x00 hClient, +0x04 hDevice,
/// +0x08 hMemory, +0x10 offset (u64), +0x18 length (u64), +0x20 linearAddress
/// (u64, reply), +0x28 status, +0x2c flags.
///
/// Returns `None` when the handle is not a display channel object, so the request
/// keeps going to the RM.
#[inline(never)]
unsafe fn try_handle_disp_map(ops_cmd: *mut u8) -> Option<u32> {
    unsafe {
        let nvos33 = ops_cmd.add(8);
        let h_client = *(nvos33 as *const u32);
        let h_memory = *(nvos33.add(0x08) as *const u32);
        if !disp_mut().owns_channel_object_for(h_client, h_memory) {
            return None;
        }
        let offset = *(nvos33.add(0x10) as *const u64);
        let length = *(nvos33.add(0x18) as *const u64);
        let status = match disp_mut().map_channel_memory_for(h_client, h_memory, offset, length) {
            // A display object with no CPU-mappable region (e.g. a handle NVKMS
            // reused for a context DMA after the display object was dropped):
            // fall through to the RM object table instead of failing the map.
            Err(error)
                if error == nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_STATE =>
            {
                return None;
            }
            Ok(address) => {
                *(nvos33.add(0x20) as *mut u64) = address;
                // The dispatcher normalizes the requested caching flags before the
                // call and the RM reports the resolved ones back (`map_memory`:
                // `map_flags_sent`, then `map_direct` for the kernel mapping).
                let sent = *(nvos33.add(0x2c) as *const u32);
                let flags = nv_rs_core::rmapi::memory::map_flags_sent(sent);
                *(nvos33.add(0x2c) as *mut u32) =
                    nv_rs_core::rmapi::memory::map_direct(flags).unwrap_or(flags);
                NV_OK
            }
            Err(error) => error,
        };
        *(nvos33.add(0x28) as *mut u32) = status;
        Some(status)
    }
}

/// Completion edges consumed by `disp_engine_service`, kept until the
/// callback ring accepts the matching event or the registration is freed.
const NO_EVENT_REGISTRATION: u32 = u32::MAX;
const PENDING_COMPLETIONS_LEN: usize = 64;
static mut PENDING_ACTIVE: [bool; PENDING_COMPLETIONS_LEN] = [false; PENDING_COMPLETIONS_LEN];
static mut PENDING_CLIENT: [u32; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_HANDLE: [u32; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_SEQ: [u64; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_ALLOC: [u64; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_OWNER: [u64; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_MEMORY: [u32; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_VA: [u64; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_MAP_GEN: [u64; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_EVENT_GEN: [u32; PENDING_COMPLETIONS_LEN] =
    [NO_EVENT_REGISTRATION; PENDING_COMPLETIONS_LEN];
static mut PENDING_GPU: [u32; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_ORDER: [u64; PENDING_COMPLETIONS_LEN] = [0; PENDING_COMPLETIONS_LEN];
static mut PENDING_NEXT_ORDER: u64 = 0;

/// Notification slot mask and word offset for a consumed channel slot.
/// EVO engines have two wait words (0 and 4); NvDisplay has slots 1..=16.
fn notify_slot(
    family: nv_rs_core::gpu::chip_arch::ArchFamily,
    channel_slot: u32,
) -> Option<(u32, u64)> {
    use nv_rs_core::gpu::chip_arch::ArchFamily;
    match family {
        ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal => match channel_slot {
            0 => Some((1, 0)),
            1 => Some((2, 0x10)),
            _ => None,
        },
        _ => {
            let slot = channel_slot + 1;
            if slot <= nv_rs_core::gpu::display_maps::NOTIFY_SLOT_MAX as u32 {
                Some((
                    1u32 << slot,
                    u64::from(slot) * nv_rs_core::gpu::display_maps::NOTIFY_SLOT_STRIDE,
                ))
            } else {
                None
            }
        }
    }
}

unsafe fn any_pending_completion() -> bool {
    unsafe {
        let mut i = 0usize;
        while i < PENDING_COMPLETIONS_LEN {
            if PENDING_ACTIVE[i] {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// The registration generation that owns `(client, source)`, or
/// [`NO_EVENT_REGISTRATION`] when none exists. An edge with no registration at
/// consumption time is not later delivered to a registration that appears (or
/// is replaced) after the push.
unsafe fn pending_event_generation(client: u32, handle: u32) -> u32 {
    unsafe {
        let base = ptr::addr_of!(DISP_EVENT_CBS) as *const DispEventCb;
        let mut i = 0usize;
        while i < DISP_EVENT_CBS_LEN {
            let cb = ptr::read(base.add(i));
            if cb.active && !cb.fired && cb.client == client && cb.source == handle {
                return cb.generation;
            }
            i += 1;
        }
        NO_EVENT_REGISTRATION
    }
}

/// Adds one completion edge to a fixed-slot table. When the table is full the
/// channel's own oldest edge is overwritten first, so a burst keeps its newest
/// completion; a superseded edge (its generation already advanced) is
/// reclaimed before a quiet channel's only edge is evicted. No array
/// shift/copy is used (kernel gate).
unsafe fn note_pending_completion(
    client: u32,
    handle: u32,
    seq: u64,
    alloc_seq: u64,
    owner: u64,
    memory: u32,
    va: u64,
    map_gen: u64,
    gpu: u32,
) {
    unsafe {
        let mut i = 0usize;
        let mut free = None;
        let mut oldest = None;
        let mut oldest_order = u64::MAX;
        let mut oldest_same = None;
        let mut oldest_same_order = u64::MAX;
        let mut stale = None;
        let mut stale_order = u64::MAX;
        while i < PENDING_COMPLETIONS_LEN {
            if PENDING_ACTIVE[i] {
                if PENDING_CLIENT[i] == client
                    && PENDING_HANDLE[i] == handle
                    && PENDING_SEQ[i] == seq
                    && PENDING_ALLOC[i] == alloc_seq
                {
                    if va != 0 && PENDING_VA[i] == 0 {
                        PENDING_OWNER[i] = owner;
                        PENDING_MEMORY[i] = memory;
                        PENDING_VA[i] = va;
                        PENDING_MAP_GEN[i] = map_gen;
                    }
                    if PENDING_EVENT_GEN[i] == NO_EVENT_REGISTRATION {
                        PENDING_EVENT_GEN[i] = pending_event_generation(client, handle);
                    }
                    PENDING_GPU[i] = gpu;
                    return;
                }
                if PENDING_ORDER[i] < oldest_order {
                    oldest_order = PENDING_ORDER[i];
                    oldest = Some(i);
                }
                if PENDING_CLIENT[i] == client
                    && PENDING_HANDLE[i] == handle
                    && PENDING_ORDER[i] < oldest_same_order
                {
                    oldest_same_order = PENDING_ORDER[i];
                    oldest_same = Some(i);
                }
                let live = disp_mut()
                    .channel_object_for(PENDING_CLIENT[i], PENDING_HANDLE[i])
                    .map(|s| s.alloc_seq);
                if live != Some(PENDING_ALLOC[i])
                    || disp_mut().kick_generation_for(
                        PENDING_CLIENT[i],
                        PENDING_HANDLE[i],
                    ) != Some(PENDING_SEQ[i])
                {
                    if PENDING_ORDER[i] < stale_order {
                        stale_order = PENDING_ORDER[i];
                        stale = Some(i);
                    }
                }
            } else if free.is_none() {
                free = Some(i);
            }
            i += 1;
        }
        // Prefer a free slot; when full, collapse this channel's oldest edge,
        // then reclaim an edge its own channel has already superseded, and
        // only then evict the globally oldest completion.
        let Some(slot) = free.or(oldest_same).or(stale).or(oldest) else {
            return;
        };
        PENDING_ACTIVE[slot] = true;
        PENDING_CLIENT[slot] = client;
        PENDING_HANDLE[slot] = handle;
        PENDING_SEQ[slot] = seq;
        PENDING_ALLOC[slot] = alloc_seq;
        PENDING_OWNER[slot] = owner;
        PENDING_MEMORY[slot] = memory;
        PENDING_VA[slot] = va;
        PENDING_MAP_GEN[slot] = map_gen;
        PENDING_EVENT_GEN[slot] = pending_event_generation(client, handle);
        PENDING_GPU[slot] = gpu;
        PENDING_ORDER[slot] = PENDING_NEXT_ORDER;
        PENDING_NEXT_ORDER = PENDING_NEXT_ORDER.wrapping_add(1);
    }
}

/// Retires callback registrations on event free, parent-channel free or
/// client-root teardown.
unsafe fn retire_disp_event_cbs(client: u32, handle: u32, all_for_client: bool) -> usize {
    unsafe {
        let base = ptr::addr_of_mut!(DISP_EVENT_CBS) as *mut DispEventCb;
        let mut retired = 0usize;
        let mut i = 0usize;
        while i < DISP_EVENT_CBS_LEN {
            let cb = ptr::read(base.add(i));
            if cb.active
                && cb.client == client
                && (all_for_client || cb.handle == handle || cb.source == handle)
            {
                DISP_EVENT_ACTIVE[i].store(false, Ordering::Release);
                let mut empty = ptr::read(base.add(i));
                empty.active = false;
                empty.fired = false;
                ptr::write(base.add(i), empty);
                retired += 1;
            }
            i += 1;
        }
        retired
    }
}

/// Per-GPU display & memory-layout capabilities exposed to standalone
/// `nvidia_rs_modeset.ko` and `nvidia_rs_drm.ko` (matching 580.178.04 DRM/KAPI).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NvRsKmsGpuCaps {
    pub gpu_id: u32,
    pub boot0: u32,
    pub arch_family: u32,
    pub display_present: u8,
    pub is_gsp_rm: u8,
    pub max_heads: u8,
    pub max_sors: u8,
    pub max_windows: u8,
    pub generic_page_kind: u8,
    pub page_kind_generation: u8,
    pub sector_layout: u8,
    pub disp_class: u32,
    pub sf_user_class: u32,
    pub core_channel_class: u32,
    pub window_channel_class: u32,
    pub window_imm_channel_class: u32,
    pub cursor_channel_class: u32,
    pub reserved: u32,
    pub bar0_phys: u64,
    pub bar0_size: u64,
    pub bar1_phys: u64,
    pub bar1_size: u64,
    pub os_device_ptr: usize,
}

#[inline(always)]
fn has_live_gsp_display() -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        crate::ga10x::any_active() || crate::gsp_bringup::any_active_session()
    }
    #[cfg(nv_rs_edu_guest)]
    {
        false
    }
}

/// Queries live display, class, BAR, and tiling capabilities for `gpu_id`.
/// Returns `0` on success, `-19` (`-ENODEV`) if `gpu_id` is unknown, or `-22` (`-EINVAL`).
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_query_gpu_caps(
    gpu_id: u32,
    out: *mut NvRsKmsGpuCaps,
) -> i32 {
    unsafe {
        if out.is_null() {
            return -22;
        }
        let _guard = LockGuard::acquire();
        let Some(info) = reg_mut().gpu_info(gpu_id) else {
            return -19;
        };
        let hw_facts = {
            let _node_guard = RmapiNodeLockGuard::acquire();
            crate::rmapi_node::query_gpu_hw_facts(gpu_id)
        };
        let Some((boot0, opt_display_fuse, bar0, bar0_size, bar1, bar1_size, uses_gsp)) = hw_facts
        else {
            return -19;
        };
        use nv_rs_core::gpu::chip_arch::ArchFamily;
        let arch_id = (boot0 >> 20) & 0x1ff;
        let boot42_impl = (boot0 >> 20) & 0xf;
        let family = arch_family_from_boot0(boot0);
        let prof = DisplayProfile::for_chip(family, boot42_impl);
        let is_turing_plus = matches!(
            family,
            ArchFamily::Turing
                | ArchFamily::Ampere
                | ArchFamily::Hopper
                | ArchFamily::Ada
                | ArchFamily::Blackwell1
                | ArchFamily::Blackwell2
                | ArchFamily::Rubin
        );
        // Turing+ desktop GOB page kind is 0x06 (generation 2, sector_layout 1); Maxwell–Volta is 0xfe (generation 0).
        let (generic_page_kind, page_kind_generation) = if is_turing_plus {
            (0x06u8, 2u8)
        } else {
            (0xfeu8, 0u8)
        };
        let display_present = u8::from((opt_display_fuse & 1) == 0);
        *out = NvRsKmsGpuCaps {
            gpu_id,
            boot0,
            arch_family: arch_id,
            display_present,
            is_gsp_rm: u8::from(uses_gsp || is_turing_plus),
            max_heads: prof.max_heads,
            max_sors: prof.max_sors,
            max_windows: prof.max_windows,
            generic_page_kind,
            page_kind_generation,
            sector_layout: 1,
            disp_class: prof.disp_class,
            sf_user_class: prof.sf_user_class,
            core_channel_class: prof.core_channel_class,
            window_channel_class: prof.window_channel_class,
            window_imm_channel_class: prof.window_imm_channel_class,
            cursor_channel_class: prof.cursor_channel_class,
            reserved: 0,
            bar0_phys: bar0,
            bar0_size,
            bar1_phys: bar1,
            bar1_size,
            os_device_ptr: info.os_device_ptr,
        };
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_op(
    _sp: *mut core::ffi::c_void,
    ops_cmd: *mut core::ffi::c_void,
) {
    unsafe {
        if ops_cmd.is_null() {
            return;
        }
        let guard = LockGuard::acquire();
        let op_raw = *(ops_cmd as *const u32);
        // `NVOS61_PARAMETERS` (`0x3d` = `Nv04AddVblankCallbackKernel`): handle directly
        // for both GSP-RM and non-GSP GPUs so stock `nvidia-modeset.ko` receives real VBLANKs.
        if op_raw == RmKernelOp::Nvos61 as u32 {
            handle_nvos61_vblank_cb((ops_cmd as *mut u8).add(8), guard);
            return;
        }
        let _guard = guard;
        // Set when this op frees the RM client root; the client's local display
        // slots must be retired after the generic free succeeds.
        let mut retire_client = 0u32;
        // The display engine runs independently of the RM. Publish any PUT the
        // CPU has written into a channel page before this operation inspects or
        // reports engine state.
        disp_engine_service();
        // With GSP-RM live, upstream routes display to the real RM (an experimental
        // path; its NVC67E alloc times out with NV_ERR_TIMEOUT, measured 2026-12-05).
        // `disp_emu=1` (diagnostic; default 0) keeps the emulated interceptors authoritative, which
        // is the path bring-up rounds 2-25 validated; `disp_emu=0` selects GSP-native.
        if !has_live_gsp_display()
            || display_emu_authoritative()
            || disp_op_owned_locally(op_raw, ops_cmd as *mut u8)
        {
            match RmKernelOp::from_u32(op_raw) {
                Some(RmKernelOp::Control) => {
                    // NVOS54_PARAMETERS at ops_cmd + 8:
                    // +0x00 hClient, +0x04 hObject, +0x08 cmd, +0x0c flags,
                    // +0x10 params (u64), +0x18 paramsSize (u32), +0x1c status (u32)
                    let nvos54 = (ops_cmd as *mut u8).add(8);
                    let cmd = *(nvos54.add(0x08) as *const u32);
                    let params_ptr = *(nvos54.add(0x10) as *const u64) as *mut u8;
                    let params_size = *(nvos54.add(0x18) as *const u32);
                    if let Some(status) = try_handle_dev_classlist(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_gpu_engines(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_disp_probe(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_disp_power(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) =
                        try_handle_base_display_class(cmd, params_ptr, params_size)
                    {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) =
                        try_handle_imp_is_mode_possible(cmd, params_ptr, params_size)
                    {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_ctxdma_notify(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_display_caps(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_display_available(cmd, params_ptr, params_size)
                    {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_bus_info(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_disp_channel_idle(cmd, params_ptr, params_size)
                    {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                    if let Some(status) = try_handle_disp_ctrl(cmd, params_ptr, params_size) {
                        *(nvos54.add(0x1c) as *mut u32) = status;
                        return;
                    }
                }
                Some(RmKernelOp::Alloc) => {
                    let nvos21 = (ops_cmd as *mut u8).add(8);
                    if let Some(status) = try_handle_disp_alloc(nvos21) {
                        *(nvos21.add(0x28) as *mut u32) = status;
                        return;
                    }
                    // The generic allocator only sees its own table. A generic
                    // allocation to a handle a display object already owns
                    // would create a second object under one handle; answer
                    // the same way the generic duplicate check does.
                    let h_client = *(nvos21 as *const u32);
                    let h_object_new = *(nvos21.add(0x08) as *const u32);
                    if disp_mut().owns_channel_object_for(h_client, h_object_new)
                        || disp_has_event_handle(h_client, h_object_new)
                    {
                        *(nvos21.add(0x28) as *mut u32) =
                            nv_rs_core::rmapi::status::INSERT_DUPLICATE_NAME.0;
                        return;
                    }
                }
                Some(RmKernelOp::DupObject) => {
                    // NVOS55_PARAMETERS at ops_cmd + 8:
                    // +0x00 hClient, +0x08 hObject, +0x18 status. A duplicate
                    // into a handle a display object owns is the same collision.
                    let nvos55 = (ops_cmd as *mut u8).add(8);
                    let h_client = *(nvos55 as *const u32);
                    let h_object = *(nvos55.add(0x08) as *const u32);
                    if disp_mut().owns_channel_object_for(h_client, h_object) {
                        *(nvos55.add(0x18) as *mut u32) =
                            nv_rs_core::rmapi::status::INSERT_DUPLICATE_NAME.0;
                        return;
                    }
                }
                Some(RmKernelOp::Free) => {
                    // NVOS00_PARAMETERS at ops_cmd + 8:
                    // +0x00 hRoot, +0x04 hObjectParent, +0x08 hObjectOld, +0x0c status
                    let nvos00 = (ops_cmd as *mut u8).add(8);
                    let h_client = *(nvos00 as *const u32);
                    let h_object_old = *(nvos00.add(0x08) as *const u32);
                    // `kms_close_device` frees the client root (hOld == hClient),
                    // not each display child. Remember the teardown so the
                    // client's slots do not leak after a successful free.
                    if h_client != 0 && h_object_old == h_client {
                        retire_client = h_client;
                    }
                    // Event free, or the parent channel free, retires its
                    // registrations; the completion queue no longer has a
                    // target for them.
                    let retired_events =
                        retire_disp_event_cbs(h_client, h_object_old, false);
                    if let Some(slot) = disp_mut().detach_object_for(h_client, h_object_old) {
                        if slot.mem_alloc != 0 {
                            // The backing made in `try_handle_disp_alloc`; nothing else
                            // holds the token.
                            nv_rs_rmapi_os_free_pages(slot.mem_alloc);
                        }
                        *(nvos00.add(0x0c) as *mut u32) = NV_OK;
                        return;
                    }
                    // A locally registered event has no generic-RM object; the
                    // local retirement above is the whole free.
                    if retired_events != 0 && h_object_old != h_client {
                        *(nvos00.add(0x0c) as *mut u32) = NV_OK;
                        return;
                    }
                }
                Some(RmKernelOp::MapMemory) => {
                    if try_handle_disp_map(ops_cmd as *mut u8).is_some() {
                        return;
                    }
                }
                Some(RmKernelOp::UnmapMemory) => {
                    // Kernel NVOS34 at `ops_cmd + 8` (`_nv003180kms`):
                    // +0x00 hClient, +0x04 hDevice, +0x08 hMemory, +0x18 status.
                    // The address is the channel object's own page and stays reserved
                    // until the object is freed, so dropping the mapping only has to
                    // report success.
                    let nvos34 = (ops_cmd as *mut u8).add(8);
                    let h_client = *(nvos34 as *const u32);
                    let h_memory = *(nvos34.add(0x08) as *const u32);
                    if disp_mut().owns_channel_object_for(h_client, h_memory) {
                        *(nvos34.add(0x18) as *mut u32) = NV_OK;
                        return;
                    }
                }
                _ => {}
            }
        }
        // Strict lock order: nv_rs_rm_api_lock (`_guard`) -> nv_rs_rmapi_lock (`_node_guard`).
        let _node_guard = RmapiNodeLockGuard::acquire();
        crate::rmapi_node::execute_kernel_rmapi_op(ops_cmd);
        drop(_node_guard);
        if retire_client != 0
            && ptr::read_unaligned((ops_cmd as *const u8).add(0x14) as *const u32) == NV_OK
        {
            // The client root is gone: retire its local display slots. Return
            // any backing token to the release owner (chunked to keep the
            // frame small).
            let _ = retire_disp_event_cbs(retire_client, 0, true);
            forget_client_kernel_mappings(retire_client);
            let mut tokens = [0u64; 8];
            loop {
                let n = disp_mut().take_client_memory_chunk(retire_client, &mut tokens);
                if n == 0 {
                    break;
                }
                let mut i = 0usize;
                while i < n {
                    if tokens[i] != 0 {
                        nv_rs_rmapi_os_free_pages(tokens[i]);
                    }
                    i += 1;
                }
            }
        }
    }
}

/// Contiguous VRAM scanout buffer descriptor returned by [`nv_rs_modeset_vram_alloc`].
/// Layout matches `struct nv_rs_modeset_vram_alloc` in `nv_rs_kms_abi.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NvRsModesetVramAlloc {
    pub vram_offset: u64,
    pub bar1_phys: u64,
    pub size: u64,
    pub token: u64,
    pub pte_kind: u8,
    pub bar1_mappable: u8,
    pub pad: [u8; 6],
}

/// Allocates a contiguous VRAM scanout buffer out of `ControlNode.classes.memory` on `gpu_id`.
///
/// `flags & 1 != 0` (`BAR1_MAPPABLE`) constrains the allocation to the BAR1-mapped window.
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_vram_alloc(
    gpu_id: u32,
    size: u64,
    align: u64,
    flags: u32,
    out: *mut NvRsModesetVramAlloc,
) -> i32 {
    unsafe {
        if out.is_null() {
            return -22;
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            let _guard = LockGuard::acquire();
            let _node_guard = RmapiNodeLockGuard::acquire();
            crate::rmapi_node::modeset_vram_alloc(gpu_id, size, align, flags, &mut *out)
        }
        #[cfg(nv_rs_edu_guest)]
        {
            let _ = (gpu_id, flags);
            *out = NvRsModesetVramAlloc {
                vram_offset: 0,
                bar1_phys: 0,
                size: 0,
                token: 0,
                pte_kind: 0,
                bar1_mappable: 0,
                pad: [0; 6],
            };
            if size == 0 || (align != 0 && !align.is_power_of_two()) {
                return -22;
            }
            -19 // -ENODEV
        }
    }
}

/// Frees a VRAM scanout buffer previously allocated via [`nv_rs_modeset_vram_alloc`].
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_vram_free(gpu_id: u32, token: u64) {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let _guard = LockGuard::acquire();
        let _node_guard = RmapiNodeLockGuard::acquire();
        crate::rmapi_node::modeset_vram_free(gpu_id, token);
    }
    #[cfg(nv_rs_edu_guest)]
    let _ = (gpu_id, token);
}

/// Resolves the BAR1 physical address for `[vram_offset, vram_offset + size)` on `gpu_id`.
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_vram_bar1_info(
    gpu_id: u32,
    vram_offset: u64,
    size: u64,
    out_bar1_phys: *mut u64,
) -> i32 {
    unsafe {
        if out_bar1_phys.is_null() {
            return -22;
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            let _guard = LockGuard::acquire();
            let _node_guard = RmapiNodeLockGuard::acquire();
            crate::rmapi_node::modeset_vram_bar1_info(
                gpu_id,
                vram_offset,
                size,
                &mut *out_bar1_phys,
            )
        }
        #[cfg(nv_rs_edu_guest)]
        {
            let _ = gpu_id;
            *out_bar1_phys = 0;
            if size == 0 || vram_offset.checked_add(size).is_none() {
                return -22;
            }
            -19 // -ENODEV
        }
    }
}

/// Queries backing VRAM/BAR1/pte_kind metadata for an RM memory handle owned by `h_client`
/// (e.g. imported via `0x00003d06` or allocated via `0x0040`) so `nvidia_rs_modeset.ko` can
/// bind host-side `NV01_CONTEXT_DMA` descriptors on Ada/Ampere display channels.
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_query_rm_mem(
    h_client: u32,
    h_memory: u32,
    out: *mut NvRsModesetVramAlloc,
) -> i32 {
    unsafe {
        if out.is_null() {
            return -22;
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            let _guard = LockGuard::acquire();
            let _node_guard = RmapiNodeLockGuard::acquire();
            crate::rmapi_node::query_modeset_rm_mem(h_client, h_memory, &mut *out)
        }
        #[cfg(nv_rs_edu_guest)]
        {
            let _ = (h_client, h_memory);
            *out = NvRsModesetVramAlloc::default();
            -19
        }
    }
}

/// Registers a VRAM or DMA-coherent display memory handle with GSP-RM when active.
/// Returns `NV_OK` (`0`) on success or `0x56` (`NV_ERR_NOT_SUPPORTED`) when no GSP-RM GPU is active.
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nv_rs_modeset_gsp_register_mem(
    gpu_id: u32,
    h_client: u32,
    h_device: u32,
    h_memory: u32,
    h_class: u32,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
    flags: u32,
) -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let _guard = LockGuard::acquire();
        let _node_guard = RmapiNodeLockGuard::acquire();
        let rc = crate::gsp_route::modeset_gsp_register_mem(
            gpu_id, h_client, h_device, h_memory, h_class, phys_addr, size, pte_kind, flags,
        );
        if rc == 0 && (h_class == 0 || h_class == 0x0040) {
            let _ = crate::rmapi_node::register_modeset_video_mem(
                h_client,
                h_device,
                h_memory,
                gpu_id,
                phys_addr,
                size,
                pte_kind as u8,
            );
        }
        rc
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (
            gpu_id, h_client, h_device, h_memory, h_class, phys_addr, size, pte_kind, flags,
        );
        0x56
    }
}

/// Allocates an `NV01_CONTEXT_DMA` (`0x0002`) handle on GSP-RM when active.
/// Returns `NV_OK` (`0`) on success or `0x56` (`NV_ERR_NOT_SUPPORTED`) when no GSP-RM GPU is active.
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nv_rs_modeset_gsp_alloc_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_device: u32,
    h_subdevice: u32,
    h_ctxdma: u32,
    h_memory: u32,
    flags: u32,
    offset: u64,
    limit: u64,
) -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let _guard = LockGuard::acquire();
        let _node_guard = RmapiNodeLockGuard::acquire();
        crate::gsp_route::modeset_gsp_alloc_ctxdma(
            gpu_id,
            h_client,
            h_device,
            h_subdevice,
            h_ctxdma,
            h_memory,
            flags,
            offset,
            limit,
        )
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (
            gpu_id,
            h_client,
            h_device,
            h_subdevice,
            h_ctxdma,
            h_memory,
            flags,
            offset,
            limit,
        );
        0x56
    }
}

/// Binds an allocated `NV01_CONTEXT_DMA` handle to display channel `h_channel` on GSP-RM when active.
/// Returns `NV_OK` (`0`) on success or `0x56` (`NV_ERR_NOT_SUPPORTED`) when no GSP-RM GPU is active.
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_gsp_bind_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let _guard = LockGuard::acquire();
        let _node_guard = RmapiNodeLockGuard::acquire();
        crate::gsp_route::modeset_gsp_bind_ctxdma(gpu_id, h_client, h_channel, h_ctxdma)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, h_client, h_channel, h_ctxdma);
        0x56
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_set_callbacks(cb: *const NvModesetCallbacks) -> i32 {
    unsafe {
        let _guard = LockGuard::acquire();
        let val = if cb.is_null() { None } else { Some(*cb) };
        reg_mut().set_callbacks(val)
    }
}

unsafe fn publish_modeset_version_cstr(ver: &[u8]) -> usize {
    unsafe {
        let len = ver.len().min(63);
        let dst = ptr::addr_of_mut!(MODESET_VERSION_CSTR).cast::<u8>();
        let mut i = 0usize;
        while i < len {
            ptr::write_volatile(dst.add(i), ver[i]);
            i += 1;
        }
        ptr::write_volatile(dst.add(len), 0);
        dst as usize
    }
}

/// Fills `nvidia_modeset_rm_ops_t` after validating `version_string` against the exact
/// in-kernel callback ABI implemented by this table (`NV_MODESET_VERSION_STRING`).
///
/// Permissive userspace RMAPI negotiation (`strict_version_check=0`) intentionally does NOT
/// relax this kernel-to-kernel callback handshake: newer `nvidia-modeset.ko` releases (e.g.
/// 610+/620+) declare incompatible `open_gpu`/`close_gpu` signatures (`reset_aware` arg) that
/// this 580-ABI table does not implement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_get_rm_ops(rm_ops: *mut NvModesetRmOps) -> u32 {
    unsafe {
        if rm_ops.is_null() {
            return NvStatus(0x1f).0; // NV_ERR_INVALID_ARGUMENT
        }
        let ver_ptr = (*rm_ops).version_string as *const u8;
        if ver_ptr.is_null() {
            return NvStatus(0x1f).0;
        }
        let mut caller = [0u8; 64];
        let mut caller_len = 0usize;
        let mut found_nul = false;
        while caller_len < caller.len() {
            let b = *ver_ptr.add(caller_len);
            caller[caller_len] = b;
            if b == 0 {
                found_nul = true;
                break;
            }
            caller_len += 1;
        }
        // The R580 branch keeps the same `nvidia_modeset_rm_ops_t` layout across patch
        // releases. The authoritative version is the module-configured
        // `driver_version=` value; only a configured 580.x version is accepted, so
        // incompatible 610+/620+ `open_gpu` ABIs remain rejected.
        let _guard = LockGuard::acquire();
        // Honor the module-configured 580.x driver_version (e.g. `driver_version=580.196.07`
        // for Ubuntu 580-open stock `nvidia-modeset.ko`), while strictly enforcing the 580.x
        // ABI branch (`"580."` prefix) so incompatible 610+/620+ `open_gpu` ABIs remain rejected.
        let mut cfg_ver = [0u8; 64];
        let cfg_len = {
            let _ver_guard = crate::rmapi_node::VersionLockGuard::acquire();
            nv_rs_core::rmapi::client::copy_configured_driver_version(&mut cfg_ver)
        };
        let expected: &[u8] = if cfg_len >= 4
            && cfg_ver[0] == b'5'
            && cfg_ver[1] == b'8'
            && cfg_ver[2] == b'0'
            && cfg_ver[3] == b'.'
        {
            &cfg_ver[..cfg_len]
        } else {
            NV_MODESET_VERSION_STRING.as_bytes()
        };
        let mut matched = found_nul && caller_len == expected.len();
        if matched {
            let mut i = 0usize;
            while i < caller_len {
                if core::hint::black_box(caller[i]) != expected[i] {
                    matched = false;
                    break;
                }
                i += 1;
            }
        }
        (*rm_ops).version_string = publish_modeset_version_cstr(expected);
        if !matched {
            return NvStatus(0xffff).0; // NV_ERR_GENERIC (matches nv-modeset-interface.c)
        }
        (*rm_ops).system_info = NvModesetSystemInfo {
            allow_write_combining: 1,
        };
        (*rm_ops).alloc_stack = nv_rs_modeset_alloc_stack as *const () as usize;
        (*rm_ops).free_stack = nv_rs_modeset_free_stack as *const () as usize;
        (*rm_ops).enumerate_gpus = nv_rs_modeset_enumerate_gpus as *const () as usize;
        (*rm_ops).open_gpu = nv_rs_modeset_open_gpu as *const () as usize;
        (*rm_ops).close_gpu = nv_rs_modeset_close_gpu as *const () as usize;
        (*rm_ops).op = nv_rs_modeset_op as *const () as usize;
        (*rm_ops).set_callbacks = nv_rs_modeset_set_callbacks as *const () as usize;
        0
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: returns the exact 580.178.04
/// `paramsSize` for `cmd` (0 if out of range).
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_param_size_580(cmd: u32) -> u32 {
    nv_rs_core::nvkms::param_size_580(cmd)
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_ALLOC_DEVICE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_alloc_device(
    address: u64,
    size: u32,
    rm_device_id: u32,
    mig_device: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_alloc_device(address, size, rm_device_id, mig_device) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_DECLARE_EVENT_INTEREST`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_event_interest(address: u64, size: u32, mask: u32) -> i32 {
    match nv_rs_core::nvkms::validate_event_interest(address, size, mask) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_ALLOC_SWAP_GROUP`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_validate_alloc_swap_group(
    address: u64,
    size: u32,
    head_masks: *const u32,
) -> i32 {
    if head_masks.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let mut masks = [0u32; 8];
    let mut i = 0;
    while i < 8 {
        masks[i] = unsafe { *head_masks.add(i) };
        i += 1;
    }
    match nv_rs_core::nvkms::validate_alloc_swap_group(address, size, &masks) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Global NVKMS exclusive display ownership table; caller (`nvidia_rs_modeset.c`)
/// serializes all mutations under `nv_rs_modeset_owner_lock`.
static mut NVKMS_OWNERSHIP: nv_rs_core::nvkms::OwnershipTable =
    nv_rs_core::nvkms::OwnershipTable::new();

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_FREE_DEVICE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_free_device(
    address: u64,
    size: u32,
    device_handle: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_free_device(address, size, device_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_QUERY_DISP`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_disp(
    address: u64,
    size: u32,
    device_exists: u8,
    disp_handle: u32,
    num_disps: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_query_disp(
        address,
        size,
        device_exists != 0,
        disp_handle,
        num_disps,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_cursor_image(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_cursor_image(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_move_cursor(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_move_cursor(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_lut(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_lut(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_check_lut_notifier(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_check_lut_notifier(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_idle_base_channel(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head_mask: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_idle_base_channel(
        address,
        size,
        device_handle,
        disp_handle,
        head_mask,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_declare_dynamic_dpy_interest(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_declare_dynamic_dpy_interest(
        address,
        size,
        device_handle,
        disp_handle,
        dpy_id,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_grant_permissions(
    address: u64,
    size: u32,
    device_handle: u32,
    fd: i32,
    perm_type: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_grant_permissions(address, size, device_handle, fd, perm_type)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_acquire_permissions(
    address: u64,
    size: u32,
    device_handle: u32,
    fd: i32,
) -> i32 {
    nv_rs_core::nvkms::validate_acquire_permissions(address, size, device_handle, fd)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_revoke_permissions(
    address: u64,
    size: u32,
    device_handle: u32,
    perm_type: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_revoke_permissions(address, size, device_handle, perm_type)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_dpy_crc32(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_query_dpy_crc32(address, size, device_handle, disp_handle, dpy_id)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_join_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_join_swap_group(address, size, device_handle, swap_group_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_leave_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_leave_swap_group(address, size, device_handle, swap_group_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_swap_group_clip_list(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
    n_clip_rects: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_swap_group_clip_list(
        address,
        size,
        device_handle,
        swap_group_handle,
        n_clip_rects,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_enable_vblank_sync_object(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_enable_vblank_sync_object(
        address,
        size,
        device_handle,
        disp_handle,
        head,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_disable_vblank_sync_object(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_disable_vblank_sync_object(
        address,
        size,
        device_handle,
        disp_handle,
        head,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_notify_vblank(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_notify_vblank(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_connector_static_data(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    connector_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_query_connector_static_data(
        address,
        size,
        device_handle,
        disp_handle,
        connector_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_connector_dynamic_data(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    connector_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_query_connector_dynamic_data(
        address,
        size,
        device_handle,
        disp_handle,
        connector_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_dpy_static_data(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_query_dpy_static_data(
        address,
        size,
        device_handle,
        disp_handle,
        dpy_id,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_dpy_dynamic_data(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_query_dpy_dynamic_data(
        address,
        size,
        device_handle,
        disp_handle,
        dpy_id,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_mode_index(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_mode_index(address, size, device_handle, disp_handle, dpy_id)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_mode(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_mode(address, size, device_handle, disp_handle, dpy_id)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_mode(
    address: u64,
    size: u32,
    device_handle: u32,
    requested_disps_bitmask: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_mode(address, size, device_handle, requested_disps_bitmask)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_flip(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_flip(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_dpy_attribute(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_dpy_attribute(address, size, device_handle, disp_handle, dpy_id)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_dpy_attribute(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_dpy_attribute(address, size, device_handle, disp_handle, dpy_id)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_dpy_attribute_valid_values(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    dpy_id: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_dpy_attribute_valid_values(
        address,
        size,
        device_handle,
        disp_handle,
        dpy_id,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_disp_attribute(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_disp_attribute(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_disp_attribute(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_disp_attribute(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_disp_attribute_valid_values(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_disp_attribute_valid_values(
        address,
        size,
        device_handle,
        disp_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_framelock_attribute(
    address: u64,
    size: u32,
    framelock_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_framelock_attribute(address, size, framelock_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_framelock_attribute(
    address: u64,
    size: u32,
    framelock_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_framelock_attribute(address, size, framelock_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_framelock_attr_valid_values(
    address: u64,
    size: u32,
    framelock_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_framelock_attribute_valid_values(
        address,
        size,
        framelock_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_clear_unicast_event(
    address: u64,
    size: u32,
    event_fd: i32,
) -> i32 {
    nv_rs_core::nvkms::validate_clear_unicast_event(address, size, event_fd)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_3dvision_dongle_param_bytes(
        address,
        size,
        device_handle,
        disp_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_3dvision_aegis_params(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_3dvision_aegis_params(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_layer_position(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_layer_position(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_register_deferred_request_fifo(
    address: u64,
    size: u32,
    device_handle: u32,
    surface_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_register_deferred_request_fifo(
        address,
        size,
        device_handle,
        surface_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_unregister_deferred_request_fifo(
    address: u64,
    size: u32,
    device_handle: u32,
    fifo_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_unregister_deferred_request_fifo(
        address,
        size,
        device_handle,
        fifo_handle,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_grant_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
    fd: i32,
) -> i32 {
    nv_rs_core::nvkms::validate_grant_swap_group(
        address,
        size,
        device_handle,
        swap_group_handle,
        fd,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_acquire_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    fd: i32,
) -> i32 {
    nv_rs_core::nvkms::validate_acquire_swap_group(address, size, device_handle, fd)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_release_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_release_swap_group(address, size, device_handle, swap_group_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_switch_mux(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_switch_mux(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_mux_state(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_get_mux_state(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_set_fliplock_group(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_set_fliplock_group(address, size, device_handle, disp_handle, head)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_enable_vblank_sem_control(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_enable_vblank_sem_control(
        address,
        size,
        device_handle,
        disp_handle,
        head,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_disable_vblank_sem_control(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
    head: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_disable_vblank_sem_control(
        address,
        size,
        device_handle,
        disp_handle,
        head,
    )
    .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_accel_vblank_sem_controls(
    address: u64,
    size: u32,
    device_handle: u32,
    disp_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_accel_vblank_sem_controls(address, size, device_handle, disp_handle)
        .map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_580_cmd_63(
    address: u64,
    size: u32,
    device_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_580_cmd_63(address, size, device_handle).map_or_else(|e| e, |()| 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_580_cmd_64(
    address: u64,
    size: u32,
    device_handle: u32,
) -> i32 {
    nv_rs_core::nvkms::validate_580_cmd_64(address, size, device_handle).map_or_else(|e| e, |()| 0)
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_QUERY_FRAMELOCK`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_framelock(
    address: u64,
    size: u32,
    framelock_handle: u32,
    num_framelocks: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_query_framelock(
        address,
        size,
        framelock_handle,
        num_framelocks,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_GET_NEXT_EVENT`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_next_event(address: u64, size: u32) -> i32 {
    match nv_rs_core::nvkms::validate_get_next_event(address, size) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_FREE_SWAP_GROUP`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_free_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_free_swap_group(
        address,
        size,
        device_handle,
        swap_group_handle,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: grabs exclusive display ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_grab(
    rm_device_id: u32,
    file_id: u64,
    device_handle: u32,
) -> i32 {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    match tbl.grab(rm_device_id, file_id, device_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: releases exclusive display ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_release(
    rm_device_id: u32,
    file_id: u64,
    device_handle: u32,
) -> i32 {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    match tbl.release(rm_device_id, file_id, device_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: checks exclusive display ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_is_owner(
    rm_device_id: u32,
    file_id: u64,
    device_handle: u32,
) -> u8 {
    let tbl = unsafe { &*core::ptr::addr_of!(NVKMS_OWNERSHIP) };
    u8::from(tbl.is_owner(rm_device_id, file_id, device_handle))
}

/// FFI entry point for `nvidia_rs_modeset.ko`: clears ownership for one device handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_release_device(file_id: u64, device_handle: u32) {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    tbl.release_device(file_id, device_handle);
}

/// FFI entry point for `nvidia_rs_modeset.ko`: clears all ownership for a closed file.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_release_file(file_id: u64) {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    tbl.release_all_for_file(file_id);
}

static mut NVKMS_SURFACES: nv_rs_core::nvkms::SurfaceRegistry =
    nv_rs_core::nvkms::SurfaceRegistry::new();

/// FFI entry point for `nvidia_rs_modeset.ko`: registers a surface (`NVKMS_IOCTL_REGISTER_SURFACE`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_register(
    file_id: u64,
    device_handle: u32,
    rm_device_id: u32,
    use_fd: u8,
    plane0_fd: i32,
    plane0_offset: u64,
    plane0_pitch: u32,
    plane0_size: u64,
    width: u32,
    height: u32,
    layout: u32,
    format: u32,
    backing_token: u64,
    out_surface_handle: *mut u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    match reg.register_with_backing(
        file_id,
        device_handle,
        rm_device_id,
        use_fd != 0,
        plane0_fd,
        plane0_offset,
        plane0_pitch,
        plane0_size,
        width,
        height,
        layout,
        format,
        backing_token,
    ) {
        Ok(h) => {
            if !out_surface_handle.is_null() {
                unsafe { *out_surface_handle = h };
            }
            0
        }
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: unregisters a surface (`NVKMS_IOCTL_UNREGISTER_SURFACE`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_unregister(
    file_id: u64,
    device_handle: u32,
    surface_handle: u32,
    skip_sync: u8,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    match reg.unregister(file_id, device_handle, surface_handle, skip_sync != 0) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: binds a surface grant fd (`NVKMS_IOCTL_GRANT_SURFACE`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_grant(
    owner_file_id: u64,
    device_handle: u32,
    surface_handle: u32,
    grant_file_id: u64,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    match reg.grant(owner_file_id, device_handle, surface_handle, grant_file_id) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: queries the `rm_device_id` of a grant fd.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_grant_rm_device(
    grant_file_id: u64,
    out_rm_device_id: *mut u32,
) -> i32 {
    let reg = unsafe { &*core::ptr::addr_of!(NVKMS_SURFACES) };
    match reg.grant_target_rm_device_id(grant_file_id) {
        Some(rm_id) => {
            if !out_rm_device_id.is_null() {
                unsafe { *out_rm_device_id = rm_id };
            }
            0
        }
        None => nv_rs_core::nvkms::EINVAL,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: acquires a granted surface (`NVKMS_IOCTL_ACQUIRE_SURFACE`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_acquire(
    acquirer_file_id: u64,
    acquirer_device_handle: u32,
    acquirer_rm_device_id: u32,
    grant_file_id: u64,
    out_surface_handle: *mut u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    match reg.acquire(
        acquirer_file_id,
        acquirer_device_handle,
        acquirer_rm_device_id,
        grant_file_id,
    ) {
        Ok(h) => {
            if !out_surface_handle.is_null() {
                unsafe { *out_surface_handle = h };
            }
            0
        }
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: releases an acquired surface (`NVKMS_IOCTL_RELEASE_SURFACE`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_release(
    acquirer_file_id: u64,
    device_handle: u32,
    surface_handle: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    match reg.release(acquirer_file_id, device_handle, surface_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: releases all surfaces for one device handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_release_device(file_id: u64, device_handle: u32) {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    reg.release_device(file_id, device_handle);
}

/// FFI entry point for `nvidia_rs_modeset.ko`: releases all surfaces/grants/acquires for a closed file.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_release_file(file_id: u64) {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    reg.release_file(file_id);
}

/// FFI entry point for `nvidia_rs_modeset.ko`: pops the next backing token for a
/// fully reaped surface (0 when none remain).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_pop_reaped_backing() -> u64 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SURFACES) };
    reg.pop_reaped_backing()
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_FRAMEBUFFER_CONSOLE_DISABLED`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_fbcon_disabled_userspace(
    address: u64,
    size: u32,
    device_exists: u8,
) -> i32 {
    match nv_rs_core::nvkms::validate_fbcon_disabled_userspace(address, size, device_exists != 0) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY`
/// via the unit-tested `nv_rs_core::drm::validate_gem_alloc_nvkms_with_page_size` implementation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_validate_gem_alloc_nvkms(
    modeset_enabled: u8,
    pad0: u16,
    pad1: u32,
    memory_size: u64,
    page_size: u64,
    out_aligned_size: *mut u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_alloc_nvkms_with_page_size(
        modeset_enabled != 0,
        pad0,
        pad1,
        memory_size,
        page_size,
    ) {
        Ok(aligned) => {
            if !out_aligned_size.is_null() {
                unsafe { *out_aligned_size = aligned };
            }
            0
        }
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY`
/// via the unit-tested `nv_rs_core::drm::validate_gem_import_userspace_with_page_size`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_validate_gem_import_userspace(
    address: u64,
    size: u64,
    page_size: u64,
    out_pages_count: *mut u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_import_userspace_with_page_size(address, size, page_size) {
        Ok(pages_count) => {
            if !out_pages_count.is_null() {
                unsafe { *out_pages_count = pages_count };
            }
            0
        }
        Err(err) => err,
    }
}

fn gem_type_from_u32(v: u32) -> Option<nv_rs_core::drm::GemObjectType> {
    match v {
        0 => Some(nv_rs_core::drm::GemObjectType::NvkmsMemory),
        1 => Some(nv_rs_core::drm::GemObjectType::DmaBuf),
        2 => Some(nv_rs_core::drm::GemObjectType::UserMemory),
        3 => Some(nv_rs_core::drm::GemObjectType::SemSurf),
        4 => Some(nv_rs_core::drm::GemObjectType::PrimeFenceCtx),
        _ => None,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_semsurf_fence_ctx_create(
    modeset_enabled: u8,
    pad: u32,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> i32 {
    match nv_rs_core::drm::validate_semsurf_fence_ctx_create(
        modeset_enabled != 0,
        pad,
        nvkms_params_ptr,
        nvkms_params_size,
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_semsurf_fence_create(
    modeset_enabled: u8,
    pad: u32,
    ctx_type: u32,
) -> i32 {
    match nv_rs_core::drm::validate_semsurf_fence_create(
        modeset_enabled != 0,
        pad,
        gem_type_from_u32(ctx_type),
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_semsurf_fence_wait(
    modeset_enabled: u8,
    fd: i32,
    pre_wait_value: u64,
    post_wait_value: u64,
    ctx_type: u32,
) -> i32 {
    match nv_rs_core::drm::validate_semsurf_fence_wait(
        modeset_enabled != 0,
        fd,
        pre_wait_value,
        post_wait_value,
        gem_type_from_u32(ctx_type),
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_semsurf_fence_attach(
    modeset_enabled: u8,
    target_present: u8,
    ctx_type: u32,
) -> i32 {
    match nv_rs_core::drm::validate_semsurf_fence_attach(
        modeset_enabled != 0,
        target_present != 0,
        gem_type_from_u32(ctx_type),
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_validate_gem_import_nvkms(
    modeset_enabled: u8,
    mem_size: u64,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
    page_size: u64,
    out_aligned_size: *mut u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_import_nvkms_with_page_size(
        modeset_enabled != 0,
        mem_size,
        nvkms_params_ptr,
        nvkms_params_size,
        page_size,
    ) {
        Ok(aligned) => {
            if !out_aligned_size.is_null() {
                unsafe { *out_aligned_size = aligned };
            }
            0
        }
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_gem_export_nvkms(
    modeset_enabled: u8,
    pad: u32,
    obj_type: u32,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_export_nvkms(
        modeset_enabled != 0,
        pad,
        gem_type_from_u32(obj_type),
        nvkms_params_ptr,
        nvkms_params_size,
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_gem_export_dmabuf(
    modeset_enabled: u8,
    pad: u32,
    obj_type: u32,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_export_dmabuf(
        modeset_enabled != 0,
        pad,
        gem_type_from_u32(obj_type),
        nvkms_params_ptr,
        nvkms_params_size,
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_prime_fence_ctx_create(
    modeset_enabled: u8,
    index: u32,
    size: u64,
    import_ptr: u64,
    import_size: u64,
    event_ptr: u64,
    event_size: u64,
) -> i32 {
    match nv_rs_core::drm::validate_prime_fence_ctx_create_with_index(
        modeset_enabled != 0,
        index,
        size,
        import_ptr,
        import_size,
        event_ptr,
        event_size,
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_drm_validate_gem_prime_fence_attach(
    modeset_enabled: u8,
    pad: u32,
    target_present: u8,
    ctx_type: u32,
) -> i32 {
    match nv_rs_core::drm::validate_gem_prime_fence_attach(
        modeset_enabled != 0,
        pad,
        target_present != 0,
        gem_type_from_u32(ctx_type),
    ) {
        Ok(()) => 0,
        Err(err) => err,
    }
}

// =========================================================================
// Stage 2 Standalone NVKMS Stateful Backend FFI Exports
// (All mutations serialized under `nv_rs_modeset_owner_lock` in C.)
// =========================================================================

static mut NVKMS_PERMS: nv_rs_core::nvkms::state::PermissionTable =
    nv_rs_core::nvkms::state::PermissionTable::new();
static mut NVKMS_FIFOS: nv_rs_core::nvkms::state::DeferredFifoRegistry =
    nv_rs_core::nvkms::state::DeferredFifoRegistry::new();
static mut NVKMS_SWAP_GROUPS: nv_rs_core::nvkms::state::SwapGroupRegistry =
    nv_rs_core::nvkms::state::SwapGroupRegistry::new();
static mut NVKMS_DISP_CTRL: nv_rs_core::nvkms::state::DisplayControlState =
    nv_rs_core::nvkms::state::DisplayControlState::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_mode_from_edid(
    edid: *const u8,
    edid_len: u32,
    mode_index: u32,
    out_timing: *mut nv_rs_core::nvkms::modes::NvkmsModeTiming,
) -> i32 {
    if out_timing.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let slice = if edid.is_null() || edid_len == 0 {
        &[][..]
    } else {
        let n = (edid_len as usize).min(2048);
        unsafe { core::slice::from_raw_parts(edid, n) }
    };
    let out = unsafe { &mut *out_timing };
    nv_rs_core::nvkms::modes::validate_mode_index_from_edid(slice, mode_index, out)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_mode_validate(
    timing: *const nv_rs_core::nvkms::modes::NvkmsModeTiming,
    max_w: u32,
    max_h: u32,
    max_pclk_khz: u32,
) -> i32 {
    if timing.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let t = unsafe { &*timing };
    match nv_rs_core::nvkms::modes::validate_mode_timing(t, max_w, max_h, max_pclk_khz) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_edid_name(
    edid: *const u8,
    edid_len: u32,
    out_name: *mut u8,
    out_cap: u32,
) -> u32 {
    if edid.is_null() || edid_len < 128 || out_name.is_null() || out_cap == 0 {
        return 0;
    }
    let slice = unsafe { core::slice::from_raw_parts(edid, (edid_len as usize).min(2048)) };
    let dst = unsafe { core::slice::from_raw_parts_mut(out_name, (out_cap as usize).min(128)) };
    nv_rs_core::nvkms::modes::extract_edid_monitor_name(slice, dst) as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_surface_exists(
    file_id: u64,
    device_handle: u32,
    surface_handle: u32,
) -> u8 {
    let reg = unsafe { &*core::ptr::addr_of!(NVKMS_SURFACES) };
    if reg.exists(file_id, device_handle, surface_handle) {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_flip_580(
    address: u64,
    size: u32,
    device_handle: u32,
    p_flip_head: u64,
    num_flip_heads: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_flip_580(
        address,
        size,
        device_handle,
        p_flip_head,
        num_flip_heads,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_event_interest_ok(address: u64, size: u32, mask: u32) -> i32 {
    match nv_rs_core::nvkms::state::validate_event_interest_mask(address, size, mask) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_grant(
    owner_file_id: u64,
    owner_device_handle: u32,
    rm_device_id: u32,
    grant_file_id: u64,
    perm_type: u32,
    payload: *const u8,
) -> i32 {
    if payload.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_PERMS) };
    let pay = unsafe { &*(payload as *const [u8; nv_rs_core::nvkms::state::PERM_PAYLOAD_BYTES]) };
    match tbl.grant(
        owner_file_id,
        owner_device_handle,
        rm_device_id,
        grant_file_id,
        perm_type,
        pay,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_grant_rm_dev(
    grant_file_id: u64,
    out_rm_device_id: *mut u32,
) -> i32 {
    let tbl = unsafe { &*core::ptr::addr_of!(NVKMS_PERMS) };
    match tbl.grant_rm_device(grant_file_id) {
        Ok(id) => {
            if !out_rm_device_id.is_null() {
                unsafe { *out_rm_device_id = id };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_acquire(
    acquirer_file_id: u64,
    acquirer_device_handle: u32,
    acquirer_rm_device_id: u32,
    grant_file_id: u64,
    out_perm_type: *mut u32,
    out_payload: *mut u8,
    out_pending_token: *mut u64,
) -> i32 {
    if out_payload.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_PERMS) };
    let out_pay =
        unsafe { &mut *(out_payload as *mut [u8; nv_rs_core::nvkms::state::PERM_PAYLOAD_BYTES]) };
    match tbl.acquire(
        acquirer_file_id,
        acquirer_device_handle,
        acquirer_rm_device_id,
        grant_file_id,
        out_pay,
    ) {
        Ok((pt, tok)) => {
            if !out_perm_type.is_null() {
                unsafe { *out_perm_type = pt };
            }
            if !out_pending_token.is_null() {
                unsafe { *out_pending_token = tok };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_commit(grant_file_id: u64, pending_token: u64) {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_PERMS) };
    tbl.commit_acquire(grant_file_id, pending_token);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_rollback(
    acquirer_file_id: u64,
    acquirer_device_handle: u32,
    grant_file_id: u64,
    pending_token: u64,
) {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_PERMS) };
    tbl.rollback_acquire(
        acquirer_file_id,
        acquirer_device_handle,
        grant_file_id,
        pending_token,
    );
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_revoke_expl(
    owner_file_id: u64,
    rm_device_id: u32,
    perm_type: u32,
    payload: *const u8,
) -> i32 {
    if payload.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_PERMS) };
    let pay = unsafe { &*(payload as *const [u8; nv_rs_core::nvkms::state::PERM_PAYLOAD_BYTES]) };
    match tbl.revoke_explicit(owner_file_id, rm_device_id, perm_type, pay) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_revoke(
    owner_file_id: u64,
    rm_device_id: u32,
    type_mask: u32,
    dpy_mask: u32,
) -> i32 {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_PERMS) };
    match tbl.revoke(owner_file_id, rm_device_id, type_mask, dpy_mask) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_perm_has(
    file_id: u64,
    rm_device_id: u32,
    perm_type: u32,
) -> u8 {
    let tbl = unsafe { &*core::ptr::addr_of!(NVKMS_PERMS) };
    if tbl.has_permission(file_id, rm_device_id, perm_type) {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_fifo_register(
    file_id: u64,
    device_handle: u32,
    surface_handle: u32,
    out_fifo_handle: *mut u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_FIFOS) };
    match reg.register(file_id, device_handle, surface_handle) {
        Ok(h) => {
            if !out_fifo_handle.is_null() {
                unsafe { *out_fifo_handle = h };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_fifo_unregister(
    file_id: u64,
    device_handle: u32,
    fifo_handle: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_FIFOS) };
    match reg.unregister(file_id, device_handle, fifo_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_alloc(
    owner_file_id: u64,
    owner_device_handle: u32,
    rm_device_id: u32,
    head_masks: *const u32,
    num_disps: u32,
    num_heads: u32,
    out_handle: *mut u32,
) -> i32 {
    if head_masks.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let mut masks = [0u32; 8];
    let mut i = 0;
    while i < 8 {
        masks[i] = unsafe { *head_masks.add(i) };
        i += 1;
    }
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.alloc(
        owner_file_id,
        owner_device_handle,
        rm_device_id,
        &masks,
        num_disps,
        num_heads,
    ) {
        Ok(h) => {
            if !out_handle.is_null() {
                unsafe { *out_handle = h };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_free(
    owner_file_id: u64,
    device_handle: u32,
    handle: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.free(owner_file_id, device_handle, handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_grant(
    owner_file_id: u64,
    device_handle: u32,
    handle: u32,
    grant_file_id: u64,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.grant(owner_file_id, device_handle, handle, grant_file_id) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_grant_rm_dev(
    grant_file_id: u64,
    out_rm_device_id: *mut u32,
) -> i32 {
    let reg = unsafe { &*core::ptr::addr_of!(NVKMS_SWAP_GROUPS) };
    match reg.grant_rm_device(grant_file_id) {
        Ok(id) => {
            if !out_rm_device_id.is_null() {
                unsafe { *out_rm_device_id = id };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_acquire(
    acquirer_file_id: u64,
    acquirer_device_handle: u32,
    acquirer_rm_device_id: u32,
    grant_file_id: u64,
    out_handle: *mut u32,
    out_pending_token: *mut u64,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.acquire(
        acquirer_file_id,
        acquirer_device_handle,
        acquirer_rm_device_id,
        grant_file_id,
    ) {
        Ok((h, tok)) => {
            if !out_handle.is_null() {
                unsafe { *out_handle = h };
            }
            if !out_pending_token.is_null() {
                unsafe { *out_pending_token = tok };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_commit(grant_file_id: u64, pending_token: u64) {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    reg.commit_acquire(grant_file_id, pending_token);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_rollback(
    grant_file_id: u64,
    acquirer_file_id: u64,
    device_handle: u32,
    handle: u32,
    pending_token: u64,
) {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    reg.rollback_acquire(
        grant_file_id,
        acquirer_file_id,
        device_handle,
        handle,
        pending_token,
    );
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_release(
    acquirer_file_id: u64,
    device_handle: u32,
    handle: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.release(acquirer_file_id, device_handle, handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_join(
    file_id: u64,
    device_handle: u32,
    handle: u32,
    member_id: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.join_is_new(file_id, device_handle, handle, member_id) {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_leave(
    file_id: u64,
    device_handle: u32,
    handle: u32,
    member_id: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.leave(file_id, device_handle, handle, member_id) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_sg_set_clip(
    file_id: u64,
    device_handle: u32,
    handle: u32,
    n_clip_rects: u32,
) -> i32 {
    let reg = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS) };
    match reg.set_clip_list(file_id, device_handle, handle, n_clip_rects) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_dpy_attr_set(
    rm_device_id: u32,
    dpy_id: u32,
    attr: u32,
    value: i64,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.set_dpy_attr(rm_device_id, dpy_id, attr, value) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_dpy_attr_get(
    rm_device_id: u32,
    dpy_id: u32,
    attr: u32,
    out_val: *mut i64,
) -> i32 {
    let st = unsafe { &*core::ptr::addr_of!(NVKMS_DISP_CTRL) };
    match st.get_dpy_attr(rm_device_id, dpy_id, attr) {
        Ok(v) => {
            if !out_val.is_null() {
                unsafe { *out_val = v };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_dpy_attr_valid(
    attr: u32,
    out_valid: *mut nv_rs_core::nvkms::state::NvkmsAttrValidValues,
) -> i32 {
    match nv_rs_core::nvkms::state::dpy_attr_spec(attr) {
        Some((_, vv)) => {
            if !out_valid.is_null() {
                unsafe { *out_valid = vv };
            }
            0
        }
        None => nv_rs_core::nvkms::EINVAL,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_disp_attr_set(
    rm_device_id: u32,
    disp_handle: u32,
    attr: u32,
    value: i64,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.set_disp_attr(rm_device_id, disp_handle, attr, value) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_disp_attr_get(
    rm_device_id: u32,
    disp_handle: u32,
    attr: u32,
    out_val: *mut i64,
) -> i32 {
    let st = unsafe { &*core::ptr::addr_of!(NVKMS_DISP_CTRL) };
    match st.get_disp_attr(rm_device_id, disp_handle, attr) {
        Ok(v) => {
            if !out_val.is_null() {
                unsafe { *out_val = v };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_disp_attr_valid(
    attr: u32,
    out_valid: *mut nv_rs_core::nvkms::state::NvkmsAttrValidValues,
) -> i32 {
    match nv_rs_core::nvkms::state::disp_attr_spec(attr) {
        Some((_, vv)) => {
            if !out_valid.is_null() {
                unsafe { *out_valid = vv };
            }
            0
        }
        None => nv_rs_core::nvkms::EINVAL,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_vblank_sync_en(
    file_id: u64,
    device_handle: u32,
    rm_device_id: u32,
    head: u32,
    out_handle: *mut u32,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.enable_vblank_sync(file_id, device_handle, rm_device_id, head) {
        Ok(h) => {
            if !out_handle.is_null() {
                unsafe { *out_handle = h };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_vblank_sync_dis(
    file_id: u64,
    device_handle: u32,
    head: u32,
    handle: u32,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.disable_vblank_sync(file_id, device_handle, head, handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_vblank_sem_en(
    file_id: u64,
    device_handle: u32,
    rm_device_id: u32,
    head: u32,
    out_handle: *mut u32,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.enable_vblank_sem(file_id, device_handle, rm_device_id, head) {
        Ok(h) => {
            if !out_handle.is_null() {
                unsafe { *out_handle = h };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_vblank_sem_dis(
    file_id: u64,
    device_handle: u32,
    head: u32,
    handle: u32,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.disable_vblank_sem(file_id, device_handle, head, handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_vblank_sem_accel(
    rm_device_id: u32,
    head_mask: u32,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.accel_vblank_sems(rm_device_id, head_mask) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_fliplock_set(
    rm_device_id: u32,
    head: u32,
    group_id: u32,
) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.set_fliplock_group(rm_device_id, head, group_id) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_mux_switch(rm_device_id: u32, target_state: u32) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.switch_mux(rm_device_id, target_state) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_mux_get(rm_device_id: u32, out_state: *mut u32) -> i32 {
    let st = unsafe { &*core::ptr::addr_of!(NVKMS_DISP_CTRL) };
    match st.get_mux_state(rm_device_id) {
        Ok(v) => {
            if !out_state.is_null() {
                unsafe { *out_state = v };
            }
            0
        }
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_cmd64_mark(rm_device_id: u32, index: u32) -> i32 {
    let st = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_DISP_CTRL) };
    match st.mark_cmd64_slot(rm_device_id, index) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Decodes a 32-byte (8x u32) hardware NVDisplay CRC32 DMA notifier (`nvkms-dma.c:394-458`).
/// Returns `0` when a valid CRC32 snapshot is decoded, `-EAGAIN` (`-11`) when pending/overflow,
/// or `-EINVAL` (`-22`) on invalid arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_decode_crc32_notifier(
    words: *const u32,
    comp_out: *mut u32,
    rg_out: *mut u32,
    out_out: *mut u32,
) -> i32 {
    use nv_rs_core::nvkms::state::{Crc32BitField, decode_crc32_notifier};
    if words.is_null() {
        return -22;
    }
    let raw = unsafe { core::slice::from_raw_parts(words, 336) };
    // Exact stock 580.178.04 clc37dcrcnotif.h layout:
    //   STATUS_0 (word 0): DONE=0:0, COMPOSITOR/RG/PRIMARY_OUTPUT_OVERFLOW=5:3, COUNT=27:16
    //   CRC_ENTRY0: COMPOSITOR=word 11 (0x0B), RG=word 12 (0x0C), PRIMARY_OUTPUT=word 13 (0x0D)
    //   CRC_ENTRY1 starts at word 21 (0x15), stride = 10 words; 32 entries = 331 words <= 336.
    let count_f = Crc32BitField {
        word_offset: 0,
        base_bit: 16,
        extent_bit: 27,
    };
    let overflow_f = Crc32BitField {
        word_offset: 0,
        base_bit: 3,
        extent_bit: 5,
    };
    let comp_f = Crc32BitField {
        word_offset: 11,
        base_bit: 0,
        extent_bit: 31,
    };
    let rg_f = Crc32BitField {
        word_offset: 12,
        base_bit: 0,
        extent_bit: 31,
    };
    let out_f = Crc32BitField {
        word_offset: 13,
        base_bit: 0,
        extent_bit: 31,
    };
    let raw_count = (raw[0] >> 16) & 0xfff;
    let entry_index: usize = if raw_count == 0 {
        0
    } else {
        (raw_count - 1).min(31) as usize
    };
    match decode_crc32_notifier(
        raw,
        10,
        32,
        entry_index,
        count_f,
        overflow_f,
        comp_f,
        rg_f,
        out_f,
    ) {
        Ok((_, Some(snap))) => {
            if !comp_out.is_null() {
                unsafe { *comp_out = snap.compositor_crc32 };
            }
            if !rg_out.is_null() {
                unsafe { *rg_out = snap.raster_generator_crc32 };
            }
            if !out_out.is_null() {
                unsafe { *out_out = snap.output_crc32 };
            }
            0
        }
        Ok((_, None)) => -11,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_state_rel_dev(file_id: u64, device_handle: u32) {
    unsafe {
        (*core::ptr::addr_of_mut!(NVKMS_PERMS)).release_device(file_id, device_handle);
        (*core::ptr::addr_of_mut!(NVKMS_FIFOS)).release_device(file_id, device_handle);
        (*core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS)).release_device(file_id, device_handle);
        (*core::ptr::addr_of_mut!(NVKMS_DISP_CTRL)).release_device(file_id, device_handle);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_state_rel_file(file_id: u64) {
    unsafe {
        (*core::ptr::addr_of_mut!(NVKMS_PERMS)).release_file(file_id);
        (*core::ptr::addr_of_mut!(NVKMS_FIFOS)).release_file(file_id);
        (*core::ptr::addr_of_mut!(NVKMS_SWAP_GROUPS)).release_file(file_id);
        (*core::ptr::addr_of_mut!(NVKMS_DISP_CTRL)).release_file(file_id);
    }
}
