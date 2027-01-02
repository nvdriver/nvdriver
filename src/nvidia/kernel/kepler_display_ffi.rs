//! Standalone GK104 EVO display runner FFI for `nvidia_rs_kepler_drm.ko`.
//!
//! Isolated from `modeset_ffi.rs` and `nvidia_rs_modeset.ko` / `nvidia_rs_drm.ko`.
//! Runtime activation is gated on `experimental_kepler=1` (default `false`:
//! `nv_rs_kepler_init_display` returns `-95` / `-EOPNOTSUPP`).

use crate::modeset_ffi::LockGuard;
use crate::rmapi_node::RmapiNodeLockGuard;
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_abi::NvStatus;

// SAFETY: these are the nvidia_rs C helpers; callers pass a live BAR0 lease or plain values.
unsafe extern "C" {
    fn nv_rs_pci_read32(pci: *mut core::ffi::c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_read32_irq(pci: *mut core::ffi::c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut core::ffi::c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_read8(pci: *mut core::ffi::c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write8(pci: *mut core::ffi::c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_os_sleep_us(microseconds: u32);
    fn nv_rs_pci_bar1_wc_map(
        pci: *mut core::ffi::c_void,
        start: u64,
        offset: u64,
        bytes: u64,
    ) -> i32;
    fn nv_rs_pci_bar1_wc_unmap(pci: *mut core::ffi::c_void);
    fn nv_rs_pci_bar1_wc_write_bytes(
        pci: *mut core::ffi::c_void,
        rel_off: u64,
        src: *const u8,
        len: u64,
    ) -> i32;
}

/// Both RM locks, taken API lock first: PDISP, the AUX channel and the CRTC
/// indices are used under it, the `PRAMIN` window also under the node lock.
struct DisplayGuard {
    // Fields drop in order, releasing the inner lock first.
    _node: RmapiNodeLockGuard,
    _api: LockGuard,
}
impl DisplayGuard {
    #[inline(always)]
    unsafe fn acquire() -> Self {
        // SAFETY: both locks are taken in the documented order and released by the guard's drop.
        unsafe {
            let api = LockGuard::acquire();
            Self {
                _node: RmapiNodeLockGuard::acquire(),
                _api: api,
            }
        }
    }
}

static mut KEPLER_BOARD_INFO: nv_rs_core::gpu::display_outputs::BoardDisplayInfo =
    nv_rs_core::gpu::display_outputs::BoardDisplayInfo::empty();
static mut KEPLER_EDID: [u8; 256] = [0; 256];
/// Where detection of an output other than the lit one reads its EDID, so the
/// lit output's stays in [`KEPLER_EDID`].
static mut KEPLER_DETECT_EDID: [u8; 256] = [0; 256];
/// How many times in a row `nv_rs_kepler_display_enable` failed on a monitor that is there.
/// The BAR1 fault words (PFIFO fault unit 4) as last seen, under the display locks.
static mut KEPLER_BAR1_FAULT: Option<[u32; 4]> = None;
/// A copy through BAR1 faulted: copies use the window until the next light-up.
static KEPLER_BAR1_FAULTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// The lit head, or `u32::MAX`: read without a lock by `nv_rs_kepler_display_scanout`.
static KEPLER_SCAN_HEAD: AtomicU32 = AtomicU32::new(u32::MAX);
static ENABLE_FAILS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// A failed enable is retried by having the next detect report the monitor gone once: the
/// DRM core then sees it come back and the console client lights it again. Past this many
/// failures in a row the monitor is left alone until something else changes.
const ENABLE_RETRIES: u32 = 3;
/// Set by a failed enable that is worth retrying; the next detect takes it.
static RETRY_DUE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static KEPLER_DISP_LEASE: core::sync::atomic::AtomicPtr<core::ffi::c_void> =
    core::sync::atomic::AtomicPtr::new(ptr::null_mut());
static KEPLER_DISP_GPU_ID: AtomicU32 = AtomicU32::new(0);
/// The board's VBIOS, kept because every mode switch runs its scripts.
const KEPLER_ROM_BYTES: usize = 0x1_0000;
static mut KEPLER_ROM: [u8; KEPLER_ROM_BYTES] = [0; KEPLER_ROM_BYTES];
static mut KEPLER_ROM_LEN: usize = 0;
static mut KEPLER_ROM_GPU_ID: u32 = 0;
/// Whether the display's part of VRAM is mapped write-combined through BAR1.
static mut KEPLER_WC_MAPPED: bool = false;
/// Whether `nv_rs_kepler_init_display` may map it (module parameter
/// `kepler_bar1_copy`; off to compare with the window alone).
static KEPLER_BAR1_COPY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);
static mut KEPLER_DISPLAY: nv_rs_core::gpu::gk104_disp_run::Display =
    nv_rs_core::gpu::gk104_disp_run::Display::new();
struct KeplerBar0Io {
    lease: *mut core::ffi::c_void,
}
impl nv_rs_core::gpu::registers::RegisterIo for KeplerBar0Io {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut val = 0u32;
        // SAFETY: `self.lease` is the BAR0 lease held while the display is bound; `val` is a live local.
        let rc = unsafe { nv_rs_pci_read32(self.lease, u64::from(offset), &mut val) };
        if rc == 0 {
            Ok(val)
        } else {
            Err(NvStatus(0x0f))
        }
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        // SAFETY: `self.lease` is the BAR0 lease held while the display is bound.
        let rc = unsafe { nv_rs_pci_write32(self.lease, u64::from(offset), value) };
        if rc == 0 {
            Ok(())
        } else {
            Err(NvStatus(0x0f))
        }
    }
}
/// The VGA index and data ports behind BAR0 (nouveau `nvkm_rdport` from NV50,
/// which ignores the head).
const VGA_CR_INDEX: u64 = 0x60_13d4;
const VGA_CR_DATA: u64 = 0x60_13d5;
impl KeplerBar0Io {
    fn select_cr(&mut self, index: u8) -> Result<(), NvStatus> {
        // SAFETY: `self.lease` is the BAR0 lease held while the display is bound.
        match unsafe { nv_rs_pci_write8(self.lease, VGA_CR_INDEX, u32::from(index)) } {
            0 => Ok(()),
            _ => Err(NvStatus(0x0f)),
        }
    }
}
impl nv_rs_core::gpu::gk104_vbios_script::ScriptHost for KeplerBar0Io {
    fn delay_us(&mut self, microseconds: u32) {
        // SAFETY: the helper takes a microsecond count only and does not touch Rust memory.
        unsafe { nv_rs_os_sleep_us(microseconds) }
    }
    fn crtc_read(&mut self, _head: u8, index: u8) -> Result<u8, NvStatus> {
        self.select_cr(index)?;
        let mut value = 0u32;
        // SAFETY: `self.lease` is the BAR0 lease held while the display is bound; `value` is a live local.
        match unsafe { nv_rs_pci_read8(self.lease, VGA_CR_DATA, &mut value) } {
            0 => Ok(value as u8),
            _ => Err(NvStatus(0x0f)),
        }
    }
    fn crtc_write(&mut self, _head: u8, index: u8, value: u8) -> Result<(), NvStatus> {
        self.select_cr(index)?;
        // SAFETY: `self.lease` is the BAR0 lease held while the display is bound.
        match unsafe { nv_rs_pci_write8(self.lease, VGA_CR_DATA, u32::from(value)) } {
            0 => Ok(()),
            _ => Err(NvStatus(0x0f)),
        }
    }
    fn dpcd_read(&mut self, aux_port: u8, addr: u32) -> Result<u8, NvStatus> {
        let mut byte = [0u8; 1];
        // SAFETY: the sleep callback takes a microsecond count only.
        nv_rs_core::gpu::gk104_disp::aux_dpcd_read(self, aux_port, addr, &mut byte, |us| unsafe {
            nv_rs_os_sleep_us(us);
        })?;
        Ok(byte[0])
    }
    fn dpcd_write(&mut self, aux_port: u8, addr: u32, value: u8) -> Result<(), NvStatus> {
        // SAFETY: the sleep callback takes a microsecond count only.
        nv_rs_core::gpu::gk104_disp::aux_dpcd_write(self, aux_port, addr, &[value], |us| unsafe {
            nv_rs_os_sleep_us(us);
        })
        .map(|_| ())
    }
}
/// What the display test did, for the C side to log. Stages count from 1 in
/// `gk104_disp_run::Stage` order.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KeplerModesetTestC {
    pub stage: u32,
    pub status: u32,
    pub channel_method: u32,
    pub channel_data: u32,
    pub channel_code: u32,
    pub sor: u32,
    pub link: u32,
    pub aux_port: u32,
    pub width: u32,
    pub height: u32,
    pub pixel_khz: u32,
    pub lanes: u32,
    pub link_bw: u32,
    pub off_stage: u32,
    pub off_status: u32,
    /// Sampled while the picture was up (`gk104_disp_run::Evidence`).
    pub lane_status: u32,
    pub line_first: u32,
    pub line_second: u32,
    pub core_get: u32,
    pub core_put: u32,
}
// `struct nv_rs_kepler_modeset_result` in `kepler_display.h`.
const _: () = assert!(core::mem::size_of::<KeplerModesetTestC>() == 80);
impl KeplerModesetTestC {
    fn record_route(&mut self, output: nv_rs_core::gpu::gk104_disp_run::Output) {
        let (sor, link, bus) = output.route();
        self.sor = u32::from(sor);
        self.link = u32::from(link);
        self.aux_port = u32::from(bus);
    }
    fn record_lit(&mut self, lit: &nv_rs_core::gpu::gk104_disp_run::Lit) {
        self.record_route(lit.output);
        self.width = u32::from(lit.mode.mode.hactive);
        self.height = u32::from(lit.mode.mode.vactive);
        self.pixel_khz = lit.mode.mode.pixel_clock_khz;
        self.lanes = u32::from(lit.link.lanes);
        self.link_bw = u32::from(lit.link.bw);
    }
    fn record_fault(&mut self, fault: &nv_rs_core::gpu::gk104_disp_run::Fault) {
        self.stage = fault.stage as u32 + 1;
        self.status = fault.status.0;
        if let Some([method, data, code]) = fault.channel {
            self.channel_method = method;
            self.channel_data = data;
            self.channel_code = code;
        }
    }
}
/// The write-combined BAR1 mapping of the display's VRAM, as the core writes to it.
struct KeplerWc {
    lease: *mut core::ffi::c_void,
}
impl nv_rs_core::gpu::gk104_disp_memory::WcWindow for KeplerWc {
    fn write_wc(&mut self, offset: u64, bytes: &[u8]) -> Result<(), NvStatus> {
        // SAFETY: `bytes` is a live slice of exactly `bytes.len()` bytes, and `self.lease` is the held BAR1 lease.
        match unsafe {
            nv_rs_pci_bar1_wc_write_bytes(self.lease, offset, bytes.as_ptr(), bytes.len() as u64)
        } {
            0 => Ok(()),
            _ => Err(NvStatus(0x0f)),
        }
    }
    fn flush_wc(&mut self) -> Result<(), NvStatus> {
        // `nv_rs_pci_bar1_wc_write_bytes` already issues `nv_rs_pci_context_wc_flush()`.
        Ok(())
    }
}
type KeplerMemory = nv_rs_core::gpu::gk104_disp_memory::FastMemory<KeplerBar0Io, KeplerWc>;
/// Shared PRAMIN window recovery state for the single active Kepler lease.
static mut KEPLER_PRAMIN_WINDOW: nv_rs_core::mmu::pramin::Window =
    nv_rs_core::mmu::pramin::Window::new();
static mut KEPLER_PRAMIN_LEASE: *mut core::ffi::c_void = ptr::null_mut();
/// Display memory for the GPU behind `lease`: through BAR1 where that is mapped
/// and free, the window otherwise. Preserves PRAMIN restore state across calls.
///
/// # Safety
/// Caller holds a [`DisplayGuard`].
unsafe fn with_kepler_memory<R>(
    lease: *mut core::ffi::c_void,
    identity_block: Option<u32>,
    use_bar1: bool,
    f: impl FnOnce(&mut KeplerMemory) -> R,
) -> R {
    use nv_rs_core::gpu::gk104_disp_memory::{FastMemory, PraminMemory, WcRegion};
    let (base, len) = nv_rs_core::mmu::vram::KEPLER_DISPLAY_VRAM;
    // SAFETY: the caller holds the display guard, so the mapping flag is not written concurrently.
    let wc = (use_bar1 && unsafe { KEPLER_WC_MAPPED }).then_some(WcRegion {
        base,
        len,
        writer: KeplerWc { lease },
    });
    // SAFETY: the caller holds the display guard, so the PRAMIN statics are not aliased.
    let saved = unsafe {
        if *ptr::addr_of!(KEPLER_PRAMIN_LEASE) != lease {
            *ptr::addr_of_mut!(KEPLER_PRAMIN_LEASE) = lease;
            *ptr::addr_of_mut!(KEPLER_PRAMIN_WINDOW) = nv_rs_core::mmu::pramin::Window::new();
        }
        core::mem::replace(
            &mut *ptr::addr_of_mut!(KEPLER_PRAMIN_WINDOW),
            nv_rs_core::mmu::pramin::Window::new(),
        )
    };
    let mut memory = FastMemory::new(
        PraminMemory::from_window(KeplerBar0Io { lease }, saved),
        wc,
        identity_block,
    );
    let out = f(&mut memory);
    // SAFETY: the caller holds the display guard; the window state is written back under it.
    unsafe {
        *ptr::addr_of_mut!(KEPLER_PRAMIN_WINDOW) = memory.into_window();
    }
    out
}
/// Lights `output` of the GPU behind `lease` with a picture from `paint`, and
/// records the result.
///
/// # Safety
/// Caller holds a [`DisplayGuard`].
unsafe fn kepler_enable(
    display: &mut nv_rs_core::gpu::gk104_disp_run::Display,
    lease: *mut core::ffi::c_void,
    rom: &[u8],
    output: nv_rs_core::gpu::gk104_disp_run::Output,
    report: &mut KeplerModesetTestC,
    paint: impl FnOnce(
        &mut KeplerMemory,
        &nv_rs_core::gpu::gk104_disp_memory::DisplayLayout,
    ) -> Result<(), NvStatus>,
) {
    let mut io = KeplerBar0Io { lease };
    // SAFETY: the caller holds the display guard; KEPLER_EDID is not otherwise borrowed here.
    let edid = unsafe { &mut *ptr::addr_of_mut!(KEPLER_EDID) };
    let target = nv_rs_core::gpu::gk104_disp_run::Target {
        output,
        head: 0,
        vram: nv_rs_core::mmu::vram::KEPLER_DISPLAY_VRAM,
    };
    // SAFETY: the caller holds the display guard, as `with_kepler_memory` requires.
    match unsafe {
        with_kepler_memory(lease, None, true, |memory| {
            display.enable(rom, &mut io, memory, edid, target, paint)
        })
    } {
        Ok(lit) => {
            report.record_lit(lit);
            let seen = nv_rs_core::gpu::gk104_disp_run::evidence(&mut io, lit);
            report.lane_status = seen.lane_status;
            [report.line_first, report.line_second] = seen.lines;
            report.core_get = seen.core_get;
            report.core_put = seen.core_put;
        }
        Err(fault) => report.record_fault(&fault),
    }
}
/// # Safety
/// Caller holds a [`DisplayGuard`].
unsafe fn kepler_disable(
    display: &mut nv_rs_core::gpu::gk104_disp_run::Display,
    lease: *mut core::ffi::c_void,
    rom: &[u8],
) -> Result<(), nv_rs_core::gpu::gk104_disp_run::Fault> {
    let mut io = KeplerBar0Io { lease };
    // SAFETY: the caller holds the display guard, as `with_kepler_memory` requires.
    unsafe {
        with_kepler_memory(lease, None, true, |memory| {
            display.disable(rom, &mut io, memory)
        })
    }
}
/// Shows colour bars on the first connected DisplayPort monitor for `hold_ms`,
/// then turns the output off. Returns 0 once both halves ran (see `out` for
/// their results), `-19` with no usable monitor.
///
/// # Safety
/// Probe only, before anything else can reach the GPU. `lease` must be a valid
/// `nv_rs_pci`, `rom` hold `len` bytes of the board's VBIOS and `out` be
/// writable.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_modeset_test(
    lease: *mut core::ffi::c_void,
    rom: *const u8,
    len: usize,
    vram_mib: u32,
    hold_ms: u32,
    out: *mut KeplerModesetTestC,
) -> i32 {
    use nv_rs_core::gpu::gk104_disp_memory::VramWriter;
    use nv_rs_core::gpu::gk104_disp_run as run;
    let display_mib = nv_rs_core::mmu::vram::KEPLER_DISPLAY_VRAM_END >> 20;
    if lease.is_null() || rom.is_null() || out.is_null() || u64::from(vram_mib) < display_mib {
        return -22;
    }
    // SAFETY: the caller guarantees `rom` points to `len` readable bytes (see the # Safety section).
    let rom = unsafe { slice::from_raw_parts(rom, len) };
    let mut io = KeplerBar0Io { lease };
    let port = {
        // SAFETY: the display guard is taken under the locks for this block.
        let _guard = unsafe { DisplayGuard::acquire() };
        // SAFETY: the board info is only used while the guard above is held.
        let board = unsafe { &mut *ptr::addr_of_mut!(KEPLER_BOARD_INFO) };
        board.reset_empty();
        let ok = nv_rs_core::gpu::display_outputs::read_prom_dcb_board_info_into(board, |off| {
            let mut val = 0u32;
            // SAFETY: `lease` is the probe's BAR0 lease, valid for this call; `val` is a live local.
            let rc = unsafe { nv_rs_pci_read32(lease, off, &mut val) };
            if rc == 0 {
                val
            } else {
                u32::MAX
            }
        });
        ok.then(|| run::connected_dp_port(board, &mut io)).flatten()
    };
    let Some(port) = port else {
        return -19;
    };
    let output = run::Output::Dp(port);
    let mut report = KeplerModesetTestC::default();
    report.record_route(output);
    let mut display = run::Display::new();
    let lit = {
        // SAFETY: the display guard is taken under the locks and held for the whole call.
        let _guard = unsafe { DisplayGuard::acquire() };
        // SAFETY: `lease` and `rom` come from the validated probe arguments, and the guard is held.
        unsafe {
            kepler_enable(
                &mut display,
                lease,
                rom,
                output,
                &mut report,
                |memory, layout| memory.draw_color_bars(layout),
            );
        }
        display.lit().is_some()
    };
    if lit {
        // SAFETY: the helper takes a microsecond count only.
        unsafe { nv_rs_os_sleep_us(hold_ms.min(60_000) * 1000) };
        // SAFETY: the display guard is taken under the locks for the teardown.
        let _guard = unsafe { DisplayGuard::acquire() };
        // SAFETY: the guard is held, and `lease` and `rom` are the ones the lit display was enabled with.
        if let Err(fault) = unsafe { kepler_disable(&mut display, lease, rom) } {
            report.off_stage = fault.stage as u32 + 1;
            report.off_status = fault.status.0;
        }
    }
    // SAFETY: `out` is non-null (checked above) and writable per the # Safety contract.
    unsafe { out.write(report) };
    0
}
/// The stored ROM of `gpu_id`, and the BAR0 lease if that GPU owns the display.
///
/// # Safety
/// Caller holds a [`DisplayGuard`].
unsafe fn kepler_display_of(gpu_id: u32) -> Option<(*mut core::ffi::c_void, &'static [u8])> {
    // SAFETY: the caller holds the display guard, which guards the ROM and lease statics.
    unsafe {
        let len = KEPLER_ROM_LEN;
        let lease = KEPLER_DISP_LEASE.load(Ordering::Acquire);
        if lease.is_null()
            || KEPLER_DISP_GPU_ID.load(Ordering::Acquire) != gpu_id
            || len == 0
            || KEPLER_ROM_GPU_ID != gpu_id
        {
            return None;
        }
        let rom = &*ptr::addr_of!(KEPLER_ROM);
        Some((lease, rom.get(..len)?))
    }
}
/// Keeps a copy of the board's VBIOS for later mode switches. `-16` while a
/// display is lit.
///
/// # Safety
/// `rom` must hold `len` bytes.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_set_rom(
    gpu_id: u32,
    rom: *const u8,
    len: usize,
) -> i32 {
    if rom.is_null() || len == 0 || len > KEPLER_ROM_BYTES {
        return -22;
    }
    // SAFETY: the guard is taken here; `rom` holds `len` bytes per the # Safety contract.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let active = KEPLER_DISP_LEASE.load(Ordering::Acquire);
        if !active.is_null() && KEPLER_DISP_GPU_ID.load(Ordering::Acquire) != gpu_id {
            return -16;
        }
        let display = &*ptr::addr_of!(KEPLER_DISPLAY);
        if display.lit().is_some() || display.teardown_pending() {
            return -16;
        }
        let kept = &mut *ptr::addr_of_mut!(KEPLER_ROM);
        nv_rs_core::le::idx::copy(&mut kept[..len], slice::from_raw_parts(rom, len));
        KEPLER_ROM_LEN = len;
        KEPLER_ROM_GPU_ID = gpu_id;
    }
    0
}
/// What [`nv_rs_kepler_display_detect`] found.
/// Allows or forbids the BAR1 screen copy from the next `nv_rs_kepler_init_display`.
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn nv_rs_kepler_display_set_bar1_copy(enabled: bool) {
    KEPLER_BAR1_COPY.store(enabled, Ordering::Relaxed);
}
#[repr(C)]
pub struct KeplerDisplayMonitorC {
    pub width: u32,
    pub height: u32,
    pub pixel_khz: u32,
    pub edid: [u8; 128],
}
const _: () = assert!(core::mem::size_of::<KeplerDisplayMonitorC>() == 140);
/// The board's output of `kind` (0 DisplayPort with a monitor plugged in, 1 TMDS).
///
/// # Safety
/// Caller holds a [`DisplayGuard`].
unsafe fn kepler_output(
    kind: u32,
    io: &mut KeplerBar0Io,
) -> Option<nv_rs_core::gpu::gk104_disp_run::Output> {
    use nv_rs_core::gpu::gk104_disp_run::{self as run, Output, OutputKind};
    // SAFETY: the caller holds the display guard.
    let board = unsafe { &*ptr::addr_of!(KEPLER_BOARD_INFO) };
    match OutputKind::from_u32(kind)? {
        OutputKind::Dp => run::connected_dp_port(board, io).map(Output::Dp),
        OutputKind::Tmds => run::tmds_port(board).map(Output::Tmds),
    }
}
/// Looks for a monitor on the output of `kind` (0 DisplayPort, 1 DVI) and reads
/// its preferred mode. Returns `-19` if `gpu_id` owns no display or no usable
/// monitor is attached.
///
/// # Safety
/// `out` must be writable.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_detect(
    gpu_id: u32,
    kind: u32,
    out: *mut KeplerDisplayMonitorC,
) -> i32 {
    use nv_rs_core::gpu::gk104_disp_run as run;
    if out.is_null() {
        return -22;
    }
    // SAFETY: `out` is non-null (checked above) and writable per the # Safety contract; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, _)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let mut io = KeplerBar0Io { lease };
        if RETRY_DUE.swap(false, core::sync::atomic::Ordering::Relaxed) {
            // The last enable failed: report the monitor gone this once so it is tried afresh.
            return -19;
        }
        // What lit the display answers for itself: its EDID is the one `kepler_enable`
        // left in `KEPLER_EDID`. Whether the monitor is still there is asked without
        // touching the running link: the HPD bit on DisplayPort (no AUX traffic, no pad
        // change), the EDID over DDC on DVI (a separate I2C bus). Another output is
        // read into a buffer of its own.
        let lit = (&*ptr::addr_of!(KEPLER_DISPLAY))
            .lit()
            .filter(|lit| run::OutputKind::from_u32(kind) == Some(lit.output.kind()));
        let (mode, edid) = if let Some(lit) = lit {
            let attached = match lit.output {
                // HPD up and the link still trained; a monitor that power-cycled faster
                // than the poll leaves HPD up with an untrained link.
                run::Output::Dp(port) => {
                    run::dp_still_attached(&mut io, port.aux_port)
                        && !run::dp_link_lost(&mut io, port.aux_port, lit.link.lanes, |us| {
                            nv_rs_os_sleep_us(us);
                        })
                }
                // The EDID answers, and is the one the display was lit for: another
                // monitor is reported gone once so that it is lit afresh.
                run::Output::Tmds(port) => {
                    let probe = &mut *ptr::addr_of_mut!(KEPLER_DETECT_EDID);
                    let lit_for = &*ptr::addr_of!(KEPLER_EDID);
                    run::ddc_monitor_mode(&mut io, port.i2c_port, probe).is_ok()
                        && nv_rs_core::le::idx::eq(&probe[..128], &lit_for[..128])
                }
            };
            if !attached {
                return -19;
            }
            (lit.mode, &*ptr::addr_of!(KEPLER_EDID))
        } else {
            let Some(output) = kepler_output(kind, &mut io) else {
                return -19;
            };
            let edid = &mut *ptr::addr_of_mut!(KEPLER_DETECT_EDID);
            let mode = match output {
                run::Output::Dp(port) => run::monitor_mode(&mut io, port.aux_port, edid),
                run::Output::Tmds(port) => run::ddc_monitor_mode(&mut io, port.i2c_port, edid),
            };
            let Ok(mode) = mode else {
                return -19;
            };
            (mode, &*edid)
        };
        (*out).width = u32::from(mode.mode.hactive);
        (*out).height = u32::from(mode.mode.vactive);
        (*out).pixel_khz = mode.mode.pixel_clock_khz;
        nv_rs_core::le::idx::copy(&mut (*out).edid, &edid[..128]);
    }
    0
}
/// Lights the monitor on the output of `kind` (0 DisplayPort, 1 DVI) at its
/// preferred mode with a black picture. Returns `-16` if already lit and `-5` if
/// a step failed (see `out`).
///
/// # Safety
/// `out` must be writable.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_enable(
    gpu_id: u32,
    kind: u32,
    out: *mut KeplerModesetTestC,
) -> i32 {
    use nv_rs_core::gpu::gk104_disp_memory::VramWriter;
    if out.is_null() {
        return -22;
    }
    // SAFETY: `out` is non-null (checked above) and writable per the # Safety contract; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, rom)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let display = &mut *ptr::addr_of_mut!(KEPLER_DISPLAY);
        if display.teardown_pending() {
            let _ = kepler_disable(display, lease, rom);
            if display.teardown_pending() {
                return -16;
            }
        }
        if display.lit().is_some() {
            return -16;
        }
        let mut io = KeplerBar0Io { lease };
        let Some(output) = kepler_output(kind, &mut io) else {
            return -19;
        };
        let mut report = KeplerModesetTestC::default();
        report.record_route(output);
        kepler_enable(
            display,
            lease,
            rom,
            output,
            &mut report,
            |memory, layout| memory.clear(layout),
        );
        out.write(report);
        if let Some(lit) = display.lit().filter(|_| !display.teardown_pending()) {
            KEPLER_SCAN_HEAD.store(u32::from(lit.head), Ordering::Release);
            KEPLER_BAR1_FAULTED.store(false, Ordering::Relaxed);
            *ptr::addr_of_mut!(KEPLER_BAR1_FAULT) = None;
            ENABLE_FAILS.store(0, core::sync::atomic::Ordering::Relaxed);
            RETRY_DUE.store(false, core::sync::atomic::Ordering::Relaxed);
            0
        } else {
            let failed = ENABLE_FAILS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
            RETRY_DUE.store(
                failed <= ENABLE_RETRIES,
                core::sync::atomic::Ordering::Relaxed,
            );
            -5
        }
    }
}
/// Copies a rectangle of `source`, a whole XRGB8888 picture of the mode's size
/// with rows `pitch` bytes apart, to the screen. Returns `-19` while dark.
///
/// # Safety
/// `source` must hold `len` bytes.
///
/// Returns `1` if the rectangle went through BAR1 (fast), `0` if through the
/// `PRAMIN` window (while compute holds BAR1), `-19` while dark.
#[unsafe(no_mangle)]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nv_rs_kepler_display_blit(
    gpu_id: u32,
    source: *const u8,
    len: usize,
    pitch: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> i32 {
    use nv_rs_core::gpu::gk104_disp_memory::{Rect, VramWriter};
    if source.is_null() {
        return -22;
    }
    // SAFETY: `source` holds `len` bytes per the # Safety contract; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, _)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let Some(lit) = (&*ptr::addr_of!(KEPLER_DISPLAY)).lit() else {
            return -19;
        };
        let source = slice::from_raw_parts(source, len);
        let rect = Rect {
            x,
            y,
            width,
            height,
        };
        // While compute holds BAR1 with the display range mapped one to one the copy
        // still goes through BAR1; asked per copy, under the locks.
        // Phase B wires `kepler_bar1_identity_block(gpu_id)` once GK104 compute lands.
        let identity = None;
        let use_bar1 = !KEPLER_BAR1_FAULTED.load(Ordering::Relaxed);
        let Some(layout) = lit.back_layout() else {
            return -19;
        };
        let seen = &mut *ptr::addr_of_mut!(KEPLER_BAR1_FAULT);
        let (rc, retry_window) = with_kepler_memory(lease, identity, use_bar1, |memory| {
            if use_bar1 && seen.is_none() {
                *seen = memory.bar1_fault();
            }
            if memory.blit(&layout, source, pitch as usize, rect).is_err() {
                return (-5, false);
            }
            if memory.wc_bytes() == 0 {
                return (0, false);
            }
            // A write through BAR1 that faults is dropped without a sign: ask the MMU whether
            // there was a new fault, and if so draw the rectangle again through the window and
            // stop using BAR1 until the next light-up.
            match (*seen, memory.bar1_fault()) {
                (Some(before), Some(now)) if before != now => {
                    *seen = Some(now);
                    KEPLER_BAR1_FAULTED.store(true, Ordering::Relaxed);
                    (2, true)
                }
                _ => (1, false),
            }
        });
        if retry_window {
            with_kepler_memory(lease, identity, false, |window| {
                match window.blit(&layout, source, pitch as usize, rect) {
                    Ok(()) => 2,
                    Err(_) => -5,
                }
            })
        } else {
            rc
        }
    }
}
/// Experiment (step 0 of `plan/12-kepler_vblank_flip.md`): flips the lit head between two buffers by
/// core-channel offset changes aimed at scanline `target_line`, `kicks` times, and writes the twenty
/// result words (see `FlipProbe::words`) to `out`. Paints both buffers, so the screen is left black.
/// Returns `-19` while dark, `-5` if a step failed.
///
/// # Safety
/// `out` must be writable for forty words.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_flip_probe(
    gpu_id: u32,
    target_line: u32,
    kicks: u32,
    gap_frames: u32,
    crc: u32,
    deadline: u32,
    out: *mut u32,
) -> i32 {
    if out.is_null() {
        return -22;
    }
    // SAFETY: `out` is writable for forty words per the # Safety contract; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, _)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let display = &mut *ptr::addr_of_mut!(KEPLER_DISPLAY);
        let mut io = KeplerBar0Io { lease };
        with_kepler_memory(lease, None, true, |memory| {
            let _ = (
                display,
                &mut io,
                memory,
                target_line,
                kicks,
                gap_frames,
                crc,
                deadline,
            );
        });
        -95
    }
}
/// Where the beam of the lit head is, for the vblank timestamps: writes six words to `out`: scanline
/// (`0x616340`), pixel (`0x616344`), then the armed mode's total lines, blank start line, blank end
/// line and total pixels (`0x640414..0x640420`), as nouveau reads them. Takes no lock and reads only
/// BAR0, so it may run in atomic context (the DRM vblank hooks do); the lease stays valid while the
/// display module is bound because `nvidia_rs` withdraws that module before it drops the lease.
/// Returns `-19` while dark.
///
/// # Safety
/// `out` must be writable for six words.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_scanout(gpu_id: u32, out: *mut u32) -> i32 {
    let head = KEPLER_SCAN_HEAD.load(Ordering::Acquire);
    if out.is_null() {
        return -22;
    }
    if head == u32::MAX {
        return -19;
    }
    // SAFETY: `out` is writable for six words per the # Safety contract; the lease is checked non-null above.
    unsafe {
        let lease = KEPLER_DISP_LEASE.load(Ordering::Acquire);
        if lease.is_null() || KEPLER_DISP_GPU_ID.load(Ordering::Acquire) != gpu_id {
            return -19;
        }
        let read = |offset: u32| {
            let mut value = u32::MAX;
            let rc = nv_rs_pci_read32_irq(lease, u64::from(offset), &mut value);
            (rc == 0 && value != u32::MAX).then_some(value)
        };
        let (beam, armed) = (head * 0x800, head * 0x300);
        let (Some(vline), Some(hline), Some(total), Some(blanke), Some(blanks)) = (
            read(0x61_6340 + beam),
            read(0x61_6344 + beam),
            read(0x64_0414 + armed),
            read(0x64_041c + armed),
            read(0x64_0420 + armed),
        ) else {
            return -5;
        };
        let words = [
            vline & 0xffff,
            hline & 0xffff,
            total >> 16,
            blanks >> 16,
            blanke >> 16,
            total & 0xffff,
        ];
        for (i, word) in words.into_iter().enumerate() {
            out.add(i).write(word);
        }
    }
    0
}
/// How many framebuffers the lit screen has: 2 when pictures are drawn into a hidden one and flipped
/// in at vblank, else 1. `-19` while dark.
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn nv_rs_kepler_display_buffers(gpu_id: u32) -> i32 {
    // SAFETY: the guard is taken here; the display statics are read only while it is held.
    unsafe {
        let _guard = DisplayGuard::acquire();
        if kepler_display_of(gpu_id).is_none() {
            return -19;
        }
        (&*ptr::addr_of!(KEPLER_DISPLAY))
            .lit()
            .map_or(-19, |lit| lit.buffers() as i32)
    }
}
/// Starts a picture: `damage` (x, y, width, height) changed. Writes the rectangle to copy into the
/// hidden buffer (the damage since it was last drawn) to `out` as four words. `-19` while dark,
/// `-11` (`-EAGAIN`) while the previous flip is still latching, `-5` if polling it failed.
///
/// # Safety
/// `out` must be writable for four words.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_frame_begin(
    gpu_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    out: *mut u32,
) -> i32 {
    use nv_rs_core::gpu::gk104_disp_memory::Rect;
    if out.is_null() {
        return -22;
    }
    // SAFETY: `out` is writable for four words per the # Safety contract; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, _)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let mut io = KeplerBar0Io { lease };
        let display = &mut *ptr::addr_of_mut!(KEPLER_DISPLAY);
        if display.lit().is_some_and(|lit| lit.front_uncertain()) {
            match display.reconcile_front(&mut io) {
                None => return -19,
                Some(Ok(())) => {}
                Some(Err(_)) => return -5,
            }
        }
        // A flip from the last picture may still be latching: poll it before admitting another.
        match display.poll_flip_latch(&mut io) {
            None => return -19,
            Some(Err(_)) => return -5,
            Some(Ok(false)) => return -11,
            Some(Ok(true)) => {}
        }
        let damage = Rect {
            x,
            y,
            width,
            height,
        };
        let Some(copy) = display.begin_frame(damage) else {
            return -19;
        };
        for (i, word) in [copy.x, copy.y, copy.width, copy.height]
            .into_iter()
            .enumerate()
        {
            out.add(i).write(word);
        }
    }
    0
}
/// Finishes a picture: switches the screen to the hidden buffer just drawn (latched at vblank).
/// Does nothing with one buffer. `-19` while dark, `-5` if the flip failed (nothing changed; the
/// picture is drawn again next time).
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn nv_rs_kepler_display_frame_end(gpu_id: u32) -> i32 {
    // SAFETY: the guard is taken here; the lit display's statics are used only while it is held.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, _)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let mut io = KeplerBar0Io { lease };
        match with_kepler_memory(lease, None, false, |memory| {
            (&mut *ptr::addr_of_mut!(KEPLER_DISPLAY)).end_frame(&mut io, memory)
        }) {
            None => -19,
            Some(Ok(())) => 0,
            Some(Err(_)) => -5,
        }
    }
}
/// Head CRC capture for tests of what the screen really scanned out (`plan/12-kepler_vblank_flip.md`):
/// `start` 1 begins writing one CRC per frame (up to 255); 0 stops and writes eighteen words to `out`:
/// entries, distinct values, the four most common as (value, count), the first eight in order.
/// `-19` while dark, `-5` if a step failed.
///
/// # Safety
/// `out` must be writable for eighteen words when `start` is 0.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_crc(gpu_id: u32, start: u32, out: *mut u32) -> i32 {
    // SAFETY: `out` is writable for eighteen words when `start` is 0; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let Some((lease, _)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        let display = &mut *ptr::addr_of_mut!(KEPLER_DISPLAY);
        let mut io = KeplerBar0Io { lease };
        with_kepler_memory(lease, None, false, |memory| {
            let _ = (display, &mut io, memory, start);
        });
        if out.is_null() && start == 0 {
            return -22;
        }
        -95
    }
}
/// Turns the output off; does nothing while dark. Returns `-5` if a step
/// failed (the engine is quiesced either way; see `out`).
///
/// # Safety
/// `out` must be writable.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_display_disable(
    gpu_id: u32,
    out: *mut KeplerModesetTestC,
) -> i32 {
    if out.is_null() {
        return -22;
    }
    // SAFETY: `out` is non-null (checked above) and writable per the # Safety contract; the guard is taken here.
    unsafe {
        let _guard = DisplayGuard::acquire();
        KEPLER_SCAN_HEAD.store(u32::MAX, Ordering::Release);
        let Some((lease, rom)) = kepler_display_of(gpu_id) else {
            return -19;
        };
        match kepler_disable(&mut *ptr::addr_of_mut!(KEPLER_DISPLAY), lease, rom) {
            Ok(()) => 0,
            Err(fault) => {
                (*out).off_stage = fault.stage as u32 + 1;
                (*out).off_status = fault.status.0;
                -5
            }
        }
    }
}
/// Initializes live Kepler GK104 EVO display discovery (VBIOS PROM DCB 4.0 connectors +
/// live DP AUX HPD & EDID read) and populates `DISP_ENGINE`.
///
/// Returns `-16` (`-EBUSY`) if a Kepler display lease is already active (even for
/// the same `gpu_id`; call `nv_rs_kepler_fini_display` first).
///
/// # Safety
/// `lease` must remain valid until `nv_rs_kepler_fini_display(gpu_id)` returns
/// a value other than `-16` (i.e. has actually released the lease).
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_init_display(
    gpu_id: u32,
    lease: *mut core::ffi::c_void,
    out_conns: *mut u32,
    out_connected_mask: *mut u32,
    out_edid_len: *mut u32,
) -> i32 {
    if lease.is_null() {
        return -22;
    }
    if !crate::experimental_kepler_enabled() {
        return -95;
    }
    // SAFETY: the API lock is taken here; the display statics are written only while it is held.
    unsafe {
        let _guard = LockGuard::acquire();
        let existing = KEPLER_DISP_LEASE.load(Ordering::Acquire);
        if !existing.is_null() {
            return -16; // -EBUSY: single Kepler display instance already active
        }
        KEPLER_DISP_GPU_ID.store(gpu_id, Ordering::Release);
        KEPLER_DISP_LEASE.store(lease, Ordering::Release);
        // The display's part of VRAM through BAR1, write-combined; without it the
        // window serves.
        let (base, len) = nv_rs_core::mmu::vram::KEPLER_DISPLAY_VRAM;
        let wc_mapped = KEPLER_BAR1_COPY.load(Ordering::Relaxed)
            && nv_rs_pci_bar1_wc_map(lease, 0, base, len) == 0;
        KEPLER_WC_MAPPED = wc_mapped;
        let board = &mut *ptr::addr_of_mut!(KEPLER_BOARD_INFO);
        board.reset_empty();
        let ok = nv_rs_core::gpu::display_outputs::read_prom_dcb_board_info_into(board, |off| {
            let mut val = 0u32;
            let rc = nv_rs_pci_read32(lease, off, &mut val);
            if rc == 0 {
                val
            } else {
                u32::MAX
            }
        });
        if !ok {
            if wc_mapped {
                nv_rs_pci_bar1_wc_unmap(lease);
                KEPLER_WC_MAPPED = false;
            }
            KEPLER_DISP_LEASE.store(ptr::null_mut(), Ordering::Release);
            KEPLER_DISP_GPU_ID.store(0, Ordering::Release);
            return -19;
        }
        let edid = &mut *ptr::addr_of_mut!(KEPLER_EDID);
        let mut io = KeplerBar0Io { lease };
        let mut conns = 0u32;
        let mut conn_mask = 0u32;
        let mut edid_len = 0u32;
        for kind in [0u32, 1u32] {
            if let Some(output) = kepler_output(kind, &mut io) {
                conns += 1;
                let plugged = match output {
                    nv_rs_core::gpu::gk104_disp_run::Output::Dp(port) => {
                        let _ = nv_rs_core::gpu::gk104_disp::aux_powerup(&mut io, port.aux_port);
                        let ok =
                            nv_rs_core::gpu::gk104_disp::aux_hpd_plugged(&mut io, port.aux_port)
                                .unwrap_or(false);
                        if ok && edid_len == 0 {
                            if let Ok(n) = nv_rs_core::gpu::gk104_disp::aux_read_edid(
                                &mut io,
                                port.aux_port,
                                edid,
                                |us| nv_rs_os_sleep_us(us),
                            ) {
                                edid_len = n as u32;
                            }
                        }
                        ok
                    }
                    nv_rs_core::gpu::gk104_disp_run::Output::Tmds(port) => {
                        let probe = &mut *ptr::addr_of_mut!(KEPLER_DETECT_EDID);
                        let ok = nv_rs_core::gpu::gk104_disp_run::ddc_monitor_mode(
                            &mut io,
                            port.i2c_port,
                            probe,
                        )
                        .is_ok();
                        if ok && edid_len == 0 {
                            nv_rs_core::le::idx::copy(&mut edid[..128], &probe[..128]);
                            edid_len = 128;
                        }
                        ok
                    }
                };
                if plugged {
                    conn_mask |= 1 << kind;
                }
            }
        }
        if !out_conns.is_null() {
            out_conns.write(conns);
        }
        if !out_connected_mask.is_null() {
            out_connected_mask.write(conn_mask);
        }
        if !out_edid_len.is_null() {
            out_edid_len.write(edid_len);
        }
        0
    }
}
/// Quiesces the display engine and drops the BAR0 lease during PCI remove.
///
/// Returns the `EVO_QUIESCED_*` bits, `-19` if `gpu_id` owns no display, `-16`
/// (`-EBUSY`) if teardown is still pending (the lease, ROM, and BAR1 WC mapping
/// remain retained and must stay valid until a retry returns a value other than
/// `-16`), or `-5` if `quiesce_evo` failed after releasing the lease.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_fini_display(gpu_id: u32) -> i32 {
    // SAFETY: the guard is taken here; the display statics are torn down only while it is held.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let lease = KEPLER_DISP_LEASE.load(Ordering::Acquire);
        if lease.is_null() || KEPLER_DISP_GPU_ID.load(Ordering::Acquire) != gpu_id {
            return -19;
        }
        KEPLER_SCAN_HEAD.store(u32::MAX, Ordering::Release);
        let display = &mut *ptr::addr_of_mut!(KEPLER_DISPLAY);
        if let Some((lease, rom)) = kepler_display_of(gpu_id) {
            // Retain recovery inputs if turn-off fails before teardown completes.
            let _ = kepler_disable(display, lease, rom);
        }
        if display.teardown_pending() {
            return -16;
        }
        KEPLER_ROM_LEN = 0;
        if KEPLER_WC_MAPPED {
            nv_rs_pci_bar1_wc_unmap(lease);
            KEPLER_WC_MAPPED = false;
        }
        let mut io = KeplerBar0Io { lease };
        let result = nv_rs_core::gpu::gk104_disp::quiesce_evo(&mut io);
        *ptr::addr_of_mut!(KEPLER_PRAMIN_WINDOW) = nv_rs_core::mmu::pramin::Window::new();
        *ptr::addr_of_mut!(KEPLER_PRAMIN_LEASE) = ptr::null_mut();
        KEPLER_DISP_LEASE.store(ptr::null_mut(), Ordering::Release);
        KEPLER_DISP_GPU_ID.store(0, Ordering::Release);
        match result {
            Ok(found) => found as i32,
            Err(_) => -5,
        }
    }
}
/// Last-resort cleanup when bounded `nv_rs_kepler_fini_display` retries still return `-16`
/// during PCI removal: unmaps BAR1 WC and resets all display statics without issuing further
/// hardware register accesses so the lease is never left dangling.
///
/// Returns `0` on release, or `-19` if `gpu_id` does not own the active display.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_kepler_abandon_display(gpu_id: u32) -> i32 {
    // SAFETY: the guard is taken here; all display statics are cleared before the lease drops.
    unsafe {
        let _guard = DisplayGuard::acquire();
        let lease = KEPLER_DISP_LEASE.load(Ordering::Acquire);
        if lease.is_null() || KEPLER_DISP_GPU_ID.load(Ordering::Acquire) != gpu_id {
            return -19;
        }
        KEPLER_SCAN_HEAD.store(u32::MAX, Ordering::Release);
        if KEPLER_WC_MAPPED {
            nv_rs_pci_bar1_wc_unmap(lease);
            KEPLER_WC_MAPPED = false;
        }
        *ptr::addr_of_mut!(KEPLER_DISPLAY) = nv_rs_core::gpu::gk104_disp_run::Display::new();
        KEPLER_ROM_LEN = 0;
        KEPLER_ROM_GPU_ID = 0;
        *ptr::addr_of_mut!(KEPLER_PRAMIN_WINDOW) = nv_rs_core::mmu::pramin::Window::new();
        *ptr::addr_of_mut!(KEPLER_PRAMIN_LEASE) = ptr::null_mut();
        KEPLER_DISP_LEASE.store(ptr::null_mut(), Ordering::Release);
        KEPLER_DISP_GPU_ID.store(0, Ordering::Release);
        0
    }
}
