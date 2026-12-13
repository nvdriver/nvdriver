//! Pre-GSP Volta GV100 NvDisplay `v03_00` kernel runtime state and RMAPI handlers.
//!
//! Wires Layer 1 (`nvdisp_v0300`, `nvdisp_instmem`, `dp_aux`, `pmgr_i2c`, `display_outputs`)
//! onto each display-equipped Volta `LiveEngine` (Quadro GV100 `10de:1dba` / TITAN V
//! `10de:1d81`), keeping headless Tesla V100 (`disp_instmem_pa == None`) completely untouched.
//!
//! All heavy paths are `#[inline(never)]` and keep `SupervisorState` heap-resident so kernel
//! stack frames stay well below the 1,024-byte gate.

use crate::kernel_vec::{Heap, KernelVec, UvmHeap};
use crate::rmapi_engine::{LiveEngine, LiveEnginePool};
use crate::rmapi_node::Node;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use core::{mem, ptr};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::bar0_poll;
use nv_rs_core::gpu::display::display_channels::{
    self, DispChannelClass, DispSystemCapsFlags, NV_ERR_GENERIC, NV_ERR_INVALID_ARGUMENT,
    NV_ERR_INVALID_STATE, NV_ERR_NOT_SUPPORTED, NV_OK,
};
use nv_rs_core::gpu::display::nvdisp_pushbuf::{
    self, SOR_PROTOCOL_DUAL_TMDS, SOR_PROTOCOL_SINGLE_TMDS_A, SOR_PROTOCOL_SINGLE_TMDS_B,
};
use nv_rs_core::gpu::display_outputs::{BoardDisplayInfo, DisplayOutput, MAX_BOARD_OUTPUTS};
use nv_rs_core::gpu::dp_aux::{self, DpAuxArch, DpcdCaps, HybridPadMode};
use nv_rs_core::gpu::nvdisp_instmem::{self, InstMemTarget};
use nv_rs_core::gpu::nvdisp_v0300::{
    self, DispCapsV0300, DispChannelId, DmaChannelAllocConfig, DpLinkRate, DpTrainError,
    DpTrainParams, HdmiScdcState, PdispIntrStatus, SfDpConfig, SorRouteHint, SupervisorContext,
    SupervisorState, CHNSTATUS_CORE_STATE_EFI_MAX, CHNSTATUS_CORE_STATE_EFI_MIN,
    CHNSTATUS_CORE_STATE_VBIOS_MAX, CHNSTATUS_CORE_STATE_VBIOS_MIN, CHNSTATUS_STATE_DEALLOC,
    CORE_ASSY_BASE, GV100_MAX_HEADS, GV100_MAX_SORS, GV100_MAX_WINDOWS, NV_PDISP_RG_DPCA_BASE,
    NV_PDISP_RG_STATUS_BASE, NV_PDISP_SF_HDMI_CTRL_BASE, NV_PDISP_SOR_HDMI2_CTRL_BASE,
    NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_PDISP, RG_STATUS_VBLNK,
};
use nv_rs_core::gpu::pmgr_i2c;
use nv_rs_core::gpu::registers::RegisterIo;
use nv_rs_core::gpu::rom_dcb::DcbDeviceType;
use nv_rs_core::gpu::stage::GPU_IS_LOST;
use nv_rs_core::le;

/// Count of currently active pre-GSP Volta GV100 display runtimes (for lockless fast-path checks).
static LIVE_GV100_DISPLAY_COUNT: AtomicU32 = AtomicU32::new(0);
/// Count of display-equipped Volta GV100 engines whose display initialization failed (for lockless
/// fast-path checks so `modeset_ffi` never falls back to the synthetic `DisplayEngineState`).
static FAILED_GV100_DISPLAY_COUNT: AtomicU32 = AtomicU32::new(0);
/// Globally monotonic non-zero generation counter binding every display runtime instance
/// (`Gv100DisplayState::created_gen`) and every RM display client lifetime (`client_gen`) so
/// deferred PB retirement can never confuse a reused `h_client` or a re-probed GPU activation
/// with the original owning client instance.
static NEXT_CLIENT_GEN: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_unique_gen() -> u64 {
    match NEXT_CLIENT_GEN.fetch_add(1, Ordering::Relaxed) {
        0 => NEXT_CLIENT_GEN.fetch_add(1, Ordering::Relaxed),
        v => v,
    }
}

/// Updates `eng.gv100_display_init_failed` and keeps `FAILED_GV100_DISPLAY_COUNT` synchronized.
#[inline]
pub(crate) fn set_init_failed(eng: &mut LiveEngine, failed: bool) {
    if eng.gv100_display_init_failed == failed {
        return;
    }
    eng.gv100_display_init_failed = failed;
    if failed {
        FAILED_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);
    } else {
        FAILED_GV100_DISPLAY_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Returns `true` when at least one Volta GV100 GPU has an active live hardware display runtime
/// or a failed display initialization that must not fall back to synthetic modeset stubs.
#[inline]
pub(crate) fn any_active_or_failed() -> bool {
    LIVE_GV100_DISPLAY_COUNT.load(Ordering::Acquire) != 0
        || FAILED_GV100_DISPLAY_COUNT.load(Ordering::Acquire) != 0
}

/// Maximum concurrent hardware display channels tracked per GV100 GPU
/// (1 Core + 8 Window + 8 WindowImm + 4 CursorImm = 21).
const MAX_HW_DISP_CHANNELS: usize = 24;
/// Number of hardware display exception channel indices (`0..=MAX_EXCEPT_CHANNEL_INDEX = 80`,
/// covering Core `0`, Windows `1..=8`, WindowImm `33..=40`, and CursorImm `73..=76`).
const EXCEPT_CHANNEL_SLOTS: usize = (nvdisp_v0300::MAX_EXCEPT_CHANNEL_INDEX as usize) + 1;
/// Volta GV100 hardware DP AUX port count (`0..4`, `NV_PMGR_DP_AUXCTL(0..3)`).
const GV100_MAX_AUX_PORTS: u8 = 4;
const GV100_AUX_PORT_MASK: u8 = (1u8 << GV100_MAX_AUX_PORTS) - 1;
const NV_ERR_INSUFFICIENT_RESOURCES: u32 = nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
const NV_ERR_INVALID_OBJECT_HANDLE: u32 = 0x33;
const NV_ERR_INVALID_OBJECT_BUFFER: u32 = 0x37;
const NV_ERR_NO_MEMORY: u32 = 0x51;
const NV_ERR_STATE_IN_USE: u32 = 0x63;
/// Bringup note code recorded when an acknowledged SV stage aborts after bounded retries.
const NOTE_GV100_DISP_SV_ABORT: u32 = 0x4453_0002;
/// Bringup note code recorded when `clear_channel_exception` fails before writing restart trigger.
const NOTE_GV100_DISP_EXC_CLEAR_ERR: u32 = 0x4453_0003;
/// Bringup note code recorded when `clear_channel_exception` restart trigger write fails / GPU lost.
const NOTE_GV100_DISP_EXC_RESTART_WRITE_ERR: u32 = 0x4453_0004;
/// Bringup note code recorded when `clear_channel_exception` restart trigger was submitted but
/// timed out awaiting hardware confirmation.
const NOTE_GV100_DISP_EXC_RESTART_PENDING: u32 = 0x4453_0005;
/// Bounded retry limit for transient acknowledged SV pre-programming failures and SCDC clears.
const MAX_SV_RETRIES: u8 = 3;
/// Internal sentinel indicating a control command is not handled by `gv100_display`.
const UNHANDLED_CMD: u32 = u32::MAX;
/// Standard 8-byte VESA EDID 1.3/1.4 Block 0 magic header.
const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Checked BAR0 `RegisterIo` adapter for live GV100 display hardware: delegates directly to
/// `pci_{read,write}32_checked` so provider errors stay distinct from raw register payloads
/// (preserving valid all-ones EDID/AUX data words and exception payloads while letting HAL
/// status readers perform their own register-specific PRI-fault / liveness checks).
struct EngineDispIo<'a>(&'a mut LiveEngine);

impl RegisterIo for EngineDispIo<'_> {
    #[inline]
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        crate::rmapi_engine::pci_read32_checked(self.0.pci, u64::from(offset))
    }

    #[inline]
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        crate::rmapi_engine::pci_write32_checked(self.0.pci, u64::from(offset), value)
    }
}

/// Zero-overhead `no_std` RM control parameter buffer wrapper backed by `nv_rs_core::le::idx`.
struct CtrlBuf<'a>(&'a mut [u8]);

impl<'a> CtrlBuf<'a> {
    #[inline]
    fn new(buf: &'a mut [u8]) -> Self {
        Self(buf)
    }
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    fn require(&self, min: usize) -> Result<(), u32> {
        if self.0.len() < min {
            Err(NV_ERR_INVALID_ARGUMENT)
        } else {
            Ok(())
        }
    }
    #[inline]
    fn require_subdev0(&self, min: usize) -> Result<(), u32> {
        self.require(min)?;
        if self.u32(0) != 0 {
            Err(NV_ERR_INVALID_ARGUMENT)
        } else {
            Ok(())
        }
    }
    #[inline]
    fn u8(&self, off: usize) -> u8 {
        self.0[off]
    }
    #[inline]
    fn u32(&self, off: usize) -> u32 {
        le::idx::u32(self.0, off)
    }
    #[inline]
    fn set_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }
    #[inline]
    fn set_u32(&mut self, off: usize, v: u32) {
        le::idx::put_u32(self.0, off, v);
    }
    #[inline]
    fn head(&self, off: usize, num_heads: u8) -> Result<u32, u32> {
        let h = self.u32(off);
        if h >= u32::from(num_heads) || h >= GV100_MAX_HEADS as u32 {
            Err(NV_ERR_INVALID_ARGUMENT)
        } else {
            Ok(h)
        }
    }
    #[inline]
    fn dpy(
        &self,
        off: usize,
        board: &BoardDisplayInfo,
    ) -> Result<(u32, usize, DisplayOutput), u32> {
        let id = self.u32(off);
        let (idx, out) = board.output_for_dpy_id(id).ok_or(NV_ERR_INVALID_ARGUMENT)?;
        Ok((id, idx, out))
    }
    /// Zeroes `self[..n]` while preserving the leading `(u32@0, u32@4)` header words.
    #[inline]
    fn zero_hdr2(&mut self, n: usize) -> (u32, u32) {
        let (w0, w1) = (self.u32(0), self.u32(4));
        le::idx::zero(&mut self.0[..n]);
        self.set_u32(0, w0);
        self.set_u32(4, w1);
        (w0, w1)
    }
    #[inline]
    fn copy_to(&mut self, off: usize, src: &[u8]) {
        le::idx::copy(&mut self.0[off..off + src.len()], src);
    }
    #[inline]
    fn copy_from(&self, off: usize, dst: &mut [u8]) {
        le::idx::copy(dst, &self.0[off..off + dst.len()]);
    }
    #[inline]
    fn slice(&self, start: usize, len: usize) -> &[u8] {
        &self.0[start..start + len]
    }
    #[inline]
    fn slice_mut(&mut self, start: usize, len: usize) -> &mut [u8] {
        &mut self.0[start..start + len]
    }
}

/// Tracked DisplayInstanceMemory hash-table + 32-byte descriptor binding.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DispInstBind {
    pub client: u32,
    pub client_gen: u64,
    pub ctxdma: u32,
    /// Backing RM memory handle resolved for `ctxdma` (used to block premature backing free).
    pub h_mem: u32,
    pub chn_num: u32,
    pub hash_slot: u16,
    pub inst_32b_idx: u16,
    /// Set when PRAMIN clear/flush or publish rollback was unconfirmed; keeps slots reserved
    /// until invalidation or engine teardown confirms retirement.
    pub pending_cleanup: bool,
}

/// Backing memory registered via `nv_rs_modeset_gsp_register_mem` for pre-GSP GV100 scanout/PBs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DispRegisteredMem {
    pub client: u32,
    pub client_gen: u64,
    #[allow(dead_code)]
    pub device: u32,
    pub h_mem: u32,
    pub is_vidmem: bool,
    pub phys_addr: u64,
    pub size: u64,
    pub pte_kind: u32,
}

/// Host-side `NV01_CONTEXT_DMA` (`0x0002`) registered via `nv_rs_modeset_gsp_alloc_ctxdma`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DispRegisteredCtxDma {
    pub client: u32,
    pub client_gen: u64,
    #[allow(dead_code)]
    pub device: u32,
    pub h_ctxdma: u32,
    pub h_mem: u32,
    pub flags: u32,
    pub offset: u64,
    pub limit: u64,
}

/// Per-SOR sink HDMI 2.0 SCDC tracking state distinguishing confirmed cleared low-rate sinks
/// from configured high-rate sinks and unconfirmed states (after failed high-rate refresh or
/// failed sink clear).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ScdcTrack {
    #[default]
    Cleared,
    Configured,
    Unconfirmed,
}

/// Active or pending-deallocation hardware NvDisplay `v03_00` channel record.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HwDispChannel {
    pub active: bool,
    /// Channel was touched on hardware and `DEALLOC` has not yet been confirmed; retains
    /// channel slot and pushbuffer backing references until retry succeeds.
    pub pending_dealloc: bool,
    pub client: u32,
    pub client_gen: u64,
    pub h_object: u32,
    pub rm_class: u32,
    pub instance: u8,
    pub chn_num: u8,
    /// Pushbuffer ContextDMA handle (`0` for non-DMA CursorImm channels).
    pub pb_ctxdma: u32,
    /// Pushbuffer backing memory handle (`0` if unavailable or CursorImm).
    pub pb_mem: u32,
}

/// Per-AUX-port persistent I2C-over-AUX session paired with the sink unplug epoch observed when
/// the session was opened, so a sink replacement retires the stale session via host controller
/// reset without probing the previous sink's slave address (e.g. E-DDC `0x30`).
pub struct SavedAuxSession {
    pub session: dp_aux::DpAuxI2cSession,
    pub sink_epoch: u32,
}

/// Per-GPU Volta GV100 NvDisplay `v03_00` hardware runtime state, heap-allocated via
/// [`UvmHeap`] and owned by `LiveEngine::gv100_display` only on display-equipped SKUs.
pub struct Gv100DisplayState {
    /// Monotonic generation stamped when this display runtime instance was created; every client
    /// generation created under this instance is strictly greater than `created_gen`.
    pub created_gen: u64,
    pub instmem_pa: u64,
    pub loaded: bool,
    /// Hardware `INST_MEM0.VALID` may still be set and requires confirmed unload before teardown.
    pub instmem_loaded: bool,
    /// State is inactive and retained solely to retry hardware channel / instmem retirement.
    pub pending_retirement: bool,
    pub caps: DispCapsV0300,
    pub board: BoardDisplayInfo,
    /// 1024-entry `v03_00` hash table occupancy bitmap (1024 bits = 16 x `u64`).
    pub hash_slot_used: [u64; 16],
    /// 2048-entry 32-byte ContextDMA descriptor occupancy bitmap (`0x100..0x800`).
    pub inst_32b_used: [u64; 32],
    pub next_inst_idx: u16,
    /// Active RM `h_client -> client_gen` map; cleared on `free_client` so a subsequent client
    /// reusing the same numeric `h_client` receives a fresh generation.
    pub client_gens: KernelVec<(u32, u64)>,
    pub binds: KernelVec<DispInstBind>,
    pub mems: KernelVec<DispRegisteredMem>,
    pub ctxdmas: KernelVec<DispRegisteredCtxDma>,
    pub channels: [HwDispChannel; MAX_HW_DISP_CHANNELS],
    /// Per-SOR assigned `display_id` mask (`0..4`).
    pub sor_dpy_mask: [u32; GV100_MAX_SORS],
    /// Per-SOR board/link routing metadata consumed by `handle_sv2` / `handle_sv3`.
    pub sor_routes: [SorRouteHint; GV100_MAX_SORS],
    /// Per-physical-output (`BoardDisplayInfo` index `0..MAX_BOARD_OUTPUTS`) sink HDMI 2.0 SCDC
    /// tracking state (distinguishing `Unconfirmed` from `Cleared`, preserved across `ASSIGN_SOR`
    /// SOR reassignments and cleared on sink disconnect).
    pub out_scdc: [ScdcTrack; MAX_BOARD_OUTPUTS],
    /// Monotonic AUX unplug epoch observed when `out_scdc[i]` was last written, so deferred unplug
    /// service distinguishes an unconfigured replacement sink (`out_scdc_epoch[i] < unplug_epoch`)
    /// from a newer SCDC write that already succeeded after the unplug (`>= unplug_epoch`).
    pub out_scdc_epoch: [u32; MAX_BOARD_OUTPUTS],
    /// Last checksum-validated 10-byte VESA EDID sink identity (`edid[8..18]`: manufacturer,
    /// product, serial, week/year) observed on each physical output for DDC-only sink changes.
    pub out_edid_id: [[u8; 10]; MAX_BOARD_OUTPUTS],
    pub out_edid_id_valid: [bool; MAX_BOARD_OUTPUTS],
    /// Per-head active `display_id` mask.
    pub head_dpy_mask: [u32; GV100_MAX_HEADS],
    pub hdmi_enabled_mask: u32,
    pub dpms_off_mask: u32,
    pub vblank_enabled_mask: u8,
    /// Heads whose hardware VBLANK disarm (`disable_head_vblank`) failed on last-listener
    /// removal and must be retried while the head has no active listeners.
    pub vblank_disarm_pending_mask: u8,
    pub vblank_count: [u32; GV100_MAX_HEADS],
    /// Persistent per-AUX-port I2C-over-AUX MOT sessions for raw `DP_AUXCH_CTRL` (`0x0073_1341`)
    /// and budgeted EDID reads, paired with the sink unplug epoch when opened so a failed MOT
    /// continuation retries STOP on the same sink while a replacement sink resets the host AUX
    /// controller without sending stale `0x30` STOPs.
    pub raw_aux_sessions: [Option<SavedAuxSession>; GV100_MAX_AUX_PORTS as usize],
    pub pending_plug_mask: u32,
    pub pending_unplug_mask: u32,
    pub pending_aux_irq_mask: u32,
    pub boot_display_mask: u32,
    pub sv_retry_count: u8,
    pub sv_abort_count: u32,
    pub last_sv_error: u32,
    pub exc_retry_count: u8,
    pub exc_error_count: u32,
    pub last_exc_error: u32,
    /// 128-bit bitmask indexed by hardware channel number (`0..=80`, including CursorImm `73..76`)
    /// for channels whose exception restart trigger write was submitted and timed out awaiting
    /// hardware confirmation.
    pub exc_unconfirmed_restart_mask: [u64; 2],
    /// 128-bit bitmask indexed by hardware channel number (`0..=80`, including CursorImm `73..76`)
    /// for channels whose exception clear or restart trigger write failed.
    pub exc_failed_chn_mask: [u64; 2],
    /// Bounded per-channel retry budgets (`0..=80`) for retrying ONLY `EXCEPT_RESTART_SKIP_TRIGGER`
    /// after `clear_channel_exception` already W1C-cleared `EVT_STAT` and the restart write failed
    /// with a non-`GPU_IS_LOST`, non-`TIMEOUT` error.
    pub exc_pending_restart_retries: [u8; EXCEPT_CHANNEL_SLOTS],
    /// Heap-resident scratch buffer for `SupervisorState` so `handle_pdisp_irq` stays tiny on stack.
    sv_scratch: SupervisorState,
}

impl Gv100DisplayState {
    #[inline(never)]
    fn alloc_boxed() -> Option<*mut Self> {
        let raw = UvmHeap::alloc(mem::size_of::<Self>());
        if raw.is_null() {
            return None;
        }
        let ptr = raw.cast::<Self>();
        // `UvmHeap::alloc` returns zeroed memory. Initialize non-zero defaults in place so
        // no large `Gv100DisplayState` temporary is ever placed on the kernel stack.
        unsafe {
            ptr::write(
                ptr::addr_of_mut!((*ptr).board.outputs),
                nv_rs_core::gpu::display_outputs::BoardOutputs::headless(),
            );
            for i in 0..nv_rs_core::gpu::display_outputs::MAX_BOARD_OUTPUTS {
                ptr::write(ptr::addr_of_mut!((*ptr).board.i2c_ports[i]), None);
            }
            ptr::write(ptr::addr_of_mut!((*ptr).created_gen), next_unique_gen());
            ptr::write(
                ptr::addr_of_mut!((*ptr).next_inst_idx),
                nvdisp_instmem::INST_32B_IDX_MIN,
            );
            ptr::write(ptr::addr_of_mut!((*ptr).client_gens), KernelVec::new());
            ptr::write(ptr::addr_of_mut!((*ptr).binds), KernelVec::new());
            ptr::write(ptr::addr_of_mut!((*ptr).mems), KernelVec::new());
            ptr::write(ptr::addr_of_mut!((*ptr).ctxdmas), KernelVec::new());
            for s in 0..GV100_MAX_SORS {
                ptr::write(
                    ptr::addr_of_mut!((*ptr).sor_routes[s]),
                    SorRouteHint::default(),
                );
            }
            for p in 0..GV100_MAX_AUX_PORTS as usize {
                ptr::write(ptr::addr_of_mut!((*ptr).raw_aux_sessions[p]), None);
            }
        }
        Some(ptr)
    }

    #[inline(never)]
    unsafe fn free_boxed(ptr: *mut Self) {
        if ptr.is_null() {
            return;
        }
        unsafe {
            (*ptr).client_gens.clear_and_free();
            (*ptr).binds.clear_and_free();
            (*ptr).mems.clear_and_free();
            (*ptr).ctxdmas.clear_and_free();
            UvmHeap::free(ptr.cast());
        }
    }

    #[inline]
    fn lookup_client_gen(&self, client: u32) -> u64 {
        self.client_gens
            .as_slice()
            .iter()
            .find(|&&(c, _)| c == client)
            .map_or(0, |&(_, g)| g)
    }

    #[inline]
    fn ensure_client_gen(&mut self, client: u32) -> Result<u64, u32> {
        if client == 0 {
            return Err(NV_ERR_INVALID_ARGUMENT);
        }
        let existing = self.lookup_client_gen(client);
        if existing != 0 {
            return Ok(existing);
        }
        let g = next_unique_gen();
        if self.client_gens.push((client, g)).is_some() {
            Ok(g)
        } else {
            Err(NV_ERR_NO_MEMORY)
        }
    }

    #[inline]
    fn forget_client_gen(&mut self, client: u32) {
        self.client_gens.retain(|&(c, _)| c != client);
    }

    #[inline]
    fn has_active_channel_num(&self, chn_num: u32) -> bool {
        self.channels
            .iter()
            .any(|ch| ch.active && u32::from(ch.chn_num) == chn_num)
    }

    #[inline]
    fn has_active_core(&self) -> bool {
        self.channels
            .iter()
            .any(|ch| ch.active && !ch.pending_dealloc && ch.rm_class == 0xc37d)
    }

    #[inline]
    fn find_channel_by_handle(&self, client: u32, h_object: u32) -> Option<usize> {
        let cgen = self.lookup_client_gen(client);
        self.channels.iter().position(|ch| {
            ch.active
                && !ch.pending_dealloc
                && ch.client == client
                && ch.client_gen == cgen
                && ch.h_object == h_object
        })
    }

    #[inline]
    fn find_sor_for_dpy(&self, dpy_id: u32) -> Option<u8> {
        self.sor_dpy_mask
            .iter()
            .position(|&m| (m & dpy_id) != 0)
            .map(|s| s as u8)
    }

    #[inline]
    fn find_head_for_dpy(&self, dpy_id: u32) -> Option<u8> {
        self.head_dpy_mask
            .iter()
            .position(|&m| (m & dpy_id) != 0)
            .map(|h| h as u8)
    }

    #[inline]
    fn resolve_sor_for_output(&self, dpy_id: u32, out: DisplayOutput) -> u8 {
        self.find_sor_for_dpy(dpy_id).unwrap_or_else(|| {
            if out.entry.or_mask != 0 {
                out.entry.or_mask.trailing_zeros() as u8
            } else {
                0
            }
        })
    }

    /// Physical DP AUX port index bounded to Volta GV100's 4 hardware AUX ports (`0..4`).
    #[inline]
    fn volta_aux_port(&self, out_idx: usize) -> Option<u8> {
        self.board
            .aux_port_for_output(out_idx)
            .filter(|&p| p < GV100_MAX_AUX_PORTS)
    }

    /// Bitmask of physical DP AUX ports bounded to Volta GV100's 4 hardware AUX ports (`0..4`).
    #[inline]
    fn volta_aux_port_mask(&self) -> u8 {
        self.board.aux_port_mask() & GV100_AUX_PORT_MASK
    }
}

#[inline]
fn busy_delay(us: u32) {
    LiveEngine::os_busy_us(us);
}

#[inline]
fn prepare_hybrid_pad(io: &mut impl RegisterIo, aux_port: u8, mode: HybridPadMode) {
    if aux_port >= GV100_MAX_AUX_PORTS {
        return;
    }
    let _ = dp_aux::dp_hybrid_pad_power(io, DpAuxArch::Volta, aux_port, true);
    let _ = dp_aux::dp_hybrid_pad_set_mode(io, DpAuxArch::Volta, aux_port, mode);
}

#[inline]
fn read_head_assy_pclk_khz(io: &mut impl RegisterIo, head: u8, fallback_khz: u32) -> u32 {
    let pclk_reg = CORE_ASSY_BASE
        + nvdisp_pushbuf::head_base(false, u32::from(head))
        + nvdisp_pushbuf::HEAD_SET_PIXEL_CLOCK_FREQ;
    let raw = match io.read32(pclk_reg) {
        Ok(v) if !bar0_poll::is_pri_fault_word(v) => v,
        _ => return fallback_khz,
    };
    let khz = (raw & 0x7fff_ffff) / 1000;
    if khz >= 10_000 {
        khz
    } else {
        fallback_khz
    }
}

/// Writes the sink's HDMI 2.0 SCDC `TMDS_Config` register (`0x54` reg `0x20`) over PMGR I2C
/// (switching a hybrid pad to I2C first if applicable). Returns `true` iff the sink ACKed.
#[inline(never)]
fn write_sink_hdmi_scdc(
    io: &mut impl RegisterIo,
    state: &Gv100DisplayState,
    out_idx: usize,
    enable_high_rate: bool,
) -> bool {
    let Some(i2c_port) = state.board.pmgr_i2c_port_for_output(out_idx) else {
        return false;
    };
    if let Some(aux_port) = state.volta_aux_port(out_idx) {
        prepare_hybrid_pad(io, aux_port, HybridPadMode::I2c);
    }
    let mut delay = busy_delay;
    pmgr_i2c::i2c_scdc_configure_tmds(
        io,
        u32::from(i2c_port),
        enable_high_rate,
        enable_high_rate,
        &mut delay,
    )
    .is_ok()
}

/// Returns the current monotonic AUX unplug epoch for physical output `out_idx` on `gpu_id`
/// (`0` when the output has no Volta AUX port or in the EDU guest build).
#[inline]
fn current_aux_unplug_epoch(gpu_id: u32, aux_port: u8) -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        crate::ga10x_events::gv100_aux_unplug_epoch(gpu_id, aux_port)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, aux_port);
        0
    }
}

#[inline]
fn current_output_unplug_epoch(gpu_id: u32, state: &Gv100DisplayState, out_idx: usize) -> u32 {
    state
        .volta_aux_port(out_idx)
        .map_or(0, |p| current_aux_unplug_epoch(gpu_id, p))
}

/// Clears tracked SCDC state, connection epoch, and cached EDID identity for physical output
/// `out_idx` on disconnect or sink change, and resets any SOR route currently bound to it.
#[inline]
fn invalidate_output_scdc(state: &mut Gv100DisplayState, out_idx: usize) {
    if out_idx < MAX_BOARD_OUTPUTS {
        state.out_scdc[out_idx] = ScdcTrack::Cleared;
        state.out_scdc_epoch[out_idx] = 0;
        state.out_edid_id_valid[out_idx] = false;
        let dpy_bit = 1u32 << out_idx;
        for s in 0..GV100_MAX_SORS {
            if (state.sor_dpy_mask[s] & dpy_bit) != 0 {
                state.sor_routes[s].hdmi_scdc = HdmiScdcState::NotConfigured;
            }
        }
    }
}

/// Synchronizes sink HDMI 2.0 SCDC `TMDS_Config` (`0x54` reg `0x20`), `out_scdc[out_idx]`,
/// `out_scdc_epoch[out_idx]`, and `sor_routes[sor].hdmi_scdc` with `need_high_rate`:
/// - `true` (`> 340 MHz`): programs sink SCDC first; records `Configured`/`SinkConfigured` iff
///   ACKed. If `out_idx` is `Some` and the write fails (even from `Cleared`, since STOP can fail
///   after ACKed data), records `ScdcTrack::Unconfirmed` on the physical output (never pretending
///   the sink is cleared, even if `ASSIGN_SOR` later moves it to another SOR!) while returning
///   `HdmiScdcState::NotConfigured` so `configure_hdmi_v0300`/`handle_sv2` rejects high-rate and
///   a later low-rate transition retries clearing the sink; if `out_idx` is `None`, preserves
///   `prev`.
/// - `false` (`<= 340 MHz`): if currently `Cleared`, stays `Cleared`/`NotConfigured`. If
///   currently `Configured` or `Unconfirmed`, retries sink SCDC clear (`0x00`) up to
///   `clear_attempts` times; records `Cleared`/`NotConfigured` iff confirmed, else retains
///   `ScdcTrack::Unconfirmed` on the physical output and passes `HdmiScdcState::SinkConfigured` so
///   `HdmiScdcState::matches_pixel_clock` refuses disabling source scrambling while sink clear
///   remains unconfirmed.
/// Invalidates `state.out_scdc[out_idx]` if an unplug IRQ already advanced this output's unplug
/// epoch past `state.out_scdc_epoch[out_idx]`, returning the current unplug epoch snapshot.
#[inline]
fn invalidate_stale_output_scdc(gpu_id: u32, state: &mut Gv100DisplayState, out_idx: usize) -> u32 {
    if out_idx >= MAX_BOARD_OUTPUTS {
        return 0;
    }
    let epoch = current_output_unplug_epoch(gpu_id, state, out_idx);
    if state.out_scdc[out_idx] != ScdcTrack::Cleared && epoch > state.out_scdc_epoch[out_idx] {
        invalidate_output_scdc(state, out_idx);
    }
    epoch
}

#[derive(Clone, Copy, Debug)]
struct ScdcSyncResult {
    hal: HdmiScdcState,
    prev_track: ScdcTrack,
    sink_epoch: u32,
}

#[inline(never)]
fn sync_sor_hdmi_scdc_tracked(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    gpu_id: u32,
    sor: usize,
    out_idx: Option<usize>,
    need_high_rate: bool,
    clear_attempts: u8,
) -> ScdcSyncResult {
    let valid_out = out_idx.filter(|&i| i < MAX_BOARD_OUTPUTS);
    // Snapshot the unplug epoch ONCE alongside cached SCDC state BEFORE any I2C write so:
    // - any pending unplug invalidates the stale sink record first,
    // - callers (e.g. `prepare_sv2_hdmi_scdc`) record the exact same `(prev_track, sink_epoch)`
    //   that this write acted on (eliminating dual-sample epoch drift), and
    // - any unplug firing during the write advances past `write_epoch`.
    let write_epoch = valid_out.map_or(0, |idx| invalidate_stale_output_scdc(gpu_id, state, idx));
    let prev = valid_out.map_or(ScdcTrack::Cleared, |i| state.out_scdc[i]);
    let (next_track, hal_scdc) = if need_high_rate {
        if valid_out.is_some_and(|idx| write_sink_hdmi_scdc(io, state, idx, true)) {
            (ScdcTrack::Configured, HdmiScdcState::SinkConfigured)
        } else {
            // A failed write may still have reached the sink (e.g. STOP failed after ACKed data).
            let track = if valid_out.is_some() {
                ScdcTrack::Unconfirmed
            } else {
                prev
            };
            (track, HdmiScdcState::NotConfigured)
        }
    } else if prev == ScdcTrack::Cleared {
        (ScdcTrack::Cleared, HdmiScdcState::NotConfigured)
    } else {
        let mut cleared = false;
        let attempts = clear_attempts.max(1);
        if let Some(idx) = valid_out {
            for _ in 0..attempts {
                if write_sink_hdmi_scdc(io, state, idx, false) {
                    cleared = true;
                    break;
                }
            }
        }
        if cleared {
            (ScdcTrack::Cleared, HdmiScdcState::NotConfigured)
        } else {
            (ScdcTrack::Unconfirmed, HdmiScdcState::SinkConfigured)
        }
    };
    if let Some(idx) = valid_out {
        state.out_scdc[idx] = next_track;
        state.out_scdc_epoch[idx] = match next_track {
            ScdcTrack::Cleared => 0,
            ScdcTrack::Configured | ScdcTrack::Unconfirmed => write_epoch,
        };
    }
    if sor < GV100_MAX_SORS {
        state.sor_routes[sor].hdmi_scdc = hal_scdc;
    }
    ScdcSyncResult {
        hal: hal_scdc,
        prev_track: prev,
        sink_epoch: write_epoch,
    }
}

#[inline(never)]
fn sync_sor_hdmi_scdc(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    gpu_id: u32,
    sor: usize,
    out_idx: Option<usize>,
    need_high_rate: bool,
    clear_attempts: u8,
) -> HdmiScdcState {
    sync_sor_hdmi_scdc_tracked(
        io,
        state,
        gpu_id,
        sor,
        out_idx,
        need_high_rate,
        clear_attempts,
    )
    .hal
}

/// Converts a Volta `v03_00` RM channel class + instance into a [`DispChannelId`].
#[inline]
fn channel_id_from_class(rm_class: u32, instance: u32) -> Option<DispChannelId> {
    match rm_class {
        0xc37d => (instance == 0).then_some(DispChannelId::Core),
        0xc37e => {
            (instance < GV100_MAX_WINDOWS as u32).then_some(DispChannelId::Window(instance as u8))
        }
        0xc37b => (instance < GV100_MAX_WINDOWS as u32)
            .then_some(DispChannelId::WindowImm(instance as u8)),
        0xc37a => {
            (instance < GV100_MAX_HEADS as u32).then_some(DispChannelId::CursorImm(instance as u8))
        }
        _ => None,
    }
}

#[inline]
fn is_gv100_disp_channel_class(rm_class: u32) -> bool {
    matches!(rm_class, 0xc37d | 0xc37e | 0xc37b | 0xc37a)
}

#[inline]
fn chn_mask_set(mask: &mut [u64; 2], chn: u32) {
    let idx = (chn / 64) as usize;
    if idx < mask.len() {
        mask[idx] |= 1u64 << (chn % 64);
    }
}

#[inline]
fn chn_mask_clear(mask: &mut [u64; 2], chn: u32) {
    let idx = (chn / 64) as usize;
    if idx < mask.len() {
        mask[idx] &= !(1u64 << (chn % 64));
    }
}

#[inline]
#[cfg(test)]
fn chn_mask_test(mask: &[u64; 2], chn: u32) -> bool {
    let idx = (chn / 64) as usize;
    idx < mask.len() && (mask[idx] & (1u64 << (chn % 64))) != 0
}

#[inline]
fn has_any_tracked_channels(state: &Gv100DisplayState) -> bool {
    state
        .channels
        .iter()
        .any(|ch| ch.active || ch.pending_dealloc)
}

#[inline]
fn has_any_non_core_channels(state: &Gv100DisplayState) -> bool {
    state
        .channels
        .iter()
        .any(|ch| (ch.active || ch.pending_dealloc) && ch.rm_class != 0xc37d)
}

/// Rolls back a failed `init_on_engine` after `disp_state_load_v0300` succeeded: marks init
/// failed, attempts `disp_state_unload_v0300`, and either frees `ptr` or retains an inactive
/// `pending_retirement` record if unload could not be confirmed.
#[inline(never)]
fn rollback_failed_init(
    eng: &mut LiveEngine,
    ptr: *mut Gv100DisplayState,
    instmem_pa: u64,
    caps: DispCapsV0300,
) {
    set_init_failed(eng, true);
    let state = unsafe { &mut *ptr };
    state.loaded = false;
    let unload_res = {
        let mut io = EngineDispIo(eng);
        nvdisp_v0300::disp_state_unload_v0300(&mut io, caps.num_heads)
    };
    if unload_res.is_ok() {
        unsafe { Gv100DisplayState::free_boxed(ptr) };
    } else {
        state.instmem_pa = instmem_pa;
        state.caps = caps;
        state.instmem_loaded = true;
        state.pending_retirement = true;
        eng.gv100_display = ptr;
    }
}

#[inline(never)]
fn free_channels_matching(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    clear_binds: bool,
    mut pred: impl FnMut(&HwDispChannel) -> bool,
) -> Result<(), NvStatus> {
    let mut delay = busy_delay;
    let mut first_err: Option<NvStatus> = None;
    for i in 0..MAX_HW_DISP_CHANNELS {
        let ch = state.channels[i];
        if (ch.active || ch.pending_dealloc) && pred(&ch) {
            let chn = usize::from(ch.chn_num);
            if chn < EXCEPT_CHANNEL_SLOTS {
                state.exc_pending_restart_retries[chn] = 0;
            }
            #[cfg(not(nv_rs_edu_guest))]
            crate::ga10x_events::gv100_retire_channel_exc(eng.gpu_id, ch.chn_num);
            let dealloc_res =
                if let Some(ch_id) = channel_id_from_class(ch.rm_class, u32::from(ch.instance)) {
                    let mut io = EngineDispIo(eng);
                    nvdisp_v0300::free_channel(&mut io, ch_id, &mut delay)
                } else {
                    Ok(())
                };
            match dealloc_res {
                Ok(()) => {
                    if clear_binds {
                        let _ = clear_binds_matching(eng, state, |b| {
                            b.client_gen == ch.client_gen && b.chn_num == u32::from(ch.chn_num)
                        });
                    }
                    if chn < EXCEPT_CHANNEL_SLOTS {
                        state.exc_pending_restart_retries[chn] = 0;
                    }
                    chn_mask_clear(&mut state.exc_failed_chn_mask, u32::from(ch.chn_num));
                    chn_mask_clear(
                        &mut state.exc_unconfirmed_restart_mask,
                        u32::from(ch.chn_num),
                    );
                    #[cfg(not(nv_rs_edu_guest))]
                    crate::ga10x_events::gv100_retire_channel_exc(eng.gpu_id, ch.chn_num);
                    state.channels[i] = HwDispChannel::default();
                }
                Err(st) => {
                    // Retain the channel record and its pushbuffer backing references until
                    // `DEALLOC` is confirmed on a later retry or device recovery.
                    state.channels[i].active = false;
                    state.channels[i].pending_dealloc = true;
                    if first_err.is_none() {
                        first_err = Some(st);
                    }
                }
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Initializes Volta GV100 NvDisplay `v03_00` hardware on `eng` using the reserved 64 KiB
/// `DisplayInstanceMemory` at `instmem_pa` and populating the heap-resident VBIOS DCB 4.1
/// `board` topology in place (avoiding any `BoardDisplayInfo` stack frame).
#[inline(never)]
pub(crate) fn init_on_engine(
    eng: &mut LiveEngine,
    instmem_pa: u64,
    populate_board: impl FnOnce(&mut BoardDisplayInfo),
) -> Result<(), NvStatus> {
    if let Err(st) = nvdisp_instmem::validate_instmem_pa(instmem_pa) {
        set_init_failed(eng, true);
        return Err(st);
    }
    if !teardown_on_engine(eng) {
        set_init_failed(eng, true);
        return Err(NvStatus::STATE_IN_USE);
    }
    set_init_failed(eng, false);

    let Some(ptr) = Gv100DisplayState::alloc_boxed() else {
        set_init_failed(eng, true);
        return Err(NvStatus(NV_ERR_NO_MEMORY));
    };
    let state = unsafe { &mut *ptr };
    populate_board(&mut state.board);

    // Zero 64 KiB DisplayInstanceMemory via PRAMIN and flush before pointing PDISP at it.
    let load_res = (|| {
        eng.pramin_zero_checked(instmem_pa, nvdisp_instmem::INSTMEM_SIZE_BYTES)?;
        eng.flush_bus_checked()?;
        let mut io = EngineDispIo(eng);
        nvdisp_v0300::disp_state_load_v0300(&mut io, instmem_pa, InstMemTarget::PhysNvm)
    })();
    let caps = match load_res {
        Ok(c) => c,
        Err(st) => {
            set_init_failed(eng, true);
            if st == NvStatus::STATE_IN_USE {
                // `INST_MEM0.VALID` rollback was not confirmed: retain an inactive
                // pending-retirement record so teardown retries invalidation without routing
                // live display work through it.
                state.instmem_pa = instmem_pa;
                state.instmem_loaded = true;
                state.pending_retirement = true;
                eng.gv100_display = ptr;
            } else {
                unsafe { Gv100DisplayState::free_boxed(ptr) };
            }
            return Err(st);
        }
    };

    // Supervisor + exception IRQ setup is a prerequisite for publishing a live display runtime.
    // Optional AUX port initialization remains independent of supervisor readiness.
    let sv_irq_res = {
        let mut io = EngineDispIo(eng);
        nvdisp_v0300::enable_supervisor_and_exception_irqs(
            &mut io,
            caps.window_mask,
            caps.head_mask,
        )
    };
    if let Err(st) = sv_irq_res {
        rollback_failed_init(eng, ptr, instmem_pa, caps);
        return Err(st);
    }

    let aux_mask = state.volta_aux_port_mask();
    {
        let mut io = EngineDispIo(eng);
        for port in 0u8..GV100_MAX_AUX_PORTS {
            if ((aux_mask >> port) & 1) != 0 {
                let _ = dp_aux::dp_aux_init_port(&mut io, DpAuxArch::Volta, port);
            }
        }
        if aux_mask != 0 {
            let _ = nvdisp_v0300::enable_pmgr_aux_intr(&mut io, aux_mask);
        }
    }

    state.instmem_pa = instmem_pa;
    state.loaded = true;
    state.instmem_loaded = true;
    state.pending_retirement = false;
    state.caps = caps;
    state.boot_display_mask = state.board.boot_display_mask();
    if state.boot_display_mask == 0 {
        let sup = state.board.supported_display_mask();
        if sup != 0 {
            state.boot_display_mask = 1u32 << sup.trailing_zeros();
        }
    }
    for (s, route) in state.sor_routes.iter_mut().enumerate() {
        *route = SorRouteHint {
            pad_link: (s as u8).min(5),
            ..SorRouteHint::default()
        };
    }
    for slot in state.out_scdc.iter_mut() {
        *slot = ScdcTrack::Cleared;
    }
    for out_idx in 0..state.board.outputs.output_count() {
        if let Some(out) = state.board.outputs.get(out_idx) {
            if out.entry.or_mask != 0 {
                let sor = out.entry.or_mask.trailing_zeros() as usize;
                if sor < GV100_MAX_SORS {
                    state.sor_routes[sor].pad_link = state.board.pad_link_for_output(out_idx);
                }
            }
        }
    }

    #[cfg(not(nv_rs_edu_guest))]
    if let Err(st) = crate::ga10x_events::gv100_set_display_enabled(
        eng.pci,
        eng.gpu_id,
        true,
        caps.num_heads,
        aux_mask,
    ) {
        rollback_failed_init(eng, ptr, instmem_pa, caps);
        return Err(st);
    }

    eng.gv100_display = ptr;
    LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// Tears down all hardware display channels (non-Core first, then Core), unloads PDISP
/// state & instance memory, and frees `Gv100DisplayState`. Returns `true` iff all channels
/// and `INST_MEM0.VALID` are confirmed inactive (or no display state existed); returns `false`
/// and retains an inactive `pending_retirement` record for retry when retirement could not be
/// confirmed. Safe to call on headless GPUs.
#[inline(never)]
pub(crate) fn teardown_on_engine(eng: &mut LiveEngine) -> bool {
    let ptr = eng.gv100_display;
    if ptr.is_null() {
        set_init_failed(eng, false);
        return true;
    }
    let state = unsafe { &mut *ptr };
    let was_loaded = state.loaded;
    if was_loaded {
        state.loaded = false;
        #[cfg(not(nv_rs_edu_guest))]
        let _ = crate::ga10x_events::gv100_set_display_enabled(eng.pci, eng.gpu_id, false, 0, 0);
    }
    // Keep `LIVE_GV100_DISPLAY_COUNT` held until retirement finishes (and mark failed BEFORE
    // decrementing it on any failure path) so lockless `any_active_or_failed()` never observes
    // both counts as zero mid-retirement and falls back to synthetic display stubs.
    let finish_fail = |eng: &mut LiveEngine| -> bool {
        set_init_failed(eng, true);
        if was_loaded {
            LIVE_GV100_DISPLAY_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        false
    };

    if eng.pci.is_null() {
        if state.instmem_loaded || has_any_tracked_channels(state) {
            state.pending_retirement = true;
            return finish_fail(eng);
        }
        eng.gv100_display = ptr::null_mut();
        unsafe { Gv100DisplayState::free_boxed(ptr) };
        set_init_failed(eng, false);
        if was_loaded {
            LIVE_GV100_DISPLAY_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        return true;
    }

    // Always retire every non-Core channel BEFORE deallocating Core (`_nv022650rm` inverse order).
    // Never enter the Core deallocation pass while any non-Core channel remains tracked.
    let _ = free_channels_matching(eng, state, false, |ch| ch.rm_class != 0xc37d);
    if has_any_non_core_channels(state) {
        state.pending_retirement = true;
        return finish_fail(eng);
    }
    let _ = free_channels_matching(eng, state, false, |ch| ch.rm_class == 0xc37d);
    if has_any_tracked_channels(state) {
        // Do not invalidate instance memory while any hardware channel failed `DEALLOC`.
        state.pending_retirement = true;
        return finish_fail(eng);
    }
    if state.instmem_loaded {
        let mut io = EngineDispIo(eng);
        let num_heads = if state.caps.num_heads != 0 {
            state.caps.num_heads
        } else {
            GV100_MAX_HEADS as u8
        };
        if nvdisp_v0300::disp_state_unload_v0300(&mut io, num_heads).is_err() {
            state.pending_retirement = true;
            return finish_fail(eng);
        }
        state.instmem_loaded = false;
    }
    eng.gv100_display = ptr::null_mut();
    unsafe { Gv100DisplayState::free_boxed(ptr) };
    set_init_failed(eng, false);
    if was_loaded {
        LIVE_GV100_DISPLAY_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
    true
}

/// Unconditionally frees `eng.gv100_display` and synchronizes live/failed display counters
/// after a hot-removed PCI device's DMA drain has completed (`retire_removed_pci`), when
/// hardware retirement is no longer possible or needed, so the engine slot can be reused.
#[inline(never)]
pub(crate) fn force_free_on_engine(eng: &mut LiveEngine) {
    let ptr = eng.gv100_display;
    let mut was_loaded = false;
    if !ptr.is_null() {
        let state = unsafe { &mut *ptr };
        was_loaded = state.loaded;
        if was_loaded {
            state.loaded = false;
            #[cfg(not(nv_rs_edu_guest))]
            let _ =
                crate::ga10x_events::gv100_set_display_enabled(eng.pci, eng.gpu_id, false, 0, 0);
        }
        eng.gv100_display = ptr::null_mut();
        unsafe { Gv100DisplayState::free_boxed(ptr) };
    }
    set_init_failed(eng, false);
    if was_loaded {
        LIVE_GV100_DISPLAY_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Returns `true` when `eng` has an initialized, live GV100 display runtime ready for work.
#[inline]
pub(crate) fn is_active(eng: &LiveEngine) -> bool {
    !eng.gv100_display.is_null()
        && unsafe {
            let s = &*eng.gv100_display;
            s.loaded && !s.pending_retirement
        }
}

/// Returns `true` when `eng` holds unconfirmed display retirement work (channels or instmem).
#[inline]
pub(crate) fn has_pending_retirement(eng: &LiveEngine) -> bool {
    !eng.gv100_display.is_null() && unsafe { (*eng.gv100_display).pending_retirement }
}

/// Returns `true` when a display-equipped GV100 GPU failed display initialization or is pending
/// retirement (so callers never silently fall back to synthetic display stubs or unbacked handles).
#[inline]
pub(crate) fn is_failed_or_pending_retirement(eng: &LiveEngine) -> bool {
    eng.gv100_display_init_failed || has_pending_retirement(eng)
}

// ============================================================================
// DisplayInstanceMemory ContextDMA Table (`0x0002`, PRAMIN + FB Flush)
// ============================================================================

#[inline(never)]
fn rebuild_instmem_bitmaps(state: &mut Gv100DisplayState) {
    // Volatile stores prevent LLVM loop-idiom recognition from emitting `memset` GOT calls.
    for slot in state.hash_slot_used.iter_mut() {
        unsafe { ptr::write_volatile(slot, 0) };
    }
    for slot in state.inst_32b_used.iter_mut() {
        unsafe { ptr::write_volatile(slot, 0) };
    }
    for b in state.binds.as_slice().iter() {
        nvdisp_instmem::mark_hash_used(&mut state.hash_slot_used, u32::from(b.hash_slot));
        nvdisp_instmem::mark_inst_used(&mut state.inst_32b_used, b.inst_32b_idx);
    }
}

/// Retries any `pending_cleanup` binding for `(client, h_ctxdma, chn_num)`.
/// Returns `Ok(retired)` if no matching `pending_cleanup` binding remains (with `retired == true`
/// iff at least one was removed), or `Err(retired)` if cleanup still failed.
#[inline(never)]
fn retry_pending_bind(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    client: u32,
    h_ctxdma: u32,
    chn_num: u32,
) -> Result<bool, bool> {
    if !state.binds.as_slice().iter().any(|b| {
        b.pending_cleanup && b.client == client && b.ctxdma == h_ctxdma && b.chn_num == chn_num
    }) {
        return Ok(false);
    }
    let before = state.binds.len();
    let res = clear_binds_matching(eng, state, |b| {
        b.pending_cleanup && b.client == client && b.ctxdma == h_ctxdma && b.chn_num == chn_num
    });
    let retired = state.binds.len() < before;
    match res {
        Ok(()) => Ok(retired),
        Err(_) => Err(retired),
    }
}

/// Writes a 5-dword ContextDMA descriptor + 2-dword 10-bit hash entry into the GPU's
/// 64 KiB `DisplayInstanceMemory` via PRAMIN and flushes FB.
///
/// Reserves tracking capacity and hash/descriptor slots BEFORE touching PRAMIN. If publication
/// or bus flush fails after hardware may have been touched, attempts clear + flush; releases
/// slots only if cleanup confirms, otherwise retains a `pending_cleanup` record keeping the
/// slots reserved.
///
/// Returns `(status, retired_pending)` where `retired_pending` is `true` iff a prior
/// `pending_cleanup` binding for `(client, h_ctxdma, chn_num)` was retired during this call
/// (even if the subsequent new bind fails, so callers sweep affected display orphans).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn bind_ctxdma_raw(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    client: u32,
    h_ctxdma: u32,
    h_mem: u32,
    chn_num: u32,
    phys_addr: u64,
    limit: u64,
    target: u32,
    block_linear: bool,
    read_only: bool,
) -> (u32, bool) {
    if !state.loaded || state.pending_retirement || state.instmem_pa == 0 {
        return (NV_ERR_NOT_SUPPORTED, false);
    }
    if (phys_addr & 0xfff) != 0 {
        return (NV_ERR_INVALID_OBJECT_BUFFER, false);
    }
    // Retry any pending cleanup for this exact `(client, h_ctxdma, chn_num)` before checking live.
    let retired_pending = match retry_pending_bind(eng, state, client, h_ctxdma, chn_num) {
        Ok(r) => r,
        Err(r) => return (NV_ERR_STATE_IN_USE, r),
    };
    let client_gen = match state.ensure_client_gen(client) {
        Ok(g) => g,
        Err(st) => return (st, retired_pending),
    };
    if state.binds.as_slice().iter().any(|b| {
        !b.pending_cleanup
            && b.client == client
            && b.client_gen == client_gen
            && b.ctxdma == h_ctxdma
            && b.chn_num == chn_num
    }) {
        return (NV_OK, retired_pending);
    }

    // Reserve tracking capacity BEFORE allocating or touching hardware slots.
    if !state.binds.reserve_one() {
        return (NV_ERR_NO_MEMORY, retired_pending);
    }

    let (inst_32b_idx, fresh_desc) = if let Some(b) = state.binds.as_slice().iter().find(|b| {
        !b.pending_cleanup
            && b.client == client
            && b.client_gen == client_gen
            && b.ctxdma == h_ctxdma
    }) {
        (b.inst_32b_idx, false)
    } else {
        let Some(idx) =
            nvdisp_instmem::alloc_inst_32b_slot(&state.inst_32b_used, &mut state.next_inst_idx)
        else {
            return (NV_ERR_NO_MEMORY, retired_pending);
        };
        (idx, true)
    };

    let Some(slot) =
        nvdisp_instmem::probe_free_hash_slot(&state.hash_slot_used, client, h_ctxdma, chn_num)
    else {
        return (NV_ERR_NO_MEMORY, retired_pending);
    };

    // Reserve both slots and record the pending-cleanup tracking entry BEFORE PRAMIN writes so
    // any partial/unconfirmed hardware write stays reserved and cannot be reused.
    let rec = DispInstBind {
        client,
        client_gen,
        ctxdma: h_ctxdma,
        h_mem,
        chn_num,
        hash_slot: slot as u16,
        inst_32b_idx,
        pending_cleanup: true,
    };
    let Some(bind_idx) = state.binds.push(rec) else {
        return (NV_ERR_NO_MEMORY, retired_pending);
    };
    nvdisp_instmem::mark_inst_used(&mut state.inst_32b_used, inst_32b_idx);
    nvdisp_instmem::mark_hash_used(&mut state.hash_slot_used, slot);

    if fresh_desc {
        let desc_pa = state.instmem_pa + nvdisp_instmem::descriptor_offset(inst_32b_idx);
        let desc = nvdisp_instmem::encode_ctxdma_descriptor(
            phys_addr,
            limit,
            target,
            block_linear,
            read_only,
        );
        if eng.pramin_write_words_checked(desc_pa, &desc).is_err() {
            // Hash entry was never touched; descriptor slot stays unused once removed.
            state.binds.as_mut_slice()[bind_idx].hash_slot = u16::MAX;
            state.binds.retain(|b| b.hash_slot != u16::MAX);
            rebuild_instmem_bitmaps(state);
            return (NV_ERR_GENERIC, retired_pending);
        }
    }

    let entry = nvdisp_instmem::encode_hash_entry(client, h_ctxdma, chn_num, inst_32b_idx);
    let ht_pa = state.instmem_pa + nvdisp_instmem::hash_slot_offset(slot);
    if eng.pramin_write_words_checked(ht_pa, &entry).is_err() || eng.flush_bus_checked().is_err() {
        // Hardware hash table may have been touched; release slots ONLY after confirmed clear+flush.
        let rollback_ok = eng.pramin_write_words_checked(ht_pa, &[0, 0]).is_ok()
            && eng.flush_bus_checked().is_ok();
        if rollback_ok {
            state.binds.as_mut_slice()[bind_idx].hash_slot = u16::MAX;
            state.binds.retain(|b| b.hash_slot != u16::MAX);
            rebuild_instmem_bitmaps(state);
            return (NV_ERR_GENERIC, retired_pending);
        }
        // Hash entry rollback was not confirmed (`pending_cleanup` retained): report
        // `NV_ERR_STATE_IN_USE` (0x63) so callers (e.g. CRC notifier setup) retain coherent DMA
        // backing until the hash entry is cleared or the display client/channel is quiesced.
        return (NV_ERR_STATE_IN_USE, retired_pending);
    }

    state.binds.as_mut_slice()[bind_idx].pending_cleanup = false;
    (NV_OK, retired_pending)
}

/// Clears PRAMIN hash entries for all bindings matching `predicate`, releasing slots ONLY after
/// BOTH PRAMIN zeroing and bus flush confirm. Retains any unconfirmed binding as
/// `pending_cleanup = true` (keeping its hash and shared descriptor slots reserved) and returns
/// `Err(NV_ERR_STATE_IN_USE)` so explicit callers can retry.
#[inline(never)]
fn clear_binds_matching(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    mut predicate: impl FnMut(&DispInstBind) -> bool,
) -> Result<(), u32> {
    let instmem_pa = state.instmem_pa;
    let len = state.binds.len();
    let mut any_matched = false;
    let mut any_written = false;
    let mut any_write_failed = false;

    // Pass 1: attempt PRAMIN hash clear for every matching entry; tag cleared-in-PRAMIN rows
    // temporarily by setting `pending_cleanup = true` and recording in a compact bitset or
    // via a second field — since `hash_slot < 1024`, bit 15 (`0x8000`) marks "PRAMIN cleared,
    // awaiting flush confirmation".
    const HASH_CLEARED_BIT: u16 = 0x8000;
    for i in 0..len {
        let b = state.binds.as_slice()[i];
        if predicate(&b) {
            any_matched = true;
            let raw_slot = b.hash_slot & !HASH_CLEARED_BIT;
            let ht_pa = instmem_pa + nvdisp_instmem::hash_slot_offset(u32::from(raw_slot));
            if eng.pramin_write_words_checked(ht_pa, &[0, 0]).is_ok() {
                state.binds.as_mut_slice()[i].hash_slot = raw_slot | HASH_CLEARED_BIT;
                any_written = true;
            } else {
                state.binds.as_mut_slice()[i].pending_cleanup = true;
                any_write_failed = true;
            }
        }
    }
    if !any_matched {
        return Ok(());
    }

    let flush_ok = !any_written || eng.flush_bus_checked().is_ok();
    if flush_ok {
        state
            .binds
            .retain(|b| (b.hash_slot & HASH_CLEARED_BIT) == 0);
        rebuild_instmem_bitmaps(state);
    } else {
        for b in state.binds.as_mut_slice().iter_mut() {
            if (b.hash_slot & HASH_CLEARED_BIT) != 0 {
                b.hash_slot &= !HASH_CLEARED_BIT;
                b.pending_cleanup = true;
            }
        }
    }

    if any_write_failed || !flush_ok {
        Err(NV_ERR_STATE_IN_USE)
    } else {
        Ok(())
    }
}

/// Validates `ctxdma_flags` and `(offset, limit)` against `backing_size`, returning
/// `(clamped_limit, block_linear, read_only)`.
#[inline]
fn compute_ctxdma_attrs(
    backing_size: u64,
    ctxdma_flags: u32,
    ctxdma_offset: u64,
    ctxdma_limit: u64,
    default_bl: bool,
) -> Result<(u64, bool, bool), u32> {
    let kind_mode = (ctxdma_flags >> 16) & 3;
    if kind_mode == 3 {
        return Err(NV_ERR_INVALID_STATE);
    }
    if backing_size == 0 || ctxdma_offset >= backing_size {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    let max_lim = (backing_size - ctxdma_offset) - 1;
    let lim = if ctxdma_limit != 0 {
        ctxdma_limit.min(max_lim)
    } else {
        max_lim
    };
    let bl = match kind_mode {
        1 => true,
        2 => false,
        _ => default_bl,
    };
    Ok((lim, bl, (ctxdma_flags & 3) == 1))
}

/// Resolves contiguous system-memory DMA address across `[offset, offset + span)`.
#[inline(never)]
fn resolve_sysmem_contiguous_dma(
    eng: &LiveEngine,
    pages: u64,
    contiguous: bool,
    offset: u64,
    span: u64,
) -> Result<u64, u32> {
    if span == 0 {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    let start_pg = offset >> 12;
    let end_pg = offset
        .checked_add(span - 1)
        .ok_or(NV_ERR_INVALID_ARGUMENT)?
        >> 12;
    let first_dma = eng
        .sysmem_page_dma(pages, start_pg)
        .filter(|&p| p != 0)
        .ok_or(NV_ERR_INVALID_STATE)?;
    if end_pg > start_pg && !contiguous {
        let mut prev = first_dma;
        for pg in (start_pg + 1)..=end_pg {
            let dma = eng
                .sysmem_page_dma(pages, pg)
                .ok_or(NV_ERR_INVALID_ARGUMENT)?;
            if dma != prev.saturating_add(0x1000) {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            prev = dma;
        }
    }
    first_dma
        .checked_add(offset & 0xfff)
        .ok_or(NV_ERR_INVALID_ARGUMENT)
}

/// Verifies that `(h_client, h_ctxdma)` in `node.classes` (when present) is a `ContextDma`
/// whose stored and ancestor-device GPU identity both match `expected_gpu_id`.
#[inline]
fn ctxdma_matches_gpu(node: &Node, h_client: u32, h_ctxdma: u32, expected_gpu_id: u32) -> bool {
    match node.classes.find(h_client, h_ctxdma) {
        Some(ctx_en) => {
            ctx_en.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma
                && ctx_en.gpu_id == expected_gpu_id
                && node
                    .classes
                    .ancestor_device(h_client, h_ctxdma)
                    .is_none_or(|d| d.gpu_id == expected_gpu_id)
        }
        None => true,
    }
}

/// Resolves `(phys_addr, limit, target, block_linear, read_only, h_mem)` for `(client, h_ctxdma)`
/// from either `Gv100DisplayState`'s modeset tables or `Node`'s RM object/memory tables, enforcing
/// that both the ContextDMA and its backing memory belong to `eng.gpu_id`.
#[inline(never)]
fn resolve_ctxdma_backing(
    eng: &LiveEngine,
    state: &Gv100DisplayState,
    node: Option<&Node>,
    client: u32,
    h_ctxdma: u32,
) -> Result<(u64, u64, u32, bool, bool, u32), u32> {
    if let Some(n) = node {
        if !ctxdma_matches_gpu(n, client, h_ctxdma, eng.gpu_id) {
            return Err(NV_ERR_INVALID_OBJECT_HANDLE);
        }
    }
    let cur_gen = state.lookup_client_gen(client);
    if let Some(c) = state
        .ctxdmas
        .as_slice()
        .iter()
        .find(|c| c.client == client && c.client_gen == cur_gen && c.h_ctxdma == h_ctxdma)
    {
        if let Some(m) = state
            .mems
            .as_slice()
            .iter()
            .find(|m| m.client == client && m.client_gen == cur_gen && m.h_mem == c.h_mem)
        {
            if let Some(n) = node {
                if let Some(rm_mem) = n.classes.memory.find(client, c.h_mem) {
                    if rm_mem.gpu != eng.gpu_id {
                        return Err(NV_ERR_INVALID_OBJECT_HANDLE);
                    }
                }
            }
            let (lim, bl, ro) = compute_ctxdma_attrs(
                m.size,
                c.flags,
                c.offset,
                c.limit,
                m.is_vidmem && m.pte_kind != 0,
            )?;
            let target = if m.is_vidmem {
                nvdisp_instmem::CTXDMA_TARGET_PHYS_NVM
            } else {
                nvdisp_instmem::CTXDMA_TARGET_PHYS_PCI_COHERENT
            };
            let phys = m
                .phys_addr
                .checked_add(c.offset)
                .ok_or(NV_ERR_INVALID_ARGUMENT)?;
            return Ok((phys, lim, target, bl, ro, c.h_mem));
        }
        let node = node.ok_or(NV_ERR_INVALID_OBJECT_HANDLE)?;
        let (phys, lim, target, bl, ro) =
            resolve_node_mem_for_ctxdma(eng, node, client, c.h_mem, c.flags, c.offset, c.limit)?;
        return Ok((phys, lim, target, bl, ro, c.h_mem));
    }

    let node = node.ok_or(NV_ERR_INVALID_OBJECT_HANDLE)?;
    let entry = node
        .classes
        .find(client, h_ctxdma)
        .ok_or(NV_ERR_INVALID_OBJECT_HANDLE)?;
    let (phys, lim, target, bl, ro) = resolve_node_mem_for_ctxdma(
        eng,
        node,
        client,
        entry.instance,
        entry.ctxdma_flags,
        entry.ctxdma_offset,
        entry.ctxdma_limit,
    )?;
    Ok((phys, lim, target, bl, ro, entry.instance))
}

#[inline(never)]
fn resolve_node_mem_for_ctxdma(
    eng: &LiveEngine,
    node: &Node,
    client: u32,
    h_mem: u32,
    ctxdma_flags: u32,
    ctxdma_offset: u64,
    ctxdma_limit: u64,
) -> Result<(u64, u64, u32, bool, bool), u32> {
    let mem = node
        .classes
        .memory
        .find(client, h_mem)
        .ok_or(NV_ERR_INVALID_OBJECT_HANDLE)?;
    if mem.gpu != eng.gpu_id {
        return Err(NV_ERR_INVALID_OBJECT_HANDLE);
    }
    if let Some(mem_en) = node.classes.find(client, h_mem) {
        if mem_en.gpu_id != eng.gpu_id
            || node
                .classes
                .ancestor_device(client, h_mem)
                .is_some_and(|d| d.gpu_id != eng.gpu_id)
        {
            return Err(NV_ERR_INVALID_OBJECT_HANDLE);
        }
    }
    match mem.backing {
        nv_rs_core::rmapi::memory::Backing::Video {
            offset,
            bytes,
            pte_kind,
            scatter_id,
            ..
        } => {
            if scatter_id != 0 {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            let (lim, bl, ro) = compute_ctxdma_attrs(
                bytes,
                ctxdma_flags,
                ctxdma_offset,
                ctxdma_limit,
                pte_kind != 0,
            )?;
            let phys = offset
                .checked_add(ctxdma_offset)
                .ok_or(NV_ERR_INVALID_ARGUMENT)?;
            Ok((phys, lim, nvdisp_instmem::CTXDMA_TARGET_PHYS_NVM, bl, ro))
        }
        nv_rs_core::rmapi::memory::Backing::System {
            pages, contiguous, ..
        } => {
            let (lim, bl, ro) =
                compute_ctxdma_attrs(mem.size, ctxdma_flags, ctxdma_offset, ctxdma_limit, false)?;
            let span = lim.checked_add(1).ok_or(NV_ERR_INVALID_ARGUMENT)?;
            let phys = resolve_sysmem_contiguous_dma(eng, pages, contiguous, ctxdma_offset, span)?;
            Ok((
                phys,
                lim,
                nvdisp_instmem::CTXDMA_TARGET_PHYS_PCI_COHERENT,
                bl,
                ro,
            ))
        }
        _ => Err(NV_ERR_INVALID_ARGUMENT),
    }
}

/// Resolves the `v03_00` hardware channel number (`0` Core, `1+w` Win, `33+w` WinIm, `0x7f` NvDisplay)
/// for `(client, h_channel)` from either `Gv100DisplayState` or `Node`.
#[inline(never)]
fn resolve_disp_channel_num(
    state: &Gv100DisplayState,
    node: Option<&Node>,
    client: u32,
    h_channel: u32,
) -> Option<u32> {
    if let Some(idx) = state.find_channel_by_handle(client, h_channel) {
        return Some(u32::from(state.channels[idx].chn_num));
    }
    let node = node?;
    let obj = node.server.object(client, h_channel)?;
    if matches!(
        obj.class,
        0xc370 | 0xc570 | 0xc670 | 0xc770 | 0xc970 | 0xca70 | 0xcb70
    ) {
        return Some(0x7f);
    }
    let inst = node
        .classes
        .find(client, h_channel)
        .map_or(0, |e| e.instance);
    let dc = DispChannelClass::from_rm_class(obj.class).ok()?;
    display_channels::nvdisp_v0300_channel_num(dc, inst, 0xff, 0xffff_ffff).ok()
}

/// Handles `nv_rs_modeset_gsp_register_mem` for a live display-equipped GV100 GPU, returning
/// `Ok(prev_entry)` on success so the caller can atomically roll back if native RM registration
/// fails.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn modeset_register_mem(
    eng: &mut LiveEngine,
    h_client: u32,
    h_device: u32,
    h_memory: u32,
    h_class: u32,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
    _flags: u32,
) -> Result<Option<DispRegisteredMem>, u32> {
    if !is_active(eng) {
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    if h_client == 0 || h_device == 0 || h_memory == 0 || size == 0 {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    let state = unsafe { &mut *eng.gv100_display };
    let client_gen = state.ensure_client_gen(h_client)?;
    let rec = DispRegisteredMem {
        client: h_client,
        client_gen,
        device: h_device,
        h_mem: h_memory,
        is_vidmem: matches!(h_class, 0 | 0x0040 | 0x0082),
        phys_addr,
        size,
        pte_kind,
    };
    if let Some(m) = state
        .mems
        .as_mut_slice()
        .iter_mut()
        .find(|m| m.client == h_client && m.client_gen == client_gen && m.h_mem == h_memory)
    {
        let prev = *m;
        *m = rec;
        return Ok(Some(prev));
    }
    if state.mems.push(rec).is_some() {
        Ok(None)
    } else {
        Err(NV_ERR_INSUFFICIENT_RESOURCES)
    }
}

/// Rolls back a `modeset_register_mem` insertion or update when paired native RM registration
/// fails.
#[inline(never)]
pub(crate) fn modeset_rollback_mem(
    eng: &mut LiveEngine,
    h_client: u32,
    h_memory: u32,
    prev: Option<DispRegisteredMem>,
) {
    if eng.gv100_display.is_null() {
        return;
    }
    let state = unsafe { &mut *eng.gv100_display };
    let cur_gen = state.lookup_client_gen(h_client);
    match prev {
        Some(old) => {
            if let Some(m) = state.mems.as_mut_slice().iter_mut().find(|m| {
                m.client == h_client && m.client_gen == old.client_gen && m.h_mem == h_memory
            }) {
                *m = old;
            }
        }
        None => {
            state.mems.retain(|m| {
                !(m.client == h_client && m.client_gen == cur_gen && m.h_mem == h_memory)
            });
        }
    }
}

/// Handles `nv_rs_modeset_gsp_alloc_ctxdma` for a live display-equipped GV100 GPU.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn modeset_alloc_ctxdma(
    eng: &mut LiveEngine,
    node: Option<&Node>,
    h_client: u32,
    h_device: u32,
    h_ctxdma: u32,
    h_memory: u32,
    flags: u32,
    offset: u64,
    limit: u64,
) -> u32 {
    if !is_active(eng) {
        return NV_ERR_NOT_SUPPORTED;
    }
    if h_client == 0 || h_device == 0 || h_ctxdma == 0 || h_memory == 0 {
        return NV_ERR_INVALID_ARGUMENT;
    }
    let state = unsafe { &mut *eng.gv100_display };
    let client_gen = match state.ensure_client_gen(h_client) {
        Ok(g) => g,
        Err(st) => return st,
    };
    let has_mem = state
        .mems
        .as_slice()
        .iter()
        .any(|m| m.client == h_client && m.client_gen == client_gen && m.h_mem == h_memory)
        || node.is_some_and(|n| {
            n.classes
                .memory
                .find(h_client, h_memory)
                .is_some_and(|m| m.gpu == eng.gpu_id)
        });
    if !has_mem {
        return NV_ERR_INVALID_OBJECT_HANDLE;
    }
    let rec = DispRegisteredCtxDma {
        client: h_client,
        client_gen,
        device: h_device,
        h_ctxdma,
        h_mem: h_memory,
        flags,
        offset,
        limit,
    };
    if let Some(c) = state
        .ctxdmas
        .as_mut_slice()
        .iter_mut()
        .find(|c| c.client == h_client && c.client_gen == client_gen && c.h_ctxdma == h_ctxdma)
    {
        *c = rec;
        return NV_OK;
    }
    if state.ctxdmas.push(rec).is_some() {
        NV_OK
    } else {
        NV_ERR_INSUFFICIENT_RESOURCES
    }
}

/// Verifies that `(h_client, h_ctxdma)` and `(h_client, h_channel)` match `eng.gpu_id` with
/// consistent stored/ancestor GPU identity when tracked in `node.classes`, then resolves the
/// `v03_00` hardware channel number.
#[inline(never)]
fn resolve_verified_disp_channel_num(
    eng: &LiveEngine,
    state: &Gv100DisplayState,
    node: Option<&Node>,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> Result<u32, u32> {
    if let Some(n) = node {
        if !ctxdma_matches_gpu(n, h_client, h_ctxdma, eng.gpu_id)
            || !channel_matches_gpu(n, h_client, h_channel, eng.gpu_id)
        {
            return Err(NV_ERR_INVALID_OBJECT_HANDLE);
        }
    }
    resolve_disp_channel_num(state, node, h_client, h_channel).ok_or(NV_ERR_INVALID_OBJECT_HANDLE)
}

/// Handles `nv_rs_modeset_gsp_bind_ctxdma`, `NV_ESC_RM_BIND_CONTEXT_DMA` (`0x59`), and
/// `NV0002_CTRL_CMD_BIND_CONTEXTDMA` (`0x0002_0102`) for a live display-equipped GV100 GPU,
/// returning `(status, retired_pending)` so escape hooks run orphan sweeps only when a prior
/// pending binding was actually retired.
#[inline(never)]
fn bind_ctxdma_for_handle_checked(
    eng: &mut LiveEngine,
    node: Option<&Node>,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> (u32, bool) {
    if !is_active(eng) {
        return (NV_ERR_NOT_SUPPORTED, false);
    }
    if h_client == 0 || h_channel == 0 || h_ctxdma == 0 {
        return (NV_ERR_INVALID_ARGUMENT, false);
    }
    let state = unsafe { &mut *eng.gv100_display };
    let chn_num =
        match resolve_verified_disp_channel_num(eng, state, node, h_client, h_channel, h_ctxdma) {
            Ok(n) => n,
            Err(st) => return (st, false),
        };
    // Retry any prior `pending_cleanup` binding for `(h_client, h_ctxdma, chn_num)` BEFORE
    // resolving backing memory so a now-orphaned backing can still be retired and swept even if
    // the subsequent bind fails with `NV_ERR_INVALID_OBJECT_HANDLE`.
    let retired_before = match retry_pending_bind(eng, state, h_client, h_ctxdma, chn_num) {
        Ok(r) => r,
        Err(r) => return (NV_ERR_STATE_IN_USE, r),
    };
    let (phys_addr, limit, target, block_linear, read_only, h_mem) =
        match resolve_ctxdma_backing(eng, state, node, h_client, h_ctxdma) {
            Ok(v) => v,
            Err(st) => return (st, retired_before),
        };
    let (st, retired_raw) = bind_ctxdma_raw(
        eng,
        state,
        h_client,
        h_ctxdma,
        h_mem,
        chn_num,
        phys_addr,
        limit,
        target,
        block_linear,
        read_only,
    );
    (st, retired_before || retired_raw)
}

/// Handles `nv_rs_modeset_gsp_bind_ctxdma`, `NV_ESC_RM_BIND_CONTEXT_DMA` (`0x59`), and
/// `NV0002_CTRL_CMD_BIND_CONTEXTDMA` (`0x0002_0102`) for a live display-equipped GV100 GPU.
#[inline]
pub(crate) fn bind_ctxdma_for_handle(
    eng: &mut LiveEngine,
    node: Option<&Node>,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> u32 {
    bind_ctxdma_for_handle_checked(eng, node, h_client, h_channel, h_ctxdma).0
}

/// Handles `NV0002_CTRL_CMD_UNBIND_CONTEXTDMA` (`0x0002_0103`) on live GV100 display.
#[inline(never)]
pub(crate) fn unbind_ctxdma_for_handle(
    eng: &mut LiveEngine,
    node: Option<&Node>,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> u32 {
    if !is_active(eng) {
        return NV_ERR_NOT_SUPPORTED;
    }
    let state = unsafe { &mut *eng.gv100_display };
    let chn_num =
        match resolve_verified_disp_channel_num(eng, state, node, h_client, h_channel, h_ctxdma) {
            Ok(n) => n,
            Err(st) => return st,
        };
    let cur_gen = state.lookup_client_gen(h_client);
    match clear_binds_matching(eng, state, |b| {
        b.client == h_client
            && b.client_gen == cur_gen
            && b.ctxdma == h_ctxdma
            && b.chn_num == chn_num
    }) {
        Ok(()) => NV_OK,
        Err(st) => st,
    }
}

// ============================================================================
// Hardware Channel Allocation & Teardown (`0xC37D` / `0xC37E` / `0xC37B` / `0xC37A`)
// ============================================================================

/// Returns `true` when hardware reports `ch_id` is already allocated (not `DEALLOC`, and not a
/// Core firmware VBIOS/EFI channel eligible for clean takeover).
#[inline]
fn channel_hw_already_busy(
    io: &mut impl RegisterIo,
    ch_id: DispChannelId,
) -> Result<bool, NvStatus> {
    let status_reg = ch_id.chnstatus_reg()?;
    let raw = io.read32(status_reg)?;
    if bar0_poll::is_pri_fault_word(raw) {
        return Err(GPU_IS_LOST);
    }
    let cur_state = ch_id.state_from_status(raw);
    if cur_state == CHNSTATUS_STATE_DEALLOC {
        return Ok(false);
    }
    let is_core_firmware = matches!(ch_id, DispChannelId::Core)
        && ((CHNSTATUS_CORE_STATE_VBIOS_MIN..=CHNSTATUS_CORE_STATE_VBIOS_MAX).contains(&cur_state)
            || (CHNSTATUS_CORE_STATE_EFI_MIN..=CHNSTATUS_CORE_STATE_EFI_MAX).contains(&cur_state));
    Ok(!is_core_firmware)
}

/// Allocates and connects a live hardware Volta `v03_00` display channel, enforcing Core-first.
#[inline(never)]
pub(crate) fn alloc_hw_channel(
    eng: &mut LiveEngine,
    node: Option<&Node>,
    client: u32,
    h_object: u32,
    rm_class: u32,
    params: &[u8],
) -> Result<(), NvStatus> {
    if !is_active(eng) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    if let Some(n) = node {
        if !channel_matches_gpu(n, client, h_object, eng.gpu_id) {
            return Err(NvStatus(NV_ERR_INVALID_OBJECT_HANDLE));
        }
    }
    let inst = if params.len() >= 4 {
        le::idx::u32(params, 0)
    } else {
        0
    };
    let ch_id = channel_id_from_class(rm_class, inst).ok_or(NvStatus::INVALID_ARGUMENT)?;
    let chn_num = ch_id.channel_num()?;
    let state = unsafe { &mut *eng.gv100_display };

    // Enforce Core-first rule for all non-Core channels (`_nv022650rm`).
    if !matches!(ch_id, DispChannelId::Core) && !state.has_active_core() {
        return Err(NvStatus(NV_ERR_INVALID_STATE));
    }
    match ch_id {
        DispChannelId::Core => {}
        DispChannelId::Window(w) | DispChannelId::WindowImm(w)
            if w < state.caps.num_windows && ((state.caps.window_mask >> w) & 1) != 0 => {}
        DispChannelId::CursorImm(h)
            if h < state.caps.num_heads && ((state.caps.head_mask >> h) & 1) != 0 => {}
        _ => return Err(NvStatus::INVALID_ARGUMENT),
    }

    if state
        .channels
        .iter()
        .any(|c| (c.active || c.pending_dealloc) && c.chn_num == chn_num as u8)
    {
        return Err(NvStatus::STATE_IN_USE);
    }
    let slot_idx = state
        .channels
        .iter()
        .position(|c| !c.active && !c.pending_dealloc)
        .ok_or(NvStatus(NV_ERR_INSUFFICIENT_RESOURCES))?;
    let client_gen = state.ensure_client_gen(client).map_err(NvStatus)?;

    let mut delay = busy_delay;
    let (pb_ctxdma, pb_mem) = if ch_id.is_dma() {
        if params.len() < 16 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let h_buf = le::idx::u32(params, 4);
        if h_buf == 0 {
            return Err(NvStatus(NV_ERR_INVALID_OBJECT_HANDLE));
        }
        let (base_pa, ctx_limit, target_raw, _, _, h_mem) =
            resolve_ctxdma_backing(eng, state, node, client, h_buf).map_err(NvStatus)?;
        let pb_off = u64::from(le::idx::u32(params, 12));
        // Validate that at least one full 4 KiB pushbuffer page `[pb_off, pb_off + 0x1000)`
        // lies strictly inside the ContextDMA's inclusive `[0, ctx_limit]` backing range.
        if (pb_off & 0xfff) != 0
            || pb_off
                .checked_add(0xfff)
                .is_none_or(|pb_end| pb_end > ctx_limit)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let pb_pa = base_pa
            .checked_add(pb_off)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let cfg = DmaChannelAllocConfig {
            channel: ch_id,
            pb_pa,
            pb_target: InstMemTarget::from_raw(target_raw).ok_or(NvStatus::INVALID_ARGUMENT)?,
            client_id: client,
            subdev_mask: 1,
            intr_during_shutdown: matches!(ch_id, DispChannelId::Core),
        };
        let mut io = EngineDispIo(eng);
        // Distinguish a pre-existing busy HW channel from an unconfirmed rollback after PUT.
        if channel_hw_already_busy(&mut io, ch_id)? {
            return Err(NvStatus::STATE_IN_USE);
        }
        #[cfg(not(nv_rs_edu_guest))]
        crate::ga10x_events::gv100_activate_channel_exc(eng.gpu_id, chn_num as u8);
        let mut io = EngineDispIo(eng);
        if let Err(st) = nvdisp_v0300::alloc_dma_channel(&mut io, &cfg, &mut delay) {
            #[cfg(not(nv_rs_edu_guest))]
            crate::ga10x_events::gv100_retire_channel_exc(eng.gpu_id, chn_num as u8);
            if st == NvStatus::STATE_IN_USE {
                state.channels[slot_idx] = HwDispChannel {
                    active: false,
                    pending_dealloc: true,
                    client,
                    client_gen,
                    h_object: 0,
                    rm_class,
                    instance: inst as u8,
                    chn_num: chn_num as u8,
                    pb_ctxdma: h_buf,
                    pb_mem: h_mem,
                };
            }
            return Err(st);
        }
        (h_buf, h_mem)
    } else if let DispChannelId::CursorImm(h) = ch_id {
        let mut io = EngineDispIo(eng);
        if channel_hw_already_busy(&mut io, ch_id)? {
            return Err(NvStatus::STATE_IN_USE);
        }
        #[cfg(not(nv_rs_edu_guest))]
        crate::ga10x_events::gv100_activate_channel_exc(eng.gpu_id, chn_num as u8);
        let mut io = EngineDispIo(eng);
        if let Err(st) = nvdisp_v0300::alloc_cursor_channel(&mut io, h, &mut delay) {
            #[cfg(not(nv_rs_edu_guest))]
            crate::ga10x_events::gv100_retire_channel_exc(eng.gpu_id, chn_num as u8);
            if st == NvStatus::STATE_IN_USE {
                state.channels[slot_idx] = HwDispChannel {
                    active: false,
                    pending_dealloc: true,
                    client,
                    client_gen,
                    h_object: 0,
                    rm_class,
                    instance: inst as u8,
                    chn_num: chn_num as u8,
                    pb_ctxdma: 0,
                    pb_mem: 0,
                };
            }
            return Err(st);
        }
        (0, 0)
    } else {
        return Err(NvStatus::INVALID_ARGUMENT);
    };

    state.channels[slot_idx] = HwDispChannel {
        active: true,
        pending_dealloc: false,
        client,
        client_gen,
        h_object,
        rm_class,
        instance: inst as u8,
        chn_num: chn_num as u8,
        pb_ctxdma,
        pb_mem,
    };
    Ok(())
}

/// Retries ALL `pending_dealloc` non-Core channels across the entire engine (regardless of
/// client) and enters the Core deallocation pass ONLY when zero non-Core channels remain tracked
/// anywhere on the engine.
#[inline(never)]
fn retry_pending_channels_ordered(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    clear_binds: bool,
) {
    if state
        .channels
        .iter()
        .any(|ch| ch.pending_dealloc && ch.rm_class != 0xc37d)
    {
        let _ = free_channels_matching(eng, state, clear_binds, |ch| {
            ch.pending_dealloc && ch.rm_class != 0xc37d
        });
    }
    if !has_any_non_core_channels(state)
        && state
            .channels
            .iter()
            .any(|ch| ch.pending_dealloc && ch.rm_class == 0xc37d)
    {
        let _ = free_channels_matching(eng, state, clear_binds, |ch| {
            ch.pending_dealloc && ch.rm_class == 0xc37d
        });
    }
}

/// Frees a single hardware display channel (`client`, `h_object`), enforcing engine-wide
/// non-Core-first teardown before any Core deallocation. Returns `Ok(true)` if found and
/// confirmed deallocated, `Ok(false)` if not tracked, or `Err(st)` if `DEALLOC` could not be
/// confirmed or another client still holds a non-Core channel (recording Core's
/// `pending_dealloc = true` retirement intent WITHOUT marking Core inactive or retiring Core's
/// exception generation until Core `DEALLOC` actually starts once non-Core channels clear).
#[inline(never)]
pub(crate) fn free_hw_channel_checked(
    eng: &mut LiveEngine,
    client: u32,
    h_object: u32,
) -> Result<bool, NvStatus> {
    if eng.gv100_display.is_null() {
        return Ok(false);
    }
    let state = unsafe { &mut *eng.gv100_display };
    let cur_gen = state.lookup_client_gen(client);
    let Some(slot_idx) = state.channels.iter().position(|ch| {
        (ch.active || ch.pending_dealloc)
            && ch.client == client
            && ch.client_gen == cur_gen
            && ch.h_object == h_object
    }) else {
        return Ok(false);
    };
    if state.channels[slot_idx].rm_class == 0xc37d {
        let non_core_res = free_channels_matching(eng, state, true, |ch| {
            ((ch.client == client && ch.client_gen == cur_gen) || ch.pending_dealloc)
                && ch.rm_class != 0xc37d
        });
        if non_core_res.is_err() || has_any_non_core_channels(state) {
            state.channels[slot_idx].pending_dealloc = true;
            return Err(non_core_res.err().unwrap_or(NvStatus::STATE_IN_USE));
        }
    }
    free_channels_matching(eng, state, true, |ch| {
        ch.client == client && ch.client_gen == cur_gen && ch.h_object == h_object
    })?;
    Ok(true)
}

/// Retires all active and pending-dealloc channels belonging to `(client, client_gen)` (non-Core
/// first, then Core ONLY if zero non-Core channels remain tracked across the entire engine),
/// recording `pending_dealloc = true` on the client's Core channel even when a non-Core channel
/// fails `DEALLOC` (keeping Core `active` and exception-eligible until Core `DEALLOC` actually
/// starts once non-Core channels clear).
#[inline(never)]
fn free_client_channels_checked(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    client: u32,
    client_gen: u64,
) -> Result<(), NvStatus> {
    let non_core_res = free_channels_matching(eng, state, true, |ch| {
        ch.client == client && ch.client_gen == client_gen && ch.rm_class != 0xc37d
    });
    let has_client_core = state.channels.iter().any(|ch| {
        (ch.active || ch.pending_dealloc)
            && ch.client == client
            && ch.client_gen == client_gen
            && ch.rm_class == 0xc37d
    });
    if !has_client_core {
        return non_core_res;
    }
    if non_core_res.is_ok() {
        let _ = free_channels_matching(eng, state, true, |ch| {
            ch.pending_dealloc && ch.rm_class != 0xc37d
        });
    }
    if non_core_res.is_err() || has_any_non_core_channels(state) {
        for idx in 0..MAX_HW_DISP_CHANNELS {
            let ch = state.channels[idx];
            if (ch.active || ch.pending_dealloc)
                && ch.client == client
                && ch.client_gen == client_gen
                && ch.rm_class == 0xc37d
            {
                state.channels[idx].pending_dealloc = true;
            }
        }
        return Err(non_core_res.err().unwrap_or(NvStatus::STATE_IN_USE));
    }
    free_channels_matching(eng, state, true, |ch| {
        ch.client == client && ch.client_gen == client_gen && ch.rm_class == 0xc37d
    })
}

#[inline]
fn ctxdma_still_referenced_gen(
    state: &Gv100DisplayState,
    client: u32,
    client_gen: u64,
    h_ctxdma: u32,
) -> bool {
    state.channels.iter().any(|ch| {
        (ch.active || ch.pending_dealloc)
            && ch.client == client
            && ch.client_gen == client_gen
            && ch.pb_ctxdma == h_ctxdma
    }) || state
        .binds
        .as_slice()
        .iter()
        .any(|b| b.client == client && b.client_gen == client_gen && b.ctxdma == h_ctxdma)
}

#[inline]
fn mem_still_referenced_gen(
    state: &Gv100DisplayState,
    client: u32,
    client_gen: u64,
    h_mem: u32,
) -> bool {
    state.channels.iter().any(|ch| {
        (ch.active || ch.pending_dealloc)
            && ch.client == client
            && ch.client_gen == client_gen
            && ch.pb_mem == h_mem
    }) || state
        .binds
        .as_slice()
        .iter()
        .any(|b| b.client == client && b.client_gen == client_gen && b.h_mem == h_mem)
}

#[inline]
fn mem_still_referenced(state: &Gv100DisplayState, client: u32, h_mem: u32) -> bool {
    state
        .channels
        .iter()
        .any(|ch| (ch.active || ch.pending_dealloc) && ch.client == client && ch.pb_mem == h_mem)
        || state
            .binds
            .as_slice()
            .iter()
            .any(|b| b.client == client && b.h_mem == h_mem)
}

/// Returns the active monotonic `client_gen` token for `h_client` on `eng` (`0` if none exists),
/// captured by `nvidia_rs_modeset` before freeing `h_client` so deferred PB retirement is bound to
/// this exact client instance and GPU display runtime lifetime.
#[inline]
pub(crate) fn display_client_gen(eng: &LiveEngine, h_client: u32) -> u64 {
    if eng.gv100_display.is_null() || h_client == 0 {
        return 0;
    }
    unsafe { (*eng.gv100_display).lookup_client_gen(h_client) }
}

/// Retries pending hardware channel deallocation and exact PRAMIN ContextDMA hash cleanup for a
/// modeset-owned coherent DMA buffer bound to `(client_gen, h_client, h_ctxdma, h_mem, ch_class,
/// ch_inst)` on `eng`.
///
/// Enforces BOTH client-instance and GPU display runtime lifetime isolation:
/// - Rejects `client_gen == 0` or `client_gen <= state.created_gen` (belonging to a prior GPU
///   display activation), returning `None` so callers fall back to hardware/PCI quiescence checks.
/// - Checks whether the original client instance's channel (`ch.client_gen == client_gen`) is
///   still busy BEFORE attempting to clear any matching PRAMIN bindings, and scopes PRAMIN clears
///   strictly to `b.client_gen == client_gen` so a successor client reusing the same numeric
///   `h_client` can NEVER have its live PRAMIN bindings cleared.
///
/// Returns `Some((confirmed_retired, hash_still_busy))` when this GV100 display runtime owns the
/// client lifetime, or `None` otherwise.
#[inline(never)]
pub(crate) fn confirm_pb_retired(
    eng: &mut LiveEngine,
    client_gen: u64,
    h_client: u32,
    h_ctxdma: u32,
    h_mem: u32,
    ch_class: u32,
    ch_inst: u32,
) -> Option<(bool, bool)> {
    if eng.gv100_display.is_null() || client_gen == 0 || h_client == 0 {
        return None;
    }
    let state = unsafe { &mut *eng.gv100_display };
    if client_gen <= state.created_gen {
        return None;
    }
    retry_pending_channels_ordered(eng, state, true);
    let state = unsafe { &mut *eng.gv100_display };
    let ch_busy = state.channels.iter().any(|ch| {
        (ch.active || ch.pending_dealloc)
            && ch.client_gen == client_gen
            && ch.client == h_client
            && ((ch_class != 0 && ch.rm_class == ch_class && u32::from(ch.instance) == ch_inst)
                || (h_ctxdma != 0 && ch.pb_ctxdma == h_ctxdma)
                || (h_mem != 0 && ch.pb_mem == h_mem))
    });
    if !ch_busy && (h_ctxdma != 0 || h_mem != 0) {
        let _ = clear_binds_matching(eng, state, |b| {
            b.client_gen == client_gen
                && b.client == h_client
                && ((h_ctxdma != 0 && b.ctxdma == h_ctxdma) || (h_mem != 0 && b.h_mem == h_mem))
        });
    }
    let state = unsafe { &mut *eng.gv100_display };
    let channels = &state.channels;
    let binds = state.binds.as_slice();
    if h_ctxdma != 0 {
        state.ctxdmas.retain(|c| {
            !(c.client_gen == client_gen && c.client == h_client && c.h_ctxdma == h_ctxdma)
                || channels.iter().any(|ch| {
                    (ch.active || ch.pending_dealloc)
                        && ch.client_gen == client_gen
                        && ch.client == h_client
                        && ch.pb_ctxdma == h_ctxdma
                })
                || binds.iter().any(|b| {
                    b.client_gen == client_gen && b.client == h_client && b.ctxdma == h_ctxdma
                })
        });
    }
    if h_mem != 0 {
        state.mems.retain(|m| {
            !(m.client_gen == client_gen && m.client == h_client && m.h_mem == h_mem)
                || channels.iter().any(|ch| {
                    (ch.active || ch.pending_dealloc)
                        && ch.client_gen == client_gen
                        && ch.client == h_client
                        && ch.pb_mem == h_mem
                })
                || binds
                    .iter()
                    .any(|b| b.client_gen == client_gen && b.client == h_client && b.h_mem == h_mem)
        });
    }
    let hash_busy = state.binds.as_slice().iter().any(|b| {
        b.client_gen == client_gen
            && b.client == h_client
            && ((h_ctxdma != 0 && b.ctxdma == h_ctxdma) || (h_mem != 0 && b.h_mem == h_mem))
    });
    Some((!ch_busy && !hash_busy, hash_busy))
}

/// Retires all channels (non-Core first, then Core), ContextDMA hash entries, and registered
/// modeset buffers belonging to `client`'s active instance when the RM client root is freed, then
/// detaches `client` from `client_gens` so any subsequent client reusing `h_client` receives a
/// distinct `client_gen`. Any backing records still referenced by unconfirmed `pending_dealloc`
/// channels or `pending_cleanup` binds remain stamped with the old `client_gen` for retry.
#[inline(never)]
pub(crate) fn free_client(eng: &mut LiveEngine, client: u32) {
    if eng.gv100_display.is_null() || client == 0 {
        return;
    }
    let state = unsafe { &mut *eng.gv100_display };
    let cur_gen = state.lookup_client_gen(client);
    let _ = free_client_channels_checked(eng, state, client, cur_gen);
    let _ = clear_binds_matching(eng, state, |b| {
        b.client == client && b.client_gen == cur_gen
    });
    let state = unsafe { &mut *eng.gv100_display };
    let channels = &state.channels;
    let binds = state.binds.as_slice();
    state.ctxdmas.retain(|c| {
        !(c.client == client && c.client_gen == cur_gen)
            || channels.iter().any(|ch| {
                (ch.active || ch.pending_dealloc)
                    && ch.client == client
                    && ch.client_gen == cur_gen
                    && ch.pb_ctxdma == c.h_ctxdma
            })
            || binds
                .iter()
                .any(|b| b.client == client && b.client_gen == cur_gen && b.ctxdma == c.h_ctxdma)
    });
    state.mems.retain(|m| {
        !(m.client == client && m.client_gen == cur_gen)
            || channels.iter().any(|ch| {
                (ch.active || ch.pending_dealloc)
                    && ch.client == client
                    && ch.client_gen == cur_gen
                    && ch.pb_mem == m.h_mem
            })
            || binds
                .iter()
                .any(|b| b.client == client && b.client_gen == cur_gen && b.h_mem == m.h_mem)
    });
    state.forget_client_gen(client);
}

/// Called from `Objects::destruct` when RM destroys a child display channel (`0xc37d`/`0xc37e`/
/// `0xc37b`/`0xc37a`) or `ContextDma` (`0x0002`) during any subtree teardown (such as freeing a
/// `0xc370` display root, `Device`, or client), ensuring hardware records are retired before RM
/// removes the handle.
#[inline(never)]
pub(crate) fn destruct_display_object(
    eng: &mut LiveEngine,
    client: u32,
    handle: u32,
    rm_class: u32,
) {
    if eng.gv100_display.is_null() || client == 0 || handle == 0 {
        return;
    }
    if is_gv100_disp_channel_class(rm_class) {
        let _ = free_hw_channel_checked(eng, client, handle);
    } else if rm_class == 0xc370 {
        let state = unsafe { &mut *eng.gv100_display };
        let cur_gen = state.lookup_client_gen(client);
        let _ = free_client_channels_checked(eng, state, client, cur_gen);
    } else if rm_class == 0x0002 {
        let state = unsafe { &mut *eng.gv100_display };
        let cur_gen = state.lookup_client_gen(client);
        let _ = clear_binds_matching(eng, state, |b| {
            b.client == client && b.client_gen == cur_gen && b.ctxdma == handle
        });
        if !ctxdma_still_referenced_gen(state, client, cur_gen, handle) {
            state.ctxdmas.retain(|c| {
                !(c.client == client && c.client_gen == cur_gen && c.h_ctxdma == handle)
            });
        }
    }
}

/// Returns `true` when any live or pending-retirement display channel or ContextDMA binding on
/// `eng` references a registered vidmem extent overlapping `[offset, offset + bytes)` (first
/// retrying any `pending_dealloc` channels / `pending_cleanup` binds for overlapping extents).
#[inline(never)]
pub(crate) fn vram_extent_has_active_ref(eng: &mut LiveEngine, offset: u64, bytes: u64) -> bool {
    if eng.gv100_display.is_null() || bytes == 0 {
        return false;
    }
    let end = offset.saturating_add(bytes);
    let state = unsafe { &mut *eng.gv100_display };
    // Always retry pending channels via the global non-Core-before-Core order so a Core
    // pushbuffer sweep can never deallocate Core while any Window/Cursor channel remains tracked.
    retry_pending_channels_ordered(eng, state, true);
    let mut idx = 0usize;
    while idx < state.mems.len() {
        let m = state.mems.as_slice()[idx];
        idx += 1;
        if !m.is_vidmem || m.size == 0 {
            continue;
        }
        let m_end = m.phys_addr.saturating_add(m.size);
        if !(m.phys_addr < end && offset < m_end) {
            continue;
        }
        if state.binds.as_slice().iter().any(|b| {
            b.pending_cleanup
                && b.client == m.client
                && b.client_gen == m.client_gen
                && b.h_mem == m.h_mem
        }) {
            let _ = clear_binds_matching(eng, state, |b| {
                b.pending_cleanup
                    && b.client == m.client
                    && b.client_gen == m.client_gen
                    && b.h_mem == m.h_mem
            });
        }
        if mem_still_referenced_gen(state, m.client, m.client_gen, m.h_mem) {
            return true;
        }
    }
    false
}

/// Returns `true` when `(client, h_mem)` is still referenced by an active or `pending_dealloc`
/// display channel or by an active or `pending_cleanup` ContextDMA binding on `eng` (so
/// `Objects::destruct` must keep an orphan backing reference alive until hardware retirement
/// confirms). For `MODESET_VRAM_CLIENT` orphans, checks the orphan's own `vram_extent` with the
/// same overlap predicate used by `modeset_vram_free`.
#[inline(never)]
pub(crate) fn memory_has_active_display_ref(
    eng: &mut LiveEngine,
    client: u32,
    h_mem: u32,
    vram_extent: Option<(u64, u64)>,
) -> bool {
    if eng.gv100_display.is_null() || client == 0 || h_mem == 0 {
        return false;
    }
    #[cfg(not(nv_rs_edu_guest))]
    if client == crate::rmapi_node::MODESET_VRAM_CLIENT {
        return match vram_extent {
            Some((offset, bytes)) => vram_extent_has_active_ref(eng, offset, bytes),
            None => vram_extent_has_active_ref(eng, 0, u64::MAX),
        };
    }
    let _ = vram_extent;
    let state = unsafe { &mut *eng.gv100_display };
    // Retry all pending non-Core channels across the engine before any Core deallocation so
    // Core is never retired while a Window/Cursor channel (same or other client) stays tracked.
    retry_pending_channels_ordered(eng, state, true);
    if state
        .binds
        .as_slice()
        .iter()
        .any(|b| b.pending_cleanup && b.client == client && b.h_mem == h_mem)
    {
        let _ = clear_binds_matching(eng, state, |b| {
            b.pending_cleanup && b.client == client && b.h_mem == h_mem
        });
    }
    mem_still_referenced(state, client, h_mem)
}

// ============================================================================
// Live Hardware RM Control Handlers (`0x0073xxxx`, `0x50700457`, `0xC3700104`)
// ============================================================================

#[inline]
fn edid_block_checksum_ok(blk: &[u8]) -> bool {
    if blk.len() != pmgr_i2c::EDID_BLOCK_BYTES {
        return false;
    }
    let mut sum = 0u8;
    for &b in blk {
        sum = sum.wrapping_add(b);
    }
    sum == 0
}

/// Validates a 128-byte EDID extension block checksum and inspects CTA-861 (`0x02`) data blocks
/// for HDMI Forum VSDB (`OUI 0xC45DD8`) `SCDC_Present` (byte 6 bit 7).
/// Returns `Some(true)` if `SCDC_Present`, `Some(false)` if checksum-valid without `SCDC_Present`,
/// or `None` if checksum/CTA-861 structure is malformed.
#[inline]
fn cta861_block_scdc_present(blk: &[u8]) -> Option<bool> {
    if !edid_block_checksum_ok(blk) {
        return None;
    }
    if blk[0] != 0x02 {
        return Some(false);
    }
    let dtd_off = usize::from(blk[2]);
    if dtd_off == 0 || dtd_off == 4 {
        return Some(false);
    }
    if dtd_off < 4 || dtd_off > 127 {
        return None;
    }
    const HF_VSDB_OUI: [u8; 3] = [0xd8, 0x5d, 0xc4];
    let mut pos = 4usize;
    while pos < dtd_off {
        let hdr = blk[pos];
        let tag = hdr >> 5;
        let len = usize::from(hdr & 0x1f);
        let end = pos + 1 + len;
        if end > dtd_off {
            return None;
        }
        if tag == 3
            && len >= 6
            && le::idx::eq(&blk[pos + 1..pos + 4], &HF_VSDB_OUI)
            && (blk[pos + 6] & 0x80) != 0
        {
            return Some(true);
        }
        pos = end;
    }
    Some(false)
}

/// Reconciles per-output SCDC tracking and cached 10-byte VESA sink identity (`edid[8..18]`)
/// against a validated EDID payload returned by `GET_EDID_V2`.
/// Invalidates stale `out_scdc[out_idx]` if the checksum-validated Block 0 sink identity changed
/// OR all advertised EDID blocks are present, checksum-valid, and lack HDMI Forum VSDB
/// `SCDC_Present`. Ignores corrupt/bad-checksum EDID payloads.
#[inline(never)]
fn reconcile_output_scdc_from_edid(state: &mut Gv100DisplayState, out_idx: usize, edid: &[u8]) {
    if out_idx >= MAX_BOARD_OUTPUTS || edid.len() < pmgr_i2c::EDID_BLOCK_BYTES {
        return;
    }
    let blk0 = &edid[..pmgr_i2c::EDID_BLOCK_BYTES];
    if !le::idx::eq(&blk0[..8], &EDID_HEADER) || !edid_block_checksum_ok(blk0) {
        return;
    }
    let mut id = [0u8; 10];
    le::idx::copy(&mut id, &blk0[8..18]);
    let ext_advertised = usize::from(blk0[126]);
    let blocks_present = edid.len() / pmgr_i2c::EDID_BLOCK_BYTES;
    let mut found_scdc = false;
    let mut all_ext_valid = blocks_present >= 1 + ext_advertised;
    let ext_to_check = blocks_present.saturating_sub(1).min(ext_advertised);
    for b in 0..ext_to_check {
        let start = (1 + b) * pmgr_i2c::EDID_BLOCK_BYTES;
        let ext = &edid[start..start + pmgr_i2c::EDID_BLOCK_BYTES];
        match cta861_block_scdc_present(ext) {
            Some(true) => {
                found_scdc = true;
                break;
            }
            Some(false) => {}
            None => {
                all_ext_valid = false;
                break;
            }
        }
    }
    let id_changed =
        state.out_edid_id_valid[out_idx] && !le::idx::eq(&state.out_edid_id[out_idx], &id);
    if id_changed || (!found_scdc && all_ext_valid) {
        invalidate_output_scdc(state, out_idx);
    }
    le::idx::copy(&mut state.out_edid_id[out_idx], &id);
    state.out_edid_id_valid[out_idx] = true;
}

/// Result of probing physical sink presence for a DCB output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeConnect {
    Connected,
    /// DDC-only output with checksum-validated EDID Block 0 (`id = blk0[8..18]`, and optional
    /// validated SCDC capability across advertised extension blocks when tracked SCDC is non-clear).
    ConnectedEdid {
        id: [u8; 10],
        scdc_capable: Option<bool>,
    },
    Disconnected,
    Inconclusive,
}

/// Probes live physical sink connection state for DCB output `out_idx`:
/// - `Connected`: hardware AUX HPD high or GPIO HPD asserted,
/// - `ConnectedEdid`: DDC-only output with checksum-validated EDID Block 0 (and CTA-861 HF-VSDB
///   SCDC capability validation when `out_scdc[out_idx]` is non-`Cleared`),
/// - `Disconnected`: confirmed disconnected via hardware AUX HPD or PMGR GPIO HPD,
/// - `Inconclusive`: MMIO error or DDC-only I2C/checksum probe failure (omit connected bit
///   without invalidating tracked HDMI 2.0 SCDC state).
#[inline(never)]
fn probe_output_connect_state(
    io: &mut impl RegisterIo,
    state: &Gv100DisplayState,
    out_idx: usize,
) -> ProbeConnect {
    if let Some(aux_port) = state.volta_aux_port(out_idx) {
        if let Ok(plugged) = dp_aux::dp_aux_is_plugged(io, DpAuxArch::Volta, aux_port) {
            return if plugged {
                ProbeConnect::Connected
            } else {
                ProbeConnect::Disconnected
            };
        }
    }
    if let Some(gpio) = state.board.hpd_gpio_for_output(out_idx) {
        if let Ok(level) = dp_aux::gv100_pmgr_gpio_read_input(io, gpio.pin) {
            let plugged = if gpio.active_low { !level } else { level };
            return if plugged {
                ProbeConnect::Connected
            } else {
                ProbeConnect::Disconnected
            };
        }
    }
    if let Some(i2c_port) = state.board.pmgr_i2c_port_for_output(out_idx) {
        let mut blk = [0u8; pmgr_i2c::EDID_BLOCK_BYTES];
        let mut delay = busy_delay;
        if pmgr_i2c::i2c_read_edid_block(io, u32::from(i2c_port), 0, &mut blk, &mut delay).is_ok()
            && le::idx::eq(&blk[..8], &EDID_HEADER)
            && edid_block_checksum_ok(&blk)
        {
            let mut id = [0u8; 10];
            le::idx::copy(&mut id, &blk[8..18]);
            let ext_count = blk[126];
            let scdc_capable = if ext_count == 0 {
                // Base EDID with zero extensions cannot advertise CTA-861 HF-VSDB SCDC.
                Some(false)
            } else if out_idx < MAX_BOARD_OUTPUTS && state.out_scdc[out_idx] != ScdcTrack::Cleared {
                let mut found_scdc = false;
                let mut all_valid = ext_count <= 7;
                let limit = ext_count.min(7);
                for ext_idx in 1..=limit {
                    if pmgr_i2c::i2c_read_edid_block(
                        io,
                        u32::from(i2c_port),
                        ext_idx,
                        &mut blk,
                        &mut delay,
                    )
                    .is_err()
                    {
                        all_valid = false;
                        break;
                    }
                    match cta861_block_scdc_present(&blk) {
                        Some(true) => {
                            found_scdc = true;
                            break;
                        }
                        Some(false) => {}
                        None => {
                            all_valid = false;
                            break;
                        }
                    }
                }
                if found_scdc {
                    Some(true)
                } else if all_valid {
                    Some(false)
                } else {
                    None
                }
            } else {
                None
            };
            return ProbeConnect::ConnectedEdid { id, scdc_capable };
        }
    }
    ProbeConnect::Inconclusive
}

/// Evaluates `NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE` over `check_mask`:
/// - On confirmed hardware disconnect (`Disconnected`), invalidates SCDC tracking.
/// - On DDC-only validated EDID (`ConnectedEdid`), invalidates stale SCDC tracking when the
///   checksum-validated sink identity changed or validated EDID lacks HF-VSDB `SCDC_Present`,
///   while preserving SCDC on isolated DDC errors (`Inconclusive`).
#[inline(never)]
fn query_connect_state_mask(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    check_mask: u32,
) -> u32 {
    let mut connected = 0u32;
    let count = state.board.outputs.output_count().min(MAX_BOARD_OUTPUTS);
    for i in 0..count {
        let bit = 1u32 << i;
        if (check_mask & bit) != 0 {
            match probe_output_connect_state(io, state, i) {
                ProbeConnect::Connected => connected |= bit,
                ProbeConnect::ConnectedEdid { id, scdc_capable } => {
                    connected |= bit;
                    let id_changed =
                        state.out_edid_id_valid[i] && !le::idx::eq(&state.out_edid_id[i], &id);
                    if id_changed || scdc_capable == Some(false) {
                        invalidate_output_scdc(state, i);
                    }
                    le::idx::copy(&mut state.out_edid_id[i], &id);
                    state.out_edid_id_valid[i] = true;
                }
                ProbeConnect::Disconnected => invalidate_output_scdc(state, i),
                ProbeConnect::Inconclusive => {}
            }
        }
    }
    connected
}

#[inline(never)]
fn ctrl_system(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    cmd: u32,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    match cmd {
        // NV0073_CTRL_CMD_SYSTEM_GET_CAPS_V2 (2 B)
        0x0073_0101 => {
            b.require(2)?;
            let caps = DispSystemCapsFlags {
                cap_b0_bit0: true,
                cap_b0_bit4: true,
                cap_b0_bit6: true,
                cap_b0_bit7: true,
                cap_b1_bit0: true,
                cap_b1_bit1: true,
                cap_b1_bit2: true,
                cap_b1_bit3: true,
                cap_b1_bit4: true,
                cap_b1_bit5: true,
                cap_b1_bit6_inverted: false,
            }
            .pack();
            b.set_u8(0, caps[0]);
            b.set_u8(1, caps[1]);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS (12 B)
        0x0073_0102 => {
            b.require_subdev0(12)?;
            let count = if (b.u32(4) & 1) != 0 {
                state.head_dpy_mask.iter().filter(|&&m| m != 0).count() as u32
            } else {
                u32::from(state.caps.num_heads)
            };
            b.set_u32(8, count);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_SCANLINE (32 B)
        0x0073_0103 => {
            b.require(32)?;
            let h_off = b.head(4, state.caps.num_heads)? * nvdisp_v0300::NV_PDISP_HEAD_STRIDE;
            let mut io = EngineDispIo(eng);
            let scanline = io.read32(NV_PDISP_RG_DPCA_BASE + h_off).map_err(|s| s.0)? & 0xffff;
            let status = io
                .read32(NV_PDISP_RG_STATUS_BASE + h_off)
                .map_err(|s| s.0)?;
            let in_vblank = u32::from((status & RG_STATUS_VBLNK) != 0);
            b.set_u32(8, scanline);
            b.set_u8(12, in_vblank as u8);
            b.set_u32(20, scanline);
            b.set_u32(28, in_vblank);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_VBLANK_COUNTER (12..20 B)
        0x0073_0104 => {
            b.require(12)?;
            let head = b.head(4, state.caps.num_heads)? as usize;
            let total = state.vblank_count[head]
                .wrapping_add(crate::ga10x_events::gv100_vblank_count(eng.gpu_id, head));
            b.set_u32(8, total);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED (0x00730107 / legacy 0x00730116, 12 B)
        0x0073_0107 | 0x0073_0116 => {
            b.require_subdev0(12)?;
            b.set_u32(4, state.board.supported_display_mask());
            b.set_u32(8, state.board.ddc_display_mask());
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE (16 B) — live HPD probe
        0x0073_0108 => {
            b.require_subdev0(16)?;
            let queried = b.u32(8);
            let supported = state.board.supported_display_mask();
            let check_mask = if queried == 0 {
                supported
            } else {
                queried & supported
            };
            let mut io = EngineDispIo(eng);
            let connected = query_connect_state_mask(&mut io, state, check_mask);
            b.set_u32(8, connected);
            b.set_u32(12, 0);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_HEAD_ROUTING_MAP (20 B)
        0x0073_010b => {
            b.require(20)?;
            let mask = b.u32(4) & state.board.supported_display_mask() & 0xff;
            let mut map = 0u32;
            let nh = u32::from(state.caps.num_heads.max(1));
            for i in 0u32..8 {
                if ((mask >> i) & 1) != 0 {
                    let head = state.find_head_for_dpy(1u32 << i).unwrap_or((i % nh) as u8);
                    map |= u32::from(head & 0xf) << (i * 4);
                }
            }
            b.set_u32(4, mask);
            b.set_u32(16, map);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_ACTIVE (16 B R580 / 20 B R620)
        0x0073_010c => {
            b.require(16)?;
            let head = b.head(4, state.caps.num_heads)? as usize;
            b.set_u32(12, state.head_dpy_mask[head]);
            if b.len() >= 20 {
                b.set_u32(16, 0);
            }
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_BOOT_DISPLAYS (8 B)
        0x0073_011e => {
            b.require(8)?;
            b.set_u32(4, state.boot_display_mask);
        }
        // NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE (16 B)
        0x0073_0401 => {
            b.require(16)?;
            let flags = b.u32(4) & !1;
            b.set_u32(4, flags);
            b.set_u32(8, mem::take(&mut state.pending_plug_mask));
            b.set_u32(12, mem::take(&mut state.pending_unplug_mask));
        }
        _ => return Err(UNHANDLED_CMD),
    }
    Ok(())
}

/// Retires a saved per-port I2C-over-AUX session before a new transfer:
/// - If `cur_epoch != saved.sink_epoch` (different sink replaced the previous one), resets the
///   host `NV_PMGR_DP_AUX` controller and confirms it is idle without probing the previous sink's
///   slave address (e.g. E-DDC `0x30`), clears the stale session, and returns `Ok(true)` so raw
///   AUX callers can reject stale continuations while fresh sequences (e.g. `GET_EDID_V2`) proceed.
/// - If `same_sink_close` is `true` and `cur_epoch == saved.sink_epoch` (same sink), runs STOP
///   recovery (budgeted when `budget` is `Some`), discarding the session when primary OR fallback
///   STOP confirms closure (`!is_open && !needs_stop_recovery`) and returning `Ok(false)`, or
///   retaining it with `Err(NV_ERR_STATE_IN_USE)` only when closure remains unconfirmed.
#[inline(never)]
fn retire_saved_aux_session(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    port_idx: usize,
    cur_epoch: u32,
    same_sink_close: bool,
    mut budget: Option<&mut dp_aux::DpAuxBudget>,
    delay: &mut impl FnMut(u32),
) -> Result<bool, u32> {
    let Some(saved) = state.raw_aux_sessions[port_idx].as_mut() else {
        return Ok(false);
    };
    if saved.sink_epoch != cur_epoch {
        let reset_res = match budget.as_deref_mut() {
            Some(b) => {
                b.refill_stop_reserve();
                saved.session.reset_for_new_sink_budgeted(io, b, delay)
            }
            None => saved.session.reset_for_new_sink(io, delay),
        };
        return match reset_res {
            Ok(()) => {
                state.raw_aux_sessions[port_idx] = None;
                Ok(true)
            }
            Err(st) if st == GPU_IS_LOST => {
                state.raw_aux_sessions[port_idx] = None;
                Err(GPU_IS_LOST.0)
            }
            Err(_) => Err(NV_ERR_STATE_IN_USE),
        };
    }
    if !same_sink_close {
        return Ok(false);
    }
    let stop_res = match budget.as_deref_mut() {
        Some(b) => {
            b.refill_stop_reserve();
            saved.session.stop_budgeted(io, b, delay)
        }
        None => saved.session.stop(io, delay),
    };
    match stop_res {
        Ok(()) => {
            state.raw_aux_sessions[port_idx] = None;
            Ok(false)
        }
        Err(st) if st == GPU_IS_LOST => {
            state.raw_aux_sessions[port_idx] = None;
            Err(GPU_IS_LOST.0)
        }
        Err(_) if !saved.session.is_open() && !saved.session.needs_stop_recovery() => {
            // Primary pre-submission error triggered fallback STOP which confirmed closure.
            state.raw_aux_sessions[port_idx] = None;
            Ok(false)
        }
        Err(_) => Err(NV_ERR_STATE_IN_USE),
    }
}

/// Reads up to `out_buf.len()` bytes of EDID over DP AUX using `state.raw_aux_sessions[port_idx]`
/// as the persistent per-port I2C-over-AUX session under a single shared [`dp_aux::DpAuxBudget`]:
/// - Initializes `edid_budget` BEFORE retained-session recovery so same-sink `STOP` recovery and
///   replaced-sink host AUX controller reset are both bounded under `nv_rs_rmapi_lock`.
/// - Retains the session stamped with `cur_epoch` in `state.raw_aux_sessions[port_idx]` if any
///   EDID block leaves STOP unconfirmed so the next transfer retries STOP on the same sink or
///   resets the host AUX controller if a different sink was plugged in.
#[inline(never)]
fn read_dp_edid_with_port_session(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    gpu_id: u32,
    aux_port: u8,
    out_buf: &mut [u8],
    delay: &mut impl FnMut(u32),
) -> Result<usize, u32> {
    let map_edid_err = |st: NvStatus| -> u32 {
        if st == NvStatus::STATE_IN_USE || st == GPU_IS_LOST {
            st.0
        } else {
            NV_ERR_NOT_SUPPORTED
        }
    };
    prepare_hybrid_pad(io, aux_port, HybridPadMode::Aux);
    let port_idx = usize::from(aux_port);
    // Single overall time/transaction budget spanning retained-session recovery, block 0, and all
    // extension blocks so a pathological deferring sink cannot hold `nv_rs_rmapi_lock`.
    let mut edid_budget = dp_aux::DpAuxBudget::for_edid();
    let cur_epoch = current_aux_unplug_epoch(gpu_id, aux_port);
    let _ = retire_saved_aux_session(
        io,
        state,
        port_idx,
        cur_epoch,
        true,
        Some(&mut edid_budget),
        delay,
    )?;

    let max_blocks = (out_buf.len() / dp_aux::EDID_BLOCK_LEN).min(16);
    let mut blk = [0u8; dp_aux::EDID_BLOCK_LEN];
    let mut edid_sess = state.raw_aux_sessions[port_idx].take().map_or_else(
        || dp_aux::DpAuxI2cSession::new(DpAuxArch::Volta, aux_port),
        |saved| saved.session,
    );

    let res = dp_aux::dp_aux_read_edid_block_budgeted_with_session(
        io,
        &mut edid_sess,
        0,
        &mut blk,
        &mut edid_budget,
        delay,
    )
    .map_err(map_edid_err)
    .and_then(|()| {
        le::idx::copy(&mut out_buf[..dp_aux::EDID_BLOCK_LEN], &blk);
        let total_blocks = (1 + usize::from(blk[126])).min(max_blocks);
        let mut read_blocks = 1usize;
        while read_blocks < total_blocks {
            match dp_aux::dp_aux_read_edid_block_budgeted_with_session(
                io,
                &mut edid_sess,
                read_blocks as u8,
                &mut blk,
                &mut edid_budget,
                delay,
            ) {
                Ok(()) => {
                    let off = read_blocks * dp_aux::EDID_BLOCK_LEN;
                    le::idx::copy(&mut out_buf[off..off + dp_aux::EDID_BLOCK_LEN], &blk);
                    read_blocks += 1;
                }
                Err(st) if st == NvStatus::STATE_IN_USE || st == GPU_IS_LOST => {
                    return Err(st.0);
                }
                Err(_) => break,
            }
        }
        Ok(read_blocks * dp_aux::EDID_BLOCK_LEN)
    });

    if edid_sess.is_open() || edid_sess.needs_stop_recovery() {
        state.raw_aux_sessions[port_idx] = Some(SavedAuxSession {
            session: edid_sess,
            sink_epoch: cur_epoch,
        });
    } else {
        state.raw_aux_sessions[port_idx] = None;
    }
    res
}

#[inline(never)]
fn ctrl_specific_get_edid_v2(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    b.require(16)?;
    let (_, out_idx, out) = b.dpy(4, &state.board).inspect_err(|_| b.set_u32(8, 0))?;
    let req_sz = b.u32(8) as usize;
    let avail = b.len() - 16;
    let cap = if req_sz == 0 {
        avail
    } else {
        req_sz.min(avail)
    }
    .min(2048);
    if cap < 128 {
        b.set_u32(8, 0);
        return Err(NV_ERR_INVALID_ARGUMENT);
    }

    let gpu_id = eng.gpu_id;
    let mut io = EngineDispIo(eng);
    let mut delay = busy_delay;
    let read_res: Result<usize, u32> = if out.is_dp() {
        if let Some(aux_port) = state.volta_aux_port(out_idx) {
            read_dp_edid_with_port_session(
                &mut io,
                state,
                gpu_id,
                aux_port,
                b.slice_mut(16, cap),
                &mut delay,
            )
        } else {
            Err(NV_ERR_NOT_SUPPORTED)
        }
    } else if let Some(i2c_port) = state.board.pmgr_i2c_port_for_output(out_idx) {
        if let Some(aux_port) = state.volta_aux_port(out_idx) {
            prepare_hybrid_pad(&mut io, aux_port, HybridPadMode::I2c);
        }
        pmgr_i2c::i2c_read_edid(
            &mut io,
            u32::from(i2c_port),
            b.slice_mut(16, cap),
            &mut delay,
        )
        .map_err(|e| match e {
            pmgr_i2c::I2cError::GpuLost => GPU_IS_LOST.0,
            pmgr_i2c::I2cError::StopFailed => NV_ERR_STATE_IN_USE,
            _ => NV_ERR_NOT_SUPPORTED,
        })
    } else {
        Err(NV_ERR_NOT_SUPPORTED)
    };

    match read_res {
        Ok(n) if n >= 128 && le::idx::eq(b.slice(16, 8), &EDID_HEADER) => {
            reconcile_output_scdc_from_edid(state, out_idx, b.slice(16, n));
            b.set_u32(8, n as u32);
            Ok(())
        }
        Ok(_) => {
            b.set_u32(8, 0);
            Err(NV_ERR_NOT_SUPPORTED)
        }
        Err(st) => {
            b.set_u32(8, 0);
            Err(st)
        }
    }
}

#[inline(never)]
fn ctrl_specific(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    cmd: u32,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    match cmd {
        // NV0073_CTRL_CMD_SPECIFIC_GET_TYPE (12 B)
        0x0073_0240 => {
            b.require(12)?;
            let (_, _, out) = b.dpy(4, &state.board).inspect_err(|_| b.set_u32(8, 0))?;
            let ty = match out.device_type() {
                Some(DcbDeviceType::Crt) => 0u32,
                Some(DcbDeviceType::Tv) => 1u32,
                _ => 2u32, // DFP (TMDS / DP / LVDS / SDI)
            };
            b.set_u32(8, ty);
        }
        // NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 (16 B header + edidBuffer)
        0x0073_0245 => return ctrl_specific_get_edid_v2(eng, state, b),
        // NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA (72 B)
        0x0073_0250 => {
            b.require(72)?;
            let (_, display_id) = b.zero_hdr2(72);
            if let Some((_, out)) = state.board.output_for_dpy_id(display_id) {
                let (conn_type, conn_loc) = match out.connector {
                    Some(c) => (u32::from(c.connector_type), u32::from(c.location)),
                    None => (if out.is_dp() { 0x46 } else { 0x61 }, 0),
                };
                b.set_u32(0x10, 1);
                b.set_u32(0x14, u32::from(out.entry.connector_index));
                b.set_u32(0x18, conn_type);
                b.set_u32(0x1c, conn_loc);
            }
        }
        // NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE (12 B)
        0x0073_0273 => {
            b.require(12)?;
            let (display_id, out_idx, _) = b.dpy(4, &state.board)?;
            let enable = b.u8(8) != 0;
            let sor = state.find_sor_for_dpy(display_id).unwrap_or(0);
            let head = state.find_head_for_dpy(display_id).unwrap_or(0);
            let gpu_id = eng.gpu_id;
            let mut io = EngineDispIo(eng);
            let pclk_khz = read_head_assy_pclk_khz(&mut io, head, 148_500);

            if enable {
                // Configure sink SCDC first for >340 MHz HDMI 2.0 (retaining `Unconfirmed` on
                // failed refresh when previously configured), and clear sink SCDC `TMDS_Config`
                // (`0x00`) when transitioning from >340 MHz or unconfirmed state down to <=340 MHz
                // (retaining `Unconfirmed`/`SinkConfigured` on unconfirmed clear so
                // `HdmiScdcState::matches_pixel_clock` refuses disabling source scrambling).
                let scdc = sync_sor_hdmi_scdc(
                    &mut io,
                    state,
                    gpu_id,
                    usize::from(sor),
                    Some(out_idx),
                    pclk_khz > 340_000,
                    1,
                );
                nvdisp_v0300::configure_hdmi_v0300(&mut io, head, sor, pclk_khz, false, scdc)
                    .map_err(|st| st.0)?;
                state.hdmi_enabled_mask |= display_id;
            } else {
                state.hdmi_enabled_mask &= !display_id;
                let _ = io.write32(
                    NV_PDISP_SF_HDMI_CTRL_BASE
                        + u32::from(head) * nvdisp_v0300::NV_PDISP_HEAD_STRIDE,
                    0,
                );
                let _ = io.write32(
                    NV_PDISP_SOR_HDMI2_CTRL_BASE
                        + u32::from(sor) * nvdisp_v0300::NV_PDISP_SOR_STRIDE,
                    0,
                );
                let _ = invalidate_stale_output_scdc(gpu_id, state, out_idx);
                let cleared = write_sink_hdmi_scdc(&mut io, state, out_idx, false);
                if out_idx < MAX_BOARD_OUTPUTS {
                    if cleared {
                        state.out_scdc[out_idx] = ScdcTrack::Cleared;
                        state.out_scdc_epoch[out_idx] = 0;
                        if usize::from(sor) < GV100_MAX_SORS {
                            state.sor_routes[usize::from(sor)].hdmi_scdc =
                                HdmiScdcState::NotConfigured;
                        }
                    } else if state.out_scdc[out_idx] != ScdcTrack::Cleared {
                        // Do not mark an unconfirmed sink clear as `Cleared` while the sink may
                        // still be connected in high-rate SCDC mode.
                        state.out_scdc[out_idx] = ScdcTrack::Unconfirmed;
                        if usize::from(sor) < GV100_MAX_SORS {
                            state.sor_routes[usize::from(sor)].hdmi_scdc =
                                HdmiScdcState::SinkConfigured;
                        }
                    }
                }
            }
        }
        // NV0073_CTRL_CMD_SPECIFIC_GET_ALL_HEAD_MASK (8 B)
        0x0073_0287 => {
            b.require(8)?;
            if b.u32(0) > 4 {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            b.set_u32(4, u32::from(state.caps.head_mask));
        }
        // NV0073_CTRL_CMD_SPECIFIC_GET_PCLK_LIMIT (20 B)
        0x0073_028a => {
            b.require(20)?;
            let (_, _, out) = b.dpy(4, &state.board)?;
            let pclk = if out.is_dp() {
                1_080_000
            } else {
                display_channels::ctrl::HDMI20_TMDS_MAX_PIXEL_CLOCK_KHZ
            };
            b.set_u32(8, pclk);
            b.set_u32(12, pclk);
            b.set_u32(16, 0);
        }
        // NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO (56 B)
        0x0073_028b => {
            b.require(56)?;
            let display_id = b.u32(4);
            let (out_idx, out) = state
                .board
                .output_for_dpy_id(display_id)
                .ok_or(NV_ERR_NOT_SUPPORTED)?;
            let _ = b.zero_hdr2(56);
            b.set_u32(
                0x08,
                u32::from(state.resolve_sor_for_output(display_id, out)),
            );
            b.set_u32(0x0c, 2); // NV0073_CTRL_SPECIFIC_OR_TYPE_SOR
            b.set_u32(0x10, state.board.or_protocol_for_output(out_idx));
            b.set_u32(0x14, 3); // dither type: off
            b.set_u32(0x18, u32::MAX); // dither algo: unknown
            b.set_u32(0x1c, 0); // location: chip
        }
        // NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER (20 B) — DPCD 0x600 + SOR lane power
        0x0073_0295 => {
            b.require(20)?;
            let (display_id, out_idx, out) = b.dpy(4, &state.board)?;
            let pwr_on = b.u32(8) != 0;
            let mut io = EngineDispIo(eng);
            let mut delay = busy_delay;
            if out.is_dp() {
                let aux_port = state.volta_aux_port(out_idx).ok_or(NV_ERR_NOT_SUPPORTED)?;
                prepare_hybrid_pad(&mut io, aux_port, HybridPadMode::Aux);
                let dpcd_pwr = [if pwr_on { 0x01u8 } else { 0x02u8 }];
                dp_aux::dp_aux_write_arch(
                    &mut io,
                    DpAuxArch::Volta,
                    aux_port,
                    0x00600,
                    &dpcd_pwr,
                    &mut delay,
                )
                .map_err(|st| st.0)?;
            }
            if let Some(sor) = state.find_sor_for_dpy(display_id) {
                if pwr_on {
                    nvdisp_v0300::sor_power_on_v0300(&mut io, sor, &mut delay)
                        .map_err(|st| st.0)?;
                }
                // `sor_lane_sequencer_v0300` takes `power_up: bool` (`true` = up, `false` = down).
                nvdisp_v0300::sor_lane_sequencer_v0300(&mut io, sor, pwr_on, 0, &mut delay)
                    .map_err(|st| st.0)?;
            }
            if pwr_on {
                state.dpms_off_mask &= !display_id;
            } else {
                state.dpms_off_mask |= display_id;
            }
        }
        // NV0073_CTRL_CMD_SPECIFIC_GET_VALID_HEAD_WINDOW_ASSIGNMENT (36 B)
        0x0073_02ad => {
            b.require(36)?;
            let subdev = b.u32(0);
            le::idx::zero(b.slice_mut(0, 36));
            b.set_u32(0, subdev);
            for w in 0..32 {
                if ((state.caps.window_mask >> w) & 1) != 0 {
                    b.set_u8(4 + w, state.caps.head_mask);
                }
            }
        }
        _ => return Err(UNHANDLED_CMD),
    }
    Ok(())
}

/// Executes one raw I2C-over-AUX transaction on `aux_port` using the persistent per-port session:
/// - If a prior open/recovery session belonged to a replaced sink (`sink_epoch != cur_epoch`),
///   resets the host AUX controller, clears the stale session, and returns `Err(NvStatus::STATE_IN_USE)`
///   WITHOUT admitting the stale continuation against the replacement sink so the caller restarts
///   its sequence cleanly.
/// - Preserves same-sink MOT continuations when `sink_epoch == cur_epoch`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn exec_raw_i2c_aux_with_port_session(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    gpu_id: u32,
    aux_port: u8,
    i2c_addr: u8,
    read_out: Option<&mut [u8]>,
    write_data: Option<&[u8]>,
    mot: bool,
    delay: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    let port_idx = usize::from(aux_port);
    let cur_epoch = current_aux_unplug_epoch(gpu_id, aux_port);
    match retire_saved_aux_session(io, state, port_idx, cur_epoch, false, None, delay) {
        Err(st) => Err(NvStatus(st)),
        // A stale session from a previous sink generation was cleared: force the raw caller to
        // restart its I2C sequence rather than admitting a MOT continuation onto the new sink.
        Ok(true) => Err(NvStatus::STATE_IN_USE),
        Ok(false) => {
            let saved = state.raw_aux_sessions[port_idx].get_or_insert_with(|| SavedAuxSession {
                session: dp_aux::DpAuxI2cSession::new(DpAuxArch::Volta, aux_port),
                sink_epoch: cur_epoch,
            });
            let r = saved
                .session
                .exec_raw_step(io, i2c_addr, read_out, write_data, mot, delay);
            if !saved.session.is_open() && !saved.session.needs_stop_recovery() {
                state.raw_aux_sessions[port_idx] = None;
            }
            r
        }
    }
}

#[inline(never)]
fn ctrl_dp_auxch(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    // `[BIN-580]` `_nv025331rm` (48 B): +0x00 subdev, +0x04 displayId, +0x08 bAddrOnly,
    // +0x0c cmd, +0x10 addr, +0x14 data[16], +0x24 size (0..=15 = len-1), +0x28 replyType.
    b.require(48)?;
    let size_minus_one = b.u32(0x24);
    if size_minus_one > 15 {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    let (_, out_idx, _) = b.dpy(0x04, &state.board)?;
    let aux_port = state.volta_aux_port(out_idx).ok_or(NV_ERR_NOT_SUPPORTED)?;
    let addr_only = b.u8(0x08) != 0;
    let cmd = b.u32(0x0c) & 0xf;
    let addr = b.u32(0x10);
    let len = (size_minus_one as usize) + 1;
    let (is_read, is_native, mot) = ((cmd & 0x3) == 1, (cmd & 0x8) != 0, (cmd & 0x4) != 0);

    let gpu_id = eng.gpu_id;
    let mut io = EngineDispIo(eng);
    prepare_hybrid_pad(&mut io, aux_port, HybridPadMode::Aux);

    let mut delay = busy_delay;
    let mut scratch = [0u8; 16];
    let xfer_len = if !is_native && addr_only { 0 } else { len };
    if !is_read && xfer_len > 0 {
        b.copy_from(0x14, &mut scratch[..xfer_len]);
    }
    let res = if is_native {
        if is_read {
            dp_aux::dp_aux_read_arch(
                &mut io,
                DpAuxArch::Volta,
                aux_port,
                addr,
                &mut scratch[..len],
                &mut delay,
            )
        } else {
            dp_aux::dp_aux_write_arch(
                &mut io,
                DpAuxArch::Volta,
                aux_port,
                addr,
                &scratch[..len],
                &mut delay,
            )
        }
    } else if is_read {
        exec_raw_i2c_aux_with_port_session(
            &mut io,
            state,
            gpu_id,
            aux_port,
            (addr & 0x7f) as u8,
            Some(&mut scratch[..xfer_len]),
            None,
            mot,
            &mut delay,
        )
    } else {
        exec_raw_i2c_aux_with_port_session(
            &mut io,
            state,
            gpu_id,
            aux_port,
            (addr & 0x7f) as u8,
            None,
            Some(&scratch[..xfer_len]),
            mot,
            &mut delay,
        )
    };

    match res {
        // `size` encodes `len - 1`: never report a zero-byte completion for a non-address-only
        // read as a successful 1-byte ACK. Address-only I2C (`xfer_len == 0`) stays ACK.
        Ok(0) if is_read && xfer_len > 0 => {
            b.set_u32(0x28, dp_aux::DP_AUX_STAT_REPLY_NACK);
            Err(NV_ERR_GENERIC)
        }
        Ok(n) => {
            if is_read && n > 0 {
                b.copy_to(0x14, &scratch[..n]);
            }
            b.set_u32(0x24, n.saturating_sub(1) as u32);
            b.set_u32(0x28, dp_aux::DP_AUX_STAT_REPLY_ACK);
            Ok(())
        }
        Err(st) => {
            b.set_u32(0x28, dp_aux::DP_AUX_STAT_REPLY_NACK);
            Err(st.0)
        }
    }
}

#[inline(never)]
fn ctrl_dp_train(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    // NV0073_CTRL_CMD_DP_CTRL (0x00731343, 28 B): +0x04 displayId, +0x08 cmd, +0x0c data, +0x10 err.
    b.require(28)?;
    let (display_id, out_idx, out) = b.dpy(0x04, &state.board)?;
    let aux_port = state.volta_aux_port(out_idx).ok_or(NV_ERR_NOT_SUPPORTED)?;
    let (cmd, data) = (b.u32(0x08), b.u32(0x0c));
    let sor = state.resolve_sor_for_output(display_id, out);
    let sublink = u8::from(out.entry.sor_link_mask == 2);
    let (enhanced, allow_fallback) = ((cmd & 0x80) != 0, (cmd & 0x4000) != 0);
    let req_lanes = match data & 0x1f {
        1 => 1u8,
        2 => 2u8,
        _ => 4u8,
    };
    let req_rate = DpLinkRate::from_dpcd_bw(((data >> 8) & 0xff) as u8).unwrap_or(DpLinkRate::Hbr2);

    let mut io = EngineDispIo(eng);
    let mut delay = busy_delay;
    prepare_hybrid_pad(&mut io, aux_port, HybridPadMode::Aux);

    let mut dpcd_raw = [0u8; 4];
    let (tps3, tps4, max_lanes) = match dp_aux::dp_aux_read_arch(
        &mut io,
        DpAuxArch::Volta,
        aux_port,
        0x00000,
        &mut dpcd_raw,
        &mut delay,
    ) {
        Ok(n) if n >= 3 => {
            let caps = DpcdCaps::parse(&dpcd_raw);
            (
                caps.tps3_supported,
                caps.tps4_supported,
                caps.max_lane_count.clamp(1, 4),
            )
        }
        _ => (false, false, 4),
    };

    let lane_count = req_lanes.min(max_lanes);
    const RATES: [DpLinkRate; 4] = [
        DpLinkRate::Hbr3,
        DpLinkRate::Hbr2,
        DpLinkRate::Hbr,
        DpLinkRate::Rbr,
    ];
    let start_idx = RATES.iter().position(|&r| r == req_rate).unwrap_or(0);
    let end_idx = if allow_fallback {
        RATES.len()
    } else {
        (start_idx + 1).min(RATES.len())
    };

    let mut sink_modified = false;
    for &link_rate in &RATES[start_idx..end_idx] {
        let train_params = DpTrainParams {
            aux_arch: DpAuxArch::Volta,
            aux_port,
            sor,
            sublink,
            is_lane_swapped: false,
            link_rate,
            lane_count,
            enhanced_framing: enhanced,
            tps3_supported: tps3,
            tps4_supported: tps4,
        };
        match nvdisp_v0300::train_dp_link_v0300_checked(&mut io, &train_params, &mut delay) {
            Ok(trained) => {
                if usize::from(sor) < GV100_MAX_SORS {
                    let r = &mut state.sor_routes[usize::from(sor)];
                    r.dp_link_rate = trained.link_rate;
                    r.dp_lane_count = trained.lane_count;
                    r.enhanced_framing = enhanced;
                }
                b.set_u32(0x10, 0);
                return Ok(());
            }
            Err(DpTrainError::Clean(st)) if st == GPU_IS_LOST => {
                if sink_modified && usize::from(sor) < GV100_MAX_SORS {
                    state.sor_routes[usize::from(sor)].dp_lane_count = 0;
                }
                b.set_u32(0x10, 1);
                return Err(st.0);
            }
            Err(DpTrainError::Clean(_)) => {}
            Err(DpTrainError::SinkLinkModified(st)) => {
                sink_modified = true;
                if st == GPU_IS_LOST {
                    if usize::from(sor) < GV100_MAX_SORS {
                        state.sor_routes[usize::from(sor)].dp_lane_count = 0;
                    }
                    b.set_u32(0x10, 1);
                    return Err(st.0);
                }
            }
            Err(err @ DpTrainError::CleanupFailed { .. }) => {
                if usize::from(sor) < GV100_MAX_SORS {
                    state.sor_routes[usize::from(sor)].dp_lane_count = 0;
                }
                b.set_u32(0x10, 1);
                return Err(err.into_status().0);
            }
        }
    }
    if sink_modified && usize::from(sor) < GV100_MAX_SORS {
        // Sink DPCD 0x100/0x101 was modified and no fallback rate trained: mark this SOR route
        // untrained so SV2 / DP_SET_STREAM_CONFIG cannot reuse a stale prior HBR2 link.
        state.sor_routes[usize::from(sor)].dp_lane_count = 0;
    }
    b.set_u32(0x10, 1);
    Err(NV_ERR_GENERIC)
}

#[inline(never)]
fn ctrl_dfp_dp(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    cmd: u32,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    match cmd {
        // NV0073_CTRL_CMD_DFP_GET_INFO (16 B)
        0x0073_1140 => {
            b.require(16)?;
            let (_, display_id) = b.zero_hdr2(16);
            if let Some((_, out)) = state.board.output_for_dpy_id(display_id) {
                let base = display_channels::ctrl::NV0073_CTRL_DFP_FLAGS_LANE_SINGLE
                    | display_channels::ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR422_CAPABLE
                    | display_channels::ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR444_CAPABLE
                    | display_channels::ctrl::NV0073_CTRL_DFP_FLAGS_LINK_SINGLE;
                let flags = if out.is_dp() {
                    base | 0x4u32 // SIGNAL_DISPLAYPORT
                } else {
                    base | display_channels::ctrl::NV0073_CTRL_DFP_FLAGS_HDMI_CAPABLE
                        | display_channels::ctrl::NV0073_CTRL_DFP_FLAGS_HDMI_ALLOWED
                };
                b.set_u32(8, flags);
            }
        }
        // NV0073_CTRL_CMD_DFP_ASSIGN_SOR (80 B) — FE_CMGR_CLK_LINK_CTRL + FE_CMGR_CLK_SOR_CTRL
        0x0073_1152 => {
            b.require(80)?;
            let (display_id, out_idx, out) = b.dpy(4, &state.board)?;
            let allowed = if out.entry.or_mask != 0 {
                u32::from(out.entry.or_mask) & u32::from(state.caps.sor_mask)
            } else {
                u32::from(state.caps.sor_mask)
            };
            let usable = allowed & !b.u32(8);

            // Prefer existing assignment if permitted, else first free SOR, else first usable.
            let sor = state
                .find_sor_for_dpy(display_id)
                .map(usize::from)
                .filter(|&cur| ((usable >> cur) & 1) != 0)
                .or_else(|| {
                    (0..GV100_MAX_SORS)
                        .find(|&s| ((usable >> s) & 1) != 0 && state.sor_dpy_mask[s] == 0)
                })
                .or_else(|| (0..GV100_MAX_SORS).find(|&s| ((usable >> s) & 1) != 0))
                .ok_or(NV_ERR_INSUFFICIENT_RESOURCES)?;

            let pad_link = state.board.pad_link_for_output(out_idx);
            let mut io = EngineDispIo(eng);
            nvdisp_v0300::configure_link_crossbar(
                &mut io,
                pad_link,
                Some(sor as u8),
                out.entry.sor_link_mask == 2,
            )
            .map_err(|st| st.0)?;

            // Commit software assignment only after crossbar programming succeeded.
            // Physical-output SCDC tracking (`state.out_scdc[out_idx]`) follows the sink across
            // SOR reassignment; refresh `sor_routes[*].hdmi_scdc` to stay consistent.
            for s in 0..GV100_MAX_SORS {
                if (state.sor_dpy_mask[s] & display_id) != 0 {
                    state.sor_dpy_mask[s] &= !display_id;
                    if state.sor_dpy_mask[s] == 0 {
                        state.sor_routes[s].hdmi_scdc = HdmiScdcState::NotConfigured;
                    }
                }
            }
            state.sor_dpy_mask[sor] = display_id;
            state.sor_routes[sor].pad_link = pad_link;
            if out_idx < MAX_BOARD_OUTPUTS {
                state.sor_routes[sor].hdmi_scdc = match state.out_scdc[out_idx] {
                    ScdcTrack::Configured => HdmiScdcState::SinkConfigured,
                    ScdcTrack::Cleared | ScdcTrack::Unconfirmed => HdmiScdcState::NotConfigured,
                };
            }

            for s in 0..GV100_MAX_SORS {
                let dmask = state.sor_dpy_mask[s];
                b.set_u32(0x28 + s * 8, dmask);
                b.set_u32(0x2c + s * 8, u32::from(dmask != 0));
            }
        }
        // NV0073_CTRL_CMD_DP_AUXCH_CTRL (48 B)
        0x0073_1341 => return ctrl_dp_auxch(eng, state, b),
        // NV0073_CTRL_CMD_DP_CTRL (28 B) — DP 1.4 CR+EQ link training
        0x0073_1343 => return ctrl_dp_train(eng, state, b),
        // NV0073_CTRL_CMD_DP_SET_STREAM_CONFIG (84 B)
        0x0073_1362 => {
            b.require(84)?;
            let head = b.head(0x04, state.caps.num_heads)? as u8;
            let sor = b.u32(0x08);
            if sor >= u32::from(state.caps.num_sors) || sor >= GV100_MAX_SORS as u32 {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            let route = state.sor_routes[sor as usize];
            if route.dp_lane_count == 0 {
                return Err(NV_ERR_INVALID_STATE);
            }
            let mut io = EngineDispIo(eng);
            let cfg = SfDpConfig {
                lane_count: route.dp_lane_count.clamp(1, 4),
                enhanced_framing: b.u8(0x50) != 0,
                tu_size: b.u32(0x48).clamp(32, 64) as u8,
                pixel_clock_khz: read_head_assy_pclk_khz(&mut io, head, 148_500),
                link_rate: route.dp_link_rate,
                bpp: 24,
            };
            nvdisp_v0300::sf_dp_configure_v0300(&mut io, head, &cfg).map_err(|st| st.0)?;
        }
        // NV0073_CTRL_CMD_DP_GET_CAPS (60 B R580 / 64 B R620)
        0x0073_1369 => {
            b.require(60)?;
            let zlen = b.len().min(64);
            let _ = b.zero_hdr2(zlen);
            // Volta GV100 DP 1.4 SST: maxLinkRate = 4 (HBR3 8.1 Gbps), DP1.2+DP1.4 (0x3), UHBR = 0.
            // MST is not yet wired on native GV100, so bIsMultistreamSupported &
            // isSingleHeadMSTSupported remain 0 until MST transitions are implemented.
            b.set_u32(0x08, 4);
            b.set_u32(0x0c, 0x3);
            b.set_u32(0x10, 0);
            b.set_u8(0x14, 0); // bIsMultistreamSupported
            b.set_u8(0x16, 1); // bHasIncreasedWatermarkLimits
            b.set_u8(0x18, 0); // isSingleHeadMSTSupported
            b.set_u8(0x1c, 1); // bUseRgFlushSequence
            b.set_u8(0x1d, 1); // bSupportDPDownspread
        }
        // NV0073_CTRL_CMD_DP_SINGLE_HEAD_MULTI_STREAM_MODE (28 B): unimplemented MST transition.
        0x0073_136c => return Err(NV_ERR_NOT_SUPPORTED),
        _ => return Err(UNHANDLED_CMD),
    }
    Ok(())
}

#[inline]
fn is_channel_idle_now(io: &mut impl RegisterIo, ch_id: DispChannelId) -> bool {
    let expected_put = if ch_id.is_dma() {
        ch_id
            .user_area_base()
            .ok()
            .and_then(|base| io.read32(base).ok())
            .unwrap_or(0)
    } else {
        0
    };
    nvdisp_v0300::is_channel_idle(io, ch_id, expected_put, 2).unwrap_or(false)
}

#[inline(never)]
fn ctrl_nvdisp(
    eng: &mut LiveEngine,
    state: &Gv100DisplayState,
    cmd: u32,
    b: &mut CtrlBuf<'_>,
) -> Result<(), u32> {
    match cmd {
        // NV5070_CTRL_CMD_SET_SOR_FLUSH_MODE (20 B) — SF_DP_FLUSH (`0x616554`)
        0x5070_0457 => {
            b.require(20)?;
            let sor = b.u32(0x04) as usize;
            let (enable, immediate) = (b.u8(0x08) != 0, b.u8(0x09) != 0);
            let mut head_mask = b.u32(0x0c);
            if head_mask == 0 && sor < GV100_MAX_SORS {
                if let Some(h) = state.find_head_for_dpy(state.sor_dpy_mask[sor]) {
                    head_mask = 1u32 << h;
                }
            }
            let mut io = EngineDispIo(eng);
            let mut delay = busy_delay;
            let nh = state.caps.num_heads.min(GV100_MAX_HEADS as u8);
            for h in 0..nh {
                if ((head_mask >> h) & 1) != 0 {
                    nvdisp_v0300::sf_dp_flush_v0300(&mut io, h, enable, immediate, &mut delay)
                        .map_err(|_| NV_ERR_GENERIC)?;
                }
            }
        }
        // NVC370_CTRL_CMD_CHANNEL_IDLE (20 B) — live HW channel idle check
        0xc370_0104 => {
            b.require(20)?;
            let mut io = EngineDispIo(eng);
            let all_idle = if let Some(ch_id) = channel_id_from_class(b.u32(0x04), b.u32(0x08)) {
                is_channel_idle_now(&mut io, ch_id)
            } else {
                state.channels.iter().filter(|ch| ch.active).all(|ch| {
                    channel_id_from_class(ch.rm_class, u32::from(ch.instance))
                        .is_none_or(|id| is_channel_idle_now(&mut io, id))
                })
            };
            b.set_u32(0x10, u32::from(all_idle));
        }
        _ => return Err(UNHANDLED_CMD),
    }
    Ok(())
}

/// Dispatches hardware-backed display RM controls (`0x0073xxxx`, `0x50700457`, `0xC3700104`)
/// on a live display-equipped GV100 GPU.
#[inline(never)]
pub(crate) fn handle_rm_control(eng: &mut LiveEngine, cmd: u32, params: &mut [u8]) -> Option<u32> {
    if !is_active(eng) {
        return None;
    }
    let state = unsafe { &mut *eng.gv100_display };
    let mut b = CtrlBuf::new(params);
    let res = match cmd >> 16 {
        0x0073 => match (cmd >> 8) & 0xff {
            0x01 | 0x04 => ctrl_system(eng, state, cmd, &mut b),
            0x02 => ctrl_specific(eng, state, cmd, &mut b),
            0x11 | 0x13 => ctrl_dfp_dp(eng, state, cmd, &mut b),
            _ => Err(UNHANDLED_CMD),
        },
        0x5070 | 0xc370 => ctrl_nvdisp(eng, state, cmd, &mut b),
        _ => Err(UNHANDLED_CMD),
    };
    match res {
        Ok(()) => Some(NV_OK),
        Err(UNHANDLED_CMD) => None,
        Err(st) => Some(st),
    }
}

// ============================================================================
// PDISP Supervisor (`SV1`/`SV2`/`SV3`), Exceptions, VBLANK & Hotplug IRQs
// ============================================================================

#[inline(never)]
fn enable_head_vblank_with_pmc(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    head: u32,
) -> Result<(), u32> {
    let bit = 1u8 << head;
    let was_enabled = (state.vblank_enabled_mask & bit) != 0;
    if !was_enabled {
        nvdisp_v0300::enable_head_vblank(io, head as u8).map_err(|st| st.0)?;
    }
    if let Err(st) = io.write32(NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_PDISP) {
        if !was_enabled && nvdisp_v0300::disable_head_vblank(io, head as u8).is_err() {
            state.vblank_disarm_pending_mask |= bit;
        }
        return Err(st.0);
    }
    state.vblank_enabled_mask |= bit;
    state.vblank_disarm_pending_mask &= !bit;
    Ok(())
}

/// Arms or disarms hardware head VBLANK (`LAST_DATA`, `0x611D80` bit 1) interrupts on a live
/// display-equipped GV100 GPU. Includes `NV_PMC_INTR_EN_SET_0` (`PDISP`) in the checked arming
/// result, avoids clearing pending `LAST_DATA` when the head is already armed for an existing
/// listener, and rolls back a newly enabled head on PMC write failure (recording a pending
/// disarm bit if rollback disarm fails so the retry path cleans up the hardware enable).
#[inline(never)]
pub(crate) fn set_head_vblank_irq(
    eng: &mut LiveEngine,
    head: u32,
    enable: bool,
) -> Result<(), u32> {
    if !is_active(eng) {
        return Err(NV_ERR_INVALID_STATE);
    }
    if head >= GV100_MAX_HEADS as u32 {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    let state = unsafe { &mut *eng.gv100_display };
    if head >= u32::from(state.caps.num_heads) {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    if enable {
        #[cfg(not(nv_rs_edu_guest))]
        if !crate::ga10x_events::gv100_display_irq_ready(eng.gpu_id) {
            return Err(NV_ERR_INVALID_STATE);
        }
    }
    let mut io = EngineDispIo(eng);
    let bit = 1u8 << head;
    if enable {
        enable_head_vblank_with_pmc(&mut io, state, head)
    } else {
        state.vblank_enabled_mask &= !bit;
        match nvdisp_v0300::disable_head_vblank(&mut io, head as u8) {
            Ok(()) => {
                state.vblank_disarm_pending_mask &= !bit;
                Ok(())
            }
            Err(st) => {
                // Record failed hardware disarm so deferred IRQ service and subsequent
                // listener removals retry disarming while this head has no listeners.
                state.vblank_disarm_pending_mask |= bit;
                Err(st.0)
            }
        }
    }
}

/// Retries hardware VBLANK disarm for any head in `vblank_disarm_pending_mask` that currently
/// has no active software listeners (`(vblank_enabled_mask & bit) == 0`).
#[inline(never)]
pub(crate) fn retry_pending_vblank_disarms(eng: &mut LiveEngine) {
    if !is_active(eng) {
        return;
    }
    let state = unsafe { &mut *eng.gv100_display };
    let pending = state.vblank_disarm_pending_mask & !state.vblank_enabled_mask;
    if pending == 0 {
        return;
    }
    let mut io = EngineDispIo(eng);
    for h in 0..GV100_MAX_HEADS {
        let bit = 1u8 << h;
        if (pending & bit) != 0 && nvdisp_v0300::disable_head_vblank(&mut io, h as u8).is_ok() {
            state.vblank_disarm_pending_mask &= !bit;
        }
    }
}

/// Ensures PMGR AUX HPD interrupts are enabled on a live display-equipped GV100 GPU.
#[inline(never)]
pub(crate) fn arm_hotplug_irq(eng: &mut LiveEngine) -> bool {
    if !is_active(eng) {
        return false;
    }
    let aux_mask = unsafe { (*eng.gv100_display).volta_aux_port_mask() };
    // Reject hotplug registration when no AUX-backed HPD IRQ source exists (e.g. GPIO-only TMDS
    // with no armed GPIO/polling event source) so modeset never retains a silent dead listener.
    if aux_mask == 0 {
        return false;
    }
    #[cfg(not(nv_rs_edu_guest))]
    if !crate::ga10x_events::gv100_display_irq_ready(eng.gpu_id) {
        return false;
    }
    let mut io = EngineDispIo(eng);
    nvdisp_v0300::enable_pmgr_aux_intr(&mut io, aux_mask).is_ok()
}

#[inline]
const fn is_tmds_protocol(proto: u32) -> bool {
    matches!(
        proto,
        SOR_PROTOCOL_SINGLE_TMDS_A | SOR_PROTOCOL_SINGLE_TMDS_B | SOR_PROTOCOL_DUAL_TMDS
    )
}

/// One sink SCDC state transition recorded during `prepare_sv2_hdmi_scdc` for best-effort
/// rollback if a later sink fails before the mode switch commits.
#[derive(Clone, Copy, Default)]
struct Sv2ScdcChange {
    sor: u8,
    out_idx: u8,
    prev_track: ScdcTrack,
    /// Sink unplug generation observed before preparation mutated `out_idx`, so rollback skips
    /// restoring a superseded sink's SCDC configuration onto a replacement sink.
    unplug_epoch: u32,
}

#[derive(Clone, Copy, Default)]
struct Sv2ScdcJournal {
    entries: [Sv2ScdcChange; GV100_MAX_SORS],
    len: usize,
}

/// Invalidates stale older-epoch cached SCDC state for `(out_idx, sor)` while preserving any
/// newer-epoch write record already stamped at `>= cur_epoch`.
#[inline]
fn invalidate_stale_scdc_for_epoch(
    state: &mut Gv100DisplayState,
    out_idx: usize,
    sor: usize,
    cur_epoch: u32,
) {
    let is_stale_cache = state.out_scdc[out_idx] != ScdcTrack::Cleared
        && (state.out_scdc_epoch[out_idx].wrapping_sub(cur_epoch) as i32) < 0;
    if is_stale_cache {
        invalidate_output_scdc(state, out_idx);
        if sor < GV100_MAX_SORS {
            state.sor_routes[sor].hdmi_scdc = HdmiScdcState::NotConfigured;
        }
    }
}

/// Best-effort restores earlier HDMI sink SCDC configurations mutated during an aborted SV2
/// attempt:
/// - Rechecks `read_epoch` BEFORE EVERY restore attempt and stops immediately if the sink changed
///   between attempts (no write touched the replacement sink), preserving any newer-epoch write
///   record and invalidating only stale older-epoch cached state WITHOUT marking the replacement
///   sink `Unconfirmed`.
/// - Rechecks `read_epoch` IMMEDIATELY AFTER EVERY write: if the epoch changed across that write,
///   stops immediately and marks `ScdcTrack::Unconfirmed` at `post_epoch` instead of stamping old
///   state or `Cleared` onto the replacement sink.
/// - Retains `ScdcTrack::Unconfirmed` whenever rollback cannot be confirmed over I2C, and NEVER
///   writes a low-rate clear to a sink whose prior track was already `Unconfirmed`.
#[inline(always)]
fn rollback_sv2_hdmi_scdc_with_epoch_fn(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    journal: &Sv2ScdcJournal,
    mut read_epoch: impl FnMut(&Gv100DisplayState, usize) -> u32,
) {
    let mut i = journal.len;
    while i > 0 {
        i -= 1;
        let ch = journal.entries[i];
        let sor = usize::from(ch.sor);
        let out_idx = usize::from(ch.out_idx);
        if out_idx >= MAX_BOARD_OUTPUTS {
            continue;
        }
        let cur_epoch = read_epoch(state, out_idx);
        if cur_epoch != ch.unplug_epoch {
            invalidate_stale_scdc_for_epoch(state, out_idx, sor, cur_epoch);
            continue;
        }
        let restore_high = match ch.prev_track {
            ScdcTrack::Cleared => Some(false),
            ScdcTrack::Configured => Some(true),
            // Keep a previously `Unconfirmed` sink `Unconfirmed` without issuing a sink-only
            // low-rate clear while the source may still be running at high rate.
            ScdcTrack::Unconfirmed => {
                state.out_scdc[out_idx] = ScdcTrack::Unconfirmed;
                if sor < GV100_MAX_SORS {
                    state.sor_routes[sor].hdmi_scdc = HdmiScdcState::NotConfigured;
                }
                None
            }
        };
        let Some(want_high) = restore_high else {
            continue;
        };
        let mut ok = false;
        let mut wrote_across_change: Option<u32> = None;
        let mut replaced_between: Option<u32> = None;
        for _ in 0..MAX_SV_RETRIES.max(1) {
            let pre_epoch = read_epoch(state, out_idx);
            if pre_epoch != ch.unplug_epoch {
                replaced_between = Some(pre_epoch);
                break;
            }
            let wrote_ok = write_sink_hdmi_scdc(io, state, out_idx, want_high);
            let post_epoch = read_epoch(state, out_idx);
            if post_epoch != pre_epoch {
                wrote_across_change = Some(post_epoch);
                break;
            }
            if wrote_ok {
                ok = true;
                break;
            }
        }
        if let Some(new_epoch) = wrote_across_change {
            // A rollback write overlapped a sink change: mark `Unconfirmed` at `new_epoch`
            // instead of stamping old state or `Cleared` onto the replacement sink.
            state.out_scdc[out_idx] = ScdcTrack::Unconfirmed;
            state.out_scdc_epoch[out_idx] = new_epoch;
            if sor < GV100_MAX_SORS {
                state.sor_routes[sor].hdmi_scdc = HdmiScdcState::NotConfigured;
            }
            continue;
        }
        if let Some(new_epoch) = replaced_between {
            // Sink changed between attempts (no write touched the replacement sink): invalidate
            // only stale older-epoch cached state without tagging the replacement `Unconfirmed`.
            invalidate_stale_scdc_for_epoch(state, out_idx, sor, new_epoch);
            continue;
        }
        let (track, hal) = if ok {
            if want_high {
                (ScdcTrack::Configured, HdmiScdcState::SinkConfigured)
            } else {
                (ScdcTrack::Cleared, HdmiScdcState::NotConfigured)
            }
        } else if want_high {
            (ScdcTrack::Unconfirmed, HdmiScdcState::NotConfigured)
        } else {
            (ScdcTrack::Unconfirmed, HdmiScdcState::SinkConfigured)
        };
        state.out_scdc[out_idx] = track;
        state.out_scdc_epoch[out_idx] = match track {
            ScdcTrack::Cleared => 0,
            ScdcTrack::Configured | ScdcTrack::Unconfirmed => ch.unplug_epoch,
        };
        if sor < GV100_MAX_SORS {
            state.sor_routes[sor].hdmi_scdc = hal;
        }
    }
}

#[inline(never)]
fn rollback_sv2_hdmi_scdc(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    gpu_id: u32,
    journal: &Sv2ScdcJournal,
) {
    rollback_sv2_hdmi_scdc_with_epoch_fn(io, state, journal, |st, idx| {
        current_output_unplug_epoch(gpu_id, st, idx)
    });
}

/// Marks outputs touched during `prepare_sv2_hdmi_scdc` as `ScdcTrack::Unconfirmed` without
/// issuing sink-only I2C clears when `handle_sv2` fails after source programming may have begun
/// (e.g. `SUPERVISOR_MAIN_RESTART` timeout), so the next modeset/recovery reconciles both sides.
#[inline]
fn mark_sv2_scdc_unconfirmed(state: &mut Gv100DisplayState, journal: &Sv2ScdcJournal) {
    for ch in &journal.entries[..journal.len] {
        let out_idx = usize::from(ch.out_idx);
        let sor = usize::from(ch.sor);
        if out_idx < MAX_BOARD_OUTPUTS {
            state.out_scdc[out_idx] = ScdcTrack::Unconfirmed;
        }
        if sor < GV100_MAX_SORS {
            state.sor_routes[sor].hdmi_scdc = HdmiScdcState::NotConfigured;
        }
    }
}

/// Programs or clears HDMI 2.0 sink SCDC for valid SV2 routes, retrying transient SCDC clears
/// up to [`MAX_SV_RETRIES`] times. Tracks modified sinks in [`Sv2ScdcJournal`] using the exact
/// single-snapshot `(prev_track, sink_epoch)` returned by `sync_sor_hdmi_scdc_tracked`, and rolls
/// back all attempted sinks (including the failing sink itself) if any active TMDS route fails
/// before source programming begins.
#[inline(never)]
fn prepare_sv2_hdmi_scdc(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    gpu_id: u32,
) -> Result<Sv2ScdcJournal, NvStatus> {
    let ns = usize::from(state.caps.num_sors).min(GV100_MAX_SORS);
    let nh = usize::from(state.caps.num_heads).min(GV100_MAX_HEADS);
    let mut journal = Sv2ScdcJournal::default();
    for s in 0..ns {
        let ac = state.sv_scratch.assy_sor_ctrl[s];
        let owners = (ac & 0xff) as u8;
        let proto = (ac >> 8) & 0xf;
        let is_tmds = is_tmds_protocol(proto);
        let dpy = state.sor_dpy_mask[s];
        let out_idx = state
            .board
            .output_for_dpy_id(dpy)
            .map(|(idx, _)| idx)
            .filter(|&idx| idx < MAX_BOARD_OUTPUTS);

        if owners != 0 && is_tmds {
            let head = usize::from(owners.trailing_zeros() as u8);
            let pclk_khz = if head < nh {
                state.sv_scratch.heads[head].assy_pclk_khz()
            } else {
                0
            };
            let need_high = pclk_khz > 340_000;
            let sync = sync_sor_hdmi_scdc_tracked(
                io,
                state,
                gpu_id,
                s,
                out_idx,
                need_high,
                MAX_SV_RETRIES,
            );
            let mismatched = !sync.hal.matches_pixel_clock(pclk_khz);
            if let Some(idx) = out_idx {
                if (state.out_scdc[idx] != sync.prev_track || mismatched)
                    && journal.len < GV100_MAX_SORS
                {
                    journal.entries[journal.len] = Sv2ScdcChange {
                        sor: s as u8,
                        out_idx: idx as u8,
                        prev_track: sync.prev_track,
                        unplug_epoch: sync.sink_epoch,
                    };
                    journal.len += 1;
                }
            }
            if mismatched {
                rollback_sv2_hdmi_scdc(io, state, gpu_id, &journal);
                return Err(NvStatus(NV_ERR_INVALID_STATE));
            }
        } else if let Some(idx) = out_idx {
            // Detaching or switching away from TMDS: `sync_sor_hdmi_scdc_tracked` performs a
            // single-snapshot epoch check + invalidation and is a no-op if already `Cleared`.
            let sync =
                sync_sor_hdmi_scdc_tracked(io, state, gpu_id, s, Some(idx), false, MAX_SV_RETRIES);
            if state.out_scdc[idx] != sync.prev_track && journal.len < GV100_MAX_SORS {
                journal.entries[journal.len] = Sv2ScdcChange {
                    sor: s as u8,
                    out_idx: idx as u8,
                    prev_track: sync.prev_track,
                    unplug_epoch: sync.sink_epoch,
                };
                journal.len += 1;
            }
        }
    }
    Ok(journal)
}

/// Outcome of handling one batch of acknowledged supervisor stages (`SV1`/`SV2`/`SV3`).
#[derive(Clone, Copy, Debug, Default)]
struct SvServiceOutcome {
    /// Unfinished pre-programming supervisor stage bits that may be safely re-queued to the
    /// worker for bounded retry (never includes any stage that already completed).
    requeue_mask: u8,
    /// Terminal or retry-exhausted error status (0 = ok).
    aborted_err: u32,
}

#[inline(never)]
fn handle_supervisor_events(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    sv_mask: u8,
) -> SvServiceOutcome {
    if sv_mask == 0 {
        return SvServiceOutcome::default();
    }
    let mut remaining = sv_mask & 0x7;
    let gpu_id = eng.gpu_id;
    let mut io = EngineDispIo(eng);
    if let Err(st) = nvdisp_v0300::read_supervisor_state_into(
        &mut io,
        state.caps.num_heads,
        state.caps.num_sors,
        state.caps.num_windows,
        &mut state.sv_scratch,
    ) {
        // Pre-programming BAR0 read failure: allow bounded retry unless GPU is lost.
        if st != GPU_IS_LOST && state.sv_retry_count < MAX_SV_RETRIES {
            state.sv_retry_count += 1;
            return SvServiceOutcome {
                requeue_mask: remaining,
                aborted_err: 0,
            };
        }
        state.sv_retry_count = 0;
        state.sv_abort_count = state.sv_abort_count.wrapping_add(1);
        state.last_sv_error = st.0;
        eng.record_bringup_note(NOTE_GV100_DISP_SV_ABORT, st.0);
        return SvServiceOutcome {
            requeue_mask: 0,
            aborted_err: st.0,
        };
    }

    let mut delay = busy_delay;
    if (remaining & 0x1) != 0 {
        let sv_ctx = SupervisorContext {
            total_ihub_entries: state.caps.ihub_mempool_entries,
            sor_routes: state.sor_routes,
        };
        match nvdisp_v0300::handle_sv1(&mut io, &state.sv_scratch, &sv_ctx, &mut delay) {
            Ok(()) => remaining &= !0x1,
            Err(st) => {
                state.sv_retry_count = 0;
                state.sv_abort_count = state.sv_abort_count.wrapping_add(1);
                state.last_sv_error = st.0;
                eng.record_bringup_note(NOTE_GV100_DISP_SV_ABORT, st.0);
                return SvServiceOutcome {
                    requeue_mask: 0,
                    aborted_err: st.0,
                };
            }
        }
    }

    if (remaining & 0x2) != 0 {
        let pre_ctx = SupervisorContext {
            total_ihub_entries: state.caps.ihub_mempool_entries,
            sor_routes: state.sor_routes,
        };
        // Validate pure SV2 routes, clocks, and IHUB via the shared HAL preflight BEFORE
        // touching sink SCDC over I2C (`check_hdmi_scdc = false`).
        let sv2_res = nvdisp_v0300::preflight_sv2_v0300(&state.sv_scratch, &pre_ctx, false)
            .and_then(|_| {
                let scdc_journal = prepare_sv2_hdmi_scdc(&mut io, state, gpu_id)?;
                let sv_ctx = SupervisorContext {
                    total_ihub_entries: state.caps.ihub_mempool_entries,
                    sor_routes: state.sor_routes,
                };
                let res = nvdisp_v0300::handle_sv2(&mut io, &state.sv_scratch, &sv_ctx, &mut delay);
                if res.is_err() {
                    // Fail-closed: `handle_sv2` may have programmed source registers or issued
                    // `SUPERVISOR_MAIN_RESTART`; do NOT issue a sink-only SCDC clear that could
                    // mismatch a latched source. Leave touched outputs `Unconfirmed` for recovery.
                    mark_sv2_scdc_unconfirmed(state, &scdc_journal);
                }
                res
            });
        match sv2_res {
            Ok(()) => {
                remaining &= !0x2;
                let nh = usize::from(state.caps.num_heads).min(GV100_MAX_HEADS);
                for h in 0..nh {
                    let sor_mask = state.sv_scratch.heads[h].assy_sor_mask;
                    let mut dpy_mask = 0u32;
                    for s in 0..GV100_MAX_SORS {
                        if ((sor_mask >> s) & 1) != 0 {
                            dpy_mask |= state.sor_dpy_mask[s];
                        }
                    }
                    state.head_dpy_mask[h] = dpy_mask;
                }
            }
            Err(st) => {
                // Explicit abort & telemetry: never silently drop an acknowledged SV2 failure,
                // and preserve `ScdcTrack::Unconfirmed` / `SinkConfigured` so low-rate source
                // scrambling stays blocked until sink state is cleared.
                state.sv_retry_count = 0;
                state.sv_abort_count = state.sv_abort_count.wrapping_add(1);
                state.last_sv_error = st.0;
                eng.record_bringup_note(NOTE_GV100_DISP_SV_ABORT, st.0);
                return SvServiceOutcome {
                    requeue_mask: 0,
                    aborted_err: st.0,
                };
            }
        }
    }

    if (remaining & 0x4) != 0 {
        let sv_ctx = SupervisorContext {
            total_ihub_entries: state.caps.ihub_mempool_entries,
            sor_routes: state.sor_routes,
        };
        if let Err(st) = nvdisp_v0300::handle_sv3(&mut io, &state.sv_scratch, &sv_ctx, &mut delay) {
            state.sv_retry_count = 0;
            state.sv_abort_count = state.sv_abort_count.wrapping_add(1);
            state.last_sv_error = st.0;
            eng.record_bringup_note(NOTE_GV100_DISP_SV_ABORT, st.0);
            return SvServiceOutcome {
                requeue_mask: 0,
                aborted_err: st.0,
            };
        }
    }

    state.sv_retry_count = 0;
    SvServiceOutcome::default()
}

/// Outcome of servicing one batch of deferred GV100 display interrupts under `nv_rs_rmapi_lock`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DeferredDispOutcome {
    pub plug_dpy: u32,
    pub unplug_dpy: u32,
    pub aux_irq_dpy: u32,
    pub requeue_sv: u8,
    pub requeue_exc_win: u32,
    pub requeue_exc_winim: u32,
    pub requeue_exc_other: u32,
    pub requeue_exc_restarts: bool,
}

/// Outcome of handling one batch of display channel exceptions, distinguishing pre-ack clear
/// failures (`requeue_*`), failed restart trigger writes (`failed_chn_mask` + `requeue_restarts`),
/// and submitted restarts that timed out awaiting confirmation (`restart_pending_chn_mask`).
#[derive(Clone, Copy, Debug, Default)]
struct ExcServiceOutcome {
    requeue_win: u32,
    requeue_winim: u32,
    requeue_other: u32,
    requeue_restarts: bool,
    restart_pending_chn_mask: [u64; 2],
    failed_chn_mask: [u64; 2],
    last_err: u32,
}

#[inline(never)]
fn handle_one_channel_exception(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    ch_id: DispChannelId,
    delay: &mut impl FnMut(u32),
    out: &mut ExcServiceOutcome,
    mut record_note: impl FnMut(u32, u32),
) -> bool {
    let chn_opt = ch_id
        .channel_num()
        .ok()
        .filter(|&n| (n as usize) < EXCEPT_CHANNEL_SLOTS);
    match nvdisp_v0300::clear_channel_exception(io, ch_id, delay) {
        Ok(info) => match info.restart_error {
            None => {
                if let Some(chn) = chn_opt {
                    chn_mask_clear(&mut state.exc_unconfirmed_restart_mask, chn);
                    chn_mask_clear(&mut state.exc_failed_chn_mask, chn);
                    state.exc_pending_restart_retries[chn as usize] = 0;
                }
                false
            }
            Some(st) if st == nv_rs_core::rmapi::status::TIMEOUT => {
                // Restart trigger write succeeded and timed out awaiting hardware confirmation:
                // record separately and do NOT re-issue `EXCEPT_RESTART_SKIP_TRIGGER`.
                state.exc_error_count = state.exc_error_count.wrapping_add(1);
                state.last_exc_error = st.0;
                if let Some(chn) = chn_opt {
                    state.exc_pending_restart_retries[chn as usize] = 0;
                    chn_mask_clear(&mut state.exc_failed_chn_mask, chn);
                    chn_mask_set(&mut state.exc_unconfirmed_restart_mask, chn);
                    chn_mask_set(&mut out.restart_pending_chn_mask, chn);
                }
                out.last_err = st.0;
                record_note(
                    NOTE_GV100_DISP_EXC_RESTART_PENDING,
                    (info.channel_num << 16) | (st.0 & 0xffff),
                );
                false
            }
            Some(st) => {
                // Exception event was already W1C-cleared, but the restart trigger write failed.
                // For non-GPU_IS_LOST failures, schedule a bounded restart-only retry (without
                // clearing `EVT_STAT` again) covering channels `0..=80` (including cursors).
                state.exc_error_count = state.exc_error_count.wrapping_add(1);
                state.last_exc_error = st.0;
                if let Some(chn) = chn_opt {
                    chn_mask_set(&mut state.exc_failed_chn_mask, chn);
                    chn_mask_set(&mut out.failed_chn_mask, chn);
                    if st != GPU_IS_LOST {
                        state.exc_pending_restart_retries[chn as usize] = MAX_SV_RETRIES;
                        out.requeue_restarts = true;
                    } else {
                        state.exc_pending_restart_retries[chn as usize] = 0;
                    }
                }
                out.last_err = st.0;
                record_note(
                    NOTE_GV100_DISP_EXC_RESTART_WRITE_ERR,
                    (info.channel_num << 16) | (st.0 & 0xffff),
                );
                false
            }
        },
        Err(st) => {
            // Read or event-clear failed before restart trigger was written.
            state.exc_error_count = state.exc_error_count.wrapping_add(1);
            state.last_exc_error = st.0;
            if let Some(chn) = chn_opt {
                chn_mask_set(&mut state.exc_failed_chn_mask, chn);
                chn_mask_set(&mut out.failed_chn_mask, chn);
            }
            out.last_err = st.0;
            record_note(NOTE_GV100_DISP_EXC_CLEAR_ERR, st.0);
            st != GPU_IS_LOST
        }
    }
}

/// Retries pending `EXCEPT_RESTART_SKIP_TRIGGER` writes for channels `0..=80` whose `EVT_STAT`
/// was already acknowledged on an earlier pass without touching `EVT_STAT` again. Returns `true`
/// when at least one channel still has remaining retry budget.
#[inline(never)]
fn retry_pending_exception_restarts_io(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    delay: &mut impl FnMut(u32),
    mut record_note: impl FnMut(u32, u32),
) -> bool {
    let mut still_pending = false;
    for chn in 0..EXCEPT_CHANNEL_SLOTS {
        if state.exc_pending_restart_retries[chn] == 0 {
            continue;
        }
        let chn_u32 = chn as u32;
        match nvdisp_v0300::retry_channel_exception_restart(io, chn_u32, delay) {
            Ok(()) => {
                state.exc_pending_restart_retries[chn] = 0;
                chn_mask_clear(&mut state.exc_failed_chn_mask, chn_u32);
                chn_mask_clear(&mut state.exc_unconfirmed_restart_mask, chn_u32);
            }
            Err(st) if st == nv_rs_core::rmapi::status::TIMEOUT => {
                // Restart write succeeded and timed out awaiting confirmation: stop retrying.
                state.exc_pending_restart_retries[chn] = 0;
                state.exc_error_count = state.exc_error_count.wrapping_add(1);
                state.last_exc_error = st.0;
                chn_mask_clear(&mut state.exc_failed_chn_mask, chn_u32);
                chn_mask_set(&mut state.exc_unconfirmed_restart_mask, chn_u32);
                record_note(
                    NOTE_GV100_DISP_EXC_RESTART_PENDING,
                    (chn_u32 << 16) | (st.0 & 0xffff),
                );
            }
            Err(st) if st == GPU_IS_LOST => {
                state.exc_pending_restart_retries[chn] = 0;
                state.exc_error_count = state.exc_error_count.wrapping_add(1);
                state.last_exc_error = st.0;
                chn_mask_set(&mut state.exc_failed_chn_mask, chn_u32);
                record_note(
                    NOTE_GV100_DISP_EXC_RESTART_WRITE_ERR,
                    (chn_u32 << 16) | (st.0 & 0xffff),
                );
            }
            Err(st) => {
                state.exc_pending_restart_retries[chn] -= 1;
                state.exc_error_count = state.exc_error_count.wrapping_add(1);
                state.last_exc_error = st.0;
                chn_mask_set(&mut state.exc_failed_chn_mask, chn_u32);
                record_note(
                    NOTE_GV100_DISP_EXC_RESTART_WRITE_ERR,
                    (chn_u32 << 16) | (st.0 & 0xffff),
                );
                if state.exc_pending_restart_retries[chn] > 0 {
                    still_pending = true;
                }
            }
        }
    }
    still_pending
}

#[inline(never)]
fn retry_pending_exception_restarts_on_engine(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
) -> bool {
    let mut notes = [(0u32, 0u32); 4];
    let mut note_n = 0usize;
    let still_pending = {
        let mut io = EngineDispIo(eng);
        let mut delay = busy_delay;
        let mut rec = |code: u32, data: u32| {
            if note_n < notes.len() {
                notes[note_n] = (code, data);
                note_n += 1;
            }
        };
        retry_pending_exception_restarts_io(&mut io, state, &mut delay, &mut rec)
    };
    for &(code, data) in &notes[..note_n] {
        eng.record_bringup_note(code, data);
    }
    still_pending
}

#[inline(never)]
fn handle_channel_exceptions(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    exc_win: u32,
    exc_winim: u32,
    exc_other: u32,
) -> ExcServiceOutcome {
    let mut out = ExcServiceOutcome::default();
    let mut notes = [(0u32, 0u32); 4];
    let mut note_n = 0usize;
    {
        let mut io = EngineDispIo(eng);
        let mut delay = busy_delay;
        let mut rec = |code: u32, data: u32| {
            if note_n < notes.len() {
                notes[note_n] = (code, data);
                note_n += 1;
            }
        };
        if (exc_other & 0x1) != 0
            && state.has_active_channel_num(0)
            && handle_one_channel_exception(
                &mut io,
                state,
                DispChannelId::Core,
                &mut delay,
                &mut out,
                &mut rec,
            )
        {
            out.requeue_other |= 0x1;
        }
        for h in 0..GV100_MAX_HEADS as u8 {
            let bit = 1u32 << (16 + u32::from(h));
            if (exc_other & bit) != 0
                && state.has_active_channel_num(73 + u32::from(h))
                && handle_one_channel_exception(
                    &mut io,
                    state,
                    DispChannelId::CursorImm(h),
                    &mut delay,
                    &mut out,
                    &mut rec,
                )
            {
                out.requeue_other |= bit;
            }
        }
        for w in 0..GV100_MAX_WINDOWS as u8 {
            let bit = 1u32 << w;
            if (exc_win & bit) != 0
                && state.has_active_channel_num(1 + u32::from(w))
                && handle_one_channel_exception(
                    &mut io,
                    state,
                    DispChannelId::Window(w),
                    &mut delay,
                    &mut out,
                    &mut rec,
                )
            {
                out.requeue_win |= bit;
            }
            if (exc_winim & bit) != 0
                && state.has_active_channel_num(33 + u32::from(w))
                && handle_one_channel_exception(
                    &mut io,
                    state,
                    DispChannelId::WindowImm(w),
                    &mut delay,
                    &mut out,
                    &mut rec,
                )
            {
                out.requeue_winim |= bit;
            }
        }
    }
    for &(code, data) in &notes[..note_n] {
        eng.record_bringup_note(code, data);
    }
    if (out.requeue_win | out.requeue_winim | out.requeue_other) != 0 {
        if state.exc_retry_count < MAX_SV_RETRIES {
            state.exc_retry_count += 1;
        } else {
            state.exc_retry_count = 0;
            out.requeue_win = 0;
            out.requeue_winim = 0;
            out.requeue_other = 0;
        }
    } else {
        state.exc_retry_count = 0;
    }
    out
}

#[inline]
fn accumulate_vblank_counts(state: &mut Gv100DisplayState, vblank_mask: u8) {
    for (h, cnt) in state.vblank_count.iter_mut().enumerate() {
        if ((vblank_mask >> h) & 1) != 0 {
            *cnt = cnt.wrapping_add(1);
        }
    }
}

/// Complete PDISP interrupt handler (`read_and_ack_pdisp_intr` + `SV1`/`SV2`/`SV3` + exceptions
/// + vblank counter accounting). Safe to call under `nv_rs_rmapi_lock` or in polling tests.
#[inline(never)]
#[allow(dead_code)]
pub(crate) fn handle_pdisp_irq(eng: &mut LiveEngine) -> Result<PdispIntrStatus, NvStatus> {
    if !is_active(eng) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let state = unsafe { &mut *eng.gv100_display };
    let st = {
        let mut io = EngineDispIo(eng);
        nvdisp_v0300::read_and_ack_pdisp_intr(&mut io, state.caps.num_heads)?
    };
    accumulate_vblank_counts(state, st.vblank_head_mask);
    if st.sv_mask != 0 {
        let _ = handle_supervisor_events(eng, state, st.sv_mask);
    }
    if (st.exc_win | st.exc_winim | st.exc_other) != 0 {
        let _ = handle_channel_exceptions(eng, state, st.exc_win, st.exc_winim, st.exc_other);
    }
    Ok(st)
}

/// Invalidates physical-output SCDC tracking for queued unplug bits when either:
/// - the output's cached SCDC predates the latched AUX unplug epoch (so a replacement sink plugged
///   in before deferred service cannot inherit the previous sink's `Configured` record even when
///   live HPD already reads high), OR
/// - live HPD confirms the output is still disconnected.
/// Preserves a newer `Configured` record whose SCDC write already succeeded at/after the latched
/// unplug epoch while live HPD is not disconnected. Hotplug event delivery stays independent.
#[inline(never)]
fn apply_deferred_unplug_scdc(
    io: &mut impl RegisterIo,
    state: &mut Gv100DisplayState,
    unplug_dpy: u32,
    aux_unplug_epochs: [u32; 4],
) {
    if unplug_dpy == 0 {
        return;
    }
    let count = state.board.outputs.output_count().min(MAX_BOARD_OUTPUTS);
    for i in 0..count {
        if (unplug_dpy & (1u32 << i)) == 0 {
            continue;
        }
        let unplug_epoch = state
            .volta_aux_port(i)
            .map_or(0, |p| aux_unplug_epochs[usize::from(p)]);
        let predates_unplug =
            unplug_epoch != 0 && (state.out_scdc_epoch[i].wrapping_sub(unplug_epoch) as i32) < 0;
        if predates_unplug
            || matches!(
                probe_output_connect_state(io, state, i),
                ProbeConnect::Disconnected
            )
        {
            invalidate_output_scdc(state, i);
        }
    }
}

/// Services deferred GV100 PDISP/PMGR interrupt work captured in hard IRQ (`ga10x_events::Gv100`)
/// under `nv_rs_rmapi_lock`. Applies pending unplug epoch invalidation and latches hotplug masks
/// BEFORE supervisor (`SV2`) runs so replacement sinks never inherit stale SCDC state and hotplug
/// delivery remains independent of SV2 failure.
#[inline(never)]
pub(crate) fn service_deferred_disp_irqs(
    eng: &mut LiveEngine,
    work: crate::ga10x_events::Gv100DispWork,
    vblank_mask: u8,
) -> DeferredDispOutcome {
    if !is_active(eng) {
        return DeferredDispOutcome::default();
    }
    let state = unsafe { &mut *eng.gv100_display };
    accumulate_vblank_counts(state, vblank_mask);
    if (state.vblank_disarm_pending_mask & !state.vblank_enabled_mask) != 0 {
        retry_pending_vblank_disarms(eng);
    }
    let state = unsafe { &mut *eng.gv100_display };

    // 1. Resolve AUX hotplug/unplug masks, apply epoch-based SCDC invalidation, and latch pending
    //    hotplug delivery BEFORE SV2 touches SCDC state.
    let (mut plug_dpy, mut unplug_dpy, mut irq_dpy) = (0u32, 0u32, 0u32);
    for p in 0u8..GV100_MAX_AUX_PORTS {
        let mask = state.board.dpy_mask_for_aux_port(p);
        if ((work.aux_plug >> p) & 1) != 0 {
            plug_dpy |= mask;
        }
        if ((work.aux_unplug >> p) & 1) != 0 {
            unplug_dpy |= mask;
        }
        if ((work.aux_irq >> p) & 1) != 0 {
            irq_dpy |= mask;
        }
    }
    if unplug_dpy != 0 {
        let mut io = EngineDispIo(eng);
        apply_deferred_unplug_scdc(&mut io, state, unplug_dpy, work.aux_unplug_epochs);
    }
    state.pending_plug_mask |= plug_dpy;
    state.pending_unplug_mask |= unplug_dpy;
    state.pending_aux_irq_mask |= irq_dpy;

    // 2. Service supervisor stages (`SV1`/`SV2`/`SV3`) against the updated sink SCDC state.
    let mut requeue_sv = 0u8;
    if work.sv_mask != 0 {
        let outcome = handle_supervisor_events(eng, state, work.sv_mask);
        requeue_sv = outcome.requeue_mask;
        let _ = outcome.aborted_err;
    }

    // 3. Retry any previously failed restart-trigger writes (without touching `EVT_STAT` again),
    //    then service newly latched channel exceptions.
    let retry_restarts_pending = if work.retry_exc_restarts {
        retry_pending_exception_restarts_on_engine(eng, state)
    } else {
        false
    };
    let exc_out = if (work.exc_win | work.exc_winim | work.exc_other) != 0 {
        handle_channel_exceptions(eng, state, work.exc_win, work.exc_winim, work.exc_other)
    } else {
        ExcServiceOutcome::default()
    };

    DeferredDispOutcome {
        plug_dpy,
        unplug_dpy,
        aux_irq_dpy: irq_dpy,
        requeue_sv,
        requeue_exc_win: exc_out.requeue_win,
        requeue_exc_winim: exc_out.requeue_winim,
        requeue_exc_other: exc_out.requeue_other,
        requeue_exc_restarts: retry_restarts_pending || exc_out.requeue_restarts,
    }
}

// ============================================================================
// Shared RMAPI Escape Hooks (`execute_kernel_rmapi_op` & `nv_rs_rmapi_execute`)
// ============================================================================

/// Verifies that `(h_client, h_channel)` belongs to `expected_gpu_id` with consistent stored
/// and ancestor device GPU identity when tracked in `node.classes` (preventing cross-GPU binds
/// even if a display channel was duplicated under another GPU's display root).
#[inline]
fn channel_matches_gpu(node: &Node, h_client: u32, h_channel: u32, expected_gpu_id: u32) -> bool {
    match node.classes.find(h_client, h_channel) {
        Some(e) => {
            e.gpu_id == expected_gpu_id
                && node
                    .classes
                    .ancestor_device(h_client, h_channel)
                    .is_some_and(|d| d.gpu_id == e.gpu_id)
        }
        None => node
            .classes
            .ancestor_device(h_client, h_channel)
            .is_none_or(|d| d.gpu_id == expected_gpu_id),
    }
}

/// Retries all `pending_dealloc` channels via the engine-wide non-Core-before-Core helper, then
/// returns `Err(NV_ERR_STATE_IN_USE)` if any active or pending channel for `h_client` still
/// matches `matches_ref`.
#[inline(never)]
fn retry_pending_channels_for_ref(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    h_client: u32,
    client_gen: u64,
    mut matches_ref: impl FnMut(&HwDispChannel) -> bool,
) -> Result<(), u32> {
    retry_pending_channels_ordered(eng, state, true);
    if state.channels.iter().any(|ch| {
        (ch.active || ch.pending_dealloc)
            && ch.client == h_client
            && ch.client_gen == client_gen
            && matches_ref(ch)
    }) {
        return Err(NV_ERR_STATE_IN_USE);
    }
    Ok(())
}

/// Retires any pending-dealloc channels and ContextDMA hash-table bindings referencing
/// `(h_client, h_ctxdma)` in `h_client`'s active instance, removing the modeset `ctxdmas` mirror
/// record once confirmed idle.
#[inline(never)]
fn try_retire_ctxdma_free(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    h_client: u32,
    h_ctxdma: u32,
) -> Result<(), u32> {
    let cur_gen = state.lookup_client_gen(h_client);
    retry_pending_channels_for_ref(eng, state, h_client, cur_gen, |ch| ch.pb_ctxdma == h_ctxdma)?;
    clear_binds_matching(eng, state, |b| {
        b.client == h_client && b.client_gen == cur_gen && b.ctxdma == h_ctxdma
    })?;
    state
        .ctxdmas
        .retain(|c| !(c.client == h_client && c.client_gen == cur_gen && c.h_ctxdma == h_ctxdma));
    Ok(())
}

/// Retires any pending-dealloc channels and ContextDMA hash-table bindings referencing
/// `(h_client, h_mem)` in `h_client`'s active instance, removing the modeset `mems` mirror record
/// once confirmed idle.
#[inline(never)]
fn try_retire_mem_free(
    eng: &mut LiveEngine,
    state: &mut Gv100DisplayState,
    h_client: u32,
    h_mem: u32,
) -> Result<(), u32> {
    let cur_gen = state.lookup_client_gen(h_client);
    retry_pending_channels_for_ref(eng, state, h_client, cur_gen, |ch| ch.pb_mem == h_mem)?;
    clear_binds_matching(eng, state, |b| {
        b.client == h_client && b.client_gen == cur_gen && b.h_mem == h_mem
    })?;
    state
        .mems
        .retain(|m| !(m.client == h_client && m.client_gen == cur_gen && m.h_mem == h_mem));
    Ok(())
}

/// Pre-escape hook for live display-equipped GV100 GPUs. Intercepts:
/// - `0x2a` (`NV_ESC_RM_CONTROL`): `0x0073xxxx`, `0x50700457`, `0xC3700104`, `0x0002_0102/0103`
/// - `0x59` (`NV_ESC_RM_BIND_CONTEXT_DMA`): hardware `DisplayInstanceMemory` bind
/// - `0x29` (`NV_ESC_RM_FREE`): hardware channel / ContextDMA / client teardown before `Node` removes handles
///
/// Returns `Some((rc, sweep_orphans))` when the escape was handled directly, where `sweep_orphans`
/// is `true` ONLY when a display reference may have been retired (unbind, free, or a
/// `BIND_CONTEXTDMA` that retired a prior `pending_cleanup` binding).
#[inline(never)]
pub(crate) fn pre_escape(
    node: &Node,
    engines: &mut LiveEnginePool,
    owner: u64,
    control_node: bool,
    escape: u32,
    top: &mut [u8],
    params: &mut [u8],
) -> Option<(i32, bool)> {
    // Validate escape node kind and exact top-level buffer size using the authoritative
    // `_nv000800rm` table before running any pre-hook so malformed escapes (e.g. a 17-byte
    // `RM_FREE` or non-control-node escape) fall through to `execute_full` (`-EINVAL`) untouched.
    if !matches!(
        nv_rs_core::rmapi::escape::route(escape, top.len(), control_node, 0),
        nv_rs_core::rmapi::escape::Route::Accept { .. }
    ) {
        return None;
    }
    match escape {
        // NV_ESC_RM_CONTROL (0x2a, 32 B NVOS54; status at +0x1c)
        0x2a if top.len() >= 32 => {
            let (client, object, cmd, flags) = (
                le::idx::u32(top, 0),
                le::idx::u32(top, 4),
                le::idx::u32(top, 8),
                le::idx::u32(top, 12),
            );
            if node.server.client_owner(client) != Some(owner) {
                return None;
            }
            // Enforce ordinary RM target-class, method, and serialized/flag admission before
            // dispatching any live display control so rejected/serialized controls (e.g. flags=4)
            // fall through to `Server::control_with_version` with exact stock error ordering.
            if !node.server.admits_control(client, object, cmd, flags) {
                return None;
            }
            let en = node.classes.find(client, object)?;
            let eng = engines.by_gpu_mut(en.gpu_id)?;
            if !is_active(eng) {
                return None;
            }
            if matches!(cmd, 0x0002_0102 | 0x0002_0103)
                && en.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma
            {
                let (st, sweep) = if params.len() < 4 {
                    (NV_ERR_INVALID_ARGUMENT, false)
                } else {
                    let h_channel = le::idx::u32(params, 0);
                    if cmd == 0x0002_0102 {
                        bind_ctxdma_for_handle_checked(eng, Some(node), client, h_channel, object)
                    } else {
                        (
                            unbind_ctxdma_for_handle(eng, Some(node), client, h_channel, object),
                            true,
                        )
                    }
                };
                le::idx::put_u32(top, 28, st);
                return Some((0, sweep));
            }
            let st = handle_rm_control(eng, cmd, params)?;
            le::idx::put_u32(top, 28, st);
            Some((0, false))
        }
        // NV_ESC_RM_BIND_CONTEXT_DMA (0x59, 16 B NVOS49; status at +0x0c)
        0x59 if top.len() >= 16 => {
            let (h_client, h_channel, h_ctxdma) = (
                le::idx::u32(top, 0),
                le::idx::u32(top, 4),
                le::idx::u32(top, 8),
            );
            if node.server.client_owner(h_client) != Some(owner) {
                return None;
            }
            let en = node.classes.find(h_client, h_ctxdma)?;
            if en.kind != nv_rs_core::rmapi::gpu::Kind::ContextDma {
                return None;
            }
            let eng = engines.by_gpu_mut(en.gpu_id)?;
            if !is_active(eng) {
                return None;
            }
            // Only intercept display channels; compute channels / invalid handles use `ControlNode`.
            let state = unsafe { &*eng.gv100_display };
            resolve_disp_channel_num(state, Some(node), h_client, h_channel)?;
            let (st, retired_pending) =
                bind_ctxdma_for_handle_checked(eng, Some(node), h_client, h_channel, h_ctxdma);
            le::idx::put_u32(top, 12, st);
            Some((0, retired_pending))
        }
        // NV_ESC_RM_FREE (0x29, 16 B NVOS00): retire HW channels / ContextDMAs before Node removes
        // handles, refusing non-root frees with NV_ERR_STATE_IN_USE when dependent hardware DMA
        // channels or hash-table bindings could not be retired cleanly.
        0x29 if top.len() >= 16 => {
            let (h_client, h_old) = (le::idx::u32(top, 0), le::idx::u32(top, 8));
            if node.server.client_owner(h_client) != Some(owner) {
                return None;
            }
            if h_client != 0 && h_old == h_client {
                engines.for_each_retained_mut(|eng| {
                    if !eng.gv100_display.is_null() {
                        free_client(eng, h_client);
                    }
                });
                return None;
            }
            if let Some(en) = node.classes.find(h_client, h_old) {
                if let Some(eng) = engines.retained_by_gpu_mut(en.gpu_id) {
                    if !eng.gv100_display.is_null() {
                        let obj_class = node.server.object(h_client, h_old).map_or(0, |o| o.class);
                        let state = unsafe { &mut *eng.gv100_display };
                        if en.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma {
                            if try_retire_ctxdma_free(eng, state, h_client, h_old).is_err() {
                                le::idx::put_u32(top, 12, NV_ERR_STATE_IN_USE);
                                return Some((0, true));
                            }
                        } else if obj_class == 0xc370 {
                            let cur_gen = state.lookup_client_gen(h_client);
                            if free_client_channels_checked(eng, state, h_client, cur_gen).is_err()
                            {
                                le::idx::put_u32(top, 12, NV_ERR_STATE_IN_USE);
                                return Some((0, true));
                            }
                        } else if is_gv100_disp_channel_class(obj_class) {
                            if free_hw_channel_checked(eng, h_client, h_old).is_err() {
                                le::idx::put_u32(top, 12, NV_ERR_STATE_IN_USE);
                                return Some((0, true));
                            }
                        } else if en.kind == nv_rs_core::rmapi::gpu::Kind::Memory
                            && try_retire_mem_free(eng, state, h_client, h_old).is_err()
                        {
                            le::idx::put_u32(top, 12, NV_ERR_STATE_IN_USE);
                            return Some((0, true));
                        }
                    }
                }
            } else if h_client != 0 && h_old != 0 {
                // Modeset-registered ContextDMAs (`h_ctx`, `h_crc_ctx`, `h_pb_ctx`) and `0x003e`
                // sysmem buffers live in `Gv100DisplayState::{ctxdmas,mems}` without a `Node` entry.
                let mut handled: Option<u32> = None;
                engines.for_each_retained_mut(|eng| {
                    if handled.is_some() || eng.gv100_display.is_null() {
                        return;
                    }
                    let state = unsafe { &mut *eng.gv100_display };
                    let is_ctxdma = state
                        .ctxdmas
                        .as_slice()
                        .iter()
                        .any(|c| c.client == h_client && c.h_ctxdma == h_old)
                        || state
                            .binds
                            .as_slice()
                            .iter()
                            .any(|b| b.client == h_client && b.ctxdma == h_old);
                    if is_ctxdma {
                        handled = Some(
                            try_retire_ctxdma_free(eng, state, h_client, h_old)
                                .err()
                                .unwrap_or(NV_OK),
                        );
                        return;
                    }
                    let is_mem = state
                        .mems
                        .as_slice()
                        .iter()
                        .any(|m| m.client == h_client && m.h_mem == h_old);
                    if is_mem {
                        handled = Some(
                            try_retire_mem_free(eng, state, h_client, h_old)
                                .err()
                                .unwrap_or(NV_OK),
                        );
                    }
                });
                if let Some(st) = handled {
                    le::idx::put_u32(top, 12, st);
                    return Some((0, true));
                }
            }
            None
        }
        _ => None,
    }
}

/// Post-escape hook for live display-equipped GV100 GPUs. After `Node` admits a Volta display
/// channel (`0xC37D`, `0xC37E`, `0xC37B`, `0xC37A`) via `NV_ESC_RM_ALLOC` (`0x2b`), programs
/// the real hardware channel registers; on hardware error (or failed display init), rolls back
/// the RM handle in `Node`.
#[inline(never)]
pub(crate) fn post_escape(
    node: &mut Node,
    engines: &mut LiveEnginePool,
    owner: u64,
    escape: u32,
    top: &mut [u8],
    params: &[u8],
    rc: i32,
) {
    if rc != 0 || escape != 0x2b {
        return;
    }
    let Some(status_off) = nv_rs_core::rmapi::node::status_offset(escape, top.len()) else {
        return;
    };
    if le::idx::u32(top, status_off) != NV_OK {
        return;
    }
    let (h_root, h_parent, h_new, h_class) = (
        le::idx::u32(top, 0),
        le::idx::u32(top, 4),
        le::idx::u32(top, 8),
        le::idx::u32(top, 12),
    );
    if !is_gv100_disp_channel_class(h_class) {
        return;
    }
    let Some(en) = node.classes.find(h_root, h_new) else {
        return;
    };
    let Some(eng) = engines.by_gpu_mut(en.gpu_id) else {
        return;
    };
    let hw_res = if is_active(eng) {
        alloc_hw_channel(eng, Some(node), h_root, h_new, h_class, params)
    } else if is_failed_or_pending_retirement(eng) {
        Err(NvStatus(NV_ERR_INVALID_STATE))
    } else {
        return;
    };
    if let Err(st) = hw_res {
        // Roll back the just-admitted handle so RM state and hardware remain consistent.
        let mut free_top = [0u8; 16];
        le::idx::put_u32(&mut free_top, 0, h_root);
        le::idx::put_u32(&mut free_top, 4, h_parent);
        le::idx::put_u32(&mut free_top, 8, h_new);
        let call = nv_rs_core::rmapi::node::Call {
            caller: nv_rs_core::rmapi::server::Caller {
                owner,
                pid: 0,
                admin: true,
                gpu_access: u32::MAX,
                pinned: false,
            },
            escape: 0x29,
            control_node: true,
        };
        let mut writes = nv_rs_core::rmapi::client::UserWrites::default();
        let _ = node.execute_full(
            &mut nv_rs_core::rmapi::memory::NoOs,
            &mut nv_rs_core::rmapi::channel::NoEngine,
            &call,
            &mut free_top,
            &mut [],
            &mut [],
            &mut writes,
        );
        le::idx::put_u32(top, status_off, st.0);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    static TEST_DISPLAY_COUNTER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_display_counters() -> std::sync::MutexGuard<'static, ()> {
        TEST_DISPLAY_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct MockScdcIo {
        fail_after_writes: Option<usize>,
        fail_exact_write: Option<usize>,
        fail_offset: Option<u32>,
        aux_stat_override: Option<u32>,
        fail_reads: bool,
        writes: usize,
        writes_to_offset: [usize; 2],
        tracked_offsets: [u32; 2],
    }

    impl MockScdcIo {
        fn new(fail_after_writes: Option<usize>) -> Self {
            Self {
                fail_after_writes,
                fail_exact_write: None,
                fail_offset: None,
                aux_stat_override: None,
                fail_reads: false,
                writes: 0,
                writes_to_offset: [0; 2],
                tracked_offsets: [0; 2],
            }
        }
    }

    impl RegisterIo for MockScdcIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.fail_reads {
                return Err(nv_rs_core::rmapi::status::TIMEOUT);
            }
            if let Some(aux_stat) = self.aux_stat_override {
                if let Some(base) = DpAuxArch::Volta.port_base(0) {
                    if offset == base + dp_aux::DP_AUX_STAT {
                        return Ok(aux_stat);
                    }
                }
            }
            Ok(pmgr_i2c::OVERRIDE_SCL_IN)
        }
        fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            for i in 0..2 {
                if self.tracked_offsets[i] != 0 && offset == self.tracked_offsets[i] {
                    self.writes_to_offset[i] += 1;
                }
            }
            if self.fail_offset == Some(offset) || self.fail_exact_write == Some(self.writes) {
                return Err(nv_rs_core::rmapi::status::TIMEOUT);
            }
            if self
                .fail_after_writes
                .is_some_and(|limit| self.writes > limit)
            {
                Err(nv_rs_core::rmapi::status::TIMEOUT)
            } else {
                Ok(())
            }
        }
    }

    fn populate_board_entries(board: &mut BoardDisplayInfo, entries: &[(u32, u32)]) {
        let mut img = [0u8; 256];
        let dcb_off = 64usize;
        let hdr_len = 25usize;
        img[dcb_off] = 0x41;
        img[dcb_off + 1] = hdr_len as u8;
        img[dcb_off + 2] = entries.len() as u8;
        img[dcb_off + 3] = 8;
        img[dcb_off + 6..dcb_off + 10].copy_from_slice(&0x4edc_bdcb_u32.to_le_bytes());
        for (i, &(path, caps)) in entries.iter().enumerate() {
            let p = dcb_off + hdr_len + i * 8;
            img[p..p + 4].copy_from_slice(&path.to_le_bytes());
            img[p + 4..p + 8].copy_from_slice(&caps.to_le_bytes());
        }
        board.reset_empty();
        board.outputs =
            nv_rs_core::gpu::display_outputs::BoardOutputs::enumerate(&img, dcb_off as u32)
                .unwrap();
    }

    fn populate_test_board(board: &mut BoardDisplayInfo) {
        let entries: [(u32, u32); 3] = [
            // Output 0: TMDS on I2C port 0, SOR 0|1
            (2u32 | (0u32 << 4) | (0xf << 8) | (3u32 << 24), 0),
            // Output 1: DP on AUX port 0, SOR 1
            (
                6u32 | (0u32 << 4) | (0xf << 8) | (1u32 << 12) | (2u32 << 24),
                0x10,
            ),
            (0x0000_000e, 0),
        ];
        populate_board_entries(board, &entries);
    }

    #[test]
    fn sync_sor_hdmi_scdc_tracks_per_physical_output_across_sor_reassignment_and_disconnect() {
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);

        // With `out_idx = None`, failed high-rate preserves `Cleared`.
        let mut fail_io = MockScdcIo::new(Some(85));
        assert_eq!(
            sync_sor_hdmi_scdc(&mut fail_io, state, 0, 0, None, true, 1),
            HdmiScdcState::NotConfigured
        );
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);
        assert_eq!(fail_io.writes, 0);

        // Output 0 assigned to SOR 0: failed high-rate write (STOP fails after 84 ACKed writes)
        // records `Unconfirmed` against physical output 0.
        state.sor_dpy_mask[0] = 1;
        assert_eq!(
            sync_sor_hdmi_scdc(&mut fail_io, state, 0, 0, Some(0), true, 1),
            HdmiScdcState::NotConfigured
        );
        assert_eq!(state.out_scdc[0], ScdcTrack::Unconfirmed);
        assert!(fail_io.writes > 85);

        // Simulate `ASSIGN_SOR` moving Output 0 from SOR 0 to SOR 1: `out_scdc[0]` stays
        // `Unconfirmed` on the physical sink, so a subsequent 148.5 MHz low-rate sync on SOR 1
        // MUST clear the sink over I2C instead of skipping it.
        state.sor_dpy_mask[0] = 0;
        state.sor_dpy_mask[1] = 1;
        let mut ok_io = MockScdcIo::new(None);
        assert_eq!(
            sync_sor_hdmi_scdc(&mut ok_io, state, 0, 1, Some(0), false, 1),
            HdmiScdcState::NotConfigured
        );
        assert!(
            ok_io.writes > 0,
            "low-rate transition after ASSIGN_SOR must still clear physical sink 0"
        );
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);

        // Disconnect invalidates an `Unconfirmed` output record so a replacement low-rate sink is
        // not blocked.
        state.out_scdc[0] = ScdcTrack::Unconfirmed;
        state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
        invalidate_output_scdc(state, 0);
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::NotConfigured);

        unsafe { Gv100DisplayState::free_boxed(ptr) };
    }

    #[test]
    fn prepare_sv2_hdmi_scdc_rolls_back_earlier_sink_when_later_sink_fails() {
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        let dual_hdmi: [(u32, u32); 3] = [
            // Output 0: TMDS on I2C port 0, SOR 0
            (2u32 | (0u32 << 4) | (0xf << 8) | (1u32 << 24), 0),
            // Output 1: TMDS on I2C port 1, SOR 1
            (
                2u32 | (1u32 << 4) | (0xf << 8) | (1u32 << 12) | (2u32 << 24),
                0,
            ),
            (0x0000_000e, 0),
        ];
        populate_board_entries(&mut state.board, &dual_hdmi);
        state.caps.num_heads = 2;
        state.caps.num_sors = 2;
        state.sor_dpy_mask[0] = 1 << 0;
        state.sor_dpy_mask[1] = 1 << 1;
        state.sv_scratch.heads[0].assy_pclk_hz = 594_000_000;
        state.sv_scratch.heads[1].assy_pclk_hz = 594_000_000;
        state.sv_scratch.assy_sor_ctrl[0] = (1u32 << 0) | (SOR_PROTOCOL_SINGLE_TMDS_A << 8);
        state.sv_scratch.assy_sor_ctrl[1] = (1u32 << 1) | (SOR_PROTOCOL_SINGLE_TMDS_A << 8);

        // Port 0 (`0xd014`) succeeds while Port 1 (`0xd034`) fails: sink 0 must be rolled back
        // from high-rate to `Cleared`, while sink 1 remains `Unconfirmed`.
        let p0_reg = pmgr_i2c::PMGR_I2C_BASE + pmgr_i2c::OFF_OVERRIDE;
        let p1_reg = pmgr_i2c::PMGR_I2C_BASE + pmgr_i2c::PMGR_I2C_STRIDE + pmgr_i2c::OFF_OVERRIDE;
        let mut io = MockScdcIo::new(None);
        io.tracked_offsets = [p0_reg, p1_reg];
        io.fail_offset = Some(p1_reg);

        assert_eq!(
            prepare_sv2_hdmi_scdc(&mut io, state, 0).err(),
            Some(NvStatus(NV_ERR_INVALID_STATE))
        );
        // Sink 0 received both the initial high-rate write (88 writes) and the rollback clear
        // (another 88 writes = 176 writes total).
        assert_eq!(io.writes_to_offset[0], 176);
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::NotConfigured);
        assert_eq!(state.out_scdc[1], ScdcTrack::Unconfirmed);

        // If rollback of sink 0 itself fails over I2C, sink 0 stays `Unconfirmed` / `SinkConfigured`
        // (never falsely marked `Cleared`).
        let mut fail_rb_io = MockScdcIo::new(Some(88));
        state.out_scdc[0] = ScdcTrack::Cleared;
        state.out_scdc[1] = ScdcTrack::Cleared;
        assert_eq!(
            prepare_sv2_hdmi_scdc(&mut fail_rb_io, state, 0).err(),
            Some(NvStatus(NV_ERR_INVALID_STATE))
        );
        assert_eq!(state.out_scdc[0], ScdcTrack::Unconfirmed);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::SinkConfigured);
        assert_eq!(state.out_scdc[1], ScdcTrack::Unconfirmed);

        // Single-sink failing write (override release fails on write 88 after data + STOP):
        // failing sink itself is included in rollback and restored cleanly to `Cleared`.
        state.caps.num_heads = 1;
        state.caps.num_sors = 1;
        state.out_scdc[0] = ScdcTrack::Cleared;
        let mut single_fail = MockScdcIo::new(None);
        single_fail.tracked_offsets = [p0_reg, 0];
        single_fail.fail_exact_write = Some(88);
        assert_eq!(
            prepare_sv2_hdmi_scdc(&mut single_fail, state, 0).err(),
            Some(NvStatus(NV_ERR_INVALID_STATE))
        );
        // 88 writes for the failed high-rate attempt + 88 writes for rollback clear = 176.
        assert_eq!(single_fail.writes_to_offset[0], 176);
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::NotConfigured);

        // Post-source-programming `handle_sv2` failure uses `mark_sv2_scdc_unconfirmed` (marks
        // touched outputs `Unconfirmed` without issuing blind sink-only I2C clears).
        let mut ok_prep = MockScdcIo::new(None);
        let journal = prepare_sv2_hdmi_scdc(&mut ok_prep, state, 0).expect("prepare succeeds");
        assert_eq!(state.out_scdc[0], ScdcTrack::Configured);
        let writes_before = ok_prep.writes;
        mark_sv2_scdc_unconfirmed(state, &journal);
        assert_eq!(ok_prep.writes, writes_before);
        assert_eq!(state.out_scdc[0], ScdcTrack::Unconfirmed);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::NotConfigured);

        // Next high-rate SV2 attempt on an already-`Unconfirmed` sink whose SCDC refresh fails
        // MUST NOT roll back with a low-rate clear (since the source may still run high rate);
        // it must perform ONLY the single failed refresh attempt (88 writes) and stay `Unconfirmed`.
        let mut unconf_fail = MockScdcIo::new(None);
        unconf_fail.tracked_offsets = [p0_reg, 0];
        unconf_fail.fail_exact_write = Some(88);
        assert_eq!(
            prepare_sv2_hdmi_scdc(&mut unconf_fail, state, 0).err(),
            Some(NvStatus(NV_ERR_INVALID_STATE))
        );
        assert_eq!(
            unconf_fail.writes_to_offset[0], 88,
            "rollback must not write low-rate SCDC clear when prev_track was Unconfirmed"
        );
        assert_eq!(state.out_scdc[0], ScdcTrack::Unconfirmed);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::NotConfigured);

        unsafe { Gv100DisplayState::free_boxed(ptr) };
    }

    /// Minimal bit-banged DDC EDID (`0x50`) responder for end-to-end `query_connect_state_mask`
    /// tests on DDC-only HDMI outputs.
    struct MockDdcEdidIo {
        ovr_reg: u32,
        prev_scl: bool,
        prev_sda: bool,
        sda_drive_low: bool,
        phase: u8,
        bit_idx: u8,
        cur_byte: u8,
        addr: u8,
        edid_offset: u8,
        edid: [u8; 256],
    }

    impl MockDdcEdidIo {
        fn new(port: u32, edid: [u8; 256]) -> Self {
            Self {
                ovr_reg: pmgr_i2c::port_reg(port, pmgr_i2c::OFF_OVERRIDE).unwrap(),
                prev_scl: true,
                prev_sda: true,
                sda_drive_low: false,
                phase: 0,
                bit_idx: 0,
                cur_byte: 0,
                addr: 0,
                edid_offset: 0,
                edid,
            }
        }
        fn next_byte(&mut self) -> u8 {
            let b = self.edid[usize::from(self.edid_offset)];
            self.edid_offset = self.edid_offset.wrapping_add(1);
            b
        }
    }

    impl RegisterIo for MockDdcEdidIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset != self.ovr_reg {
                return Ok(0);
            }
            let sda_in = if self.sda_drive_low {
                0
            } else {
                pmgr_i2c::OVERRIDE_SDA_IN
            };
            Ok(pmgr_i2c::OVERRIDE_SCL_IN | sda_in)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset != self.ovr_reg || (value & pmgr_i2c::OVERRIDE_SIGNALS_ENABLE) == 0 {
                return Ok(());
            }
            let scl = (value & pmgr_i2c::OVERRIDE_SCL_OUT) != 0;
            let sda = (value & pmgr_i2c::OVERRIDE_SDA_OUT) != 0;
            if self.prev_scl && scl && self.prev_sda && !sda {
                self.phase = 1;
                self.bit_idx = 0;
                self.cur_byte = 0;
                self.sda_drive_low = false;
            } else if self.prev_scl && scl && !self.prev_sda && sda {
                self.phase = 0;
                self.sda_drive_low = false;
            } else if !self.prev_scl && scl {
                match self.phase {
                    1 | 2 => {
                        if self.bit_idx < 8 {
                            self.cur_byte = (self.cur_byte << 1) | u8::from(sda);
                            self.bit_idx += 1;
                        } else {
                            self.bit_idx = 0;
                            if self.phase == 1 {
                                self.addr = self.cur_byte >> 1;
                                if (self.cur_byte & 1) != 0 {
                                    self.phase = 3;
                                    self.cur_byte = self.next_byte();
                                } else {
                                    self.phase = 2;
                                    self.cur_byte = 0;
                                }
                            } else {
                                if self.addr == pmgr_i2c::DDC_EDID_ADDR {
                                    self.edid_offset = self.cur_byte;
                                }
                                self.cur_byte = 0;
                            }
                        }
                    }
                    3 => {
                        if self.bit_idx < 8 {
                            self.bit_idx += 1;
                        } else {
                            self.bit_idx = 0;
                            if !sda {
                                self.cur_byte = self.next_byte();
                            } else {
                                self.phase = 0;
                            }
                        }
                    }
                    _ => {}
                }
            } else if self.prev_scl && !scl {
                match self.phase {
                    1 => {
                        self.sda_drive_low =
                            self.bit_idx == 8 && (self.cur_byte >> 1) == pmgr_i2c::DDC_EDID_ADDR;
                    }
                    2 => self.sda_drive_low = self.bit_idx == 8,
                    3 if self.bit_idx < 8 => {
                        self.sda_drive_low = ((self.cur_byte >> (7 - self.bit_idx)) & 1) == 0;
                    }
                    _ => self.sda_drive_low = false,
                }
            }
            self.prev_scl = scl;
            self.prev_sda = sda;
            Ok(())
        }
    }

    fn build_test_edid(id: [u8; 10], with_cta_ext: bool, with_scdc: bool) -> [u8; 256] {
        let mut edid = [0u8; 256];
        edid[..8].copy_from_slice(&EDID_HEADER);
        edid[8..18].copy_from_slice(&id);
        edid[126] = u8::from(with_cta_ext);
        let sum0: u8 = edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        edid[127] = 0u8.wrapping_sub(sum0);
        if with_cta_ext {
            let ext = &mut edid[128..256];
            ext[0] = 0x02; // CTA-861
            ext[1] = 0x03; // rev 3
            if with_scdc {
                ext[2] = 12; // dtd_off
                ext[4] = (3 << 5) | 7; // VSDB tag 3, len 7
                ext[5] = 0xd8;
                ext[6] = 0x5d;
                ext[7] = 0xc4;
                ext[8] = 0x01; // version
                ext[9] = 120; // 600 Mcsc
                ext[10] = 0x80; // SCDC_Present
            } else {
                ext[2] = 4; // empty data block collection (HDMI 1.4 without HF-VSDB)
            }
            let sum1: u8 = ext[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            ext[127] = 0u8.wrapping_sub(sum1);
        }
        edid
    }

    #[test]
    fn probe_connect_state_ddc_sink_change_and_deferred_unplug_epoch_handling() {
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.sor_dpy_mask[0] = 1 << 0;
        state.sor_dpy_mask[1] = 1 << 1;

        let id_a = [0x10, 0xac, 0x01, 0x00, 1, 0, 0, 0, 10, 30];
        let id_b = [0x22, 0xf0, 0x02, 0x00, 2, 0, 0, 0, 12, 31];
        let edid_a_scdc = build_test_edid(id_a, true, true);
        let edid_b_no_scdc = build_test_edid(id_b, true, false);
        let edid_a_no_scdc = build_test_edid(id_a, false, false);

        // 1) DDC-only HDMI output 0: validate Monitor A (SCDC-capable) and mark Configured.
        let mut ddc_a = MockDdcEdidIo::new(0, edid_a_scdc);
        assert_eq!(query_connect_state_mask(&mut ddc_a, state, 1 << 0), 1 << 0);
        state.out_scdc[0] = ScdcTrack::Configured;
        state.sor_routes[0].hdmi_scdc = HdmiScdcState::SinkConfigured;

        // 1a) Isolated DDC read error omits connected bit WITHOUT clearing `Configured`.
        let mut i2c_err_io = MockScdcIo::new(None);
        i2c_err_io.fail_reads = true;
        assert_eq!(query_connect_state_mask(&mut i2c_err_io, state, 1 << 0), 0);
        assert_eq!(state.out_scdc[0], ScdcTrack::Configured);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::SinkConfigured);

        // 1b) Re-probing the same SCDC-capable Monitor A preserves `Configured`.
        let mut ddc_a2 = MockDdcEdidIo::new(0, edid_a_scdc);
        assert_eq!(query_connect_state_mask(&mut ddc_a2, state, 1 << 0), 1 << 0);
        assert_eq!(state.out_scdc[0], ScdcTrack::Configured);

        // 1c) Connecting replacement Monitor B (different EDID ID & no SCDC) invalidates stale
        //     `Configured` so low-rate HDMI enable does not demand an unsupported SCDC clear.
        let mut ddc_b = MockDdcEdidIo::new(0, edid_b_no_scdc);
        assert_eq!(query_connect_state_mask(&mut ddc_b, state, 1 << 0), 1 << 0);
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[0].hdmi_scdc, HdmiScdcState::NotConfigured);

        // 1d) Even without a prior cached EDID ID (`out_edid_id_valid == false`), a validated
        //     non-SCDC EDID clears stale `Configured`, while a bad-checksum EDID is ignored.
        state.out_scdc[0] = ScdcTrack::Configured;
        state.out_edid_id_valid[0] = false;
        let mut bad_edid = edid_a_no_scdc;
        bad_edid[127] ^= 0x55;
        reconcile_output_scdc_from_edid(state, 0, &bad_edid[..128]);
        assert_eq!(state.out_scdc[0], ScdcTrack::Configured);
        reconcile_output_scdc_from_edid(state, 0, &edid_a_no_scdc[..128]);
        assert_eq!(state.out_scdc[0], ScdcTrack::Cleared);

        // 2) AUX-backed output 1: Monitor A configured at epoch 0, unplugged (epoch -> 1), then
        //    unconfigured replacement plugged in before deferred service (live HPD is HIGH!).
        //    `out_scdc_epoch[1] (0) < unplug_epoch (1)` MUST invalidate stale `Configured`.
        state.out_scdc[1] = ScdcTrack::Configured;
        state.out_scdc_epoch[1] = 0;
        state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
        let mut hpd_high_io = MockScdcIo::new(None);
        hpd_high_io.aux_stat_override = Some(dp_aux::DP_AUX_STAT_HPD_STATUS);
        apply_deferred_unplug_scdc(&mut hpd_high_io, state, 1 << 1, [1, 0, 0, 0]);
        assert_eq!(state.out_scdc[1], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::NotConfigured);

        // 3) AUX-backed output 1: replacement monitor ALREADY received a new SCDC write at
        //    epoch 1 (`out_scdc_epoch[1] == 1`) with live HPD HIGH -> stale deferred unplug at
        //    epoch 1 MUST preserve the newer `Configured` record.
        state.out_scdc[1] = ScdcTrack::Configured;
        state.out_scdc_epoch[1] = 1;
        state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
        apply_deferred_unplug_scdc(&mut hpd_high_io, state, 1 << 1, [1, 0, 0, 0]);
        assert_eq!(state.out_scdc[1], ScdcTrack::Configured);
        assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::SinkConfigured);

        // 4) Deferred unplug when live HPD confirms unplugged (0) clears SCDC state cleanly even
        //    if epochs match.
        let mut hpd_low_io = MockScdcIo::new(None);
        hpd_low_io.aux_stat_override = Some(0);
        apply_deferred_unplug_scdc(&mut hpd_low_io, state, 1 << 1, [1, 0, 0, 0]);
        assert_eq!(state.out_scdc[1], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::NotConfigured);

        unsafe { Gv100DisplayState::free_boxed(ptr) };
    }

    #[test]
    fn bind_ctxdma_raw_returns_state_in_use_when_rollback_unconfirmed() {
        let _counter_guard = lock_display_counters();
        let mut pool = LiveEnginePool::new();
        let gpu = 0x00ab_0077u32;
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        state.loaded = true;
        state.instmem_pa = 0x10_0000;
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = gpu;
        eng.active = true;
        // Null PCI makes PRAMIN writes fail deterministically.
        eng.pci = ptr::null_mut();
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        // 1) Fresh descriptor fails BEFORE touching the hash table: clean `NV_ERR_GENERIC`,
        //    `retired_pending == false` (no prior pending binding retired), no binding retained.
        let (st_clean, retired_clean) = bind_ctxdma_raw(
            eng,
            state,
            0xc1d0_0001,
            0x2001,
            0x3001,
            0,
            0x40_0000,
            0xfff,
            nvdisp_instmem::CTXDMA_TARGET_PHYS_PCI_COHERENT,
            false,
            false,
        );
        assert_eq!(st_clean, NV_ERR_GENERIC);
        assert!(!retired_clean);
        assert!(state.binds.is_empty());

        // 2) Existing shared descriptor skips descriptor write and fails during hash publish with
        //    unconfirmed rollback: must return `NV_ERR_STATE_IN_USE` (0x63) and retain
        //    `pending_cleanup = true` so callers keep coherent DMA backing alive.
        let cgen = state.ensure_client_gen(0xc1d0_0001).unwrap();
        state
            .binds
            .push(DispInstBind {
                client: 0xc1d0_0001,
                client_gen: cgen,
                ctxdma: 0x2001,
                h_mem: 0x3001,
                chn_num: 1,
                hash_slot: 7,
                inst_32b_idx: nvdisp_instmem::INST_32B_IDX_MIN,
                pending_cleanup: false,
            })
            .unwrap();
        rebuild_instmem_bitmaps(state);
        let (st_unconfirmed, retired_unconfirmed) = bind_ctxdma_raw(
            eng,
            state,
            0xc1d0_0001,
            0x2001,
            0x3001,
            0,
            0x40_0000,
            0xfff,
            nvdisp_instmem::CTXDMA_TARGET_PHYS_PCI_COHERENT,
            false,
            false,
        );
        assert_eq!(st_unconfirmed, NV_ERR_STATE_IN_USE);
        assert!(!retired_unconfirmed);
        assert!(state
            .binds
            .as_slice()
            .iter()
            .any(|b| b.chn_num == 0 && b.pending_cleanup));

        // 3) Vidmem extent check & modeset free helper report busy while pending/active binds
        //    reference the VRAM extent, and clear once binds are retired.
        state
            .mems
            .push(DispRegisteredMem {
                client: 0xc1d0_0001,
                client_gen: cgen,
                device: 0x1001,
                h_mem: 0x3001,
                is_vidmem: true,
                phys_addr: 0x80_0000,
                size: 0x2_0000,
                pte_kind: 0,
            })
            .unwrap();
        assert!(vram_extent_has_active_ref(eng, 0x80_0000, 0x2_0000));
        assert!(!vram_extent_has_active_ref(eng, 0x90_0000, 0x1_0000));
        assert_eq!(
            try_retire_ctxdma_free(eng, state, 0xc1d0_0001, 0x2001),
            Err(NV_ERR_STATE_IN_USE)
        );
        state.binds.clear_and_free();
        assert!(!vram_extent_has_active_ref(eng, 0x80_0000, 0x2_0000));
        assert_eq!(
            try_retire_ctxdma_free(eng, state, 0xc1d0_0001, 0x2001),
            Ok(())
        );

        force_free_on_engine(eng);
    }

    #[test]
    fn alloc_hw_channel_rejects_cross_gpu_ctxdma_and_backing_memory_before_mmio() {
        let _counter_guard = lock_display_counters();
        let mut pool = LiveEnginePool::new();
        let gpu_a = 0x00ab_0010u32;
        let gpu_b = 0x00ab_0020u32;
        let client = 0xc1d0_0055u32;
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.caps.num_heads = 4;
        state.caps.head_mask = 0xf;
        state.caps.num_windows = 8;
        state.caps.window_mask = 0xff;
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = gpu_a;
        eng.active = true;
        // Null PCI means any MMIO access returns `GPU_IS_LOST`, proving GPU checks run BEFORE MMIO.
        eng.pci = ptr::null_mut();
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        let mut node = Node::new();
        let mem_a = 0x4000u32;
        let mem_b = 0x4001u32;
        let ctx_a_ok = 0x5000u32;
        let ctx_b = 0x5001u32;
        let ctx_a_bad_mem = 0x5002u32;
        let ch_a = 0x6001u32;
        let ch_b = 0x6002u32;
        node.classes
            .memory
            .insert(nv_rs_core::rmapi::memory::Object {
                client,
                handle: mem_a,
                gpu: gpu_a,
                size: 0x1_0000,
                backing: nv_rs_core::rmapi::memory::Backing::Video {
                    offset: 0x10_0000,
                    bytes: 0x1_0000,
                    page: 0x1000,
                    pte_kind: 0,
                    scatter_id: 0,
                },
                p2p: 0,
                duped: false,
                display_pin: (0, 0),
            })
            .unwrap();
        node.classes
            .memory
            .insert(nv_rs_core::rmapi::memory::Object {
                client,
                handle: mem_b,
                gpu: gpu_b,
                size: 0x1_0000,
                backing: nv_rs_core::rmapi::memory::Backing::Video {
                    offset: 0x20_0000,
                    bytes: 0x1_0000,
                    page: 0x1000,
                    pte_kind: 0,
                    scatter_id: 0,
                },
                p2p: 0,
                duped: false,
                display_pin: (0, 0),
            })
            .unwrap();
        let make_entry = |handle, parent, gpu_id, kind, instance| nv_rs_core::rmapi::gpu::Entry {
            client,
            handle,
            parent,
            kind,
            gpu_id,
            instance,
            cache_instance: None,
            watchdog: nv_rs_core::rmapi::providers::kernel_rc::Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0xffff,
            default_pdb: None,
            default_space_id: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0xffff,
            is_notifier: false,
        };
        let dev_a = 0x1001u32;
        let dev_b = 0x1002u32;
        node.classes
            .insert_entry(make_entry(
                dev_a,
                client,
                gpu_a,
                nv_rs_core::rmapi::gpu::Kind::Device,
                0,
            ))
            .unwrap();
        node.classes
            .insert_entry(make_entry(
                dev_b,
                client,
                gpu_b,
                nv_rs_core::rmapi::gpu::Kind::Device,
                0,
            ))
            .unwrap();
        node.classes
            .insert_entry(make_entry(
                ctx_a_ok,
                dev_a,
                gpu_a,
                nv_rs_core::rmapi::gpu::Kind::ContextDma,
                mem_a,
            ))
            .unwrap();
        node.classes
            .insert_entry(make_entry(
                ctx_b,
                dev_b,
                gpu_b,
                nv_rs_core::rmapi::gpu::Kind::ContextDma,
                mem_b,
            ))
            .unwrap();
        node.classes
            .insert_entry(make_entry(
                ctx_a_bad_mem,
                dev_a,
                gpu_a,
                nv_rs_core::rmapi::gpu::Kind::ContextDma,
                mem_b,
            ))
            .unwrap();
        node.classes
            .insert_entry(make_entry(
                ch_a,
                dev_a,
                gpu_a,
                nv_rs_core::rmapi::gpu::Kind::BinaryApi,
                0,
            ))
            .unwrap();
        node.classes
            .insert_entry(make_entry(
                ch_b,
                dev_b,
                gpu_b,
                nv_rs_core::rmapi::gpu::Kind::BinaryApi,
                0,
            ))
            .unwrap();

        let mut params = [0u8; 16];
        // 1) Cross-GPU ContextDMA (`ctx_b` on GPU B) for Core channel on GPU A -> rejected before MMIO.
        le::idx::put_u32(&mut params, 4, ctx_b);
        assert_eq!(
            alloc_hw_channel(eng, Some(&node), client, ch_a, 0xc37d, &params),
            Err(NvStatus(NV_ERR_INVALID_OBJECT_HANDLE))
        );
        // 2) Same-GPU ContextDMA (`ctx_a_bad_mem` on GPU A) pointing to GPU B VRAM -> rejected before MMIO.
        le::idx::put_u32(&mut params, 4, ctx_a_bad_mem);
        assert_eq!(
            alloc_hw_channel(eng, Some(&node), client, ch_a, 0xc37d, &params),
            Err(NvStatus(NV_ERR_INVALID_OBJECT_HANDLE))
        );
        // 3) Cross-GPU channel handle (`ch_b` on GPU B) passed to GPU A with valid same-GPU
        //    ContextDMA + backing (`ctx_a_ok` / `mem_a`) so ONLY channel GPU mismatch triggers.
        le::idx::put_u32(&mut params, 4, ctx_a_ok);
        assert_eq!(
            alloc_hw_channel(eng, Some(&node), client, ch_b, 0xc37d, &params),
            Err(NvStatus(NV_ERR_INVALID_OBJECT_HANDLE))
        );

        force_free_on_engine(eng);
    }

    #[test]
    fn failed_teardown_and_force_free_keep_counters_and_slot_reuse_accurate() {
        let _counter_guard = lock_display_counters();
        let mut pool = LiveEnginePool::new();
        let gpu = 0x00ab_0001u32;
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.instmem_loaded = true;
        state.caps.num_heads = 4;
        state.channels[0] = HwDispChannel {
            active: false,
            pending_dealloc: true,
            client: 0xc1d0_0001,
            h_object: 0x1001,
            rm_class: 0xc37e,
            instance: 0,
            chn_num: 1,
            ..HwDispChannel::default()
        };
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = gpu;
        eng.active = true;
        eng.pci = ptr::null_mut();
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        // Repeated free of a stuck `pending_dealloc` channel keeps returning `Err` (never `Ok(false)`).
        assert!(free_hw_channel_checked(eng, 0xc1d0_0001, 0x1001).is_err());
        assert!(free_hw_channel_checked(eng, 0xc1d0_0001, 0x1001).is_err());

        // Without an armed GV100 IRQ route, vblank & hotplug arming both fail closed.
        assert_eq!(set_head_vblank_irq(eng, 0, true), Err(NV_ERR_INVALID_STATE));
        assert!(!arm_hotplug_irq(eng));

        // Even with a GPIO-only TMDS board (`aux_mask == 0`), hotplug registration fails closed
        // because no GPIO/polling IRQ delivery source is armed.
        let gpio_only: [(u32, u32); 2] = [
            (2u32 | (0u32 << 4) | (0xf << 8) | (1u32 << 24), 0),
            (0x0000_000e, 0),
        ];
        populate_board_entries(&mut state.board, &gpio_only);
        assert_eq!(state.volta_aux_port_mask(), 0);
        assert!(!arm_hotplug_irq(eng));

        // Teardown with null PCI & `instmem_loaded` fails and keeps `any_active_or_failed()` true
        // with `LIVE == 0 && FAILED == 1` (never transiently dropping both to zero).
        assert!(!teardown_on_engine(eng));
        assert!(has_pending_retirement(eng));
        assert!(any_active_or_failed());
        assert_eq!(LIVE_GV100_DISPLAY_COUNT.load(Ordering::Acquire), 0);
        assert_eq!(FAILED_GV100_DISPLAY_COUNT.load(Ordering::Acquire), 1);

        // Hot-remove DMA drain (`retire_removed_pci`) calls `force_free_on_engine`, releasing
        // heap state, clearing counters, and making the engine slot reusable.
        eng.active = false;
        eng.set_test_removing_pci(0x1000usize as *mut core::ffi::c_void);
        assert!(pool.retire_removed_pci(gpu, |_| true));
        assert!(pool.test_slot(0).gv100_display.is_null());
        assert!(!has_pending_retirement(pool.test_slot(0)));
        assert!(pool.test_slot(0).is_available());
        assert!(!any_active_or_failed());
        assert_eq!(pool.test_slot(0).gpu_id, 0);
    }

    #[test]
    fn round6_display_runtime_ready_nvos21_status_and_disjoint_vram_extents() {
        let _counter_guard = lock_display_counters();
        use nv_rs_core::rmapi::channel::Engine;
        let mut pool = LiveEnginePool::new();
        let gpu = 0x00ab_0088u32;

        // 1) Inactive slot (`runtime_engines=0`) MUST fail `display_runtime_ready` with NOT_READY
        //    so `0xc37d` never exposes a BAR0 user-area window before display starts.
        assert_eq!(
            pool.display_runtime_ready(gpu),
            Err(nv_rs_core::rmapi::status::NOT_READY)
        );

        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.caps.num_heads = 4;
        state.caps.head_mask = 0xf;
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = gpu;
        eng.active = true;
        eng.pci = ptr::null_mut();
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);
        assert_eq!(pool.display_runtime_ready(gpu), Ok(()));

        // 2) `MODESET_VRAM_CLIENT` orphan sweep checks each orphan's OWN backing extent:
        //    disjoint retired FB A `[0x10_0000..0x12_0000)` is NOT kept pinned by active FB B
        //    `[0x40_0000..0x42_0000)`. Also verify `retained_by_gpu_mut` sees inactive engines.
        state
            .mems
            .push(DispRegisteredMem {
                client: 0xc1d0_0001,
                client_gen: 0,
                device: 0x1001,
                h_mem: 0x3002,
                is_vidmem: true,
                phys_addr: 0x40_0000,
                size: 0x2_0000,
                pte_kind: 0,
            })
            .unwrap();
        state
            .binds
            .push(DispInstBind {
                client: 0xc1d0_0001,
                client_gen: 0,
                ctxdma: 0x2002,
                h_mem: 0x3002,
                chn_num: 1,
                hash_slot: 5,
                inst_32b_idx: nvdisp_instmem::INST_32B_IDX_MIN,
                pending_cleanup: false,
            })
            .unwrap();
        let eng = pool.test_slot_mut(0);
        assert!(!memory_has_active_display_ref(
            eng,
            crate::rmapi_node::MODESET_VRAM_CLIENT,
            1,
            Some((0x10_0000, 0x2_0000))
        ));
        assert!(memory_has_active_display_ref(
            eng,
            crate::rmapi_node::MODESET_VRAM_CLIENT,
            2,
            Some((0x40_0000, 0x2_0000))
        ));
        // Inactive retained engine still reports busy via `display_vram_busy`.
        eng.active = false;
        assert!(pool.retained_by_gpu_mut(gpu).is_some());
        assert!(pool.display_vram_busy(
            gpu,
            crate::rmapi_node::MODESET_VRAM_CLIENT,
            2,
            0x40_0000,
            0x2_0000
        ));
        assert!(!pool.display_vram_busy(
            gpu,
            crate::rmapi_node::MODESET_VRAM_CLIENT,
            1,
            0x10_0000,
            0x2_0000
        ));

        // 3) Pending failed-alloc Core channel (`h_object == 0`) blocks freeing its pushbuffer
        //    ContextDMA with `NV_ERR_STATE_IN_USE`, preventing premature `core_pb` release.
        let eng = pool.test_slot_mut(0);
        eng.active = true;
        state.channels[0] = HwDispChannel {
            active: false,
            pending_dealloc: true,
            client: 0xc1d0_0001,
            client_gen: 0,
            h_object: 0,
            rm_class: 0xc37d,
            instance: 0,
            chn_num: 0,
            pb_ctxdma: 0x9001,
            pb_mem: 0x9002,
        };
        assert_eq!(
            try_retire_ctxdma_free(eng, state, 0xc1d0_0001, 0x9001),
            Err(NV_ERR_STATE_IN_USE)
        );
        assert_eq!(
            try_retire_mem_free(eng, state, 0xc1d0_0001, 0x9002),
            Err(NV_ERR_STATE_IN_USE)
        );

        // 4) 32-byte `NVOS21_PARAMETERS` `post_escape` checks and writes status at `0x1c`
        //    (leaving `0x18` untouched) when hardware channel alloc fails.
        let mut node = Node::new();
        let client = 0xc1d0_0002u32;
        let ch = 0x7001u32;
        node.classes
            .insert_entry(nv_rs_core::rmapi::gpu::Entry {
                client,
                handle: ch,
                parent: client,
                kind: nv_rs_core::rmapi::gpu::Kind::BinaryApi,
                gpu_id: gpu,
                instance: 0,
                cache_instance: None,
                watchdog: nv_rs_core::rmapi::providers::kernel_rc::Requests::default(),
                resource_locks: [0; 3],
                va_mode: 0,
                va_plain: false,
                default_va_geometry: false,
                dma_offset: 0,
                dma_limit: 0,
                default_pdb: None,
                default_space_id: 0,
                ctxdma_flags: 0,
                ctxdma_offset: 0,
                ctxdma_limit: 0,
                is_notifier: false,
            })
            .unwrap();
        let mut top32 = [0u8; 0x20];
        le::idx::put_u32(&mut top32, 0, client);
        le::idx::put_u32(&mut top32, 4, client);
        le::idx::put_u32(&mut top32, 8, ch);
        le::idx::put_u32(&mut top32, 12, 0xc37d);
        le::idx::put_u32(&mut top32, 0x18, 0xdead_beef); // upper half of pAllocParms, NOT status
        le::idx::put_u32(&mut top32, 0x1c, NV_OK); // real NVOS21 status field
        post_escape(&mut node, &mut pool, 1, 0x2b, &mut top32, &[], 0);
        assert_eq!(le::idx::u32(&top32, 0x18), 0xdead_beef);
        assert_ne!(le::idx::u32(&top32, 0x1c), NV_OK);

        // 5) Recorded init failure keeps `display_runtime_ready` returning `INVALID_STATE`.
        let eng = pool.test_slot_mut(0);
        force_free_on_engine(eng);
        set_init_failed(eng, true);
        eng.active = false;
        assert_eq!(
            pool.display_runtime_ready(gpu),
            Err(nv_rs_core::rmapi::status::INVALID_STATE)
        );
        set_init_failed(pool.test_slot_mut(0), false);
    }

    #[test]
    fn round6_channel_exception_restart_distinction_and_unplug_before_sv2() {
        struct MockExcIo {
            mode: u8, // 0=outer err, 1=restart write err, 2=restart poll timeout
        }
        impl RegisterIo for MockExcIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.mode == 0 {
                    return Err(nv_rs_core::rmapi::status::INVALID_STATE);
                }
                if self.mode == 2 && offset == nvdisp_v0300::NV_PDISP_FE_EXCEPT_BASE {
                    // Keep EXCEPT_RESTART_TRIGGER asserted so poll_mask_eq returns TIMEOUT.
                    return Ok(nvdisp_v0300::EXCEPT_RESTART_TRIGGER);
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
                if self.mode == 1 && offset == nvdisp_v0300::NV_PDISP_FE_EXCEPT_BASE {
                    return Err(GPU_IS_LOST);
                }
                Ok(())
            }
        }

        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        let mut delay = |_us: u32| {};

        // 1a) Pre-ack read/clear error -> requeue = true, failed_chn_mask bit 0 set, note CLEAR_ERR.
        let mut out0 = ExcServiceOutcome::default();
        let mut note0 = 0u32;
        let mut io0 = MockExcIo { mode: 0 };
        let rq0 = handle_one_channel_exception(
            &mut io0,
            state,
            DispChannelId::Core,
            &mut delay,
            &mut out0,
            |c, _| note0 = c,
        );
        assert!(rq0);
        assert_eq!(note0, NOTE_GV100_DISP_EXC_CLEAR_ERR);
        assert!(chn_mask_test(&state.exc_failed_chn_mask, 0));
        assert!(!chn_mask_test(&state.exc_unconfirmed_restart_mask, 0));

        // 1b) Restart write failure with GPU_IS_LOST -> requeue = false, no restart retry,
        //     failed_chn_mask set, note RESTART_WRITE_ERR.
        let mut out1 = ExcServiceOutcome::default();
        let mut note1 = 0u32;
        let mut io1 = MockExcIo { mode: 1 };
        let rq1 = handle_one_channel_exception(
            &mut io1,
            state,
            DispChannelId::Core,
            &mut delay,
            &mut out1,
            |c, _| note1 = c,
        );
        assert!(!rq1);
        assert!(!out1.requeue_restarts);
        assert_eq!(state.exc_pending_restart_retries[0], 0);
        assert_eq!(note1, NOTE_GV100_DISP_EXC_RESTART_WRITE_ERR);
        assert!(chn_mask_test(&out1.failed_chn_mask, 0));
        assert!(!chn_mask_test(&out1.restart_pending_chn_mask, 0));

        // 1c) Submitted restart poll TIMEOUT -> requeue = false, unconfirmed_restart_mask set,
        //     note RESTART_PENDING (distinct from failed write).
        let mut out2 = ExcServiceOutcome::default();
        let mut note2 = 0u32;
        let mut io2 = MockExcIo { mode: 2 };
        let rq2 = handle_one_channel_exception(
            &mut io2,
            state,
            DispChannelId::Core,
            &mut delay,
            &mut out2,
            |c, _| note2 = c,
        );
        assert!(!rq2);
        assert!(!out2.requeue_restarts);
        assert_eq!(state.exc_pending_restart_retries[0], 0);
        assert_eq!(note2, NOTE_GV100_DISP_EXC_RESTART_PENDING);
        assert!(chn_mask_test(&out2.restart_pending_chn_mask, 0));
        assert!(chn_mask_test(&state.exc_unconfirmed_restart_mask, 0));

        // 2) `service_deferred_disp_irqs` with BOTH unplug (epoch 1) AND SV2 in the same batch:
        //    must invalidate stale `Configured` (epoch 0) SCDC BEFORE SV2 runs and deliver unplug
        //    hotplug even when SV2 fails (null PCI).
        let _counter_guard = lock_display_counters();
        let mut pool = LiveEnginePool::new();
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = 0x00ab_0099;
        eng.active = true;
        eng.pci = ptr::null_mut();
        state.loaded = true;
        state.sor_dpy_mask[1] = 1 << 1;
        state.out_scdc[1] = ScdcTrack::Configured;
        state.out_scdc_epoch[1] = 0;
        state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        let work = crate::ga10x_events::Gv100DispWork {
            sv_mask: 0x2,
            aux_unplug: 0x1,
            aux_unplug_epochs: [1, 0, 0, 0],
            ..crate::ga10x_events::Gv100DispWork::default()
        };
        let outcome = service_deferred_disp_irqs(eng, work, 0);
        assert_eq!(outcome.unplug_dpy, 1 << 1);
        assert_eq!(state.pending_unplug_mask, 1 << 1);
        assert_eq!(state.out_scdc[1], ScdcTrack::Cleared);
        assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::NotConfigured);

        force_free_on_engine(eng);
    }

    #[test]
    fn round7_cursor_restart_retry_and_cross_client_core_ordering() {
        let _counter_guard = lock_display_counters();

        // 1) Cursor channel 73 (`>= 64`): restart trigger write fails with transient
        //    INVALID_STATE after EVT_STAT clear -> schedules bounded restart-only retry without
        //    clearing EVT_STAT again; succeeds on retry and clears mask + retry budget.
        struct MockCursorRestartIo {
            fail_writes_left: usize,
            evt_stat_writes: usize,
            restart_writes: usize,
            timeout_poll: bool,
        }
        impl RegisterIo for MockCursorRestartIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let ch73_exc = nvdisp_v0300::NV_PDISP_FE_EXCEPT_BASE
                    + 73 * nvdisp_v0300::NV_PDISP_FE_EXCEPT_STRIDE;
                if self.timeout_poll && offset == ch73_exc {
                    return Ok(nvdisp_v0300::EXCEPT_RESTART_TRIGGER);
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == nvdisp_v0300::NV_PDISP_FE_EVT_STAT_EXC_OTHER {
                    self.evt_stat_writes += 1;
                    return Ok(());
                }
                let ch73_exc = nvdisp_v0300::NV_PDISP_FE_EXCEPT_BASE
                    + 73 * nvdisp_v0300::NV_PDISP_FE_EXCEPT_STRIDE;
                if offset == ch73_exc && value == nvdisp_v0300::EXCEPT_RESTART_SKIP_TRIGGER {
                    self.restart_writes += 1;
                    if self.fail_writes_left > 0 {
                        self.fail_writes_left -= 1;
                        return Err(nv_rs_core::rmapi::status::INVALID_STATE);
                    }
                    return Ok(());
                }
                Ok(())
            }
        }

        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        let mut delay = |_us: u32| {};
        let mut io = MockCursorRestartIo {
            fail_writes_left: 2,
            evt_stat_writes: 0,
            restart_writes: 0,
            timeout_poll: false,
        };
        let mut out = ExcServiceOutcome::default();
        let rq_evt = handle_one_channel_exception(
            &mut io,
            state,
            DispChannelId::CursorImm(0),
            &mut delay,
            &mut out,
            |_, _| {},
        );
        assert!(!rq_evt);
        assert!(out.requeue_restarts);
        assert!(chn_mask_test(&state.exc_failed_chn_mask, 73));
        assert_eq!(state.exc_pending_restart_retries[73], MAX_SV_RETRIES);
        assert_eq!(io.evt_stat_writes, 1);
        assert_eq!(io.restart_writes, 1);

        // Retry 1 still fails transiently -> still_pending = true, EVT_STAT NOT written again!
        assert!(retry_pending_exception_restarts_io(
            &mut io,
            state,
            &mut delay,
            |_, _| {}
        ));
        assert_eq!(io.evt_stat_writes, 1);
        assert_eq!(io.restart_writes, 2);
        assert_eq!(state.exc_pending_restart_retries[73], MAX_SV_RETRIES - 1);

        // Retry 2 succeeds -> clears retry budget & failed mask without touching EVT_STAT.
        assert!(!retry_pending_exception_restarts_io(
            &mut io,
            state,
            &mut delay,
            |_, _| {}
        ));
        assert_eq!(io.evt_stat_writes, 1);
        assert_eq!(io.restart_writes, 3);
        assert_eq!(state.exc_pending_restart_retries[73], 0);
        assert!(!chn_mask_test(&state.exc_failed_chn_mask, 73));

        // Retry hitting TIMEOUT marks submitted-unconfirmed on cursor channel 73 and stops retrying.
        state.exc_pending_restart_retries[73] = MAX_SV_RETRIES;
        io.timeout_poll = true;
        assert!(!retry_pending_exception_restarts_io(
            &mut io,
            state,
            &mut delay,
            |_, _| {}
        ));
        assert_eq!(state.exc_pending_restart_retries[73], 0);
        assert!(chn_mask_test(&state.exc_unconfirmed_restart_mask, 73));
        assert!(!chn_mask_test(&state.exc_failed_chn_mask, 73));

        // 2) Cross-client non-Core-before-Core ordering: Client A owns Core (active/pending),
        //    Client B owns an active Window. Freeing Client A's Core MUST fail with STATE_IN_USE
        //    and keep Core pending rather than deallocating Core while Client B's Window is live.
        let mut pool = LiveEnginePool::new();
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = 0x00ab_009a;
        eng.active = true;
        eng.pci = ptr::null_mut();
        state.loaded = true;
        state.channels[0] = HwDispChannel {
            active: true,
            pending_dealloc: false,
            client: 0xc1d0_000a,
            client_gen: 0,
            h_object: 0x1000,
            rm_class: 0xc37d,
            instance: 0,
            chn_num: 0,
            pb_ctxdma: 0x2000,
            pb_mem: 0x3000,
        };
        state.channels[1] = HwDispChannel {
            active: true,
            pending_dealloc: false,
            client: 0xc1d0_000b,
            client_gen: 0,
            h_object: 0x1001,
            rm_class: 0xc37e,
            instance: 0,
            chn_num: 1,
            pb_ctxdma: 0x2001,
            pb_mem: 0x3001,
        };
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        assert_eq!(
            free_hw_channel_checked(eng, 0xc1d0_000a, 0x1000),
            Err(NvStatus::STATE_IN_USE)
        );
        assert!(state.channels[0].pending_dealloc);
        assert!(state.channels[0].active);
        assert!(!state.has_active_core());
        assert!(state.channels[1].active);
        // Client A's pushbuffer memory remains pinned while Client B's Window blocks Core retry.
        assert!(memory_has_active_display_ref(
            eng,
            0xc1d0_000a,
            0x3000,
            None
        ));

        force_free_on_engine(eng);
    }

    #[test]
    fn round8_dealloc_clears_restart_budget_scdc_epoch_pre_escape_vblank_disarm_and_pb_confirm() {
        let _counter_guard = lock_display_counters();
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.caps.num_heads = 2;
        state.caps.num_sors = 2;

        // 1) Item #5: direct low-rate `sync_sor_hdmi_scdc` (e.g. `SET_HDMI_ENABLE`) after an
        //    unplug IRQ bumped `aux_unplug_epoch` MUST invalidate the stale `Configured` record
        //    first rather than attempting an SCDC clear on a non-SCDC replacement sink and
        //    tagging it `Unconfirmed` with the post-unplug epoch.
        let gpu_id = 0x00ab_0088u32;
        state.out_scdc[1] = ScdcTrack::Configured;
        state.out_scdc_epoch[1] = 0;
        state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
        let mut fail_io = MockScdcIo::new(Some(0));
        crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
            let scdc = sync_sor_hdmi_scdc(&mut fail_io, state, gpu_id, 1, Some(1), false, 1);
            assert_eq!(scdc, HdmiScdcState::NotConfigured);
            assert_eq!(state.out_scdc[1], ScdcTrack::Cleared);
            assert_eq!(state.out_scdc_epoch[1], 0);
        });

        // 2) Item #6: confirmed `DEALLOC` clears `exc_pending_restart_retries[chn]`,
        //    `exc_failed_chn_mask`, and `exc_unconfirmed_restart_mask` before resetting channel.
        let mut pool = LiveEnginePool::new();
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = gpu_id;
        eng.active = true;
        eng.pci = ptr::null_mut();
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        let win_chn = 3u8;
        state.channels[0] = HwDispChannel {
            active: true,
            pending_dealloc: false,
            client: 0xc1d0_8801,
            client_gen: 0,
            h_object: 0x5001,
            rm_class: 0xdead, // triggers `channel_id_from_class == None` -> confirmed Ok(())
            instance: 0,
            chn_num: win_chn,
            pb_ctxdma: 0,
            pb_mem: 0,
        };
        state.exc_pending_restart_retries[usize::from(win_chn)] = MAX_SV_RETRIES;
        chn_mask_set(&mut state.exc_failed_chn_mask, u32::from(win_chn));
        chn_mask_set(&mut state.exc_unconfirmed_restart_mask, u32::from(win_chn));
        assert!(free_channels_matching(eng, state, false, |_| true).is_ok());
        assert_eq!(state.exc_pending_restart_retries[usize::from(win_chn)], 0);
        assert!(!chn_mask_test(
            &state.exc_failed_chn_mask,
            u32::from(win_chn)
        ));
        assert!(!chn_mask_test(
            &state.exc_unconfirmed_restart_mask,
            u32::from(win_chn)
        ));

        // 3) Item #8: failed hardware vblank disarm records `vblank_disarm_pending_mask` while
        //    clearing `vblank_enabled_mask` and returning an error.
        state.vblank_enabled_mask = 1;
        state.vblank_disarm_pending_mask = 0;
        // `eng.pci == null` causes `disable_head_vblank` BAR0 read to fail cleanly.
        assert!(set_head_vblank_irq(eng, 0, false).is_err());
        assert_eq!(state.vblank_enabled_mask & 1, 0);
        assert_eq!(state.vblank_disarm_pending_mask & 1, 1);

        // 4) Item #9: `pre_escape` validates control_node and exact 16-byte `RM_FREE` size
        //    BEFORE touching display state (17-byte or device-node `RM_FREE` must NOT call
        //    `free_client` and must leave display channels untouched!).
        let mut node = Node::new();
        let owner = 0x5555u64;
        let who = nv_rs_core::rmapi::server::Caller {
            owner,
            pid: 1,
            admin: true,
            gpu_access: !0u32,
            pinned: false,
        };
        let mut alloc_root = [0u8; 0x30];
        let call_root = nv_rs_core::rmapi::node::Call {
            caller: who,
            escape: nv_rs_core::rmapi::escape::RM_ALLOC,
            control_node: true,
        };
        let mut writes = nv_rs_core::rmapi::client::UserWrites::default();
        let _ = node.execute(&call_root, &mut alloc_root, &mut [], &mut writes);
        let client = le::idx::u32(&alloc_root, 8);
        assert_ne!(client, 0);
        assert_eq!(node.server.client_owner(client), Some(owner));

        let slot_eng = pool.test_slot_mut(0);
        let st_ref = unsafe { &mut *slot_eng.gv100_display };
        st_ref.channels[0] = HwDispChannel {
            active: true,
            pending_dealloc: false,
            client,
            client_gen: 0,
            h_object: 0x6001,
            rm_class: 0xdead,
            instance: 0,
            chn_num: 1,
            pb_ctxdma: 0,
            pb_mem: 0,
        };
        let mut bad_len_free = [0u8; 17];
        le::idx::put_u32(&mut bad_len_free, 0, client);
        le::idx::put_u32(&mut bad_len_free, 8, client);
        assert!(pre_escape(
            &node,
            &mut pool,
            owner,
            true,
            0x29,
            &mut bad_len_free,
            &mut []
        )
        .is_none());
        assert!(unsafe { (*pool.test_slot(0).gv100_display).channels[0].active });

        let mut dev_node_free = [0u8; 16];
        le::idx::put_u32(&mut dev_node_free, 0, client);
        le::idx::put_u32(&mut dev_node_free, 8, client);
        assert!(pre_escape(
            &node,
            &mut pool,
            owner,
            false,
            0x29,
            &mut dev_node_free,
            &mut []
        )
        .is_none());
        assert!(unsafe { (*pool.test_slot(0).gv100_display).channels[0].active });

        // Valid 16-byte control-node `RM_FREE` retires client display channels.
        assert!(pre_escape(
            &node,
            &mut pool,
            owner,
            true,
            0x29,
            &mut dev_node_free,
            &mut []
        )
        .is_none());
        assert!(!unsafe { (*pool.test_slot(0).gv100_display).channels[0].active });

        // 5) Item #4: `confirm_pb_retired` reports `(false, true)` while an exact CRC PRAMIN hash
        //    entry remains in `binds`, and `(true, false)` once the binding and channel are gone.
        let eng = pool.test_slot_mut(0);
        let st_ref = unsafe { &mut *eng.gv100_display };
        let cgen = st_ref.ensure_client_gen(0xc1d0_8803).unwrap();
        let _ = st_ref.binds.push(DispInstBind {
            client: 0xc1d0_8803,
            client_gen: cgen,
            chn_num: 0,
            ctxdma: 0x7100,
            h_mem: 0x7200,
            hash_slot: 0,
            inst_32b_idx: nvdisp_instmem::INST_32B_IDX_MIN,
            pending_cleanup: true,
        });
        assert_eq!(
            confirm_pb_retired(eng, cgen, 0xc1d0_8803, 0x7100, 0x7200, 0xc37d, 0),
            Some((false, true))
        );
        unsafe { (*eng.gv100_display).binds.clear_and_free() };
        assert_eq!(
            confirm_pb_retired(eng, cgen, 0xc1d0_8803, 0x7100, 0x7200, 0xc37d, 0),
            Some((true, false))
        );

        force_free_on_engine(eng);
    }

    #[test]
    fn round9_edid_stop_clears_size_sv2_rollback_epoch_vblank_rollback_and_client_gen_isolation() {
        let _counter_guard = lock_display_counters();
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.caps.num_heads = 2;
        state.caps.num_sors = 2;

        // 1) Item #5: Failed PMC enable write followed by failed rollback `disable_head_vblank`
        //    MUST set `vblank_disarm_pending_mask` while preserving the original PMC error.
        struct VblankRollbackFailIo {
            pmc_failed: bool,
            enable_writes: u32,
            disable_writes: u32,
        }
        impl RegisterIo for VblankRollbackFailIo {
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                Ok(0)
            }
            fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
                if offset == NV_PMC_INTR_EN_SET_0 {
                    self.pmc_failed = true;
                    return Err(NvStatus(0x5f));
                }
                if !self.pmc_failed {
                    self.enable_writes += 1;
                    Ok(())
                } else {
                    self.disable_writes += 1;
                    Err(NvStatus(0x5e))
                }
            }
        }
        let mut vb_io = VblankRollbackFailIo {
            pmc_failed: false,
            enable_writes: 0,
            disable_writes: 0,
        };
        state.vblank_enabled_mask = 0;
        state.vblank_disarm_pending_mask = 0;
        assert_eq!(enable_head_vblank_with_pmc(&mut vb_io, state, 1), Err(0x5f));
        assert!(vb_io.enable_writes >= 1);
        assert!(vb_io.disable_writes >= 1);
        assert_eq!(state.vblank_enabled_mask & (1 << 1), 0);
        assert_eq!(state.vblank_disarm_pending_mask & (1 << 1), 1 << 1);

        // 2) Item #3: SV2 rollback journal records sink generation (`unplug_epoch`); if the sink
        //    is replaced before rollback runs (`aux_unplug_epoch` advances), rollback MUST skip
        //    restoring the superseded sink's SCDC setting onto the replacement sink while still
        //    restoring an unchanged sink normally.
        let gpu_id = 0x00ab_0099u32;
        let mut journal = Sv2ScdcJournal::default();
        // Output 1 (AUX port 0): stale epoch-1 record invalidated at epoch 2 with 0 I2C writes.
        state.out_scdc[1] = ScdcTrack::Unconfirmed;
        state.out_scdc_epoch[1] = 1;
        journal.entries[0] = Sv2ScdcChange {
            sor: 1,
            out_idx: 1,
            prev_track: ScdcTrack::Configured,
            unplug_epoch: 1,
        };
        journal.len = 1;
        let mut scdc_io = MockScdcIo::new(None);
        crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 2, || {
            rollback_sv2_hdmi_scdc(&mut scdc_io, state, gpu_id, &journal);
            assert_eq!(
                scdc_io.writes, 0,
                "rollback must NOT write superseded SCDC setting to replacement sink"
            );
            assert_eq!(state.out_scdc[1], ScdcTrack::Cleared);
            assert_eq!(state.out_scdc_epoch[1], 0);
        });
        // Same journal at UNCHANGED epoch 1 DOES restore the original sink's `Configured` state.
        let mut scdc_io2 = MockScdcIo::new(None);
        crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
            rollback_sv2_hdmi_scdc(&mut scdc_io2, state, gpu_id, &journal);
            assert!(scdc_io2.writes > 0);
            assert_eq!(state.out_scdc[1], ScdcTrack::Configured);
            assert_eq!(state.out_scdc_epoch[1], 1);
        });

        // 3) Item #2: `ctrl_get_edid_v2` routes raw AUX STOP-recovery errors through the common
        //    error path clearing `bufferSize` (offset 8) to 0 while preserving `NV_ERR_STATE_IN_USE`
        //    (when `eng.pci == null` makes STOP fail recoverably).
        let mut pool = LiveEnginePool::new();
        let eng = pool.test_slot_mut(0);
        eng.gpu_id = gpu_id;
        eng.active = true;
        eng.pci = ptr::null_mut();
        eng.gv100_display = ptr;
        LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

        let mut open_sess = dp_aux::DpAuxI2cSession::new(DpAuxArch::Volta, 0);
        struct OpenMotIo;
        impl RegisterIo for OpenMotIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let base = DpAuxArch::Volta.port_base(0).unwrap();
                if offset == base + dp_aux::DP_AUX_STAT {
                    Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 1)
                } else {
                    Ok(0)
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        assert_eq!(
            open_sess.write(&mut OpenMotIo, 0x50, &[0x00], true, &mut |_| {}),
            Ok(1)
        );
        assert!(open_sess.is_open());
        state.raw_aux_sessions[0] = Some(SavedAuxSession {
            session: open_sess,
            sink_epoch: 0,
        });

        let mut edid_params = [0u8; 256];
        le::idx::put_u32(&mut edid_params, 0, 0); // subDeviceInstance
        le::idx::put_u32(&mut edid_params, 4, 2); // displayId = bit 1 (DP on AUX port 0)
        le::idx::put_u32(&mut edid_params, 8, 128); // pre-populated bufferSize must be cleared!
        let mut cb = CtrlBuf(&mut edid_params);
        assert_eq!(
            ctrl_specific_get_edid_v2(eng, state, &mut cb),
            Err(NV_ERR_STATE_IN_USE)
        );
        assert_eq!(
            le::idx::u32(&edid_params, 8),
            0,
            "bufferSize must be cleared to 0 on STOP recovery error"
        );
        state.raw_aux_sessions[0] = None;

        // 4) Item #8 (Arch Minor): Deferred PB retirement is bound to `(client_gen, GPU lifetime)`,
        //    NOT reusable raw `h_client`!
        let reused_client = 0xc1d0_9999u32;
        let gen_a = state.ensure_client_gen(reused_client).unwrap();
        assert!(gen_a > state.created_gen);
        assert_eq!(display_client_gen(eng, reused_client), gen_a);
        state.channels[0] = HwDispChannel {
            active: false,
            pending_dealloc: true,
            client: reused_client,
            client_gen: gen_a,
            h_object: 0x4001,
            rm_class: 0xc37d,
            instance: 0,
            chn_num: 0,
            pb_ctxdma: 0x8100,
            pb_mem: 0x8200,
        };
        let _ = state.binds.push(DispInstBind {
            client: reused_client,
            client_gen: gen_a,
            ctxdma: 0x8100,
            h_mem: 0x8200,
            chn_num: 0,
            hash_slot: 1,
            inst_32b_idx: nvdisp_instmem::INST_32B_IDX_MIN,
            pending_cleanup: true,
        });
        // Client A frees root: detaches `reused_client` from `client_gens` while retaining `gen_a`.
        free_client(eng, reused_client);
        assert_eq!(display_client_gen(eng, reused_client), 0);

        // Successor Client B reuses the EXACT same `reused_client` handle -> gets a fresh `gen_b`.
        let gen_b = state.ensure_client_gen(reused_client).unwrap();
        assert!(gen_b > gen_a);
        let _ = state.binds.push(DispInstBind {
            client: reused_client,
            client_gen: gen_b,
            ctxdma: 0x8100,
            h_mem: 0x8200,
            chn_num: 0,
            hash_slot: 2,
            inst_32b_idx: nvdisp_instmem::INST_32B_IDX_MIN + 1,
            pending_cleanup: false,
        });

        // Old confirmation for `gen_a` sees `gen_a` still busy and MUST NOT touch `gen_b`!
        assert_eq!(
            confirm_pb_retired(eng, gen_a, reused_client, 0x8100, 0x8200, 0xc37d, 0),
            Some((false, true))
        );
        assert!(state
            .binds
            .as_slice()
            .iter()
            .any(|b| b.client_gen == gen_b && !b.pending_cleanup));

        // Retire Client A's own channel & bind; `confirm_pb_retired(gen_a)` now confirms retired
        // while Client B's live binding (`gen_b`) remains untouched!
        state.channels[0] = HwDispChannel::default();
        state.binds.retain(|b| b.client_gen != gen_a);
        assert_eq!(
            confirm_pb_retired(eng, gen_a, reused_client, 0x8100, 0x8200, 0xc37d, 0),
            Some((true, false))
        );
        assert!(state
            .binds
            .as_slice()
            .iter()
            .any(|b| b.client_gen == gen_b && !b.pending_cleanup));

        // Prior GPU display runtime lifetime (`client_gen <= created_gen`) returns `None`.
        let prior_gpu_gen = state.created_gen;
        assert_eq!(
            confirm_pb_retired(eng, prior_gpu_gen, reused_client, 0x8100, 0x8200, 0xc37d, 0),
            None
        );

        force_free_on_engine(eng);
    }

    #[test]
    fn round10_edid_session_retention_fallback_stop_sv2_epoch_recheck_and_core_pending_on_non_core_err(
    ) {
        let _counter_guard = lock_display_counters();
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.caps.num_heads = 2;
        state.caps.num_sors = 2;
        let base = DpAuxArch::Volta.port_base(0).unwrap();

        // 1) Item #4: Unconfirmed STOP during budgeted EDID read retains `raw_aux_sessions[0]`
        //    with `needs_stop_recovery = true`, and the next transfer on port 0 retries STOP
        //    closure BEFORE starting a new transfer!
        {
            struct UnconfirmedEdidStopIo {
                base: u32,
                last_ctrl: u32,
                last_addr: u32,
                fail_stops: bool,
                stop_submitted: bool,
                stop_attempts: u32,
                data_reads_after_recover: u32,
                recovered: bool,
            }
            impl RegisterIo for UnconfirmedEdidStopIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + dp_aux::DP_AUX_STAT {
                        if self.stop_submitted {
                            self.stop_submitted = false;
                            if self.fail_stops {
                                return Err(NvStatus(0x5e));
                            }
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                        }
                        let cmd = self.last_ctrl & dp_aux::DP_AUX_CTRL_CMD_MASK;
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTWR {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 1);
                        }
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTRD {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 16);
                        }
                        return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_ADDR {
                        self.last_addr = value;
                    } else if offset == self.base + dp_aux::DP_AUX_CTRL
                        && (value & dp_aux::DP_AUX_CTRL_TRANSACTREQ) != 0
                    {
                        self.last_ctrl = value;
                        if (value & dp_aux::DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            self.stop_submitted = true;
                            self.stop_attempts += 1;
                            if !self.fail_stops {
                                self.recovered = true;
                            }
                        } else if self.recovered {
                            self.data_reads_after_recover += 1;
                        }
                    }
                    Ok(())
                }
            }
            let mut io = UnconfirmedEdidStopIo {
                base,
                last_ctrl: 0,
                last_addr: 0,
                fail_stops: true,
                stop_submitted: false,
                stop_attempts: 0,
                data_reads_after_recover: 0,
                recovered: false,
            };
            let mut buf = [0u8; 128];
            assert_eq!(
                read_dp_edid_with_port_session(&mut io, state, 0, 0, &mut buf, &mut |_| {}),
                Err(NV_ERR_STATE_IN_USE)
            );
            assert!(
                state.raw_aux_sessions[0]
                    .as_ref()
                    .is_some_and(|s| s.session.needs_stop_recovery()),
                "unconfirmed STOP during EDID read must retain session on port"
            );

            // Next transfer with STOP still failing is rejected with STATE_IN_USE (no new transfer).
            let prev_stops = io.stop_attempts;
            assert_eq!(
                read_dp_edid_with_port_session(&mut io, state, 0, 0, &mut buf, &mut |_| {}),
                Err(NV_ERR_STATE_IN_USE)
            );
            assert!(io.stop_attempts > prev_stops);
            assert_eq!(io.data_reads_after_recover, 0);

            // Once STOP succeeds, recovery closes the old session first and proceeds with EDID!
            io.fail_stops = false;
            assert_eq!(
                read_dp_edid_with_port_session(&mut io, state, 0, 0, &mut buf, &mut |_| {}),
                Ok(128)
            );
            assert!(io.recovered);
            assert!(io.data_reads_after_recover > 0);
            assert!(state.raw_aux_sessions[0].is_none());
        }

        // 2) Item #3: When primary `stop()` fails pre-submission and fallback STOP succeeds
        //    (closing the session), `read_dp_edid_with_port_session` MUST discard the closed
        //    session and proceed with the EDID read instead of returning `STATE_IN_USE`!
        {
            struct FallbackStopSucceedsIo {
                base: u32,
                last_ctrl: u32,
                fail_first_stat: bool,
            }
            impl RegisterIo for FallbackStopSucceedsIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + dp_aux::DP_AUX_STAT {
                        if self.fail_first_stat {
                            self.fail_first_stat = false;
                            return Err(NvStatus(0x5e));
                        }
                        if (self.last_ctrl & dp_aux::DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                        }
                        let cmd = self.last_ctrl & dp_aux::DP_AUX_CTRL_CMD_MASK;
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTWR {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 1);
                        }
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTRD {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 16);
                        }
                        return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL
                        && (value & dp_aux::DP_AUX_CTRL_TRANSACTREQ) != 0
                    {
                        self.last_ctrl = value;
                    }
                    Ok(())
                }
            }
            let mut open_sess = dp_aux::DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            let mut io = FallbackStopSucceedsIo {
                base,
                last_ctrl: 0,
                fail_first_stat: false,
            };
            assert_eq!(
                open_sess.write(&mut io, 0x50, &[0x00], true, &mut |_| {}),
                Ok(1)
            );
            state.raw_aux_sessions[0] = Some(SavedAuxSession {
                session: open_sess,
                sink_epoch: 0,
            });
            // Primary `stop()` hits pre-submission STAT error, fallback STOP succeeds!
            io.fail_first_stat = true;
            let mut buf = [0u8; 128];
            assert_eq!(
                read_dp_edid_with_port_session(&mut io, state, 0, 0, &mut buf, &mut |_| {}),
                Ok(128)
            );
            assert!(state.raw_aux_sessions[0].is_none());
        }

        // 3) Items #5 & #6:
        //    (a) On rollback epoch mismatch, preserve a newer-epoch write record instead of
        //        clearing it!
        //    (b) Recheck epoch BEFORE every retry attempt and AFTER a write succeeds: if the
        //        epoch advances during a rollback write, mark `Unconfirmed` at the new epoch
        //        rather than stamping old/cleared state onto the replacement sink!
        {
            let gpu_id = 0x00ab_00a0u32;
            let mut journal = Sv2ScdcJournal::default();
            journal.entries[0] = Sv2ScdcChange {
                sor: 1,
                out_idx: 1,
                prev_track: ScdcTrack::Configured,
                unplug_epoch: 1,
            };
            journal.len = 1;

            // (a) Newer-epoch write record (`out_scdc_epoch == 2`) preserved on mismatch.
            state.out_scdc[1] = ScdcTrack::Configured;
            state.out_scdc_epoch[1] = 2;
            state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
            let mut noop_io = MockScdcIo::new(None);
            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 2, || {
                rollback_sv2_hdmi_scdc(&mut noop_io, state, gpu_id, &journal);
                assert_eq!(noop_io.writes, 0);
                assert_eq!(state.out_scdc[1], ScdcTrack::Configured);
                assert_eq!(state.out_scdc_epoch[1], 2);
                assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::SinkConfigured);
            });

            // (b) Epoch advances DURING the first rollback write (which succeeds) -> post-write
            //     epoch check catches the swap and marks `Unconfirmed` at epoch 2 (NOT `Configured`
            //     or `Cleared`!).
            struct EpochBumpDuringWriteIo {
                inner: MockScdcIo,
                gpu_id: u32,
                bumped: bool,
            }
            impl RegisterIo for EpochBumpDuringWriteIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    self.inner.read32(offset)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if !self.bumped {
                        self.bumped = true;
                        crate::ga10x_events::test_set_aux_unplug_epoch(self.gpu_id, 0, 2);
                    }
                    self.inner.write32(offset, value)
                }
            }
            state.out_scdc[1] = ScdcTrack::Cleared;
            state.out_scdc_epoch[1] = 0;
            let mut bump_io = EpochBumpDuringWriteIo {
                inner: MockScdcIo::new(None),
                gpu_id,
                bumped: false,
            };
            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
                rollback_sv2_hdmi_scdc(&mut bump_io, state, gpu_id, &journal);
                assert!(bump_io.bumped);
                assert_eq!(state.out_scdc[1], ScdcTrack::Unconfirmed);
                assert_eq!(state.out_scdc_epoch[1], 2);
                assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::NotConfigured);
            });

            // (c) Attempt 1 FAILS while epoch advances DURING Attempt 1 -> `wrote_across_change`
            //     stops retries immediately (1 attempt total) and marks `Unconfirmed` at epoch 3!
            struct FailOnceThenBumpEpochIo {
                inner: MockScdcIo,
                base: u32,
                gpu_id: u32,
                attempts: u32,
                bumped: bool,
            }
            impl RegisterIo for FailOnceThenBumpEpochIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    self.inner.read32(offset)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_HYBRID_SPARE {
                        self.attempts += 1;
                    }
                    let res = self.inner.write32(offset, value);
                    if res.is_err() && !self.bumped {
                        self.bumped = true;
                        crate::ga10x_events::test_set_aux_unplug_epoch(self.gpu_id, 0, 3);
                    }
                    res
                }
            }
            let mut fail_bump_io = FailOnceThenBumpEpochIo {
                inner: MockScdcIo::new(Some(0)),
                base,
                gpu_id,
                attempts: 0,
                bumped: false,
            };
            state.out_scdc[1] = ScdcTrack::Cleared;
            state.out_scdc_epoch[1] = 0;
            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
                rollback_sv2_hdmi_scdc(&mut fail_bump_io, state, gpu_id, &journal);
                assert_eq!(
                    fail_bump_io.attempts, 1,
                    "retry loop must stop immediately once epoch changes"
                );
                assert_eq!(state.out_scdc[1], ScdcTrack::Unconfirmed);
                assert_eq!(state.out_scdc_epoch[1], 3);
            });

            // (d) Round 11 Item #4: Attempt 1 FAILS cleanly on the old sink (pre==1, post==1),
            //     and epoch advances STRICTLY BETWEEN Attempt 1 and Attempt 2 (pre2==4) so NO
            //     write touches the replacement sink -> stops after 1 attempt total and invalidates
            //     the stale epoch-1 record (`Cleared`, epoch 0) WITHOUT marking the replacement
            //     sink `Unconfirmed`!
            struct CountFailingAttemptsIo {
                inner: MockScdcIo,
                base: u32,
                attempts: u32,
            }
            impl RegisterIo for CountFailingAttemptsIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    self.inner.read32(offset)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_HYBRID_SPARE {
                        self.attempts += 1;
                    }
                    self.inner.write32(offset, value)
                }
            }
            let mut between_io = CountFailingAttemptsIo {
                inner: MockScdcIo::new(Some(0)),
                base,
                attempts: 0,
            };
            state.out_scdc[1] = ScdcTrack::Configured;
            state.out_scdc_epoch[1] = 1;
            state.sor_routes[1].hdmi_scdc = HdmiScdcState::SinkConfigured;
            // Epoch samples: entry=1, attempt1 pre=1, attempt1 post=1, attempt2 pre=4.
            let epoch_seq = [1u32, 1, 1, 4];
            let mut seq_idx = 0usize;
            rollback_sv2_hdmi_scdc_with_epoch_fn(&mut between_io, state, &journal, |_, _| {
                let v = epoch_seq[seq_idx.min(epoch_seq.len() - 1)];
                seq_idx += 1;
                v
            });
            assert_eq!(
                between_io.attempts, 1,
                "must stop before attempt 2 once epoch changed between attempts"
            );
            assert_eq!(
                state.out_scdc[1],
                ScdcTrack::Cleared,
                "epoch change between attempts must invalidate old record, NOT mark replacement Unconfirmed"
            );
            assert_eq!(state.out_scdc_epoch[1], 0);
            assert_eq!(state.sor_routes[1].hdmi_scdc, HdmiScdcState::NotConfigured);
        }

        // 4) Item #8 (Arch Minor) + Round 11 Item #1 (`#4893769054`): When a non-Core channel
        //    fails `DEALLOC` during `free_client`, Core MUST record `pending_dealloc = true` while
        //    keeping `active = true` and Core's exception generation LIVE until Core `DEALLOC`
        //    actually starts once Window clears (while still blocking new non-Core attaches via
        //    `!has_active_core()`)!
        {
            let mut pool = LiveEnginePool::new();
            let eng = pool.test_slot_mut(0);
            let gpu_id = 0x00ab_00a1u32;
            eng.gpu_id = gpu_id;
            eng.active = true;
            eng.pci = ptr::null_mut();
            eng.gv100_display = ptr;
            LIVE_GV100_DISPLAY_COUNT.fetch_add(1, Ordering::AcqRel);

            let client = 0xc1d0_aaaa;
            let cgen = state.ensure_client_gen(client).unwrap();
            state.channels[0] = HwDispChannel {
                active: true,
                pending_dealloc: false,
                client,
                client_gen: cgen,
                h_object: 0x1000,
                rm_class: 0xc37d,
                instance: 0,
                chn_num: 0,
                pb_ctxdma: 0x2000,
                pb_mem: 0x3000,
            };
            state.channels[1] = HwDispChannel {
                active: true,
                pending_dealloc: false,
                client,
                client_gen: cgen,
                h_object: 0x1001,
                rm_class: 0xc37e, // `eng.pci == null` -> `free_channel` fails -> stays pending_dealloc!
                instance: 0,
                chn_num: 1,
                pb_ctxdma: 0x2001,
                pb_mem: 0x3001,
            };

            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 0, || {
                crate::ga10x_events::gv100_activate_channel_exc(gpu_id, 0);
                crate::ga10x_events::gv100_activate_channel_exc(gpu_id, 1);
                assert!(crate::ga10x_events::test_channel_exc_live(gpu_id, 0));

                // Client closes: Window fails DEALLOC, Core records `pending_dealloc = true` while
                // staying `active = true` and keeping Core exception recovery LIVE!
                free_client(eng, client);
                assert_eq!(display_client_gen(eng, client), 0);
                assert!(
                    !state.channels[1].active && state.channels[1].pending_dealloc,
                    "Window must be pending_dealloc after failed DEALLOC"
                );
                assert!(
                    !crate::ga10x_events::test_channel_exc_live(gpu_id, 1),
                    "Window exception generation must be retired once Window DEALLOC started"
                );
                assert!(
                    state.channels[0].active && state.channels[0].pending_dealloc,
                    "Core MUST stay active=true with pending_dealloc=true while waiting on Window"
                );
                assert!(
                    state.has_active_channel_num(0),
                    "Core exception recovery MUST remain eligible while waiting on Window DEALLOC"
                );
                assert!(
                    !state.has_active_core(),
                    "new non-Core channels MUST NOT attach onto a pending_dealloc Core"
                );
                assert!(
                    crate::ga10x_events::test_channel_exc_live(gpu_id, 0),
                    "Core exception generation MUST stay live until Core DEALLOC actually starts"
                );

                // While Window is still stuck, reaper confirms Core is still busy (Core not retired
                // ahead of Window) and Core stays exception-eligible.
                assert_eq!(
                    confirm_pb_retired(eng, cgen, client, 0x2000, 0x3000, 0xc37d, 0),
                    Some((false, false))
                );
                assert!(state.channels[0].active && state.channels[0].pending_dealloc);
                assert!(crate::ga10x_events::test_channel_exc_live(gpu_id, 0));

                // Once Window confirms DEALLOC, reaper retires Window FIRST and starts Core DEALLOC
                // (which fails on null PCI -> NOW Core becomes `active = false` and retires its
                // exception generation!).
                state.channels[1].rm_class = 0xdead;
                assert_eq!(
                    confirm_pb_retired(eng, cgen, client, 0x2000, 0x3000, 0xc37d, 0),
                    Some((false, false))
                );
                assert!(!state.channels[1].pending_dealloc && !state.channels[1].active);
                assert!(!state.channels[0].active && state.channels[0].pending_dealloc);
                assert!(
                    !crate::ga10x_events::test_channel_exc_live(gpu_id, 0),
                    "Core exception generation MUST retire once Core DEALLOC actually begins"
                );

                // Now Core confirms DEALLOC -> reaper confirms retired!
                state.channels[0].rm_class = 0xdead;
                assert_eq!(
                    confirm_pb_retired(eng, cgen, client, 0x2000, 0x3000, 0xc37d, 0),
                    Some((true, false))
                );
                assert!(!state.channels[0].pending_dealloc && !state.channels[0].active);
            });

            force_free_on_engine(eng);
        }
    }

    #[test]
    fn round11_budgeted_retained_stop_and_sink_replacement_retires_stale_0x30_session() {
        let _counter_guard = lock_display_counters();
        let ptr = Gv100DisplayState::alloc_boxed().expect("alloc state");
        let state = unsafe { &mut *ptr };
        populate_test_board(&mut state.board);
        state.loaded = true;
        state.caps.num_heads = 2;
        state.caps.num_sors = 2;
        let base = DpAuxArch::Volta.port_base(0).unwrap();
        let gpu_id = 0x00ab_00b1u32;

        // 1) Item #2 (`#4893769077`): Retained-session STOP recovery in
        //    `read_dp_edid_with_port_session` MUST use `edid_budget` (`stop_budgeted`) so a
        //    continuously I2CDEFERing sink stops within `DP_AUX_STOP_RESERVE_TXNS` (<= 8) instead
        //    of spinning unboundedly through unbudgeted `stop()`.
        {
            struct AlwaysDeferStopIo {
                base: u32,
                stop_txns: u32,
            }
            impl RegisterIo for AlwaysDeferStopIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + dp_aux::DP_AUX_STAT {
                        return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS
                            | (dp_aux::DP_AUX_STAT_REPLY_I2CDEFER
                                << dp_aux::DP_AUX_STAT_REPLY_SHIFT));
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL
                        && (value & dp_aux::DP_AUX_CTRL_TRANSACTREQ) != 0
                    {
                        self.stop_txns += 1;
                    }
                    Ok(())
                }
            }
            struct SeedMotIo {
                base: u32,
            }
            impl RegisterIo for SeedMotIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_STAT {
                        Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 1)
                    } else {
                        Ok(0)
                    }
                }
                fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                    Ok(())
                }
            }
            let mut sess = dp_aux::DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            assert_eq!(
                sess.write(&mut SeedMotIo { base }, 0x30, &[1], true, &mut |_| {}),
                Ok(1)
            );
            state.raw_aux_sessions[0] = Some(SavedAuxSession {
                session: sess,
                sink_epoch: 1,
            });
            let mut defer_io = AlwaysDeferStopIo { base, stop_txns: 0 };
            let mut buf = [0u8; 128];
            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
                assert_eq!(
                    read_dp_edid_with_port_session(
                        &mut defer_io,
                        state,
                        gpu_id,
                        0,
                        &mut buf,
                        &mut |_| {}
                    ),
                    Err(NV_ERR_STATE_IN_USE)
                );
            });
            assert!(
                defer_io.stop_txns > 0 && defer_io.stop_txns <= dp_aux::DP_AUX_STOP_RESERVE_TXNS,
                "retained-session STOP recovery must stay bounded by DP_AUX_STOP_RESERVE_TXNS (got {})",
                defer_io.stop_txns
            );
            assert!(state.raw_aux_sessions[0].is_some());
            state.raw_aux_sessions[0] = None;
        }

        // 2) Item #3 (`#4893769064`) + Round 12 `#4894170833`: Block 2 fails on E-DDC segment
        //    address `0x30` AND its abort STOP on `0x30` fails while `0x30` is still the open
        //    address -> unplug/replug bumps `aux_unplug_epoch` -> replacement monitor NACKs `0x30`
        //    -> `read_dp_edid_with_port_session` MUST issue a standalone host AUX `RESET` BEFORE
        //    the first replacement `DP_AUX_ADDR` write (without probing `0x30`) and read base EDID
        //    at `0x50` cleanly!
        {
            struct SinkSwapEdidIo {
                base: u32,
                last_addr: u32,
                last_ctrl: u32,
                replacement_plugged: bool,
                saw_0x30_after_swap: bool,
                saw_addr_write_after_swap: bool,
                saw_standalone_reset_before_addr_after_swap: bool,
                failed_stop_addr: u32,
                stop_submitted: bool,
            }
            impl RegisterIo for SinkSwapEdidIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + dp_aux::DP_AUX_STAT {
                        if self.replacement_plugged
                            && self.last_addr == u32::from(dp_aux::DDC_SEGMENT_I2C_ADDR)
                        {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS
                                | (dp_aux::DP_AUX_STAT_REPLY_I2CNACK
                                    << dp_aux::DP_AUX_STAT_REPLY_SHIFT));
                        }
                        if self.stop_submitted {
                            self.stop_submitted = false;
                            if !self.replacement_plugged
                                && self.last_addr == u32::from(dp_aux::DDC_SEGMENT_I2C_ADDR)
                            {
                                self.failed_stop_addr = self.last_addr;
                                return Err(NvStatus(0x5e));
                            }
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                        }
                        let cmd = self.last_ctrl & dp_aux::DP_AUX_CTRL_CMD_MASK;
                        if !self.replacement_plugged
                            && self.last_addr == u32::from(dp_aux::DDC_SEGMENT_I2C_ADDR)
                            && cmd == dp_aux::DP_AUX_CTRL_CMD_MOTWR
                        {
                            // Fail block 2's 0x30 MOTWR post-submit so abort_open_addr tries STOP
                            // while 0x30 is STILL the open address (never advancing to 0x50!).
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS
                                | (dp_aux::DP_AUX_STAT_REPLY_I2CNACK
                                    << dp_aux::DP_AUX_STAT_REPLY_SHIFT));
                        }
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTWR {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 1);
                        }
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTRD {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 16);
                        }
                        return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                    }
                    if offset >= self.base + dp_aux::DP_AUX_DATA_IN_0
                        && offset <= self.base + dp_aux::DP_AUX_DATA_IN_0 + 12
                    {
                        // Old sink advertises 2 extension blocks (`blk[126] = 2`, triggering block 2
                        // with segment write to `0x30`); replacement sink advertises 0 extensions.
                        if !self.replacement_plugged {
                            return Ok(0x0202_0202);
                        }
                        return Ok(0);
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_ADDR {
                        self.last_addr = value;
                        if self.replacement_plugged {
                            self.saw_addr_write_after_swap = true;
                        }
                    } else if offset == self.base + dp_aux::DP_AUX_CTRL {
                        if self.replacement_plugged
                            && (value & dp_aux::DP_AUX_CTRL_RESET) != 0
                            && !self.saw_addr_write_after_swap
                        {
                            self.saw_standalone_reset_before_addr_after_swap = true;
                        }
                        if (value & dp_aux::DP_AUX_CTRL_TRANSACTREQ) != 0 {
                            self.last_ctrl = value;
                            if self.replacement_plugged
                                && self.last_addr == u32::from(dp_aux::DDC_SEGMENT_I2C_ADDR)
                            {
                                self.saw_0x30_after_swap = true;
                            }
                            if (value & dp_aux::DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                                self.stop_submitted = true;
                            }
                        }
                    }
                    Ok(())
                }
            }

            let mut io = SinkSwapEdidIo {
                base,
                last_addr: 0,
                last_ctrl: 0,
                replacement_plugged: false,
                saw_0x30_after_swap: false,
                saw_addr_write_after_swap: false,
                saw_standalone_reset_before_addr_after_swap: false,
                failed_stop_addr: 0,
                stop_submitted: false,
            };
            let mut buf = [0u8; 384];
            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
                // Old sink: block 0 + block 1 succeed, block 2 fails on `0x30` AND fails abort
                // STOP while `0x30` is still open.
                assert_eq!(
                    read_dp_edid_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        &mut buf,
                        &mut |_| {}
                    ),
                    Err(NV_ERR_STATE_IN_USE)
                );
                assert_eq!(
                    io.failed_stop_addr,
                    u32::from(dp_aux::DDC_SEGMENT_I2C_ADDR),
                    "stale session must have failed STOP while 0x30 was the open address"
                );
                assert_eq!(
                    state.raw_aux_sessions[0].as_ref().map(|s| s.sink_epoch),
                    Some(1)
                );

                // Unplug old sink and plug replacement sink that NACKs `0x30` (epoch 1 -> 2).
                io.replacement_plugged = true;
                crate::ga10x_events::test_set_aux_unplug_epoch(gpu_id, 0, 2);

                let mut repl_buf = [0u8; 128];
                assert_eq!(
                    read_dp_edid_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        &mut repl_buf,
                        &mut |_| {}
                    ),
                    Ok(128),
                    "replacement sink that NACKs 0x30 must not be blocked by stale 0x30 session"
                );
                assert!(
                    io.saw_standalone_reset_before_addr_after_swap,
                    "standalone host AUX RESET must happen BEFORE the first replacement AUX address write"
                );
                assert!(!io.saw_0x30_after_swap);
                assert!(state.raw_aux_sessions[0].is_none());
            });
        }

        // 3) Round 12 `#4894170825`: Raw I2C-over-AUX MOT continuation (`ctrl_dp_auxch` path)
        //    preserves same-sink continuations, and across a sink swap resets the stale session
        //    and returns `STATE_IN_USE` WITHOUT admitting the stale continuation read onto the
        //    replacement sink so the caller restarts cleanly.
        {
            struct RawAuxSwapIo {
                base: u32,
                last_ctrl: u32,
                txns_submitted: u32,
                resets_seen: u32,
            }
            impl RegisterIo for RawAuxSwapIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + dp_aux::DP_AUX_STAT {
                        let cmd = self.last_ctrl & dp_aux::DP_AUX_CTRL_CMD_MASK;
                        if (self.last_ctrl & dp_aux::DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                        }
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTWR {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 1);
                        }
                        if cmd == dp_aux::DP_AUX_CTRL_CMD_MOTRD {
                            return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS | 4);
                        }
                        return Ok(dp_aux::DP_AUX_STAT_HPD_STATUS);
                    }
                    Ok(0x4433_2211)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + dp_aux::DP_AUX_CTRL {
                        if (value & dp_aux::DP_AUX_CTRL_RESET) != 0 {
                            self.resets_seen += 1;
                        }
                        if (value & dp_aux::DP_AUX_CTRL_TRANSACTREQ) != 0 {
                            self.last_ctrl = value;
                            self.txns_submitted += 1;
                        }
                    }
                    Ok(())
                }
            }
            let mut io = RawAuxSwapIo {
                base,
                last_ctrl: 0,
                txns_submitted: 0,
                resets_seen: 0,
            };
            let mut rd = [0u8; 4];
            crate::ga10x_events::test_with_aux_unplug_epoch(gpu_id, 0, 1, || {
                // Same-sink MOT write -> MOT read continuation succeeds cleanly.
                assert_eq!(
                    exec_raw_i2c_aux_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        0x50,
                        None,
                        Some(&[0x00]),
                        true,
                        &mut |_| {}
                    ),
                    Ok(1)
                );
                assert!(state.raw_aux_sessions[0].is_some());
                assert_eq!(
                    exec_raw_i2c_aux_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        0x50,
                        Some(&mut rd),
                        None,
                        false,
                        &mut |_| {}
                    ),
                    Ok(4)
                );
                assert!(state.raw_aux_sessions[0].is_none());

                // Cross-sink MOT continuation: open MOT write at epoch 1 -> swap to epoch 2 ->
                // continuation read MUST reset stale session and return STATE_IN_USE without
                // submitting a continuation transaction onto the replacement sink!
                assert_eq!(
                    exec_raw_i2c_aux_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        0x50,
                        None,
                        Some(&[0x00]),
                        true,
                        &mut |_| {}
                    ),
                    Ok(1)
                );
                crate::ga10x_events::test_set_aux_unplug_epoch(gpu_id, 0, 2);
                let txns_before = io.txns_submitted;
                let resets_before = io.resets_seen;
                assert_eq!(
                    exec_raw_i2c_aux_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        0x50,
                        Some(&mut rd),
                        None,
                        false,
                        &mut |_| {}
                    ),
                    Err(NvStatus::STATE_IN_USE),
                    "stale raw AUX continuation across sink swap must return retryable STATE_IN_USE"
                );
                assert!(io.resets_seen > resets_before);
                assert_eq!(
                    io.txns_submitted, txns_before,
                    "stale continuation transaction must NOT be submitted to replacement sink"
                );
                assert!(state.raw_aux_sessions[0].is_none());

                // Caller restarts fresh sequence on replacement sink (epoch 2) -> succeeds!
                assert_eq!(
                    exec_raw_i2c_aux_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        0x50,
                        None,
                        Some(&[0x00]),
                        true,
                        &mut |_| {}
                    ),
                    Ok(1)
                );
                assert_eq!(
                    exec_raw_i2c_aux_with_port_session(
                        &mut io,
                        state,
                        gpu_id,
                        0,
                        0x50,
                        Some(&mut rd),
                        None,
                        false,
                        &mut |_| {}
                    ),
                    Ok(4)
                );
                assert!(state.raw_aux_sessions[0].is_none());
            });
        }

        unsafe {
            Gv100DisplayState::free_boxed(ptr);
        }
    }
}
