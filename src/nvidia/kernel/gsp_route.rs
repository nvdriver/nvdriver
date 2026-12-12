//! Per-GPU routing of RM escapes for GA10x GPUs run by GSP-RM (`ga10x.rs`), as NVIDIA's split RM does it.
//!
//! Every escape goes to nvdriver's own server (`Node`) first. Devices (0x80) and subdevices (0x2080) made on a GA10x
//! GPU are mirrored into its GSP-RM with the same client / object handles (the client itself is created there on
//! first use per GPU, as NVIDIA's kernel side does for its `RS_FLAGS_ALLOC_RPC_TO_PHYS_RM` classes), and so are the
//! objects that only GSP-RM can run (channel groups, context shares, channels, compute and copy objects, events, the
//! debugger, BinaryApi): those get their kernel-side parts from `ga10x_objects.rs`. Controls aimed at a mirrored
//! object go to GSP-RM after the checks NVIDIA's kernel side makes before it routes one (`rmControlValidateClient
//! PrivilegeAccess`, `serverControl_ValidateCookie`: INTERNAL controls refused, PRIVILEGED ones for root only,
//! controls marked neither NON_PRIVILEGED nor PRIVILEGED kernel-only; the parameter size; the caller owns the
//! client); the controls that are the kernel side's own are answered here; when GSP-RM refuses one, nvdriver's own
//! answer is used. Frees and file closes are mirrored. All entry points run under the RM API node's lock.
use crate::ga10x::{self, Ga10xGpu, is_ga10x_ambiguous_staged};
use crate::ga10x_objects as objs;
use crate::rmapi_node::Node;
use nv_rs_core::gpu::cpu_rm_info;
use nv_rs_core::gpu::ga10x_gsp as fw;
use nv_rs_core::rmapi::channel::Engine;
use nv_rs_core::rmapi::mem_mapper::{
    classify_mm_map_result, pump_mapper_slots, MemMapperNode, MemMapperQueue,
};
use nv_rs_core::rmapi::memory::{Backing, OsMemory};
use nv_rs_core::rmapi::pid_info as pi;
use nv_rs_core::rmapi::rusd;

unsafe extern "C" {
    fn nv_rs_ga10x_note(
        pci: *mut core::ffi::c_void,
        what: *const u8,
        a: u64,
        b: u64,
        c: u64,
        d: u64,
    );
    fn nv_rs_ga10x_route_trace() -> bool;
    fn nv_rs_os_capable_admin() -> bool;
    fn nv_rs_os_capable_nice() -> bool;
    fn nv_rs_rmapi_os_page_dma(gpu_id: u32, token: u64, page_index: u64, dma: *mut u64) -> u32;
    fn nv_rs_rmapi_os_kernel_address(token: u64) -> u64;
    fn nv_rs_rusd_schedule(ms: u32);
    fn nv_rs_rmapi_os_page_dma_batch(
        gpu_id: u32,
        token: u64,
        start_page: u64,
        count: u64,
        dmas_out: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_file_post(owner: u64);
    #[cfg(not(test))]
    fn nv_rs_hwmon_update_sample(
        gpu_id: u32,
        sample: *const nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
    );
    #[cfg(not(test))]
    fn nv_rs_unlock_nvenc_sessions() -> bool;
    #[cfg(not(test))]
    fn nv_rs_disable_cuda_p2() -> bool;
}

#[inline]
pub(crate) fn unlock_nvenc_sessions() -> bool {
    #[cfg(not(test))]
    unsafe {
        nv_rs_unlock_nvenc_sessions()
    }
    #[cfg(test)]
    {
        true
    }
}

#[inline]
fn disable_cuda_p2() -> bool {
    #[cfg(not(test))]
    unsafe {
        nv_rs_disable_cuda_p2()
    }
    #[cfg(test)]
    {
        false
    }
}

const CLASS_ROOT: u32 = 0;
const ST_BUSY_RETRY: u32 = 0x03;
const ST_INSUFFICIENT_PERMISSIONS: u32 = 0x1b;
const ST_INVALID_ARGUMENT: u32 = 0x1f;
const ST_INVALID_OBJECT_HANDLE: u32 = nv_rs_core::rmapi::status::INVALID_OBJECT_HANDLE.0;
const ST_INVALID_STATE: u32 = 0x40;
const ST_NOT_SUPPORTED: u32 = 0x56;
const ST_INVALID_PARAM_STRUCT: u32 = 0x3a;
const ST_NO_MEMORY: u32 = 0x51;
const ST_TIMEOUT: u32 = 0x65;

/// Confirmed GA10x PTE retirements performed during the current escape's `pre` hook (`0x58`
/// explicit unmap), consumed by `LiveEnginePool`'s unmap callbacks and cleared on every escape
/// entry/exit (`pre`, `post`, `post_forwarded_free`) so no confirmation can ever leak across
/// escapes.
const PRE_UNMAPPED_DMA_CAP: usize = 8;
static mut PRE_UNMAPPED_DMA: [(u32, u64, u64, u64, u64); PRE_UNMAPPED_DMA_CAP] =
    [(0, 0, 0, 0, 0); PRE_UNMAPPED_DMA_CAP];
static mut PRE_UNMAPPED_DMA_LEN: usize = 0;

pub(crate) fn clear_pre_unmapped_dma() {
    unsafe {
        PRE_UNMAPPED_DMA_LEN = 0;
    }
}

fn record_pre_unmapped_dma(gpu: u32, root: u64, space_id: u64, va: u64, size: u64) {
    if root == 0 {
        return;
    }
    unsafe {
        let len = PRE_UNMAPPED_DMA_LEN;
        if len < PRE_UNMAPPED_DMA_CAP {
            PRE_UNMAPPED_DMA[len] = (gpu, root, space_id, va, size);
            PRE_UNMAPPED_DMA_LEN = len + 1;
        }
    }
}

pub(crate) fn take_pre_unmapped_dma(
    gpu: u32,
    root: u64,
    space_id: u64,
    va: u64,
    size: u64,
) -> bool {
    if root == 0 {
        return false;
    }
    unsafe {
        let len = PRE_UNMAPPED_DMA_LEN;
        for i in 0..len {
            let (rgpu, rroot, rsid, rva, rsize) = PRE_UNMAPPED_DMA[i];
            if rgpu == gpu && rroot == root && rsid == space_id && rva == va && rsize == size {
                PRE_UNMAPPED_DMA[i] = PRE_UNMAPPED_DMA[len - 1];
                PRE_UNMAPPED_DMA_LEN = len - 1;
                return true;
            }
        }
        false
    }
}

const RMCTRL_PRIVILEGED: u32 = 0x4;
const RMCTRL_NON_PRIVILEGED: u32 = 0x8;
const RMCTRL_INTERNAL: u32 = 0x80;

/// Synthetic owner token used by kernel-mode RMAPI callers (`nvidia_rs_modeset.ko`).
pub(crate) use nv_rs_core::rmapi::server::KERNEL_MODESET_OWNER;

/// Multi-generation GSP-RM channel (GPFIFO) classes (Turing through Blackwell).
#[inline]
fn is_gsp_channel_class(class: u32) -> bool {
    matches!(class, 0xc46f | 0xc56f | 0xc86f | 0xc96f | 0xca6f)
}

/// Multi-generation GSP-RM GR compute / 3D / 2D / I2M classes (Turing through Blackwell).
#[inline]
fn is_gsp_gr_class(class: u32) -> bool {
    matches!(
        class,
        0x902d
            | 0xa140
            | 0xcd40
            | 0xc5c0
            | 0xc6c0
            | 0xc7c0
            | 0xc9c0
            | 0xcbc0
            | 0xcdc0
            | 0xcec0
            | 0xc597
            | 0xc697
            | 0xc797
            | 0xc997
            | 0xcb97
            | 0xcd97
            | 0xce97
    )
}

/// Multi-generation GSP-RM copy engine classes (Turing through Blackwell).
#[inline]
fn is_gsp_copy_class(class: u32) -> bool {
    matches!(class, 0xc5b5 | 0xc6b5 | 0xc7b5 | 0xc8b5 | 0xc9b5 | 0xcab5)
}

/// Desktop 2D / inline-to-memory / DispSw graphics channel subchannel classes.
#[inline]
fn is_gsp_2d_i2m_class(class: u32) -> bool {
    matches!(class, 0x902d | 0x9072 | 0xa040 | 0xa140)
}

/// Display RM classes (DispCommon `0x0073`, NvDisplay `*70`, DispSfUser `*71`,
/// DispCapabilities `*73`, Core/Window/WindowImm/CursorImm channels, DispSw, AnyChannel).
#[inline]
fn is_gsp_display_class(class: u32) -> bool {
    nv_rs_core::gpu::display::DisplayProfile::is_display_rm_class(class)
}

/// ZBC clear table (`0x9096`) lives in GSP-RM; `0x00da` (SemaphoreSurface), `0x00e0`
/// (MemoryExport), and `0x00fe` (MemoryMapper) are host-side in 580.178.04 open-RM.
#[inline]
fn is_gsp_sync_export_class(class: u32) -> bool {
    class == 0x9096
}

#[inline]
fn is_gsp_media_class(class: u32) -> bool {
    fw::is_gsp_media_class(class)
}

pub(crate) fn trace(what: &'static [u8], a: u32, b: u32, c: u32, d: u32) {
    unsafe {
        if nv_rs_ga10x_route_trace() {
            nv_rs_ga10x_note(
                core::ptr::null_mut(),
                what.as_ptr(),
                u64::from(a),
                u64::from(b),
                u64::from(c),
                u64::from(d),
            );
        }
    }
}

fn err(r: Result<u32, i32>) -> u32 {
    match r {
        Ok(st) => st,
        Err(e) => 0x8000_0000 | e as u32,
    }
}

/// An escape's status for a transport failure.
fn status(r: Result<u32, i32>) -> u32 {
    match r {
        Ok(st) => st,
        Err(_) => ST_INVALID_STATE,
    }
}

#[derive(Clone, Copy)]
struct Mirror {
    used: bool,
    /// Transient mark used by `drop_subtree_with` to release `g.objs` in strict
    /// `chan -> share -> tsg -> vas` order without heap allocation.
    dying: bool,
    /// Set on a `CLASS_ROOT` mirror when GSP-RM teardown (`rm_free`) on `gpu` was not
    /// confirmed (`!= Ok(0)`), so `Node` keeps that client's DMA mappings pinned without any
    /// fixed-capacity overflow until retry succeeds or the GPU is cleanly removed.
    unconfirmed: bool,
    /// Set on an unconfirmed `CLASS_ROOT` mirror when `forget_gpu` runs while `gpu` is still
    /// DMA-quarantined (e.g. PM suspend or remove without confirmed GSP-RM stop). Keeps the
    /// mirror alive across `forget_gpu` without needing `Node` access so later reclamation
    /// promotes the client to permanent quarantine instead of freeing active DMA pages.
    quarantined: bool,
    gpu: u32,
    owner: u64,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    /// Cached `NV2080_ENGINE_TYPE` for channel descendants (`0x906f_0101`), 0 = unknown/SW.
    engine_id: u32,
    /// Allocation parameters discriminant `(w0 << 32) | w1` for channel descendants whose
    /// `engine_id` depends on creation params (e.g. CE/NVDEC/NVENC instance).
    descendant_alloc_key: u64,
    /// Per-Device `NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL` (`0x0080_1909`) refcount.
    cuda_limit_refcnt: u32,
    /// True once an ambiguous/timed-out `0x0080_1909` RPC left GSP-RM's refcount unknown;
    /// disables local short-circuiting so subsequent calls forward directly to GSP-RM.
    cuda_limit_desynced: bool,
    /// Set on a `CLASS_ROOT` mirror once GSP-RM confirmed `FREE` (`Ok(0)`) in the async retry
    /// worker, while bounded VAS TLB retirement is still pending (`unretired_vas`), so later
    /// ticks advance hardware retirement without sending a duplicate `FREE` RPC or releasing
    /// host DMA backing prematurely.
    free_confirmed: bool,
    /// Per-`CLASS_ROOT` earliest retry timestamp (`now_ns`) after a definite non-timeout RM
    /// failure, so another retained root on the same responsive GPU is not starved behind it.
    retry_after_ns: u64,
    /// Intrusive hash-chain next slot (`0` = end, else `slot_index + 1`) for `class != CLASS_ROOT`.
    next: u16,
}

impl Mirror {
    /// A device (`0x80`).
    fn is_device(&self) -> bool {
        self.class == 0x80
    }
    /// A device of `gpu`.
    fn is_device_of(&self, gpu: u32) -> bool {
        self.used && self.gpu == gpu && self.is_device()
    }
}

const EMPTY: Mirror = Mirror {
    used: false,
    dying: false,
    unconfirmed: false,
    quarantined: false,
    gpu: 0,
    owner: 0,
    client: 0,
    parent: 0,
    object: 0,
    class: 0,
    engine_id: 0,
    descendant_alloc_key: 0,
    cuda_limit_refcnt: 0,
    cuda_limit_desynced: false,
    free_confirmed: false,
    retry_after_ns: 0,
    next: 0,
};

#[derive(Clone, Copy)]
struct DescendantEngineEntry {
    used: bool,
    gpu: u32,
    class: u32,
    parent_engine: u32,
    engine_id: u32,
    alloc_key: u64,
}

const EMPTY_DESCENDANT_ENGINE: DescendantEngineEntry = DescendantEngineEntry {
    used: false,
    gpu: 0,
    class: 0,
    parent_engine: 0,
    engine_id: 0,
    alloc_key: 0,
};
const DESCENDANT_ENGINE_CAP: usize = 64;
static mut DESCENDANT_ENGINE_CACHE: [DescendantEngineEntry; DESCENDANT_ENGINE_CAP] =
    [EMPTY_DESCENDANT_ENGINE; DESCENDANT_ENGINE_CAP];
static mut DESCENDANT_ENGINE_NEXT: usize = 0;

#[inline]
fn descendant_alloc_key(class: u32, params: &[u8]) -> u64 {
    if class == 0x9072 || is_gsp_gr_class(class) || class == 0xa040 {
        return 0;
    }
    let w0 = if params.len() >= 4 { rd(params, 0) } else { 0 };
    let w1 = if params.len() >= 8 { rd(params, 4) } else { 0 };
    (u64::from(w0) << 32) | u64::from(w1)
}

fn descendant_engine_cache_get(gpu: u32, class: u32, parent_engine: u32, alloc_key: u64) -> u32 {
    let entries = unsafe { &*core::ptr::addr_of!(DESCENDANT_ENGINE_CACHE) };
    for e in entries {
        if e.used
            && e.gpu == gpu
            && e.class == class
            && e.parent_engine == parent_engine
            && e.alloc_key == alloc_key
        {
            return e.engine_id;
        }
    }
    0
}

fn descendant_engine_cache_put(
    gpu: u32,
    class: u32,
    parent_engine: u32,
    alloc_key: u64,
    engine_id: u32,
) {
    if engine_id == 0 || class == 0x9072 {
        return;
    }
    let entries = unsafe { &mut *core::ptr::addr_of_mut!(DESCENDANT_ENGINE_CACHE) };
    let mut free_idx = None;
    for (i, e) in entries.iter_mut().enumerate() {
        if e.used
            && e.gpu == gpu
            && e.class == class
            && e.parent_engine == parent_engine
            && e.alloc_key == alloc_key
        {
            e.engine_id = engine_id;
            return;
        }
        if !e.used && free_idx.is_none() {
            free_idx = Some(i);
        }
    }
    let idx = free_idx.unwrap_or_else(|| unsafe {
        let i = DESCENDANT_ENGINE_NEXT % DESCENDANT_ENGINE_CAP;
        DESCENDANT_ENGINE_NEXT = (i + 1) % DESCENDANT_ENGINE_CAP;
        i
    });
    entries[idx] = DescendantEngineEntry {
        used: true,
        gpu,
        class,
        parent_engine,
        engine_id,
        alloc_key,
    };
}

fn resolve_descendant_engine_id(
    g: &mut Ga10xGpu,
    gpu: u32,
    client: u32,
    parent: u32,
    class: u32,
    params: &[u8],
) -> (u32, u64) {
    let alloc_key = descendant_alloc_key(class, params);
    if class == 0x9072 {
        return (0, alloc_key);
    }
    let parent_engine = objs::channel_engine(g, client, parent).unwrap_or(0);
    let static_id = if is_gsp_gr_class(class) || class == 0xa040 {
        if (1..=8).contains(&parent_engine) {
            parent_engine
        } else {
            1
        }
    } else if is_gsp_copy_class(class) {
        if params.len() >= 8 && rd(params, 0) == 1 && rd(params, 4) != 0 {
            rd(params, 4)
        } else if (9..=28).contains(&parent_engine) {
            parent_engine
        } else {
            0
        }
    } else {
        0
    };
    let engine_id = if static_id != 0 {
        static_id
    } else if parent_engine != 0 {
        descendant_engine_cache_get(gpu, class, parent_engine, alloc_key)
    } else {
        0
    };
    (engine_id, alloc_key)
}

#[inline]
fn write_class_engine_id(params: &mut [u8], object: u32, class: u32, engine: u32) {
    if params.len() >= 16 {
        wr(params, 0, object);
        wr(params, 4, class & 0xffff);
        wr(params, 8, class);
        wr(params, 12, engine);
    }
}

const SKYLINE_MAX_BYTES: usize = 704;
const SKYLINE_CACHE_CAP: usize = 8;

#[derive(Clone, Copy)]
struct SkylineCacheEntry {
    valid: bool,
    gpu: u32,
    len: u16,
    data: [u8; SKYLINE_MAX_BYTES],
}

const EMPTY_SKYLINE: SkylineCacheEntry = SkylineCacheEntry {
    valid: false,
    gpu: 0,
    len: 0,
    data: [0; SKYLINE_MAX_BYTES],
};
static mut SKYLINE_CACHE: [SkylineCacheEntry; SKYLINE_CACHE_CAP] =
    [EMPTY_SKYLINE; SKYLINE_CACHE_CAP];

#[inline(never)]
fn skyline_cache_get(gpu: u32, dst: &mut [u8]) -> bool {
    let entries = unsafe { &*core::ptr::addr_of!(SKYLINE_CACHE) };
    for e in entries {
        if e.valid && e.gpu == gpu && dst.len() == e.len as usize {
            fw::copy(dst, &e.data[..dst.len()]);
            return true;
        }
    }
    false
}

#[inline(never)]
fn skyline_cache_put(gpu: u32, src: &[u8]) {
    if src.len() > SKYLINE_MAX_BYTES {
        return;
    }
    let entries = unsafe { &mut *core::ptr::addr_of_mut!(SKYLINE_CACHE) };
    let mut free_idx = None;
    for (i, e) in entries.iter_mut().enumerate() {
        if e.valid && e.gpu == gpu {
            e.len = src.len() as u16;
            fw::copy(&mut e.data[..src.len()], src);
            return;
        }
        if !e.valid && free_idx.is_none() {
            free_idx = Some(i);
        }
    }
    if let Some(i) = free_idx {
        entries[i].valid = true;
        entries[i].gpu = gpu;
        entries[i].len = src.len() as u16;
        fw::copy(&mut entries[i].data[..src.len()], src);
    }
}

fn purge_route_caches_gpu(gpu: u32) {
    let desc = unsafe { &mut *core::ptr::addr_of_mut!(DESCENDANT_ENGINE_CACHE) };
    for e in desc.iter_mut() {
        if e.used && e.gpu == gpu {
            e.used = false;
        }
    }
    let sky = unsafe { &mut *core::ptr::addr_of_mut!(SKYLINE_CACHE) };
    for e in sky.iter_mut() {
        if e.valid && e.gpu == gpu {
            e.valid = false;
        }
    }
}
const MIRROR_BUCKETS_LEN: usize = 2048;
/// A CUDA context takes 54, and all GPUs share the table: enough for two GPUs with as many contexts as
/// `ga10x_objects` has channel groups for (85 each, 9,180 mirrors).
const MAX_MIRRORS: usize = 16384;
// hash chains store `slot_index + 1` in a u16
const _: () = assert!(MAX_MIRRORS < u16::MAX as usize);
static mut MIRRORS: [Mirror; MAX_MIRRORS] = [EMPTY; MAX_MIRRORS];
/// Hash buckets for non-root mirrors (`0` = empty, else `slot_index + 1`).
static mut MIRROR_BUCKETS: [u16; MIRROR_BUCKETS_LEN] = [0; MIRROR_BUCKETS_LEN];
static mut MIRROR_HI: usize = 0;

static GPU_NICE_FULL_NOTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Cooldown before retrying retained-client `rm_free` on a GPU whose GSP-RM RPC recently failed,
/// bounding unrelated `nv_rs_rmapi_close` / `nv_rs_rmapi_gpu_release` calls to zero RPC wait
/// during the cooldown and at most one probe per GPU when the cooldown elapses.
const RETRY_COOLDOWN_NS: u64 = 30_000_000_000;
const MAX_RETRY_BACKOFF_GPUS: usize = 8;

#[derive(Clone, Copy)]
struct RetryBackoff {
    used: bool,
    gpu: u32,
    next_retry_ns: u64,
    armed_gen: u64,
}

const EMPTY_RETRY_BACKOFF: RetryBackoff = RetryBackoff {
    used: false,
    gpu: 0,
    next_retry_ns: 0,
    armed_gen: 0,
};
static mut RETRY_BACKOFF: [RetryBackoff; MAX_RETRY_BACKOFF_GPUS] =
    [EMPTY_RETRY_BACKOFF; MAX_RETRY_BACKOFF_GPUS];
static mut RETRY_BACKOFF_GEN: u64 = 0;

fn retry_backoff() -> &'static mut [RetryBackoff; MAX_RETRY_BACKOFF_GPUS] {
    unsafe { &mut *core::ptr::addr_of_mut!(RETRY_BACKOFF) }
}

fn next_retry_backoff_gen() -> u64 {
    unsafe {
        RETRY_BACKOFF_GEN = RETRY_BACKOFF_GEN.wrapping_add(1);
        if RETRY_BACKOFF_GEN == 0 {
            RETRY_BACKOFF_GEN = 1;
        }
        RETRY_BACKOFF_GEN
    }
}

fn gpu_retry_backoff_gen(gpu: u32) -> u64 {
    retry_backoff()
        .iter()
        .find(|b| b.used && b.gpu == gpu)
        .map_or(0, |b| b.armed_gen)
}

const RETAINED_PROBE_POLL_MS: u32 = 100;
const RETAINED_PROBE_TIMEOUT_NS: u64 = crate::ga10x_gsp::RPC_TIMEOUT_MS * 1_000_000;

#[derive(Clone, Copy)]
struct PendingRetainedProbe {
    used: bool,
    gpu: u32,
    client: u32,
    seq: u32,
    deadline_ns: u64,
    backoff_gen: u64,
}

const EMPTY_RETAINED_PROBE: PendingRetainedProbe = PendingRetainedProbe {
    used: false,
    gpu: 0,
    client: 0,
    seq: 0,
    deadline_ns: 0,
    backoff_gen: 0,
};

static mut PENDING_RETAINED_PROBES: [PendingRetainedProbe; MAX_RETRY_BACKOFF_GPUS] =
    [EMPTY_RETAINED_PROBE; MAX_RETRY_BACKOFF_GPUS];

fn pending_retained_probes() -> &'static mut [PendingRetainedProbe; MAX_RETRY_BACKOFF_GPUS] {
    unsafe { &mut *core::ptr::addr_of_mut!(PENDING_RETAINED_PROBES) }
}

fn clear_pending_retained_probe_gpu(gpu: u32) {
    for slot in pending_retained_probes().iter_mut() {
        if slot.used && slot.gpu == gpu {
            *slot = EMPTY_RETAINED_PROBE;
        }
    }
}

fn has_pending_retained_probe(gpu: u32) -> bool {
    pending_retained_probes()
        .iter()
        .any(|p| p.used && p.gpu == gpu)
}

fn any_pending_retained_probe() -> bool {
    pending_retained_probes().iter().any(|p| p.used)
}

fn gpu_in_retry_backoff(gpu: u32, now_ns: u64) -> bool {
    retry_backoff()
        .iter()
        .any(|b| b.used && b.gpu == gpu && now_ns < b.next_retry_ns)
}

fn remaining_backoff_ms(next_retry_ns: u64, now_ns: u64) -> Option<u32> {
    const MAX_MS: u32 = (RETRY_COOLDOWN_NS / 1_000_000) as u32;
    if now_ns >= next_retry_ns {
        return None;
    }
    let rem_ms = (next_retry_ns - now_ns).div_ceil(1_000_000);
    Some(rem_ms.clamp(1, u64::from(MAX_MS)) as u32)
}

fn note_retained_root_backoff(gpu: u32, client: u32, now_ns: u64, cooldown_ns: u64) {
    let until = now_ns.saturating_add(cooldown_ns);
    let hi = mirror_hi();
    for m in table()[..hi].iter_mut() {
        if m.used && m.class == CLASS_ROOT && m.gpu == gpu && m.client == client {
            m.retry_after_ns = m.retry_after_ns.max(until);
        }
    }
}

/// Returns `true` when GPU-wide backoff was armed (transport error or timeout), or `false` when
/// only the specific `(gpu, client)` root was backed off (definite non-timeout RM refusal).
fn note_async_retained_failure(
    gpu: u32,
    client: u32,
    res: Result<u32, i32>,
    now_ns: u64,
    cooldown_ns: u64,
) -> bool {
    // Definite prompt per-root RM failures back off only that root so sibling retained roots on
    // the same responsive GPU still get a turn; transport errors/timeouts arm GPU-wide backoff.
    if matches!(res, Ok(st) if st != 0 && !is_gsp_rpc_timeout(Ok(st))) {
        note_retained_root_backoff(gpu, client, now_ns, cooldown_ns);
        false
    } else {
        note_gpu_retry_backoff(gpu, now_ns, cooldown_ns);
        true
    }
}

fn mark_client_free_confirmed(gpu: u32, client: u32) {
    let hi = mirror_hi();
    for m in table()[..hi].iter_mut() {
        if m.used && m.class == CLASS_ROOT && m.gpu == gpu && m.client == client {
            m.free_confirmed = true;
        }
    }
}

fn is_client_free_confirmed(gpu: u32, client: u32) -> bool {
    let hi = mirror_hi();
    table()[..hi]
        .iter()
        .any(|m| m.used && m.class == CLASS_ROOT && m.gpu == gpu && m.client == client && m.free_confirmed)
}

fn note_gpu_retry_backoff(gpu: u32, now_ns: u64, cooldown_ns: u64) {
    let next_retry_ns = now_ns.saturating_add(cooldown_ns);
    let armed_gen = next_retry_backoff_gen();
    let slots = retry_backoff();
    if let Some(slot) = slots.iter_mut().find(|b| b.used && b.gpu == gpu) {
        slot.next_retry_ns = next_retry_ns;
        slot.armed_gen = armed_gen;
        return;
    }
    if let Some(slot) = slots.iter_mut().find(|b| !b.used) {
        *slot = RetryBackoff {
            used: true,
            gpu,
            next_retry_ns,
            armed_gen,
        };
        return;
    }
    // Table full (>8 GPUs): evict the entry with the earliest expiry.
    let mut evict = 0usize;
    for i in 1..slots.len() {
        if slots[i].next_retry_ns < slots[evict].next_retry_ns {
            evict = i;
        }
    }
    slots[evict] = RetryBackoff {
        used: true,
        gpu,
        next_retry_ns,
        armed_gen,
    };
}

fn clear_gpu_retry_backoff_if_unchanged(gpu: u32, expected_gen: u64) {
    for slot in retry_backoff().iter_mut() {
        if slot.used && slot.gpu == gpu && slot.armed_gen == expected_gen {
            *slot = EMPTY_RETRY_BACKOFF;
        }
    }
}

fn clear_gpu_retry_backoff(gpu: u32) {
    for b in retry_backoff().iter_mut() {
        if b.used && b.gpu == gpu {
            *b = EMPTY_RETRY_BACKOFF;
        }
    }
}

fn table() -> &'static mut [Mirror; MAX_MIRRORS] {
    unsafe { &mut *core::ptr::addr_of_mut!(MIRRORS) }
}

fn mirror_buckets() -> &'static mut [u16; MIRROR_BUCKETS_LEN] {
    unsafe { &mut *core::ptr::addr_of_mut!(MIRROR_BUCKETS) }
}

#[inline]
fn mirror_hi() -> usize {
    unsafe { core::ptr::read(core::ptr::addr_of!(MIRROR_HI)) }
}

#[inline]
fn set_mirror_hi(hi: usize) {
    unsafe { core::ptr::write(core::ptr::addr_of_mut!(MIRROR_HI), hi) };
}

#[inline]
fn mirror_bucket_idx(client: u32, object: u32) -> usize {
    let h = client.wrapping_mul(0x9e37_79b1) ^ object.wrapping_mul(0x85eb_ca77);
    ((h ^ (h >> 11)) as usize) & (MIRROR_BUCKETS_LEN - 1)
}

fn clear_mirror_slot(idx: usize) {
    let t = table();
    let e = t[idx];
    if !e.used {
        return;
    }
    if e.class != CLASS_ROOT {
        let b = mirror_bucket_idx(e.client, e.object);
        let target = (idx + 1) as u16;
        let buckets = mirror_buckets();
        if buckets[b] == target {
            buckets[b] = e.next;
        } else {
            let mut cur = buckets[b];
            while cur != 0 {
                let ci = (cur - 1) as usize;
                let nxt = t[ci].next;
                if nxt == target {
                    t[ci].next = e.next;
                    break;
                }
                cur = nxt;
            }
        }
    }
    t[idx].used = false;
    t[idx].dying = false;
    t[idx].unconfirmed = false;
    t[idx].quarantined = false;
    t[idx].next = 0;
    let mut hi = mirror_hi();
    while hi > 0 && !t[hi - 1].used {
        hi -= 1;
    }
    set_mirror_hi(hi);
}

fn rd(b: &[u8], off: usize) -> u32 {
    fw::rd32(b, off).unwrap_or(0)
}

fn rd64(b: &[u8], off: usize) -> u64 {
    u64::from(rd(b, off)) | (u64::from(rd(b, off + 4)) << 32)
}

fn wr(b: &mut [u8], off: usize, v: u32) {
    let _ = fw::wr32(b, off, v);
}

/// Host-side `NV_MEMORY_MAPPER` (`0x00fe`) instance state, matching 580.196.07
/// `memmapperConstruct_IMPL` (`0x250830`), `memmapperCtrlCmdSubmitOperations_IMPL` (`0x250f60`),
/// `memmapperCtrlCmdResizeQueue_IMPL` (`0x251360`), and `memoryMapperWorker` (`0x24fdf0`).
/// Operations blocked on an unsatisfied `SEMAPHORE_WAIT` (`type == 3`) are queued in a `.bss`
/// FIFO pool and pumped asynchronously from GPU interrupts, `0x00da_0004` signals, and event
/// retries — never sleeping while holding `nv_rs_rmapi_lock`.
#[derive(Clone, Copy)]
struct MemMapper {
    used: bool,
    gpu: u32,
    owner: u64,
    client: u32,
    parent: u32,
    object: u32,
    h_device: u32,
    h_semsurf: u32,
    semsurf_instance: u64,
    notification: MemMapperNotification,
    notification_pending: bool,
    queue: MemMapperQueue,
}

#[derive(Clone, Copy)]
struct MemMapperNotification {
    handle: u32,
    instance: u64,
    offset: u64,
}

impl MemMapper {
    fn publish_failure(&mut self, write: impl FnOnce(MemMapperNotification, u32) -> u32) {
        if self.notification_pending {
            self.notification_pending =
                write(self.notification, self.queue.failed_status) == ST_BUSY_RETRY;
        }
    }
}

const EMPTY_MEM_MAPPER: MemMapper = MemMapper {
    used: false,
    gpu: 0,
    owner: 0,
    client: 0,
    parent: 0,
    object: 0,
    h_device: 0,
    h_semsurf: 0,
    semsurf_instance: 0,
    notification: MemMapperNotification {
        handle: 0,
        instance: 0,
        offset: 0,
    },
    notification_pending: false,
    queue: MemMapperQueue::EMPTY,
};
const MAX_MEM_MAPPERS: usize = 128;
const MAX_MM_PENDING: usize = 4096;
const MAX_MM_OPS_PER_DRAIN: usize = 64;
static mut MEM_MAPPERS: [MemMapper; MAX_MEM_MAPPERS] = [EMPTY_MEM_MAPPER; MAX_MEM_MAPPERS];
static mut MM_POOL: [MemMapperNode; MAX_MM_PENDING] = [MemMapperNode::EMPTY; MAX_MM_PENDING];

static mut MM_PENDING_COUNT: u32 = 0;
static mut MM_PUMP_CURSOR: usize = 0;

fn mem_mappers() -> &'static mut [MemMapper; MAX_MEM_MAPPERS] {
    unsafe { &mut *core::ptr::addr_of_mut!(MEM_MAPPERS) }
}

fn mm_pool() -> &'static mut [MemMapperNode; MAX_MM_PENDING] {
    unsafe { &mut *core::ptr::addr_of_mut!(MM_POOL) }
}

fn mm_pending_count() -> &'static mut u32 {
    unsafe { &mut *core::ptr::addr_of_mut!(MM_PENDING_COUNT) }
}

fn mm_push(idx: usize, op: MemMapperNode) -> bool {
    mem_mappers()[idx]
        .queue
        .push(mm_pool(), mm_pending_count(), op)
}

fn mm_clear_queue(idx: usize) {
    mem_mappers()[idx]
        .queue
        .clear(mm_pool(), mm_pending_count());
}

fn drop_mem_mapper(client: u32, object: u32) {
    for i in 0..MAX_MEM_MAPPERS {
        let mm = mem_mappers()[i];
        if mm.used
            && mm.client == client
            && (mm.object == object
                || mm.parent == object
                || mm.h_device == object
                || mm.notification.handle == object)
        {
            mm_clear_queue(i);
            mem_mappers()[i] = EMPTY_MEM_MAPPER;
        }
    }
}

fn drop_mem_mapper_client(client: u32) {
    for i in 0..MAX_MEM_MAPPERS {
        let mm = mem_mappers()[i];
        if mm.used && mm.client == client {
            mm_clear_queue(i);
            mem_mappers()[i] = EMPTY_MEM_MAPPER;
        }
    }
}

fn drop_mem_mapper_gpu_client(gpu: u32, client: u32) {
    for i in 0..MAX_MEM_MAPPERS {
        let mm = mem_mappers()[i];
        if mm.used && mm.gpu == gpu && mm.client == client {
            mm_clear_queue(i);
            mem_mappers()[i] = EMPTY_MEM_MAPPER;
        }
    }
}

/// Parameter scratch for the GSP-side copies (all callers hold the RM API node's lock).
static mut SCRATCH: [u8; 4096] = [0; 4096];

fn scratch(len: usize) -> &'static mut [u8] {
    let b = unsafe { &mut *core::ptr::addr_of_mut!(SCRATCH) };
    let b = &mut b[..len.min(4096)];
    fw::zero(b);
    b
}

fn direct_sched_status(reply: Result<u32, (i32, bool)>) -> Option<u32> {
    match reply {
        Ok(ST_NOT_SUPPORTED) | Err((_, false)) => None,
        Err((_, true)) => Some(ST_INVALID_STATE),
        Ok(status) => Some(status),
    }
}

fn interleave_staged_error_status(table_nice: bool, reply: Result<u32, (i32, bool)>) -> u32 {
    let raw = match reply {
        Ok(st) => st,
        Err((e, _)) if e == crate::ga10x_gsp::ETIMEDOUT => ST_TIMEOUT,
        Err(_) => ST_INVALID_STATE,
    };
    nv_rs_core::gpu_nice::interleave_rpc_error_status(table_nice, nv_rs_abi::NvStatus(raw)).0
}

#[inline]
fn classify_ga10x_interleave_result(
    r: Result<u32, (i32, bool)>,
) -> (nv_rs_core::gpu_nice::SchedSyncOutcome, bool) {
    use nv_rs_core::gpu_nice::SchedSyncOutcome;
    match r {
        Ok(0) => (SchedSyncOutcome::Applied, false),
        Ok(0x65) => (SchedSyncOutcome::PartialUnknown, true),
        Ok(_) => (SchedSyncOutcome::UnchangedFailed, false),
        Err((e, published)) => {
            if e == crate::ga10x_gsp::ETIMEDOUT {
                (
                    if published {
                        SchedSyncOutcome::PartialUnknown
                    } else {
                        SchedSyncOutcome::UnchangedFailed
                    },
                    true,
                )
            } else if published {
                (SchedSyncOutcome::PartialUnknown, false)
            } else {
                (SchedSyncOutcome::UnchangedFailed, false)
            }
        }
    }
}

#[inline]
fn classify_ga10x_preempt_result(
    r: Result<u32, (i32, bool)>,
) -> (nv_rs_core::gpu_nice::PreemptSyncOutcome, bool) {
    use nv_rs_core::gpu_nice::PreemptSyncOutcome;
    match r {
        Ok(0) => (PreemptSyncOutcome::Applied, false),
        Ok(0x65) | Err((_, true)) => (PreemptSyncOutcome::AmbiguousTimeout, true),
        Ok(_) | Err((_, false)) => (PreemptSyncOutcome::Rejected, false),
    }
}

/// Returns `true` when `handle` is still a live `0x2080` subdevice mirror for `(client, gpu)`.
pub(crate) fn is_live_subdevice(client: u32, gpu: u32, handle: u32) -> bool {
    handle != 0 && find(client, handle).is_some_and(|m| m.class == 0x2080 && m.gpu == gpu)
}

/// Slot index of a mirrored object (not a client root) via O(1) hash lookup.
fn find_slot(client: u32, object: u32) -> Option<usize> {
    let t = table();
    let mut cur = mirror_buckets()[mirror_bucket_idx(client, object)];
    while cur != 0 {
        let idx = (cur - 1) as usize;
        let m = t[idx];
        if m.used && m.client == client && m.object == object && m.class != CLASS_ROOT {
            return Some(idx);
        }
        cur = m.next;
    }
    None
}

/// A mirrored object (not a client root) via O(1) hash lookup.
fn find(client: u32, object: u32) -> Option<Mirror> {
    find_slot(client, object).map(|idx| table()[idx])
}

fn find_root(gpu: u32, client: u32) -> Option<Mirror> {
    let hi = mirror_hi();
    table()[..hi]
        .iter()
        .find(|m| m.used && m.class == CLASS_ROOT && m.gpu == gpu && m.client == client)
        .copied()
}

fn add(m: Mirror) -> bool {
    let t = table();
    let Some(idx) = t.iter().position(|e| !e.used) else {
        return false;
    };
    let next = if m.class != CLASS_ROOT {
        let b = mirror_bucket_idx(m.client, m.object);
        let buckets = mirror_buckets();
        let prev = buckets[b];
        buckets[b] = (idx + 1) as u16;
        prev
    } else {
        0
    };
    t[idx] = Mirror {
        used: true,
        dying: false,
        unconfirmed: false,
        quarantined: false,
        next,
        ..m
    };
    if idx + 1 > mirror_hi() {
        set_mirror_hi(idx + 1);
    }
    true
}

#[inline]
fn rm_free_confirmed(r: Result<u32, i32>) -> bool {
    matches!(r, Ok(0 | objs::ST_OBJECT_NOT_FOUND))
}

/// Records a new GSP-RM object; with the table full it is freed in GSP-RM again and the escape fails.
fn record(g: &mut Ga10xGpu, m: Mirror) -> Result<(), u32> {
    if add(m) {
        return Ok(());
    }
    if rm_free_confirmed(g.rm_free(m.client, m.parent, m.object)) {
        objs::obj_free(g, m.client, m.object);
    }
    Err(ST_NO_MEMORY)
}

#[inline]
fn try_unlock_nvenc_acquire(
    g: &mut Ga10xGpu,
    class: u32,
    client: u32,
    object: u32,
    cmd: u32,
    params: &[u8],
) -> bool {
    cmd == 0x2080_8163
        && class == 0x2080
        && params.len() == 4
        && rd(params, 0) == 0
        && unlock_nvenc_sessions()
        && g.acquire_nvenc_overflow(client, object)
}

fn free_obj_fw(g: Option<&mut Ga10xGpu>, client: u32, obj: u32, _class: u32) {
    if let Some(g) = g {
        objs::obj_free(g, client, obj);
    }
}

/// Drops `object` of `client` on `gpu` and every mirror below it in strict bottom-up resource
/// order: channels -> context shares (`0x9067`) -> TSGs (`0xa06c`) -> VA spaces (`0x90f1` and
/// implicit device default VAS `0x0080`), matching `objs::client_free` so `chan_release` and
/// `tsg_release` unmap their context buffers while the VA-space page tables are still live.
/// Host-side NVENC overflow entries for dropped `0x2080` mirrors are always cleared when `g` is
/// present; firmware-owned kernel-side state goes via `on_release_fw` only when `release_fw` is
/// `true` (GSP-RM confirmed the free). When `drop_mappers` is `true`, host-side `0x00fe`
/// MemoryMappers and pending callbacks in the subtree are cleared; unconfirmed device teardown
/// passes `drop_mappers = false` so failed devices retain their mapper queues.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn drop_subtree_with<F>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    mut g: Option<&mut Ga10xGpu>,
    release_fw: bool,
    drop_mappers: bool,
    gpu: u32,
    client: u32,
    object: u32,
    mut on_release_fw: F,
) where
    F: FnMut(Option<&mut Ga10xGpu>, u32, u32),
{
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if e.used
            && e.gpu == gpu
            && e.client == client
            && e.object == object
            && e.class != CLASS_ROOT
        {
            table()[i].dying = true;
        }
    }
    loop {
        let mut changed = false;
        let hi = mirror_hi();
        for i in 0..hi {
            let e = table()[i];
            if !e.used || e.dying || e.gpu != gpu || e.client != client || e.class == CLASS_ROOT {
                continue;
            }
            let parent_present = (e.parent == client && find_root(gpu, client).is_some())
                || find(client, e.parent).is_some_and(|p| p.gpu == gpu && !p.dying);
            if !parent_present {
                table()[i].dying = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    if release_fw {
        let hi = mirror_hi();
        for i in 0..hi {
            let e = table()[i];
            if e.used && e.dying && is_gsp_channel_class(e.class) {
                on_release_fw(g.as_deref_mut(), e.object, e.class);
            }
        }
        for i in 0..hi {
            let e = table()[i];
            if e.used && e.dying && e.class == 0x9067 {
                on_release_fw(g.as_deref_mut(), e.object, e.class);
            }
        }
        for i in 0..hi {
            let e = table()[i];
            if e.used && e.dying && e.class == 0xa06c {
                on_release_fw(g.as_deref_mut(), e.object, e.class);
            }
        }
        for i in 0..hi {
            let e = table()[i];
            if e.used
                && e.dying
                && !is_gsp_channel_class(e.class)
                && !matches!(e.class, 0x9067 | 0xa06c)
            {
                on_release_fw(g.as_deref_mut(), e.object, e.class);
            }
        }
    }
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if !e.used || !e.dying {
            continue;
        }
        clear_mirror_slot(i);
        // Clear any host-side `0x00fe` MemoryMapper and pending kernel callbacks for any object
        // in this confirmed/detached subtree (including non-`0x2080` children of a freed `0x0080`
        // device), without disturbing sibling devices or unconfirmed frees.
        if drop_mappers {
            drop_mem_mapper(client, e.object);
            purge_deferred_kcbs_gpu_client(gpu, client, e.object);
            if let Some(gpu_ref) = g.as_deref() {
                gpu_ref.ev.cancel_kernel_cb(client, e.object);
            }
        }
        if e.class == 0xa06c || is_gsp_channel_class(e.class) || e.class == 0x2080 {
            gpu_nice.remove_object(client, e.object);
        }
        if let Some(g) = g.as_deref_mut() {
            if e.class == 0x2080 {
                g.clear_nvenc_overflow_object(client, e.object);
                if g.compute_mode_res_client == client {
                    g.compute_mode_res_client = 0;
                }
            } else if e.class == 0x9096 && g.zbc_mutated {
                g.rm_ctrl_cache.invalidate_keyed(0x9096_0107);
            }
            if !release_fw {
                objs::mark_vas_retained(g, client, e.object);
            }
        }
    }
}

/// Drops `object` of `client` on `gpu` and every mirror below it.
#[inline(never)]
fn drop_subtree(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    g: Option<&mut Ga10xGpu>,
    release_fw: bool,
    gpu: u32,
    client: u32,
    object: u32,
) {
    let drop_mappers = release_fw || g.is_none();
    drop_subtree_with(
        gpu_nice,
        g,
        release_fw,
        drop_mappers,
        gpu,
        client,
        object,
        |g, obj, class| free_obj_fw(g, client, obj, class),
    );
}

fn drop_client(gpu: u32, client: u32) {
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if e.used && e.gpu == gpu && e.client == client {
            clear_mirror_slot(i);
        }
    }
}

fn forget_gpu_with(
    gpu: u32,
    gpu_nice: Option<&mut nv_rs_core::gpu_nice::GpuNiceTable>,
    dma_quarantined: bool,
) {
    purge_deferred_kcbs_gpu(gpu);
    purge_route_caches_gpu(gpu);
    clear_gpu_retry_backoff(gpu);
    clear_pending_retained_probe_gpu(gpu);
    for i in 0..MAX_MEM_MAPPERS {
        let mm = mem_mappers()[i];
        if mm.used && mm.gpu == gpu {
            mm_clear_queue(i);
            mem_mappers()[i] = EMPTY_MEM_MAPPER;
        }
    }
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if e.used && e.gpu == gpu {
            if dma_quarantined && e.class == CLASS_ROOT {
                // Keep every client's `CLASS_ROOT` mirror across DMA-quarantined teardown
                // (including live clients with active DMA that never had a prior failed `rm_free`,
                // and PM suspend paths without `Node` access) so neither GPU removal nor a later
                // close/free releases DMA pages hardware may still write.
                table()[i].quarantined = true;
            } else {
                clear_mirror_slot(i);
            }
        }
    }
    match gpu_nice {
        Some(tbl) => tbl.remove_gpu(gpu),
        None => unsafe { crate::rmapi_node::on_gsp_gpu_post_forget(gpu, dma_quarantined) },
    }
}

/// Forgets every mirror of `gpu` (its GSP-RM session ended), preserving `CLASS_ROOT` mirrors as
/// `quarantined` whenever `gpu` remains DMA-quarantined so live and retained clients keep their
/// DMA pages pinned until stop is confirmed.
///
/// When called while holding `&mut Node`, pass `Some(&mut node.gpu_nice)` so `RMAPI_NODE_PTR`
/// is not aliased; pass `None` only when no `Node` borrow is active.
pub(crate) fn forget_gpu(gpu: u32, gpu_nice: Option<&mut nv_rs_core::gpu_nice::GpuNiceTable>) {
    let dma_quarantined =
        crate::ga10x::dma_quarantined(gpu) || crate::gsp_bringup::native_dma_quarantined(gpu);
    forget_gpu_with(gpu, gpu_nice, dma_quarantined);
}
#[inline(never)]
fn ensure_client(g: &mut Ga10xGpu, client: u32, owner: u64) -> bool {
    if find_root(g.gpu_id, client).is_some() {
        return true;
    }
    // NV0000_ALLOC_PARAMETERS: hClient, processID, processName[100], pOsPidInfo (8-aligned): 120 bytes
    let p = scratch(120);
    wr(p, 0, client);
    wr(p, 4, u32::MAX);
    fw::copy(&mut p[8..17], b"nvidia_rs");
    let r = g.rm_alloc(client, 0, client, CLASS_ROOT, p);
    trace(
        b"alloc client (client, status)\0",
        client,
        client,
        CLASS_ROOT,
        err(r),
    );
    if r != Ok(0) {
        return false;
    }
    let root = Mirror {
        used: true,
        dying: false,
        unconfirmed: false,
        quarantined: false,
        gpu: g.gpu_id,
        owner,
        client,
        parent: 0,
        object: client,
        class: CLASS_ROOT,
        engine_id: 0,
        descendant_alloc_key: 0,
        cuda_limit_refcnt: 0,
        cuda_limit_desynced: false,
        free_confirmed: false,
        retry_after_ns: 0,
        next: 0,
    };
    if add(root) {
        return true;
    }
    let _ = g.rm_free(client, 0, client);
    false
}

/// The 615+ RM's two table-less forwards (`rmapi::abi`): a GSS-legacy command (bit 15; `RmGssLegacyRpcCmd`, ahead of
/// any table) and any command on a BinaryApi object (`binapiControl_IMPL`). `Some(status)`: the answer, GSP-RM's or a
/// check's; never nvdriver's own 580 bodies. A block larger than the multi-record scratch limit is NOT_SUPPORTED.
/// `None`: neither rule applies.
#[inline(never)]
fn pass_through_gmc(
    g: &mut Ga10xGpu,
    class: u32,
    client: u32,
    object: u32,
    cmd: u32,
    params: &mut [u8],
) -> Option<u32> {
    use nv_rs_core::rmapi::abi;
    let admin = || unsafe { nv_rs_os_capable_admin() };
    let len = params.len() as u32;
    let checked = if abi::gss_legacy(abi::Abi::Gmc, cmd) {
        abi::gss_legacy_check(cmd, len, len != 0, admin())
    } else if let Some(privileged) = abi::binary_api(abi::Abi::Gmc, class) {
        if cmd & 0x3fff == 0 {
            return Some(0); // RMCTRL_IS_NULL_CMD: NV_OK before anything else
        }
        if privileged && !admin() {
            Err(ST_INSUFFICIENT_PERMISSIONS)
        } else {
            Ok(())
        }
    } else {
        return None;
    };
    // the largest block a GMC GSP_RM_CONTROL RPC carries across CONTINUATION_RECORDs inside SCRATCH_BYTES
    let max_payload = (nv_rs_core::gpu::gsp_gmc::gmc::max_rpc_size() as usize)
        .saturating_sub(nv_rs_core::gpu::gsp_rpc::RPC_HEADER_BYTES);
    let max_rpc = max_payload
        .saturating_mul(nv_rs_core::gpu::ga10x_gsp::RPC_LARGE_MAX_RECORDS)
        .min(crate::ga10x::SCRATCH_BYTES);
    let max_params = max_rpc.saturating_sub(nv_rs_core::gpu::gsp_rpc::RM_CONTROL_HEADER_BYTES);
    let st = match checked {
        Err(st) => st,
        Ok(()) if params.len() > max_params => ST_NOT_SUPPORTED,
        Ok(()) => {
            if (class == 0x2080
                && cmd == 0x2080_8159
                && g.rm_ctrl_cache.try_get_info(class, cmd, params, |_| None))
                || g.rm_ctrl_cache.try_get(class, cmd, params)
            {
                return Some(0);
            }
            let cache_key_before = g.rm_ctrl_cache.pre_key(class, cmd, params);
            match g.rm_control_with_copyback(client, object, cmd, params) {
                Ok((0, false)) if !params.is_empty() => ST_INVALID_STATE,
                Ok((st, copied)) => {
                    if st == 0 && copied {
                        g.rm_ctrl_cache.store_info(class, cmd, params);
                        g.rm_ctrl_cache.store(class, cmd, cache_key_before, params);
                    }
                    st
                }
                Err(_) => ST_INVALID_STATE,
            }
        }
    };
    trace(
        b"gmc pass-through to GSP-RM (object, command, size, status)\0",
        object,
        cmd,
        len,
        st,
    );
    Some(st)
}

/// `deviceCtrlCmdGpuGetClasslistV2_IMPL` of the 615 CPU-RM on an AD10x: `numClasses` (+0) and `classList[200]` (+4) from
/// the chip's class database, the engines being those GSP-RM reported (FIFO device info, static-info engine caps).
/// `None`: not an AD10x (the caller forwards as before).
#[inline(never)]
fn class_list_gmc(g: &Ga10xGpu, params: &mut [u8]) -> Option<u32> {
    use nv_rs_core::gpu::class_list_gmc::{local_class_db, class_list_into, CLASSLIST_MAX};
    let id = g.boot_id();
    if params.len() < 4 + 4 * CLASSLIST_MAX {
        return None;
    }
    let db = local_class_db(nv_rs_core::profile::current(), id.architecture, id.implementation)?;
    let seen = g.engine_topology();
    let (count, st) = match class_list_into(db, &seen, CLASSLIST_MAX, |i, class| {
        wr(params, 4 + 4 * i, class)
    }) {
        Ok(n) => (n, 0),
        Err(n) => (n, ST_INVALID_PARAM_STRUCT),
    };
    wr(params, 0, count as u32);
    Some(st)
}

/// `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` (804 B) for every path that builds it (the control itself and its v1 form):
/// under 615 the CPU-RM's own answer ([`class_list_gmc`]), otherwise GSP-RM's.
fn class_list_v2(g: &mut Ga10xGpu, client: u32, object: u32, v2: &mut [u8]) -> Result<u32, i32> {
    if g.gmc() {
        if let Some(st) = class_list_gmc(g, v2) {
            return Ok(st);
        }
    }
    g.rm_control(client, object, 0x0080_0292, v2)
}

/// GSP-RM's reply to `NV2080_CTRL_CMD_BUS_GET_INFO_V2` / `NV2080_CTRL_CMD_GPU_GET_INFO_V2` completed with the entries
/// NVIDIA's kernel-side RM answers itself ([`cpu_rm_info`]: link capabilities, DMA flags, dma-buf capability), for
/// either GSP-RM release. Every path that sends these controls (the controls themselves, their v1 forms and the R620
/// translation) answers through here.
fn answer_cpu_rm_entries(g: &Ga10xGpu, cmd: u32, v2: &mut [u8]) {
    if v2.len() < 4 {
        return;
    }
    let n = (rd(v2, 0) as usize).min((v2.len() - 4) / 8);
    match cmd {
        0x2080_1823 => {
            cpu_rm_info::patch_bus_info_list(v2, 4, n, g.boot_id().arch_family(), || g.link_caps())
        }
        0x2080_0102 => cpu_rm_info::patch_gpu_info_list(v2, 4, n),
        _ => {}
    }
}

#[inline]
fn tail_route_is_default(params: &[u8], min_len: usize) -> bool {
    params.len() >= min_len && params[params.len() - 16..].iter().all(|&b| b == 0)
}

/// Resolves an inline `GET_INFO` parameter block from `g.rm_ctrl_cache` + host-side CPU-RM
/// handlers (`cpu_rm_info` / `patch_fb_info_v2_heap`) without hitting GSP-RM.
fn try_get_info_cached(g: &mut Ga10xGpu, class: u32, cmd: u32, params: &mut [u8]) -> bool {
    match cmd {
        0x2080_1823 => {
            let mut caps = None;
            let pci = g.pci;
            let family = g.boot_id().arch_family();
            g.rm_ctrl_cache.try_get_info(class, cmd, params, |idx| {
                let c = if cpu_rm_info::bus_info_needs_link_caps(idx) {
                    *caps.get_or_insert_with(|| crate::ga10x::Ga10xGpu::link_caps_for_pci(pci))
                } else {
                    cpu_rm_info::LinkCaps::default()
                };
                cpu_rm_info::bus_info(idx, c)
                    .or_else(|| cpu_rm_info::bus_gart_info(idx, family))
            })
        }
        0x2080_0102 => g
            .rm_ctrl_cache
            .try_get_info(class, cmd, params, cpu_rm_info::gpu_info),
        0x2080_1228 => {
            tail_route_is_default(params, 20)
                && g.rm_ctrl_cache.try_get_info(class, cmd, params, |_| None)
        }
        0x2080_1303 => g.rm_ctrl_cache.try_get_info(class, cmd, params, |idx| {
            matches!(idx, 0x09 | 0x12 | 0x16).then_some(0)
        }),
        0x2080_0810 | 0x2080_1109 => g.rm_ctrl_cache.try_get_info(class, cmd, params, |_| None),
        _ => false,
    }
}

/// Executes `0x2080_1228` (`NV2080_CTRL_CMD_GR_GET_INFO_V2`), using `g.rm_ctrl_cache`
/// when `default_route` (`grRouteInfo == 0`) holds and storing full replies back into cache.
#[inline(never)]
fn gr_info_v2_cached(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    default_route: bool,
    v2: &mut [u8],
) -> Result<u32, i32> {
    if default_route && try_get_info_cached(g, 0x2080, 0x2080_1228, v2) {
        return Ok(0);
    }
    let res = require_copyback(g.rm_control_with_copyback(client, object, 0x2080_1228, v2));
    if res == Ok(0) && default_route {
        g.rm_ctrl_cache.store_info(0x2080, 0x2080_1228, v2);
    }
    res
}

/// An inline info-list control to GSP-RM, its reply completed by [`answer_cpu_rm_entries`]. A success whose reply
/// does not carry the whole parameter block is answered with `NV_ERR_INVALID_STATE`: `v2` then still holds the
/// request, and its data fields would go back to the caller as GSP-RM's answer.
fn info_v2(
    g: &mut Ga10xGpu,
    class: u32,
    client: u32,
    object: u32,
    cmd: u32,
    v2: &mut [u8],
) -> Result<u32, i32> {
    if try_get_info_cached(g, class, cmd, v2) {
        return Ok(0);
    }
    let r = match g.rm_control_with_copyback(client, object, cmd, v2) {
        Ok((0, false)) => Ok(ST_INVALID_STATE),
        Ok((st, copied)) => {
            if st == 0 && copied {
                answer_cpu_rm_entries(g, cmd, v2);
                g.rm_ctrl_cache.store_info(class, cmd, v2);
            }
            Ok(st)
        }
        Err(e) => Err(e),
    };
    r
}

/// Executes `0x2080_0170` (`NV2080_CTRL_CMD_GPU_GET_ENGINES_V2`), serving from `g.rm_ctrl_cache`
/// when warm and filtering/caching only after a complete copyback (`Ok((0, true))`).
#[inline(never)]
fn gpu_engines_v2_cached(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    v2: &mut [u8],
) -> Result<u32, i32> {
    if g.rm_ctrl_cache.try_get(0x2080, 0x2080_0170, v2) {
        return Ok(0);
    }
    let st = require_copyback(g.rm_control_with_copyback(client, object, 0x2080_0170, v2))?;
    if st == 0 {
        objs::kernel_view(g, 0x2080_0170, v2);
        g.rm_ctrl_cache.store(0x2080, 0x2080_0170, None, v2);
    }
    Ok(st)
}

/// Host-side `KernelWatchdog` controls (`0x2080_2205`, `0x2080_2209..=0x2080_220c`, `0x2080_2210`):
/// handled 100% by CPU-RM `ControlNode`, never forwarded to GSP-RM or `gsp_bringup`.
pub(crate) fn is_host_watchdog_control(cmd: u32) -> bool {
    nv_rs_core::rmapi::providers::kernel_rc::is_host_watchdog_control(cmd)
}

#[inline]
fn sync_compute_mode_rules(g: &mut Ga10xGpu, params: &[u8]) {
    if params.len() >= 4 {
        let rules = rd(params, 0);
        if rules < 4 {
            g.compute_mode_rules = rules;
            g.rm_ctrl_cache.invalidate_whole(0x2080_0131);
        }
    }
}

#[inline]
fn reconcile_cuda_limit(
    rollback: Option<(usize, u32)>,
    r: Result<(u32, bool), (i32, bool)>,
) {
    let Some((slot, prev)) = rollback else {
        return;
    };
    if matches!(r, Err((_, true)) | Ok((0x65, _))) {
        table()[slot].cuda_limit_desynced = true;
    } else {
        table()[slot].cuda_limit_refcnt = prev;
    }
}

/// Synchronizes `Mirror::cuda_limit_refcnt` when `0x0080_1909` (`CUDA_LIMIT_SET_CONTROL`)
/// fell back to native CPU-RM (`GpuProps::cuda_limit_refs`) and succeeded.
#[inline]
fn reconcile_cuda_limit_native_fallback(client: u32, object: u32, enable: u8) {
    if let Some(slot) = find_slot(client, object)
        && table()[slot].is_device()
        && !table()[slot].cuda_limit_desynced
    {
        let cur = table()[slot].cuda_limit_refcnt;
        table()[slot].cuda_limit_refcnt = if enable != 0 {
            cur.saturating_add(1)
        } else {
            cur.saturating_sub(1)
        };
    }
}

/// The parameter size GSP-RM takes for `cmd`: the active interface's table entry, which is the booted GSP-RM's
/// (`rmapi::abi`: 580.178.04 or 615.71.09). The inline V2 controls built from v1 lists are sized from here (0: not in
/// the table, so no entry fits).
fn gsp_param_size(cmd: u32) -> usize {
    nv_rs_core::rmapi::server::control_info(cmd).map_or(0, |m| m.param_size as usize)
}

/// `NV2080_CTRL_GR_GET_INFO_V2_PARAMS` of the booted GSP-RM: `(entries, grRouteInfo offset, bytes)`, from
/// [`gsp_param_size`]: `grInfoListSize`, `grInfoList[]` and the 8-aligned 16-byte route info at the end (580: 58,
/// +472, 488; 615: 63, +512, 528).
fn gr_info_v2_layout() -> (usize, usize, usize) {
    let bytes = gsp_param_size(0x2080_1228);
    (
        bytes.saturating_sub(20) / 8,
        bytes.saturating_sub(16),
        bytes,
    )
}

/// NVIDIA's kernel-side checks for a control before it goes to GSP-RM. `Err(status)` to answer with.
#[inline(never)]
fn validate(
    cmd: u32,
    params_len: usize,
    kernel_caller: bool,
    allow_nice_boost: bool,
) -> Result<(), u32> {
    let Some(m) = nv_rs_core::rmapi::server::control_info(cmd) else {
        return Err(ST_NOT_SUPPORTED);
    };
    if m.param_size as usize != params_len
        && !nv_rs_core::rmapi::server::extra_control_size_matches(cmd, params_len as u32)
    {
        return Err(ST_INVALID_ARGUMENT);
    }
    if kernel_caller {
        return Ok(());
    }
    if m.flags & RMCTRL_INTERNAL != 0 {
        return Err(ST_NOT_SUPPORTED);
    }
    let admin = unsafe { nv_rs_os_capable_admin() };
    if m.flags & RMCTRL_PRIVILEGED != 0 && !admin {
        return Err(ST_INSUFFICIENT_PERMISSIONS);
    }
    // Stock RM runs with the resource server's access rights on (`serverConstruct`: bRsAccessEnabled), so the
    // PRIVILEGED_IF_RS_ACCESS_DISABLED flag (0x20) never applies; the control's access right is checked instead
    // (`rsAccessCheckRights`). The only right in 580.178.04's table is RS_ACCESS_NICE (mask 0x2), on five controls:
    // SET_INTERLEAVE_LEVEL of groups and channels and RUNLIST_SET_SCHED_POLICY (these carry 0x20), MAKE_REALTIME
    // and RESTART_RUNLIST. RM grants it to admin callers only (`g_rsAccessMetadata`: ALLOW_PRIVILEGED, checked at
    // every use) — except when `gpu_desktop_boost` permits an allowlisted compositor to request `HIGH` interleave.
    if m.access_right != 0 && !admin && !allow_nice_boost {
        return Err(ST_INSUFFICIENT_PERMISSIONS);
    }
    if m.flags & (RMCTRL_NON_PRIVILEGED | RMCTRL_PRIVILEGED | RMCTRL_INTERNAL) == 0 {
        return Err(ST_INSUFFICIENT_PERMISSIONS); // kernel-only
    }
    Ok(())
}

fn is_teardown_only_with_server<const C: usize, const R: usize, A: nv_rs_core::rmapi::slab::RmAlloc>(
    server: &nv_rs_core::rmapi::server::Server<C, R, A>,
    client: u32,
) -> bool {
    has_unconfirmed_client_root(client)
        || server.is_client_teardown_only(client)
        || server.client_has_any_gpu_dep(
            client,
            crate::rmapi_node::any_gpu_dma_quarantined(),
            crate::rmapi_node::is_gpu_dma_quarantined,
        )
}

pub(crate) fn is_client_teardown_only(node: &Node, client: u32) -> bool {
    is_teardown_only_with_server(&node.server, client)
}

fn mem_mapper_teardown_paused(node: &Node, mm: &MemMapper) -> bool {
    is_client_teardown_only(node, mm.client)
}

fn is_gsp_rpc_timeout(r: Result<u32, i32>) -> bool {
    matches!(
        r,
        Err(crate::ga10x_gsp::ETIMEDOUT | crate::ga10x_gsp::ENODEV) | Ok(ST_TIMEOUT)
    )
}

/// Returns `Some((status_offset, ST_INVALID_STATE))` when `escape` targets a client whose
/// GSP-RM teardown is unconfirmed or DMA-quarantined (e.g. failed final GPU release, partial
/// multi-GPU root free, or DMA-quarantined GPU stop). Such clients are teardown-only: only an
/// owner-authorized explicit root free `RM_FREE(client, _, client)` or file close is permitted.
fn teardown_only_client_status(
    node: &Node,
    owner: u64,
    caller_pid: u32,
    control_node: bool,
    escape: u32,
    top: &[u8],
) -> Option<(usize, u32)> {
    use nv_rs_core::rmapi::{escape as esc, event};
    let is_os_event = matches!(escape, event::ESC_ALLOC_OS_EVENT | event::ESC_FREE_OS_EVENT);
    if !is_os_event
        && !matches!(
            escape,
            esc::RM_ALLOC_MEMORY
                | esc::RM_ALLOC_OBJECT
                | esc::RM_FREE
                | esc::RM_CONTROL
                | esc::RM_ALLOC
                | esc::RM_CONFIG_GET
                | esc::RM_CONFIG_SET
                | esc::RM_DUP_OBJECT
                | esc::RM_SHARE
                | esc::RM_CONFIG_GET_EX
                | esc::RM_CONFIG_SET_EX
                | esc::RM_I2C_ACCESS
                | esc::RM_IDLE_CHANNELS
                | esc::RM_VID_HEAP_CONTROL
                | esc::RM_ACCESS_REGISTRY
                | esc::RM_MAP_MEMORY
                | esc::RM_UNMAP_MEMORY
                | esc::RM_ALLOC_CONTEXT_DMA2
                | 0x57
                | 0x58
                | esc::RM_BIND_CONTEXT_DMA
                | esc::RM_UPDATE_DEVICE_MAPPING_INFO
        )
    {
        return None;
    }
    if top.len() < 4 {
        return None;
    }
    if !is_os_event {
        let class = if escape == esc::RM_ALLOC && top.len() >= 16 {
            rd(top, 12)
        } else {
            0
        };
        if !matches!(
            esc::route(escape, top.len(), control_node, class),
            esc::Route::Accept { .. }
        ) {
            return None;
        }
    }
    let st_off = if is_os_event {
        if top.len() == event::ESCAPE_BYTES {
            12
        } else {
            return None;
        }
    } else {
        nv_rs_core::rmapi::node::status_offset(escape, top.len())?
    };
    let client = rd(top, 0);
    let owner_matches = node.server.client_owner(client) == Some(owner);
    let is_owner_root_free =
        escape == esc::RM_FREE && owner_matches && top.len() >= 12 && rd(top, 8) == client;
    let same_pid_os_event = is_os_event
        && caller_pid != 0
        && node.server.client_pid(client) == Some(caller_pid);
    let client_blocked = !is_owner_root_free
        && is_client_teardown_only(node, client)
        && (owner_matches
            || same_pid_os_event
            || find_root_by_client(client).is_some_and(|r| r.owner == owner)
            || unsafe { nv_rs_os_capable_admin() });
    let dup_src_blocked = escape == esc::RM_DUP_OBJECT
        && top.len() >= 16
        && is_client_teardown_only(node, rd(top, 12));
    if client_blocked || dup_src_blocked {
        Some((st_off, ST_INVALID_STATE))
    } else {
        None
    }
}

/// Rejects an escape targeting a teardown-only (unconfirmed or DMA-quarantined) client by writing
/// `ST_INVALID_STATE` into `top` and returning `true`. Fast-paths to `false` when no unconfirmed
/// root or host teardown-only client exists.
#[inline(never)]
pub(crate) fn reject_teardown_only(
    node: &Node,
    owner: u64,
    caller_pid: u32,
    control_node: bool,
    escape: u32,
    top: &mut [u8],
) -> bool {
    if !has_any_unconfirmed_root()
        && !node.server.has_any_teardown_only_client()
        && !crate::rmapi_node::any_gpu_dma_quarantined()
    {
        return false;
    }
    if let Some((st_off, st)) =
        teardown_only_client_status(node, owner, caller_pid, control_node, escape, top)
    {
        wr(top, st_off, st);
        true
    } else {
        false
    }
}

/// Before native execution: a control aimed at a mirrored object goes to GSP-RM, or is answered here when it is the
/// kernel side's own. `Some(ioctl result)` when handled. Also enforces teardown-only gating while any unconfirmed or
/// DMA-quarantined client root remains live.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn pre(
    node: &mut Node,
    engine: &mut dyn Engine,
    owner: u64,
    control_node: bool,
    escape: u32,
    top: &mut [u8],
    params: &mut [u8],
    nested: &mut [u8],
) -> Option<i32> {
    clear_pre_unmapped_dma();
    if reject_teardown_only(node, owner, 0, control_node, escape, top) {
        return Some(0);
    }
    if escape == 0x29 {
        // Validate exact RM_FREE size (16 bytes) and node kind (control node) BEFORE any
        // firmware RPC, mirror drop, or local teardown so invalid/oversized requests fall
        // through to Node::execute_full -> EINVAL with firmware and host state intact.
        if !matches!(
            nv_rs_core::rmapi::escape::route(escape, top.len(), control_node, 0),
            nv_rs_core::rmapi::escape::Route::Accept { .. }
        ) {
            return None;
        }
        // NVOS00: hRoot, hObjectParent, hObjectOld, status
        let (client, parent, object) = (rd(top, 0), rd(top, 4), rd(top, 8));
        // Only handle host-only modeset ContextDma objects here (objects that have no
        // GSP mirror and no `node.classes` entry). For mirrored or `node.classes` objects
        // (including backing memory and devices), defer modeset cleanup and display instmem
        // unbinding to `post` so a rejected free leaves live bindings intact.
        let caller_owns_client = node.server.client_owner(client) == Some(owner)
            || find_root_by_client(client).is_some_and(|r| r.owner == owner);
        if object != client
            && caller_owns_client
            && find(client, object).is_none()
            && node.classes.find(client, object).is_none()
            && remove_host_only_modeset_ctx(client, object)
        {
            if let Some(root) = find_root_by_client(client) {
                if let Some(g) = ga10x::get(root.gpu) {
                    disp_instmem_unbind_all(g, client, object);
                }
            }
            wr(top, 12, 0);
            return Some(0);
        }
        // Free GSP-mirrored clients and objects in GSP-RM BEFORE `Node::execute_full` unmaps GPU
        // VA page tables and IOMMU-unmaps / frees sysmem allocations, matching stock
        // `ogkm-620.73.04` (`kernel_channel.c:1303` / `alloc_free.c:1003`) so channels are
        // preempted and stopped while all DMA mappings remain valid.
        if node.server.client_owner(client) == Some(owner) {
            if object == client {
                if crate::rmapi_node::is_client_dma_quarantined(node, client) {
                    let _ = node.server.mark_client_teardown_only(client);
                    wr(top, 12, ST_INVALID_STATE);
                    return Some(0);
                }
                if find_root_by_client(client).is_some() {
                    if let Err(st) = free_client_inner(&mut node.gpu_nice, client, false) {
                        // Latch teardown-only on the host client too so a subsequent clean stop
                        // that erases the last firmware mirror cannot reopen ordinary ops while
                        // the host client remains alive.
                        let _ = node.server.mark_client_teardown_only(client);
                        wr(top, 12, st);
                        return Some(0);
                    }
                }
                return None;
            }
            if is_client_teardown_only(node, client) {
                wr(top, 12, ST_INVALID_STATE);
                return Some(0);
            }
            if let Some(m) = find(client, object) {
                if let Some(st) = pre_free_mirrored_object(node, client, parent, object, m) {
                    wr(top, 12, st);
                    return Some(0);
                }
                return None;
            }
        }
        if object != client && find(client, object).is_none() {
            if let Some(st) = free_memory_users(&mut node.gpu_nice, client, owner, object) {
                wr(top, 12, st);
                return Some(0);
            }
            if let Some(st) = pre_free_virtual_sparse(node, client, parent, object, owner) {
                wr(top, 12, st);
                return Some(0);
            }
        }
        free_channel_groups_first(
            node,
            engine,
            Some(owner),
            client,
            object,
            &mut FailedGpus::default(),
        );
        return None;
    }
    if escape == 0x58 && top.len() >= 0x30 {
        if let Some(st) = pre_unmap_memory_dma(node, owner, top) {
            wr(top, 0x28, st);
            return Some(0);
        }
        return None;
    }
    if escape == 0x59 && top.len() >= 0x10 {
        // NV_ESC_RM_BIND_CONTEXT_DMA (NVOS49): +0x00 hClient, +0x04 hChannel, +0x08 hCtxDma, +0x0c status.
        // Intercept here for host-side `0x0002` ContextDma on live GSP-RM GPUs because NvDisplay
        // channels are stored as `Kind::Memory` in `Node` (not `Kind::Channel`), so letting
        // `Node::execute_full` run first would fail with `NV_ERR_INVALID_OBJECT_HANDLE` (0x22)
        // before `post_bind_ctxdma` ever runs.
        let (h_client, h_channel, h_ctxdma) = (rd(top, 0), rd(top, 4), rd(top, 8));
        if h_channel != 0 {
            if let Some(en) = node.classes.find(h_client, h_ctxdma) {
                if en.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma
                    && find_root(en.gpu_id, h_client).is_some_and(|r| r.owner == owner)
                    && disp_channel_num(node, h_client, h_channel).is_some()
                {
                    if let Some(g) = ga10x::get(en.gpu_id) {
                        let st =
                            disp_instmem_bind(g, node, en.gpu_id, h_client, h_ctxdma, h_channel);
                        wr(top, 0x0c, st);
                        return Some(0);
                    }
                }
            }
        }
        return None;
    }
    if escape != 0x2a || top.len() < 32 {
        return None;
    }
    let (client, object, cmd) = (rd(top, 0), rd(top, 4), rd(top, 8));
    // Host-side Display Context DMA instance memory controls (580.196.07
    // `ctxdmaCtrlCmd{Bind,Unbind,Update}Contextdma_IMPL` -> `instmem{Bind,Unbind,Update}ContextDma_IMPL`):
    // `0x0002` (`NV01_CONTEXT_DMA`) lives 100% host-side in open-RM and is not mirrored on GSP-RM.
    if matches!(cmd, 0x0002_0101..=0x0002_0103) {
        if let Some(en) = node.classes.find(client, object) {
            if en.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma
                && find_root(en.gpu_id, client).is_some_and(|r| r.owner == owner)
            {
                if let Some(g) = ga10x::get(en.gpu_id) {
                    let st = match cmd {
                        0x0002_0102 if params.len() >= 4 => {
                            disp_instmem_bind(g, node, en.gpu_id, client, object, rd(params, 0))
                        }
                        0x0002_0103 if params.len() >= 4 => {
                            disp_instmem_unbind(g, node, client, object, rd(params, 0))
                        }
                        0x0002_0101 if owner != KERNEL_MODESET_OWNER => ST_INSUFFICIENT_PERMISSIONS,
                        0x0002_0101 if params.len() >= 36 => {
                            disp_instmem_update(g, client, object, params)
                        }
                        _ => ST_INVALID_ARGUMENT,
                    };
                    wr(top, 28, st);
                    return Some(0);
                }
            }
        }
    }
    // Host-side `NV_MEMORY_MAPPER` (`0x00fe`, 580.196.07 `memmapperCtrlCmdSubmitOperations_IMPL`
    // `0x00fe_0101` and `memmapperCtrlCmdResizeQueue_IMPL` `0x00fe_0102`): executes batched
    // sparse MAP/UNMAP + `0x00da` semaphore wait/signal operations against GA10x page tables.
    if matches!(cmd, 0x00fe_0101 | 0x00fe_0102) {
        if let Some(st) = handle_mem_mapper_ctrl(node, engine, owner, client, object, cmd, params) {
            wr(top, 28, st);
            return Some(0);
        }
    }
    // RM User Shared Data: `0xde` objects are nvdriver's (they map the GPU's buffer), their controls the kernel-side
    // RM's (`rmapi::rusd`)
    if matches!(
        cmd,
        rusd::CMD_REQUEST_DATA_POLL | rusd::CMD_REQUEST_POLL_INTERVAL
    ) {
        if let Some(st) = rusd_control(node, owner, client, object, cmd, params) {
            wr(top, 28, st);
            return Some(0);
        }
    }
    let m = find(client, object)?;
    // the caller must own the client (nvdriver's server answers otherwise)
    if find_root(m.gpu, client).is_none_or(|r| r.owner != owner) {
        trace(
            b"control on another file's client: nvdriver's (object, command)\0",
            object,
            cmd,
            0,
            0,
        );
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    // Opt-in: ignore CUDA Force-P2 memory downclock (`NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL`,
    // `0x0080_1909`) so GDDR6/GDDR6X cards stay at full P0 memory clocks during CUDA compute.
    let mut cuda_limit_rollback: Option<(usize, u32)> = None;
    if cmd == 0x0080_1909 && m.is_device() && params.len() == 1 {
        if disable_cuda_p2() {
            wr(top, 28, 0);
            return Some(0);
        }
        // `kperfCudaLimitCtrlCmdSetControl` (`kern_cuda_limit.c:116-136`): refcounts
        // `nCudaLimitRefCnt` on `Device` and skips the GSP-RM RPC unless `0 <-> 1`.
        if let Some(slot) = find_slot(client, object) {
            if !table()[slot].cuda_limit_desynced {
                let prev = table()[slot].cuda_limit_refcnt;
                let next = if params[0] != 0 {
                    prev.saturating_add(1)
                } else if prev > 0 {
                    prev - 1
                } else {
                    wr(top, 28, nv_rs_core::rmapi::status::INVALID_REQUEST.0);
                    return Some(0);
                };
                table()[slot].cuda_limit_refcnt = next;
                if (prev != 0) == (next != 0) {
                    wr(top, 28, 0);
                    return Some(0);
                }
                cuda_limit_rollback = Some((slot, prev));
            }
        }
    }
    // Consume any host-tracked NVENC overflow lock (`0x2080_8164`, kind 0) before forwarding
    // release to GSP-RM so GSP-RM's slot count stays balanced.
    if cmd == 0x2080_8164
        && m.class == 0x2080
        && params.len() == 4
        && rd(params, 0) == 0
        && g.release_nvenc_overflow(client, object)
    {
        wr(top, 28, 0);
        return Some(0);
    }
    // the host-only controls below (`gsp_host_side_control`) stay on nvdriver's host Node on the GMCAPI path too:
    // 0x2080_8165 has bit 15 set, so the GSS-legacy rule of `pass_through_gmc` would otherwise send it to GSP-RM
    if g.gmc() && !nv_rs_core::rmapi::server::gsp_host_side_control(cmd) {
        if let Some(mut st) = pass_through_gmc(g, m.class, client, object, cmd, params) {
            if st == 0x69 && try_unlock_nvenc_acquire(g, m.class, client, object, cmd, params) {
                st = 0;
            }
            wr(top, 28, st);
            return Some(0);
        }
    }
    // Deprecated v1 NV2080_CTRL_CMD_FB_GET_INFO (0x2080_1301): not in NVOC_EXPORTED_METHOD_DEF;
    // translate its nested { index, data } list through GSP-RM 0x2080_1303 (FB_GET_INFO_V2)
    // and patch client-VRAM heap accounting identically to V2.
    if cmd == 0x2080_1301 && m.class == 0x2080 && params.len() == 16 {
        return fb_get_info_v1_gsp(g, node, m.gpu, client, object, top, params, nested);
    }
    // Deprecated v1 NV0080_CTRL_CMD_GPU_GET_CLASSLIST (0x0080_0201): its classList pointer
    // lives in `nested`; translate through GSP-RM 0x0080_0292 (GET_CLASSLIST_V2) so
    // stock nvidia-modeset.ko and userspace see real Turing–Blackwell display & 3D classes.
    if cmd == 0x0080_0201 && m.is_device() && params.len() >= 16 {
        return class_list_v1_gsp(g, client, object, top, params, nested);
    }
    // Deprecated v1 GET_CAPS pointer controls on Device (0x80): NEVER forward raw user pointers
    // into GSP-RM (which would panic GSP RISC-V); translate through their inline V2 counterparts.
    if m.is_device()
        && params.len() == 16
        && matches!(cmd, 0x0080_1102 | 0x0080_1301 | 0x0080_1701 | 0x0080_1b01)
    {
        return dev_get_caps_v1_gsp(g, client, object, cmd, top, params, nested);
    }
    // Deprecated v1 NV0080_CTRL_CMD_GR_GET_INFO (0x0080_1104): translate through GSP-RM
    // 0x2080_1228 (GR_GET_INFO_V2) on the client's subdevice (or internal subdevice).
    if cmd == 0x0080_1104 && m.is_device() && params.len() == 16 {
        let (sc, so) = match subdevice_of(client, m.gpu) {
            Some(sub) => (client, sub),
            None => (g.mem.info.client, g.mem.info.subdevice),
        };
        return dev_gr_get_info_v1_gsp(g, sc, so, top, params, nested);
    }
    // Deprecated v1 NV2080_CTRL_CMD_GPU_GET_ENGINES (0x2080_0123): translate through GSP-RM
    // 0x2080_0170 (GPU_GET_ENGINES_V2) + kernel_view filtering.
    if cmd == 0x2080_0123 && m.class == 0x2080 && params.len() == 16 {
        return gpu_get_engines_v1_gsp(g, client, object, top, params, nested);
    }
    // Deprecated v1 NV2080_CTRL_CMD_BUS_GET_INFO (0x2080_1802): translate through GSP-RM
    // 0x2080_1823 (BUS_GET_INFO_V2, 420 B); required by stock nvidia-modeset.ko on GA102.
    if cmd == 0x2080_1802 && m.class == 0x2080 && params.len() == 16 {
        return bus_get_info_v1_gsp(g, client, object, top, params, nested);
    }
    // Belt-and-suspenders: never send remaining v1 pointer controls raw to GSP-RM even when
    // `nested` is empty (e.g. null-pointer / zero-count probe). Also keep host-only `_nv057857rm`
    // (`0x2080_8165`) on host `Node` so GSP-RM does not log spurious `0x57` refusals.
    // NV0080_CTRL_CMD_HOST_GET_CAPS_V2 (`0x0080_1402`, flags 0x518: not ROUTE_TO_PHYSICAL) is the CPU-RM's own
    // (`deviceCtrlCmdHostGetCapsV2_IMPL` -> `kbusGetDeviceCaps`, identical in 580 and 615): the host bridge and the
    // chipset's IO coherence, which GSP-RM does not see (it set EXPLICIT_CACHE_FLUSH_REQD, trial 615-9); nvdriver's
    // native `providers::kernel_bus::host_caps` answers, as for the v1 form.
    // `0x2080_183c` (BUS_GET_PCI_INFO_V2) is newer than the 580.178.04 export table; it has a
    // synthetic descriptor for the pre-GSP path only, so keep it on host `Node` here as before.
    // CPU-RM's compute policy query (`0x2080_0195`) stays here too: GSP-RM refuses it with
    // `0x57`, and cuInit then returns 100.
    if nv_rs_core::rmapi::server::gsp_host_side_control(cmd) {
        return None;
    }
    let kernel_caller = owner == KERNEL_MODESET_OWNER;
    let has_nice_cap = unsafe { nv_rs_os_capable_admin() || nv_rs_os_capable_nice() };
    let allow_nice_boost = matches!(cmd, 0xa06c_0107 | 0xa06f_0109)
        && (has_nice_cap
            || (node.gpu_nice.config().desktop_boost
                && params.len() >= 4
                && rd(params, 0) == 2
                && crate::rmapi_node::on_can_unpriv_high_interleave(&node.gpu_nice)));
    if let Err(st) = validate(cmd, params.len(), kernel_caller, allow_nice_boost) {
        if st == ST_NOT_SUPPORTED && nv_rs_core::rmapi::server::control_info(cmd).is_none() {
            trace(
                b"control unknown to the tables: nvdriver's (object, command)\0",
                object,
                cmd,
                0,
                0,
            );
            return None; // a command the tables do not know: nvdriver's own answer
        }
        wr(top, 28, st);
        trace(
            b"control refused (object, command, status)\0",
            object,
            cmd,
            st,
            0,
        );
        return Some(0);
    }
    match cmd {
        // NV2080_CTRL_CMD_RUSD_GET_SUPPORTED_FEATURES (flags 0x10b, not ROUTE_TO_PHYSICAL): the kernel-side RM's
        // `subdeviceCtrlCmdRusdGetSupportedFeatures_IMPL`, NON_POLLING | POLLING for a bare-metal GSP client. Answered
        // where the GPU has a buffer; GSP-RM's own answer describes GSP-RM, not the client side. A buffer GSP-RM did
        // not take (INIT_USER_SHARED_DATA failed) is never written: no feature then, so readers use the controls.
        c if c == rusd::cmd_get_supported_features()
            && g.gmc()
            && m.class == 0x2080
            && node.classes.rusd.buffer(m.gpu).is_some() =>
        {
            let features = if g.rusd_linked {
                rusd::FEATURES_GSP_CLIENT
            } else {
                0
            };
            wr(params, 0, features);
            wr(top, 28, 0);
            return Some(0);
        }
        // NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES (4 B): `deviceCtrlCmdGpuGetNumSubdevices_IMPL`
        // (`ogkm-620.73.04/.../device_ctrl.c:99-108`, flags 0x40b, no ROUTE_TO_PHYSICAL): always 1.
        0x0080_0280 if m.class == 0x80 && params.len() >= 4 => {
            wr(params, 0, 1);
            wr(top, 28, 0);
            return Some(0);
        }
        // NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 under 615: CPU-RM's own answer from its class database (stock does not
        // ask GSP-RM, whose list differs: `nv_rs_core::gpu::class_list_gmc`)
        0x0080_0292 if g.gmc() && m.is_device() => {
            if let Some(st) = class_list_gmc(g, params) {
                wr(top, 28, st);
                trace(
                    b"kernel-side: class list of the profile (count, status)\0",
                    rd(params, 0),
                    st,
                    0,
                    0,
                );
                return Some(0);
            }
        }
        // NV2080_CTRL_CMD_GPU_GET_PIDS, NV2080_CTRL_CMD_GPU_GET_PID_INFO (NVML's process list): the kernel side's own.
        // GSP-RM knows no processes and answers NOT_SUPPORTED.
        pi::CMD_GET_PIDS if m.class == 0x2080 => {
            let (id_type, id) = (rd(params, 0), rd(params, 4));
            let st = get_pids(node, m.gpu, params);
            wr(top, 28, st);
            trace(
                b"kernel-side: GET_PIDS (idType, id, processes, status)\0",
                id_type,
                id,
                rd(params, 8),
                st,
            );
            return Some(0);
        }
        pi::CMD_GET_PID_INFO if m.class == 0x2080 => {
            let st = get_pid_info(node, m.gpu, params);
            wr(top, 28, st);
            trace(
                b"kernel-side: GET_PID_INFO (entries, first pid, its result, status)\0",
                rd(params, 0),
                rd(params, 8),
                rd(params, 16),
                st,
            );
            return Some(0);
        }
        // NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN
        0xc36f_0108 if is_gsp_channel_class(m.class) && params.len() >= 4 => {
            if let Some(token) = objs::work_submit_token(g, client, object) {
                wr(params, 0, token);
                wr(top, 28, 0);
                trace(
                    b"kernel-side: work submit token (channel, token)\0",
                    object,
                    token,
                    0,
                    0,
                );
                return Some(0);
            }
            trace(
                b"kernel-side: no work submit token (channel)\0",
                object,
                0,
                0,
                0,
            );
        }
        // NVC36F_CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX (`0xc36f_010a`, 4 B):
        // host-side on GSP-RM (`kchannelCtrlCmdGpfifoSetWorkSubmitTokenNotifIndex_IMPL`).
        0xc36f_010a if is_gsp_channel_class(m.class) && params.len() >= 4 => {
            let idx = rd(params, 0);
            let st = objs::set_work_submit_token_notif_index(g, client, object, idx);
            wr(top, 28, st);
            trace(
                b"kernel-side: set work submit token notif index (channel, index, status)\0",
                object,
                idx,
                st,
                0,
            );
            return Some(0);
        }
        // NV906F_CTRL_CMD_GET_CLASS_ENGINEID (16 bytes): `kchannelCtrlCmdGetClassEngineid_IMPL`
        // (`kernel_channel.c:2946-2995`) + `kchannelGetClassEngineID_GM107`.
        0x906f_0101 if is_gsp_channel_class(m.class) && params.len() >= 16 => {
            let h_obj = rd(params, 0);
            if h_obj == 0 {
                wr(top, 28, nv_rs_core::rmapi::status::OBJECT_NOT_FOUND.0);
                return Some(0);
            }
            if h_obj == client {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let Some(child) = find(client, h_obj) else {
                wr(top, 28, nv_rs_core::rmapi::status::OBJECT_NOT_FOUND.0);
                return Some(0);
            };
            if child.parent != object {
                wr(top, 28, nv_rs_core::rmapi::status::OBJECT_NOT_FOUND.0);
                return Some(0);
            }
            if child.class != 0x9072 {
                let eff_engine_id = if child.engine_id != 0 {
                    child.engine_id
                } else {
                    let parent_engine = objs::channel_engine(g, client, object).unwrap_or(0);
                    let cached = if parent_engine != 0 {
                        descendant_engine_cache_get(
                            m.gpu,
                            child.class,
                            parent_engine,
                            child.descendant_alloc_key,
                        )
                    } else {
                        0
                    };
                    if cached != 0
                        && let Some(c_slot) = find_slot(client, h_obj)
                    {
                        table()[c_slot].engine_id = cached;
                    }
                    cached
                };
                if eff_engine_id != 0 {
                    write_class_engine_id(params, h_obj, child.class, eff_engine_id);
                    wr(top, 28, 0);
                    return Some(0);
                }
            }
        }
        // NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO (4 B): `subdeviceCtrlCmdGpuGetSimulationInfo_IMPL`
        // (`ogkm-620.73.04/.../subdevice_ctrl_gpu_kernel.c:1393-1413`, flags 0x40b): always NONE (0) on silicon.
        0x2080_0119 if m.class == 0x2080 && params.len() >= 4 => {
            wr(params, 0, 0);
            wr(top, 28, 0);
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_ID (4 bytes): `subdeviceCtrlCmdGpuGetId_IMPL` returns `gpuId`.
        0x2080_0142 if m.class == 0x2080 && params.len() >= 4 => {
            wr(params, 0, g.gpu_id);
            wr(top, 28, 0);
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_COMPUTE_MODE_RESERVATION_STATE (4 bytes): 1 = idle, 2 = reserved.
        0x2080_0128 if m.class == 0x2080 && params.len() >= 4 => {
            wr(
                params,
                0,
                if g.compute_mode_res_client == 0 { 1 } else { 2 },
            );
            wr(top, 28, 0);
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION (0 bytes):
        // `subdeviceCtrlCmdGpuAcquireComputeModeReservation_IMPL` (`subdevice_ctrl_gpu_kernel.c:2190-2257`).
        0x2080_0145 if m.class == 0x2080 => {
            let st = match g.compute_mode_rules {
                0 => {
                    g.compute_mode_res_client = client;
                    0
                }
                1 | 3 if g.compute_mode_res_client == 0 => {
                    g.compute_mode_res_client = client;
                    0
                }
                _ => nv_rs_core::rmapi::status::STATE_IN_USE.0,
            };
            wr(top, 28, st);
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_RELEASE_COMPUTE_MODE_RESERVATION (0 bytes):
        // `subdeviceReleaseComputeModeReservation_IMPL` (`subdevice.c:450-478`).
        0x2080_0146 if m.class == 0x2080 => {
            let st = if g.compute_mode_res_client == client {
                g.compute_mode_res_client = 0;
                0
            } else {
                nv_rs_core::rmapi::status::STATE_IN_USE.0
            };
            wr(top, 28, st);
            return Some(0);
        }
        // NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST: the ChIDs of the listed channels (nvdriver's adapter gives the handle
        // list as nested words and takes the ChIDs back in place); GA10x channels are the kernel side's
        0x0080_170d if m.is_device() && params.len() >= 4 => {
            let count = rd(params, 0) as usize;
            if count == 0 || nested.len() < count * 4 {
                trace(
                    b"channel list: no nested handles (count, nested bytes)\0",
                    count as u32,
                    nested.len() as u32,
                    0,
                    0,
                );
                return None;
            }
            for i in 0..count {
                let h = rd(nested, 4 * i);
                wr(
                    nested,
                    4 * i,
                    objs::channel_chid(g, client, h).unwrap_or(u32::MAX),
                );
            }
            wr(top, 28, 0);
            trace(
                b"kernel-side: channel list (count, first ChID)\0",
                count as u32,
                rd(nested, 0),
                0,
                0,
            );
            return Some(0);
        }
        // NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE: the sum of the channel's context buffers
        0x2080_1218 if params.len() >= 16 => {
            let (mut ids, mut pa, mut size) = ([0u32; 12], [0u64; 12], [0u64; 12]);
            if let Some((_, _, n)) =
                objs::channel_info(g, client, rd(params, 0), &mut ids, &mut pa, &mut size)
            {
                let total: u64 = size[..n].iter().sum();
                wr(params, 8, total as u32);
                wr(params, 12, (total >> 32) as u32);
                wr(top, 28, 0);
                trace(
                    b"kernel-side: context buffer size (channel, bytes)\0",
                    rd(params, 0),
                    total as u32,
                    0,
                    0,
                );
                return Some(0);
            }
        }
        // NV2080_CTRL_CMD_CE_GET_CAPS_V2 (0x20802a03, 8 B: ceEngineType at +0, capsTbl[4] at +4):
        // GSP-RM serves CE_GET_ALL_CAPS (0x20802a0a, 136 B); translate through it + objs::kernel_view
        // so exposed CEs report exact 580.178.04 `subdeviceCtrlCmdCeGetCapsV2_IMPL` caps.
        0x2080_2a03 if m.class == 0x2080 && params.len() >= 6 => {
            return ce_get_caps_v2_gsp(g, client, object, top, params);
        }
        // Host-side Display Context DMA instance memory controls (580.178.04
        // `ctxdmaCtrlCmd{Bind,Unbind,Update}Contextdma_IMPL` -> `instmem{Bind,Unbind,Update}ContextDma_IMPL`):
        // GSP-RM does not own the 64 KiB display instance memory hash table (`0x2080_0a49`).
        0x0002_0102 if m.class == 0x0002 && params.len() >= 4 => {
            let h_channel = rd(params, 0);
            let st = disp_instmem_bind(g, node, m.gpu, client, object, h_channel);
            wr(top, 28, st);
            return Some(0);
        }
        0x0002_0103 if m.class == 0x0002 && params.len() >= 4 => {
            let h_channel = rd(params, 0);
            let st = disp_instmem_unbind(g, node, client, object, h_channel);
            wr(top, 28, st);
            return Some(0);
        }
        0x0002_0101 if m.class == 0x0002 && params.len() >= 36 => {
            let st = disp_instmem_update(g, client, object, params);
            wr(top, 28, st);
            return Some(0);
        }
        // Host-side OS_UNIX controls (580.178.04 `subdeviceCtrlCmdOsUnix*` / `deviceCtrlCmdOsUnix*`):
        // never handled by GSP-RM; answer directly on the host matching exact 580.178.04 status rules.
        0x2080_3d01 | 0x2080_3d02 if params.len() >= 4 => {
            let st = if matches!(rd(params, 0), 1 | 2) {
                0
            } else {
                ST_INVALID_ARGUMENT
            };
            wr(top, 28, st);
            return Some(0);
        }
        0x2080_3d03 | 0x2080_3d07 => {
            wr(top, 28, 0);
            return Some(0);
        }
        0x2080_3d08 if !params.is_empty() => {
            params[0] = 0;
            wr(top, 28, 0);
            return Some(0);
        }
        0x0080_1e01 if params.len() >= 4 => {
            let st = if matches!(rd(params, 0), 1..=3) {
                0
            } else {
                ST_INVALID_ARGUMENT
            };
            wr(top, 28, st);
            return Some(0);
        }
        0x0080_1e02 if params.len() >= 32 => {
            for b in params.iter_mut().take(32) {
                *b = 0;
            }
            wr(top, 28, 0);
            return Some(0);
        }
        // Host-side KernelWatchdog controls (`ogkm-620.73.04/src/nvidia/src/kernel/gpu/gr/kernel_watchdog.c:245-569`,
        // `kernel_watchdog_ctrl.c:89-160`, `g_subdevice_nvoc.c:11648-11746`): flags 0x8/0x18/0x118 (no ROUTE_TO_PHYSICAL);
        // handled 100% by CPU-RM `ControlNode`, never forwarded to GSP-RM.
        cmd if m.class == 0x2080 && is_host_watchdog_control(cmd) => {
            return None;
        }
        // NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION (20 B: event @ +0, action @ +4):
        // when `event` is a host-side non-stall engine notifier (`NV01_EVENT_NONSTALL_INTR`,
        // `eventConstruct_IMPL` `0x327d50`), handle locally without forwarding to GSP-RM
        // (which has no mirror of non-stall subdevice events and would return `0x40`).
        0x2080_0301 if m.class == 0x2080 && params.len() >= 8 => {
            let ev_idx = rd(params, 0);
            let action = rd(params, 4);
            if nv_rs_core::rmapi::event::nonstall_engine_exists(ev_idx)
                && node.classes.events.events.iter().flatten().any(|e| {
                    e.nonstall
                        && e.client == client
                        && e.source == object
                        && (e.notify_index & 0xffff) == ev_idx
                })
            {
                let st = if action <= 2 {
                    invalidate_fast_nonstall_table();
                    set_nonstall_action(client, object, ev_idx, action);
                    sync_fast_nonstall_table(node);
                    if action != 0 {
                        crate::ga10x_events::arm(g);
                    }
                    0
                } else {
                    ST_INVALID_ARGUMENT
                };
                wr(top, 28, st);
                return Some(0);
            }
        }
        // NV2080_CTRL_CMD_EVENT_SET_TRIGGER_FIFO (4 B: hEvent @ +0): 100% host-side in 580.196.07
        // (`subdeviceCtrlCmdEventSetTriggerFifo_IMPL` `0x2c2320` -> `engineNonStallIntrNotifyEvent`
        // for `MC_ENGINE_IDX_FIFO` / `NV2080_NOTIFIERS_FIFO_EVENT_MTHD = 35`), avoiding ~110 GSP-RM
        // RPCs/sec during Vulkan gameplay.
        0x2080_0308 if m.class == 0x2080 && params.len() >= 4 => {
            let h_event = rd(params, 0);
            let events = &node.classes.events;
            let mut kcb_ring_full = false;
            for e in events.events.iter().flatten() {
                if !e.nonstall || e.gpu_id != m.gpu {
                    continue;
                }
                if (e.notify_index & 0xffff) != 35 {
                    continue;
                }
                if h_event != 0 && (e.client != client || e.handle != h_event) {
                    continue;
                }
                if e.callback_fn != 0 {
                    let cb = crate::ga10x_events::PendingKernelCb {
                        client: e.client,
                        class: e.class,
                        h_event: e.handle,
                        data: 0,
                        status: 0,
                        callback_fn: e.callback_fn,
                        callback_arg: e.callback_arg,
                        ev_data: [0, 0],
                        ev_data_words: 0,
                    };
                    let _ = queue_or_defer_kcb(g, m.gpu, cb, &mut kcb_ring_full);
                } else if let Some(os) = events.os.iter().flatten().find(|o| o.serial == e.record) {
                    unsafe { nv_rs_rmapi_file_post(os.file) };
                }
            }
            if kcb_ring_full {
                unsafe extern "C" {
                    fn nv_rs_rmapi_engine_events_later();
                }
                unsafe { nv_rs_rmapi_engine_events_later() };
            }
            wr(top, 28, 0);
            return Some(0);
        }
        // NV2080_CTRL_CMD_FB_GET_INFO_V2 (`0x2080_1303`): when every requested index is a host-
        // managed VRAM heap metric (`0x09` HEAP_SIZE, `0x12` LARGEST_FREE_REGION, `0x16` HEAP_FREE),
        // answer directly on the host without a GSP-RM RPC.
        0x2080_1303 if m.class == 0x2080 && params.len() >= 4 => {
            let count = rd(params, 0) as usize;
            if count > 0
                && count <= 128
                && params.len() >= 4 + count * 8
                && (0..count).all(|i| matches!(rd(params, 4 + i * 8), 0x09 | 0x12 | 0x16))
            {
                let st = patch_fb_info_v2_heap(g, node, m.gpu, params)
                    .err()
                    .unwrap_or(0);
                wr(top, 28, st);
                return Some(0);
            }
        }
        // NV2080_CTRL_CMD_TIMER_GET_TIME (16 B: u64 time_nsec @ +0): host-side BAR0 PTIMER read
        // (`subdeviceCtrlCmdTimerGetTime_IMPL` -> `tmrGetCurrentTime_IMPL`), avoiding GSP-RM RPCs.
        0x2080_0401 if params.len() >= 8 => {
            let t = objs::ptimer(g);
            let _ = fw::wr64(params, 0, t);
            wr(top, 28, 0);
            return Some(0);
        }
        // NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO: GSP-RM cannot read the CPU's clocks
        0x2080_0406 => {
            if let Some(st) = objs::time_correlation(g, params) {
                wr(top, 28, st);
                return Some(0);
            }
        }
        // NV2080_CTRL_CMD_PERF_BOOST (0x2080200a): CPU-RM control (no ROUTE_TO_PHYSICAL flag).
        // OpenRM's `kperfBoostSet_IMPL` translates it to `INTERNAL_PERF_BOOST_SET_2X` (0x20800a9a)
        // on the caller's own (client, subdevice) so GSP-RM tracks per-client boosts independently.
        // Return GSP-RM's status directly rather than falling back to the software no-op stub.
        fw::CMD_PERF_BOOST if m.class == 0x2080 => {
            let req = scratch(fw::LEN_INTERNAL_PERF_BOOST_SET_2X);
            let (flags, duration) = match fw::translate_perf_boost_2x(params, req) {
                Ok(v) => v,
                Err(st) => {
                    wr(top, 28, st);
                    return Some(0);
                }
            };
            let r = g.rm_control(client, object, fw::CMD_INTERNAL_PERF_BOOST_SET_2X, req);
            let st = status(r);
            trace(
                b"control PERF_BOOST -> 0x20800a9a (object, flags, duration, status)\0",
                object,
                flags,
                duration,
                st,
            );
            wr(top, 28, st);
            return Some(0);
        }
        // NV2080_CTRL_CMD_BIOS_GET_INFO: its list is behind a user pointer (nested, up to 32 entries in v1);
        // GSP-RM gets BIOS_GET_INFO_V2 (0x20800810: count, 15 inline { index, data }; 124 bytes) in bounded
        // chunks of at most 15 entries so live VBIOS values are returned for all valid v1 list lengths.
        0x2080_0802 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 32 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let mut offset = 0usize;
            let mut final_st = 0u32;
            while offset < n {
                let chunk = (n - offset).min(15);
                let v2 = scratch(124);
                wr(v2, 0, chunk as u32);
                for i in 0..chunk {
                    wr(v2, 4 + i * 8, rd(nested, (offset + i) * 8));
                }
                if !try_get_info_cached(g, m.class, 0x2080_0810, v2) {
                    match g.rm_control_with_copyback(client, object, 0x2080_0810, v2) {
                        Ok((0, true)) => {
                            g.rm_ctrl_cache.store_info(m.class, 0x2080_0810, v2);
                        }
                        Ok((0, false)) => {
                            final_st = ST_INVALID_STATE;
                            break;
                        }
                        Ok((ST_NOT_SUPPORTED, _)) | Err(_) if offset == 0 => return None,
                        Ok((st, _)) => {
                            final_st = st;
                            break;
                        }
                        Err(_) => {
                            final_st = ST_INVALID_STATE;
                            break;
                        }
                    }
                }
                for i in 0..chunk {
                    wr(nested, (offset + i) * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
                offset += chunk;
            }
            wr(top, 28, final_st);
            trace(
                b"control BIOS_GET_INFO (object, count, status)\0",
                object,
                n as u32,
                final_st,
                0,
            );
            return Some(0);
        }
        // NV2080_CTRL_CMD_BUS_GET_INFO: its list is behind a user pointer (nested); GSP-RM gets BUS_GET_INFO_V2
        // (0x20801823: count, 52 inline { index, data }; 420 bytes) so PCIe link/bus facts come from the live GPU.
        0x2080_1802 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 52 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(420);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = info_v2(g, m.class, client, object, 0x2080_1823, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            match r {
                Ok(ST_NOT_SUPPORTED) | Err(_) => return None,
                Ok(st) => {
                    wr(top, 28, st);
                    trace(
                        b"control BUS_GET_INFO (object, count, status)\0",
                        object,
                        n as u32,
                        st,
                        0,
                    );
                    return Some(0);
                }
            }
        }
        // NV2080_CTRL_CMD_GR_GET_INFO: its list is behind a user pointer (nested); GSP-RM gets GR_GET_INFO_V2
        // (0x20801228: count, inline { index, data }, route info: [`gr_info_v2_layout`]). Under 615 the caller's list
        // is GSP-RM's (63 entries, indices 0x00..=0x3e): one RPC.
        0x2080_1201 if params.len() >= 32 && g.gmc() => {
            let n = rd(params, 0) as usize;
            let (max, route, bytes) = gr_info_v2_layout();
            if n > max || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(bytes);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            fw::copy(&mut v2[route..route + 16], &params[16..32]);
            let default_route = params[16..32].iter().all(|&b| b == 0);
            let r = gr_info_v2_cached(g, client, object, default_route, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            trace(
                b"control GR_GET_INFO (object, count, status)\0",
                object,
                n as u32,
                status(r),
                0,
            );
            return Some(0);
        }
        // Under 580 GSP-RM, R620 620.73.04 accepts up to 63 entries (indices 0x00..=0x3e); indices <= 0x39 are batched
        // to R580 GSP-RM and R620-only indices 0x3a..=0x3e are answered locally as 0.
        0x2080_1201 if params.len() >= 32 => {
            use nv_rs_core::rmapi::r620_translate as r620;
            let n = rd(params, 0) as usize;
            let plan = match r620::gr_info_plan(n, nested) {
                Ok(p) => p,
                Err(st) => {
                    wr(top, 28, st);
                    return Some(0);
                }
            };
            let total_fwd = plan.forwarded_len as usize;
            let mut start = 0usize;
            while start < total_fwd {
                let end = (start + r620::GR_INFO_MAX_580).min(total_fwd);
                let v2 = scratch(r620::SIZE_580_GR_INFO_V2);
                r620::gr_info_encode_batch(&plan, start, end, nested, &params[16..32], v2);
                // Decode only a complete 488-byte reply: `rm_control` returns `Ok(0)` without
                // replacing `v2` on a short copyback, which would decode the zeroed request.
                let r =
                    require_copyback(g.rm_control_with_copyback(client, object, 0x2080_1228, v2));
                if r != Ok(0) {
                    let st = status(r);
                    wr(top, 28, st);
                    trace(
                        b"control GR_GET_INFO (object, count, status)\0",
                        object,
                        n as u32,
                        st,
                        0,
                    );
                    return Some(0);
                }
                r620::gr_info_decode_batch(&plan, start, end, v2, nested);
                start = end;
            }
            r620::gr_info_fill_r620_only(&plan, nested);
            wr(top, 28, 0);
            trace(
                b"control GR_GET_INFO (object, count, status)\0",
                object,
                n as u32,
                0,
                0,
            );
            return Some(0);
        }
        // NV0080_CTRL_CMD_GR_GET_INFO (0x00801104): embedded user pointer `grInfoList` (16 bytes).
        // Translate to inline V2 ([`gr_info_v2_layout`]) (`0x00801110` on Device, falling back to `0x20801228` on internal Subdevice).
        0x0080_1104 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            let (max, _, bytes) = gr_info_v2_layout();
            if n == 0 || n > max || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(bytes);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let mut r = g.rm_control(client, object, 0x0080_1110, v2);
            if r == Ok(ST_NOT_SUPPORTED) {
                let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
                r = g.rm_control(ic, is, 0x2080_1228, v2);
            }
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_GR_GET_CAPS (0x00801102): embedded user pointer `capsTbl` (23 bytes).
        // Translate to inline V2 (`0x00801109` on Device, falling back to `0x20801227` on internal Subdevice).
        0x0080_1102 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n != 23 || nested.len() < 23 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(48);
            let mut r = g.rm_control(client, object, 0x0080_1109, v2);
            if r == Ok(ST_NOT_SUPPORTED) {
                let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
                r = g.rm_control(ic, is, 0x2080_1227, v2);
            }
            if r == Ok(0) {
                fw::copy(&mut nested[..23], &v2[..23]);
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_FB_GET_CAPS (0x00801301): embedded user pointer `capsTbl` (3 bytes).
        0x0080_1301 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n != 3 || nested.len() < 3 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(3);
            let r = g.rm_control(client, object, 0x0080_1307, v2);
            if r == Ok(0) {
                fw::copy(&mut nested[..3], &v2[..3]);
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_FIFO_GET_CAPS (0x00801701): embedded user pointer `capsTbl` (2 bytes).
        0x0080_1701 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n != 2 || nested.len() < 2 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(2);
            let r = g.rm_control(client, object, 0x0080_1713, v2);
            if r == Ok(0) {
                fw::copy(&mut nested[..2], &v2[..2]);
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_GPU_GET_CLASSLIST (0x00800201): embedded user pointer `classList` (u32[]).
        // When `classList == 0`, userspace is querying `numClasses` only.
        0x0080_0201 if params.len() >= 16 => {
            let ptr_is_null = rd(params, 8) == 0 && rd(params, 12) == 0;
            let cap = rd(params, 0) as usize;
            if !ptr_is_null && (cap == 0 || cap > 200 || nested.len() < cap * 4) {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(804);
            let r = class_list_v2(g, client, object, v2);
            if r == Ok(0) {
                let total = (rd(v2, 0) as usize).min(200);
                if ptr_is_null {
                    wr(params, 0, total as u32);
                } else {
                    let copy = total.min(cap);
                    fw::copy(&mut nested[..copy * 4], &v2[4..4 + copy * 4]);
                    wr(params, 0, copy as u32);
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_BUS_GET_INFO (0x20801802): embedded user pointer `busInfoList`.
        0x2080_1802 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 52 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(420);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = info_v2(g, m.class, client, object, 0x2080_1823, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_FB_GET_INFO (0x20801301): embedded user pointer `fbInfoList`.
        // Translate to inline V2 (`0x20801303`, 1028 bytes) and patch client-VRAM heap stats.
        0x2080_1301 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 128 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(1028);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = g.rm_control(client, object, 0x2080_1303, v2);
            if r == Ok(0) {
                if let Err(st) = patch_fb_info_v2_heap(g, node, m.gpu, v2) {
                    wr(top, 28, st);
                    return Some(0);
                }
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_INFO (0x20800101): embedded user pointer `gpuInfoList`.
        // Translate to inline V2 (`0x20800102`: 564 bytes on 580, 580 on 615).
        0x2080_0101 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            let bytes = gsp_param_size(0x2080_0102);
            if n == 0 || n > bytes.saturating_sub(4) / 8 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(bytes);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = info_v2(g, m.class, client, object, 0x2080_0102, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_ENGINES (0x20800123): embedded user pointer `engineList` (u32[]).
        // Translate to inline V2 (`0x20800170`, 340 bytes) + kernel_view().
        // When `engineList == 0`, userspace is querying `engineCount` only.
        0x2080_0123 if params.len() >= 16 => {
            let ptr_is_null = rd(params, 8) == 0 && rd(params, 12) == 0;
            let cap = rd(params, 0) as usize;
            if !ptr_is_null && (cap == 0 || cap > 0x54 || nested.len() < cap * 4) {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(340);
            let r = gpu_engines_v2_cached(g, client, object, v2);
            if r == Ok(0) {
                let total = (rd(v2, 0) as usize).min(0x54);
                if ptr_is_null {
                    wr(params, 0, total as u32);
                } else {
                    let copy = total.min(cap);
                    fw::copy(&mut nested[..copy * 4], &v2[4..4 + copy * 4]);
                    wr(params, 0, copy as u32);
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_ENGINE_CLASSLIST (0x20800124): embedded user pointer `classList`.
        // Never forward raw userspace pointers to GSP-RM; answer via kernel-side fallback.
        0x2080_0124 => return None,
        0xa06c_0103 if params.len() >= 8 => {
            let written_us = u64::from(rd(params, 0)) | (u64::from(rd(params, 4)) << 32);
            let p = scratch(8);
            fw::copy(p, &params[..8]);
            let reply = g.rm_control_staged(client, object, cmd, p);
            if is_ga10x_ambiguous_staged(reply) {
                node.gpu_nice.invalidate_tsg_timeslice_by_obj(client, object, Some(written_us));
            }
            let st = direct_sched_status(reply)?;
            if st == 0 {
                node.gpu_nice.reconcile_direct_timeslice_write(client, object, written_us);
                crate::rmapi_node::drain_gpu_nice_sync_node(node);
            }
            wr(top, 28, st);
            return Some(0);
        }
        // SET_INTERLEAVE_LEVEL of a group or channel:
        // - Under 580.178.04 / 615.71.09 (`interleave_table_requires_nice == true`), stock CPU-RM sends the control
        //   to GSP-RM first and returns `NV_ERR_NOT_SUPPORTED` for any non-OK RPC status
        //   (`NV_CHECK_OR_RETURN(LEVEL_INFO, status == NV_OK, NV_ERR_NOT_SUPPORTED)` in
        //   `kchangrpapiCtrlCmdSetInterleaveLevel_IMPL` / `kchannelCtrlCmdSetInterleaveLevel_IMPL`), so GSP-RM's
        //   `INVALID_ARGUMENT` for `level > 2` reaches the caller as `NOT_SUPPORTED`.
        // - Under 620.73.04+ (`interleave_table_requires_nice == false`), CPU-RM calls
        //   `kfifoValidateInterleaveLevelAccess_IMPL` (`kernel_fifo.c:4408-4449`) before the RPC — returning
        //   `NV_ERR_INVALID_ARGUMENT` for `level > 2` and `NV_ERR_INSUFFICIENT_PERMISSIONS` for `HIGH` without
        //   `RS_ACCESS_NICE` — and propagates the RPC status directly via `NV_CHECK_OK_OR_RETURN(LEVEL_INFO, status)`.
        0xa06c_0107 | 0xa06f_0109 if params.len() >= 4 => {
            let req_level = rd(params, 0);
            let table_nice = nv_rs_core::gpu_nice::interleave_table_requires_nice(cmd);
            if req_level > 2 {
                wr(
                    top,
                    28,
                    nv_rs_core::gpu_nice::interleave_invalid_level_status(table_nice).0,
                );
                return Some(0);
            }
            let can_unpriv_high = crate::rmapi_node::on_can_unpriv_high_interleave(&node.gpu_nice);
            let eff_level = crate::rmapi_node::on_interleave_request(
                &mut node.gpu_nice,
                client,
                object,
                req_level,
                has_nice_cap,
            )
            .unwrap_or(req_level);
            if !nv_rs_core::gpu_nice::interleave_level_permitted(
                table_nice,
                req_level,
                eff_level,
                has_nice_cap,
                can_unpriv_high,
            ) {
                wr(top, 28, ST_INSUFFICIENT_PERMISSIONS);
                return Some(0);
            }
            let p = scratch(4);
            wr(p, 0, eff_level);
            let eff_lvl = nv_rs_core::gpu_nice::InterleaveLevel::from_u32(eff_level);
            let r = g.rm_control_staged(client, object, cmd, p);
            if r == Ok(0) {
                if let Some(lvl) = eff_lvl {
                    node.gpu_nice
                        .reconcile_direct_interleave_write(client, object, lvl);
                }
                crate::rmapi_node::drain_gpu_nice_sync_node(node);
                wr(top, 28, 0);
            } else {
                if is_ga10x_ambiguous_staged(r) {
                    node.gpu_nice.invalidate_tsg_by_obj(client, object, eff_lvl);
                }
                wr(top, 28, interleave_staged_error_status(table_nice, r));
            }
            return Some(0);
        }
        0x2080_1210 if params.len() >= 32 => {
            let flags = rd(params, 0);
            let h_channel = rd(params, 4);
            let gfxp_mode = rd(params, 8);
            let cilp_mode = rd(params, 12);
            let p = scratch(32);
            fw::copy(p, &params[..32]);
            let reply = g.rm_control_staged(client, object, cmd, p);
            if is_ga10x_ambiguous_staged(reply) {
                use nv_rs_core::gpu_nice::ChannelModeWriteResult;
                let gfx_res = ((flags & 2) != 0).then_some(ChannelModeWriteResult::Unknown);
                let compute_res = ((flags & 1) != 0).then_some(ChannelModeWriteResult::Unknown);
                node.gpu_nice.record_channel_preempt_result(client, h_channel, gfx_res, compute_res);
            }
            let st = direct_sched_status(reply)?;
            if st == 0 {
                fw::copy(&mut params[..32], p);
                let (obs_gfx, obs_compute) =
                    nv_rs_core::gpu_nice::direct_ctxsw_preempt_observation(flags, gfxp_mode, cilp_mode);
                node.gpu_nice.observe_channel_preempt_ioctl(client, h_channel, obs_gfx, obs_compute);
            }
            wr(top, 28, st);
            return Some(0);
        }
        _ => {}
    }
    if !nested.is_empty()
        || matches!(
            cmd,
            0x0080_1102 | 0x0080_1301 | 0x0080_1401 | 0x0080_1701 | 0x0080_1801 | 0x2080_2a01
        )
    {
        trace(
            b"control with user pointers: nvdriver's (object, command)\0",
            object,
            cmd,
            0,
            0,
        );
        return None; // other controls with user pointers: nvdriver's own
    }
    // the R620 translations target 580 GSP-RM; 615 GSP-RM takes the 615 interface's own sizes
    if !g.gmc() {
        if nv_rs_core::rmapi::r620_translate::is_unsupported_r620_control_on_580(cmd, params.len())
        {
            wr(top, 28, ST_NOT_SUPPORTED);
            return Some(0);
        }
        if let Some(target_len) =
            nv_rs_core::rmapi::r620_translate::target_580_size(cmd, params.len())
        {
            return forward_r620_resized_gsp(g, client, object, cmd, target_len, top, params);
        }
    }
    if cmd == 0x2080_121b
        && m.class == 0x2080
        && tail_route_is_default(params, 20)
        && g.gr_sm_order_cached
        && params.len() == g.gr_sm_order_len as usize
    {
        fw::copy(params, &g.gr_sm_order_buf[..params.len()]);
        wr(top, 28, 0);
        return Some(0);
    }
    if cmd == 0x2080_019f && m.class == 0x2080 && skyline_cache_get(m.gpu, params) {
        wr(top, 28, 0);
        return Some(0);
    }
    if g.rm_ctrl_cache.try_get(m.class, cmd, params) {
        wr(top, 28, 0);
        return Some(0);
    }
    if try_get_info_cached(g, m.class, cmd, params) {
        if cmd == 0x2080_1303 && params.len() >= 4 {
            if let Err(st) = patch_fb_info_v2_heap(g, node, m.gpu, params) {
                wr(top, 28, st);
                return Some(0);
            }
        }
        wr(top, 28, 0);
        return Some(0);
    }
    if m.class == 0x9096
        && matches!(
            cmd,
            0x9096_0101 | 0x9096_0102 | 0x9096_0104 | 0x9096_0105
        )
    {
        g.rm_ctrl_cache.invalidate_keyed(0x9096_0107);
        g.zbc_mutated = true;
    }
    let cache_key_before = g.rm_ctrl_cache.pre_key(m.class, cmd, params);
    let r = g.rm_control_with_copyback_staged(client, object, cmd, params);
    // Remove artificial GeForce 8-session concurrent NVENC limit (`0x2080_8163`, kind 0) when
    // GSP-RM rejects session 9+ with `0x69`, preserving staged fallback for all other outcomes.
    // On `0x69`, GSP-RM does not copy the 4-byte input param back (`copied == false`), so return
    // `NV_OK` directly rather than passing `(0, false)` into `route_control_copyback`.
    if matches!(r, Ok((0x69, _)))
        && try_unlock_nvenc_acquire(g, m.class, client, object, cmd, params)
    {
        trace(
            b"control -> GSP-RM (object, command, size, status)\0",
            object,
            cmd,
            params.len() as u32,
            0,
        );
        wr(top, 28, 0);
        return Some(0);
    }
    trace(
        b"control -> GSP-RM (object, command, size, status)\0",
        object,
        cmd,
        params.len() as u32,
        err(r.map(|(st, _)| st).map_err(|(e, _)| e)),
    );
    // The info lists whose entries are completed below require a reply so the request's data fields
    // cannot be returned as GSP-RM's answer (as `info_v2`).
    if matches!(r, Ok((0, false))) && matches!(cmd, 0x2080_1823 | 0x2080_0102) {
        reconcile_cuda_limit(cuda_limit_rollback, r);
        wr(top, 28, ST_INVALID_STATE);
        return Some(0);
    }
    // Hardware PMGR power policy/monitor controls (0x2080_a610..=0x2080_a61f, excluding
    // 0x2080_a613 which can use CPU-RM's recorded live-power responder) must never fall back
    // from GSP-RM's NOT_SUPPORTED to CPU-RM's hardcoded GV100 300 W defaults.
    if matches!(r, Ok((ST_NOT_SUPPORTED, _)))
        && (0x2080_a610..=0x2080_a61f).contains(&cmd)
        && cmd != 0x2080_a613
    {
        reconcile_cuda_limit(cuda_limit_rollback, r);
        wr(top, 28, ST_NOT_SUPPORTED);
        return Some(0);
    }
    let copied_back = match fw::route_control_copyback(r, params.len()) {
        Some(Ok(copied)) => copied,
        Some(Err(st)) => {
            reconcile_cuda_limit(cuda_limit_rollback, r);
            wr(top, 28, st);
            return Some(0);
        }
        None => {
            reconcile_cuda_limit(cuda_limit_rollback, r);
            return None;
        }
    };
    if cmd == 0x2080_0130 && m.class == 0x2080 {
        sync_compute_mode_rules(g, params);
    }
    // the hwmon parsers read 580.178.04 reply layouts (0x2080a613 grew from 16916 to 79936 bytes in 615): in 615
    // mode the replies go to the caller untouched and nothing is mirrored into hwmon
    let mirror_hwmon = copied_back && !g.gmc();
    if cmd == 0x2080_0170 || cmd == 0x2080_2a0a {
        // answers NVIDIA's kernel side shapes from GSP-RM's (the engines it exposes, CE roles)
        objs::kernel_view(g, cmd, params);
    } else if cmd == 0x2080_1303 && params.len() >= 4 {
        // NV2080_CTRL_CMD_FB_GET_INFO_V2: client VRAM lives in the kernel-side heap
        // (`subdeviceCtrlCmdFbGetInfoV2_IMPL` 0x273ea0 / 0x274748), so HEAP_SIZE (0x09),
        // LARGEST_FREE_REGION_SIZE_KB (0x12), and HEAP_FREE (0x16) must come from
        // `Node`'s VRAM allocator.
        if let Err(st) = patch_fb_info_v2_heap(g, node, m.gpu, params) {
            wr(top, 28, st);
            return Some(0);
        }
    } else if cmd == 0x0080_1307 && params.len() >= 3 {
        patch_fb_caps_gsp(params);
    } else if mirror_hwmon
        && matches!(
            cmd,
            0x2080_0513 | 0x2080_8546 | 0x2080_9004 | 0x2080_a097 | 0x2080_a613 | 0x2080_a61f
        )
    {
        sync_hwmon_from_gsp_reply(node, m.gpu, cmd, params);
    }
    // Zero-extra-RPC hwmon mirroring: forward any telemetry reply already fetched by NVML
    // (only when GSP-RM actually copied reply bytes back into `params`).
    if mirror_hwmon {
        use nv_rs_core::gpu::hwmon_telemetry as ht;
        if cmd == ht::CMD_THERMAL_CHANNEL_GET_INFO {
            if let Some(ch) = ht::parse_thermal_channel_info(params) {
                g.record_hwmon_therm_ch(ch);
            }
        } else if cmd == ht::CMD_VOLT_RAILS_GET_INFO {
            if let Some((mask, idx)) = ht::parse_volt_rails_info(params) {
                g.record_hwmon_volt_rail(mask, idx);
            }
        }
        let mut sample = ht::HwmonSample::default();
        if ht::mirror_control_reply_with_volt(
            cmd,
            params,
            g.primary_hwmon_therm_ch(),
            g.primary_hwmon_volt_rail(),
            &mut sample,
        ) {
            #[cfg(not(test))]
            unsafe {
                nv_rs_hwmon_update_sample(m.gpu, &sample);
            }
            let _ = (m.gpu, sample);
        }
    }
    if copied_back {
        answer_cpu_rm_entries(g, cmd, params);
        if cmd != 0x2080_1228 || tail_route_is_default(params, 20) {
            g.rm_ctrl_cache.store_info(m.class, cmd, params);
        }
        g.rm_ctrl_cache
            .store(m.class, cmd, cache_key_before, params);
        if cmd == 0x2080_019f && m.class == 0x2080 {
            skyline_cache_put(m.gpu, params);
        }
        if cmd == 0x2080_121b
            && m.class == 0x2080
            && tail_route_is_default(params, 20)
            && params.len() <= g.gr_sm_order_buf.len()
        {
            g.gr_sm_order_len = params.len() as u16;
            fw::copy(&mut g.gr_sm_order_buf[..params.len()], params);
            g.gr_sm_order_cached = true;
        }
        if cmd == 0x906f_0101 && is_gsp_channel_class(m.class) && params.len() >= 16 {
            let h_obj = rd(params, 0);
            if let Some(c_slot) = find_slot(client, h_obj) {
                let child = table()[c_slot];
                let eid = rd(params, 12);
                if child.class != 0x9072 && rd(params, 4) == (child.class & 0xffff) && eid != 0 {
                    table()[c_slot].engine_id = eid;
                    let parent_engine = objs::channel_engine(g, client, object).unwrap_or(0);
                    if parent_engine != 0 {
                        descendant_engine_cache_put(
                            m.gpu,
                            child.class,
                            parent_engine,
                            child.descendant_alloc_key,
                            eid,
                        );
                    }
                }
            }
        }
    }
    wr(top, 28, 0);
    Some(0)
}

/// Translates R620-sized RM controls accepted by `validate()` into R580 parameter layouts
/// inside `g.scratch` before forwarding them to R580 GSP-RM (`ga10x_gsp=1`), then expands
/// the reply back into the caller's R620 buffer.
#[inline(never)]
fn forward_r620_resized_gsp(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    cmd: u32,
    target_len: usize,
    top: &mut [u8],
    params: &mut [u8],
) -> Option<i32> {
    use nv_rs_core::rmapi::r620_translate as r620;
    if cmd == r620::CMD_GPU_GET_INFO_V2 {
        let plan = match r620::gpu_info_v2_plan(params) {
            Ok(p) => p,
            Err(st) => {
                wr(top, 28, st);
                return Some(0);
            }
        };
        let total_fwd = plan.forwarded_len as usize;
        let mut start = 0usize;
        while start < total_fwd {
            let end = (start + r620::GPU_INFO_V2_MAX_580).min(total_fwd);
            let r = g.rm_control_in_scratch(client, object, cmd, target_len, |v580| {
                r620::gpu_info_v2_encode_batch(&plan, start, end, params, v580);
                Ok(())
            });
            trace(
                b"control -> GSP-RM R620->580 (object, command, size, status)\0",
                object,
                cmd,
                target_len as u32,
                err(r.map(|(st, _)| st).map_err(|(e, _)| e)),
            );
            let reply = r.map_err(|(e, published)| (e, published || start != 0));
            match fw::route_control_reply(reply)? {
                Ok(v580) => {
                    r620::gpu_info_v2_decode_batch(&plan, start, end, v580, params);
                }
                Err(st) => {
                    wr(top, 28, st);
                    return Some(0);
                }
            }
            start = end;
        }
        r620::gpu_info_v2_fill_r620_only(&plan, params);
        answer_cpu_rm_entries(g, cmd, params);
        wr(top, 28, 0);
        return Some(0);
    }

    let r = g.rm_control_in_scratch(client, object, cmd, target_len, |v580| {
        r620::encode_single_req(cmd, params, v580)
    });
    trace(
        b"control -> GSP-RM R620->580 (object, command, size, status)\0",
        object,
        cmd,
        target_len as u32,
        err(r.map(|(st, _)| st).map_err(|(e, _)| e)),
    );
    let st = match fw::route_control_reply(r) {
        Some(Ok(v580)) => match r620::decode_single_reply(cmd, v580, params) {
            Ok(()) => 0,
            Err(st) => st,
        },
        Some(Err(st)) => st,
        None => {
            // Only fall back to native handlers that explicitly understand R620 buffer layouts.
            if matches!(
                cmd,
                r620::CMD_GPU_GET_NAME_STRING | r620::CMD_GR_GET_GLOBAL_SM_ORDER
            ) {
                return None;
            }
            ST_NOT_SUPPORTED
        }
    };
    wr(top, 28, st);
    Some(0)
}

/// Translates `NV2080_CTRL_CMD_CE_GET_CAPS_V2` (`0x2080_2a03`, 8 B: `ceEngineType` at `+0`,
/// `capsTbl[4]` at `+4`) via GSP-RM `0x2080_2a0a` (`CE_GET_ALL_CAPS`, 136 B) + `objs::kernel_view`.
/// Verified against 580.178.04 `_nv057482rm`/`_nv057483rm`: COPY0..COPY9 (`9..19`) check the
/// `present` bitmask at `+0x80`; absent or out-of-range engines zero `capsTbl` and return `ST_NOT_SUPPORTED`.
#[inline(never)]
fn ce_get_caps_v2_gsp(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    top: &mut [u8],
    params: &mut [u8],
) -> Option<i32> {
    let eng = rd(params, 0);
    let caps_end = params.len().min(8);
    if !(9..19).contains(&eng) {
        for b in &mut params[4..caps_end] {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        wr(top, 28, ST_NOT_SUPPORTED);
        return Some(0);
    }
    let idx = (eng - 9) as usize;
    let all = scratch(0x88);
    if !g.rm_ctrl_cache.try_get(0x2080, 0x2080_2a0a, all) {
        let r = require_copyback(g.rm_control_with_copyback(client, object, 0x2080_2a0a, all));
        if r != Ok(0) {
            wr(top, 28, status(r));
            return Some(0);
        }
        objs::kernel_view(g, 0x2080_2a0a, all);
        g.rm_ctrl_cache.store(0x2080, 0x2080_2a0a, None, all);
    }
    let present = u64::from(rd(all, 0x80)) | (u64::from(rd(all, 0x84)) << 32);
    if present & (1u64 << idx) == 0 {
        for b in &mut params[4..caps_end] {
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        wr(top, 28, ST_NOT_SUPPORTED);
        return Some(0);
    }
    params[4] = all[2 * idx];
    params[5] = all[2 * idx + 1];
    for b in &mut params[6..caps_end] {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    wr(top, 28, 0);
    trace(
        b"control CE_GET_CAPS_V2 via 2a0a (eng, cap0, cap1)\0",
        eng,
        u32::from(params[4]),
        u32::from(params[5]),
        0,
    );
    Some(0)
}

/// Translates deprecated v1 `NV2080_CTRL_CMD_FB_GET_INFO` (`0x2080_1301`, 16 B + nested
/// `{ index, data }[count]`) through GSP-RM `0x2080_1303` (`FB_GET_INFO_V2`, 1028 B) and
/// applies `patch_fb_info_v2_heap` for client-side VRAM accounting.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fb_get_info_v1_gsp(
    g: &mut Ga10xGpu,
    node: &mut Node,
    gpu_id: u32,
    client: u32,
    object: u32,
    top: &mut [u8],
    params: &[u8],
    nested: &mut [u8],
) -> Option<i32> {
    let n = rd(params, 0) as usize;
    if n == 0 || n > 128 || nested.len() < n * 8 {
        wr(top, 28, ST_INVALID_ARGUMENT);
        return Some(0);
    }
    let v2 = scratch(1028);
    wr(v2, 0, n as u32);
    for i in 0..n {
        let idx = rd(nested, i * 8);
        wr(v2, 4 + i * 8, idx);
    }
    if !try_get_info_cached(g, 0x2080, 0x2080_1303, v2) {
        match g.rm_control_with_copyback(client, object, 0x2080_1303, v2) {
            Ok((0, true)) => {
                g.rm_ctrl_cache.store_info(0x2080, 0x2080_1303, v2);
            }
            Ok((0, false)) => {
                wr(top, 28, ST_INVALID_STATE);
                return Some(0);
            }
            _ => return None,
        }
    }
    if let Err(st) = patch_fb_info_v2_heap(g, node, gpu_id, v2) {
        wr(top, 28, st);
        return Some(0);
    }
    for i in 0..n {
        wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
    }
    wr(top, 28, 0);
    trace(
        b"control FB_GET_INFO v1->v2 (object, count, status)\0",
        object,
        n as u32,
        0,
        0,
    );
    Some(0)
}

/// Translates v1 `NV0080_CTRL_CMD_GPU_GET_CLASSLIST` (`0x0080_0201`, 16 B + nested `u32[]`)
/// through GSP-RM `0x0080_0292` (`GET_CLASSLIST_V2`, 804 B inline).
#[inline(never)]
fn class_list_v1_gsp(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    top: &mut [u8],
    params: &mut [u8],
    nested: &mut [u8],
) -> Option<i32> {
    let v2 = scratch(804);
    let r = class_list_v2(g, client, object, v2);
    if r != Ok(0) {
        return None;
    }
    let total = (rd(v2, 0) as usize).min(200);
    let list_ptr = u64::from(rd(params, 8)) | (u64::from(rd(params, 12)) << 32);
    if list_ptr == 0 {
        wr(params, 0, total as u32);
        wr(top, 28, 0);
    } else {
        let cap = rd(params, 0) as usize;
        let max_n = cap.min(nested.len() / 4);
        let copy_n = total.min(max_n);
        for i in 0..copy_n {
            wr(nested, i * 4, rd(v2, 4 + i * 4));
        }
        if total > max_n {
            wr(top, 28, ST_INVALID_PARAM_STRUCT);
        } else {
            wr(params, 0, total as u32);
            wr(top, 28, 0);
        }
    }
    trace(
        b"control GET_CLASSLIST v1->v2 (object, count, has_list)\0",
        object,
        total as u32,
        u32::from(list_ptr != 0),
        0,
    );
    Some(0)
}

/// Patches `NV0080_CTRL_FB_CAPS` (`0x0080_1301` / `0x0080_1307`, 3 B) to match stock 580.196.07
/// host `memmgrGetDeviceCaps` (`nv-kernel.o_binary` `0x2570d0` / `0x257197..0x2571a0`):
/// GSP-RM does not own the host PMA scrubber (`PDB_PROP_MEMMGR_SCRUB_ON_FREE_ENABLED` at
/// `MemoryManager + 0x470`, enabled by default on GP100+/TU102+/GA102+), so its `0x0080_1307`
/// reply omits `capsTbl[2] & 0x02` (`NV0080_CTRL_FB_CAPS_VIDMEM_ALLOCS_ARE_CLEARED`).
/// Without that bit, `libnvidia-eglcore.so` falls back to a legacy userspace `NV902D`
/// `A8R8G8B8` solid-fill scrub inside `vkAllocateMemory` on 32-bit block-linear allocations,
/// which triggers `Xid 13: 2D KIND Violation` on dedicated `VK_FORMAT_D24_UNORM_S8_UINT`
/// (`NV_MMU_PTE_KIND_S8Z24 = 0x03`).
fn patch_fb_caps_gsp(caps: &mut [u8]) {
    if caps.len() >= 3 {
        caps[2] |= 0x02;
    }
}

/// Translates v1 `NV0080_CTRL_CMD_{GR,FB,FIFO,HOST}_GET_CAPS` (`0x0080_1102`, `0x0080_1301`,
/// `0x0080_1701`, `0x0080_1b01`, 16 B + nested `u8[capsTblSize]`) through their inline GSP-RM
/// V2 counterparts (`0x0080_1109` 48 B, `0x0080_1307` 3 B, `0x0080_1713` 2 B, `0x0080_1b02` 12 B).
#[inline(never)]
fn dev_get_caps_v1_gsp(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    cmd: u32,
    top: &mut [u8],
    params: &[u8],
    nested: &mut [u8],
) -> Option<i32> {
    let (v2_cmd, v2_len, tbl_len) = match cmd {
        0x0080_1102 => (0x0080_1109u32, 48usize, 23usize),
        0x0080_1301 => (0x0080_1307u32, 3usize, 3usize),
        0x0080_1701 => (0x0080_1713u32, 2usize, 2usize),
        0x0080_1b01 => (0x0080_1b02u32, 12usize, 8usize),
        _ => return None,
    };
    let req_len = rd(params, 0) as usize;
    let ptr = u64::from(rd(params, 8)) | (u64::from(rd(params, 12)) << 32);
    if ptr == 0 || req_len == 0 || nested.len() < req_len {
        wr(top, 28, ST_INVALID_ARGUMENT);
        return Some(0);
    }
    let v2 = scratch(v2_len);
    if !g.rm_ctrl_cache.try_get(0x0080, v2_cmd, v2) {
        let r = require_copyback(g.rm_control_with_copyback(client, object, v2_cmd, v2));
        trace(
            b"control GET_CAPS v1->v2 (v1, v2, req_len, status)\0",
            cmd,
            v2_cmd,
            req_len as u32,
            err(r),
        );
        if r != Ok(0) {
            wr(top, 28, status(r));
            return Some(0);
        }
        if cmd == 0x0080_1301 {
            patch_fb_caps_gsp(v2);
        }
        g.rm_ctrl_cache.store(0x0080, v2_cmd, None, v2);
    }
    fw::zero(&mut nested[..req_len]);
    let copy_n = req_len.min(tbl_len);
    fw::copy(&mut nested[..copy_n], &v2[..copy_n]);
    wr(top, 28, 0);
    Some(0)
}

/// Translates v1 `NV0080_CTRL_CMD_GR_GET_INFO` (`0x0080_1104`, 16 B + nested `{index, data}[n]`)
/// through GSP-RM `0x2080_1228` (`NV2080_CTRL_CMD_GR_GET_INFO_V2`, [`gr_info_v2_layout`]).
#[inline(never)]
fn dev_gr_get_info_v1_gsp(
    g: &mut Ga10xGpu,
    sub_client: u32,
    sub_object: u32,
    top: &mut [u8],
    params: &[u8],
    nested: &mut [u8],
) -> Option<i32> {
    let n = rd(params, 0) as usize;
    let (max, _, bytes) = gr_info_v2_layout();
    if n == 0 || n > max || nested.len() < n * 8 {
        wr(top, 28, ST_INVALID_ARGUMENT);
        return Some(0);
    }
    let v2 = scratch(bytes);
    wr(v2, 0, n as u32);
    for i in 0..n {
        wr(v2, 4 + i * 8, rd(nested, i * 8));
    }
    let r = gr_info_v2_cached(g, sub_client, sub_object, true, v2);
    if r == Ok(0) {
        for i in 0..n {
            wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
        }
    }
    wr(top, 28, status(r));
    trace(
        b"control DEV_GR_GET_INFO v1->v2 (sub, count, status)\0",
        sub_object,
        n as u32,
        status(r),
        0,
    );
    Some(0)
}

/// Translates v1 `NV2080_CTRL_CMD_GPU_GET_ENGINES` (`0x2080_0123`, 16 B + optional `u32[n]`)
/// through GSP-RM `0x2080_0170` (`GPU_GET_ENGINES_V2`, 340 B) + `objs::kernel_view`.
#[inline(never)]
fn gpu_get_engines_v1_gsp(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    top: &mut [u8],
    params: &mut [u8],
    nested: &mut [u8],
) -> Option<i32> {
    let v2 = scratch(340);
    let r = gpu_engines_v2_cached(g, client, object, v2);
    if r != Ok(0) {
        wr(top, 28, status(r));
        return Some(0);
    }
    let total = (rd(v2, 0) as usize).min(84);
    let ptr = u64::from(rd(params, 8)) | (u64::from(rd(params, 12)) << 32);
    if ptr == 0 {
        wr(params, 0, total as u32);
        wr(top, 28, 0);
    } else {
        let cap = rd(params, 0) as usize;
        let max_n = cap.min(nested.len() / 4);
        let copy_n = total.min(max_n);
        for i in 0..copy_n {
            wr(nested, i * 4, rd(v2, 4 + i * 4));
        }
        wr(params, 0, copy_n as u32);
        wr(top, 28, if total > max_n { 0x3a } else { 0 });
    }
    trace(
        b"control GPU_GET_ENGINES v1->v2 (object, count, has_list)\0",
        object,
        total as u32,
        u32::from(ptr != 0),
        0,
    );
    Some(0)
}

/// Translates v1 `NV2080_CTRL_CMD_BUS_GET_INFO` (`0x2080_1802`, 16 B + nested `{index, data}[n]`)
/// through GSP-RM `0x2080_1823` (`NV2080_CTRL_CMD_BUS_GET_INFO_V2`, 420 B).
#[inline(never)]
fn bus_get_info_v1_gsp(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    top: &mut [u8],
    params: &[u8],
    nested: &mut [u8],
) -> Option<i32> {
    let n = rd(params, 0) as usize;
    if n == 0 || n > 52 || nested.len() < n * 8 {
        wr(top, 28, ST_INVALID_ARGUMENT);
        return Some(0);
    }
    let v2 = scratch(420);
    wr(v2, 0, n as u32);
    for i in 0..n {
        wr(v2, 4 + i * 8, rd(nested, i * 8));
    }
    let r = info_v2(g, 0x2080, client, object, 0x2080_1823, v2);
    if matches!(r, Err(_) | Ok(ST_NOT_SUPPORTED)) {
        return None;
    }
    if r == Ok(0) {
        for i in 0..n {
            wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
        }
    }
    wr(top, 28, status(r));
    trace(
        b"control BUS_GET_INFO v1->v2 (object, count, status)\0",
        object,
        n as u32,
        status(r),
        0,
    );
    Some(0)
}

/// `NV2080_CTRL_CMD_GPU_GET_PIDS`: the processes whose clients hold the asked object on this GPU
/// (`gpuGetProcWithObject_IMPL`). The mirrors are the objects user clients have on it: a subdevice for
/// `NV20_SUBDEVICE_0`, else an object of the asked class under one of the GPU's channels (a `ChannelDescendant`).
#[inline(never)]
fn get_pids(node: &Node, gpu: u32, params: &mut [u8]) -> u32 {
    let query = match pi::pid_query(params) {
        Ok(q) => q,
        Err(st) => return st.0,
    };
    let mut count = 0;
    let mirrors = table();
    for m in mirrors.iter() {
        if !m.used || m.gpu != gpu {
            continue;
        }
        let holds = match query {
            pi::PidQuery::Subdevice => m.class == 0x2080,
            pi::PidQuery::ChannelObject(class) => {
                m.class == class
                    && mirrors.iter().any(|p| {
                        p.used
                            && p.client == m.client
                            && p.object == m.parent
                            && is_gsp_channel_class(p.class)
                    })
            }
            pi::PidQuery::Nothing => false,
        };
        if holds {
            let pid = node.server.client_pid(m.client).unwrap_or(0);
            count = pi::pids_add(params, count, pid);
            if count == pi::GET_PIDS_MAX {
                break;
            }
        }
    }
    pi::pids_finish(params, count);
    0
}

/// `NV2080_CTRL_CMD_GPU_GET_PID_INFO`: the video memory the clients of the asked processes hold on this GPU
/// (`gpuFindClientInfoWithPidIterator_IMPL`, `_gpuCollectMemInfo`), from `Node`'s memory objects.
#[inline(never)]
fn get_pid_info(node: &mut Node, gpu: u32, params: &mut [u8]) -> u32 {
    let count = match pi::pid_info_begin(params) {
        Ok(n) => n,
        Err(st) => return st.0,
    };
    let server = &node.server;
    let r = node
        .classes
        .memory
        .video_usage(gpu, |client, bytes, share| {
            let pid = server.client_pid(client).unwrap_or(0);
            pi::pid_info_add(params, count, pid, bytes, share);
        });
    match r {
        Ok(()) => 0,
        Err(st) => st.0,
    }
}

/// Mirrors live GSP-RM thermal, power, clock, utilization, and limit replies into `GpuFacts`
/// and Linux `/sys/class/hwmon` without issuing extra RPCs. Publishes ONLY the fields decoded
/// from the current reply via a field-masked `HwmonSample` so partial replies (such as clocks)
/// never republish stale cached fields or touch unrelated hwmon sensors.
#[inline(never)]
fn sync_hwmon_from_gsp_reply(node: &mut Node, gpu_id: u32, cmd: u32, params: &[u8]) {
    use nv_rs_core::gpu::hwmon_telemetry as ht;
    use nv_rs_core::rmapi::nvml_ctrl;
    let mut sample = ht::HwmonSample::default();
    match cmd {
        0x2080_a61f => {
            if let Some(mw) = nvml_ctrl::parse_pmgr_pwr_limit_mw(params) {
                sample.power_cap_uw = u64::from(mw) * 1000;
                sample.valid_mask |= ht::VALID_POWER_CAP;
            }
        }
        0x2080_8546 => {
            if let Some((ev, temp_c)) = nvml_ctrl::parse_thermal_event_temp_c(params) {
                match ev {
                    0x0d => {
                        sample.temp_max_mc = (temp_c as i32).saturating_mul(1000);
                        sample.valid_mask |= ht::VALID_TEMP_MAX;
                    }
                    0x16 => {
                        sample.temp_crit_mc = (temp_c as i32).saturating_mul(1000);
                        sample.valid_mask |= ht::VALID_TEMP_CRIT;
                    }
                    _ => {}
                }
            }
        }
        0x2080_0513 => {
            if let Some(c) = nvml_ctrl::parse_thermal_system_execute_v2_temp_c(params) {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.temp_celsius = c as i32;
                }
                if (1..=150).contains(&c) {
                    sample.temp_mc = (c as i32) * 1000;
                    sample.valid_mask |= ht::VALID_TEMP;
                }
            }
        }
        0x2080_a613 => {
            if let Some(mw) = nvml_ctrl::parse_pmgr_pwr_monitor_mw(params) {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_power_mw = mw;
                }
                if mw > 0 {
                    sample.power_uw = u64::from(mw) * 1000;
                    sample.valid_mask |= ht::VALID_POWER;
                }
            }
        }
        0x2080_9004 => {
            let (gpc, mclk) = nvml_ctrl::parse_clk_info_v2_khz(params);
            if let Some(khz) = gpc {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_gpc_khz = khz;
                }
                if khz >= 1000 {
                    sample.gpc_mhz = khz / 1000;
                    sample.valid_mask |= ht::VALID_GPC_CLK;
                }
            }
            if let Some(khz) = mclk {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_mclk_khz = khz;
                    f.live_mclk_observed = true;
                }
                if khz >= 1000 {
                    sample.mem_mhz = khz / 1000;
                    sample.valid_mask |= ht::VALID_MEM_CLK;
                }
            }
        }
        0x2080_a097 => {
            let (gpu_pct, mem_pct) = nvml_ctrl::parse_perf_util_v2_pct(params);
            if let Some(pct) = gpu_pct {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_gpu_util_pct = pct;
                }
                sample.gpu_util_pct = pct.min(100);
                sample.valid_mask |= ht::VALID_GPU_UTIL;
            }
            if let Some(pct) = mem_pct {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_mem_util_pct = pct;
                }
                sample.mem_util_pct = pct.min(100);
                sample.valid_mask |= ht::VALID_MEM_UTIL;
            }
        }
        _ => {}
    }
    if sample.valid_mask != 0 {
        #[cfg(not(test))]
        unsafe {
            nv_rs_hwmon_update_sample(gpu_id, &sample);
        }
        let _ = (gpu_id, sample);
    }
}

/// Overrides client-VRAM indices (`RAM_SIZE` 0x07 and `TOTAL_RAM_SIZE` 0x08 when capped,
/// `HEAP_SIZE` 0x09, `LARGEST_FREE_REGION_SIZE_KB` 0x12, `HEAP_FREE` 0x16) in a `0x2080_1303`
/// (`NV2080_CTRL_CMD_FB_GET_INFO_V2`) reply using the kernel-side client heap
/// `[client_base, client_last]`, effective `vram_limit_bytes`, and `Node`'s live video-memory accounting.
#[inline(never)]
fn patch_fb_info_v2_heap(
    g: &Ga10xGpu,
    node: &mut Node,
    gpu_id: u32,
    params: &mut [u8],
) -> Result<(), u32> {
    let count = (rd(params, 0) as usize).min(128);
    if params.len() < 4 + count * 8 {
        return Ok(());
    }
    let mut needs_ram = false;
    let mut needs_total = false;
    let mut needs_free = false;
    let mut needs_largest_free = false;
    for i in 0..count {
        match rd(params, 4 + i * 8) {
            0x07 | 0x08 if g.mem.vram_limit_bytes != 0 => needs_ram = true,
            0x09 => needs_total = true,
            0x12 => needs_largest_free = true,
            0x16 => needs_free = true,
            _ => {}
        }
    }
    if !needs_ram && !needs_total && !needs_free && !needs_largest_free {
        return Ok(());
    }
    let region = nv_rs_core::rmapi::memory::Extent {
        base: g.mem.client_base,
        last: g.mem.client_last,
    };
    let total = if region.base <= region.last {
        region.last.saturating_sub(region.base).saturating_add(1)
    } else {
        0
    };
    let (free, largest_free) = if needs_free || needs_largest_free {
        let (used, largest_free) = node
            .classes
            .memory
            .video_heap_stats(gpu_id, region)
            .map_err(|st| st.0)?;
        (total.saturating_sub(used), largest_free)
    } else {
        (0, 0)
    };
    // HEAP_SIZE: the stock CPU-RM's PMA total for GSP-RM's region table (CUDA's total memory) where the boot decoded
    // one (615: `fb_heap_gmc::pma_total`; 0 otherwise). The kernel-side pool counts as in use, as the stock RM's own
    // PMA allocations do: HEAP_FREE stays what the client allocator can still hand out. A VRAM limit (`vram_limit_mb`)
    // caps it as it caps RAM_SIZE and the client region.
    let pma_total = match g.mem.vram_limit_bytes {
        0 => g.mem.info.pma_total,
        limit => g.mem.info.pma_total.min(limit),
    };
    nv_rs_core::rmapi::gpu::patch_fb_info_v2_gsp_reply(
        params,
        g.mem.vram_limit_bytes,
        total.max(pma_total),
        free,
        largest_free,
    );
    Ok(())
}

/// Cleans up display instance-memory bindings and host modeset records when a `0x29`
/// (`RM_FREE`) escape is forwarded directly to GSP-RM via `gsp_bringup::forward_escape`
/// (which returns before `gsp_route::post`). Runs only when the forwarded free succeeded.
#[inline(never)]
pub(crate) fn post_forwarded_free(gpu_id: u32, top: &[u8]) {
    clear_pre_unmapped_dma();
    if top.len() < 16 || rd(top, 12) != 0 {
        return;
    }
    let (root, object) = (rd(top, 0), rd(top, 8));
    if object == root {
        if let Some(g) = ga10x::get(gpu_id) {
            disp_instmem_unbind_client(g, root);
        }
        purge_modeset_client(root);
    } else if let Some(g) = ga10x::get(gpu_id) {
        disp_instmem_unbind_all(g, root, object);
        purge_and_unbind_modeset(Some(g), root, object);
    } else {
        purge_and_unbind_modeset(None, root, object);
    }
}

/// After a successful native execution: device / subdevice allocations and frees mirrored into GSP-RM, and the
/// GSP-RM objects of a GA10x GPU given their kernel-side parts. A GSP-RM failure is returned in the escape's status.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn post(
    node: &mut Node,
    os: &mut dyn nv_rs_core::rmapi::memory::OsMemory,
    engine: &mut dyn nv_rs_core::rmapi::channel::Engine,
    escape: u32,
    top: &mut [u8],
    params: &mut [u8],
    owner: u64,
    value: i32,
) {
    // RUSD objects freed by this escape (or before it) drop out of what GSP-RM polls
    rusd_reconcile(node);
    // mapped 620 shadows of GSP-RM 580 buffers are kept current by the node's RUSD work
    let ms = rusd_shadow_interval(node);
    if ms != 0 {
        unsafe { nv_rs_rusd_schedule(ms) };
    }
    if value != 0 {
        node.abort_pending_post_dma_map(os, engine, 0, 0, false, true);
        clear_pre_unmapped_dma();
        return;
    }
    match escape {
        0x2a if top.len() >= 32 => {
            let cmd = rd(top, 8);
            let st = rd(top, 28);
            if cmd == 0x0080_1909 && st == 0 && params.len() == 1 && !disable_cuda_p2() {
                let (client, object) = (rd(top, 0), rd(top, 4));
                reconcile_cuda_limit_native_fallback(client, object, params[0]);
            }
            if cmd == 0x2080_0130 && st == 0 {
                let (client, object) = (rd(top, 0), rd(top, 4));
                if let Some(m) = find(client, object)
                    && m.class == 0x2080
                    && let Some(g) = ga10x::get(m.gpu)
                {
                    sync_compute_mode_rules(g, params);
                }
            }
            if matches!(cmd, 0x00da_0003 | 0x00da_0004) && matches!(st, 0 | 0x7b) {
                let (client, object) = (rd(top, 0), rd(top, 4));
                if let Some(en) = node.classes.find(client, object) {
                    if let Some(g) = ga10x::get(en.gpu_id) {
                        crate::ga10x_events::arm(g);
                    }
                }
                let mut remaining = MAX_MM_OPS_PER_DRAIN;
                let (fired_any, still_waiting) =
                    poll_semsurf_waiters_and_queue(node, engine, None, &mut remaining);
                // Userspace `nv_rs_rmapi_ioctl` drains `kcb_ring` synchronously right after
                // releasing `nv_rs_rmapi_lock` (<1 us). Kernel modeset callers (`nvidia-modeset.ko`)
                // may hold `nvkms_lock` across `nv_rs_modeset_op`, so dispatch `fired_any` via a
                // 0-delay workqueue item instead of re-entering `nvidia-modeset.ko` synchronously.
                if fired_any && owner == KERNEL_MODESET_OWNER {
                    unsafe extern "C" {
                        fn nv_rs_rmapi_engine_events_now();
                    }
                    unsafe { nv_rs_rmapi_engine_events_now() };
                } else if still_waiting {
                    unsafe extern "C" {
                        fn nv_rs_rmapi_engine_events_later();
                    }
                    unsafe { nv_rs_rmapi_engine_events_later() };
                }
            } else if cmd == 0x00da_0002 && st == 0 && params.len() >= 8 && rd(params, 4) > 0 {
                // NV_SEMAPHORE_SURFACE_CTRL_CMD_BIND_CHANNEL (0x00da_0002): arm non-stall engine
                // interrupts on the channel's GA10x GPU when notifyIndices are bound.
                let client = rd(top, 0);
                let h_channel = rd(params, 0);
                if let Some(ch) = find(client, h_channel) {
                    if let Some(g) = ga10x::get(ch.gpu) {
                        crate::ga10x_events::arm(g);
                    }
                }
            }
        }
        0x2b if top.len() >= 0x20 => {
            let st_off = if top.len() >= 0x30 { 40 } else { 28 };
            if rd(top, st_off) != 0 {
                return;
            }
            let (client, parent, object, class) = (rd(top, 0), rd(top, 4), rd(top, 8), rd(top, 12));
            if let Some(st) = post_alloc(node, client, parent, object, class, params, owner) {
                if st != 0 {
                    node.drop_failed_alloc(os, owner, client, object);
                    wr(top, st_off, st);
                }
            }
        }
        0x29 if top.len() >= 16 => {
            if rd(top, 12) != 0 {
                clear_pre_unmapped_dma();
                return;
            }
            let (root, parent, object) = (rd(top, 0), rd(top, 4), rd(top, 8));
            if object == root {
                let _ = free_client(&mut node.gpu_nice, root);
            } else {
                rm_free_object(&mut node.gpu_nice, root, parent, object, true);
            }
            clear_pre_unmapped_dma();
        }
        0x34 if top.len() >= 28 => {
            if rd(top, 24) == 0 {
                if let Some(st) = post_dup_object(node, os, top, owner) {
                    if st != 0 {
                        wr(top, 24, st);
                    }
                }
            }
        }
        // NV_ESC_RM_ALLOC_CONTEXT_DMA2 (`0x54`): 100% host-side in 580.196.07 (`ctxdmaConstruct_IMPL`);
        // display channels reference `0x0002` solely through host-managed `disp_instmem_pa` and
        // `0x2080_0a58` (`kdispSetPushBufferParamsToPhysical_IMPL`), avoiding per-frame GSP RPCs.
        0x54 => {}
        0x59 if top.len() >= 0x10 => {
            if rd(top, 0x0c) == 0 {
                if let Some(st) = post_bind_ctxdma(node, top) {
                    if st != 0 {
                        wr(top, 0x0c, st);
                    }
                }
            }
        }
        0x4a if top.len() >= 0xb8 => {
            if rd(top, 8) == 2 && rd(top, 0x14) == 0 {
                let (client, parent, h_mem) = (rd(top, 0), rd(top, 4), rd(top, 0x2c));
                if let Some(st) = post_alloc_virtual_sparse(node, client, parent, h_mem) {
                    if st != 0 {
                        wr(top, 0x14, st);
                    }
                }
            }
        }
        0x57 if top.len() >= 0x40 => {
            if rd(top, 0x38) == 0 {
                if let Some(st) = post_map_memory_dma(node, os, engine, top) {
                    if st != 0 {
                        wr(top, 0x38, st);
                    }
                }
            }
        }
        0x58 if top.len() >= 0x30 => {
            // GA10x `NV_ESC_RM_UNMAP_MEMORY_DMA` is handled in `pre` (`pre_unmap_memory_dma`)
            // so partial-unmap demotion failures preserve the mapping record and backing.
            clear_pre_unmapped_dma();
        }
        _ => {}
    }
    node.abort_pending_post_dma_map(os, engine, 0, 0, false, true);
    clear_pre_unmapped_dma();
}

/// Mirrors `NV_ESC_RM_DUP_OBJECT` (`0x34`) into GSP-RM when the source object is mirrored
/// on a GA10x GPU, and shares kernel-managed `0x90f1` page-table roots via `objs::vas_dup`.
#[inline(never)]
fn post_dup_object(
    node: &mut Node,
    os: &mut dyn nv_rs_core::rmapi::memory::OsMemory,
    top: &[u8],
    owner: u64,
) -> Option<u32> {
    let dst_client = rd(top, 0);
    let dst_parent = rd(top, 4);
    let dst_handle = rd(top, 8);
    let src_client = rd(top, 12);
    let src_handle = rd(top, 16);
    let flags = rd(top, 20);
    let src_m = find(src_client, src_handle)?;
    if let Some(par) = find(dst_client, dst_parent) {
        if src_m.gpu != par.gpu {
            node.drop_failed_alloc(os, owner, dst_client, dst_handle);
            return Some(ST_INVALID_ARGUMENT);
        }
    }
    let Some(g) = ga10x::get(src_m.gpu) else {
        node.drop_failed_alloc(os, owner, dst_client, dst_handle);
        return Some(ST_INVALID_STATE);
    };
    let need = 1 + usize::from(find_root(src_m.gpu, dst_client).is_none());
    if !has_mirror_slots(need) {
        node.drop_failed_alloc(os, owner, dst_client, dst_handle);
        return Some(ST_NO_MEMORY);
    }
    if !ensure_client(g, dst_client, owner) {
        node.drop_failed_alloc(os, owner, dst_client, dst_handle);
        return Some(ST_INVALID_STATE);
    }
    let r = g.rm_dup_object(
        dst_client, dst_parent, dst_handle, src_client, src_handle, flags,
    );
    trace(
        b"dup -> GSP (dst_client, dst_handle, class, status)\0",
        dst_client,
        dst_handle,
        src_m.class,
        err(r),
    );
    if r != Ok(0) {
        node.drop_failed_alloc(os, owner, dst_client, dst_handle);
        return Some(status(r));
    }
    let m = Mirror {
        used: true,
        dying: false,
        unconfirmed: false,
        quarantined: false,
        gpu: src_m.gpu,
        owner,
        client: dst_client,
        parent: dst_parent,
        object: dst_handle,
        class: src_m.class,
        engine_id: src_m.engine_id,
        descendant_alloc_key: src_m.descendant_alloc_key,
        cuda_limit_refcnt: 0,
        cuda_limit_desynced: false,
        free_confirmed: false,
        retry_after_ns: 0,
        next: 0,
    };
    if let Err(st) = record(g, m) {
        node.drop_failed_alloc(os, owner, dst_client, dst_handle);
        return Some(st);
    }
    if src_m.class == 0x90f1
        && objs::vas_dup(g, src_client, src_handle, dst_client, dst_parent, dst_handle).is_err()
    {
        let freed = rm_free_confirmed(g.rm_free(dst_client, dst_parent, dst_handle));
        drop_subtree(
            &mut node.gpu_nice,
            Some(g),
            freed,
            src_m.gpu,
            dst_client,
            dst_handle,
        );
        node.drop_failed_alloc(os, owner, dst_client, dst_handle);
        return Some(ST_NO_MEMORY);
    }
    Some(0)
}

/// Handles `NV_ESC_RM_BIND_CONTEXT_DMA` (`0x59`) into the host-side display instance memory
/// hash table (`disp_instmem_pa`) for any host-side `0x0002` `ContextDma` on a GA10x GPU.
#[inline(never)]
fn post_bind_ctxdma(node: &Node, top: &[u8]) -> Option<u32> {
    let h_client = rd(top, 0);
    let h_channel = rd(top, 4);
    let h_ctxdma = rd(top, 8);
    let gpu_id = node
        .classes
        .find(h_client, h_ctxdma)
        .filter(|e| e.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma)
        .map(|e| e.gpu_id)
        .or_else(|| find(h_client, h_ctxdma).map(|m| m.gpu))?;
    let g = ga10x::get(gpu_id)?;
    if disp_channel_num(node, h_client, h_channel).is_none() {
        return Some(0);
    }
    Some(disp_instmem_bind(
        g, node, gpu_id, h_client, h_ctxdma, h_channel,
    ))
}

type Ga10xMapSpaceBinding = (u64, u64, Option<u32>);

struct Ga10xDmaMap {
    binding: Ga10xMapSpaceBinding,
    mem: nv_rs_core::rmapi::memory::Object,
    va: u64,
    aligned_off: u64,
    map_len: u64,
    span: u64,
    dma_pte_kind: u8,
    dma_sparse: bool,
    space: u32,
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn prepare_ga10x_dma_map(
    node: &Node,
    g: &mut Ga10xGpu,
    map_gpu: u32,
    client: u32,
    raw_dev: u32,
    h_dma: u32,
    h_mem: u32,
    mem_offset: u64,
    req_len: u64,
    flags: u32,
    raw_va: u64,
    committed_size: Option<u64>,
) -> Result<Option<Ga10xDmaMap>, (u32, Option<Ga10xMapSpaceBinding>)> {
    let (resolved_mem, ctx_off) = node.classes.resolve_memory_with_offset(client, h_mem);
    let Some(mem_offset) = mem_offset.checked_add(ctx_off) else {
        return Err((ST_INVALID_ARGUMENT, None));
    };
    let Some(mem) = node
        .classes
        .memory
        .find(client, resolved_mem)
        .or_else(|| node.compute_mmio_object(client, h_mem, resolved_mem, Some(map_gpu)))
    else {
        return Err((ST_INVALID_ARGUMENT, None));
    };
    if mem_offset > mem.size {
        return Err((ST_INVALID_ARGUMENT, None));
    }
    let page_off = mem_offset & 0xfff;
    let aligned_off = mem_offset & !0xfff;
    if (raw_va & 0xfff) != 0 && (raw_va & 0xfff) != page_off {
        return Err((ST_INVALID_ARGUMENT, None));
    }
    let va = raw_va & !0xfff;
    if (flags & 0x0008_0008) == 0x0008_0008 {
        return Err((ST_INVALID_ARGUMENT, None));
    }
    let (explicit_vas, virt_range, dma_pte_kind, dma_sparse) =
        match node.classes.memory.find(client, h_dma).map(|m| m.backing) {
            Some(nv_rs_core::rmapi::memory::Backing::Virtual {
                space,
                range,
                pte_kind,
                sparse,
                ..
            }) => (
                if space != 0 && objs::vas_root(g, client, space).is_some() {
                    Some(space)
                } else {
                    None
                },
                range,
                pte_kind,
                sparse,
            ),
            _ => (None, None, 0, false),
        };
    let (space, dev_default_handle) = match explicit_vas {
        Some(s) => (s, None),
        None => {
            if let Some(dev) = find(client, raw_dev) {
                let device = if dev.class == 0x2080 {
                    dev.parent
                } else {
                    raw_dev
                };
                let dev_space_id = node.classes.device_default_space_id(client, device);
                match objs::ensure_device_vas_kernel_side(g, client, device, dev_space_id) {
                    Ok((0, _)) => (device, Some(device)),
                    Ok((st, _)) => return Err((st, None)),
                    Err(e) => return Err((status(Err(e)), None)),
                }
            } else {
                (0, None)
            }
        }
    };
    let Some((root, space_id)) = objs::vas_root_and_space_id(g, client, space) else {
        return Ok(None);
    };
    let binding = (root, space_id, dev_default_handle);
    let avail = mem.size - mem_offset;
    let raw_len = if let Some(range) = virt_range {
        let Some(va_adj) = va.checked_add(page_off) else {
            return Err((ST_INVALID_ARGUMENT, Some(binding)));
        };
        if va_adj > range.last {
            return Err((ST_INVALID_ARGUMENT, Some(binding)));
        }
        let range_avail = range.last.saturating_sub(va_adj).saturating_add(1);
        if req_len != 0 {
            req_len.min(avail).min(range_avail)
        } else {
            avail.min(range_avail)
        }
    } else if req_len != 0 {
        req_len.min(avail)
    } else {
        avail
    };
    // System and user-page backings hold whole pages, so a sub-page object (the 0xc70-byte RUSD buffer) still
    // maps its last page; video ranges stay inside the object's own bytes.
    let backing_end = match mem.backing {
        nv_rs_core::rmapi::memory::Backing::Video { .. } => mem.size,
        _ => mem.size.div_ceil(0x1000).saturating_mul(0x1000),
    };
    let mut map_len = page_off
        .saturating_add(raw_len)
        .div_ceil(0x1000)
        .saturating_mul(0x1000)
        .min(backing_end.saturating_sub(aligned_off));
    if let Some(committed) = committed_size {
        map_len = map_len.min(committed);
    }
    if map_len < 0x1000 {
        return Ok(None);
    }
    let pages = if matches!(mem.backing, Backing::Video { .. })
        && !nv_rs_core::rmapi::memory::backing_is_empty(mem.backing)
    {
        map_len.div_ceil(0x1000)
    } else {
        map_len >> 12
    };
    let span = pages
        .checked_mul(0x1000)
        .ok_or((ST_INVALID_ARGUMENT, Some(binding)))?;
    let Some(va_end_excl) = va.checked_add(span.max(map_len)) else {
        return Err((ST_INVALID_ARGUMENT, Some(binding)));
    };
    // Never allow user DMA mappings to overwrite kernel-reserved GR context-buffer PTEs.
    if map_len != 0 && va <= objs::KERNEL_CTX_VA_END && va_end_excl > objs::KERNEL_CTX_VA_START {
        return Err((ST_INVALID_ARGUMENT, Some(binding)));
    }
    Ok(Some(Ga10xDmaMap {
        binding,
        mem,
        va,
        aligned_off,
        map_len,
        span,
        dma_pte_kind,
        dma_sparse,
        space,
    }))
}

/// The PTE kind `g`'s MMU accepts for `kind`: GB20x maps only PITCH and GENERIC_MEMORY kinds
/// (`memmgrGetUncompressedKind_GB202`), so Z/S kinds from a Turing-style surface become GMK there.
#[inline]
fn gpu_pte_kind(g: &Ga10xGpu, kind: u8) -> u8 {
    if g.gmk_only_kinds() {
        nv_rs_core::rmapi::memory::gmk_only_kind(kind)
    } else {
        kind
    }
}

/// Publishes the prepared mapping only after FB flush and TLB invalidation. On failure,
/// reports the touched prefix and whether its rollback was confirmed.
#[inline(never)]
fn map_dma_ga10x(
    node: &Node,
    g: &mut Ga10xGpu,
    map: &Ga10xDmaMap,
    h_mem: u32,
    flags: u32,
    kind_override: u32,
) -> Result<bool, (u32, u64, bool)> {
    let Ga10xDmaMap {
        binding: (root, _, _),
        mem,
        va,
        aligned_off,
        map_len,
        dma_pte_kind,
        dma_sparse,
        space,
        ..
    } = *map;
    let pages_n = map_len >> 12;
    let mut mapped_pages = 0u64;
    let mut written_pages = 0u64;
    let res: Result<(), u32> = match mem.backing {
        nv_rs_core::rmapi::memory::Backing::Video { pte_kind, .. } => {
            let Ok((kind, read_only, volatile)) =
                nv_rs_core::rmapi::memory::resolve_mapping_pte_attrs(
                    true,
                    flags,
                    kind_override,
                    false,
                    true,
                    pte_kind,
                    dma_pte_kind,
                )
            else {
                return Err((ST_INVALID_ARGUMENT, 0, true));
            };
            let kind = gpu_pte_kind(g, kind);
            let empty_backing = nv_rs_core::rmapi::memory::backing_is_empty(mem.backing);
            // An empty backing names no frames, so its only valid PTE is the SMSKED_MESSAGE kind
            // whose address the GPU ignores. An explicit or virtual kind override that resolves
            // to any other kind would map physical VRAM page 0, which the caller does not own.
            if empty_backing
                && !nv_rs_core::rmapi::memory::empty_backing_kind_ok(
                    true,
                    flags,
                    kind_override,
                    pte_kind,
                    dma_pte_kind,
                )
            {
                return Err((ST_INVALID_ARGUMENT, 0, true));
            }
            // A compute object's MMIO page owns no frames: one SMSKED_MESSAGE PTE whose address
            // the GPU ignores (`kgrobjSetComputeMmio` describes it at `chid * 4 KiB`).
            let visit_res = if empty_backing {
                match g
                    .mem
                    .map4k_range_vram_flags_tracked(root, va, 0, pages_n, kind, read_only, volatile)
                {
                    Ok(()) => {
                        written_pages = pages_n;
                        Ok(())
                    }
                    Err((_, partial)) => {
                        written_pages = partial;
                        Err(nv_rs_abi::NvStatus(ST_NO_MEMORY))
                    }
                }
            } else {
                node.classes.memory.visit_video_range(
                    &mem,
                    aligned_off,
                    map_len,
                    |delta, phys, chunk| {
                        if (delta & 0xfff) != 0 || (phys & 0xfff) != 0 {
                            return Err(nv_rs_abi::NvStatus(ST_INVALID_ARGUMENT));
                        }
                        let chunk_pages = chunk.div_ceil(0x1000);
                        if let Err((_, partial)) = g.mem.map4k_range_vram_flags_tracked(
                            root,
                            va + delta,
                            phys,
                            chunk_pages,
                            kind,
                            read_only,
                            volatile,
                        ) {
                            written_pages = mapped_pages.saturating_add(partial);
                            return Err(nv_rs_abi::NvStatus(ST_NO_MEMORY));
                        }
                        mapped_pages = mapped_pages.saturating_add(chunk_pages);
                        written_pages = mapped_pages;
                        Ok(())
                    },
                )
            };
            visit_res.map_err(|st| st.0)
        }
        nv_rs_core::rmapi::memory::Backing::System {
            pages,
            gpu_cacheable,
            shared,
            pte_kind,
            ..
        } => {
            let Ok((kind, read_only, volatile)) =
                nv_rs_core::rmapi::memory::resolve_mapping_pte_attrs(
                    true,
                    flags,
                    kind_override,
                    true,
                    gpu_cacheable,
                    pte_kind,
                    dma_pte_kind,
                )
            else {
                return Err((ST_INVALID_ARGUMENT, 0, true));
            };
            let kind = gpu_pte_kind(g, kind);
            // shared pages and a GPU's RUSD buffer (written by GSP-RM, read by every 0xde object) map read-only
            let eff_ro = read_only || shared || node.classes.rusd.is_buffer(mem.gpu, pages);
            let start_pg = aligned_off >> 12;
            let mut batch = core::mem::MaybeUninit::<[u64; 64]>::uninit();
            let mut r = Ok(());
            while mapped_pages < pages_n {
                let n = (pages_n - mapped_pages).min(64);
                let ptr = batch.as_mut_ptr().cast::<u64>();
                let dma_rc = unsafe {
                    nv_rs_rmapi_os_page_dma_batch(g.gpu_id, pages, start_pg + mapped_pages, n, ptr)
                };
                if dma_rc != 0 {
                    r = Err(if dma_rc == ST_BUSY_RETRY {
                        ST_BUSY_RETRY
                    } else {
                        ST_INVALID_STATE
                    });
                    break;
                }
                let dmas = unsafe { core::slice::from_raw_parts(ptr, n as usize) };
                if let Err((_, partial)) = g.mem.map4k_range_sysmem_flags_tracked(
                    root,
                    va + (mapped_pages << 12),
                    dmas,
                    kind,
                    eff_ro,
                    volatile,
                ) {
                    written_pages = mapped_pages.saturating_add(partial);
                    r = Err(ST_NO_MEMORY);
                    break;
                }
                mapped_pages += n;
                written_pages = mapped_pages;
            }
            r
        }
        nv_rs_core::rmapi::memory::Backing::UserPages { pages, .. } => {
            let Ok((kind, read_only, volatile)) =
                nv_rs_core::rmapi::memory::resolve_mapping_pte_attrs(
                    true,
                    flags,
                    kind_override,
                    true,
                    false,
                    0,
                    dma_pte_kind,
                )
            else {
                return Err((ST_INVALID_ARGUMENT, 0, true));
            };
            let kind = gpu_pte_kind(g, kind);
            let start_pg = aligned_off >> 12;
            let mut batch = core::mem::MaybeUninit::<[u64; 64]>::uninit();
            let mut r = Ok(());
            while mapped_pages < pages_n {
                let n = (pages_n - mapped_pages).min(64);
                let ptr = batch.as_mut_ptr().cast::<u64>();
                let dma_rc = unsafe {
                    nv_rs_rmapi_os_page_dma_batch(g.gpu_id, pages, start_pg + mapped_pages, n, ptr)
                };
                if dma_rc != 0 {
                    r = Err(if dma_rc == ST_BUSY_RETRY {
                        ST_BUSY_RETRY
                    } else {
                        ST_INVALID_STATE
                    });
                    break;
                }
                let dmas = unsafe { core::slice::from_raw_parts(ptr, n as usize) };
                if let Err((_, partial)) = g.mem.map4k_range_sysmem_flags_tracked(
                    root,
                    va + (mapped_pages << 12),
                    dmas,
                    kind,
                    read_only,
                    volatile,
                ) {
                    written_pages = mapped_pages.saturating_add(partial);
                    r = Err(ST_NO_MEMORY);
                    break;
                }
                mapped_pages += n;
                written_pages = mapped_pages;
            }
            r
        }
        _ => return Ok(false),
    };
    if let Err(st) = res.and_then(|()| sync_dma_vas(g, root)) {
        let rollback_confirmed = written_pages == 0 || {
            let unmap = g.mem.unmap4k_range_opt(root, va, written_pages, dma_sparse);
            let sync = sync_dma_vas(g, root);
            unmap.is_ok() && sync.is_ok()
        };
        return Err((st, written_pages << 12, rollback_confirmed));
    }
    trace(
        b"map_dma -> GA10x PT (mem, va_page, pages, space)\0",
        h_mem,
        (va >> 12) as u32,
        pages_n as u32,
        space,
    );
    Ok(true)
}

fn sync_dev_dir(node: &mut Node, client: u32, binding: Ga10xMapSpaceBinding) {
    let (root, _, dev_default_handle) = binding;
    if let Some(dev_h) = dev_default_handle {
        let _ = node.classes.set_device_default_directory(
            client,
            dev_h,
            Some(nv_rs_core::rmapi::channel::PageDir {
                address: root,
                entries: 512,
                sysmem: false,
            }),
        );
    }
}

#[inline(never)]
fn post_map_memory_dma(
    node: &mut Node,
    os: &mut dyn nv_rs_core::rmapi::memory::OsMemory,
    engine: &mut dyn nv_rs_core::rmapi::channel::Engine,
    top: &[u8],
) -> Option<u32> {
    let client = rd(top, 0);
    let raw_dev = rd(top, 4);
    let h_dma = rd(top, 8);
    let h_mem = rd(top, 12);
    let mem_offset = rd64(top, 0x10);
    let req_len = rd64(top, 0x18);
    let flags = rd(top, 0x20);
    let kind_override = rd(top, 0x28);
    let raw_va = rd64(top, 0x30);
    let pending = node.pending_post_dma_map_info();
    let has_pending = pending.is_some();
    let (resolved_mem, _) = node.classes.resolve_memory_with_offset(client, h_mem);
    let Some(mem) = node.classes.memory.find(client, resolved_mem).or_else(|| {
        node.compute_mmio_object(client, h_mem, resolved_mem, pending.map(|(gpu, _)| gpu))
    }) else {
        node.abort_pending_post_dma_map(os, engine, 0, 0, false, true);
        return if has_pending {
            Some(ST_INVALID_STATE)
        } else {
            None
        };
    };
    // Select the GA10x handle using the mapping GPU (the DMA object's GPU / staged record GPU),
    // never `mem.gpu`, so cross-GPU sysmem maps into a GA10x VAS write PTEs on the mapping GPU
    // and never commit a staged record without confirmed PTE installation.
    let map_gpu = pending
        .map(|(gpu, _)| gpu)
        .or_else(|| {
            node.classes
                .memory
                .find(client, h_dma)
                .and_then(|m| (m.gpu != 0).then_some(m.gpu))
        })
        .or_else(|| {
            node.classes
                .ancestor_device(client, h_dma)
                .and_then(|d| (d.gpu_id != 0).then_some(d.gpu_id))
        })
        .or_else(|| {
            node.classes
                .find(client, raw_dev)
                .and_then(|e| (e.gpu_id != 0).then_some(e.gpu_id))
        })
        .unwrap_or(mem.gpu);
    let Some(g) = ga10x::get(map_gpu) else {
        if has_pending {
            node.abort_pending_post_dma_map(os, engine, 0, 0, false, true);
            return Some(ST_INVALID_STATE);
        }
        return None;
    };
    let committed_size = pending.map(|(_, size)| size);
    let prepared = prepare_ga10x_dma_map(
        node,
        g,
        map_gpu,
        client,
        raw_dev,
        h_dma,
        h_mem,
        mem_offset,
        req_len,
        flags,
        raw_va,
        committed_size,
    );
    let map = match prepared {
        Ok(Some(map)) => map,
        Ok(None) => {
            node.abort_pending_post_dma_map(os, engine, 0, 0, false, true);
            return Some(if has_pending { ST_INVALID_STATE } else { 0 });
        }
        Err((st, binding)) => {
            let (root, space_id) = binding.map_or((0, 0), |b| {
                sync_dev_dir(node, client, b);
                (b.0, b.1)
            });
            node.abort_pending_post_dma_map(os, engine, root, space_id, false, true);
            return Some(st);
        }
    };
    let (root, space_id, _) = map.binding;
    match map_dma_ga10x(node, g, &map, h_mem, flags, kind_override) {
        Ok(true) => {
            sync_dev_dir(node, client, map.binding);
            if let Some(st) = node.commit_pending_post_dma_map(os, engine, root, space_id) {
                Some(st.0)
            } else {
                node.classes
                    .bind_dma_map_space(client, h_dma, h_mem, map.va, root, space_id);
                Some(0)
            }
        }
        Ok(false) => {
            node.abort_pending_post_dma_map(os, engine, 0, 0, false, true);
            Some(if has_pending { ST_INVALID_STATE } else { 0 })
        }
        Err((st, touched_bytes, rollback_confirmed)) => {
            sync_dev_dir(node, client, map.binding);
            node.abort_pending_post_dma_map(
                os,
                engine,
                root,
                space_id,
                touched_bytes != 0,
                rollback_confirmed,
            );
            Some(st)
        }
    }
}

struct Ga10xDmaUnmap {
    root: u64,
    space_id: u64,
    va: u64,
    end: u64,
    sparse: bool,
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn prepare_ga10x_dma_unmap(
    node: &Node,
    g: &Ga10xGpu,
    client: u32,
    raw_dev: u32,
    h_dma: u32,
    h_mem: u32,
    raw_va: u64,
    req_sz: u64,
) -> Option<Ga10xDmaUnmap> {
    let page_off = raw_va & 0xfff;
    let va = raw_va & !0xfff;
    let dma_obj = node.classes.memory.find(client, h_dma);
    let mem_obj = if h_mem != 0 {
        let resolved = node.classes.resolve_memory_handle(client, h_mem);
        node.classes.memory.find(client, resolved)
    } else {
        None
    };
    let dev_mirror = find(client, raw_dev);
    let (explicit_space, range_sz, dma_sparse) = match dma_obj.map(|m| m.backing) {
        Some(nv_rs_core::rmapi::memory::Backing::Virtual {
            space,
            range,
            sparse,
            ..
        }) => (
            space,
            range.map_or(0, |r| r.last.saturating_sub(r.base).saturating_add(1)),
            sparse,
        ),
        _ => (0, 0, false),
    };
    let space = if explicit_space != 0 && objs::vas_root(g, client, explicit_space).is_some() {
        explicit_space
    } else if let Some(dev) = dev_mirror {
        if dev.class == 0x2080 {
            dev.parent
        } else {
            raw_dev
        }
    } else {
        explicit_space
    };
    let (root, space_id) = objs::vas_root_and_space_id(g, client, space)?;
    let sz = if req_sz != 0 {
        page_off.saturating_add(req_sz)
    } else if let Some(m) = mem_obj {
        m.size
    } else if node.classes.memory.last_unmap_dma_size != 0 {
        node.classes.memory.last_unmap_dma_size
    } else {
        range_sz
    };
    let va_end_excl = va.checked_add(sz)?;
    if sz == 0 || (va <= objs::KERNEL_CTX_VA_END && va_end_excl > objs::KERNEL_CTX_VA_START) {
        return None;
    }
    Some(Ga10xDmaUnmap {
        root,
        space_id,
        va,
        end: va_end_excl,
        sparse: dma_sparse,
    })
}

#[inline(never)]
fn unmap_dma_ga10x_no_flush(g: &mut Ga10xGpu, unmap: &Ga10xDmaUnmap) -> Result<(), i32> {
    const MAX_UNMAP_CHUNK: u64 = 0x10_0000;
    let total_pages = (unmap.end - unmap.va).div_ceil(0x1000);
    let mut done = 0u64;
    while done < total_pages {
        let chunk = (total_pages - done).min(MAX_UNMAP_CHUNK);
        let cur_va = unmap.va + (done << 12);
        g.mem
            .unmap4k_range_opt(unmap.root, cur_va, chunk, unmap.sparse)?;
        done += chunk;
    }
    Ok(())
}

/// Unmaps `hMemory` pages from the GA10x kernel-managed `0x90f1` VA space (or implicit device
/// default VAS) BEFORE `Node` removes the mapping record on `NV_ESC_RM_UNMAP_MEMORY_DMA` (`0x58`).
/// Returns `Some(status)` to fail the escape early (preserving the mapping record and backing)
/// if partial-unmap page-table demotion fails.
#[inline(never)]
fn pre_unmap_memory_dma(node: &Node, owner: u64, top: &[u8]) -> Option<u32> {
    let client = rd(top, 0);
    let raw_dev = rd(top, 4);
    let h_dma = rd(top, 8);
    let h_mem = rd(top, 12);
    let raw_va = rd64(top, 0x18);
    let req_sz = rd64(top, 0x20);
    let dma_obj = node.classes.memory.find(client, h_dma);
    let resolved_mem = if h_mem != 0 {
        node.classes.resolve_memory_handle(client, h_mem)
    } else {
        0
    };
    let mem_obj = if resolved_mem != 0 {
        node.classes.memory.find(client, resolved_mem)
    } else {
        None
    };
    let dev_mirror = find(client, raw_dev);
    let gpu = dma_obj
        .or(mem_obj)
        .map(|m| m.gpu)
        .or_else(|| dev_mirror.map(|d| d.gpu))?;
    if find_root(gpu, client).is_none_or(|r| r.owner != owner) {
        return None;
    }
    let g = ga10x::get(gpu)?;
    let page_off = raw_va & 0xfff;
    let va_aligned = raw_va & !0xfff;
    // Look up the live `DmaMapping` before `Node` removes it so `req_sz == 0` uses the exact
    // recorded `mapped_size` and interior partial unmaps (which `Node` rejects) do not touch PTEs.
    let Some(dm) = node.classes.memory.dma_mappings.iter().flatten().find(|m| {
        m.client == client && m.dma == h_dma && m.memory == h_mem && m.base == va_aligned
    }) else {
        return None;
    };
    // Match `Node::unmap_memory_dma` + `take_dma_va`: full `mapped_size` when `req_sz == 0`,
    // otherwise checked page-rounded `page_off + req_sz` capped at `mapped_size`. Passing
    // `va_aligned` ensures `prepare_ga10x_dma_unmap` sees `page_off == 0` and does not add
    // `page_off` twice.
    let effective_sz = if req_sz == 0 {
        dm.mapped_size
    } else {
        let Some(span) = page_off.checked_add(req_sz) else {
            return Some(ST_INVALID_ARGUMENT);
        };
        let Some(aligned) = span.div_ceil(0x1000).checked_mul(0x1000) else {
            return Some(ST_INVALID_ARGUMENT);
        };
        aligned.min(dm.mapped_size)
    };
    let space_id = node
        .classes
        .find_dma_map(client, h_dma, h_mem, va_aligned)
        .map_or(0, |r| r.space_id);
    let unmap = prepare_ga10x_dma_unmap(
        node,
        g,
        client,
        raw_dev,
        h_dma,
        h_mem,
        va_aligned,
        effective_sz,
    )?;
    if unmap_dma_ga10x_no_flush(g, &unmap).is_err() {
        let _ = g.mem.fb_flush();
        let _ = g.mem.tlb_invalidate(unmap.root);
        return Some(ST_NO_MEMORY);
    }
    if g.mem.fb_flush().is_err() || g.mem.tlb_invalidate(unmap.root).is_err() {
        return Some(ST_TIMEOUT);
    }
    record_pre_unmapped_dma(gpu, unmap.root, space_id, va_aligned, effective_sz);
    None
}

/// Records a host-side `NV_MEMORY_MAPPER` (`0x00fe`) instance allocated under a GA10x subdevice
/// (`memmapperConstruct_IMPL` `0x250830`: `+0x00` `hSemaphoreSurface`, `+0x04` `maxQueueSize`,
/// `+0x08` `hNotificationMemory`, `+0x10` `notificationOffset`).
#[inline(never)]
fn post_alloc_mem_mapper(
    node: &Node,
    client: u32,
    parent: u32,
    object: u32,
    params: &[u8],
    owner: u64,
) -> Option<u32> {
    let par = find(client, parent)?;
    if params.len() < 24 {
        return Some(ST_INVALID_ARGUMENT);
    }
    let h_semsurf = rd(params, 0);
    let max_queue_size = rd(params, 4);
    let handle = rd(params, 8);
    let offset = rd64(params, 16);
    if max_queue_size == 0
        || mem_mapper_semsurf(node, client, h_semsurf).is_none()
        || offset & 3 != 0
    {
        return Some(ST_INVALID_ARGUMENT);
    }
    let Some(semsurf_instance) = node.server.resource_instance_id(client, h_semsurf) else {
        return Some(ST_INVALID_OBJECT_HANDLE);
    };
    let Some(instance) = node.server.resource_instance_id(client, handle) else {
        return Some(ST_INVALID_OBJECT_HANDLE);
    };
    let Some(memory) = node.classes.memory.find(client, handle) else {
        return Some(ST_INVALID_ARGUMENT);
    };
    if offset.checked_add(4).is_none_or(|end| end > memory.size)
        || !matches!(
            memory.backing,
            Backing::System { .. }
                | Backing::UserPages { writable: true, .. }
                | Backing::Video { .. }
        )
    {
        return Some(ST_INVALID_ARGUMENT);
    }
    let notification = MemMapperNotification {
        handle,
        instance,
        offset,
    };
    let h_device = if par.class == 0x2080 {
        par.parent
    } else {
        parent
    };
    let Some(slot) = mem_mappers().iter_mut().find(|m| !m.used) else {
        return Some(ST_NO_MEMORY);
    };
    *slot = MemMapper {
        used: true,
        gpu: par.gpu,
        owner,
        client,
        parent,
        object,
        h_device,
        h_semsurf,
        semsurf_instance,
        notification,
        notification_pending: false,
        queue: MemMapperQueue::with_max_size(max_queue_size),
    };
    trace(
        b"alloc mem_mapper 0x00fe (client, obj, semsurf, qsz)\0",
        client,
        object,
        h_semsurf,
        max_queue_size,
    );
    Some(0)
}

#[inline(never)]
fn sync_dma_vas(g: &Ga10xGpu, root: u64) -> Result<(), u32> {
    g.mem
        .fb_flush()
        .and_then(|()| g.mem.tlb_invalidate(root))
        .map_err(|_| ST_TIMEOUT)
}

/// Resolves the `NV_SEMAPHORE_SURFACE` backing record and slot count for a `MemMapper`.
#[inline(never)]
fn mem_mapper_semsurf(
    node: &Node,
    client: u32,
    h_semsurf: u32,
) -> Option<(nv_rs_core::rmapi::gpu::SemSurfEntry, u64)> {
    let en = node.classes.find(client, h_semsurf)?;
    if en.kind != nv_rs_core::rmapi::gpu::Kind::SemaphoreSurface {
        return None;
    }
    let rec = node.classes.find_semsurf(en.instance)?;
    let slots = node.classes.semsurf_slot_count(&rec)?;
    Some((rec, slots))
}

#[inline]
fn decode_mm_op(params: &[u8], off: usize) -> MemMapperNode {
    let raw_type = rd(params, off);
    match raw_type {
        1 => MemMapperNode {
            used: true,
            op_type: 1,
            next: 0,
            h_virt: rd(params, off + 0x08),
            h_phys: rd(params, off + 0x18),
            dma_flags: rd(params, off + 0x30) | 0x8000,
            kind_override: rd(params, off + 0x34),
            virt_off: rd64(params, off + 0x10),
            phys_off: rd64(params, off + 0x20),
            size: rd64(params, off + 0x28),
            ..MemMapperNode::EMPTY
        },
        2 => MemMapperNode {
            used: true,
            op_type: 2,
            next: 0,
            h_virt: rd(params, off + 0x08),
            h_phys: 0,
            dma_flags: rd(params, off + 0x20),
            kind_override: 0,
            virt_off: rd64(params, off + 0x10),
            phys_off: 0,
            size: rd64(params, off + 0x18),
            ..MemMapperNode::EMPTY
        },
        3 | 4 => MemMapperNode {
            used: true,
            op_type: raw_type as u8,
            next: 0,
            h_virt: rd(params, off + 0x08),
            h_phys: 0,
            dma_flags: 0,
            kind_override: 0,
            virt_off: rd64(params, off + 0x10),
            phys_off: 0,
            size: 0,
            ..MemMapperNode::EMPTY
        },
        _ => MemMapperNode::EMPTY,
    }
}

fn verify_mem_mapper_op(node: &Node, mm: MemMapper, op: &MemMapperNode) -> Result<(), u32> {
    if matches!(op.op_type, 3 | 4)
        && node.server.resource_instance_id(mm.client, mm.h_semsurf) != Some(mm.semsurf_instance)
    {
        return Err(ST_INVALID_OBJECT_HANDLE);
    }
    node.classes
        .verify_mem_mapper_op(mm.client, mm.h_semsurf, op)
        .map_err(|st| st.0)
}

#[inline(never)]
fn exec_mm_map(
    node: &mut Node,
    engine: &mut dyn Engine,
    mm: MemMapper,
    op: &MemMapperNode,
) -> Result<bool, u32> {
    let Some(Backing::Virtual {
        range: Some(ext), ..
    }) = node
        .classes
        .memory
        .find(mm.client, op.h_virt)
        .map(|m| m.backing)
    else {
        return Err(ST_INVALID_ARGUMENT);
    };
    if op.size == 0 || (op.virt_off & 0xfff) != 0 || (op.size & 0xfff) != 0 {
        return Err(ST_INVALID_ARGUMENT);
    }
    let (resolved_phys, ctx_off) = node
        .classes
        .resolve_memory_with_offset(mm.client, op.h_phys);
    let eff_phys_off = op
        .phys_off
        .checked_add(ctx_off)
        .ok_or(ST_INVALID_ARGUMENT)?;
    let phys = node
        .classes
        .memory
        .find(mm.client, resolved_phys)
        .ok_or(ST_INVALID_ARGUMENT)?;
    if eff_phys_off > phys.size || op.size > phys.size - eff_phys_off {
        return Err(ST_INVALID_ARGUMENT);
    }
    let span = (eff_phys_off & 0xfff)
        .checked_add(op.size)
        .and_then(|s| s.div_ceil(0x1000).checked_mul(0x1000))
        .ok_or(ST_INVALID_ARGUMENT)?;
    let va = ext
        .base
        .checked_add(op.virt_off)
        .ok_or(ST_INVALID_ARGUMENT)?;
    if va.checked_add(span - 1).is_none_or(|end| end > ext.last) {
        return Err(ST_INVALID_ARGUMENT);
    }

    let g = ga10x::get(mm.gpu).ok_or(ST_INVALID_STATE)?;
    let map = match prepare_ga10x_dma_map(
        node,
        g,
        mm.gpu,
        mm.client,
        mm.h_device,
        op.h_virt,
        op.h_phys,
        op.phys_off,
        op.size,
        op.dma_flags,
        va,
        None,
    ) {
        Ok(Some(map)) => map,
        Ok(None) => return Ok(true),
        Err((st, binding)) => {
            if let Some(binding) = binding {
                sync_dev_dir(node, mm.client, binding);
            }
            return classify_mm_map_result(Err((nv_rs_abi::NvStatus(st), true)));
        }
    };
    let (root, space_id, _) = map.binding;
    sync_dev_dir(node, mm.client, map.binding);
    let os = &mut crate::rmapi_node::memory_os::KernelOs;
    let pin = match node.admit_mem_mapper_dma_map(
        os,
        engine,
        mm.client,
        op.h_virt,
        mm.gpu,
        root,
        space_id,
        map.va,
        map.span,
        map.mem.gpu,
        map.mem.size,
        map.mem.backing,
    ) {
        Ok(pin) => pin,
        Err(st) => return classify_mm_map_result(Err((st, true))),
    };
    let outcome = ga10x::get(mm.gpu)
        .ok_or((ST_INVALID_STATE, 0, true))
        .and_then(|g| map_dma_ga10x(node, g, &map, op.h_phys, op.dma_flags, op.kind_override))
        .and_then(|mapped| {
            if mapped {
                Ok(())
            } else {
                Err((ST_INVALID_ARGUMENT, 0, true))
            }
        })
        .map_err(|(st, touched, confirmed)| (nv_rs_abi::NvStatus(st), touched, confirmed));
    node.complete_mem_mapper_dma_map(os, engine, pin, map.dma_sparse, outcome)
}

/// Executes one decoded `MemMapperNode` without blocking the RM API node lock.
#[inline(never)]
fn exec_mm_op(
    node: &mut Node,
    engine: &mut dyn Engine,
    mm: MemMapper,
    op: &MemMapperNode,
    signaled: &mut bool,
) -> Result<bool, u32> {
    verify_mem_mapper_op(node, mm, op)?;
    if op.op_type == 1 {
        let result = exec_mm_map(node, engine, mm, op);
        if matches!(result, Ok(false)) {
            if let Some(g) = ga10x::get(mm.gpu) {
                crate::ga10x_events::arm(g);
            }
        }
        return result;
    }
    let g = ga10x::get(mm.gpu).ok_or(ST_INVALID_STATE)?;
    match op.op_type {
        // 2: UNMAP
        2 => {
            let ext = match node
                .classes
                .memory
                .find(mm.client, op.h_virt)
                .map(|m| m.backing)
            {
                Some(nv_rs_core::rmapi::memory::Backing::Virtual {
                    range: Some(ext), ..
                }) => ext,
                _ => return Err(ST_INVALID_ARGUMENT),
            };
            if op.size == 0 || (op.virt_off & 0xfff) != 0 || (op.size & 0xfff) != 0 {
                return Err(ST_INVALID_ARGUMENT);
            }
            let Some(va) = ext.base.checked_add(op.virt_off) else {
                return Err(ST_INVALID_ARGUMENT);
            };
            let Some(end_incl) = va.checked_add(op.size - 1) else {
                return Err(ST_INVALID_ARGUMENT);
            };
            if va < ext.base || end_incl > ext.last {
                return Err(ST_INVALID_ARGUMENT);
            }
            let Some(unmap) =
                prepare_ga10x_dma_unmap(node, g, mm.client, mm.h_device, op.h_virt, 0, va, op.size)
            else {
                return Ok(true);
            };
            // Live RMAPI DMA mappings must be unmapped via NV04_UNMAP_MEMORY_DMA.
            node.check_mem_mapper_dma_ownership(
                mm.client,
                op.h_virt,
                mm.gpu,
                unmap.root,
                unmap.space_id,
                unmap.va..unmap.end,
            )
            .map_err(|st| st.0)?;
            let result = unmap_dma_ga10x_no_flush(g, &unmap);
            sync_dma_vas(g, unmap.root)?;
            result.map_err(|_| ST_NO_MEMORY)?;
            Ok(true)
        }
        // 3: SEMAPHORE_WAIT (non-blocking check; lowers monitoredFenceThreshold on block)
        3 => {
            let sem_idx = u64::from(op.h_virt);
            let wait_val = op.virt_off;
            let Some((rec, slots)) = mem_mapper_semsurf(node, mm.client, mm.h_semsurf) else {
                return Err(ST_INVALID_ARGUMENT);
            };
            if sem_idx >= slots {
                return Err(ST_INVALID_ARGUMENT);
            }
            let mut cur = match node.classes.read_semsurf_value(
                &rec,
                sem_idx,
                &mut crate::rmapi_node::memory_os::KernelOs,
            ) {
                Ok(v) => v,
                Err(st) if st == nv_rs_core::rmapi::status::BUSY_RETRY => {
                    crate::ga10x_events::arm(g);
                    return Ok(false);
                }
                Err(_) => 0,
            };
            if cur < wait_val {
                // Lower Ampere+ monitoredFenceThreshold (+0x10) so the GPU immediately raises
                // a non-stall IRQ when it writes >= wait_val, then re-read cur to close any race.
                let st = node.classes.lower_semsurf_threshold(
                    &rec,
                    sem_idx,
                    wait_val,
                    &mut crate::rmapi_node::memory_os::KernelOs,
                );
                if st != nv_rs_core::rmapi::status::OK {
                    return Err(st.0);
                }
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                cur = match node.classes.read_semsurf_value(
                    &rec,
                    sem_idx,
                    &mut crate::rmapi_node::memory_os::KernelOs,
                ) {
                    Ok(v) => v,
                    Err(st) if st == nv_rs_core::rmapi::status::BUSY_RETRY => {
                        crate::ga10x_events::arm(g);
                        return Ok(false);
                    }
                    Err(_) => 0,
                };
            }
            if cur >= wait_val {
                node.classes.update_semsurf_threshold(
                    &rec,
                    sem_idx,
                    &mut crate::rmapi_node::memory_os::KernelOs,
                );
                Ok(true)
            } else {
                crate::ga10x_events::arm(g);
                Ok(false)
            }
        }
        // 4: SEMAPHORE_SIGNAL
        4 => {
            let sem_idx = u64::from(op.h_virt);
            let sig_val = op.virt_off;
            let Some((rec, slots)) = mem_mapper_semsurf(node, mm.client, mm.h_semsurf) else {
                return Err(ST_INVALID_ARGUMENT);
            };
            if sem_idx >= slots {
                return Err(ST_INVALID_ARGUMENT);
            }
            if let Err(st) = node.classes.write_semsurf_value(
                &rec,
                sem_idx,
                sig_val,
                &mut crate::rmapi_node::memory_os::KernelOs,
            ) {
                return Err(if st == nv_rs_core::rmapi::status::BUSY_RETRY {
                    ST_BUSY_RETRY
                } else {
                    ST_INVALID_STATE
                });
            }
            crate::ga10x_events::arm(g);
            *signaled = true;
            Ok(true)
        }
        _ => Err(ST_INVALID_ARGUMENT),
    }
}

/// Drains ready queued operations on `MEM_MAPPERS[idx]`. Returns `(signaled_any, still_pending)`.
#[inline(never)]
fn pump_mem_mapper(
    node: &mut Node,
    engine: &mut dyn Engine,
    idx: usize,
    remaining: &mut usize,
) -> (bool, bool) {
    let mm = mem_mappers()[idx];
    if !mm.used || mem_mapper_teardown_paused(node, &mm) {
        return (false, false);
    }
    if mm.queue.q_head == 0 {
        return (false, publish_mem_mapper_failure(node, idx));
    }
    if ga10x::get(mm.gpu).is_none() {
        return (false, false);
    }
    let mut signaled = false;
    let pending = drain_mem_mapper(idx, remaining, |op| {
        exec_mm_op(node, engine, mm, op, &mut signaled)
    });
    (signaled, publish_mem_mapper_failure(node, idx) || pending)
}

fn drain_mem_mapper(
    idx: usize,
    remaining: &mut usize,
    mut exec: impl FnMut(&MemMapperNode) -> Result<bool, u32>,
) -> bool {
    while *remaining != 0 {
        let Some(&op) = mem_mappers()[idx].queue.peek(mm_pool()) else {
            break;
        };
        *remaining -= 1;
        let result = match exec(&op) {
            Err(ST_BUSY_RETRY) => Ok(false),
            other => other,
        };
        let mm = &mut mem_mappers()[idx];
        if !mm
            .queue
            .apply_op_outcome(mm_pool(), mm_pending_count(), result)
        {
            mm.notification_pending |= mm.queue.failed_status != 0;
            break;
        }
    }
    mem_mappers()[idx].queue.q_head != 0
}

fn fail_mem_mapper(idx: usize, status: u32) {
    let mm = &mut mem_mappers()[idx];
    mm.queue.failed_status = status;
    mm.notification_pending = true;
    mm_clear_queue(idx);
}

#[inline(never)]
fn publish_mem_mapper_failure(node: &Node, idx: usize) -> bool {
    let mm = &mut mem_mappers()[idx];
    let client = mm.client;
    let object = mm.object;
    mm.publish_failure(|notification, status| {
        let st = write_mem_mapper_status(node, client, notification, status);
        if st != 0 && st != ST_BUSY_RETRY {
            trace(
                b"mem_mapper failure notification (client, obj, failure, status)\0",
                client,
                object,
                status,
                st,
            );
        }
        st
    });
    mm.notification_pending
}

fn write_mem_mapper_status(
    node: &Node,
    client: u32,
    notification: MemMapperNotification,
    status: u32,
) -> u32 {
    let MemMapperNotification {
        handle,
        instance,
        offset,
    } = notification;
    if node.server.resource_instance_id(client, handle) != Some(instance) {
        return ST_INVALID_OBJECT_HANDLE;
    }
    let Some(memory) = node.classes.memory.find(client, handle) else {
        return ST_INVALID_OBJECT_HANDLE;
    };
    match memory.backing {
        Backing::System { pages, .. }
        | Backing::UserPages {
            pages,
            writable: true,
            ..
        } => {
            crate::rmapi_node::memory_os::KernelOs
                .kernel_write(memory.gpu, pages, offset, &status.to_le_bytes())
                .0
        }
        Backing::Video { .. } => {
            let Some((address, 4..)) = node.classes.memory.video_phys_at(&memory, offset) else {
                return ST_INVALID_STATE;
            };
            let Some(g) = ga10x::get(memory.gpu) else {
                return ST_INVALID_STATE;
            };
            g.mem.wr32(address, status);
            g.mem.rd32(address);
            0
        }
        _ => ST_INVALID_STATE,
    }
}

/// Pumps all `NV_MEMORY_MAPPER` instances with queued operations. Returns `(signaled_any, any_pending)`.
#[inline(never)]
fn pump_all_mem_mappers(
    node: &mut Node,
    engine: &mut dyn Engine,
    gpu_filter: Option<u32>,
    remaining: &mut usize,
) -> (bool, bool) {
    let mut next_slot = match gpu_filter {
        Some(id) => ga10x::get(id).map_or(0, |gpu| gpu.mem_mapper_next_slot),
        None => unsafe { MM_PUMP_CURSOR },
    };
    let result = pump_mapper_slots(
        &mut next_slot,
        MAX_MEM_MAPPERS,
        remaining,
        |slot, remaining| {
            let mm = mem_mappers()[slot];
            if !mm.used
                || (mm.queue.q_head == 0 && !mm.notification_pending)
                || mem_mapper_teardown_paused(node, &mm)
            {
                return (false, false);
            }
            if gpu_filter.is_some_and(|id| id != mm.gpu) {
                return (false, true);
            }
            pump_mem_mapper(node, engine, slot, remaining)
        },
    );
    match gpu_filter {
        Some(id) => {
            if let Some(gpu) = ga10x::get(id) {
                gpu.mem_mapper_next_slot = next_slot;
            }
        }
        None => unsafe { MM_PUMP_CURSOR = next_slot },
    }
    result
}

/// Handles host-side `NV_MEMORY_MAPPER` (`0x00fe`) controls:
/// - `0x00fe_0102` (`NV00FE_CTRL_CMD_RESIZE_QUEUE`, 4 B)
/// - `0x00fe_0101` (`NV00FE_CTRL_CMD_SUBMIT_OPERATIONS`, 229,392 B = `0x3_8010`)
#[inline(never)]
fn handle_mem_mapper_ctrl(
    node: &mut Node,
    engine: &mut dyn Engine,
    owner: u64,
    client: u32,
    object: u32,
    cmd: u32,
    params: &mut [u8],
) -> Option<u32> {
    let idx = mem_mappers()
        .iter()
        .position(|m| m.used && m.client == client && m.object == object)?;
    let mm = mem_mappers()[idx];
    if mm.owner != owner {
        return None;
    }
    if cmd == 0x00fe_0102 {
        if params.len() < 4 {
            return Some(ST_INVALID_ARGUMENT);
        }
        let new_sz = rd(params, 0);
        if new_sz == 0 {
            return Some(ST_INVALID_ARGUMENT);
        }
        mem_mappers()[idx].queue.max_queue_size = new_sz;
        return Some(0);
    }
    // 0x00fe_0101: NV00FE_CTRL_CMD_SUBMIT_OPERATIONS
    // +0x00000: operationsCount (u32, <= 0x1000)
    // +0x00008: operations[4096] (stride 0x38 = 56 bytes)
    // +0x38008: operationsProcessedCount (u32, output)
    if params.len() < 0x3_800c {
        return Some(ST_INVALID_ARGUMENT);
    }
    let ops_count = rd(params, 0);
    if ops_count > 0x1000 {
        return Some(ST_INVALID_ARGUMENT);
    }
    // Drain any previously queued ops that are now ready before processing this batch.
    let mut remaining = MAX_MM_OPS_PER_DRAIN;
    let (mut signaled_any, mut queueing) = pump_mem_mapper(node, engine, idx, &mut remaining);
    if mem_mappers()[idx].queue.failed_status != 0 {
        let st = mem_mappers()[idx].queue.failed_status;
        wr(params, 0x3_8008, 0);
        return Some(st);
    }
    ga10x::get(mm.gpu)?;
    let mut processed: u32 = 0;
    let mut ret_st: u32 = 0;
    for i in 0..(ops_count as usize) {
        let off = 8 + i * 56;
        let mut op = decode_mm_op(params, off);
        if op.op_type == 0 {
            ret_st = ST_INVALID_ARGUMENT;
            break;
        }
        node.classes
            .stamp_mem_mapper_op(mm.client, mm.h_semsurf, &mut op);
        queueing |= remaining == 0;
        if queueing {
            if let Err(st) = verify_mem_mapper_op(node, mm, &op) {
                ret_st = st;
                break;
            }
            if !mm_push(idx, op) {
                ret_st = ST_NO_MEMORY;
                break;
            }
            processed += 1;
            continue;
        }
        remaining -= 1;
        match exec_mm_op(node, engine, mm, &op, &mut signaled_any) {
            Ok(true) => {
                processed += 1;
            }
            Ok(false) => {
                if !mm_push(idx, op) {
                    ret_st = ST_NO_MEMORY;
                    break;
                }
                queueing = true;
                processed += 1;
            }
            Err(st) => {
                ret_st = st;
                break;
            }
        }
    }
    wr(params, 0x3_8008, processed);
    if signaled_any || queueing {
        let (fired_any, still_waiting) =
            poll_semsurf_waiters_and_queue(node, engine, None, &mut remaining);
        if fired_any && owner == KERNEL_MODESET_OWNER {
            unsafe extern "C" {
                fn nv_rs_rmapi_engine_events_now();
            }
            unsafe { nv_rs_rmapi_engine_events_now() };
        } else if still_waiting {
            unsafe extern "C" {
                fn nv_rs_rmapi_engine_events_later();
            }
            unsafe { nv_rs_rmapi_engine_events_later() };
        }
    }
    trace(
        b"mem_mapper submit 0x00fe0101 (obj, ops, processed, st)\0",
        object,
        ops_count,
        processed,
        ret_st,
    );
    Some(ret_st)
}

/// Sparsifies the GPU page tables covering a newly allocated `FLAG_SPARSE` virtual range
/// (`NVOS32_ALLOC_FLAGS_SPARSE`, `0x50a0` via `RM_ALLOC` or `VID_HEAP` `ALLOC_SIZE`).
#[inline(never)]
fn post_alloc_virtual_sparse(
    node: &mut Node,
    client: u32,
    raw_parent: u32,
    handle: u32,
) -> Option<u32> {
    let mem = node.classes.memory.find(client, handle)?;
    let (explicit_space, range) = match mem.backing {
        nv_rs_core::rmapi::memory::Backing::Virtual {
            space,
            range: Some(ext),
            sparse: true,
            ..
        } => (space, ext),
        _ => return None,
    };
    let g = ga10x::get(mem.gpu)?;
    let (space, dev_default_handle) =
        if explicit_space != 0 && objs::vas_root(g, client, explicit_space).is_some() {
            (explicit_space, None)
        } else if let Some(dev) = find(client, raw_parent) {
            let device = if dev.class == 0x2080 {
                dev.parent
            } else {
                raw_parent
            };
            let dev_space_id = node.classes.device_default_space_id(client, device);
            match objs::ensure_device_vas_kernel_side(g, client, device, dev_space_id) {
                Ok((0, _)) => (device, Some(device)),
                Ok((st, _)) => return Some(st),
                Err(e) => return Some(status(Err(e))),
            }
        } else {
            (explicit_space, None)
        };
    let root = objs::vas_root(g, client, space)?;
    if let Some(dev_h) = dev_default_handle {
        let _ = node.classes.set_device_default_directory(
            client,
            dev_h,
            Some(nv_rs_core::rmapi::channel::PageDir {
                address: root,
                entries: 512,
                sysmem: false,
            }),
        );
    }
    let len = range.last.saturating_sub(range.base).saturating_add(1);
    if g.mem.sparsify_range(root, range.base, len).is_err() {
        return Some(ST_NO_MEMORY);
    }
    let _ = g.mem.fb_flush();
    let _ = g.mem.tlb_invalidate(root);
    trace(
        b"sparse virtual alloc -> GA10x PT (handle, va_hi, pages, space)\0",
        handle,
        (range.base >> 32) as u32,
        (len >> 12) as u32,
        space,
    );
    Some(0)
}

/// Clears sparse PDE/PTE entries back to `0` (`INVALID`) before freeing a `FLAG_SPARSE`
/// `0x50a0` virtual range on a GA10x GPU. Returns `Some(ST_NO_MEMORY)` if splitting a partial
/// sparse PDE/PTE fails so the caller preserves the reservation and can retry.
#[inline(never)]
fn pre_free_virtual_sparse(
    node: &Node,
    client: u32,
    raw_parent: u32,
    handle: u32,
    owner: u64,
) -> Option<u32> {
    let mem = node.classes.memory.find(client, handle)?;
    let (explicit_space, range) = match mem.backing {
        nv_rs_core::rmapi::memory::Backing::Virtual {
            space,
            range: Some(ext),
            sparse: true,
            ..
        } => (space, ext),
        _ => return None,
    };
    if find_root(mem.gpu, client).is_none_or(|r| r.owner != owner) {
        return None;
    }
    let g = ga10x::get(mem.gpu)?;
    let space = if explicit_space != 0 && objs::vas_root(g, client, explicit_space).is_some() {
        explicit_space
    } else if let Some(dev) = find(client, raw_parent) {
        if dev.class == 0x2080 {
            dev.parent
        } else {
            raw_parent
        }
    } else {
        explicit_space
    };
    let (root, vas_space_id) = objs::vas_root_and_space_id(g, client, space)?;
    let node_space_id = node
        .classes
        .resolve_space_id(client, explicit_space, raw_parent, handle);
    if node
        .classes
        .has_other_sparse_virtual_ref(
            client,
            handle,
            mem.gpu,
            explicit_space,
            root,
            node_space_id,
            range,
            mem.duped,
        )
        .is_some()
    {
        return None;
    }
    let receipt_space_id = if vas_space_id != 0 {
        vas_space_id
    } else {
        node_space_id
    };
    let len = range.last.saturating_sub(range.base).saturating_add(1);
    let res = g.mem.unsparsify_range(root, range.base, len);
    let flush_ok = g.mem.fb_flush().is_ok();
    let tlb_ok = g.mem.tlb_invalidate(root).is_ok();
    if res.is_err() {
        Some(ST_NO_MEMORY)
    } else {
        if flush_ok && tlb_ok {
            record_pre_unmapped_dma(mem.gpu, root, receipt_space_id, range.base, len);
        }
        None
    }
}

/// The classes that live in GSP-RM on Turing–Blackwell GPUs (nvdriver keeps a placeholder for the handle).
fn gsp_only(class: u32) -> bool {
    matches!(class, 0xa06c | 0x9067 | 0x9072 | 0x2081 | 0x9096)
        || is_gsp_channel_class(class)
        || is_gsp_gr_class(class)
        || is_gsp_copy_class(class)
        || is_gsp_2d_i2m_class(class)
        || is_gsp_display_class(class)
        || is_gsp_sync_export_class(class)
        || is_gsp_media_class(class)
}

/// The mirror of an allocation; `Some(status)` when it concerned a GA10x GPU (non-zero: the escape fails).
#[inline(never)]
fn post_alloc(
    node: &mut Node,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    params: &mut [u8],
    owner: u64,
) -> Option<u32> {
    let mirror = |gpu: u32| Mirror {
        used: true,
        dying: false,
        unconfirmed: false,
        quarantined: false,
        gpu,
        owner,
        client,
        parent,
        object,
        class,
        engine_id: 0,
        descendant_alloc_key: 0,
        cuda_limit_refcnt: 0,
        cuda_limit_desynced: false,
        free_confirmed: false,
        retry_after_ns: 0,
        next: 0,
    };
    match class {
        0x80 => {
            let gpu = node.classes.find(client, object)?.gpu_id;
            let g = ga10x::get(gpu)?;
            let need = 1 + usize::from(find_root(gpu, client).is_none());
            if !has_mirror_slots(need) {
                return Some(ST_NO_MEMORY);
            }
            if !ensure_client(g, client, owner) {
                return Some(ST_INVALID_STATE);
            }
            // NV0080_ALLOC_PARAMETERS (56 bytes): GSP-RM has one device (deviceId = 0).
            // Preserve hClientShare when it refers to this client or another client already
            // mirrored on this GPU (e.g. NVENC/NVDEC self-share `hClientShare == client` for
            // a per-device default VA space, matching `deviceConstruct_IMPL`).
            let p = scratch(56);
            fw::copy(p, params);
            wr(p, 0, 0);
            let h_share = rd(p, 4);
            if h_share != 0 && h_share != client && find_root(gpu, h_share).is_none() {
                wr(p, 4, 0);
            }
            let (h_tgt_cli, h_tgt_dev) = (rd(p, 8), rd(p, 12));
            if h_tgt_cli != 0 && !find(h_tgt_cli, h_tgt_dev).is_some_and(|m| m.gpu == gpu) {
                wr(p, 8, 0);
                wr(p, 12, 0);
            }
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc device (client, hClientShare, flags, vaMode)\0",
                client,
                rd(params, 4),
                rd(params, 16),
                rd(params, 48),
            );
            trace(
                b"alloc device (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            Some(record(g, mirror(gpu)).err().unwrap_or(0))
        }
        0x2080 => {
            let dev = find(client, parent)?;
            let g = ga10x::get(dev.gpu)?;
            if !has_mirror_slots(1) {
                return Some(ST_NO_MEMORY);
            }
            let p = scratch(4); // NV2080_ALLOC_PARAMETERS: subDeviceId 0
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc subdevice (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            Some(record(g, mirror(dev.gpu)).err().unwrap_or(0))
        }
        // FERMI_VASPACE_A: forwarded with the user's parameters (NV_VASPACE_ALLOCATION_PARAMETERS, 0x38 bytes). One
        // UVM will own (flags IS_EXTERNALLY_OWNED 0x8) gets its page directory from UVM later
        // (NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY); any other gets the kernel side's, with GSP-RM's reserved range.
        0x90f1 => {
            let par = find(client, parent)?;
            let g = ga10x::get(par.gpu)?;
            if !has_mirror_slots(1) {
                return Some(ST_NO_MEMORY);
            }
            let p = scratch(0x38);
            let n = params.len().min(0x38);
            fw::copy(&mut p[..n], &params[..n]);
            let flags = rd(p, 4);
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc VA space (client, object, flags, status)\0",
                client,
                object,
                flags,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            if let Err(st) = record(g, mirror(par.gpu)) {
                return Some(st);
            }
            if flags & 0x8 == 0 {
                let space_id = node.classes.space_id_of(client, object);
                let k = objs::vas_kernel_side(g, client, parent, object, space_id);
                trace(
                    b"VA space directories (object, root, status)\0",
                    object,
                    k.map_or(0, |(_, root)| (root >> 12) as u32),
                    err(k.map(|(st, _)| st)),
                    0,
                );
                if k.map(|(st, _)| st) != Ok(0) {
                    // Only release kernel-side VA tables if GSP-RM confirmed freeing the VA space;
                    // otherwise keep any retained PD root until client free / GPU stop.
                    let freed = rm_free_confirmed(g.rm_free(client, parent, object));
                    drop_subtree(&mut node.gpu_nice, Some(g), freed, par.gpu, client, object);
                    return Some(status(k.map(|(st, _)| st)).max(ST_INVALID_STATE));
                }
                if let Ok((0, root)) = k {
                    if root != 0 {
                        let _ = node.classes.set_split_vas_directory(
                            client,
                            object,
                            Some(nv_rs_core::rmapi::channel::PageDir {
                                address: root,
                                entries: 512,
                                sysmem: false,
                            }),
                        );
                    }
                }
            }
            Some(0)
        }
        // Channel group, context share, channel, compute/3D/2D/I2M, copy, SW display, and video/media objects:
        // GSP-RM's, with the kernel-side parts.
        c if matches!(c, 0xa06c | 0x9067 | 0x9072)
            || is_gsp_channel_class(c)
            || is_gsp_gr_class(c)
            || is_gsp_copy_class(c)
            || is_gsp_2d_i2m_class(c)
            || is_gsp_media_class(c) =>
        {
            let Some(par) = find(client, parent) else {
                // a GSP-RM placeholder without a GSP-RM parent: refuse it rather than leave a handle with no object
                return node
                    .classes
                    .find(client, object)
                    .filter(|e| ga10x::is_ga10x(e.gpu_id))
                    .map(|_| ST_INVALID_STATE);
            };
            let g = ga10x::get(par.gpu)?;
            if !has_mirror_slots(1) {
                return Some(ST_NO_MEMORY);
            }
            let len = params.len().min(0x400);
            let p = scratch(len);
            // An R620+ userspace sends a 376-byte `NV_CHANNEL_ALLOC_PARAMS` (`hHandleVASpace` at +0x20);
            // toward 580 GSP-RM the kernel-side channel path reads the R580 layout, so translate it first.
            // 615's struct has the same size and is GSP-RM's own (`objs::channel_layout`).
            let r620_alloc = !g.gmc()
                && is_gsp_channel_class(class)
                && params.len() == nv_rs_core::rmapi::r620_translate::SIZE_620_CHANNEL_ALLOC;
            if is_gsp_channel_class(class) {
                trace(
                    b"channel alloc params (bytes, R620 struct, userspace major, +0x20)\0",
                    params.len() as u32,
                    u32::from(r620_alloc),
                    node.negotiated_major(owner).unwrap_or(0),
                    rd(params, 0x20),
                );
                trace(
                    b"channel alloc params (+0x24, +0x40, +0x44, +0x48)\0",
                    rd(params, 0x24),
                    rd(params, 0x40),
                    rd(params, 0x44),
                    rd(params, 0x48),
                );
            }
            if r620_alloc {
                if nv_rs_core::rmapi::r620_translate::channel_alloc_r620_to_580(params, p).is_err()
                {
                    return Some(ST_INVALID_ARGUMENT);
                }
            } else {
                fw::copy(p, &params[..len]);
            }
            let r = if class == 0xa06c {
                objs::tsg_alloc(g, client, parent, object, p)
            } else if class == 0x9067 {
                objs::ctxshare_alloc(g, client, parent, object, p)
            } else if is_gsp_channel_class(class) {
                channel(node, g, client, parent, object, class, p)
            } else if is_gsp_gr_class(class) || matches!(class, 0x902d | 0xa040 | 0xa140) {
                match subdevice_of(client, par.gpu) {
                    Some(sub) => objs::gr_object_alloc(g, client, sub, parent, object, class, p),
                    None => Ok(ST_INVALID_STATE),
                }
            } else if is_gsp_media_class(class) {
                match subdevice_of(client, par.gpu) {
                    Some(sub) => objs::media_object_alloc(g, client, sub, parent, object, class, p),
                    None => Ok(ST_INVALID_STATE),
                }
            } else {
                g.rm_alloc(client, parent, object, class, p)
            };
            trace(
                b"alloc (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            // back to the caller: the context share's subcontext id, a channel's ChID only (the kernel-side fields
            // of NV_CHANNEL_ALLOC_PARAMS stay ours, as with NVIDIA's kernel side)
            if is_gsp_channel_class(class) {
                let from = objs::channel_layout(g).cid;
                let at = if r620_alloc {
                    nv_rs_core::rmapi::r620_translate::CHANNEL_620_CID
                } else {
                    from
                };
                if params.len() >= at + 4 {
                    wr(params, at, rd(p, from));
                }
                if let Some(dev) = node.classes.ancestor_device(client, object) {
                    if let Some(root) = objs::vas_root(g, client, dev.handle) {
                        objs::bind_vas_space_id(g, client, dev.handle, dev.default_space_id);
                        let _ = node.classes.set_device_default_directory(
                            client,
                            dev.handle,
                            Some(nv_rs_core::rmapi::channel::PageDir {
                                address: root,
                                entries: 512,
                                sysmem: false,
                            }),
                        );
                    }
                }
            } else if class == 0x9067 {
                wr(params, 8, rd(p, 8));
            }
            let (engine_id, alloc_key) =
                resolve_descendant_engine_id(g, par.gpu, client, parent, class, params);
            let mut m = mirror(par.gpu);
            m.engine_id = engine_id;
            m.descendant_alloc_key = alloc_key;
            if let Err(st) = record(g, m) {
                return Some(st);
            }
            if class == 0xa06c {
                let eng_type = if params.len() >= 16 {
                    rd(params, 12)
                } else {
                    1
                };
                if let Some(policy) =
                    crate::rmapi_node::on_tsg_alloc(node, par.gpu, client, object, eng_type)
                {
                    // GFXP and CILP need preemption context buffers that gr_object_alloc never promotes (CUDA
                    // gets MAIN, PM, PATCH); with them set, GSP-RM refused the group's next compute object with
                    // NV_ERR_INSUFFICIENT_RESOURCES and every CUDA context failed on a TU104.
                    node.gpu_nice
                        .set_tsg_channel_preempt_supported(client, object, false);
                    let (sched_outcome, _, _) =
                        apply_tsg_policy_ga10x(g, client, object, &policy, true, false, false);
                    if sched_outcome == nv_rs_core::gpu_nice::SchedSyncOutcome::Applied {
                        node.gpu_nice.confirm_tsg_applied(client, object, policy);
                    } else if sched_outcome
                        == nv_rs_core::gpu_nice::SchedSyncOutcome::PartialUnknown
                    {
                        node.gpu_nice
                            .mark_tsg_partial_unknown(client, object, policy);
                    } else {
                        node.gpu_nice.mark_tsg_needs_sync(client, object);
                    }
                } else if !GPU_NICE_FULL_NOTED.swap(true, core::sync::atomic::Ordering::Relaxed) {
                    // gpu_nice is full (more processes than it tracks, or several busy GPUs): the group keeps
                    // GSP-RM's default schedule, as with the stock driver. ponytail: said once per load
                    crate::ga10x_gsp::note(
                        g.pci,
                        b"gpu_nice: no room to track a channel group, it keeps the default schedule (client, object)\0",
                        u64::from(client),
                        u64::from(object),
                        0,
                        0,
                    );
                }
            } else if is_gsp_channel_class(class) && par.class == 0xa06c {
                let _ = crate::rmapi_node::on_channel_alloc(
                    &mut node.gpu_nice,
                    client,
                    parent,
                    object,
                    false,
                );
            } else if is_gsp_gr_class(class) {
                if let Some(tsg) = g.objs.channel_tsg(client, parent) {
                    if tsg != 0 {
                        let is_compute = (class & 0xff) == 0xc0;
                        if let Some((subdev, _, _)) = node
                            .gpu_nice
                            .attach_gr_object(client, tsg, parent, is_compute)
                        {
                            if subdev == 0
                                || (!node.classes.find(client, subdev).is_some_and(|e| {
                                    e.kind == nv_rs_core::rmapi::gpu::Kind::Subdevice
                                        && e.gpu_id == par.gpu
                                }) && !is_live_subdevice(client, par.gpu, subdev))
                            {
                                let resolved = node
                                    .classes
                                    .first_subdevice_for_gpu(client, Some(par.gpu))
                                    .or_else(|| subdevice_of(client, par.gpu))
                                    .filter(|&s| s != 0)
                                    .unwrap_or(0);
                                node.gpu_nice.set_tsg_subdevice(client, tsg, resolved);
                            }
                        }
                    }
                }
            }
            Some(0)
        }
        // Events (NV01_EVENT 0x05, NV01_EVENT_OS_EVENT 0x79, KERNEL_CALLBACK 0x78/0x7e) and the
        // debugger (GT200_DEBUGGER) below GSP-RM objects: forwarded as NVIDIA's kernel side does
        // (an event's OS-event / callback pointer stays kernel-side: data 0). `NV01_EVENT` (0x05)
        // names its concrete event class (typically 0x79) in `params[8..12]`. An event GSP-RM
        // refuses keeps nvdriver's own answer.
        0x05 | 0x78 | 0x79 | 0x7e | 0x83de => {
            let par = find(client, parent)?;
            let g = ga10x::get(par.gpu)?;
            let is_event = class != 0x83de;
            let eff_class = if class == 0x05 && params.len() >= 12 {
                let inner = rd(params, 8);
                if inner != 0 {
                    inner
                } else {
                    0x79
                }
            } else {
                class
            };
            // 580.196.07 `eventConstruct_IMPL` (`0x327d50..0x327d7c`): on GSP-client GPUs,
            // non-stall Subdevice events (`NV01_EVENT_NONSTALL_INTR`, `0x0800_0000`, e.g. GR0,
            // CE, video, and `FIFO_EVENT_MTHD` `0x23`) are 100% host-side and NEVER send an
            // RPC to GSP-RM. Skipping GSP-RM eliminates ~400 sync alloc/free RPCs/sec in Vulkan.
            let is_subdev_nonstall = is_event
                && par.class == 0x2080
                && params.len() >= 16
                && (rd(params, 12) & 0x0800_0000) != 0;
            if is_subdev_nonstall || (is_event && is_gsp_display_class(par.class)) {
                crate::ga10x_events::arm(g);
            }
            if is_subdev_nonstall {
                return Some(0);
            }
            if !has_mirror_slots(1) {
                return Some(ST_NO_MEMORY);
            }
            let len = params.len().min(0x400);
            let p = scratch(len);
            fw::copy(p, &params[..len]);
            if is_event && len >= 0x18 {
                if rd(p, 4) == 0 {
                    wr(p, 4, parent);
                }
                wr(p, 0x10, 0);
                wr(p, 0x14, 0);
            }
            let r = g.rm_alloc(client, parent, object, eff_class, p);
            trace(
                b"alloc event / debugger (client, object, class, status)\0",
                client,
                object,
                eff_class,
                err(r),
            );
            if r != Ok(0) {
                return Some(if is_event { 0 } else { status(r) });
            }
            Some(
                record(
                    g,
                    Mirror {
                        class: eff_class,
                        ..mirror(par.gpu)
                    },
                )
                .err()
                .unwrap_or(0),
            )
        }
        // NV50_MEMORY_VIRTUAL (`0x50a0`): host-side in Node; sparsify GA10x page tables
        // immediately when `NVOS32_ALLOC_FLAGS_SPARSE` (`0x0400_0000`) is set.
        0x50a0 => post_alloc_virtual_sparse(node, client, parent, object),
        // NV_MEMORY_MAPPER (`0x00fe`): 100% host-side in 580.196.07 (`memmapperConstruct_IMPL`).
        0x00fe => post_alloc_mem_mapper(node, client, parent, object, params, owner),
        // NV01_CONTEXT_DMA (`0x0002`): 100% host-side in 580.196.07 (`ctxdmaConstruct_IMPL`);
        // managed directly in `Node` + `disp_instmem_pa` with zero GSP-RM round-trips.
        0x0002 => None,
        // pure GSP-side objects below a mirrored device / subdevice / display:
        // NV2081_BINAPI, Display RM classes (0x0073 DispCommon, NvDisplay *70, DispSfUser *71,
        // DispCapabilities *73, Core/Window/WindowImm/CursorImm channels, DispSw, AnyChannel),
        // and ZBC (0x9096).
        c if c == 0x2081 || is_gsp_display_class(c) || is_gsp_sync_export_class(c) => {
            let par = find(client, parent)?;
            let g = ga10x::get(par.gpu)?;
            if !has_mirror_slots(1) {
                return Some(ST_NO_MEMORY);
            }
            if is_disp_channel_class(class) {
                let pb_st = set_disp_channel_pushbuf(g, node, par.gpu, client, class, params);
                trace(
                    b"disp channel pushbuf 0x20800a58 (class, inst, status)\0",
                    class,
                    if params.len() >= 4 { rd(params, 0) } else { 0 },
                    pb_st,
                    0,
                );
                if pb_st != 0 {
                    return Some(if pb_st == 0xffff {
                        ST_INVALID_STATE
                    } else {
                        pb_st
                    });
                }
            }
            let len = params.len().min(1024);
            let p = scratch(len);
            fw::copy(p, &params[..len]);
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc display/sync/binapi (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            fw::copy(&mut params[..len], p);
            Some(record(g, mirror(par.gpu)).err().unwrap_or(0))
        }
        // `0xde` on a GPU with an RUSD buffer: the allocation's `polledDataMask` (`NV00DE_ALLOC_PARAMETERS`)
        rusd::CLASS => {
            let gpu = node.classes.rusd.object_gpu(client, object)?;
            let mask = if params.len() >= 8 {
                rd64(params, 0)
            } else {
                0
            };
            let st = node
                .classes
                .rusd
                .alloc_poll(client, object, mask, rusd_send);
            trace(
                b"RUSD object (client, object, mask lo, status)\0",
                client,
                object,
                mask as u32,
                st.0,
            );
            rusd_refresh_gpu(node, gpu);
            Some(st.0)
        }
        c if gsp_only(c) => None,
        _ => None,
    }
}

/// Before nvdriver frees `client`'s object `object` (not a GSP-RM one): a GA10x channel that uses it as USERD or
/// error notifier is freed first, in GSP-RM and here, as stock RM frees a channel with its error notifier
/// (`refAddDependant`): GSP-RM must never keep the address of frames that go back to the allocator. `Some(status)`:
/// GSP-RM refused a channel's free; the free of the memory fails with it, and its frames stay. Only on the GPUs where
/// the caller (`owner`, the file) owns `client`: this runs before nvdriver's own checks, so another file's client is
/// left to them.
#[inline(never)]
fn free_memory_users(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
    owner: u64,
    object: u32,
) -> Option<u32> {
    let mut gpus = [u32::MAX; 8];
    let mut n = 0;
    for m in table()[..mirror_hi()].iter() {
        if m.used
            && m.class == CLASS_ROOT
            && m.client == client
            && m.owner == owner
            && n < gpus.len()
        {
            gpus[n] = m.gpu;
            n += 1;
        }
    }
    for &gpu in &gpus[..n] {
        let Some(g) = ga10x::get(gpu) else { continue };
        while let Some((chan, tsg)) = objs::channel_using_memory(g, client, object) {
            let r = g.rm_free(client, tsg, chan);
            trace(
                b"free channel before its memory (channel, memory, status)\0",
                chan,
                object,
                err(r),
                0,
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            drop_subtree(gpu_nice, Some(&mut *g), true, gpu, client, chan);
            objs::obj_free(g, client, chan);
        }
    }
    None
}

/// The kernel side of an `RM_FREE` of `object` (not a client) below `parent`: its callbacks and memory mappers go, and
/// GSP-RM frees it if it is mirrored. Then its mirrors go, and its kernel-side state once GSP-RM confirmed; after a
/// refusal or an RPC error the mirrors stay unless `drop_on_failure`. A mirror whose GPU is gone just goes. Returns
/// GSP-RM's answer; `None` when no free went to GSP-RM.
#[inline(never)]
fn rm_free_object(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    root: u32,
    parent: u32,
    object: u32,
    drop_on_failure: bool,
) -> Option<Result<u32, i32>> {
    // Cancel any queued or in-flight `0x78`/`0x7e` callbacks for this object before
    // returning to the caller.
    purge_deferred_kcbs(root, object);
    ga10x::each_active(|g| {
        g.ev.cancel_kernel_cb(root, object);
    });
    // host-side state keyed by `object`: `NV01_CONTEXT_DMA` (`0x0002`) and `NV_MEMORY_MAPPER` (`0x00fe`) live
    // host-side in 580.196.07
    drop_mem_mapper(root, object);
    let Some(m) = find(root, object) else {
        ga10x::each_active(|g| {
            disp_instmem_unbind_all(g, root, object);
        });
        if let Some(root_m) = find_root_by_client(root) {
            purge_and_unbind_modeset(ga10x::get(root_m.gpu), root, object);
        } else {
            purge_and_unbind_modeset(None, root, object);
        }
        return None;
    };
    let Some(g) = ga10x::get(m.gpu) else {
        drop_subtree(gpu_nice, None, false, m.gpu, root, object);
        return None;
    };
    let r = g.rm_free(root, parent, object);
    trace(
        b"free (client, object, class, status)\0",
        root,
        object,
        m.class,
        err(r),
    );
    if r == Ok(0) {
        disp_instmem_unbind_all(g, root, object);
        purge_and_unbind_modeset(Some(g), root, object);
    }
    // kernel-side state (and memory) goes only once GSP-RM freed the object; after a failure GSP-RM may still use it,
    // so that stays (a leak, not a reuse)
    if r == Ok(0) || drop_on_failure {
        drop_subtree(gpu_nice, Some(g), r == Ok(0), m.gpu, root, object);
    }
    Some(r)
}

/// The GPUs that answered an early free ([`free_channel_groups_first`]) with an RPC error: they get no more. Only a
/// published GPU can answer, and at most [`ga10x::MAX_GPUS`] are published, so the set cannot fill.
#[derive(Default)]
struct FailedGpus([Option<u32>; ga10x::MAX_GPUS]);

impl FailedGpus {
    fn contains(&self, gpu: u32) -> bool {
        self.0.contains(&Some(gpu))
    }

    fn insert(&mut self, gpu: u32) {
        if let Some(slot) = self.0.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(gpu);
        }
    }
}

/// Before an `RM_FREE` of a device (`object`, a GSP-RM `0x80`) or of a whole client (`object == client`): each
/// device's topmost channel groups and channels are freed in GSP-RM first, in pending-free-list order, where stock RM
/// sends each object's free as it destroys it (`serverFreeResourceRpcUnderLock`). Otherwise nvdriver's walk unmaps
/// their memory before GSP-RM hears of the free. One free per topmost group or channel (GSP-RM frees what is below);
/// invalidated dependants outside the subtree are left to the walk. A refused free keeps its mirror for the device
/// free and the walk goes on, as stock asserts the status and continues (`clientFreeResource`); after an RPC error
/// the GPU goes into `failed` (the caller keeps it across devices) and gets no more. `owner`: the file of the
/// `RM_FREE` (another file's client: none); `None` for the last release of the GPU.
#[inline(never)]
fn free_channel_groups_first(
    node: &mut Node,
    engine: &mut dyn Engine,
    owner: Option<u64>,
    client: u32,
    object: u32,
    failed: &mut FailedGpus,
) {
    if object != client && find(client, object).is_none_or(|m| !m.is_device()) {
        return;
    }
    if object == client && find_root_by_client(client).is_none() {
        return;
    }
    let bound = nv_rs_core::rmapi::gpu::Bound {
        classes: &mut node.classes,
        gpus: &mut node.gpus,
        os: &mut crate::rmapi_node::memory_os::KernelOs,
        engine,
        nested: &mut [],
    };
    let roots = node
        .server
        .high_priority_free_roots(owner, client, object, &bound);
    for &handle in roots.as_slice() {
        // host-side objects are the native walk's alone
        let Some(m) = find(client, handle) else {
            continue;
        };
        if !failed.contains(m.gpu) {
            if let Some(r) = rm_free_object(&mut node.gpu_nice, client, m.parent, handle, false) {
                if r.is_err() || (owner.is_none() && is_gsp_rpc_timeout(r)) {
                    if owner.is_none() && is_gsp_rpc_timeout(r) {
                        note_gpu_retry_backoff(m.gpu, crate::ga10x_gsp::now_ns(), RETRY_COOLDOWN_NS);
                    }
                    failed.insert(m.gpu);
                }
            }
        }
    }
}

/// Before the last release of `gpu`'s device node, which frees every device of the GPU: [`free_channel_groups_first`]
/// for each of them, until an RPC error.
#[inline(never)]
pub(crate) fn free_channel_groups_of_gpu(node: &mut Node, engine: &mut dyn Engine, gpu: u32) {
    if ga10x::get(gpu).is_none() || gpu_in_retry_backoff(gpu, crate::ga10x_gsp::now_ns()) {
        return;
    }
    let mut failed = FailedGpus::default();
    for i in 0..mirror_hi() {
        let m = table()[i];
        if failed.contains(gpu) {
            break;
        }
        if m.is_device_of(gpu) {
            free_channel_groups_first(node, &mut *engine, None, m.client, m.object, &mut failed);
        }
    }
}

/// `AMPERE_CHANNEL_GPFIFO_A`: USERD = hUserdMemory[0] + userdOffset[0] (+0x20 / +0x40 on 580, +0x24 / +0x48 on 615:
/// [`objs::channel_layout`]), which must be video memory with the 512-byte USERD inside it; the error notifier =
/// hObjectError (+0), its first system-memory page. 615's `kchannelConstruct_IMPL` first refuses a nonzero
/// `subDeviceId` that is not one-hot within `NVA06F_DMA_SUBDEVICE_MASK` (INVALID_ARGUMENT).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn channel(
    node: &mut Node,
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    p: &mut [u8],
) -> Result<u32, i32> {
    let l = objs::channel_layout(g);
    if p.len() < l.user_end {
        trace(
            b"channel refused: params short (bytes, user_end)\0",
            p.len() as u32,
            l.user_end as u32,
            0,
            0,
        );
        return Ok(ST_INVALID_ARGUMENT);
    }
    if g.gmc() && !nv_rs_core::gpu::gsp_gmc::rm_layout::sub_device_id_valid(rd(p, l.sub_device_id))
    {
        trace(
            b"channel refused: subDeviceId\0",
            rd(p, l.sub_device_id),
            0,
            0,
            0,
        );
        return Ok(ST_INVALID_ARGUMENT);
    }
    let userd_off = rd64(p, l.userd_offset);
    let userd_raw = rd(p, l.h_userd_memory);
    let userd_h = node.classes.resolve_memory_handle(client, userd_raw);
    wr(p, l.h_userd_memory, userd_h);
    let userd = node.classes.memory.find(client, userd_h).map(|m| m.backing);
    let userd_pa = match userd {
        Some(nv_rs_core::rmapi::memory::Backing::Video {
            offset,
            bytes,
            scatter_id: 0,
            ..
        }) if userd_off.checked_add(0x200).is_some_and(|end| end <= bytes) => offset + userd_off,
        other => {
            // kind: 0 no memory object, 1 video, 2 register, 3 system, 4 virtual, 5 other
            let (kind, bytes, scatter) = match other {
                None => (0, 0, 0),
                Some(nv_rs_core::rmapi::memory::Backing::Video {
                    bytes, scatter_id, ..
                }) => (1, bytes, scatter_id),
                Some(nv_rs_core::rmapi::memory::Backing::Register { .. }) => (2, 0, 0),
                Some(nv_rs_core::rmapi::memory::Backing::System { .. }) => (3, 0, 0),
                Some(nv_rs_core::rmapi::memory::Backing::Virtual { .. }) => (4, 0, 0),
                Some(_) => (5, 0, 0),
            };
            trace(
                b"channel refused: USERD (hUserdMemory, resolved, kind, scatter)\0",
                userd_raw,
                userd_h,
                kind,
                scatter,
            );
            trace(
                b"channel refused: USERD (bytes lo, bytes hi, offset lo, offset hi)\0",
                bytes as u32,
                (bytes >> 32) as u32,
                userd_off as u32,
                (userd_off >> 32) as u32,
            );
            return Ok(ST_INVALID_ARGUMENT);
        }
    };
    let (mut err_pa, mut err_token, mut err_off, mut err_size, mut err_vram, mut err_mem) =
        (0u64, 0u64, 0u64, 0u64, false, 0u32);
    let raw_err = rd(p, 0);
    if raw_err != 0 {
        // hObjectError may be a Memory handle directly OR a ContextDma (0x2) wrapping a Memory handle + offset.
        let (resolved_err, ctx_off) = node.classes.resolve_memory_with_offset(client, raw_err);
        let ctx_limit_bytes = node
            .classes
            .find(client, raw_err)
            .filter(|e| e.kind == nv_rs_core::rmapi::gpu::Kind::ContextDma && e.ctxdma_limit != 0)
            .map_or(0, |e| e.ctxdma_limit.saturating_add(1));
        if resolved_err != 0 {
            wr(p, 0, resolved_err);
            if let Some(m) = node.classes.memory.find(client, resolved_err) {
                match m.backing {
                    nv_rs_core::rmapi::memory::Backing::System { pages, .. }
                        if ctx_off < m.size =>
                    {
                        let page_idx = ctx_off >> 12;
                        let page_off = ctx_off & 0xfff;
                        let avail = m.size - ctx_off;
                        if unsafe {
                            nv_rs_rmapi_os_page_dma(g.gpu_id, pages, page_idx, &mut err_pa)
                        } == 0
                        {
                            err_pa = err_pa.saturating_add(page_off);
                            err_token = pages;
                            err_size = if ctx_limit_bytes != 0 {
                                ctx_limit_bytes.min(avail)
                            } else {
                                avail
                            };
                            err_mem = resolved_err;
                            err_off = ctx_off;
                        } else {
                            err_pa = 0;
                            err_off = 0;
                            err_size = 0;
                        }
                    }
                    nv_rs_core::rmapi::memory::Backing::Video { offset, bytes, .. }
                        if ctx_off < bytes =>
                    {
                        if let Some(pa) = offset.checked_add(ctx_off) {
                            let avail = bytes - ctx_off;
                            err_pa = pa;
                            err_size = if ctx_limit_bytes != 0 {
                                ctx_limit_bytes.min(avail)
                            } else {
                                avail
                            };
                            err_vram = true;
                            err_mem = resolved_err;
                            err_off = ctx_off;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    trace(
        b"channel memory (USERD, error notifier)\0",
        userd_pa as u32,
        (userd_pa >> 32) as u32,
        err_pa as u32,
        (err_pa >> 32) as u32,
    );
    let dev_space_id = node.classes.device_default_space_id(client, parent);
    objs::channel_alloc(
        g,
        client,
        parent,
        object,
        class,
        p,
        userd_pa,
        err_pa,
        err_token,
        err_off,
        err_size,
        err_vram,
        err_mem,
        dev_space_id,
    )
}

/// Display DMA/PIO channel classes requiring `0x2080_0a58` (`INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER`)
/// before `GSP_RM_ALLOC` (`kdispSetPushBufferParamsToPhysical_IMPL`, `0x1a5d10`).
#[inline]
fn is_disp_channel_class(class: u32) -> bool {
    matches!(
        class,
        0xc37d
            | 0xc57d
            | 0xc67d
            | 0xc77d
            | 0xc97d
            | 0xca7d
            | 0xcb7d
            | 0xc37e
            | 0xc57e
            | 0xc67e
            | 0xc97e
            | 0xca7e
            | 0xcb7e
            | 0xc37b
            | 0xc57b
            | 0xc67b
            | 0xc97b
            | 0xca7b
            | 0xcb7b
            | 0xc37a
            | 0xc57a
            | 0xc67a
            | 0xc97a
            | 0xca7a
            | 0xcb7a
    )
}

#[inline]
fn is_disp_dma_channel_class(class: u32) -> bool {
    matches!(
        class,
        0xc37d
            | 0xc57d
            | 0xc67d
            | 0xc77d
            | 0xc97d
            | 0xca7d
            | 0xcb7d
            | 0xc37e
            | 0xc57e
            | 0xc67e
            | 0xc97e
            | 0xca7e
            | 0xcb7e
            | 0xc37b
            | 0xc57b
            | 0xc67b
            | 0xc97b
            | 0xca7b
            | 0xcb7b
    )
}

/// Sends `NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER` (`0x2080_0a58`, 56 B) matching
/// 580.178.04 `kdispSetPushBufferParamsToPhysical_IMPL` (`0x1a5d10`) and
/// `kdispGetPBTargetAperture_v03_00` (`0x1a2d10`).
const MAX_NONSTALL_ACTIONS: usize = 128;

#[derive(Clone, Copy)]
struct NonstallAction {
    used: bool,
    client: u32,
    source: u32,
    ev_idx: u32,
    action: u32,
}

const EMPTY_NONSTALL_ACTION: NonstallAction = NonstallAction {
    used: false,
    client: 0,
    source: 0,
    ev_idx: 0,
    action: 0,
};

static mut NONSTALL_ACTIONS: [NonstallAction; MAX_NONSTALL_ACTIONS] =
    [EMPTY_NONSTALL_ACTION; MAX_NONSTALL_ACTIONS];

static NONSTALL_ACTION_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static LAST_FAST_EV_GEN: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(u64::MAX);
static LAST_FAST_ACT_GEN: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(u64::MAX);
static LAST_FAST_ASYNC: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(u32::MAX);

const FAST_NONSTALL_MAX: usize = 64;
const FAST_NONSTALL_MAX_GPUS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy)]
struct FastNonstallEntry {
    gpu_id: u32,
    slot_mask: u32,
    owner: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FastNonstallGpu {
    gpu_id: u32,
    fallback_mask: u32,
}

static mut FAST_NONSTALL_ENTRIES: [FastNonstallEntry; FAST_NONSTALL_MAX] = [FastNonstallEntry {
    gpu_id: 0,
    slot_mask: 0,
    owner: 0,
}; FAST_NONSTALL_MAX];
static mut FAST_NONSTALL_GPUS: [FastNonstallGpu; FAST_NONSTALL_MAX_GPUS] = [FastNonstallGpu {
    gpu_id: 0,
    fallback_mask: 0,
}; FAST_NONSTALL_MAX_GPUS];

fn set_nonstall_action(client: u32, source: u32, ev_idx: u32, action: u32) {
    let table = unsafe { &mut *core::ptr::addr_of_mut!(NONSTALL_ACTIONS) };
    if let Some(slot) = table
        .iter_mut()
        .find(|e| e.used && e.client == client && e.source == source && e.ev_idx == ev_idx)
    {
        if slot.action != action {
            slot.action = action;
            NONSTALL_ACTION_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        return;
    }
    if let Some(slot) = table.iter_mut().find(|e| !e.used) {
        *slot = NonstallAction {
            used: true,
            client,
            source,
            ev_idx,
            action,
        };
        NONSTALL_ACTION_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

fn nonstall_action(client: u32, source: u32, ev_idx: u32) -> u32 {
    let table = unsafe { &*core::ptr::addr_of!(NONSTALL_ACTIONS) };
    table
        .iter()
        .find(|e| e.used && e.client == client && e.source == source && e.ev_idx == ev_idx)
        .map_or(2, |e| e.action)
}

fn clear_nonstall_actions_client(client: u32) {
    let table = unsafe { &mut *core::ptr::addr_of_mut!(NONSTALL_ACTIONS) };
    let mut changed = false;
    for e in table.iter_mut() {
        if e.used && e.client == client {
            *e = EMPTY_NONSTALL_ACTION;
            changed = true;
        }
    }
    if changed {
        NONSTALL_ACTION_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Marks the C hardirq nonstall fast-post snapshot temporarily not-ready while Rust
/// event/action/async-waiter state is about to be mutated under `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
pub(crate) fn invalidate_fast_nonstall_table() {
    unsafe extern "C" {
        fn nv_rs_rmapi_nonstall_fast_invalidate();
    }
    LAST_FAST_EV_GEN.store(u64::MAX, core::sync::atomic::Ordering::Relaxed);
    unsafe { nv_rs_rmapi_nonstall_fast_invalidate() };
}

/// Returns the `Events` slot bitmask matched by an active non-stall event, or `None` when
/// disabled by `nonstall_action` or unmapped.
fn active_nonstall_slot_mask(e: &nv_rs_core::rmapi::event::Event) -> Option<u32> {
    if !e.nonstall {
        return None;
    }
    let nidx = e.notify_index & nv_rs_core::rmapi::event::NOTIFY_INDEX_MASK;
    if nonstall_action(e.client, e.source, nidx) == 0 {
        return None;
    }
    // 580.196.07 `intrServiceNotificationRecords_IMPL` (`0x22d339..0x22d36d`): on Turing+
    // (`bDefaultNonstallNotify == true`), every engine non-stall interrupt also notifies
    // `NV2080_ENGINE_TYPE_HOST` (`NV2080_NOTIFIERS_FIFO_EVENT_MTHD`, `0x23`).
    if nidx == 0x23 {
        Some(!((1u32 << crate::ga10x_events::SLOT_GSP) | (1u32 << crate::ga10x_events::SLOT_DISP)))
    } else {
        crate::ga10x_events::slot_of_notifier(nidx).map(|slot| 1u32 << slot)
    }
}

/// Rebuilds the C hardirq nonstall fast-post table whenever events, `NONSTALL_ACTIONS`,
/// or active async SEMSURF/MemMapper waiters change. Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn sync_fast_nonstall_table(node: &Node) {
    use core::sync::atomic::Ordering;

    let ev_gen = node.classes.events.generation;
    let act_gen = NONSTALL_ACTION_GEN.load(Ordering::Relaxed);
    let has_async =
        u32::from(node.classes.has_semsurf_waiters() || mem_mappers().iter().any(|m| m.used));
    if LAST_FAST_EV_GEN.load(Ordering::Relaxed) == ev_gen
        && LAST_FAST_ACT_GEN.load(Ordering::Relaxed) == act_gen
        && LAST_FAST_ASYNC.load(Ordering::Relaxed) == has_async
    {
        return;
    }
    LAST_FAST_EV_GEN.store(ev_gen, Ordering::Relaxed);
    LAST_FAST_ACT_GEN.store(act_gen, Ordering::Relaxed);
    LAST_FAST_ASYNC.store(has_async, Ordering::Relaxed);

    unsafe extern "C" {
        fn nv_rs_rmapi_nonstall_fast_sync(
            entries: *const FastNonstallEntry,
            count: u32,
            gpus: *const FastNonstallGpu,
            gpu_count: u32,
            overflow: bool,
        );
    }

    if has_async != 0 {
        unsafe {
            nv_rs_rmapi_nonstall_fast_sync(core::ptr::null(), 0, core::ptr::null(), 0, true);
        }
        return;
    }

    let entries = unsafe { &mut *core::ptr::addr_of_mut!(FAST_NONSTALL_ENTRIES) };
    let gpus = unsafe { &mut *core::ptr::addr_of_mut!(FAST_NONSTALL_GPUS) };
    let mut entry_count = 0usize;
    let mut gpu_count = 0usize;
    let mut overflow = false;

    for e in node.classes.events.events.iter().flatten() {
        let Some(slot_mask) = active_nonstall_slot_mask(e) else {
            continue;
        };
        let gpu_idx = if let Some(pos) = gpus[..gpu_count]
            .iter()
            .position(|g| g.gpu_id == e.gpu_id)
        {
            pos
        } else if gpu_count < FAST_NONSTALL_MAX_GPUS {
            gpus[gpu_count] = FastNonstallGpu {
                gpu_id: e.gpu_id,
                fallback_mask: 0,
            };
            let pos = gpu_count;
            gpu_count += 1;
            pos
        } else {
            overflow = true;
            break;
        };

        if e.callback_fn != 0 {
            gpus[gpu_idx].fallback_mask |= slot_mask;
        } else if let Some(os) = node
            .classes
            .events
            .os
            .iter()
            .flatten()
            .find(|o| o.serial == e.record)
        {
            if let Some(existing) = entries[..entry_count]
                .iter_mut()
                .find(|ent| ent.gpu_id == e.gpu_id && ent.owner == os.file)
            {
                existing.slot_mask |= slot_mask;
            } else if entry_count < FAST_NONSTALL_MAX {
                entries[entry_count] = FastNonstallEntry {
                    gpu_id: e.gpu_id,
                    slot_mask,
                    owner: os.file,
                };
                entry_count += 1;
            } else {
                overflow = true;
                break;
            }
        }
    }

    unsafe {
        nv_rs_rmapi_nonstall_fast_sync(
            entries.as_ptr(),
            entry_count as u32,
            gpus.as_ptr(),
            gpu_count as u32,
            overflow,
        );
    }
}

const DEFERRED_KCB_CAP: usize = 256;

#[derive(Clone, Copy)]
struct DeferredKernelCb {
    used: bool,
    gpu: u32,
    cb: crate::ga10x_events::PendingKernelCb,
}

const EMPTY_DEFERRED_KCB: DeferredKernelCb = DeferredKernelCb {
    used: false,
    gpu: 0,
    cb: crate::ga10x_events::PendingKernelCb {
        client: 0,
        class: 0,
        h_event: 0,
        data: 0,
        status: 0,
        callback_fn: 0,
        callback_arg: 0,
        ev_data: [0, 0],
        ev_data_words: 0,
    },
};

static mut DEFERRED_KCBS: [DeferredKernelCb; DEFERRED_KCB_CAP] =
    [EMPTY_DEFERRED_KCB; DEFERRED_KCB_CAP];

/// True if any deferred kernel callbacks are waiting for `gpu`.
pub(crate) fn has_deferred_kcbs(gpu: u32) -> bool {
    let buf = unsafe { &*core::ptr::addr_of!(DEFERRED_KCBS) };
    buf.iter().any(|s| s.used && s.gpu == gpu)
}

fn purge_deferred_kcbs_matching(gpu: Option<u32>, client: u32, h_event: u32) {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(DEFERRED_KCBS) };
    for slot in buf.iter_mut() {
        if slot.used
            && gpu.is_none_or(|g| slot.gpu == g)
            && slot.cb.client == client
            && (h_event == 0 || slot.cb.h_event == h_event)
        {
            slot.used = false;
        }
    }
}

/// Drops deferred kernel callbacks for `(client, h_event)` (or all for `client` if `h_event == 0`).
fn purge_deferred_kcbs(client: u32, h_event: u32) {
    purge_deferred_kcbs_matching(None, client, h_event);
}

/// Drops deferred kernel callbacks for `(gpu, client, h_event)` (or all for `(gpu, client)` if
/// `h_event == 0`).
fn purge_deferred_kcbs_gpu_client(gpu: u32, client: u32, h_event: u32) {
    purge_deferred_kcbs_matching(Some(gpu), client, h_event);
}

/// Drops all deferred kernel callbacks for `gpu` on GPU teardown.
fn purge_deferred_kcbs_gpu(gpu: u32) {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(DEFERRED_KCBS) };
    for slot in buf.iter_mut() {
        if slot.used && slot.gpu == gpu {
            slot.used = false;
        }
    }
}

/// Attempts to flush deferred kernel callbacks for `gpu` into `g.ev.kcb_ring`.
/// Returns `true` if all deferred callbacks for `gpu` were queued, or `false` if the ring filled.
fn flush_deferred_kcbs(g: &crate::ga10x::Ga10xGpu, gpu: u32) -> bool {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(DEFERRED_KCBS) };
    for slot in buf.iter_mut() {
        if slot.used && slot.gpu == gpu {
            if g.ev.queue_kernel_cb(slot.cb) {
                slot.used = false;
            } else {
                return false;
            }
        }
    }
    true
}

fn defer_kcb(gpu: u32, cb: crate::ga10x_events::PendingKernelCb) -> bool {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(DEFERRED_KCBS) };
    // Coalesce an identical pending entry so repeated interrupts do not exhaust `DEFERRED_KCBS`.
    for slot in buf.iter() {
        if slot.used
            && slot.gpu == gpu
            && slot.cb.client == cb.client
            && slot.cb.class == cb.class
            && slot.cb.h_event == cb.h_event
            && slot.cb.data == cb.data
            && slot.cb.status == cb.status
            && slot.cb.callback_fn == cb.callback_fn
            && slot.cb.callback_arg == cb.callback_arg
            && slot.cb.ev_data == cb.ev_data
            && slot.cb.ev_data_words == cb.ev_data_words
        {
            return true;
        }
    }
    if let Some(slot) = buf.iter_mut().find(|s| !s.used) {
        *slot = DeferredKernelCb {
            used: true,
            gpu,
            cb,
        };
        true
    } else {
        false
    }
}

/// Queues `cb` into `g.ev.kcb_ring`, falling back to `DEFERRED_KCBS` when the ring is full.
/// Sets `*kcb_ring_full = true` whenever deferral was needed; returns `false` only if
/// `DEFERRED_KCBS` is also full so the caller can preserve/re-queue the triggering event source.
fn queue_or_defer_kcb(
    g: &crate::ga10x::Ga10xGpu,
    gpu: u32,
    cb: crate::ga10x_events::PendingKernelCb,
    kcb_ring_full: &mut bool,
) -> bool {
    if !*kcb_ring_full && g.ev.queue_kernel_cb(cb) {
        return true;
    }
    *kcb_ring_full = true;
    defer_kcb(gpu, cb)
}

/// Verifies that `[offset .. offset + span)` of a `Backing::System` allocation is DMA-contiguous
/// on `gpu_id`, returning the starting DMA address or `Err(ST_INVALID_ARGUMENT)` if non-contiguous.
#[inline(never)]
fn sysmem_contiguous_dma(
    gpu_id: u32,
    pages: u64,
    contiguous: bool,
    offset: u64,
    span: u64,
) -> Result<u64, u32> {
    if span == 0 {
        return Err(ST_INVALID_ARGUMENT);
    }
    let start_pg = offset >> 12;
    let end_pg = offset.checked_add(span - 1).ok_or(ST_INVALID_ARGUMENT)? >> 12;
    let mut first_dma = 0u64;
    if unsafe { nv_rs_rmapi_os_page_dma(gpu_id, pages, start_pg, &mut first_dma) } != 0
        || first_dma == 0
    {
        return Err(ST_INVALID_STATE);
    }
    if end_pg > start_pg && !contiguous {
        let mut prev = first_dma;
        for pg in (start_pg + 1)..=end_pg {
            let mut dma = 0u64;
            if unsafe { nv_rs_rmapi_os_page_dma(gpu_id, pages, pg, &mut dma) } != 0
                || dma != prev.saturating_add(0x1000)
            {
                return Err(ST_INVALID_ARGUMENT);
            }
            prev = dma;
        }
    }
    first_dma
        .checked_add(offset & 0xfff)
        .ok_or(ST_INVALID_ARGUMENT)
}

#[inline(never)]
fn set_disp_channel_pushbuf(
    g: &mut Ga10xGpu,
    node: &Node,
    gpu_id: u32,
    client: u32,
    class: u32,
    params: &[u8],
) -> u32 {
    let mut pb = [0u8; 56];
    let ch_inst = if params.len() >= 4 { rd(params, 0) } else { 0 };
    wr(&mut pb, 0x1c, class);
    wr(&mut pb, 0x20, ch_inst);
    if is_disp_dma_channel_class(class) && params.len() >= 8 {
        let h_ctxdma = rd(params, 4);
        let pb_size = if params.len() >= 0x20 {
            rd(params, 0x1c)
        } else {
            0
        };
        let subdev_id = if params.len() >= 0x24 {
            rd(params, 0x20)
        } else {
            0
        };
        wr(&mut pb, 0x2c, pb_size);
        wr(&mut pb, 0x30, subdev_id);
        let ctx_entry = node.classes.find(client, h_ctxdma);
        let h_mem = ctx_entry.map_or(0, |e| e.instance);
        let ctx_offset = ctx_entry.map_or(0, |e| e.ctxdma_offset);
        let ctx_limit = ctx_entry.map_or(0, |e| e.ctxdma_limit);
        let pb_desc: Option<(u32, u64, u64, u32)> =
            if let Some(mem) = node.classes.memory.find(client, h_mem) {
                match mem.backing {
                    nv_rs_core::rmapi::memory::Backing::System {
                        pages, contiguous, ..
                    } => {
                        if mem.size == 0 || ctx_offset >= mem.size {
                            return ST_INVALID_ARGUMENT;
                        }
                        let remaining = mem.size - ctx_offset;
                        let max_lim = remaining - 1;
                        if ctx_limit > max_lim {
                            return ST_INVALID_ARGUMENT;
                        }
                        let lim = if ctx_limit != 0 { ctx_limit } else { max_lim };
                        let phys = match sysmem_contiguous_dma(
                            gpu_id,
                            pages,
                            contiguous,
                            ctx_offset,
                            lim.saturating_add(1),
                        ) {
                            Ok(p) => p,
                            Err(st) => return st,
                        };
                        // Host sysmem pages in `rmapi_node.c` are mapped WB (`PAGE_KERNEL`), so the
                        // Display FE MUST use snooped coherent PCIe reads (`snoop=1`, `aperture=3`).
                        Some((1u32, phys, lim, 1u32))
                    }
                    nv_rs_core::rmapi::memory::Backing::Video {
                        offset,
                        bytes,
                        scatter_id,
                        ..
                    } => {
                        if scatter_id != 0 || bytes == 0 || ctx_offset >= bytes {
                            return ST_INVALID_ARGUMENT;
                        }
                        let remaining = bytes - ctx_offset;
                        let max_lim = remaining - 1;
                        if ctx_limit > max_lim {
                            return ST_INVALID_ARGUMENT;
                        }
                        let lim = if ctx_limit != 0 { ctx_limit } else { max_lim };
                        let Some(phys) = offset.checked_add(ctx_offset) else {
                            return ST_INVALID_ARGUMENT;
                        };
                        Some((2u32, phys, lim, 0u32))
                    }
                    _ => return ST_INVALID_STATE,
                }
            } else if let Some(res) = lookup_modeset_ctxdma(client, h_ctxdma) {
                let (is_vidmem, phys_addr, limit, _pte_kind, _flags) = match res {
                    Ok(v) => v,
                    Err(st) => return st,
                };
                if is_vidmem {
                    Some((2u32, phys_addr, limit, 0u32))
                } else {
                    Some((1u32, phys_addr, limit, 1u32))
                }
            } else {
                None
            };
        if let Some((addr_space, phys_addr, limit, snoop)) = pb_desc {
            let aperture = if addr_space == 1 && snoop != 0 {
                3u32
            } else if addr_space == 1 {
                2u32
            } else {
                1u32
            };
            wr(&mut pb, 0x00, addr_space);
            let _ = fw::wr64(&mut pb, 0x08, phys_addr);
            let _ = fw::wr64(&mut pb, 0x10, limit);
            wr(&mut pb, 0x18, snoop);
            pb[0x24] = 1; // valid = true
            wr(&mut pb, 0x28, aperture);
            trace(
                b"disp pb detail (pa_lo, pa_hi, ctxdma, mem)\0",
                phys_addr as u32,
                (phys_addr >> 32) as u32,
                h_ctxdma,
                h_mem,
            );
        }
    }
    match g.internal_control(0x2080_0a58, &mut pb) {
        Ok(()) => 0,
        Err(_) => 0xffff,
    }
}

/// Resolves a display channel handle (`h_channel`) into the v03_00 hardware channel number
/// (`kdispGetChannelNum_v03_00`, `0x1a2810`): Core = `0`, Window `w` = `1 + w`,
/// WindowImm `w` = `0x21 + w`, CursorImm `h` = `0x49 + h`, NvDisplay / DispAny = `0x7f`.
fn disp_channel_num(node: &Node, client: u32, h_channel: u32) -> Option<u32> {
    if h_channel == 0 {
        return Some(0x7f);
    }
    let cls = find(client, h_channel)?.class;
    let inst = node
        .classes
        .find(client, h_channel)
        .map_or(0, |e| e.instance);
    if matches!(
        cls,
        0xc370 | 0xc570 | 0xc670 | 0xc770 | 0xc970 | 0xca70 | 0xcb70
    ) {
        return Some(0x7f);
    }
    use nv_rs_core::gpu::display::display_channels::{nvdisp_v0300_channel_num, DispChannelClass};
    let dc = DispChannelClass::from_rm_class(cls).ok()?;
    nvdisp_v0300_channel_num(dc, inst, 0xff, 0xffff_ffff).ok()
}

/// Computes the 10-bit Display Instance Memory hash table index matching 580.178.04
/// `instmemHashFunc_v03_00` (`0x1a9f80`).
#[inline]
fn disp_instmem_hash(client: u32, h_ctxdma: u32, chn_num: u32) -> u32 {
    let d = ((client << 2) & 0x3fc) | (h_ctxdma >> 30);
    let c = ((chn_num << 6) & 0x3c0) | ((client >> 8) & 0x3f);
    let r8_hi = (chn_num >> 4) & 7;
    let x = ((h_ctxdma >> 20) ^ (h_ctxdma >> 10) ^ h_ctxdma) & 0x3ff;
    (c ^ d ^ r8_hi ^ x) & 0x3ff
}

/// Binds an `NV01_CONTEXT_DMA` (`h_ctxdma`) to a display channel (`h_channel`) in the 64 KiB
/// VRAM display instance memory (`disp_instmem_pa`, registered via `0x2080_0a49`), matching
/// 580.178.04 `instmemBindContextDma_IMPL` / `instmemCommitContextDma_v03_00` (`0x1aa030`).
#[inline(never)]
fn owning_device_of(client: u32, mut obj: u32) -> u32 {
    for _ in 0..8 {
        let Some(m) = find(client, obj) else {
            break;
        };
        if m.class == 0x0080 {
            return m.object;
        }
        if m.parent == 0 || m.parent == obj || m.parent == client {
            break;
        }
        obj = m.parent;
    }
    0
}

fn owning_device_for_disp_bind(client: u32, h_channel: u32, h_ctxdma: u32) -> u32 {
    let d = owning_device_of(client, h_channel);
    if d != 0 {
        d
    } else {
        owning_device_of(client, h_ctxdma)
    }
}

fn disp_instmem_bind(
    g: &mut Ga10xGpu,
    node: &Node,
    gpu_id: u32,
    client: u32,
    h_ctxdma: u32,
    h_channel: u32,
) -> u32 {
    if g.disp_instmem_pa == 0 {
        return ST_NOT_SUPPORTED;
    }
    let Some(chn_num) = disp_channel_num(node, client, h_channel) else {
        trace(
            b"disp bind: unknown channel (client, ctxdma, chan)\0",
            client,
            h_ctxdma,
            h_channel,
            0,
        );
        return ST_INVALID_ARGUMENT;
    };
    // Already bound to this channel -> idempotent OK.
    if g.disp_binds
        .iter()
        .any(|b| b.used && b.client == client && b.ctxdma == h_ctxdma && b.chn_num == chn_num)
    {
        return 0;
    }
    let Some(entry) = node.classes.find(client, h_ctxdma) else {
        return ST_INVALID_ARGUMENT;
    };
    let h_mem = entry.instance;
    let ctxdma_flags = entry.ctxdma_flags;
    let ctxdma_offset = entry.ctxdma_offset;
    let ctxdma_limit = entry.ctxdma_limit;
    let Some(mem) = node.classes.memory.find(client, h_mem) else {
        return ST_INVALID_ARGUMENT;
    };
    // Match 580.196.07 `instmemCommitContextDma_v03_00` (0x1aa1c5..0x1aa3c7):
    // - (flags >> 16) & 3: 1 = force BLOCK_LINEAR, 2 = force PITCH, 0 = auto from PTE kind, 3 = INVALID_STATE.
    // - (flags & 3) == 1: READ_ONLY (clears w0 bit 2).
    let kind_mode = (ctxdma_flags >> 16) & 3;
    if kind_mode == 3 {
        return ST_INVALID_STATE;
    }
    let read_only = (ctxdma_flags & 3) == 1;
    let (phys_addr, limit, target, block_linear) = match mem.backing {
        nv_rs_core::rmapi::memory::Backing::Video {
            offset,
            bytes,
            pte_kind,
            scatter_id,
            ..
        } => {
            if scatter_id != 0 {
                // NV_DISP ISO ContextDma hardware descriptors accept only a single contiguous
                // [base, end] physical range; refuse scattered VRAM so NVKMS/compositor stays
                // on GPU-MMU compositing instead of scanning out discontiguous memory.
                trace(
                    b"disp bind: non-contiguous vidmem refused (client, ctxdma, mem, scatter)\0",
                    client,
                    h_ctxdma,
                    h_mem,
                    scatter_id,
                );
                return ST_INVALID_ARGUMENT;
            }
            if ctxdma_offset >= bytes {
                return ST_INVALID_ARGUMENT;
            }
            let phys = offset.saturating_add(ctxdma_offset);
            if (phys & 0xfff) != 0 {
                // Match `dispchnBindCtx_IMPL` (0x1a5c1d..0x1a5cb2): ISO ctx dmas must be 4K aligned.
                return 0x37; // NV_ERR_INVALID_OBJECT_BUFFER
            }
            let avail = bytes - ctxdma_offset;
            let lim = if ctxdma_limit != 0 {
                ctxdma_limit.min(avail.saturating_sub(1))
            } else {
                avail.saturating_sub(1)
            };
            let bl = match kind_mode {
                1 => true,
                2 => false,
                _ => pte_kind != 0,
            };
            (phys, lim, 0x1u32, bl)
        }
        nv_rs_core::rmapi::memory::Backing::System {
            pages, contiguous, ..
        } => {
            if mem.size == 0 || ctxdma_offset >= mem.size {
                return ST_INVALID_ARGUMENT;
            }
            let avail = mem.size - ctxdma_offset;
            let max_lim = avail - 1;
            let lim = if ctxdma_limit != 0 {
                ctxdma_limit.min(max_lim)
            } else {
                max_lim
            };
            let phys = match sysmem_contiguous_dma(
                gpu_id,
                pages,
                contiguous,
                ctxdma_offset,
                lim.saturating_add(1),
            ) {
                Ok(p) => p,
                Err(st) => return st,
            };
            if (phys & 0xfff) != 0 {
                return 0x37;
            }
            let bl = kind_mode == 1;
            // Host sysmem pages are WB (`PAGE_KERNEL`), so always program `SYS_COH` (`0x3`).
            (phys, lim, 0x3u32, bl)
        }
        _ => return ST_INVALID_ARGUMENT,
    };
    let device = owning_device_for_disp_bind(client, h_channel, h_ctxdma);
    disp_instmem_bind_raw(
        g,
        client,
        device,
        h_ctxdma,
        h_channel,
        chn_num,
        phys_addr,
        limit,
        target,
        block_linear,
        read_only,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn disp_instmem_bind_raw(
    g: &mut Ga10xGpu,
    client: u32,
    device: u32,
    h_ctxdma: u32,
    h_channel: u32,
    chn_num: u32,
    phys_addr: u64,
    limit: u64,
    target: u32,
    block_linear: bool,
    read_only: bool,
) -> u32 {
    if g.disp_instmem_pa == 0 {
        return ST_NOT_SUPPORTED;
    }
    let hi = usize::from(g.disp_binds_hi);
    if g.disp_binds[..hi]
        .iter()
        .any(|b| b.used && b.client == client && b.ctxdma == h_ctxdma && b.chn_num == chn_num)
    {
        return 0;
    }
    // Reuse existing descriptor slot if this ctxdma is already committed for another channel.
    let existing_idx = g.disp_binds[..hi]
        .iter()
        .find(|b| b.used && b.client == client && b.ctxdma == h_ctxdma)
        .map(|b| b.inst_32b_idx);
    let inst_32b_idx = if let Some(idx) = existing_idx {
        idx
    } else {
        let mut cand = g.disp_next_inst_idx.max(0x100);
        let mut found = None;
        for _ in 0..0x700u16 {
            if cand >= 0x800 {
                cand = 0x100;
            }
            let c = usize::from(cand);
            if (g.disp_inst_used[c >> 6] & (1u64 << (c & 63))) == 0 {
                found = Some(cand);
                break;
            }
            cand = cand.wrapping_add(1);
        }
        let Some(idx) = found else {
            return ST_NO_MEMORY;
        };
        g.disp_next_inst_idx = if idx + 1 >= 0x800 { 0x100 } else { idx + 1 };
        // Commit 5-dword descriptor at disp_instmem_pa + (idx << 5) (`instmemCommitContextDma_v03_00`).
        let desc_pa = g.disp_instmem_pa + (u64::from(idx) << 5);
        let end = phys_addr.saturating_add(limit);
        let w0 =
            target | if !read_only { 0x4 } else { 0 } | if block_linear { 0x10_0000 } else { 0 };
        let w1 = (phys_addr >> 8) as u32;
        let w2 = (phys_addr >> 40) as u32;
        let w3 = (end >> 8) as u32;
        let w4 = (end >> 40) as u32;
        g.mem.wr32_words(desc_pa, &[w0, w1, w2, w3, w4]);
        idx
    };
    // Find a free tracking slot in g.disp_binds.
    let Some(bind_slot) = g.disp_binds.iter().position(|b| !b.used) else {
        return ST_NO_MEMORY;
    };
    // O(1) linear probe of the 1024-entry hash table via `disp_hash_used` bitmask.
    let base_hash = disp_instmem_hash(client, h_ctxdma, chn_num);
    let mut hash_slot = None;
    for probe in 0..1024u32 {
        let s = ((base_hash + probe) & 0x3ff) as usize;
        if (g.disp_hash_used[s >> 6] & (1u64 << (s & 63))) == 0 {
            hash_slot = Some(s as u32);
            break;
        }
    }
    let Some(slot) = hash_slot else {
        return ST_NO_MEMORY;
    };
    let word1 =
        (client & 0x3fff) | ((u32::from(inst_32b_idx) << 14) & 0x01ff_c000) | (chn_num << 25);
    let ht_pa = g.disp_instmem_pa + u64::from(slot) * 8;
    g.mem.wr32_words(ht_pa, &[h_ctxdma, word1]);
    let _ = g.mem.fb_flush();
    let iu = usize::from(inst_32b_idx);
    g.disp_inst_used[iu >> 6] |= 1u64 << (iu & 63);
    let hs = slot as usize;
    g.disp_hash_used[hs >> 6] |= 1u64 << (hs & 63);
    g.disp_binds[bind_slot] = crate::ga10x::DispInstBind {
        used: true,
        client,
        device,
        ctxdma: h_ctxdma,
        chn_num,
        hash_slot: slot as u16,
        inst_32b_idx,
    };
    if bind_slot + 1 > usize::from(g.disp_binds_hi) {
        g.disp_binds_hi = (bind_slot + 1) as u16;
    }
    trace(
        b"disp instmem bind (ctxdma, chan, chn_num, slot)\0",
        h_ctxdma,
        h_channel,
        chn_num,
        slot,
    );
    0
}

fn clear_disp_bind_slot(g: &mut Ga10xGpu, i: usize) {
    let b = g.disp_binds[i];
    if !b.used {
        return;
    }
    let ht_pa = g.disp_instmem_pa + u64::from(b.hash_slot) * 8;
    g.mem.wr32_words(ht_pa, &[0, 0]);
    let hs = usize::from(b.hash_slot);
    g.disp_hash_used[hs >> 6] &= !(1u64 << (hs & 63));
    g.disp_binds[i].used = false;
    let mut hi = usize::from(g.disp_binds_hi);
    while hi > 0 && !g.disp_binds[hi - 1].used {
        hi -= 1;
    }
    g.disp_binds_hi = hi as u16;
    if !g.disp_binds[..hi]
        .iter()
        .any(|o| o.used && o.inst_32b_idx == b.inst_32b_idx)
    {
        let iu = usize::from(b.inst_32b_idx);
        g.disp_inst_used[iu >> 6] &= !(1u64 << (iu & 63));
    }
}

/// Unbinds `h_ctxdma` from `h_channel` in `disp_instmem_pa` (`0x0002_0103`).
#[inline(never)]
fn disp_instmem_unbind(
    g: &mut Ga10xGpu,
    node: &Node,
    client: u32,
    h_ctxdma: u32,
    h_channel: u32,
) -> u32 {
    if g.disp_instmem_pa == 0 {
        return 0;
    }
    let Some(chn_num) = disp_channel_num(node, client, h_channel) else {
        return ST_INVALID_ARGUMENT;
    };
    let mut cleared = false;
    let hi = usize::from(g.disp_binds_hi);
    for i in 0..hi {
        let b = g.disp_binds[i];
        if b.used && b.client == client && b.ctxdma == h_ctxdma && b.chn_num == chn_num {
            clear_disp_bind_slot(g, i);
            cleared = true;
        }
    }
    if cleared {
        let _ = g.mem.fb_flush();
    }
    0
}

/// Unbinds all hash entries for `(client, h_ctxdma)` on `0x0002` free.
#[inline(never)]
fn disp_instmem_unbind_all(g: &mut Ga10xGpu, client: u32, h_ctxdma: u32) {
    if g.disp_instmem_pa == 0 {
        return;
    }
    let mut cleared = false;
    let hi = usize::from(g.disp_binds_hi);
    for i in 0..hi {
        let b = g.disp_binds[i];
        if b.used && b.client == client && b.ctxdma == h_ctxdma {
            clear_disp_bind_slot(g, i);
            cleared = true;
        }
    }
    if cleared {
        let _ = g.mem.fb_flush();
    }
}

fn disp_instmem_unbind_matching(g: &mut Ga10xGpu, client: u32, device: Option<u32>) {
    if g.disp_instmem_pa == 0 {
        return;
    }
    let mut cleared = false;
    let hi = usize::from(g.disp_binds_hi);
    for i in 0..hi {
        let b = g.disp_binds[i];
        let dev_matches = match device {
            None => true,
            Some(dev) => b.device == dev || b.device == 0,
        };
        if b.used && b.client == client && dev_matches {
            clear_disp_bind_slot(g, i);
            cleared = true;
        }
    }
    if cleared {
        let _ = g.mem.fb_flush();
    }
}

/// Unbinds all hash entries for `(client, device)` on single-device teardown without disturbing
/// bindings owned by sibling devices of the same client on `g`.
#[inline(never)]
fn disp_instmem_unbind_device(g: &mut Ga10xGpu, client: u32, device: u32) {
    disp_instmem_unbind_matching(g, client, Some(device));
}

/// Unbinds all hash entries for `client` on client teardown.
#[inline(never)]
fn disp_instmem_unbind_client(g: &mut Ga10xGpu, client: u32) {
    disp_instmem_unbind_matching(g, client, None);
}

/// Updates an existing `NV01_CONTEXT_DMA` descriptor in `disp_instmem_pa` (`0x0002_0101`).
#[inline(never)]
fn disp_instmem_update(g: &mut Ga10xGpu, client: u32, h_ctxdma: u32, params: &[u8]) -> u32 {
    if g.disp_instmem_pa == 0 {
        return 0;
    }
    let embedded_h = rd(params, 0x14);
    if embedded_h != 0 && embedded_h != h_ctxdma {
        return ST_INVALID_ARGUMENT;
    }
    let hi = usize::from(g.disp_binds_hi);
    let Some(idx) = g.disp_binds[..hi]
        .iter()
        .find(|b| b.used && b.client == client && b.ctxdma == h_ctxdma)
        .map(|b| b.inst_32b_idx)
    else {
        return 0;
    };
    let flags = rd(params, 0x20);
    let desc_pa = g.disp_instmem_pa + (u64::from(idx) << 5);
    let old_base =
        (u64::from(g.mem.rd32(desc_pa + 4)) << 8) | (u64::from(g.mem.rd32(desc_pa + 8)) << 40);
    let old_end =
        (u64::from(g.mem.rd32(desc_pa + 12)) << 8) | (u64::from(g.mem.rd32(desc_pa + 16)) << 40);
    let mut base = old_base;
    let mut end = old_end;
    if flags & 1 != 0 {
        base = u64::from(rd(params, 0)) | (u64::from(rd(params, 4)) << 32);
        if flags & 2 == 0 {
            let rel_lim = old_end.saturating_sub(old_base);
            end = base.saturating_add(rel_lim);
        }
    }
    if flags & 2 != 0 {
        let lim = u64::from(rd(params, 8)) | (u64::from(rd(params, 12)) << 32);
        end = base.saturating_add(lim);
    }
    g.mem.wr32_words(
        desc_pa + 4,
        &[
            (base >> 8) as u32,
            (base >> 40) as u32,
            (end >> 8) as u32,
            (end >> 40) as u32,
        ],
    );
    let _ = g.mem.fb_flush();
    0
}

fn subdevice_of(client: u32, gpu: u32) -> Option<u32> {
    table()
        .iter()
        .find(|m| m.used && m.client == client && m.class == 0x2080 && m.gpu == gpu)
        .map(|m| m.object)
}

pub(crate) fn subdevice_of_for_gpu(client: u32, gpu: u32) -> Option<u32> {
    subdevice_of(client, gpu)
}

#[inline(never)]
pub(crate) fn cancel_kernel_event(gpu: u32, client: u32, handle: u32) {
    purge_deferred_kcbs(client, handle);
    if let Some(g) = ga10x::get(gpu) {
        g.ev.cancel_kernel_cb(client, handle);
    } else {
        ga10x::each_active(|g| {
            g.ev.cancel_kernel_cb(client, handle);
        });
    }
}
/// Returns `true` if `client` still has any live `CLASS_ROOT` mirror on any GPU.
pub(crate) fn has_client_root(client: u32) -> bool {
    let hi = mirror_hi();
    table()[..hi]
        .iter()
        .any(|m| m.used && m.class == CLASS_ROOT && m.client == client)
}

/// Returns `true` if `client` still has any live `CLASS_ROOT` mirror on `gpu`.
pub(crate) fn has_client_root_on_gpu(gpu: u32, client: u32) -> bool {
    let hi = mirror_hi();
    table()[..hi]
        .iter()
        .any(|m| m.used && m.gpu == gpu && m.class == CLASS_ROOT && m.client == client)
}

/// Returns `true` if any `CLASS_ROOT` mirror across all GPUs is `unconfirmed` or `quarantined`
/// (keeps `gsp_route::pre` active even after the last GA10x runtime stops or enters quarantine).
pub(crate) fn has_any_unconfirmed_root() -> bool {
    let hi = mirror_hi();
    if hi == 0 {
        return false;
    }
    table()[..hi]
        .iter()
        .any(|m| m.used && m.class == CLASS_ROOT && (m.unconfirmed || m.quarantined))
}

/// Returns `true` if `client` has any `CLASS_ROOT` mirror on any GPU whose teardown is
/// `unconfirmed` or `quarantined`.
pub(crate) fn has_unconfirmed_client_root(client: u32) -> bool {
    let hi = mirror_hi();
    table()[..hi].iter().any(|m| {
        m.used && m.class == CLASS_ROOT && m.client == client && (m.unconfirmed || m.quarantined)
    })
}

/// Returns `true` if `client` has a `CLASS_ROOT` mirror on any GPU that was preserved across
/// DMA-quarantined GPU teardown (`quarantined == true`).
pub(crate) fn has_quarantined_client_root(client: u32) -> bool {
    let hi = mirror_hi();
    table()[..hi]
        .iter()
        .any(|m| m.used && m.class == CLASS_ROOT && m.client == client && m.quarantined)
}

/// Drops all `quarantined` `CLASS_ROOT` mirror slots for `client` once `Node` has promoted
/// `client` onto `QUARANTINED_UNCONFIRMED_OWNER`.
pub(crate) fn clear_quarantined_client_roots(client: u32) {
    let hi = mirror_hi();
    for i in 0..hi {
        let m = table()[i];
        if m.used && m.class == CLASS_ROOT && m.client == client && m.quarantined {
            clear_mirror_slot(i);
        }
    }
}

/// Returns `true` if `client` has a `CLASS_ROOT` mirror on `gpu` whose GSP-RM teardown was not
/// confirmed (`unconfirmed || quarantined`).
pub(crate) fn is_client_unconfirmed_on_gpu(gpu: u32, client: u32) -> bool {
    let hi = mirror_hi();
    table()[..hi].iter().any(|m| {
        m.used
            && m.class == CLASS_ROOT
            && m.gpu == gpu
            && m.client == client
            && (m.unconfirmed || m.quarantined)
    })
}

/// Marks `client`'s `CLASS_ROOT` mirror on `gpu` as `unconfirmed`. Returns `true` when found.
fn mark_client_unconfirmed_on_gpu(gpu: u32, client: u32) -> bool {
    let hi = mirror_hi();
    let mut found = false;
    for m in table()[..hi].iter_mut() {
        if m.used && m.class == CLASS_ROOT && m.gpu == gpu && m.client == client {
            m.unconfirmed = true;
            found = true;
        }
    }
    found
}

/// Finishes host-side `gsp_route` cleanup for a retained client once all of its GSP-RM roots
/// have been confirmed freed or cleanly torn down on GPU removal.
#[inline(never)]
pub(crate) fn finish_reclaimed_client(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
) {
    purge_deferred_kcbs(client, 0);
    drop_mem_mapper_client(client);
    clear_nonstall_actions_client(client);
    #[cfg(test)]
    run_test_close_hook(client, true);
    gpu_nice.remove_client(client);
}

/// Frees a single GSP-mirrored object during `0x29` (`NV_ESC_RM_FREE`) `pre` BEFORE
/// `Node::execute_full` tears down local memory objects and DMA mappings. Returns `Some(st)`
/// if GSP-RM rejected/failed the free (aborts local teardown so DMA pages and pending callbacks
/// remain intact), or `None` once GSP-RM confirmed the free (or the GPU is no longer active).
#[inline(never)]
fn pre_free_mirrored_object(
    node: &mut Node,
    client: u32,
    parent: u32,
    object: u32,
    m: Mirror,
) -> Option<u32> {
    match ga10x::get(m.gpu) {
        Some(g) => {
            let eff_parent = if m.parent != 0 { m.parent } else { parent };
            let r = g.rm_free(client, eff_parent, object);
            trace(
                b"free (client, object, class, status)\0",
                client,
                object,
                m.class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            drop_mem_mapper(client, object);
            disp_instmem_unbind_all(g, client, object);
            purge_and_unbind_modeset(Some(g), client, object);
            // `drop_subtree` also cancels pending kernel callbacks and drops any `0x00fe`
            // MemoryMapper for `object` and every child in its confirmed freed subtree without
            // disturbing sibling devices or unconfirmed frees.
            drop_subtree(&mut node.gpu_nice, Some(g), true, m.gpu, client, object);
            None
        }
        None => {
            drop_mem_mapper(client, object);
            drop_subtree(&mut node.gpu_nice, None, false, m.gpu, client, object);
            None
        }
    }
}

fn clear_gpu_client_host_state(g: &mut Ga10xGpu, client: u32) {
    g.clear_nvenc_overflow_client(client);
    if g.compute_mode_res_client == client {
        g.compute_mode_res_client = 0;
    }
    if g.zbc_mutated {
        g.rm_ctrl_cache.invalidate_keyed(0x9096_0107);
    }
}

/// Per-wait TLB busy-poll bound (us) for async retained-root retirement; two waits in
/// `VfTlbInvalidate::issue` stay <= 1 ms total under `nv_rs_rmapi_lock`.
const ASYNC_RETAINED_TLB_TIMEOUT_US: u64 = 500;

/// Sends `g.rm_free(client, 0, client)` for one `(gpu, client)` root and cancels pending
/// callbacks + releases firmware-owned state only on confirmed `Ok(0)`. Returns `true` when all
/// VAS roots retired within `tlb_timeout_us`, or `false` if any VAS root remains quarantined in
/// `unretired_vas` for bounded retry.
#[inline(never)]
fn finish_confirmed_gpu_client_root_bounded(
    g: &mut Ga10xGpu,
    gpu: u32,
    client: u32,
    tlb_timeout_us: u64,
) -> bool {
    purge_deferred_kcbs_gpu_client(gpu, client, 0);
    g.ev.cancel_kernel_cb(client, 0);
    clear_gpu_client_host_state(g, client);
    disp_instmem_unbind_client(g, client);
    purge_modeset_client(client);
    objs::client_free_bounded(g, client, tlb_timeout_us)
}

fn free_client_root_on_gpu_raw(gpu: u32, client: u32) -> Result<u32, i32> {
    let Some(g) = ga10x::get(gpu) else {
        purge_deferred_kcbs_gpu_client(gpu, client, 0);
        return Ok(0);
    };
    if is_client_free_confirmed(gpu, client) {
        return match objs::retry_unretired_vas(g, 0, 0) {
            Some(false) => Err(crate::ga10x_gsp::ETIMEDOUT),
            Some(true) | None => Ok(0),
        };
    }
    let r = g.rm_free(client, 0, client);
    trace(
        b"free client (client, gpu, status)\0",
        client,
        gpu,
        err(r),
        0,
    );
    if r == Ok(0) {
        mark_client_free_confirmed(gpu, client);
        if !finish_confirmed_gpu_client_root_bounded(g, gpu, client, 200_000) {
            return Err(crate::ga10x_gsp::ETIMEDOUT);
        }
    }
    r
}

fn free_client_root_on_gpu(gpu: u32, client: u32) -> Result<(), u32> {
    match free_client_root_on_gpu_raw(gpu, client) {
        Ok(0) => Ok(()),
        r => Err(status(r)),
    }
}

fn free_client_inner_with<F>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
    drop_on_error: bool,
    mut rm_free_root: F,
) -> Result<(), u32>
where
    F: FnMut(u32, u32) -> Result<(), u32>,
{
    let roots: [Option<(u32, bool)>; 8] = {
        let mut r = [None; 8];
        let mut n = 0;
        let hi = mirror_hi();
        for m in table()[..hi].iter() {
            if m.used && m.class == CLASS_ROOT && m.client == client && n < 8 {
                r[n] = Some((m.gpu, m.quarantined));
                n += 1;
            }
        }
        r
    };
    let mut first_err: Option<u32> = None;
    for (gpu, quarantined) in roots.into_iter().flatten() {
        let res = if quarantined {
            Err(ST_INVALID_STATE)
        } else {
            rm_free_root(gpu, client)
        };
        match res {
            Ok(()) => {
                clear_gpu_retry_backoff(gpu);
                purge_deferred_kcbs_gpu_client(gpu, client, 0);
                drop_mem_mapper_gpu_client(gpu, client);
                drop_client(gpu, client);
            }
            Err(st) => {
                if first_err.is_none() {
                    first_err = Some(st);
                }
                if drop_on_error && !quarantined {
                    purge_deferred_kcbs_gpu_client(gpu, client, 0);
                    if let Some(g) = ga10x::get(gpu) {
                        g.ev.cancel_kernel_cb(client, 0);
                        clear_gpu_client_host_state(g, client);
                    }
                    drop_client(gpu, client);
                } else if !drop_on_error {
                    // Mark remaining live roots teardown-only so partial multi-GPU root free
                    // rejects ordinary client operations until retry or close finishes teardown.
                    let _ = mark_client_unconfirmed_on_gpu(gpu, client);
                }
            }
        }
    }
    if first_err.is_none() || drop_on_error {
        finish_reclaimed_client(gpu_nice, client);
    }
    match first_err {
        None => Ok(()),
        Some(st) => Err(st),
    }
}

/// Frees all GSP-RM mirrors of `client`. When `drop_on_error` is `false` (explicit `0x29`
/// `RM_FREE` pre-pass), an unconfirmed GPU keeps its mirrors and pending callbacks intact and
/// returns `Err(status)` so `Node` does not free DMA pages out from under potentially active
/// channels. When `true` (`post` fallback after `Node` already freed the client), non-quarantined
/// mirrors and callbacks are dropped unconditionally.
#[inline(never)]
fn free_client_inner(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
    drop_on_error: bool,
) -> Result<(), u32> {
    free_client_inner_with(gpu_nice, client, drop_on_error, free_client_root_on_gpu)
}

#[inline(never)]
fn free_client(gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable, client: u32) -> bool {
    free_client_inner(gpu_nice, client, true).is_ok()
}

#[inline(never)]
fn apply_tsg_policy_ga10x(
    g: &mut Ga10xGpu,
    client: u32,
    tsg_handle: u32,
    policy: &nv_rs_core::gpu_nice::TsgSchedulePolicy,
    sched_now: bool,
    preempt_now: bool,
    preempt_wait: bool,
) -> (
    nv_rs_core::gpu_nice::SchedSyncOutcome,
    nv_rs_core::gpu_nice::PreemptSyncOutcome,
    bool,
) {
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};
    let is_timeout = |r: Result<u32, i32>| matches!(r, Err(crate::ga10x_gsp::ETIMEDOUT) | Ok(0x65));
    let mut sched_outcome = SchedSyncOutcome::Applied;
    if sched_now {
        let mut il = (policy.interleave as u32).to_le_bytes();
        let r_il = g.rm_control_staged(
            client,
            tsg_handle,
            nv_rs_core::gpu_nice::CMD_TSG_SET_INTERLEAVE_LEVEL,
            &mut il,
        );
        if r_il != Ok(0) {
            trace(
                b"gpu_nice SET_INTERLEAVE err (tsg, status)\0",
                tsg_handle,
                err(r_il.map_err(|(e, _)| e)),
                0,
                0,
            );
            let (outcome, timed_out) = classify_ga10x_interleave_result(r_il);
            if timed_out {
                return (
                    outcome,
                    if preempt_now {
                        PreemptSyncOutcome::Rejected
                    } else {
                        PreemptSyncOutcome::Applied
                    },
                    true,
                );
            }
            sched_outcome = outcome;
        } else {
            let mut ts = policy.timeslice_us.to_le_bytes();
            let r_ts = g.rm_control(
                client,
                tsg_handle,
                nv_rs_core::gpu_nice::CMD_TSG_SET_TIMESLICE,
                &mut ts,
            );
            if r_ts != Ok(0) {
                trace(
                    b"gpu_nice SET_TIMESLICE err (tsg, status)\0",
                    tsg_handle,
                    err(r_ts),
                    0,
                    0,
                );
                if is_timeout(r_ts) {
                    return (
                        SchedSyncOutcome::PartialUnknown,
                        if preempt_now {
                            PreemptSyncOutcome::Rejected
                        } else {
                            PreemptSyncOutcome::Applied
                        },
                        true,
                    );
                }
                sched_outcome = SchedSyncOutcome::PartialUnknown;
            }
        }
    }

    let mut preempt_outcome = PreemptSyncOutcome::Applied;
    if preempt_now {
        if sched_outcome != SchedSyncOutcome::Applied {
            preempt_outcome = PreemptSyncOutcome::Rejected;
        } else {
            let mut pr = [0u8; 8];
            if preempt_wait {
                pr[0] = 1; // bWait = NV_TRUE
                pr[1] = 1; // bManualTimeout = NV_TRUE
                wr(&mut pr, 4, 5_000);
            }
            let r_pr = g.rm_control_staged(
                client,
                tsg_handle,
                nv_rs_core::gpu_nice::CMD_TSG_PREEMPT,
                &mut pr,
            );
            if r_pr != Ok(0) {
                trace(
                    b"gpu_nice PREEMPT err (tsg, status)\0",
                    tsg_handle,
                    err(r_pr.map_err(|(e, _)| e)),
                    0,
                    0,
                );
                let (po, ambiguous) = classify_ga10x_preempt_result(r_pr);
                if ambiguous {
                    return (sched_outcome, po, true);
                }
                preempt_outcome = po;
            }
        }
    }
    (sched_outcome, preempt_outcome, false)
}

/// Applies a pending `gpu_nice` TSG scheduling update onto an active GA10x+ GSP-RM session.
/// Caller holds `nv_rs_rmapi_lock`. Returns `(sched_outcome, preempt_outcome, channels_ok, timed_out)`.
#[inline(never)]
pub(crate) fn apply_gpu_nice_sync(
    action: &nv_rs_core::gpu_nice::TsgSyncAction,
) -> (
    nv_rs_core::gpu_nice::SchedSyncOutcome,
    nv_rs_core::gpu_nice::PreemptSyncOutcome,
    bool,
    bool,
) {
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};
    let Some(g) = ga10x::get(action.gpu_id) else {
        return (
            SchedSyncOutcome::Applied,
            PreemptSyncOutcome::Applied,
            true,
            false,
        );
    };
    if find(action.client, action.handle).is_none() {
        return (
            SchedSyncOutcome::Applied,
            PreemptSyncOutcome::Applied,
            true,
            false,
        );
    }
    let (sched_outcome, preempt_outcome, timed_out) = if action.sched_now || action.preempt_now {
        apply_tsg_policy_ga10x(
            g,
            action.client,
            action.handle,
            &action.policy,
            action.sched_now,
            action.preempt_now,
            action.preempt_wait,
        )
    } else {
        (
            SchedSyncOutcome::Applied,
            PreemptSyncOutcome::Applied,
            false,
        )
    };
    (sched_outcome, preempt_outcome, true, timed_out)
}

#[cfg(test)]
static TEST_CLOSE_HOOK: std::sync::Mutex<Option<fn(u32, bool)>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn run_test_close_hook(client: u32, after_action_clear: bool) {
    let hook = *TEST_CLOSE_HOOK.lock().unwrap();
    if let Some(f) = hook {
        f(client, after_action_clear);
    }
}

#[cfg(test)]
pub(crate) fn test_set_close_hook(hook: Option<fn(u32, bool)>) {
    *TEST_CLOSE_HOOK.lock().unwrap() = hook;
}

#[cfg(test)]
pub(crate) fn test_seed_client_root_and_action(
    gpu: u32,
    client: u32,
    owner: u64,
    source: u32,
    ev_idx: u32,
    action: u32,
) {
    assert!(add(Mirror {
        used: true,
        gpu,
        owner,
        client,
        parent: 0,
        object: client,
        class: CLASS_ROOT,
        ..EMPTY
    }));
    set_nonstall_action(client, source, ev_idx, action);
}

#[cfg(test)]
pub(crate) fn test_has_nonstall_action(client: u32, source: u32, ev_idx: u32) -> bool {
    let table = unsafe { &*core::ptr::addr_of!(NONSTALL_ACTIONS) };
    table
        .iter()
        .any(|e| e.used && e.client == client && e.source == source && e.ev_idx == ev_idx)
}

#[cfg(test)]
pub(crate) fn test_clear_fast_nonstall_state() {
    let actions = unsafe { &mut *core::ptr::addr_of_mut!(NONSTALL_ACTIONS) };
    for e in actions.iter_mut() {
        *e = EMPTY_NONSTALL_ACTION;
    }
    LAST_FAST_EV_GEN.store(u64::MAX, core::sync::atomic::Ordering::Relaxed);
    LAST_FAST_ACT_GEN.store(u64::MAX, core::sync::atomic::Ordering::Relaxed);
    LAST_FAST_ASYNC.store(u32::MAX, core::sync::atomic::Ordering::Relaxed);
}

fn close_with<T, F, G>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    owner: u64,
    retained_owner: u64,
    cooldown_ns: u64,
    mut now_fn: T,
    mut rm_free_root: F,
    mut on_unconfirmed: G,
) -> ([u32; MAX_RETRY_BACKOFF_GPUS], usize)
where
    T: FnMut() -> u64,
    F: FnMut(u32, u32) -> Result<(), u32>,
    G: FnMut(u32),
{
    let mut confirmed_gpus = [0u32; MAX_RETRY_BACKOFF_GPUS];
    let mut confirmed_len = 0usize;
    if owner == retained_owner {
        return (confirmed_gpus, 0);
    }
    let remove_confirmed = |confirmed: &mut [u32; MAX_RETRY_BACKOFF_GPUS], len: &mut usize, gpu: u32| {
        if let Some(pos) = confirmed[..*len].iter().position(|&g| g == gpu) {
            *len -= 1;
            confirmed[pos] = confirmed[*len];
        }
    };
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if !e.used || e.class != CLASS_ROOT || e.owner != owner {
            continue;
        }
        let client = e.client;
        #[cfg(test)]
        run_test_close_hook(client, false);
        let mut any_failed = false;
        let hi2 = mirror_hi();
        for j in 0..hi2 {
            let m = table()[j];
            if !m.used || m.class != CLASS_ROOT || m.client != client || m.owner != owner {
                continue;
            }
            let gpu = m.gpu;
            if m.quarantined || gpu_in_retry_backoff(gpu, now_fn()) {
                remove_confirmed(&mut confirmed_gpus, &mut confirmed_len, gpu);
                table()[j].owner = retained_owner;
                table()[j].unconfirmed = true;
                any_failed = true;
            } else if rm_free_root(gpu, client).is_ok() {
                clear_gpu_retry_backoff(gpu);
                if confirmed_len < confirmed_gpus.len()
                    && !confirmed_gpus[..confirmed_len].contains(&gpu)
                {
                    confirmed_gpus[confirmed_len] = gpu;
                    confirmed_len += 1;
                }
                purge_deferred_kcbs_gpu_client(gpu, client, 0);
                drop_mem_mapper_gpu_client(gpu, client);
                drop_client(gpu, client);
            } else {
                // Keep the unconfirmed `CLASS_ROOT` mirror parked on `retained_owner` so a later
                // retry (once GSP-RM recovers) or GPU removal can reclaim the client and its DMA.
                // Arm retry backoff immediately and exclude `gpu` from deferred retries in this
                // close so a superseded earlier success on `gpu` never re-probes a hung GPU.
                remove_confirmed(&mut confirmed_gpus, &mut confirmed_len, gpu);
                note_gpu_retry_backoff(gpu, now_fn(), cooldown_ns);
                table()[j].owner = retained_owner;
                table()[j].unconfirmed = true;
                any_failed = true;
            }
        }
        if !has_client_root(client) {
            finish_reclaimed_client(gpu_nice, client);
        }
        if any_failed {
            for mm in mem_mappers().iter_mut() {
                if mm.used && mm.client == client {
                    mm.owner = retained_owner;
                }
            }
            on_unconfirmed(client);
        }
    }
    (confirmed_gpus, confirmed_len)
}

/// A file was released: its clients go in GSP-RM first, BEFORE `Node::close_full` unmaps GPU
/// VA PTEs and frees sysmem DMA pages. For every client whose GSP-RM teardown fails on any GPU,
/// its unconfirmed `CLASS_ROOT` mirror is re-tagged onto `retained_owner` (preserving mirror
/// state for retry with zero fixed-capacity overflow) and `on_unconfirmed(client)` is invoked
/// so only failed clients are retained in `Node`.
///
/// Only GPUs that just confirmed a clean `RM_FREE` during this close (and did not enter retry
/// backoff) retry `retained_owner` roots, so unrelated file closes never synchronously probe a
/// hung GPU under the shared RMAPI mutex.
#[inline(never)]
pub(crate) fn close<G: FnMut(u32)>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    owner: u64,
    retained_owner: u64,
    on_unconfirmed: G,
) {
    let (confirmed_gpus, confirmed_len) = close_with(
        gpu_nice,
        owner,
        retained_owner,
        RETRY_COOLDOWN_NS,
        crate::ga10x_gsp::now_ns,
        free_client_root_on_gpu,
        on_unconfirmed,
    );
    for &gpu in &confirmed_gpus[..confirmed_len] {
        retry_retained_clients_on_gpu(gpu_nice, retained_owner, gpu);
    }
}

fn retry_retained_clients_for_gpu_raw_with<T, F>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
    only_gpu: Option<u32>,
    cooldown_ns: u64,
    mut now_fn: T,
    mut rm_free_root: F,
) where
    T: FnMut() -> u64,
    F: FnMut(u32, u32) -> Result<u32, i32>,
{
    let mut failed_gpus = [0u32; MAX_RETRY_BACKOFF_GPUS];
    let mut failed_len = 0usize;
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if !e.used || e.class != CLASS_ROOT || e.owner != retained_owner || e.quarantined {
            continue;
        }
        let (gpu, client) = (e.gpu, e.client);
        if only_gpu.is_some_and(|target| gpu != target) {
            continue;
        }
        let now = now_fn();
        if failed_gpus[..failed_len].contains(&gpu)
            || has_pending_retained_probe(gpu)
            || gpu_in_retry_backoff(gpu, now)
            || now < e.retry_after_ns
        {
            continue;
        }
        match rm_free_root(gpu, client) {
            Ok(0) => {
                clear_gpu_retry_backoff(gpu);
                purge_deferred_kcbs_gpu_client(gpu, client, 0);
                drop_mem_mapper_gpu_client(gpu, client);
                drop_client(gpu, client);
                if !has_client_root(client) {
                    finish_reclaimed_client(gpu_nice, client);
                }
            }
            res => {
                // Honor the same failure classification as the async retry worker: a definite
                // non-timeout RM refusal defers only this root so sibling eligible roots on the
                // same responsive GPU still get a turn; transport failures/timeouts arm GPU-wide
                // cooldown and stop retrying this GPU for the remainder of the pass.
                if note_async_retained_failure(gpu, client, res, now_fn(), cooldown_ns)
                    && failed_len < failed_gpus.len()
                {
                    failed_gpus[failed_len] = gpu;
                    failed_len += 1;
                }
            }
        }
    }
}

#[cfg(test)]
fn retry_retained_clients_for_gpu_with<T, F>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
    only_gpu: Option<u32>,
    cooldown_ns: u64,
    now_fn: T,
    mut rm_free_root: F,
) where
    T: FnMut() -> u64,
    F: FnMut(u32, u32) -> Result<(), u32>,
{
    retry_retained_clients_for_gpu_raw_with(
        gpu_nice,
        retained_owner,
        only_gpu,
        cooldown_ns,
        now_fn,
        |gpu, client| match rm_free_root(gpu, client) {
            Ok(()) => Ok(0),
            Err(st) if st == ST_INVALID_STATE => Err(crate::ga10x_gsp::ENODEV),
            Err(st) => Ok(st),
        },
    );
}

#[cfg(test)]
fn retry_retained_clients_with<T, F>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
    cooldown_ns: u64,
    now_fn: T,
    rm_free_root: F,
) where
    T: FnMut() -> u64,
    F: FnMut(u32, u32) -> Result<(), u32>,
{
    retry_retained_clients_for_gpu_with(
        gpu_nice,
        retained_owner,
        None,
        cooldown_ns,
        now_fn,
        rm_free_root,
    );
}

fn finish_retained_root_drop(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    gpu: u32,
    client: u32,
    expected_backoff_gen: Option<u64>,
) {
    match expected_backoff_gen {
        Some(armed_gen) => clear_gpu_retry_backoff_if_unchanged(gpu, armed_gen),
        None => clear_gpu_retry_backoff(gpu),
    }
    purge_deferred_kcbs_gpu_client(gpu, client, 0);
    drop_mem_mapper_gpu_client(gpu, client);
    drop_client(gpu, client);
    if !has_client_root(client) {
        finish_reclaimed_client(gpu_nice, client);
    }
}

fn is_active_retained_root(gpu: u32, client: u32, retained_owner: u64) -> bool {
    let hi = mirror_hi();
    table()[..hi].iter().any(|m| {
        m.used
            && m.class == CLASS_ROOT
            && m.gpu == gpu
            && m.client == client
            && m.owner == retained_owner
            && !m.quarantined
    })
}

/// Non-blocking step for the delayed retained-root retry worker: polls any in-flight async
/// `FREE` probes (releasing `nv_rs_rmapi_lock` between 100 ms polls rather than holding the
/// global mutex across 10 s firmware reply deadlines), cancels expired probes and arms their
/// 30 s cooldown, starts at most one non-blocking probe per due GPU per pass (even when replies
/// arrive immediately), and returns the next delay in ms (`100` ms while any probe is in flight
/// or another due root remains on a GPU that already submitted this pass, remaining cooldown
/// while waiting, or `0` when no non-quarantined retained roots remain).
#[allow(clippy::too_many_arguments)]
fn step_retained_clients_async_with<T, S, P, C>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
    only_gpu: Option<u32>,
    cooldown_ns: u64,
    probe_timeout_ns: u64,
    mut now_fn: T,
    mut start_probe: S,
    mut poll_probe: P,
    mut cancel_probe: C,
) -> u32
where
    T: FnMut() -> u64,
    S: FnMut(u32, u32) -> Result<Option<u32>, i32>,
    P: FnMut(u32, u32, u32) -> crate::ga10x_gsp::AsyncFreePoll,
    C: FnMut(u32, u32),
{
    use crate::ga10x_gsp::AsyncFreePoll;
    let now = now_fn();
    let mut submitted_gpus = [0u32; MAX_RETRY_BACKOFF_GPUS];
    let mut submitted_len = 0usize;
    let mut vas_retried_gpus = [0u32; MAX_RETRY_BACKOFF_GPUS];
    let mut vas_retried_len = 0usize;
    let record_gpu = |list: &mut [u32; MAX_RETRY_BACKOFF_GPUS], len: &mut usize, gpu: u32| {
        if *len < list.len() && !list[..*len].contains(&gpu) {
            list[*len] = gpu;
            *len += 1;
        }
    };

    // 1. Poll existing in-flight probes (zero blocking wait).
    for idx in 0..MAX_RETRY_BACKOFF_GPUS {
        let p = pending_retained_probes()[idx];
        if !p.used || only_gpu.is_some_and(|target| p.gpu != target) {
            continue;
        }
        if !is_active_retained_root(p.gpu, p.client, retained_owner) {
            cancel_probe(p.gpu, p.seq);
            pending_retained_probes()[idx] = EMPTY_RETAINED_PROBE;
            continue;
        }
        match poll_probe(p.gpu, p.client, p.seq) {
            AsyncFreePoll::Ready(Ok(0)) => {
                pending_retained_probes()[idx] = EMPTY_RETAINED_PROBE;
                // Do not clear a newer cooldown armed after this probe started.
                finish_retained_root_drop(gpu_nice, p.gpu, p.client, Some(p.backoff_gen));
            }
            AsyncFreePoll::Ready(Err(e)) if e == crate::ga10x_gsp::EBUSY => {
                // Firmware FREE was confirmed, but bounded hardware VAS TLB retirement timed out:
                // keep the root parked (backing stays pinned) and advance retirement next tick.
                pending_retained_probes()[idx] = EMPTY_RETAINED_PROBE;
                record_gpu(&mut vas_retried_gpus, &mut vas_retried_len, p.gpu);
            }
            AsyncFreePoll::Ready(res) => {
                pending_retained_probes()[idx] = EMPTY_RETAINED_PROBE;
                let _ = note_async_retained_failure(p.gpu, p.client, res, now, cooldown_ns);
            }
            AsyncFreePoll::Pending => {
                if now >= p.deadline_ns {
                    cancel_probe(p.gpu, p.seq);
                    pending_retained_probes()[idx] = EMPTY_RETAINED_PROBE;
                    note_gpu_retry_backoff(p.gpu, now, cooldown_ns);
                }
            }
        }
    }

    // 2. Start at most one non-blocking probe per due GPU in this pass (even if the reply arrives
    // immediately) so a backlog of ready replies never monopolizes `nv_rs_rmapi_lock`.
    let hi = mirror_hi();
    for i in 0..hi {
        let e = table()[i];
        if !e.used || e.class != CLASS_ROOT || e.owner != retained_owner || e.quarantined {
            continue;
        }
        let (gpu, client) = (e.gpu, e.client);
        if only_gpu.is_some_and(|target| gpu != target) {
            continue;
        }
        let already_blocked = if e.free_confirmed {
            vas_retried_gpus[..vas_retried_len].contains(&gpu)
                || gpu_in_retry_backoff(gpu, now)
                || now < e.retry_after_ns
        } else {
            has_pending_retained_probe(gpu)
                || submitted_gpus[..submitted_len].contains(&gpu)
                || gpu_in_retry_backoff(gpu, now)
                || now < e.retry_after_ns
        };
        if already_blocked {
            continue;
        }
        let backoff_gen = gpu_retry_backoff_gen(gpu);
        match start_probe(gpu, client) {
            Ok(None) => {
                // GPU already cleanly gone (not quarantined) or VAS retirement confirmed: drop root.
                finish_retained_root_drop(gpu_nice, gpu, client, Some(backoff_gen));
            }
            Ok(Some(seq)) => {
                record_gpu(&mut submitted_gpus, &mut submitted_len, gpu);
                // Fast check once in case the reply arrived immediately; otherwise park for 100 ms poll.
                match poll_probe(gpu, client, seq) {
                    AsyncFreePoll::Ready(Ok(0)) => {
                        finish_retained_root_drop(gpu_nice, gpu, client, Some(backoff_gen));
                    }
                    AsyncFreePoll::Ready(Err(err)) if err == crate::ga10x_gsp::EBUSY => {
                        // Bounded VAS TLB retirement did not finish within the poll budget: keep
                        // the root parked (backing pinned) and retry retirement on the next tick.
                        record_gpu(&mut vas_retried_gpus, &mut vas_retried_len, gpu);
                    }
                    AsyncFreePoll::Ready(res) => {
                        let _ = note_async_retained_failure(gpu, client, res, now, cooldown_ns);
                    }
                    AsyncFreePoll::Pending => {
                        if let Some(slot) = pending_retained_probes().iter_mut().find(|s| !s.used) {
                            *slot = PendingRetainedProbe {
                                used: true,
                                gpu,
                                client,
                                seq,
                                deadline_ns: now.saturating_add(probe_timeout_ns),
                                backoff_gen,
                            };
                        } else {
                            cancel_probe(gpu, seq);
                            note_gpu_retry_backoff(gpu, now, cooldown_ns);
                        }
                    }
                }
            }
            Err(err) if err == crate::ga10x_gsp::EBUSY => {
                // If `e.free_confirmed`, local VAS TLB retirement is still pending: record only in
                // `vas_retried_gpus` so sibling roots can still submit their GSP-RM FREE in this
                // pass; otherwise host posted-event FIFO/GMC recovery yielded without arming 30 s.
                if e.free_confirmed {
                    record_gpu(&mut vas_retried_gpus, &mut vas_retried_len, gpu);
                } else {
                    record_gpu(&mut submitted_gpus, &mut submitted_len, gpu);
                }
            }
            Err(_) => {
                note_gpu_retry_backoff(gpu, now, cooldown_ns);
            }
        }
    }

    next_retained_retry_delay_ms_with(retained_owner, now, &submitted_gpus[..submitted_len])
}

fn step_retained_clients_async_inner(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
    only_gpu: Option<u32>,
) -> u32 {
    use crate::ga10x_gsp::AsyncFreePoll;
    step_retained_clients_async_with(
        gpu_nice,
        retained_owner,
        only_gpu,
        RETRY_COOLDOWN_NS,
        RETAINED_PROBE_TIMEOUT_NS,
        crate::ga10x_gsp::now_ns,
        |gpu, client| {
            let Some(g) = ga10x::get(gpu) else {
                if crate::rmapi_node::is_gpu_dma_quarantined(gpu) {
                    return Err(crate::ga10x_gsp::ENODEV);
                }
                purge_deferred_kcbs_gpu_client(gpu, client, 0);
                return Ok(None);
            };
            if is_client_free_confirmed(gpu, client) {
                return match objs::retry_unretired_vas_bounded(
                    g,
                    0,
                    0,
                    ASYNC_RETAINED_TLB_TIMEOUT_US,
                ) {
                    Some(false) => Err(crate::ga10x_gsp::EBUSY),
                    Some(true) | None => Ok(None),
                };
            }
            g.start_async_rm_free(client, 0, client).map(Some)
        },
        |gpu, client, seq| {
            let Some(g) = ga10x::get(gpu) else {
                return AsyncFreePoll::Ready(Err(crate::ga10x_gsp::ENODEV));
            };
            let res = g.poll_async_rm_free(seq);
            if let AsyncFreePoll::Ready(Ok(0)) = res {
                mark_client_free_confirmed(gpu, client);
                if !finish_confirmed_gpu_client_root_bounded(
                    g,
                    gpu,
                    client,
                    ASYNC_RETAINED_TLB_TIMEOUT_US,
                ) {
                    return AsyncFreePoll::Ready(Err(crate::ga10x_gsp::EBUSY));
                }
            }
            res
        },
        |gpu, seq| {
            if let Some(g) = ga10x::get(gpu) {
                g.cancel_async_rm_free(seq);
            }
        },
    )
}

/// Production non-blocking step invoked by `nv_rs_rmapi_retry_retained` under `nv_rs_rmapi_lock`.
#[inline(never)]
pub(crate) fn step_retained_clients_async(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
) -> u32 {
    step_retained_clients_async_inner(gpu_nice, retained_owner, None)
}

/// Retries GSP-RM `rm_free(client, 0, client)` for clients parked on `retained_owner` scoped
/// to `gpu_id`, bounded by `RETRY_COOLDOWN_NS` while GSP-RM remains unresponsive. When `gpu_id`
/// already has a pending async probe in flight, polls that probe non-blockingly instead of
/// sending a duplicate synchronous `FREE`.
#[inline(never)]
pub(crate) fn retry_retained_clients_on_gpu(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    retained_owner: u64,
    gpu_id: u32,
) {
    if has_pending_retained_probe(gpu_id) {
        let _ = step_retained_clients_async_inner(gpu_nice, retained_owner, Some(gpu_id));
        return;
    }
    retry_retained_clients_for_gpu_raw_with(
        gpu_nice,
        retained_owner,
        Some(gpu_id),
        RETRY_COOLDOWN_NS,
        crate::ga10x_gsp::now_ns,
        free_client_root_on_gpu_raw,
    );
}

fn next_retained_retry_delay_ms_with(
    retained_owner: u64,
    now_ns: u64,
    submitted_gpus: &[u32],
) -> u32 {
    if any_pending_retained_probe() {
        return RETAINED_PROBE_POLL_MS;
    }
    let hi = mirror_hi();
    let mut best: Option<u32> = None;
    for m in table()[..hi].iter() {
        if !m.used || m.class != CLASS_ROOT || m.owner != retained_owner || m.quarantined {
            continue;
        }
        let gpu_wait = retry_backoff()
            .iter()
            .find(|b| b.used && b.gpu == m.gpu)
            .and_then(|b| remaining_backoff_ms(b.next_retry_ns, now_ns));
        let root_wait = remaining_backoff_ms(m.retry_after_ns, now_ns);
        let ms = match (gpu_wait, root_wait) {
            (Some(g), Some(r)) => g.max(r),
            (Some(g), None) => g,
            (None, Some(r)) => r,
            (None, None) => {
                if m.free_confirmed || submitted_gpus.contains(&m.gpu) {
                    RETAINED_PROBE_POLL_MS
                } else {
                    1_000
                }
            }
        };
        best = Some(best.map_or(ms, |cur| cur.min(ms)));
    }
    best.unwrap_or(0)
}

/// Returns the delay in milliseconds until the next non-quarantined `retained_owner` root is due
/// for a background retry (`100` ms while an async probe is in flight), or `0` when none remain.
#[cfg(not(feature = "host"))]
pub(crate) fn next_retained_retry_delay_ms(retained_owner: u64) -> u32 {
    next_retained_retry_delay_ms_with(retained_owner, crate::ga10x_gsp::now_ns(), &[])
}

#[allow(clippy::too_many_arguments)]
fn detach_gpu_devices_with<T, F, U>(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    mut g: Option<&mut Ga10xGpu>,
    gpu: u32,
    cooldown_ns: u64,
    mut now_fn: T,
    mut rm_free_device: F,
    mut on_unconfirmed: U,
) -> bool
where
    T: FnMut() -> u64,
    F: FnMut(Option<&mut Ga10xGpu>, u32, u32, u32) -> Result<u32, i32>,
    U: FnMut(u32),
{
    let mut all_tracked = true;
    let mut skip_rpc = gpu_in_retry_backoff(gpu, now_fn());
    loop {
        let hi = mirror_hi();
        let next = table()[..hi]
            .iter()
            .find(|m| m.used && m.gpu == gpu && m.class == 0x80)
            .copied();
        let Some(m) = next else { break };
        let ok = if skip_rpc {
            false
        } else {
            let r = rm_free_device(g.as_deref_mut(), m.client, m.parent, m.object);
            if r == Ok(0) {
                clear_gpu_retry_backoff(gpu);
                true
            } else {
                if is_gsp_rpc_timeout(r) {
                    skip_rpc = true;
                    note_gpu_retry_backoff(gpu, now_fn(), cooldown_ns);
                }
                false
            }
        };
        if !ok {
            on_unconfirmed(m.client);
            if !mark_client_unconfirmed_on_gpu(gpu, m.client) {
                all_tracked = false;
            }
        }
        drop_subtree_with(
            gpu_nice,
            g.as_deref_mut(),
            ok,
            ok,
            gpu,
            m.client,
            m.object,
            |g, obj, class| free_obj_fw(g, m.client, obj, class),
        );
    }
    all_tracked
}

/// Tears down every GSP-RM `0x0080` device mirror on `gpu` BEFORE `Node::gpu_release_full_except`
/// unmaps GPU page tables and IOMMU-unmaps / frees client sysmem allocations when the last
/// `/dev/nvidia<minor>` file descriptor closes (including abrupt process exit while
/// `NV_ESC_REGISTER_FD` still holds a reference to `/dev/nvidiactl`).
///
/// Matches stock `ogkm-620.73.04` (`kernel_channel.c:1303` / `device.c:280`): GSP-RM must
/// preempt and destroy all channels under a device while VA PTEs and sysmem DMA pages are still
/// mapped. Any client whose GSP-RM device free is not confirmed (`!= Ok(0)`) is marked
/// `unconfirmed` on its `CLASS_ROOT` mirror so `Node` skips releasing its local DMA pages
/// without any fixed-capacity overflow. Returns `false` only if a failed device had no
/// `CLASS_ROOT` mirror (caller fails closed).
#[inline(never)]
pub(crate) fn detach_gpu_pre(node: &mut Node, gpu: u32) -> bool {
    let Some(g) = ga10x::get(gpu) else {
        return true;
    };
    let gpu_nice = &mut node.gpu_nice;
    let server = &mut node.server;
    detach_gpu_devices_with(
        gpu_nice,
        Some(&mut *g),
        gpu,
        RETRY_COOLDOWN_NS,
        crate::ga10x_gsp::now_ns,
        |g, client, parent, object| {
            let Some(g) = g else {
                return Err(crate::ga10x_gsp::ENODEV);
            };
            let r = g.rm_free(client, parent, object);
            trace(
                b"free detached device (client, object, status)\0",
                client,
                object,
                err(r),
                0,
            );
            if r == Ok(0) {
                disp_instmem_unbind_device(g, client, object);
                purge_and_unbind_modeset(Some(g), client, object);
            }
            r
        },
        |client| {
            let _ = server.mark_client_teardown_only(client);
        },
    )
}

// ---- RM events (GA10x and GV100) ----

/// Evaluates active `0x00da` semaphore surface waiters under `nv_rs_rmapi_lock`, queuing any
/// satisfied kernel callbacks (`NVOS10_EVENT_KERNEL_CALLBACK_EX`) onto the GPU's deferred ring
/// and posting any satisfied userspace OS-event FDs. Returns `(fired_any, still_waiting)`.
#[inline(never)]
fn poll_semsurf_waiters_and_queue(
    node: &mut Node,
    engine: &mut dyn Engine,
    gpu_filter: Option<u32>,
    remaining: &mut usize,
) -> (bool, bool) {
    let mut fired_any = false;
    let mut mm_pending = false;
    for _pass in 0..8 {
        let (mm_sig, pend) = pump_all_mem_mappers(node, engine, gpu_filter, remaining);
        mm_pending = pend;
        let mut pass_fired = false;
        loop {
            let mut min_free = 8usize;
            ga10x::each_active(|g| {
                if gpu_filter.is_none_or(|id| id == g.gpu_id) {
                    min_free = min_free.min(g.ev.kcb_free_slots());
                }
            });
            if min_free == 0 {
                break;
            }
            let mut batch = [nv_rs_core::rmapi::gpu::FiredSemWaiter::default(); 8];
            let cap = min_free.min(batch.len());
            let n = {
                let server = &node.server;
                node.classes.poll_semsurf_waiters_matching(
                    gpu_filter,
                    &mut crate::rmapi_node::memory_os::KernelOs,
                    &mut batch[..cap],
                    |client| !is_teardown_only_with_server(server, client),
                )
            };
            if n == 0 {
                break;
            }
            fired_any = true;
            pass_fired = true;
            for f in &batch[..n] {
                if f.callback_fn != 0 {
                    if let Some(g) = ga10x::get(f.gpu) {
                        let _ = g.ev.queue_kernel_cb(crate::ga10x_events::PendingKernelCb {
                            client: f.client,
                            class: nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK_EX,
                            h_event: f.handle,
                            data: 0,
                            status: 0,
                            callback_fn: f.callback_fn,
                            callback_arg: f.callback_arg,
                            ev_data: [0, 0],
                            ev_data_words: 0,
                        });
                    }
                } else if f.os_file != 0 {
                    unsafe { nv_rs_rmapi_file_post(f.os_file) };
                }
            }
            if n < cap {
                break;
            }
        }
        if !mm_sig && !pass_fired {
            break;
        }
    }
    if mm_pending {
        mm_pending = rearm_mem_mapper_thresholds(node);
    }
    let has_waiters = {
        let server = &node.server;
        node.classes
            .has_semsurf_waiters_matching(|client| !is_teardown_only_with_server(server, client))
    };
    (fired_any, has_waiters || mm_pending)
}

#[inline(never)]
fn rearm_mem_mapper_thresholds(node: &mut Node) -> bool {
    let mut pending = false;
    for i in 0..MAX_MEM_MAPPERS {
        let mm = mem_mappers()[i];
        if !mm.used
            || (mm.queue.q_head == 0 && !mm.notification_pending)
            || mem_mapper_teardown_paused(node, &mm)
        {
            continue;
        }
        if mm.queue.q_head == 0 {
            pending = true;
            continue;
        }
        let Some(&op) = mm.queue.peek(mm_pool()) else {
            continue;
        };
        if op.op_type == 3 {
            if let Err(st) = verify_mem_mapper_op(node, mm, &op) {
                fail_mem_mapper(i, st);
                pending |= publish_mem_mapper_failure(node, i);
                continue;
            }
            if let Some((rec, slots)) = mem_mapper_semsurf(node, mm.client, mm.h_semsurf) {
                let sem_idx = u64::from(op.h_virt);
                if sem_idx < slots {
                    let st = node.classes.lower_semsurf_threshold(
                        &rec,
                        sem_idx,
                        op.virt_off,
                        &mut crate::rmapi_node::memory_os::KernelOs,
                    );
                    if st != nv_rs_core::rmapi::status::OK && st.0 != ST_BUSY_RETRY {
                        fail_mem_mapper(i, st.0);
                        pending |= publish_mem_mapper_failure(node, i);
                        continue;
                    }
                }
            }
        }
        pending = true;
    }
    pending
}

/// The deferred retry of RM events (rmapi_node.c's work item, under the RM API node's lock): what the IRQ threads
/// could not post because the node stayed busy is posted now. Snapshots any pending modeset IRQ work into
/// `modeset_out[..modeset_cap]` for dispatch after `nv_rs_rmapi_lock` is released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_events_retry(
    node: *mut core::ffi::c_void,
    modeset_out: *mut crate::ga10x_events::PendingModeset,
    modeset_cap: u32,
) -> u32 {
    let out_slice = if !modeset_out.is_null() && modeset_cap != 0 {
        unsafe { core::slice::from_raw_parts_mut(modeset_out, modeset_cap as usize) }
    } else {
        &mut []
    };
    let mut remaining = MAX_MM_OPS_PER_DRAIN;
    let still_waiting = if !node.is_null() {
        let node = unsafe { &mut *(node as *mut Node) };
        node.classes
            .channels
            .retry_xid_notifications(&mut crate::rmapi_node::memory_os::KernelOs);
        let (_, waiting) = unsafe {
            crate::rmapi_node::with_live_engines_locked(|engine| {
                poll_semsurf_waiters_and_queue(node, engine, None, &mut remaining)
            })
        };
        waiting
    } else {
        false
    };
    let count = crate::ga10x_events::retry(
        |gpu, mask| {
            unsafe { gpu_events(node, gpu, mask, &mut remaining) };
        },
        out_slice,
    ) as u32;
    if still_waiting {
        unsafe extern "C" {
            fn nv_rs_rmapi_engine_events_later();
        }
        unsafe { nv_rs_rmapi_engine_events_later() };
    }
    count
}

/// Dispatches any deferred `0x78`/`0x7e` kernel callbacks queued while holding `nv_rs_rmapi_lock`
/// (e.g. immediately satisfied `NV_SEMAPHORE_SURFACE` waiters).
///
/// # Safety
/// Caller MUST NOT hold `nv_rs_rmapi_lock`, `nv_rs_rm_api_lock`, or `nvidia-modeset.ko` locks.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_dispatch_pending_kcbs() {
    ga10x::each_active(|g| {
        if g.ev.has_pending_kcb() {
            g.ev.dispatch_kernel_cbs();
        }
    });
}

/// Dispatches snapshotted modeset VBLANK/hotplug work outside `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_events_dispatch_modeset(
    modeset: *const crate::ga10x_events::PendingModeset,
    count: u32,
) {
    if modeset.is_null() || count == 0 {
        return;
    }
    let slice = unsafe { core::slice::from_raw_parts(modeset, count as usize) };
    for &pm in slice {
        crate::ga10x_events::dispatch_one_modeset(pm);
    }
}

/// The interrupts of nvdriver's GPU `gpu` whose slots are in `mask` happened:
/// - Non-stall engine slots (GR0, CE0..9): every OS-event file registered for one of them on a subdevice of `gpu` is
///   posted (`engineNonStallIntrNotify` -> `nv_post_event`: dataless, the file's poll reports it).
/// - GSP stall slot (`SLOT_GSP`): drains GSP-RM's async MSGQ (`EVENT_POST_EVENT` `0x1003`), queuing hotplug masks
///   for post-lock modeset dispatch and waking matching RM OS-event FDs.
/// Returns the number of non-stall events registered on the GPU for any slot. Runs under the RM API node's lock
/// (`rmapi_node.c` `nv_rs_rmapi_engine_events`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_events(
    node: *mut core::ffi::c_void,
    gpu: u32,
    mask: u32,
) -> u32 {
    let mut remaining = MAX_MM_OPS_PER_DRAIN;
    unsafe { gpu_events(node, gpu, mask, &mut remaining) }
}

unsafe fn gpu_events(
    node: *mut core::ffi::c_void,
    gpu: u32,
    mask: u32,
    remaining: &mut usize,
) -> u32 {
    unsafe {
        if node.is_null() {
            return 0;
        }
        let node = &mut *(node as *mut Node);
        let (_, still_waiting) = crate::rmapi_node::with_live_engines_locked(|engine| {
            poll_semsurf_waiters_and_queue(node, engine, Some(gpu), remaining)
        });
        if still_waiting {
            unsafe extern "C" {
                fn nv_rs_rmapi_engine_events_later();
            }
            nv_rs_rmapi_engine_events_later();
        }
        let events = &node.classes.events;
        let mut kcb_ring_full = false;
        if let Some(g) = ga10x::get(gpu) {
            if mask & (1 << crate::ga10x_events::SLOT_GSP) != 0 {
                let _ = g.drain_gsp_msgq();
            }
            kcb_ring_full = !flush_deferred_kcbs(g, gpu);
            while !kcb_ring_full {
                let Some(pe) = g.take_gsp_posted_event() else {
                    break;
                };
                let idx = pe.notify_index & 0xffff;
                // NV2080_NOTIFIERS_HOTPLUG (0x70) or explicit plug/unplug display masks.
                if idx == 0x70 || pe.plug_mask != 0 || pe.unplug_mask != 0 {
                    g.ev.queue_hotplug(pe.plug_mask, pe.unplug_mask);
                }
                let _ = (pe.data, pe.info16, pe.notify_list);
                for e in events.events.iter().flatten() {
                    let exact = pe.event != 0 && e.client == pe.client && e.handle == pe.event;
                    let by_idx =
                        pe.event == 0 && e.client == pe.client && (e.notify_index & 0xffff) == idx;
                    if exact || by_idx {
                        if e.callback_fn != 0 {
                            let ev_words = if pe.plug_mask != 0 || pe.unplug_mask != 0 {
                                2
                            } else {
                                0
                            };
                            let cb = crate::ga10x_events::PendingKernelCb {
                                client: e.client,
                                class: e.class,
                                h_event: e.handle,
                                data: pe.data,
                                status: pe.status,
                                callback_fn: e.callback_fn,
                                callback_arg: e.callback_arg,
                                ev_data: [pe.plug_mask, pe.unplug_mask],
                                ev_data_words: ev_words,
                            };
                            if !queue_or_defer_kcb(g, gpu, cb, &mut kcb_ring_full) {
                                crate::ga10x_gsp::error(
                                    g.pci,
                                    b"kcb: deferred table full (gpu, client, event, status)\0",
                                    u64::from(gpu),
                                    u64::from(e.client),
                                    u64::from(e.handle),
                                    u64::from(pe.status),
                                );
                            }
                        } else if let Some(os) =
                            events.os.iter().flatten().find(|o| o.serial == e.record)
                        {
                            nv_rs_rmapi_file_post(os.file);
                        }
                    }
                }
            }
            if mask & (1 << crate::ga10x_events::SLOT_DISP) != 0 {
                let awaken_win = g.ev.take_awaken_win();
                let awaken_core = g.ev.take_awaken_core();
                let win_sem = g.ev.take_win_sem();
                let mut rg_sem = [0u32; 4];
                let mut any_rg_sem = false;
                for head in 0..4 {
                    rg_sem[head] = g.ev.take_rg_sem(head);
                    if rg_sem[head] != 0 {
                        any_rg_sem = true;
                    }
                }
                if awaken_win != 0 || awaken_core != 0 || win_sem != 0 || any_rg_sem {
                    let mut requeue_disp = false;
                    for e in events.events.iter().flatten() {
                        let nidx = e.notify_index & 0xffff;
                        if e.gpu_id != gpu || nidx > 2 {
                            continue;
                        }
                        let Some(m_src) = find(e.client, e.source) else {
                            continue;
                        };
                        if m_src.gpu != gpu {
                            continue;
                        }
                        let src_inst = node
                            .classes
                            .find(e.client, e.source)
                            .map_or(0, |en| en.instance);
                        let is_win = matches!(
                            m_src.class,
                            0xc37e | 0xc57e | 0xc67e | 0xc97e | 0xca7e | 0xcb7e
                        );
                        let is_core = matches!(
                            m_src.class,
                            0xc37d | 0xc57d | 0xc67d | 0xc77d | 0xc97d | 0xca7d | 0xcb7d
                        );
                        let is_disp_obj = matches!(
                            m_src.class,
                            0xc370 | 0xc570 | 0xc670 | 0xc770 | 0xc970 | 0xca70 | 0xcb70
                        );
                        let win_hit =
                            is_win && src_inst < 32 && (awaken_win & (1 << src_inst)) != 0;
                        let core_hit = is_core && awaken_core != 0;
                        let awaken_hit = nidx == 0 && (win_hit || core_hit);
                        if awaken_hit {
                            if e.callback_fn != 0 {
                                let cb = crate::ga10x_events::PendingKernelCb {
                                    client: e.client,
                                    class: e.class,
                                    h_event: e.handle,
                                    data: 0,
                                    status: 0,
                                    callback_fn: e.callback_fn,
                                    callback_arg: e.callback_arg,
                                    ev_data: [0, 0],
                                    ev_data_words: 0,
                                };
                                if !queue_or_defer_kcb(g, gpu, cb, &mut kcb_ring_full) {
                                    if win_hit {
                                        g.ev.requeue_awaken_win(1 << src_inst);
                                    }
                                    if core_hit {
                                        g.ev.requeue_awaken_core(awaken_core);
                                    }
                                    requeue_disp = true;
                                }
                            } else if let Some(os) =
                                events.os.iter().flatten().find(|o| o.serial == e.record)
                            {
                                nv_rs_rmapi_file_post(os.file);
                            }
                        }
                        if is_disp_obj && win_sem != 0 && nidx == 2 {
                            if e.callback_fn != 0 {
                                let cb = crate::ga10x_events::PendingKernelCb {
                                    client: e.client,
                                    class: e.class,
                                    h_event: e.handle,
                                    data: 0,
                                    status: 0,
                                    callback_fn: e.callback_fn,
                                    callback_arg: e.callback_arg,
                                    ev_data: [win_sem, 0],
                                    ev_data_words: 1,
                                };
                                if !queue_or_defer_kcb(g, gpu, cb, &mut kcb_ring_full) {
                                    g.ev.requeue_win_sem(win_sem);
                                    requeue_disp = true;
                                }
                            } else if let Some(os) =
                                events.os.iter().flatten().find(|o| o.serial == e.record)
                            {
                                nv_rs_rmapi_file_post(os.file);
                            }
                        }
                        if is_disp_obj && any_rg_sem && nidx == 1 {
                            for (head, &sem_bits) in rg_sem.iter().enumerate() {
                                if sem_bits == 0 {
                                    continue;
                                }
                                for sem_idx in 0..6u32 {
                                    if (sem_bits & (1 << sem_idx)) == 0 {
                                        continue;
                                    }
                                    if e.callback_fn != 0 {
                                        let cb = crate::ga10x_events::PendingKernelCb {
                                            client: e.client,
                                            class: e.class,
                                            h_event: e.handle,
                                            data: 0,
                                            status: 0,
                                            callback_fn: e.callback_fn,
                                            callback_arg: e.callback_arg,
                                            ev_data: [head as u32, sem_idx],
                                            ev_data_words: 2,
                                        };
                                        if !queue_or_defer_kcb(g, gpu, cb, &mut kcb_ring_full) {
                                            g.ev.requeue_rg_sem(head, 1 << sem_idx);
                                            requeue_disp = true;
                                        }
                                    } else if let Some(os) =
                                        events.os.iter().flatten().find(|o| o.serial == e.record)
                                    {
                                        nv_rs_rmapi_file_post(os.file);
                                    }
                                }
                            }
                        }
                    }
                    if requeue_disp {
                        g.ev.requeue_pending(1 << crate::ga10x_events::SLOT_DISP);
                    }
                }
            }
        }
        let mut registered = 0u32;
        for e in events.events.iter().flatten() {
            if e.gpu_id != gpu {
                continue;
            }
            let Some(slot_mask) = active_nonstall_slot_mask(e) else {
                continue;
            };
            registered += 1;
            let fired_bits = mask & slot_mask;
            if fired_bits == 0 {
                continue;
            }
            if e.callback_fn != 0 {
                if let Some(g) = ga10x::get(gpu) {
                    let cb = crate::ga10x_events::PendingKernelCb {
                        client: e.client,
                        class: e.class,
                        h_event: e.handle,
                        data: 0,
                        status: 0,
                        callback_fn: e.callback_fn,
                        callback_arg: e.callback_arg,
                        ev_data: [0, 0],
                        ev_data_words: 0,
                    };
                    if !queue_or_defer_kcb(g, gpu, cb, &mut kcb_ring_full) {
                        g.ev.requeue_pending(fired_bits);
                    }
                }
            } else if let Some(os) = events.os.iter().flatten().find(|o| o.serial == e.record) {
                nv_rs_rmapi_file_post(os.file);
            }
        }
        if kcb_ring_full {
            unsafe extern "C" {
                fn nv_rs_rmapi_engine_events_later();
            }
            nv_rs_rmapi_engine_events_later();
        }
        registered
    }
}

// ---- for nvdriver's UVM node (/dev/nvidia-rs-uvm) on a GA10x GPU ----

/// UVM stops a channel (`stop_channel_context`, before it unmaps the channel's buffers): a GA10x channel lives in
/// GSP-RM, so the stop and the eviction of its GR context go there. `None`: not a GA10x channel.
#[inline(never)]
pub(crate) fn ga10x_stop_channel(
    client: u32,
    handle: u32,
    immediate: bool,
) -> Option<nv_rs_core::uvm::channel_stop::ChannelStop> {
    let m = find(client, handle)?;
    if !is_gsp_channel_class(m.class) {
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    let sub = subdevice_of(client, m.gpu).unwrap_or(0);
    Some(objs::stop_channel(g, client, sub, handle, immediate))
}

/// True when `gpu` is a Turing–Blackwell GPU run by GSP-RM.
pub(crate) fn ga10x_gpu(gpu: u32) -> bool {
    ga10x::is_ga10x(gpu) || crate::gsp_bringup::has_active_session(gpu)
}

/// True when `root` is a live kernel-managed VA-space PD3 root owned by GA10x GPU `gpu`.
pub(crate) fn ga10x_has_vas_root(gpu: u32, root: u64) -> bool {
    if root == 0 {
        return false;
    }
    ga10x::get(gpu).is_some_and(|g| objs::has_vas_root(g, root))
}

/// True when the specific GA10x address space `(gpu, root, space_id)` may still have active
/// page-table entries or unretired TLB state. Returns `false` once the owning VA space has been
/// confirmed torn down and flushed/invalidated by `vas_release` (even if `root` was later
/// recycled for another client under a new `space_id`).
pub(crate) fn ga10x_space_active(gpu: u32, root: u64, space_id: u64) -> bool {
    let Some(g) = ga10x::get(gpu) else {
        return crate::gsp_bringup::has_active_session(gpu);
    };
    if root == 0 {
        return objs::has_any_device_default_vas(g);
    }
    objs::has_vas_root_for_space(g, root, space_id)
        || objs::is_vas_space_unretired(g, root, space_id)
}

pub(crate) fn ga10x_space_retired(gpu: u32, root: u64, space_id: u64) -> bool {
    ga10x::get(gpu).is_some_and(|g| objs::has_retired_vas(g, root, space_id))
}

/// Retires `[va, va + size)` from a GA10x kernel-managed PD3 `root` bound to `space_id` and
/// flushes FB + TLB (optionally restoring `SPARSE_PTE` when `restore_sparse` is true).
/// Returns `None` if `gpu` is not an active GA10x GPU owning `(root, space_id)` (never touching
/// a recycled root owned by a different client's `space_id`). If `(root, space_id)` was
/// quarantined after a failed `vas_release` invalidation, retries FB flush + TLB invalidation.
pub(crate) fn ga10x_unmap_root(
    gpu: u32,
    root: u64,
    space_id: u64,
    va: u64,
    size: u64,
    restore_sparse: bool,
) -> Option<nv_rs_abi::NvStatus> {
    if root == 0 || size == 0 {
        return None;
    }
    let g = ga10x::get(gpu)?;
    if objs::has_vas_root_for_space(g, root, space_id) {
        if !restore_sparse {
            // Final teardown/invalidation (including sparse reservation retirement when
            // `pre_free_virtual_sparse` was bypassed): clear any sparse PD1/PD0 directory entries
            // as well as 2 MiB / 64 KiB / 4 KiB leaf PTEs covering `[va, va + size)`.
            if g.mem.unsparsify_range(root, va, size).is_err() {
                let _ = g.mem.fb_flush();
                let _ = g.mem.tlb_invalidate(root);
                return Some(nv_rs_core::rmapi::status::NO_MEMORY);
            }
        } else {
            let total_pages = size.div_ceil(0x1000);
            const MAX_UNMAP_CHUNK: u64 = 0x10_0000;
            let mut done = 0u64;
            while done < total_pages {
                let chunk = (total_pages - done).min(MAX_UNMAP_CHUNK);
                let cur_va = va + (done << 12);
                if g.mem.unmap4k_range_opt(root, cur_va, chunk, true).is_err() {
                    let _ = g.mem.fb_flush();
                    let _ = g.mem.tlb_invalidate(root);
                    return Some(nv_rs_core::rmapi::status::NO_MEMORY);
                }
                done += chunk;
            }
        }
        if g.mem.fb_flush().is_err() || g.mem.tlb_invalidate(root).is_err() {
            return Some(nv_rs_core::rmapi::status::TIMEOUT);
        }
        return Some(nv_rs_core::rmapi::status::OK);
    }
    if let Some(retired) = objs::retry_unretired_vas(g, root, space_id) {
        return Some(if retired {
            nv_rs_core::rmapi::status::OK
        } else {
            nv_rs_core::rmapi::status::TIMEOUT
        });
    }
    None
}

/// Handles `LiveEnginePool::unmap_default_vram_checked` for a GA10x GPU when `space_pdb == 0`.
/// Every live GA10x default-VAS mapping binds its `(root, space_id)` in `post_map_memory_dma`
/// and routes through `ga10x_unmap_root`; this confirms `OK` when no device default VA spaces
/// exist (or after retiring any quarantined VAS) and fails closed otherwise.
pub(crate) fn ga10x_unmap_default_root(
    gpu: u32,
    _va: u64,
    size: u64,
    _restore_sparse: bool,
) -> Option<nv_rs_abi::NvStatus> {
    if size == 0 {
        return Some(nv_rs_core::rmapi::status::OK);
    }
    let Some(g) = ga10x::get(gpu) else {
        if !crate::gsp_bringup::has_active_session(gpu) {
            return Some(nv_rs_core::rmapi::status::OK);
        }
        return None;
    };
    if !objs::has_any_device_default_vas(g) {
        return Some(nv_rs_core::rmapi::status::OK);
    }
    if let Some(retired) = objs::retry_unretired_vas(g, 0, 0) {
        if retired && !objs::has_any_device_default_vas(g) {
            return Some(nv_rs_core::rmapi::status::OK);
        }
        if !retired {
            return Some(nv_rs_core::rmapi::status::TIMEOUT);
        }
    }
    None
}

/// A leaf PTE for a GA10x GPU: the Volta kinds UVM uses mapped to Ampere's (GENERIC_16BX2 0xfe -> GENERIC_MEMORY 0x06,
/// SMSKED_MESSAGE 0xca -> 0x0f; NVIDIA's Ampere `dev_mmu.h`), and from Hopper on in MMU format version 3.
pub(crate) fn ga10x_kind(gpu: u32, pte: u64) -> u64 {
    if pte & 1 == 0 || !ga10x_gpu(gpu) {
        return pte;
    }
    let kind = match (pte >> 56) & 0xff {
        0xfe => 0x06,
        0xca => 0x0f,
        k => k,
    };
    let pte = (pte & !(0xffu64 << 56)) | (kind << 56);
    if mmu_v3(gpu) {
        nv_rs_core::uvm::mmu_v3::from_v2_pte(pte)
    } else {
        pte
    }
}

/// Whether `gpu` is run by GSP-RM and its page tables are MMU format version 3 (Hopper and later).
pub(crate) fn mmu_v3(gpu: u32) -> bool {
    ga10x::get(gpu).is_some_and(|g| g.mem.v3)
}

/// Where the doorbell page is in `gpu`'s BAR1. `None`: only in BAR0 (before Hopper).
pub(crate) fn bar1_doorbell(gpu: u32) -> Option<u64> {
    ga10x::get(gpu)
        .map(|g| g.mem.bar1_doorbell)
        .filter(|d| *d != 0)
}

/// Zeroes newly allocated video memory of a GA10x GPU. `None`: not one.
pub(crate) fn zero_video(gpu: u32, phys: u64, bytes: u64) -> Option<bool> {
    ga10x::get(gpu).map(|g| g.mem.zero(phys, bytes).is_ok())
}

/// TLB invalidate of a GA10x GPU (all PDBs). `None`: not one; `Some(false)`: the invalidate timed out.
pub(crate) fn ga10x_flush(gpu: u32) -> Option<bool> {
    let g = ga10x::get(gpu)?;
    let ok = g.mem.tlb_invalidate(0).is_ok();
    if !ok {
        crate::ga10x_gsp::error(g.pci, b"TLB invalidate timed out\0", 0, 0, 0, 0);
    }
    Some(ok)
}

/// Flushes MMU TLBs on every active GSP-RM GPU (for broadcast `gpu_id == 0` flushes on
/// pure GSP-RM or mixed Pre-GSP + GSP-RM hosts, #127). Returns whether there was such a GPU
/// and whether every invalidate completed.
pub(crate) fn ga10x_flush_all() -> (bool, bool) {
    let mut issued = false;
    let mut completed = true;
    ga10x::each_active(|g| {
        issued = true;
        if g.mem.tlb_invalidate(0).is_err() {
            completed = false;
            crate::ga10x_gsp::error(g.pci, b"TLB invalidate timed out\0", 0, 0, 0, 0);
        }
    });
    (issued, completed)
}

pub(crate) fn ga10x_page_directory_target(client: u32, vas: u32) -> Option<(u32, u32)> {
    let m = find(client, vas)?;
    if m.class != 0x90f1 {
        return None;
    }
    let parent = find(client, m.parent)?;
    let device = if parent.class == 0x2080 { parent.parent } else { parent.object };
    Some((m.gpu, device))
}

/// The UVM page directory of an externally owned VA space of a GA10x GPU: SET_PAGE_DIRECTORY (root, its
/// entries, aperture) or UNSET_PAGE_DIRECTORY in GSP-RM, on the device above the space. `None`: not one.
#[inline(never)]
pub(crate) fn ga10x_page_directory(
    client: u32,
    vas: u32,
    root: Option<u64>,
    sysmem: bool,
) -> Option<Result<u32, (i32, bool)>> {
    let (gpu, device) = ga10x_page_directory_target(client, vas)?;
    let g = ga10x::get(gpu)?;
    let r = match root {
        Some(r) => objs::set_page_directory(g, client, device, vas, r, sysmem),
        None => objs::unset_page_directory(g, client, device, vas),
    };
    trace(
        b"page directory (VA space, set, root, status)\0",
        vas,
        u32::from(root.is_some()),
        (root.unwrap_or(0) >> 12) as u32,
        err(r.map_err(|(errno, _)| errno)),
    );
    Some(r)
}

/// UVM_REGISTER_CHANNEL on a GA10x channel, out of line (keeps nvdriver's generic frame small): fills `out` with
/// the channel's runlist, group and context buffers; false when the channel is not a GA10x one.
#[inline(never)]
pub(crate) fn ga10x_retain_into(
    client: u32,
    object: u32,
    out: &mut nv_rs_core::uvm::va_space::ChannelInfo,
) -> bool {
    let Some(m) = find(client, object) else {
        return false;
    };
    if !is_gsp_channel_class(m.class) {
        return false;
    }
    let Some(g) = ga10x::get(m.gpu) else {
        return false;
    };
    let (mut ids, mut pa, mut size) = ([0u32; 12], [0u64; 12], [0u64; 12]);
    let Some((runlist, tsg, n)) =
        objs::channel_info(g, client, object, &mut ids, &mut pa, &mut size)
    else {
        return false;
    };
    out.token = (u64::from(client) << 32) | u64::from(object);
    out.runlist_id = runlist;
    out.tsg = Some(tsg);
    let n = n.min(out.resources.len());
    for i in 0..n {
        out.resources[i] = nv_rs_core::uvm::va_space::ChannelResource {
            id: ids[i],
            descriptor: pa[i],
            alignment: 4096,
            size: size[i],
            page_size: 4096,
        };
    }
    out.resource_count = n;
    trace(
        b"UVM retain channel (channel, runlist, group, buffers)\0",
        object,
        runlist,
        tsg,
        n as u32,
    );
    true
}

/// The binding of a GA10x channel's context buffers at the VAs UVM chose: PROMOTE_CTX with VAs in GSP-RM. `None`:
/// not a GA10x channel.
#[inline(never)]
pub(crate) fn ga10x_bind(client: u32, handle: u32, resources: &[(u32, u64)]) -> Option<u32> {
    let m = find(client, handle)?;
    if !is_gsp_channel_class(m.class) {
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    if resources.is_empty() {
        // a channel without a GR context (copy engines): nothing to bind (NVIDIA's UVM sends no PROMOTE_CTX either)
        return Some(0);
    }
    let sub = subdevice_of(client, m.gpu)?;
    let (mut ids, mut vas) = ([0u32; 16], [0u64; 16]);
    let n = resources.len().min(16);
    for i in 0..n {
        ids[i] = resources[i].0;
        vas[i] = resources[i].1;
    }
    let st = status(objs::bind_channel(
        g,
        client,
        sub,
        handle,
        &ids[..n],
        &vas[..n],
    ));
    trace(
        b"UVM bind channel (channel, buffers, main VA, status)\0",
        handle,
        n as u32,
        (vas[0] >> 12) as u32,
        st,
    );
    Some(st)
}

/// P2P between GPUs one of which is a GA10x: the bus address of `owner`'s video memory at `vram_off` (`len` bytes)
/// through its BAR1 identity window (the GA10x one maps all of VRAM; a V100's nvdriver window as far as
/// `bar1_identity_bytes` says). The mapping GPU's PTEs then point there with the system-memory aperture: a PCIe write
/// to the peer's BAR (no mailbox, nothing asked of GSP-RM). `None`: not such a pair, or outside the window.
#[inline(never)]
pub(crate) fn ga10x_peer_bar1(local: u32, owner: u32, vram_off: u64, len: u64) -> Option<u64> {
    if !ga10x_gpu(local) && !ga10x_gpu(owner) {
        return None;
    }
    let end = vram_off.checked_add(len)?;
    if let Some(g) = ga10x::get(owner) {
        if end > g.mem.bar1_mapped {
            return None;
        }
        return Some(g.mem.bar1_phys + vram_off);
    }
    if end > crate::rmapi_node::bar1_identity_bytes(owner) {
        return None;
    }
    unsafe { crate::rmapi_node::bar1_p2p_bus_base(owner) }.map(|b| b + vram_off)
}

// ---- for nvidia_rs_modeset.ko (display scanout / pushbuffer memory & CtxDMA) ----

#[derive(Clone, Copy)]
struct ModesetMemRec {
    used: bool,
    client: u32,
    h_device: u32,
    h_mem: u32,
    is_vidmem: bool,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
}

impl ModesetMemRec {
    const EMPTY: Self = Self {
        used: false,
        client: 0,
        h_device: 0,
        h_mem: 0,
        is_vidmem: false,
        phys_addr: 0,
        size: 0,
        pte_kind: 0,
    };
}

#[derive(Clone, Copy)]
struct ModesetCtxRec {
    used: bool,
    client: u32,
    h_device: u32,
    h_ctxdma: u32,
    h_mem: u32,
    flags: u32,
    offset: u64,
    limit: u64,
}

impl ModesetCtxRec {
    const EMPTY: Self = Self {
        used: false,
        client: 0,
        h_device: 0,
        h_ctxdma: 0,
        h_mem: 0,
        flags: 0,
        offset: 0,
        limit: 0,
    };
}

static mut MODESET_MEMS: [ModesetMemRec; 128] = [ModesetMemRec::EMPTY; 128];
static mut MODESET_CTXS: [ModesetCtxRec; 128] = [ModesetCtxRec::EMPTY; 128];

fn has_mirror_slots(need: usize) -> bool {
    let mut free = 0usize;
    for e in table().iter() {
        if !e.used {
            free += 1;
            if free >= need {
                return true;
            }
        }
    }
    false
}

fn has_mirror_capacity() -> bool {
    has_mirror_slots(1)
}

fn has_modeset_mem_capacity(client: u32, h_mem: u32) -> bool {
    unsafe {
        let tbl = &*core::ptr::addr_of!(MODESET_MEMS);
        tbl.iter()
            .any(|m| !m.used || (m.client == client && m.h_mem == h_mem))
    }
}

fn has_modeset_ctx_capacity(client: u32, h_ctxdma: u32) -> bool {
    unsafe {
        let tbl = &*core::ptr::addr_of!(MODESET_CTXS);
        tbl.iter()
            .any(|c| !c.used || (c.client == client && c.h_ctxdma == h_ctxdma))
    }
}

fn record_modeset_mem(
    client: u32,
    h_device: u32,
    h_mem: u32,
    is_vidmem: bool,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
) -> bool {
    unsafe {
        let tbl = &mut *core::ptr::addr_of_mut!(MODESET_MEMS);
        let idx = tbl
            .iter()
            .position(|m| m.used && m.client == client && m.h_mem == h_mem)
            .or_else(|| tbl.iter().position(|m| !m.used));
        if let Some(i) = idx {
            tbl[i] = ModesetMemRec {
                used: true,
                client,
                h_device,
                h_mem,
                is_vidmem,
                phys_addr,
                size,
                pte_kind,
            };
            true
        } else {
            false
        }
    }
}

fn record_modeset_ctx(
    client: u32,
    h_device: u32,
    h_ctxdma: u32,
    h_mem: u32,
    flags: u32,
    offset: u64,
    limit: u64,
) -> bool {
    unsafe {
        let tbl = &mut *core::ptr::addr_of_mut!(MODESET_CTXS);
        let idx = tbl
            .iter()
            .position(|c| c.used && c.client == client && c.h_ctxdma == h_ctxdma)
            .or_else(|| tbl.iter().position(|c| !c.used));
        if let Some(i) = idx {
            tbl[i] = ModesetCtxRec {
                used: true,
                client,
                h_device,
                h_ctxdma,
                h_mem,
                flags,
                offset,
                limit,
            };
            true
        } else {
            false
        }
    }
}

fn lookup_modeset_ctxdma(
    client: u32,
    h_ctxdma: u32,
) -> Option<Result<(bool, u64, u64, u32, u32), u32>> {
    unsafe {
        let ctxs = &*core::ptr::addr_of!(MODESET_CTXS);
        let mems = &*core::ptr::addr_of!(MODESET_MEMS);
        let c = ctxs
            .iter()
            .find(|c| c.used && c.client == client && c.h_ctxdma == h_ctxdma)?;
        let m = mems
            .iter()
            .find(|m| m.used && m.client == client && m.h_mem == c.h_mem)?;
        if m.size == 0 || c.offset >= m.size {
            return Some(Err(ST_INVALID_ARGUMENT));
        }
        let remaining = m.size - c.offset;
        let max_lim = remaining - 1;
        if c.limit > max_lim {
            return Some(Err(ST_INVALID_ARGUMENT));
        }
        let Some(phys) = m.phys_addr.checked_add(c.offset) else {
            return Some(Err(ST_INVALID_ARGUMENT));
        };
        let lim = if c.limit != 0 { c.limit } else { max_lim };
        Some(Ok((m.is_vidmem, phys, lim, m.pte_kind, c.flags)))
    }
}

fn remove_host_only_modeset_ctx(client: u32, object: u32) -> bool {
    let mut removed = false;
    unsafe {
        for c in (*core::ptr::addr_of_mut!(MODESET_CTXS)).iter_mut() {
            if c.used && c.client == client && c.h_ctxdma == object {
                c.used = false;
                removed = true;
            }
        }
    }
    removed
}

/// Purges modeset bookkeeping for `object` (a ContextDma, backing memory, or owning device
/// handle) and unbinds every cleared ContextDma from display instance memory.
fn purge_and_unbind_modeset(g: Option<&mut Ga10xGpu>, client: u32, object: u32) {
    let mut g = g;
    unsafe {
        let mems = &mut *core::ptr::addr_of_mut!(MODESET_MEMS);
        let ctxs = &mut *core::ptr::addr_of_mut!(MODESET_CTXS);
        // Clear any memory entries matching `object` directly or owned by device `object`.
        for m in mems.iter_mut() {
            if m.used && m.client == client && (m.h_mem == object || m.h_device == object) {
                let freed_mem = m.h_mem;
                m.used = false;
                for c in ctxs.iter_mut() {
                    if c.used && c.client == client && c.h_mem == freed_mem {
                        let h_ctx = c.h_ctxdma;
                        c.used = false;
                        if let Some(gpu) = g.as_deref_mut() {
                            disp_instmem_unbind_all(gpu, client, h_ctx);
                        }
                    }
                }
            }
        }
        // Clear any ContextDma entries matching `object` directly or owned by device `object`.
        for c in ctxs.iter_mut() {
            if c.used && c.client == client && (c.h_ctxdma == object || c.h_device == object) {
                let h_ctx = c.h_ctxdma;
                c.used = false;
                if let Some(gpu) = g.as_deref_mut() {
                    disp_instmem_unbind_all(gpu, client, h_ctx);
                }
            }
        }
    }
}

fn find_root_by_client(client: u32) -> Option<Mirror> {
    unsafe {
        (*core::ptr::addr_of!(MIRRORS))
            .iter()
            .copied()
            .find(|m| m.used && m.client == client && m.object == client)
    }
}

fn purge_modeset_client(client: u32) {
    unsafe {
        for m in (*core::ptr::addr_of_mut!(MODESET_MEMS)).iter_mut() {
            if m.used && m.client == client {
                m.used = false;
            }
        }
        for c in (*core::ptr::addr_of_mut!(MODESET_CTXS)).iter_mut() {
            if c.used && c.client == client {
                c.used = false;
            }
        }
    }
}

/// Registers a kernel-side VRAM or DMA-coherent display buffer handle with GSP-RM on `gpu_id`.
///
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`
/// order). Returns `0` (`NV_OK`) on success, or `0x56` (`NV_ERR_NOT_SUPPORTED`) when `gpu_id`
/// does not have an active GSP-RM session.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn modeset_gsp_register_mem(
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
    let Some(g) = ga10x::get(gpu_id) else {
        return ST_NOT_SUPPORTED;
    };
    if h_client == 0 || h_device == 0 || h_memory == 0 || size == 0 {
        return ST_INVALID_ARGUMENT;
    }
    if !ensure_client(g, h_client, KERNEL_MODESET_OWNER) {
        return ST_INVALID_STATE;
    }
    // Map standard RM memory classes (`0x0040` / `0x003e`) to GSP-RM's `NV01_MEMORY_LIST_FBMEM`
    // (`0x0082`, LOCATION_VIDMEM 0x200) / `NV01_MEMORY_LIST_SYSTEM` (`0x0081`, LOCATION_PCI 0x0)
    // matching 580.178.04 `memRegisterWithGsp_IMPL` + `RmDeprecatedConvertOs32ToOs02Flags`.
    let (rm_class, location, loc_flags) = match h_class {
        0 | 0x0040 | 0x0082 => (0x0082u32, 0u32, 0x4000_0200u32), // VIDMEM
        0x003e | 0x0081 => (0x0081u32, 1u32, 0x4000_1000u32),     // PCI / SYSMEM (cached)
        other => (other, 0u32, 0x4000_0200u32),
    };
    if find(h_client, h_memory).is_some() {
        if !record_modeset_mem(
            h_client,
            h_device,
            h_memory,
            rm_class == 0x0082,
            phys_addr,
            size,
            pte_kind,
        ) {
            return nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
        }
        return 0;
    }
    if !has_modeset_mem_capacity(h_client, h_memory) || !has_mirror_capacity() {
        return nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
    }
    let hdr = nv_rs_core::gpu::gsp_rpc::AllocMemoryHeader {
        client: h_client,
        device: h_device,
        memory: h_memory,
        class: rm_class,
        flags: flags | loc_flags,
        pte_adjust: (phys_addr & 0xfff) as u32,
        format: pte_kind,
        length: size,
        page_count: 1,
    };
    let mut r = g.rm_alloc_memory_contiguous(&hdr, phys_addr);
    if r != Ok(0) {
        let p = scratch(128);
        wr(p, 0x00, h_client);
        wr(p, 0x04, 0);
        // FLAG_FIXED (0x10) | FLAG_MAP_NOT_REQUIRED (0x8000), clearing FLAG_VIRTUAL (0x8_0000).
        wr(p, 0x08, (flags & !0x0008_0000) | 0x0000_8010);
        // PHYSICALITY_CONTIGUOUS (2 << 27) | LOCATION (location << 25) | PAGE_SIZE_BIG/64K (2 << 23).
        wr(p, 0x18, (2u32 << 27) | (location << 25) | (2u32 << 23));
        wr(p, 0x20, pte_kind);
        let _ = fw::wr64(p, 0x40, size);
        let _ = fw::wr64(p, 0x48, 0x1_0000);
        let _ = fw::wr64(p, 0x50, phys_addr);
        let _ = fw::wr64(p, 0x58, size.saturating_sub(1));
        r = g.rm_alloc(h_client, h_device, h_memory, rm_class, p);
    }
    trace(
        b"modeset gsp register_mem (client, mem, class, status)\0",
        h_client,
        h_memory,
        rm_class,
        err(r),
    );
    if r != Ok(0) {
        return status(r);
    }
    if !record_modeset_mem(
        h_client,
        h_device,
        h_memory,
        rm_class == 0x0082,
        phys_addr,
        size,
        pte_kind,
    ) {
        let _ = g.rm_free(h_client, h_device, h_memory);
        return nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
    }
    record(
        g,
        Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu: gpu_id,
            owner: KERNEL_MODESET_OWNER,
            client: h_client,
            parent: h_device,
            object: h_memory,
            class: rm_class,
            engine_id: 0,
            descendant_alloc_key: 0,
            cuda_limit_refcnt: 0,
            cuda_limit_desynced: false,
            free_confirmed: false,
            retry_after_ns: 0,
            next: 0,
        },
    )
    .err()
    .unwrap_or(0)
}

/// Allocates an `NV01_CONTEXT_DMA` (`0x0002`) object on GSP-RM matching 580.178.04
/// `RmDeprecatedAllocContextDma` (`GSP_RM_ALLOC` with 32-byte `NV_CONTEXT_DMA_ALLOCATION_PARAMS`).
///
/// Caller holds `nv_rs_rmapi_lock`. Returns `0` (`NV_OK`) on success or `0x56`
/// (`NV_ERR_NOT_SUPPORTED`) when `gpu_id` does not have an active GSP-RM session.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn modeset_gsp_alloc_ctxdma(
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
    let Some(g) = ga10x::get(gpu_id) else {
        return ST_NOT_SUPPORTED;
    };
    if h_client == 0 || h_device == 0 || h_ctxdma == 0 || h_memory == 0 {
        return ST_INVALID_ARGUMENT;
    }
    if !ensure_client(g, h_client, KERNEL_MODESET_OWNER) {
        return ST_INVALID_STATE;
    }
    // `NV01_CONTEXT_DMA` (`0x0002`) is 100% host-side in 580.x open-RM (`ctxdmaConstruct_IMPL`);
    // never forward `0x0002` to 580 GSP-RM (which rejects it on Ada/Blackwell/Ampere firmware).
    // Recording host-side regardless of `g.disp_instmem_pa` ensures `set_disp_channel_pushbuf`
    // (`0x2080_0a58`) always resolves `hObjectBuffer` on Blackwell CA (`0xca7d`/`0xca7e`) even
    // when display instance memory hash binding is unused.
    let _ = (g, h_subdevice);
    if !has_modeset_ctx_capacity(h_client, h_ctxdma) {
        return nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
    }
    let mut has_mem = unsafe {
        (*core::ptr::addr_of!(MODESET_MEMS))
            .iter()
            .any(|m| m.used && m.client == h_client && m.h_mem == h_memory)
    };
    if !has_mem {
        let mut info = crate::modeset_ffi::NvRsModesetVramAlloc::default();
        if unsafe { crate::rmapi_node::query_modeset_rm_mem(h_client, h_memory, &mut info) } == 0
            && info.size != 0
        {
            if !record_modeset_mem(
                h_client,
                h_device,
                h_memory,
                true,
                info.vram_offset,
                info.size,
                u32::from(info.pte_kind),
            ) {
                return nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
            }
            has_mem = true;
        }
    }
    if !has_mem {
        return nv_rs_core::rmapi::status::INVALID_OBJECT_HANDLE.0;
    }
    if !record_modeset_ctx(h_client, h_device, h_ctxdma, h_memory, flags, offset, limit) {
        return nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0;
    }
    0
}

/// Binds an allocated `NV01_CONTEXT_DMA` (`h_ctxdma`) to display channel `h_channel` on GSP-RM
/// matching 580.178.04 `RmDeprecatedBindContextDma` (`GSP_RM_CONTROL`
/// `NV0002_CTRL_CMD_BIND_CONTEXTDMA` = `0x0002_0102`, 4-byte `hChannel` payload).
///
/// Caller holds `nv_rs_rmapi_lock`. Returns `0` (`NV_OK`) on success or `0x56`
/// (`NV_ERR_NOT_SUPPORTED`) when `gpu_id` does not have an active GSP-RM session.
#[inline(never)]
pub(crate) fn modeset_gsp_bind_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> u32 {
    let Some(g) = ga10x::get(gpu_id) else {
        return ST_NOT_SUPPORTED;
    };
    if h_client == 0 || h_channel == 0 || h_ctxdma == 0 {
        return ST_INVALID_ARGUMENT;
    }
    if g.disp_instmem_pa != 0 {
        if let Some(res) = lookup_modeset_ctxdma(h_client, h_ctxdma) {
            let (is_vidmem, phys_addr, limit, pte_kind, ctxdma_flags) = match res {
                Ok(v) => v,
                Err(st) => return st,
            };
            if let Some(m) = find(h_client, h_channel) {
                let inst = unsafe { crate::rmapi_node::lookup_class_instance(h_client, h_channel) };
                use nv_rs_core::gpu::display::display_channels::{
                    nvdisp_v0300_channel_num, DispChannelClass,
                };
                if let Ok(dc) = DispChannelClass::from_rm_class(m.class) {
                    if let Ok(chn_num) = nvdisp_v0300_channel_num(dc, inst, 0xff, 0xffff_ffff) {
                        if (phys_addr & 0xfff) != 0 {
                            return 0x37;
                        }
                        let kind_mode = (ctxdma_flags >> 16) & 3;
                        if kind_mode == 3 {
                            return ST_INVALID_STATE;
                        }
                        let read_only = (ctxdma_flags & 3) == 1;
                        let target = if is_vidmem { 0x1u32 } else { 0x3u32 };
                        let block_linear = match kind_mode {
                            1 => true,
                            2 => false,
                            _ => is_vidmem && pte_kind != 0,
                        };
                        let device = owning_device_for_disp_bind(h_client, h_channel, h_ctxdma);
                        return disp_instmem_bind_raw(
                            g,
                            h_client,
                            device,
                            h_ctxdma,
                            h_channel,
                            chn_num,
                            phys_addr,
                            limit,
                            target,
                            block_linear,
                            read_only,
                        );
                    }
                }
            }
        }
    }
    // Fallback for non-instmem channels.
    let p = scratch(4);
    wr(p, 0x00, h_channel);
    let r = g.rm_control(h_client, h_ctxdma, 0x0002_0102, p);
    trace(
        b"modeset gsp bind_ctxdma (client, ctxdma, chan, status)\0",
        h_client,
        h_ctxdma,
        h_channel,
        err(r),
    );
    status(r)
}

/// `gpuCreateRusdMemory_IMPL` for a GA10x GPU just booted: the RM API node's buffer for the GPU (made at the first
/// boot, kept across GSP-RM restarts), handed to GSP-RM (`gpuRusdInitPhysical_KERNEL`, 0x2080_0afe with the page's
/// DMA address, `memdescGetPhysAddr(AT_GPU)`), then the initial poll request. Failures are logged and leave the GPU
/// without RUSD data, as the stock init path ignores them. Under GSP-RM 580 the buffer is a shadow one
/// (`rusd::SHADOW_PAGES`): GSP-RM gets the address `rusd::SHADOW_GSP_OFFSET` bytes in and writes the 580 layout
/// there (`_gpushareddataInitGsp` and `_gpushareddataInitPollingFrequency` of 580.178.04, the same two controls).
#[inline(never)]
pub(crate) fn rusd_link(
    node: &mut Node,
    os: &mut dyn nv_rs_core::rmapi::memory::OsMemory,
    g: &mut Ga10xGpu,
) {
    if g.rusd_linked {
        return;
    }
    let gpu = g.gpu_id;
    let shadow = !g.gmc();
    let b = match node.rusd_buffer(os, gpu, g.mem.info.is_tesla, shadow) {
        Ok(b) => b,
        Err(st) => {
            trace(b"RUSD buffer not made (status)\0", st.0, 0, 0, 0);
            return;
        }
    };
    let mut dma = 0u64;
    if unsafe { nv_rs_rmapi_os_page_dma(gpu, b.pages, 0, &mut dma) } != 0 || dma == 0 {
        trace(b"RUSD buffer has no DMA address\0", 0, 0, 0, 0);
        return;
    }
    // a byte offset, not page 1: on a 64 KiB-page kernel page 1 is not where `rusd::refresh_shadow` reads
    if shadow {
        dma = rusd::shadow_gsp_dma(dma);
    }
    let mut p = rusd::init_params(true, dma);
    let (c, s) = (g.mem.info.client, g.mem.info.subdevice);
    let r = g.rm_control(c, s, rusd::cmd_init_user_shared_data(), &mut p);
    g.rusd_linked = r == Ok(0);
    crate::ga10x_gsp::note(
        g.pci,
        b"RUSD buffer linked (DMA address, status, default poll interval ms, 620 shadow)\0",
        dma,
        u64::from(err(r)),
        u64::from(b.default_interval_ms),
        u64::from(shadow),
    );
    // a GSP-RM without the buffer gets no poll requests (nothing would be written for them); the buffer stays
    // reserved and the next boot links it again (rusd_linked stays false)
    if !g.rusd_linked {
        return;
    }
    // through `g`, which this path already holds: a lookup (`rusd_send`) would make a second `&mut` to it. GSP-RM
    // 580 is told the interval once, in this first request (`_gpushareddataInitPollingFrequency`)
    let mut first = true;
    let _ = node.classes.rusd.link(gpu, |_, req| {
        let with_interval = core::mem::take(&mut first) || !shadow;
        rusd_send_on(g, req, with_interval)
    });
    rusd_refresh_gpu(node, gpu);
}

/// The SET_DATA_POLL RPC of `rmapi::rusd` (`_gpushareddataSendDataPollRpc`) on GSP-RM's internal subdevice.
fn rusd_send(gpu: u32, req: rusd::PollRequest) -> nv_rs_abi::NvStatus {
    let Some(g) = ga10x::get(gpu) else {
        return nv_rs_abi::NvStatus(ST_INVALID_STATE);
    };
    let with_interval = g.gmc();
    rusd_send_on(g, req, with_interval)
}

/// [`rusd_send`] on a GPU the caller already holds. Without `with_interval` the request carries `pollFrequencyMs`
/// 0, as 580.178.04's `_gpushareddataSendDataPollRpc` sends every request after the first.
fn rusd_send_on(
    g: &mut Ga10xGpu,
    req: rusd::PollRequest,
    with_interval: bool,
) -> nv_rs_abi::NvStatus {
    // a GSP-RM without the buffer (INIT refused, or not linked again yet) gets no poll requests: refused, so the
    // table's confirmed state stays as it was and the next `rusd_link` sends the objects' aggregate
    if !g.rusd_linked {
        return nv_rs_abi::NvStatus(ST_INVALID_STATE);
    }
    let sent = rusd::PollRequest {
        mask: req.mask,
        interval_ms: if with_interval { req.interval_ms } else { 0 },
    };
    let mut p = rusd::set_data_poll_params(sent);
    let (c, s) = (g.mem.info.client, g.mem.info.subdevice);
    let r = g.rm_control(c, s, rusd::cmd_set_data_poll(), &mut p);
    trace(
        b"RUSD SET_DATA_POLL (mask lo, mask hi, interval ms, status)\0",
        sent.mask as u32,
        (sent.mask >> 32) as u32,
        sent.interval_ms,
        err(r),
    );
    match r {
        Ok(st) => nv_rs_abi::NvStatus(st),
        // the transport failed: GSP-RM may have applied the request without our seeing its answer
        Err(_) => rusd::UNCONFIRMED,
    }
}

/// The poll update of `0xde` objects freed since the last call (their destructors' `_handlePollMaskHelper`).
pub(crate) fn rusd_reconcile(node: &mut Node) {
    if node.classes.rusd.needs_reconcile() {
        node.classes.rusd.reconcile(rusd_send);
    }
}

/// `0xde0001` / `0xde0002` on a `0xde` object that maps a GPU's buffer, with the size and rights checks of every
/// control (`validate`); `None` for any other object (nvdriver's server answers).
fn rusd_control(
    node: &mut Node,
    owner: u64,
    client: u32,
    object: u32,
    cmd: u32,
    params: &mut [u8],
) -> Option<u32> {
    let gpu = node.classes.rusd.object_gpu(client, object)?;
    if find_root(gpu, client).is_none_or(|r| r.owner != owner) {
        return None;
    }
    if let Err(st) = validate(cmd, params.len(), owner == KERNEL_MODESET_OWNER, false) {
        return Some(st);
    }
    let st = if cmd == rusd::CMD_REQUEST_DATA_POLL {
        node.classes
            .rusd
            .request_data_poll(client, object, rd64(params, 0), rusd_send)
    } else {
        node.classes
            .rusd
            .request_poll_interval(client, object, rd(params, 0), rusd_send)
    };
    trace(
        b"RUSD control (object, command, argument, status)\0",
        object,
        cmd,
        rd(params, 0),
        st.0,
    );
    rusd_refresh_gpu(node, gpu);
    Some(st.0)
}

/// The shadow buffer of `gpu`, if any, brought up to date with what GSP-RM 580 wrote (`rusd::refresh_shadow`).
fn rusd_refresh_gpu(node: &mut Node, gpu: u32) {
    let Some(b) = node.classes.rusd.buffer(gpu).filter(|b| b.shadow) else {
        return;
    };
    let base = unsafe { nv_rs_rmapi_os_kernel_address(b.pages) } as usize;
    if base == 0 {
        return;
    }
    let mut io = ShadowPages(base);
    let n = rusd::refresh_shadow(&mut io);
    if n != 0 {
        // what the power and thermal readers see: the shadow's avgPowerUsage, instPowerUsage, powerPolicyStatus and
        // temperatures[GPU] timestamps after the copy
        let ts = |offset| rusd::ShadowIo::load(&io, offset) as u32;
        trace(
            b"RUSD shadow refresh (gpu, blocks copied, gpu temp ts lo, power policy ts lo)\0",
            gpu,
            n,
            ts(2312),
            ts(2520),
        );
        trace(
            b"RUSD shadow refresh (gpu, avg power ts lo, inst power ts lo)\0",
            gpu,
            ts(2472),
            ts(2496),
            0,
        );
    }
}

/// The shortest poll interval (ms) of the shadows some `0xde` object maps; 0 for none.
fn rusd_shadow_interval(node: &Node) -> u32 {
    node.classes
        .rusd
        .mapped_shadows()
        .map(|b| b.interval_ms.max(1))
        .min()
        .unwrap_or(0)
}

/// [`rusd_refresh_gpu`] for every shadow some `0xde` object maps; returns when to call it again (ms), 0 when no
/// shadow is mapped. The caller holds the RM API node's lock.
pub(crate) fn rusd_refresh(node: &mut Node) -> u32 {
    let mut i = 0;
    loop {
        let Some(b) = node.classes.rusd.mapped_shadows().nth(i) else {
            break;
        };
        rusd_refresh_gpu(node, b.gpu);
        i += 1;
    }
    rusd_shadow_interval(node)
}

/// A shadow buffer's kernel mapping (`rusd::SHADOW_PAGES` pages of one coherent DMA range, `alloc_shared_data`).
struct ShadowPages(usize);

const SHADOW_BYTES: usize = rusd::SHADOW_PAGES as usize * 0x1000;

impl rusd::ShadowIo for ShadowPages {
    fn load(&self, offset: usize) -> u64 {
        if offset > SHADOW_BYTES - 8 || offset % 8 != 0 {
            return 0;
        }
        // SAFETY: an aligned word of the buffer's kernel mapping, which lives while the buffer is in the table (the
        // caller holds the RM API node's lock); GSP-RM writes the source concurrently, hence volatile
        unsafe { core::ptr::read_volatile((self.0 + offset) as *const u64) }
    }
    fn store(&mut self, offset: usize, value: u64) {
        if offset > SHADOW_BYTES - 8 || offset % 8 != 0 {
            return;
        }
        // SAFETY: as for `load`; userspace reads the shadow concurrently, hence volatile
        unsafe { core::ptr::write_volatile((self.0 + offset) as *mut u64, value) }
    }
}

/// Turns a `rm_control_with_copyback` result into an RM status only when a `status == 0`
/// reply actually copied back the full parameter buffer; a short copyback returns
/// `ST_INVALID_STATE` so callers never decode stale/zeroed request bytes.
fn require_copyback(r: Result<(u32, bool), i32>) -> Result<u32, i32> {
    match r {
        Ok((0, true)) => Ok(0),
        Ok((0, false)) => Ok(ST_INVALID_STATE),
        Ok((st, _)) => Ok(st),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
pub(crate) fn lock_mirror_test() -> std::sync::MutexGuard<'static, ()> {
    static MIRROR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    MIRROR_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ga10x_gsp::{ENODEV, ETIMEDOUT};
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};

    #[test]
    fn mapper_rejects_reused_operands_and_notifies_without_another_submit() {
        let _guard = lock_mirror();
        use nv_rs_core::rmapi::{
            server::{Alloc, Caller, NoObjects},
            status,
        };

        let client = 1;
        let mut node = Node::new();
        let caller = Caller {
            owner: 1,
            pid: 0,
            admin: false,
            gpu_access: 0,
            pinned: false,
        };
        let mut alloc = Alloc {
            root: client,
            parent: 0,
            new: client,
            class: 0x41,
            flags: 0,
        };
        assert_eq!(
            node.server
                .alloc(&caller, &mut alloc, false, &mut [], &mut NoObjects),
            status::OK
        );

        let idx = 0;
        for (op_type, operand) in [(1, 2), (1, 3), (2, 2), (3, 4), (4, 4)] {
            let (mut h_virt, mut h_phys, mut h_semsurf) = (2, 3, 4);
            for (handle, class) in [
                (&mut h_virt, 0x70),
                (&mut h_phys, 0x3e),
                (&mut h_semsurf, 0xda),
            ] {
                node.server
                    .alloc_internal_resource(client, client, handle, class)
                    .unwrap();
            }
            let mm = MemMapper {
                client,
                h_semsurf,
                semsurf_instance: node.server.resource_instance_id(client, h_semsurf).unwrap(),
                queue: MemMapperQueue::with_max_size(2),
                notification: MemMapperNotification {
                    handle: 5,
                    instance: 9,
                    offset: 8,
                },
                ..EMPTY_MEM_MAPPER
            };
            mem_mappers()[idx] = mm;
            let mut op = MemMapperNode {
                op_type,
                h_virt: if op_type <= 2 { h_virt } else { 0 },
                h_phys,
                ..MemMapperNode::EMPTY
            };
            let memory_object = |handle| nv_rs_core::rmapi::memory::Object {
                client,
                handle,
                gpu: 0,
                size: 0x1000,
                backing: Backing::Virtual {
                    space: 0,
                    range: None,
                    pte_kind: 0,
                    page_size: 0x1000,
                    sparse: false,
                },
                p2p: 0,
                duped: false,
            };
            if op_type <= 2 {
                node.classes.memory.insert(memory_object(h_virt)).unwrap();
                node.classes.memory.insert(memory_object(h_phys)).unwrap();
                node.classes.stamp_mem_mapper_op(client, h_semsurf, &mut op);
            }
            assert!(mm_push(idx, op));
            assert!(mm_push(
                idx,
                MemMapperNode {
                    op_type: 4,
                    ..MemMapperNode::EMPTY
                }
            ));

            let mut remaining = MAX_MM_OPS_PER_DRAIN;
            assert!(drain_mem_mapper(idx, &mut remaining, |op| {
                verify_mem_mapper_op(&node, mm, op)?;
                Err(ST_BUSY_RETRY)
            }));
            assert!(!mem_mappers()[idx].notification_pending);
            assert!(node.server.free_object(client, operand, &mut NoObjects));
            let mut reused = operand;
            let class = [0x70, 0x3e, 0xda][(operand - 2) as usize];
            node.server
                .alloc_internal_resource(client, client, &mut reused, class)
                .unwrap();
            assert_eq!(reused, operand);
            let expected = if op_type <= 2 {
                node.classes.memory.remove(client, operand).unwrap();
                node.classes.memory.insert(memory_object(operand)).unwrap();
                status::OBJECT_NOT_FOUND
            } else {
                status::INVALID_OBJECT_HANDLE
            };
            let mut replayed = 0;
            assert!(!drain_mem_mapper(idx, &mut remaining, |op| {
                replayed += 1;
                assert_eq!(op.op_type, op_type);
                verify_mem_mapper_op(&node, mm, op)?;
                panic!("replayed an operation after its operand was replaced");
            }));
            assert_eq!(replayed, 1);

            let mm = &mut mem_mappers()[idx];
            let mut notifier = [0u8; 16];
            mm.publish_failure(|_, _| ST_BUSY_RETRY);
            assert!(mm.notification_pending);
            mm.publish_failure(|notification, status| {
                assert_eq!((notification.handle, notification.instance), (5, 9));
                let offset = notification.offset as usize;
                notifier[offset..offset + 4].copy_from_slice(&status.to_le_bytes());
                0
            });
            mm.publish_failure(|_, _| panic!("published the same failure twice"));
            assert_eq!(&notifier[8..12], &expected.0.to_le_bytes());
            assert_eq!(mm.queue.failed_status, expected.0);
            assert_eq!(mm.queue.q_len, 0);
            if op_type <= 2 {
                node.classes.memory.remove(client, h_virt).unwrap();
                node.classes.memory.remove(client, h_phys).unwrap();
            }
            for handle in [h_virt, h_phys, h_semsurf] {
                assert!(node.server.free_object(client, handle, &mut NoObjects));
            }
            mm_clear_queue(idx);
            mem_mappers()[idx] = EMPTY_MEM_MAPPER;
        }
        mem_mappers()[idx].queue = MemMapperQueue::with_max_size(MAX_MM_OPS_PER_DRAIN as u32 + 1);
        for n in 0..=MAX_MM_OPS_PER_DRAIN {
            assert!(mm_push(
                idx,
                MemMapperNode {
                    op_type: 4,
                    virt_off: n as u64,
                    ..MemMapperNode::EMPTY
                }
            ));
        }
        let mut remaining = MAX_MM_OPS_PER_DRAIN;
        let mut executed = 0;
        assert!(drain_mem_mapper(idx, &mut remaining, |op| {
            assert_eq!(op.virt_off, executed);
            executed += 1;
            Ok(true)
        }));
        assert_eq!(executed, MAX_MM_OPS_PER_DRAIN as u64);
        assert_eq!(remaining, 0);
        assert_eq!(mem_mappers()[idx].queue.q_len, 1);

        remaining = MAX_MM_OPS_PER_DRAIN;
        assert!(!drain_mem_mapper(idx, &mut remaining, |op| {
            assert_eq!(op.virt_off, executed);
            Ok(true)
        }));
        assert_eq!(remaining, MAX_MM_OPS_PER_DRAIN - 1);
        assert_eq!(*mm_pending_count(), 0);
        mem_mappers()[idx] = EMPTY_MEM_MAPPER;
    }

    #[test]
    fn require_copyback_rejects_short_zero_status_reply() {
        assert_eq!(require_copyback(Ok((0, true))), Ok(0));
        assert_eq!(require_copyback(Ok((0, false))), Ok(ST_INVALID_STATE));
        assert_eq!(
            require_copyback(Ok((ST_INVALID_ARGUMENT, false))),
            Ok(ST_INVALID_ARGUMENT)
        );
        assert_eq!(
            require_copyback(Ok((ST_NOT_SUPPORTED, true))),
            Ok(ST_NOT_SUPPORTED)
        );
        assert_eq!(require_copyback(Err(ETIMEDOUT)), Err(ETIMEDOUT));
    }

    #[test]
    fn dispatch_scheduling_enodev_respects_publication() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        use nv_rs_core::rmapi::channel::{CMD_SET_TIMESLICE, ENGINE_GR0, NoEngine};
        use nv_rs_core::rmapi::gpu::CMD_GR_SET_CTXSW_PREEMPTION_MODE;

        let gpu       = 1;
        let client    = 2;
        let tsg       = 3;
        let subdevice = 4;
        let channel   = 5;
        let owner     = 1;

        let mut preempt_params = [0; 32];
        wr(&mut preempt_params, 0, 3);
        wr(&mut preempt_params, 4, channel);
        for (cmd, object, class, params) in [
            (CMD_SET_TIMESLICE, tsg, 0xa06c, &8000u64.to_le_bytes()[..]),
            (CMD_GR_SET_CTXSW_PREEMPTION_MODE, subdevice, 0x2080, &preempt_params[..]),
        ] {
            for published in [false, true] {
                let mut node = Node::new();
                let policy   = node.gpu_nice
                    .register_tsg(6, 7, 1000, b"worker", false, 0, gpu, client, tsg, subdevice, ENGINE_GR0)
                    .unwrap();
                node.gpu_nice.attach_gr_object(client, tsg, channel, false).unwrap();
                node.gpu_nice.mark_tsg_channels_preempt_synced(
                    client, tsg, policy.gfx_preempt_mode, policy.compute_preempt_mode,
                );
                node.gpu_nice.confirm_tsg_applied(client, tsg, policy);
                assert!(node.gpu_nice.pop_next_sync().is_none());

                let mut top = [0; 32];
                wr(&mut top, 0, client);
                wr(&mut top, 4, object);
                wr(&mut top, 8, cmd);
                wr(&mut top, 24, params.len() as u32);
                wr(&mut top, 28, ST_BUSY_RETRY);
                let mut params = params.to_vec();
                let result     = crate::ga10x_gsp::with_test_enodev_transport(published, |gsp| {
                    ga10x::with_test_control_gpu(gpu, gsp, || {
                        assert!(add(Mirror { gpu, owner, client, object: client, ..EMPTY }));
                        assert!(add(Mirror { gpu, owner, client, parent: client, object, class, ..EMPTY }));
                        let result = pre(&mut node, &mut NoEngine, owner, true, 0x2a, &mut top, &mut params, &mut []);
                        drop_client(gpu, client);
                        result
                    })
                });

                let state = node.gpu_nice.channel_preempt_state(client, channel).unwrap();
                let sync  = node.gpu_nice.pop_next_sync();
                if !published {
                    assert_eq!(result, None, "{cmd:#x}");
                    assert_eq!(rd(&top, 28), ST_BUSY_RETRY, "{cmd:#x}");
                    assert!(sync.is_none());
                    assert!(!state.gfx_unknown && !state.compute_unknown && !state.preempt_needs_sync);
                    continue;
                }

                assert_eq!(result, Some(0), "{cmd:#x}");
                assert_eq!(rd(&top, 28), ST_INVALID_STATE, "{cmd:#x}");
                let sync = sync.unwrap();
                assert_eq!((sync.client, sync.handle), (client, tsg));
                if cmd == CMD_SET_TIMESLICE {
                    assert!(sync.sched_now);
                    assert_eq!(sync.prev_applied_policy, None);
                } else {
                    assert!(state.gfx_unknown && state.compute_unknown && state.preempt_needs_sync);
                    assert!(sync.channel_preempt_now);
                }
            }
        }
    }

    #[test]
    fn direct_scheduling_status_maps_staged_replies() {
        assert_eq!(direct_sched_status(Err((ENODEV, true))), Some(ST_INVALID_STATE));
        assert_eq!(direct_sched_status(Err((ENODEV, false))), None);
        assert_eq!(direct_sched_status(Ok(ST_NOT_SUPPORTED)), None);
        assert_eq!(direct_sched_status(Ok(ST_TIMEOUT)), Some(ST_TIMEOUT));
        assert_eq!(direct_sched_status(Ok(0)), Some(0));
    }

    #[test]
    fn staged_error_distinguishes_stopped_transport_from_post_publish_enodev() {
        // Pre-publication ENODEV (transport already stopped) -> confirmed rejection.
        assert!(!is_ga10x_ambiguous_staged(Err((ENODEV, false))));
        assert_eq!(
            classify_ga10x_interleave_result(Err((ENODEV, false))),
            (SchedSyncOutcome::UnchangedFailed, false)
        );
        assert_eq!(
            classify_ga10x_preempt_result(Err((ENODEV, false))),
            (PreemptSyncOutcome::Rejected, false)
        );

        // Post-publication ENODEV (e.g. drop_message stopped transport in wait()) -> potentially applied.
        assert!(is_ga10x_ambiguous_staged(Err((ENODEV, true))));
        assert_eq!(
            classify_ga10x_interleave_result(Err((ENODEV, true))),
            (SchedSyncOutcome::PartialUnknown, false)
        );
        assert_eq!(
            classify_ga10x_preempt_result(Err((ENODEV, true))),
            (PreemptSyncOutcome::AmbiguousTimeout, true)
        );

        // Timeout (0x65 or post-publish ETIMEDOUT) -> ambiguous + timed_out = true.
        assert!(is_ga10x_ambiguous_staged(Ok(0x65)));
        assert_eq!(
            classify_ga10x_interleave_result(Err((ETIMEDOUT, true))),
            (SchedSyncOutcome::PartialUnknown, true)
        );
    }

    #[test]
    fn interleave_staged_error_status_preserves_620_timeouts() {
        for reply in [Ok(ST_TIMEOUT), Err((ETIMEDOUT, true)), Err((ETIMEDOUT, false))] {
            assert_eq!(interleave_staged_error_status(true, reply), ST_NOT_SUPPORTED);
            assert_eq!(interleave_staged_error_status(false, reply), ST_TIMEOUT);
        }
        assert_eq!(
            interleave_staged_error_status(true, Err((ENODEV, true))),
            ST_NOT_SUPPORTED
        );
        assert_eq!(
            interleave_staged_error_status(false, Err((ENODEV, true))),
            ST_INVALID_STATE
        );
        assert_eq!(
            interleave_staged_error_status(false, Ok(ST_INVALID_ARGUMENT)),
            ST_INVALID_ARGUMENT
        );
    }

    fn lock_mirror() -> std::sync::MutexGuard<'static, ()> {
        super::lock_mirror_test()
    }

    fn clear_all_mirrors_for_test() {
        let hi = mirror_hi();
        for i in 0..hi {
            if table()[i].used {
                clear_mirror_slot(i);
            }
        }
        for slot in retry_backoff().iter_mut() {
            *slot = EMPTY_RETRY_BACKOFF;
        }
        for slot in pending_retained_probes().iter_mut() {
            *slot = EMPTY_RETAINED_PROBE;
        }
        let kcb_buf = unsafe { &mut *core::ptr::addr_of_mut!(DEFERRED_KCBS) };
        for slot in kcb_buf.iter_mut() {
            slot.used = false;
        }
    }


    #[test]
    fn route_caches_key_isolate_and_purge_per_gpu() {
        let _guard = lock_mirror();
        let _qguard = crate::gsp_bringup::test_quarantine_lock();
        purge_route_caches_gpu(0xb00);
        purge_route_caches_gpu(0xc00);

        // Descendant engine cache: keyed by (gpu, class, parent_engine, alloc_key), ignores 0x9072.
        let k_empty = descendant_alloc_key(0xc7b5, &[]);
        let mut v1 = [0u8; 8];
        wr(&mut v1, 0, 1);
        wr(&mut v1, 4, 11);
        let k_ce2 = descendant_alloc_key(0xc7b5, &v1);
        assert_ne!(k_empty, k_ce2);
        assert_eq!(descendant_alloc_key(0xc9c0, &v1), 0);

        descendant_engine_cache_put(0xb00, 0xc7b5, 1, k_empty, 11);
        descendant_engine_cache_put(0xb00, 0xc7b5, 1, k_ce2, 12);
        descendant_engine_cache_put(0xb00, 0x9072, 1, 0, 99);
        assert_eq!(descendant_engine_cache_get(0xb00, 0xc7b5, 1, k_empty), 11);
        assert_eq!(descendant_engine_cache_get(0xb00, 0xc7b5, 1, k_ce2), 12);
        assert_eq!(descendant_engine_cache_get(0xc00, 0xc7b5, 1, k_empty), 0);
        assert_eq!(descendant_engine_cache_get(0xb00, 0x9072, 1, 0), 0);

        // Skyline cache (688 B): per-GPU and exact length match.
        let mut sky = [0u8; 688];
        wr(&mut sky, 0, 4);
        wr(&mut sky, 684, 0xdead_beef);
        skyline_cache_put(0xb00, &sky);
        let mut sky_out = [0u8; 688];
        assert!(skyline_cache_get(0xb00, &mut sky_out));
        assert_eq!(rd(&sky_out, 0), 4);
        assert_eq!(rd(&sky_out, 684), 0xdead_beef);
        let mut sky_wrong_len = [0u8; 400];
        assert!(!skyline_cache_get(0xb00, &mut sky_wrong_len));
        assert!(!skyline_cache_get(0xc00, &mut sky_out));

        purge_route_caches_gpu(0xb00);
        assert_eq!(descendant_engine_cache_get(0xb00, 0xc7b5, 1, k_empty), 0);
        assert!(!skyline_cache_get(0xb00, &mut sky_out));
    }

    #[test]
    fn host_watchdog_controls_match_expected_commands() {
        for cmd in [
            0x2080_2205,
            0x2080_2209,
            0x2080_220a,
            0x2080_220b,
            0x2080_220c,
            0x2080_2210,
        ] {
            assert!(is_host_watchdog_control(cmd), "{cmd:#x}");
        }
        for cmd in [0x2080_2204, 0x2080_2206, 0x2080_2208, 0x2080_220d, 0x2080_0130] {
            assert!(!is_host_watchdog_control(cmd), "{cmd:#x}");
        }
    }

    #[test]
    fn cuda_limit_reconcile_distinguishes_rejected_vs_ambiguous() {
        let _guard = lock_mirror();
        let _qguard = crate::gsp_bringup::test_quarantine_lock();
        let gpu = 0xd00;
        let owner = 0x7777;
        let client = 0xc1d0_0001;
        let dev = 0xd1d0_0001;
        drop_client(gpu, client);
        assert!(add(Mirror {
            gpu,
            owner,
            client,
            object: client,
            class: CLASS_ROOT,
            ..EMPTY
        }));
        assert!(add(Mirror {
            gpu,
            owner,
            client,
            parent: client,
            object: dev,
            class: 0x80,
            cuda_limit_refcnt: 2,
            ..EMPTY
        }));
        let slot = find_slot(client, dev).expect("device mirror present");

        // Definite rejection (copyback=false, status != 0x65) rolls back refcnt without desyncing.
        reconcile_cuda_limit(Some((slot, 1)), Ok((0x1f, false)));
        assert_eq!(table()[slot].cuda_limit_refcnt, 1);
        assert!(!table()[slot].cuda_limit_desynced);

        // Post-publish transport failure / timeout (`copyback=true` or `0x65`) latches desynced.
        table()[slot].cuda_limit_refcnt = 2;
        reconcile_cuda_limit(Some((slot, 1)), Err((-5, true)));
        assert_eq!(table()[slot].cuda_limit_refcnt, 2);
        assert!(table()[slot].cuda_limit_desynced);

        table()[slot].cuda_limit_desynced = false;
        reconcile_cuda_limit(Some((slot, 1)), Ok((0x65, false)));
        assert!(table()[slot].cuda_limit_desynced);

        drop_client(gpu, client);
    }

    #[test]
    fn cuda_limit_native_fallback_syncs_mirror_on_success_and_keeps_rollback_on_failure() {
        let _guard = lock_mirror();
        use nv_rs_core::rmapi::channel::NoEngine;
        use nv_rs_core::rmapi::client::UserWrites;
        use nv_rs_core::rmapi::memory::NoOs;
        use nv_rs_core::rmapi::node::Call;
        use nv_rs_core::rmapi::server::Caller;
        use nv_rs_core::rmapi::status;
        use nv_rs_core::rmapi::system::Gpu;

        let gpu = 1u32;
        let owner = 0x7788u64;
        let client = 0xc1d0_0099u32;
        let dev = 0x0080_0099u32;

        let mut node = Node::new();
        node.gpus
            .add(Gpu {
                card: nv_rs_abi::CardInfo {
                    valid: 0,
                    pci_info: nv_rs_abi::PciInfo {
                        domain: 0,
                        bus: 0x65,
                        slot: 0,
                        function: 0,
                        vendor_id: 0x10de,
                        device_id: 0x2204,
                    },
                    gpu_id: gpu,
                    interrupt_line: 0xd3,
                    reg_address: 0xa900_0000,
                    reg_size: 0x100_0000,
                    fb_address: 0x3870_0000_0000,
                    fb_size: 0x4_0000_0000,
                    minor_number: 0,
                    dev_name: [0; 10],
                },
                extra: 0,
                excluded: false,
                attached: None,
                facts: Some(nv_rs_core::rmapi::gpu::GpuFacts::new(
                    0x1720_00a1,
                    0x2204_10de,
                    0,
                    0xa1,
                )),
                opens: 0,
            })
            .unwrap();
        node.gpu_open(0).unwrap();

        // Allocate client + device natively in `node` so native `0x0080_1909` fallback executes.
        let caller = Caller {
            owner,
            pid: 100,
            admin: true,
            gpu_access: u32::MAX,
            pinned: false,
        };
        let mut writes = UserWrites::default();
        let mut root_top = [0u8; 0x30];
        wr(&mut root_top, 0, client);
        wr(&mut root_top, 8, client);
        wr(&mut root_top, 12, 0x0041);
        assert_eq!(
            node.execute_full(
                &mut NoOs,
                &mut NoEngine,
                &Call {
                    caller,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut root_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&root_top, 40), status::OK.0);

        let mut dev_top = [0u8; 0x30];
        wr(&mut dev_top, 0, client);
        wr(&mut dev_top, 4, client);
        wr(&mut dev_top, 8, dev);
        wr(&mut dev_top, 12, 0x0080);
        wr(&mut dev_top, 16, 0x1000);
        wr(&mut dev_top, 24, 56);
        let mut dev_params = [0u8; 56];
        assert_eq!(
            node.execute_full(
                &mut NoOs,
                &mut NoEngine,
                &Call {
                    caller,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut dev_top,
                &mut dev_params,
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&dev_top, 40), status::OK.0);

        let result = crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            ga10x::with_test_control_gpu(gpu, gsp, || {
                drop_client(gpu, client);
                assert!(add(Mirror {
                    gpu,
                    owner,
                    client,
                    object: client,
                    class: CLASS_ROOT,
                    ..EMPTY
                }));
                assert!(add(Mirror {
                    gpu,
                    owner,
                    client,
                    parent: client,
                    object: dev,
                    class: 0x80,
                    ..EMPTY
                }));

                let slot = find_slot(client, dev).expect("device mirror present");
                assert_eq!(table()[slot].cuda_limit_refcnt, 0);

                // 1) Failed native fallback (`value != 0` / `st != 0`) keeps rollback at 0.
                let mut fail_top = [0u8; 32];
                wr(&mut fail_top, 0, client);
                wr(&mut fail_top, 4, dev);
                wr(&mut fail_top, 8, 0x0080_1909);
                wr(&mut fail_top, 16, 0x1000);
                wr(&mut fail_top, 24, 1);
                wr(&mut fail_top, 28, status::INVALID_REQUEST.0);
                let mut fail_params = [1u8; 1];
                assert_eq!(
                    pre(
                        &mut node,
                        &mut NoEngine,
                        owner,
                        true,
                        0x2a,
                        &mut fail_top,
                        &mut fail_params,
                        &mut [],
                    ),
                    None
                );
                assert_eq!(table()[slot].cuda_limit_refcnt, 0);
                post(
                    &mut node,
                    &mut NoOs,
                    &mut NoEngine,
                    0x2a,
                    &mut fail_top,
                    &mut fail_params,
                    owner,
                    0,
                );
                assert_eq!(table()[slot].cuda_limit_refcnt, 0);

                // 2) Successful native fallback on enable (`0 -> 1`) syncs Mirror::cuda_limit_refcnt to 1.
                let mut en_top = [0u8; 32];
                wr(&mut en_top, 0, client);
                wr(&mut en_top, 4, dev);
                wr(&mut en_top, 8, 0x0080_1909);
                wr(&mut en_top, 16, 0x1000);
                wr(&mut en_top, 24, 1);
                let mut en_params = [1u8; 1];
                assert_eq!(
                    pre(
                        &mut node,
                        &mut NoEngine,
                        owner,
                        true,
                        0x2a,
                        &mut en_top,
                        &mut en_params,
                        &mut [],
                    ),
                    None
                );
                assert_eq!(table()[slot].cuda_limit_refcnt, 0);
                let val = node.execute_full(
                    &mut NoOs,
                    &mut NoEngine,
                    &Call {
                        caller,
                        escape: 0x2a,
                        control_node: true,
                    },
                    &mut en_top,
                    &mut en_params,
                    &mut [],
                    &mut writes,
                );
                assert_eq!(val, 0);
                assert_eq!(rd(&en_top, 28), status::OK.0);
                assert_eq!(node.gpus.facts_mut(gpu).unwrap().props.cuda_limit_refs, 1);
                post(
                    &mut node,
                    &mut NoOs,
                    &mut NoEngine,
                    0x2a,
                    &mut en_top,
                    &mut en_params,
                    owner,
                    val,
                );
                assert_eq!(table()[slot].cuda_limit_refcnt, 1);

                // 3) Balanced disable (`1 -> 0`) succeeds via native fallback and returns refcnt to 0.
                let mut dis_top = [0u8; 32];
                wr(&mut dis_top, 0, client);
                wr(&mut dis_top, 4, dev);
                wr(&mut dis_top, 8, 0x0080_1909);
                wr(&mut dis_top, 16, 0x1000);
                wr(&mut dis_top, 24, 1);
                let mut dis_params = [0u8; 1];
                assert_eq!(
                    pre(
                        &mut node,
                        &mut NoEngine,
                        owner,
                        true,
                        0x2a,
                        &mut dis_top,
                        &mut dis_params,
                        &mut [],
                    ),
                    None
                );
                let val = node.execute_full(
                    &mut NoOs,
                    &mut NoEngine,
                    &Call {
                        caller,
                        escape: 0x2a,
                        control_node: true,
                    },
                    &mut dis_top,
                    &mut dis_params,
                    &mut [],
                    &mut writes,
                );
                assert_eq!(val, 0);
                assert_eq!(rd(&dis_top, 28), status::OK.0);
                assert_eq!(node.gpus.facts_mut(gpu).unwrap().props.cuda_limit_refs, 0);
                post(
                    &mut node,
                    &mut NoOs,
                    &mut NoEngine,
                    0x2a,
                    &mut dis_top,
                    &mut dis_params,
                    owner,
                    val,
                );
                assert_eq!(table()[slot].cuda_limit_refcnt, 0);

                // 4) Extra disable from count 0 is rejected with INVALID_REQUEST.
                let mut extra_top = [0u8; 32];
                wr(&mut extra_top, 0, client);
                wr(&mut extra_top, 4, dev);
                wr(&mut extra_top, 8, 0x0080_1909);
                wr(&mut extra_top, 16, 0x1000);
                wr(&mut extra_top, 24, 1);
                let mut extra_params = [0u8; 1];
                assert_eq!(
                    pre(
                        &mut node,
                        &mut NoEngine,
                        owner,
                        true,
                        0x2a,
                        &mut extra_top,
                        &mut extra_params,
                        &mut [],
                    ),
                    Some(0)
                );
                assert_eq!(rd(&extra_top, 28), status::INVALID_REQUEST.0);

                drop_client(gpu, client);
            })
        });
        let _ = result;
    }

    #[test]
    fn info_v2_skips_host_fast_path_for_device_class() {
        let mut v2 = [0u8; 12];
        wr(&mut v2, 0, 1);
        wr(&mut v2, 4, 0x3d);

        let result = crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            ga10x::with_test_control_gpu(1, gsp, || {
                let g = ga10x::get(1).expect("test gpu");
                // Device class (0x0080) must NOT hit the 0x2080_0102 host fast-path;
                // it falls through to GSP-RM transport (ENODEV -> Err(-19)).
                assert_eq!(info_v2(g, 0x0080, 1, 2, 0x2080_0102, &mut v2), Err(-19));
                assert_eq!(rd(&v2, 8), 0);

                // Subdevice class (0x2080) resolves index 0x3d on the host without RPC.
                assert_eq!(info_v2(g, 0x2080, 1, 2, 0x2080_0102, &mut v2), Ok(0));
                assert_eq!(rd(&v2, 8), 1);
            })
        });
        let _ = result;
    }

    #[test]
    fn failed_record_rollback_preserves_chan_and_blocks_duplicate_retry() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        let gpu = 0x0007_0003u32;
        let client = 0xc1e0_0003u32;
        let parent = 0xa06c_0003u32;
        let handle = 0xc56f_0003u32;

        // Fill the mirror table so `record()` hits `add() == false` and must roll back.
        let mut filled = Vec::new();
        for i in 0..MAX_MIRRORS {
            let obj = 0x7000_0000u32 + (i as u32);
            if add(Mirror {
                gpu,
                owner: 1,
                client,
                parent: client,
                object: obj,
                class: 0x0080,
                ..EMPTY
            }) {
                filled.push(i);
            }
        }
        assert!(!filled.is_empty());
        assert!(table().iter().all(|m| m.used));

        let (rec_res, retry_st, chan_records) =
            crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
                ga10x::with_test_control_gpu(gpu, gsp, || {
                    let g = ga10x::get(gpu).unwrap();
                    g.objs.test_seed_chan(0, client, parent, handle, 8);

                    let rec_res = record(
                        g,
                        Mirror {
                            gpu,
                            owner: 1,
                            client,
                            parent,
                            object: handle,
                            class: 0xc56f,
                            ..EMPTY
                        },
                    );
                    let mut user = [0u8; 0x170];
                    let retry_st = objs::channel_alloc(
                        g, client, parent, handle, 0xc56f, &mut user, 0x10_0000, 0, 0, 0, 0, false,
                        0, 0,
                    );
                    let chan_records = g.objs.test_count_chan(client, handle);
                    (rec_res, retry_st, chan_records)
                })
            });

        drop_client(gpu, client);
        assert_eq!(rec_res, Err(ST_NO_MEMORY));
        assert_eq!(retry_st, Ok(nv_rs_core::rmapi::status::INSERT_DUPLICATE_NAME.0));
        assert_eq!(chan_records, 1);
    }

    #[test]
    fn post_alloc_reserves_mirror_slot_before_channel_or_share_alloc() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        let gpu = 0x0007_0006u32;
        let client = 0xc1e0_0006u32;
        let tsg = 0xa06c_0006u32;
        let share = 0x9067_0006u32;
        let chan = 0xc56f_0006u32;

        // Seed parent TSG mirror and fill every remaining mirror slot.
        assert!(add(Mirror {
            gpu,
            owner: 1,
            client,
            parent: client,
            object: tsg,
            class: 0xa06c,
            ..EMPTY
        }));
        for i in 0..MAX_MIRRORS {
            let obj = 0x7100_0000u32 + (i as u32);
            let _ = add(Mirror {
                gpu,
                owner: 1,
                client,
                parent: client,
                object: obj,
                class: 0x0080,
                ..EMPTY
            });
        }
        assert!(!has_mirror_slots(1));

        let mut node = Node::new();
        let mut share_params = [0u8; 12];
        let mut chan_params = [0u8; 0x170];
        let (share_res, chan_res, share_cnt, chan_cnt) =
            crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
                ga10x::with_test_control_gpu(gpu, gsp, || {
                    let share_res =
                        post_alloc(&mut node, client, tsg, share, 0x9067, &mut share_params, 1);
                    let chan_res =
                        post_alloc(&mut node, client, tsg, chan, 0xc56f, &mut chan_params, 1);
                    let g = ga10x::get(gpu).unwrap();
                    (
                        share_res,
                        chan_res,
                        g.objs.test_count_share(client, share),
                        g.objs.test_count_chan(client, chan),
                    )
                })
            });

        drop_client(gpu, client);
        assert_eq!(share_res, Some(ST_NO_MEMORY));
        assert_eq!(chan_res, Some(ST_NO_MEMORY));
        assert_eq!(share_cnt, 0);
        assert_eq!(chan_cnt, 0);
    }

    #[test]
    fn drop_subtree_releases_channels_shares_tsgs_before_vas() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu = 0x100;
        let owner = 0x1111;
        let cl = 0xc1d0_001d;
        let other_cl = 0xc1d0_0099;
        let mk = |client: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };

        // Insert device and 0x90f1 VAS in LOWER slots than TSG / share / channel, matching
        // real Vulkan/CUDA alloc order where VAS precedes TSG and channel creation.
        assert!(add(mk(cl, 0, cl, CLASS_ROOT)));
        assert!(add(mk(cl, cl, 0xbeef_0003, 0x0080)));
        assert!(add(mk(cl, 0xbeef_0003, 0xbeef_0300, 0x90f1)));
        assert!(add(mk(cl, 0xbeef_0003, 0xcef8_0003, 0xa06c)));
        assert!(add(mk(cl, 0xcef8_0003, 0xcef8_0010, 0x9067)));
        assert!(add(mk(cl, 0xcef8_0003, 0xbeec_0104, 0xc56f)));
        // Unrelated client on same GPU must remain untouched.
        assert!(add(mk(other_cl, 0, other_cl, CLASS_ROOT)));
        assert!(add(mk(other_cl, other_cl, 0xdead_0001, 0x0080)));

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut released: Vec<(u32, u32)> = Vec::new();
        drop_subtree_with(
            &mut gpu_nice,
            None,
            true,
            true,
            gpu,
            cl,
            0xbeef_0003,
            |_, obj, class| released.push((obj, class)),
        );

        // Strict bottom-up order: channel -> share -> TSG -> VAS/device.
        assert_eq!(released.len(), 5);
        assert_eq!(released[0], (0xbeec_0104, 0xc56f));
        assert_eq!(released[1], (0xcef8_0010, 0x9067));
        assert_eq!(released[2], (0xcef8_0003, 0xa06c));
        assert!(
            released[3..]
                .iter()
                .all(|&(_, cls)| cls == 0x90f1 || cls == 0x0080),
            "VAS and device must release last, got {released:?}"
        );

        assert!(find(cl, 0xbeef_0003).is_none());
        assert!(find(cl, 0xbeef_0300).is_none());
        assert!(find(cl, 0xcef8_0003).is_none());
        assert!(find(cl, 0xcef8_0010).is_none());
        assert!(find(cl, 0xbeec_0104).is_none());
        assert!(find_root(gpu, cl).is_some());
        assert!(find(other_cl, 0xdead_0001).is_some());

        clear_all_mirrors_for_test();
    }

    #[test]
    fn drop_subtree_clears_only_freed_device_mappers_including_non_subdevice_parents() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        for i in 0..MAX_MEM_MAPPERS {
            if mem_mappers()[i].used {
                mm_clear_queue(i);
                mem_mappers()[i] = EMPTY_MEM_MAPPER;
            }
        }

        let gpu = 0x100;
        let owner = 0x2222;
        let cl = 0xc1d0_002a;
        let dev_a = 0xbeef_0001;
        let sub_a = 0xbeef_0011;
        let child_a = 0xbeef_0021; // non-0x2080 child of dev_a
        let dev_b = 0xbeef_0002;
        let sub_b = 0xbeef_0012;
        let mk = |parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client: cl,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };
        assert!(add(mk(0, cl, CLASS_ROOT)));
        assert!(add(mk(cl, dev_a, 0x0080)));
        assert!(add(mk(dev_a, sub_a, 0x2080)));
        assert!(add(mk(dev_a, child_a, 0xa06c)));
        assert!(add(mk(cl, dev_b, 0x0080)));
        assert!(add(mk(dev_b, sub_b, 0x2080)));

        let mk_mm = |object: u32, parent: u32, h_device: u32| MemMapper {
            used: true,
            gpu,
            owner,
            client: cl,
            parent,
            object,
            h_device,
            h_semsurf: 0xda01,
            semsurf_instance: 1,
            notification: MemMapperNotification {
                handle: 0x3e01,
                instance: 2,
                offset: 0,
            },
            notification_pending: false,
            queue: MemMapperQueue::with_max_size(4),
        };
        mem_mappers()[0] = mk_mm(0xfe01, sub_a, dev_a);
        // Non-0x2080 parent: h_device == parent (child_a), not dev_a.
        mem_mappers()[1] = mk_mm(0xfe02, child_a, child_a);
        // Second device on the same GPU must keep its mapper and queued operations.
        mem_mappers()[2] = mk_mm(0xfe03, sub_b, dev_b);
        assert!(mm_push(
            2,
            MemMapperNode {
                op_type: 4,
                ..MemMapperNode::EMPTY
            }
        ));

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        drop_subtree_with(
            &mut gpu_nice,
            None,
            true,
            true,
            gpu,
            cl,
            dev_a,
            |_, _, _| {},
        );

        assert!(!mem_mappers()[0].used, "sub_a mapper must be cleared");
        assert!(
            !mem_mappers()[1].used,
            "non-0x2080 child_a mapper under dev_a must be cleared"
        );
        assert!(
            mem_mappers()[2].used && mem_mappers()[2].queue.q_len == 1,
            "dev_b mapper and its queued ops on the same GPU must remain intact"
        );

        mm_clear_queue(2);
        mem_mappers()[2] = EMPTY_MEM_MAPPER;
        clear_all_mirrors_for_test();
    }

    #[test]
    fn detach_gpu_devices_tracks_unconfirmed_without_overflow_or_false_pinning() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu = 0x100;
        let mk = |client: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner: 0x3333,
            client,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };

        // 20 clients on one GPU (> old 16-slot array cap): 18 fail rm_free, 2 succeed.
        for idx in 0..20u32 {
            let cl = 0xc1d0_1000 + idx;
            let dev = 0xbeef_1000 + idx;
            let ch = 0xbeec_1000 + idx;
            assert!(add(mk(cl, 0, cl, CLASS_ROOT)));
            assert!(add(mk(cl, cl, dev, 0x0080)));
            assert!(add(mk(cl, dev, ch, 0xc56f)));
        }

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut freed_in_gsp: Vec<(u32, u32)> = Vec::new();
        let all_tracked = detach_gpu_devices_with(
            &mut gpu_nice,
            None,
            gpu,
            RETRY_COOLDOWN_NS,
            || 0,
            |_, client, _parent, object| {
                freed_in_gsp.push((client, object));
                if client == 0xc1d0_1000 || client == 0xc1d0_1013 {
                    Ok(0)
                } else {
                    Ok(ST_INVALID_OBJECT_HANDLE)
                }
            },
            |_| {},
        );

        assert!(all_tracked);
        assert_eq!(freed_in_gsp.len(), 20);
        for idx in 0..20u32 {
            let cl = 0xc1d0_1000 + idx;
            let dev = 0xbeef_1000 + idx;
            let ch = 0xbeec_1000 + idx;
            let expected_unconfirmed = cl != 0xc1d0_1000 && cl != 0xc1d0_1013;
            assert_eq!(
                is_client_unconfirmed_on_gpu(gpu, cl),
                expected_unconfirmed,
                "client {cl:#x} unconfirmed mismatch"
            );
            assert!(find(cl, dev).is_none());
            assert!(find(cl, ch).is_none());
            assert!(find_root(gpu, cl).is_some());
        }

        clear_all_mirrors_for_test();
    }

    #[test]
    fn close_retains_only_failed_clients_and_reclaims_on_retry_or_gpu_remove() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu = 0x100;
        let owner = 0x4444;
        let retained_owner = u64::MAX - 1;
        let mk = |client: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };

        // 25 clients owned by one FD: 5 confirm immediately, 20 fail rm_free.
        for idx in 0..25u32 {
            let cl = 0xc1d0_2000 + idx;
            assert!(add(mk(cl, 0, cl, CLASS_ROOT)));
            assert!(add(mk(cl, cl, 0xbeef_2000 + idx, 0x0080)));
        }

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut retained: Vec<u32> = Vec::new();
        let mut now_ns = 1_000_000_000u64;
        close_with(
            &mut gpu_nice,
            owner,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_g, client| {
                if (client - 0xc1d0_2000) < 5 {
                    Ok(())
                } else {
                    Err(ST_TIMEOUT)
                }
            },
            |failed| retained.push(failed),
        );

        // Exactly the 20 failed clients are retained; the 5 confirmed clients are never retained.
        assert_eq!(retained.len(), 20);
        for idx in 0..5u32 {
            let cl = 0xc1d0_2000 + idx;
            assert!(!retained.contains(&cl));
            assert!(!has_client_root(cl));
        }
        for idx in 5..25u32 {
            let cl = 0xc1d0_2000 + idx;
            assert!(retained.contains(&cl));
            let root = find_root(gpu, cl).expect("unconfirmed root kept for retry");
            assert_eq!(root.owner, retained_owner);
            assert!(root.unconfirmed);
        }

        // Retry after cooldown expires with partial recovery: 10 clients confirm, first failure
        // stops the pass for `gpu` so the remaining 10 stay pinned without burning extra RPCs.
        now_ns += RETRY_COOLDOWN_NS;
        let mut retry_calls = 0usize;
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_g, client| {
                retry_calls += 1;
                if (client - 0xc1d0_2000) < 15 {
                    Ok(())
                } else {
                    Err(ST_TIMEOUT)
                }
            },
        );
        assert_eq!(
            retry_calls, 11,
            "10 recovered + 1 probe failure then stop pass on hung GPU"
        );
        for idx in 5..15u32 {
            assert!(!has_client_root(0xc1d0_2000 + idx));
        }
        for idx in 15..25u32 {
            assert!(has_client_root(0xc1d0_2000 + idx));
        }

        // Clean GPU removal drops remaining roots so reclaim_retained_unconfirmed_clients frees
        // their Node client roots + non-device sysmem via close_client_full.
        forget_gpu_with(gpu, Some(&mut gpu_nice), false);
        for idx in 15..25u32 {
            assert!(!has_client_root(0xc1d0_2000 + idx));
        }

        clear_all_mirrors_for_test();
    }

    #[test]
    fn retry_retained_clients_bounds_hung_gpu_and_respects_cooldown() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu_hung = 0x100;
        let gpu_ok = 0x200;
        let owner = 0x5555;
        let retained_owner = u64::MAX - 1;
        let mk = |gpu: u32, client: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client,
            parent: 0,
            object: client,
            class: CLASS_ROOT,
            next: 0,
            ..EMPTY
        };

        for idx in 0..10u32 {
            assert!(add(mk(gpu_hung, 0xc1d0_3000 + idx)));
        }
        for idx in 0..2u32 {
            assert!(add(mk(gpu_ok, 0xc1d0_3100 + idx)));
        }

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut now_ns = 1_000_000_000u64;
        close_with(
            &mut gpu_nice,
            owner,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_, _| Err(ST_TIMEOUT),
            |_| {},
        );
        // Clear gpu_ok backoff to simulate an independent healthy GPU alongside gpu_hung.
        clear_gpu_retry_backoff(gpu_ok);

        // Inside cooldown window: 0 RPCs sent to gpu_hung; gpu_ok drains immediately.
        now_ns += 5_000_000_000;
        let mut hung_calls = 0usize;
        let mut ok_calls = 0usize;
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |gpu, _| {
                if gpu == gpu_hung {
                    hung_calls += 1;
                    Err(ST_TIMEOUT)
                } else {
                    ok_calls += 1;
                    Ok(())
                }
            },
        );
        assert_eq!(hung_calls, 0, "cooldown must skip hung GPU on unrelated closes");
        assert_eq!(ok_calls, 2, "healthy GPU must still reclaim");
        assert!(!has_client_root(0xc1d0_3100));
        assert!(!has_client_root(0xc1d0_3101));

        // Cooldown expires while gpu_hung is still unresponsive: at most 1 probe RPC (not 10).
        now_ns = 1_000_000_000 + RETRY_COOLDOWN_NS;
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |gpu, _| {
                assert_eq!(gpu, gpu_hung);
                hung_calls += 1;
                Err(ST_TIMEOUT)
            },
        );
        assert_eq!(hung_calls, 1, "must stop pass after first timeout on gpu_hung");

        // Next unrelated close inside the re-armed cooldown: still 0 extra RPCs.
        now_ns += 10_000_000_000;
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_, _| {
                hung_calls += 1;
                Err(ST_TIMEOUT)
            },
        );
        assert_eq!(hung_calls, 1);

        // Cooldown expires after gpu_hung recovers: all 10 retained clients drain in one pass.
        now_ns = 1_000_000_000 + 2 * RETRY_COOLDOWN_NS;
        let mut recovered = 0usize;
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |gpu, _| {
                assert_eq!(gpu, gpu_hung);
                recovered += 1;
                Ok(())
            },
        );
        assert_eq!(recovered, 10);
        for idx in 0..10u32 {
            assert!(!has_client_root(0xc1d0_3000 + idx));
        }

        clear_all_mirrors_for_test();
    }

    #[test]
    fn forget_gpu_preserves_quarantined_unconfirmed_roots_and_blocks_reclaim() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu_a = 0x100;
        let gpu_b = 0x200;
        let owner_closed = 0x6666;
        let owner_live = 0x7777;
        let retained_owner = u64::MAX - 1;
        let cl_retained = 0xc1d0_4001;
        let cl_multi = 0xc1d0_4002;
        let cl_live_ok = 0xc1d0_4003;
        let cl_live_unconfirmed = 0xc1d0_4004;
        let mk = |gpu: u32, owner: u64, client: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };

        assert!(add(mk(gpu_a, owner_closed, cl_retained, 0, cl_retained, CLASS_ROOT)));
        assert!(add(mk(gpu_a, owner_closed, cl_retained, cl_retained, 0xbeef_4001, 0x0080)));
        assert!(add(mk(gpu_a, owner_closed, cl_multi, 0, cl_multi, CLASS_ROOT)));
        assert!(add(mk(gpu_b, owner_closed, cl_multi, 0, cl_multi, CLASS_ROOT)));
        assert!(add(mk(gpu_a, owner_live, cl_live_ok, 0, cl_live_ok, CLASS_ROOT)));
        assert!(add(mk(
            gpu_a,
            owner_live,
            cl_live_unconfirmed,
            0,
            cl_live_unconfirmed,
            CLASS_ROOT
        )));
        assert!(mark_client_unconfirmed_on_gpu(gpu_a, cl_live_unconfirmed));

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let now_ns = 1_000_000_000u64;
        close_with(
            &mut gpu_nice,
            owner_closed,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_, _| Err(ST_TIMEOUT),
            |_| {},
        );

        // PM suspend / remove leaves gpu_a DMA-quarantined (`forget_gpu` without Node access):
        // non-root mirrors drop, while every `CLASS_ROOT` mirror (both retained clients and live
        // clients that may still own DMA without a prior failed `rm_free`) stays marked
        // `quarantined` so neither GPU removal nor a later close frees their DMA pages.
        forget_gpu_with(gpu_a, Some(&mut gpu_nice), true);
        assert!(find(cl_retained, 0xbeef_4001).is_none());
        assert!(has_client_root(cl_live_ok));
        assert!(has_quarantined_client_root(cl_live_ok));
        assert!(is_client_unconfirmed_on_gpu(gpu_a, cl_live_ok));
        assert!(has_client_root(cl_retained));
        assert!(has_quarantined_client_root(cl_retained));
        assert!(has_quarantined_client_root(cl_multi));
        assert!(has_quarantined_client_root(cl_live_unconfirmed));
        assert!(is_client_unconfirmed_on_gpu(gpu_a, cl_live_unconfirmed));

        // Retrying retained clients skips quarantined gpu_a roots (0 RPCs to gpu_a) while still
        // releasing firmware state on healthy gpu_b.
        let mut called_gpus: Vec<u32> = Vec::new();
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns + RETRY_COOLDOWN_NS,
            |gpu, _| {
                called_gpus.push(gpu);
                Ok(())
            },
        );
        assert_eq!(called_gpus, vec![gpu_b]);
        assert!(find_root(gpu_b, cl_multi).is_none());
        assert!(has_quarantined_client_root(cl_multi));

        // When the live FD owning `cl_live_ok` and `cl_live_unconfirmed` later closes, `close_with`
        // must not call `rm_free_root` on either quarantined root and must retain both clients.
        let mut live_retained: Vec<u32> = Vec::new();
        close_with(
            &mut gpu_nice,
            owner_live,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |gpu, cl| panic!("must not send rm_free for quarantined ({gpu:#x}, {cl:#x})"),
            |cl| live_retained.push(cl),
        );
        assert_eq!(live_retained, vec![cl_live_ok, cl_live_unconfirmed]);
        assert!(has_quarantined_client_root(cl_live_ok));
        assert!(has_quarantined_client_root(cl_live_unconfirmed));

        // Confirmed stop (`dma_quarantined = false`) clears both live and retained roots.
        let gpu_clean = 0x300;
        let cl_clean_live = 0xc1d0_4005;
        assert!(add(mk(
            gpu_clean,
            owner_live,
            cl_clean_live,
            0,
            cl_clean_live,
            CLASS_ROOT
        )));
        forget_gpu_with(gpu_clean, Some(&mut gpu_nice), false);
        assert!(!has_client_root(cl_clean_live));

        // Once Node promotes a client to QUARANTINED_UNCONFIRMED_OWNER, clearing its quarantined
        // mirror slots frees the table entries cleanly.
        clear_quarantined_client_roots(cl_retained);
        assert!(!has_client_root(cl_retained));
        clear_quarantined_client_roots(cl_multi);
        assert!(!has_client_root(cl_multi));
        clear_quarantined_client_roots(cl_live_ok);
        assert!(!has_client_root(cl_live_ok));
        clear_quarantined_client_roots(cl_live_unconfirmed);
        assert!(!has_client_root(cl_live_unconfirmed));

        clear_all_mirrors_for_test();
    }

    #[test]
    fn explicit_free_failure_preserves_pending_callbacks_on_live_roots() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu_ok = 0x100;
        let gpu_fail = 0x200;
        let owner = 0x8888;
        let cl = 0xc1d0_5001;
        let mk = |gpu: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client: cl,
            parent: 0,
            object: cl,
            class: CLASS_ROOT,
            next: 0,
            ..EMPTY
        };
        assert!(add(mk(gpu_ok)));
        assert!(add(mk(gpu_fail)));

        let kcb_buf = unsafe { &mut *core::ptr::addr_of_mut!(DEFERRED_KCBS) };
        kcb_buf[0] = DeferredKernelCb {
            used: true,
            gpu: gpu_ok,
            cb: crate::ga10x_events::PendingKernelCb {
                client: cl,
                h_event: 0xee01,
                ..EMPTY_DEFERRED_KCB.cb
            },
        };
        kcb_buf[1] = DeferredKernelCb {
            used: true,
            gpu: gpu_fail,
            cb: crate::ga10x_events::PendingKernelCb {
                client: cl,
                h_event: 0xee02,
                ..EMPTY_DEFERRED_KCB.cb
            },
        };

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let res = free_client_inner_with(&mut gpu_nice, cl, false, |gpu, _| {
            if gpu == gpu_ok {
                Ok(())
            } else {
                Err(ST_TIMEOUT)
            }
        });
        assert_eq!(res, Err(ST_TIMEOUT));
        assert!(
            !has_deferred_kcbs(gpu_ok),
            "confirmed root free must purge its GPU's pending callbacks"
        );
        assert!(
            has_deferred_kcbs(gpu_fail),
            "failed root free must preserve pending callbacks on the still-live GPU root"
        );
        assert!(find_root(gpu_ok, cl).is_none());
        assert!(find_root(gpu_fail, cl).is_some());
        assert!(
            is_client_unconfirmed_on_gpu(gpu_fail, cl),
            "failed multi-GPU root free must mark remaining live root unconfirmed (teardown-only)"
        );
        assert!(has_any_unconfirmed_root());

        // Teardown-only gate: ordinary operations (child free, control, alloc, DMA unmap, dup)
        // on the partially torn-down / unconfirmed client are rejected with ST_INVALID_STATE
        // even after device mirrors were dropped by failed detach_gpu_pre.
        let node = Node::new();
        let mut child_free_top = [0u8; 0x10];
        wr(&mut child_free_top, 0, cl);
        wr(&mut child_free_top, 4, cl);
        wr(&mut child_free_top, 8, 0xbeef_5001);
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, true, 0x29, &child_free_top),
            Some((12, ST_INVALID_STATE))
        );
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, false, 0x29, &child_free_top),
            None,
            "wrong node kind for RM_FREE must fall through to Node::execute_full -> EINVAL"
        );
        let mut ctrl_top = [0u8; 0x20];
        wr(&mut ctrl_top, 0, cl);
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, true, 0x2a, &ctrl_top),
            Some((28, ST_INVALID_STATE))
        );
        let mut unmap_dma_top = [0u8; 0x30];
        wr(&mut unmap_dma_top, 0, cl);
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, true, 0x58, &unmap_dma_top),
            Some((0x28, ST_INVALID_STATE))
        );
        let mut dup_top = [0u8; 0x1c];
        wr(&mut dup_top, 0, 0xc1d0_9999);
        wr(&mut dup_top, 12, cl);
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, true, 0x34, &dup_top),
            Some((24, ST_INVALID_STATE))
        );
        let mut os_event_top = [0u8; 0x10];
        wr(&mut os_event_top, 0, cl);
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, true, 0xce, &os_event_top),
            Some((12, ST_INVALID_STATE))
        );
        assert_eq!(
            teardown_only_client_status(&node, owner, 0, false, 0xcf, &os_event_top),
            Some((12, ST_INVALID_STATE))
        );

        // Once the remaining GPU root confirms free, its pending callbacks are purged too.
        assert_eq!(
            free_client_inner_with(&mut gpu_nice, cl, false, |_, _| Ok(())),
            Ok(())
        );
        assert!(!has_deferred_kcbs(gpu_fail));
        assert!(!has_client_root(cl));
        assert!(!has_any_unconfirmed_root());

        clear_all_mirrors_for_test();
    }

    #[test]
    fn rm_free_pre_validates_route_before_firmware_rpc() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine,
            client::UserWrites,
            node::Call,
            server::{Alloc, Caller, NoObjects},
            status,
            system::EINVAL,
        };

        let gpu = 0x100;
        let owner = 0x9999;
        let cl = 0xc1d0_6001;
        let dev = 0xbeef_6001;
        let mut node = Node::new();
        let caller = Caller {
            owner,
            pid: 0,
            admin: false,
            gpu_access: 1,
            pinned: false,
        };
        let mut alloc_root = Alloc {
            root: cl,
            parent: 0,
            new: cl,
            class: 0x41,
            flags: 0,
        };
        assert_eq!(
            node.server
                .alloc(&caller, &mut alloc_root, false, &mut [], &mut NoObjects),
            status::OK
        );
        assert!(
            node.server.alloc_internal_resource(cl, cl, &mut { dev }, 0x80).is_ok()
        );

        assert!(add(Mirror {
            gpu,
            owner,
            client: cl,
            parent: 0,
            object: cl,
            class: CLASS_ROOT,
            ..EMPTY
        }));
        assert!(add(Mirror {
            gpu,
            owner,
            client: cl,
            parent: cl,
            object: dev,
            class: 0x0080,
            ..EMPTY
        }));

        // 1. Device-node FD (`control_node = false`) with valid 16-byte RM_FREE must be
        //    rejected by Node::execute_full with EINVAL without dropping firmware/mirrors.
        let mut dev_node_top = [0u8; 0x10];
        wr(&mut dev_node_top, 0, cl);
        wr(&mut dev_node_top, 4, cl);
        wr(&mut dev_node_top, 8, dev);
        wr(&mut dev_node_top, 12, ST_BUSY_RETRY);
        assert_eq!(
            pre(
                &mut node,
                &mut NoEngine,
                owner,
                false,
                0x29,
                &mut dev_node_top,
                &mut [],
                &mut [],
            ),
            None
        );
        assert_eq!(rd(&dev_node_top, 12), ST_BUSY_RETRY);
        assert!(find(cl, dev).is_some());
        assert!(find_root(gpu, cl).is_some());
        let mut writes = UserWrites::default();
        assert_eq!(
            node.execute_full(
                &mut nv_rs_core::rmapi::memory::NoOs,
                &mut NoEngine,
                &Call {
                    caller,
                    escape: 0x29,
                    control_node: false,
                },
                &mut dev_node_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            EINVAL
        );

        // 2. Oversized RM_FREE (>16 bytes) on control node for both child and root frees must
        //    bypass pre and return EINVAL without changing firmware/mirror state.
        for obj in [dev, cl] {
            let mut big_top = [0u8; 0x14];
            wr(&mut big_top, 0, cl);
            wr(&mut big_top, 4, if obj == cl { 0 } else { cl });
            wr(&mut big_top, 8, obj);
            wr(&mut big_top, 12, ST_BUSY_RETRY);
            assert_eq!(
                pre(
                    &mut node,
                    &mut NoEngine,
                    owner,
                    true,
                    0x29,
                    &mut big_top,
                    &mut [],
                    &mut [],
                ),
                None
            );
            assert_eq!(rd(&big_top, 12), ST_BUSY_RETRY);
            assert!(find(cl, dev).is_some());
            assert!(find_root(gpu, cl).is_some());
        }

        // 3. Valid 16-byte RM_FREE on control node enters firmware free before local teardown.
        let mut ok_top = [0u8; 0x10];
        wr(&mut ok_top, 0, cl);
        wr(&mut ok_top, 4, cl);
        wr(&mut ok_top, 8, dev);
        wr(&mut ok_top, 12, ST_BUSY_RETRY);
        let res = crate::ga10x_gsp::with_test_enodev_transport(true, |gsp| {
            ga10x::with_test_control_gpu(gpu, gsp, || {
                pre(
                    &mut node,
                    &mut NoEngine,
                    owner,
                    true,
                    0x29,
                    &mut ok_top,
                    &mut [],
                    &mut [],
                )
            })
        });
        assert_eq!(res, Some(0));
        assert_eq!(rd(&ok_top, 12), ST_INVALID_STATE);
        assert!(find(cl, dev).is_some());
        assert!(node.server.object(cl, dev).is_some());

        clear_all_mirrors_for_test();
    }

    #[test]
    fn close_skips_gpu_in_retry_cooldown_without_extending_deadline() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu_hung = 0x100;
        let gpu_ok = 0x200;
        let owner_probe = 0xa001;
        let owner_close = 0xa002;
        let retained_owner = u64::MAX - 1;
        let cl_probe = 0xc1d0_7001;
        let cl_close = 0xc1d0_7002;
        let mk = |gpu: u32, owner: u64, client: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client,
            parent: 0,
            object: client,
            class: CLASS_ROOT,
            next: 0,
            ..EMPTY
        };
        assert!(add(mk(gpu_hung, owner_probe, cl_probe)));
        assert!(add(mk(gpu_hung, owner_close, cl_close)));
        assert!(add(mk(gpu_ok, owner_close, cl_close)));

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut now_ns = 1_000_000_000u64;
        // First close fails on gpu_hung and arms cooldown until 1_000_000_000 + RETRY_COOLDOWN_NS.
        close_with(
            &mut gpu_nice,
            owner_probe,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_, _| Err(ST_TIMEOUT),
            |_| {},
        );

        // 5 s later (still inside cooldown), owner_close closes: must skip rm_free_root on
        // gpu_hung, leave deadline unextended, park gpu_hung's root on retained_owner, and free
        // gpu_ok's root normally.
        now_ns += 5_000_000_000;
        let mut called_gpus = Vec::new();
        let mut retained = Vec::new();
        close_with(
            &mut gpu_nice,
            owner_close,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |gpu, _| {
                called_gpus.push(gpu);
                assert_eq!(gpu, gpu_ok);
                Ok(())
            },
            |cl| retained.push(cl),
        );
        assert_eq!(called_gpus, vec![gpu_ok]);
        assert_eq!(retained, vec![cl_close]);
        assert!(find_root(gpu_ok, cl_close).is_none());
        let hung_root = find_root(gpu_hung, cl_close).expect("cooldown root kept for retry");
        assert_eq!(hung_root.owner, retained_owner);
        assert!(hung_root.unconfirmed);

        // At the original deadline (1_000_000_000 + RETRY_COOLDOWN_NS), retry must probe gpu_hung
        // immediately, proving the skipped close_with did not extend the cooldown deadline.
        now_ns = 1_000_000_000 + RETRY_COOLDOWN_NS;
        let mut retried = Vec::new();
        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |gpu, cl| {
                retried.push((gpu, cl));
                Ok(())
            },
        );
        assert_eq!(retried, vec![(gpu_hung, cl_probe), (gpu_hung, cl_close)]);

        clear_all_mirrors_for_test();
    }

    #[test]
    fn detach_gpu_devices_preserves_failed_device_mapper_queue() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        for i in 0..MAX_MEM_MAPPERS {
            if mem_mappers()[i].used {
                mm_clear_queue(i);
                mem_mappers()[i] = EMPTY_MEM_MAPPER;
            }
        }

        let gpu = 0x100;
        let owner = 0xb001;
        let cl = 0xc1d0_8001;
        let dev_ok = 0xbeef_8001;
        let sub_ok = 0xbeef_8011;
        let dev_fail = 0xbeef_8002;
        let sub_fail = 0xbeef_8012;
        let mk = |parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client: cl,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };
        assert!(add(mk(0, cl, CLASS_ROOT)));
        assert!(add(mk(cl, dev_ok, 0x0080)));
        assert!(add(mk(dev_ok, sub_ok, 0x2080)));
        assert!(add(mk(cl, dev_fail, 0x0080)));
        assert!(add(mk(dev_fail, sub_fail, 0x2080)));

        let mk_mm = |object: u32, parent: u32, h_device: u32| MemMapper {
            used: true,
            gpu,
            owner,
            client: cl,
            parent,
            object,
            h_device,
            h_semsurf: 0xda01,
            semsurf_instance: 1,
            notification: MemMapperNotification {
                handle: 0x3e01,
                instance: 2,
                offset: 0,
            },
            notification_pending: false,
            queue: MemMapperQueue::with_max_size(4),
        };
        mem_mappers()[0] = mk_mm(0xfe11, sub_ok, dev_ok);
        mem_mappers()[1] = mk_mm(0xfe12, sub_fail, dev_fail);
        assert!(mm_push(
            0,
            MemMapperNode {
                op_type: 4,
                ..MemMapperNode::EMPTY
            }
        ));
        assert!(mm_push(
            1,
            MemMapperNode {
                op_type: 4,
                ..MemMapperNode::EMPTY
            }
        ));

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let all_tracked = detach_gpu_devices_with(
            &mut gpu_nice,
            None,
            gpu,
            RETRY_COOLDOWN_NS,
            || 0,
            |_, _, _, object| {
                if object == dev_ok {
                    Ok(0)
                } else {
                    Err(ETIMEDOUT)
                }
            },
            |_| {},
        );
        assert!(all_tracked);
        assert!(!mem_mappers()[0].used, "confirmed device mapper must drop");
        assert!(
            mem_mappers()[1].used && mem_mappers()[1].queue.q_len == 1,
            "failed device mapper and queued operations must remain intact"
        );
        assert!(is_client_unconfirmed_on_gpu(gpu, cl));

        mm_clear_queue(1);
        mem_mappers()[1] = EMPTY_MEM_MAPPER;
        clear_all_mirrors_for_test();
    }

    #[test]
    fn gpu_release_with_ops_orders_firmware_teardown_before_os_free_pages() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        use nv_rs_abi::{CardInfo, NvStatus, PciInfo};
        use nv_rs_core::rmapi::{
            channel::NoEngine,
            client::UserWrites,
            gpu::GpuFacts,
            memory::{self, Backing, MappingContext, OsMemory, OsToken},
            node::Call,
            server::Caller,
            status,
            system::Gpu,
        };
        use std::{cell::RefCell, rc::Rc};

        struct LogOs {
            events: Rc<RefCell<Vec<&'static str>>>,
            freed: Vec<u64>,
            next_tok: u64,
        }
        impl OsMemory for LogOs {
            fn alloc_pages(
                &mut self,
                _: u32,
                _: u64,
                _: u64,
                _: bool,
                _: u32,
                _: i32,
            ) -> Result<OsToken, NvStatus> {
                self.next_tok += 1;
                Ok(self.next_tok)
            }
            fn free_pages(&mut self, _: u32, pages: OsToken, _: u64, _: bool, _: u32) {
                self.events.borrow_mut().push("os_free_pages");
                self.freed.push(pages);
            }
            fn kernel_map(&mut self, _: u32, _: OsToken, _: u64) -> Result<(), NvStatus> {
                Ok(())
            }
            fn kernel_unmap(&mut self, _: u32, _: OsToken) {}
            fn user_map(
                &mut self,
                _: OsToken,
                _: u64,
                _: u32,
                _: u64,
                _: u32,
            ) -> Result<u64, NvStatus> {
                Err(status::NOT_SUPPORTED)
            }
            fn user_unmap(&mut self, _: OsToken, _: u64) {}
            fn match_offset(&mut self, _: OsToken, _: u64) -> Option<u64> {
                None
            }
            fn add_context(&mut self, _: &MappingContext) -> NvStatus {
                status::OK
            }
            fn lock_user_pages(&mut self, _: u64, _: u64, _: bool) -> Result<OsToken, NvStatus> {
                Err(status::NOT_SUPPORTED)
            }
            fn unlock_user_pages(&mut self, _: OsToken, _: u64, _: bool) {}
            fn lookup_user_io(&mut self, _: u64, _: u64) -> NvStatus {
                status::NOT_SUPPORTED
            }
            fn register_user_pages(
                &mut self,
                _: u32,
                _: OsToken,
                _: u64,
                _: bool,
            ) -> Result<OsToken, NvStatus> {
                Err(status::NOT_SUPPORTED)
            }
            fn unregister_user_pages(&mut self, _: u32, _: OsToken, _: u64) {}
            fn reserve_page_tables(&mut self, _: u32, _: u64, _: u64) -> NvStatus {
                status::OK
            }
            fn flush_gpu_cache(&mut self, _: u32) {}
            fn map_video(&mut self, _: u32, _: u64, _: u64, _: i32) -> Result<u64, NvStatus> {
                Err(status::NOT_SUPPORTED)
            }
            fn unmap_video(&mut self, _: u32, _: u64) {}
        }

        let gpu_id = 0x100;
        let mut node = Box::new(Node::new());
        let g = Gpu {
            card: CardInfo {
                valid: 0,
                pci_info: PciInfo {
                    domain: 0,
                    bus: 0,
                    slot: 0,
                    function: 0,
                    vendor_id: 0x10de,
                    device_id: 0x2504,
                },
                gpu_id,
                interrupt_line: 0,
                reg_address: 0xde00_0000,
                reg_size: 0x100_0000,
                fb_address: 0x40_0000_0000,
                fb_size: 0x3_0000_0000,
                minor_number: 0,
                dev_name: [0; 10],
            },
            extra: 0,
            excluded: false,
            attached: None,
            facts: Some(GpuFacts::new(0x1760_00a1, 0x2504_10de, 0x10de_1537, 0xa1)),
            opens: 0,
        };
        node.gpus.add(g).unwrap();
        node.gpu_open(0).unwrap();

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut os = LogOs {
            events: Rc::clone(&events),
            freed: Vec::new(),
            next_tok: 10,
        };
        let mut eng = NoEngine;

        let mk_caller = |owner: u64| Caller {
            owner,
            pid: 0,
            admin: true,
            gpu_access: 1,
            pinned: false,
        };
        let who_ok = mk_caller(101);
        let who_stuck = mk_caller(102);

        let mut alloc_root = |who: Caller| -> u32 {
            let mut top = [0u8; 0x30];
            let mut writes = UserWrites::default();
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x2b,
                        control_node: true,
                    },
                    &mut top,
                    &mut [],
                    &mut [],
                    &mut writes,
                ),
                0
            );
            assert_eq!(rd(&top, 40), 0);
            rd(&top, 8)
        };
        let cl_ok = alloc_root(who_ok);
        let cl_stuck = alloc_root(who_stuck);

        let mut alloc_dev = |who: Caller, cl: u32| -> u32 {
            let mut top = [0u8; 0x30];
            wr(&mut top, 0, cl);
            wr(&mut top, 4, cl);
            wr(&mut top, 12, 0x0080);
            wr(&mut top, 16, 0x1000);
            let mut dev_p = [0u8; 56];
            wr(&mut dev_p, 4, cl);
            dev_p[48] = 2;
            wr(&mut top, 24, dev_p.len() as u32);
            let mut writes = UserWrites::default();
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x2b,
                        control_node: true,
                    },
                    &mut top,
                    &mut dev_p,
                    &mut [],
                    &mut writes,
                ),
                0
            );
            assert_eq!(rd(&top, 40), 0);
            rd(&top, 8)
        };
        let dev_ok = alloc_dev(who_ok, cl_ok);
        let dev_stuck = alloc_dev(who_stuck, cl_stuck);

        let mut alloc_sys = |who: Caller, cl: u32, dev: u32, mem: u32| -> u64 {
            let mut top = [0u8; 0x30];
            wr(&mut top, 0, cl);
            wr(&mut top, 4, dev);
            wr(&mut top, 8, mem);
            wr(&mut top, 12, memory::CLASS_SYSTEM);
            wr(&mut top, 16, 0x1000);
            let mut sys_p = [0u8; memory::PARAMS];
            sys_p[0..4].copy_from_slice(&1u32.to_le_bytes());
            sys_p[24..28].copy_from_slice(&(1u32 << 25).to_le_bytes());
            sys_p[64..72].copy_from_slice(&0x2000u64.to_le_bytes());
            wr(&mut top, 24, sys_p.len() as u32);
            let mut writes = UserWrites::default();
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x2b,
                        control_node: true,
                    },
                    &mut top,
                    &mut sys_p,
                    &mut [],
                    &mut writes,
                ),
                0
            );
            assert_eq!(rd(&top, 40), 0);
            match node.classes.memory.find(cl, mem).unwrap().backing {
                Backing::System { pages, .. } => pages,
                other => panic!("expected sysmem backing, got {other:?}"),
            }
        };
        let tok_ok = alloc_sys(who_ok, cl_ok, dev_ok, 0x3e01);
        let tok_stuck = alloc_sys(who_stuck, cl_stuck, dev_stuck, 0x3e02);

        let mk_mirror = |owner: u64, cl: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu: gpu_id,
            owner,
            client: cl,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };
        assert!(add(mk_mirror(who_ok.owner, cl_ok, 0, cl_ok, CLASS_ROOT)));
        assert!(add(mk_mirror(who_ok.owner, cl_ok, cl_ok, dev_ok, 0x0080)));
        assert!(add(mk_mirror(who_stuck.owner, cl_stuck, 0, cl_stuck, CLASS_ROOT)));
        assert!(add(mk_mirror(
            who_stuck.owner,
            cl_stuck,
            cl_stuck,
            dev_stuck,
            0x0080
        )));

        let events_fw = Rc::clone(&events);
        let freed = crate::rmapi_node::gpu_release_with_ops(
            &mut node,
            &mut os,
            &mut eng,
            0,
            |node_ref, gpu| {
                let gpu_nice = &mut node_ref.gpu_nice;
                let server = &mut node_ref.server;
                detach_gpu_devices_with(
                    gpu_nice,
                    None,
                    gpu,
                    RETRY_COOLDOWN_NS,
                    || 0,
                    |_, cl, _, _| {
                        events_fw.borrow_mut().push("gsp_rm_free_device");
                        if cl == cl_ok {
                            Ok(0)
                        } else {
                            Err(ETIMEDOUT)
                        }
                    },
                    |cl| {
                        let _ = server.mark_client_teardown_only(cl);
                    },
                )
            },
            |node_ref, gpu| {
                assert!(
                    node_ref.classes.device_on_matching(gpu, |_| true).is_some(),
                    "Node device entries must remain intact until local gpu_release_full_except runs"
                );
                true
            },
        );

        assert_eq!(freed, 1);
        assert_eq!(os.freed, vec![tok_ok]);
        assert!(
            !os.freed.contains(&tok_stuck),
            "unconfirmed client's sysmem pages must remain pinned"
        );
        assert!(node.server.is_client_teardown_only(cl_stuck));
        assert_eq!(
            *events.borrow(),
            vec![
                "gsp_rm_free_device",
                "gsp_rm_free_device",
                "os_free_pages",
            ]
        );

        clear_all_mirrors_for_test();
    }

    #[test]
    fn partial_multi_gpu_root_free_keeps_host_client_teardown_only_after_clean_stop() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine,
            client::UserWrites,
            memory::NoOs,
            node::Call,
            server::{Alloc, Caller, NoObjects},
            status,
        };

        let gpu_a = 0x100;
        let gpu_b = 0x200;
        let owner = 0xc001;
        let cl = 0xc1d0_9001;
        let dev_a = 0xbeef_9001;
        let mut node = Node::new();
        let caller = Caller {
            owner,
            pid: 0,
            admin: false,
            gpu_access: 3,
            pinned: false,
        };
        let mut alloc_root = Alloc {
            root: cl,
            parent: 0,
            new: cl,
            class: 0x41,
            flags: 0,
        };
        assert_eq!(
            node.server
                .alloc(&caller, &mut alloc_root, false, &mut [], &mut NoObjects),
            status::OK
        );
        assert!(node.server.alloc_internal_resource(cl, cl, &mut { dev_a }, 0x80).is_ok());

        let mk = |gpu: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client: cl,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };
        assert!(add(mk(gpu_a, 0, cl, CLASS_ROOT)));
        assert!(add(mk(gpu_a, cl, dev_a, 0x0080)));
        assert!(add(mk(gpu_b, 0, cl, CLASS_ROOT)));

        // Partial multi-GPU root free: gpu_a succeeds (drops gpu_a mirrors), gpu_b refuses.
        assert_eq!(
            free_client_inner_with(&mut node.gpu_nice, cl, false, |gpu, _| {
                if gpu == gpu_a {
                    Ok(())
                } else {
                    Err(ST_TIMEOUT)
                }
            }),
            Err(ST_TIMEOUT)
        );
        assert!(node.server.mark_client_teardown_only(cl));
        assert!(find_root(gpu_a, cl).is_none());
        assert!(is_client_unconfirmed_on_gpu(gpu_b, cl));

        // Later clean stop on gpu_b erases the last firmware mirror while the FD stays open.
        forget_gpu_with(gpu_b, Some(&mut node.gpu_nice), false);
        assert!(!has_any_unconfirmed_root());
        assert!(node.server.has_any_teardown_only_client());
        assert!(is_client_teardown_only(&node, cl));

        // Ordinary ops (RM_CONTROL, child RM_FREE, RM_DUP_OBJECT) must still be gated.
        let mut ctrl_top = [0u8; 0x20];
        wr(&mut ctrl_top, 0, cl);
        assert!(reject_teardown_only(&node, owner, 0, true, 0x2a, &mut ctrl_top));
        assert_eq!(rd(&ctrl_top, 28), ST_INVALID_STATE);

        let mut child_free_top = [0u8; 0x10];
        wr(&mut child_free_top, 0, cl);
        wr(&mut child_free_top, 4, cl);
        wr(&mut child_free_top, 8, dev_a);
        assert!(reject_teardown_only(
            &node,
            owner,
            0,
            true,
            0x29,
            &mut child_free_top
        ));
        assert_eq!(rd(&child_free_top, 12), ST_INVALID_STATE);

        let mut dup_top = [0u8; 0x1c];
        wr(&mut dup_top, 0, 0xc1d0_9999);
        wr(&mut dup_top, 12, cl);
        assert!(reject_teardown_only(&node, owner, 0, true, 0x34, &mut dup_top));
        assert_eq!(rd(&dup_top, 24), ST_INVALID_STATE);

        // Owner root free RM_FREE(cl, 0, cl) stays permitted and completes host teardown.
        let mut root_free_top = [0u8; 0x10];
        wr(&mut root_free_top, 0, cl);
        wr(&mut root_free_top, 4, 0);
        wr(&mut root_free_top, 8, cl);
        assert!(!reject_teardown_only(
            &node,
            owner,
            0,
            true,
            0x29,
            &mut root_free_top
        ));
        assert_eq!(
            pre(
                &mut node,
                &mut NoEngine,
                owner,
                true,
                0x29,
                &mut root_free_top,
                &mut [],
                &mut [],
            ),
            None
        );
        let mut writes = UserWrites::default();
        assert_eq!(
            node.execute_full(
                &mut NoOs,
                &mut NoEngine,
                &Call {
                    caller,
                    escape: 0x29,
                    control_node: true,
                },
                &mut root_free_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&root_free_top, 12), 0);
        assert!(!node.server.has_any_teardown_only_client());

        clear_all_mirrors_for_test();
    }

    #[test]
    fn unconfirmed_mem_mapper_queue_is_paused_across_drain_and_rearm() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        for i in 0..MAX_MEM_MAPPERS {
            if mem_mappers()[i].used {
                mm_clear_queue(i);
                mem_mappers()[i] = EMPTY_MEM_MAPPER;
            }
        }

        use nv_rs_core::rmapi::{
            channel::NoEngine,
            server::{Alloc, Caller, NoObjects},
            status,
        };

        let gpu = 0x100;
        let owner = 0xd001;
        let cl = 0xc1d0_9101;
        let mut node = Node::new();
        let caller = Caller {
            owner,
            pid: 0,
            admin: false,
            gpu_access: 1,
            pinned: false,
        };
        let mut alloc_root = Alloc {
            root: cl,
            parent: 0,
            new: cl,
            class: 0x41,
            flags: 0,
        };
        assert_eq!(
            node.server
                .alloc(&caller, &mut alloc_root, false, &mut [], &mut NoObjects),
            status::OK
        );
        assert!(add(Mirror {
            used: true,
            dying: false,
            unconfirmed: true,
            quarantined: false,
            gpu,
            owner,
            client: cl,
            parent: 0,
            object: cl,
            class: CLASS_ROOT,
            next: 0,
            ..EMPTY
        }));
        assert!(node.server.mark_client_teardown_only(cl));

        mem_mappers()[0] = MemMapper {
            used: true,
            gpu,
            owner,
            client: cl,
            parent: 0xbeef_0010,
            object: 0xfe20,
            h_device: 0xbeef_0001,
            h_semsurf: 0xda01,
            semsurf_instance: 1,
            notification: MemMapperNotification {
                handle: 0x3e01,
                instance: 2,
                offset: 0,
            },
            notification_pending: false,
            queue: MemMapperQueue::with_max_size(4),
        };
        assert!(mm_push(
            0,
            MemMapperNode {
                op_type: 3, // wait/threshold op
                h_virt: 0,
                virt_off: 42,
                ..MemMapperNode::EMPTY
            }
        ));
        assert!(mm_push(
            0,
            MemMapperNode {
                op_type: 4, // signal op
                ..MemMapperNode::EMPTY
            }
        ));

        let mut remaining = MAX_MM_OPS_PER_DRAIN;
        let (sig, pend) = pump_all_mem_mappers(&mut node, &mut NoEngine, None, &mut remaining);
        assert!(!sig);
        assert!(!pend, "paused mapper must not report pending work");
        assert_eq!(remaining, MAX_MM_OPS_PER_DRAIN, "must not execute ops");
        assert!(!rearm_mem_mapper_thresholds(&mut node));
        assert_eq!(
            mem_mappers()[0].queue.q_len, 2,
            "queued ops must remain parked until confirmed cleanup"
        );

        mm_clear_queue(0);
        mem_mappers()[0] = EMPTY_MEM_MAPPER;
        clear_all_mirrors_for_test();
    }

    #[test]
    fn detach_gpu_devices_honors_cooldown_and_stops_on_first_transport_timeout() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();
        for i in 0..MAX_MEM_MAPPERS {
            if mem_mappers()[i].used {
                mm_clear_queue(i);
                mem_mappers()[i] = EMPTY_MEM_MAPPER;
            }
        }

        let gpu = 0x100;
        let owner = 0xe001;
        let mk = |cl: u32, parent: u32, object: u32, class: u32| Mirror {
            used: true,
            dying: false,
            unconfirmed: false,
            quarantined: false,
            gpu,
            owner,
            client: cl,
            parent,
            object,
            class,
            next: 0,
            ..EMPTY
        };

        // Case 1: GPU is already in cooldown -> 0 RPCs, deadline not extended, mappers kept.
        let cl1 = 0xc1d0_a001;
        let cl2 = 0xc1d0_a002;
        assert!(add(mk(cl1, 0, cl1, CLASS_ROOT)));
        assert!(add(mk(cl1, cl1, 0xbeef_a001, 0x0080)));
        assert!(add(mk(cl2, 0, cl2, CLASS_ROOT)));
        assert!(add(mk(cl2, cl2, 0xbeef_a002, 0x0080)));
        let now_start = 1_000_000_000u64;
        note_gpu_retry_backoff(gpu, now_start, RETRY_COOLDOWN_NS);

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut calls = 0usize;
        let mut unconfirmed = Vec::new();
        assert!(detach_gpu_devices_with(
            &mut gpu_nice,
            None,
            gpu,
            RETRY_COOLDOWN_NS,
            || now_start + 5_000_000_000,
            |_, _, _, _| {
                calls += 1;
                Ok(0)
            },
            |cl| unconfirmed.push(cl),
        ));
        assert_eq!(calls, 0, "cooldown must skip device FREE RPCs");
        assert_eq!(unconfirmed, vec![cl1, cl2]);
        assert!(is_client_unconfirmed_on_gpu(gpu, cl1));
        assert!(is_client_unconfirmed_on_gpu(gpu, cl2));
        assert!(
            !gpu_in_retry_backoff(gpu, now_start + RETRY_COOLDOWN_NS),
            "skipped device walk must not extend existing cooldown deadline"
        );

        clear_all_mirrors_for_test();

        // Case 2: first device times out -> stops issuing FREE for remaining devices and arms cooldown.
        for idx in 0..3u32 {
            let cl = 0xc1d0_b000 + idx;
            let dev = 0xbeef_b000 + idx;
            assert!(add(mk(cl, 0, cl, CLASS_ROOT)));
            assert!(add(mk(cl, cl, dev, 0x0080)));
        }
        mem_mappers()[0] = MemMapper {
            used: true,
            gpu,
            owner,
            client: 0xc1d0_b002,
            parent: 0xbeef_b002,
            object: 0xfe30,
            h_device: 0xbeef_b002,
            h_semsurf: 0xda01,
            semsurf_instance: 1,
            notification: MemMapperNotification {
                handle: 0x3e01,
                instance: 2,
                offset: 0,
            },
            notification_pending: false,
            queue: MemMapperQueue::with_max_size(4),
        };
        assert!(mm_push(
            0,
            MemMapperNode {
                op_type: 4,
                ..MemMapperNode::EMPTY
            }
        ));

        let mut timeout_calls = 0usize;
        let now_timeout = 2_000_000_000u64;
        assert!(detach_gpu_devices_with(
            &mut gpu_nice,
            None,
            gpu,
            RETRY_COOLDOWN_NS,
            || now_timeout,
            |_, _, _, _| {
                timeout_calls += 1;
                Err(ETIMEDOUT)
            },
            |_| {},
        ));
        assert_eq!(timeout_calls, 1, "must stop after first timeout in pass");
        assert!(gpu_in_retry_backoff(gpu, now_timeout + 1_000_000_000));
        assert!(
            mem_mappers()[0].used && mem_mappers()[0].queue.q_len == 1,
            "unattempted device mapper queue must stay intact"
        );

        mm_clear_queue(0);
        mem_mappers()[0] = EMPTY_MEM_MAPPER;
        clear_all_mirrors_for_test();
    }

    struct TrackOs {
        freed: Vec<u64>,
        next_tok: u64,
    }
    impl nv_rs_core::rmapi::memory::OsMemory for TrackOs {
        fn alloc_pages(
            &mut self,
            _: u32,
            _: u64,
            _: u64,
            _: bool,
            _: u32,
            _: i32,
        ) -> Result<nv_rs_core::rmapi::memory::OsToken, nv_rs_abi::NvStatus> {
            self.next_tok += 1;
            Ok(self.next_tok)
        }
        fn free_pages(
            &mut self,
            _: u32,
            pages: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
            _: bool,
            _: u32,
        ) {
            self.freed.push(pages);
        }
        fn kernel_map(
            &mut self,
            _: u32,
            _: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
        ) -> Result<(), nv_rs_abi::NvStatus> {
            Ok(())
        }
        fn kernel_unmap(&mut self, _: u32, _: nv_rs_core::rmapi::memory::OsToken) {}
        fn user_map(
            &mut self,
            _: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
            _: u32,
            _: u64,
            _: u32,
        ) -> Result<u64, nv_rs_abi::NvStatus> {
            Err(nv_rs_core::rmapi::status::NOT_SUPPORTED)
        }
        fn user_unmap(&mut self, _: nv_rs_core::rmapi::memory::OsToken, _: u64) {}
        fn match_offset(
            &mut self,
            _: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
        ) -> Option<u64> {
            None
        }
        fn add_context(
            &mut self,
            _: &nv_rs_core::rmapi::memory::MappingContext,
        ) -> nv_rs_abi::NvStatus {
            nv_rs_core::rmapi::status::OK
        }
        fn lock_user_pages(
            &mut self,
            _: u64,
            _: u64,
            _: bool,
        ) -> Result<nv_rs_core::rmapi::memory::OsToken, nv_rs_abi::NvStatus> {
            Err(nv_rs_core::rmapi::status::NOT_SUPPORTED)
        }
        fn unlock_user_pages(
            &mut self,
            _: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
            _: bool,
        ) {
        }
        fn lookup_user_io(&mut self, _: u64, _: u64) -> nv_rs_abi::NvStatus {
            nv_rs_core::rmapi::status::NOT_SUPPORTED
        }
        fn register_user_pages(
            &mut self,
            _: u32,
            _: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
            _: bool,
        ) -> Result<nv_rs_core::rmapi::memory::OsToken, nv_rs_abi::NvStatus> {
            Err(nv_rs_core::rmapi::status::NOT_SUPPORTED)
        }
        fn unregister_user_pages(
            &mut self,
            _: u32,
            _: nv_rs_core::rmapi::memory::OsToken,
            _: u64,
        ) {
        }
        fn reserve_page_tables(&mut self, _: u32, _: u64, _: u64) -> nv_rs_abi::NvStatus {
            nv_rs_core::rmapi::status::OK
        }
        fn flush_gpu_cache(&mut self, _: u32) {}
        fn map_video(
            &mut self,
            _: u32,
            _: u64,
            _: u64,
            _: i32,
        ) -> Result<u64, nv_rs_abi::NvStatus> {
            Err(nv_rs_core::rmapi::status::NOT_SUPPORTED)
        }
        fn unmap_video(&mut self, _: u32, _: u64) {}
    }

    fn test_gsp_gpu(minor_number: u32, bus: u8, gpu_id: u32) -> nv_rs_core::rmapi::system::Gpu {
        nv_rs_core::rmapi::system::Gpu {
            card: nv_rs_abi::CardInfo {
                valid: 0,
                pci_info: nv_rs_abi::PciInfo {
                    domain: 0,
                    bus,
                    slot: 0,
                    function: 0,
                    vendor_id: 0x10de,
                    device_id: 0x2684,
                },
                gpu_id,
                interrupt_line: 0,
                reg_address: 0xde00_0000,
                reg_size: 0x100_0000,
                fb_address: 0x40_0000_0000,
                fb_size: 0x3_0000_0000,
                minor_number,
                dev_name: [0; 10],
            },
            extra: 0,
            excluded: false,
            attached: None,
            facts: Some(nv_rs_core::rmapi::gpu::GpuFacts::new(
                0x1920_00a1,
                0x2684_10de,
                0x10de_1537,
                0xa1,
            )),
            opens: 0,
        }
    }

    #[test]
    fn native_teardown_failure_quarantines_clients_across_release_root_free_close_and_remove() {
        let _guard = lock_mirror();
        let _qguard = crate::gsp_bringup::test_quarantine_lock();
        crate::gsp_bringup::reset_native_quarantine_for_test();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine,
            client::UserWrites,
            memory::{self, Backing},
            node::Call,
            server::Caller,
        };

        let gpu_id = 0x200;
        let mut node = Box::new(Node::new());
        node.gpus.add(test_gsp_gpu(0, 2, gpu_id)).unwrap();
        node.gpu_open(0).unwrap();

        let mut os = TrackOs {
            freed: Vec::new(),
            next_tok: 100,
        };
        let mut eng = NoEngine;
        let who = Caller {
            owner: 0x7777,
            pid: 0,
            admin: true,
            gpu_access: 1,
            pinned: false,
        };

        // Native-session client: has NO gsp_route CLASS_ROOT mirror, only host device + sysmem.
        let mut top = [0u8; 0x30];
        let mut writes = UserWrites::default();
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&top, 40), 0);
        let cl = rd(&top, 8);

        let mut dev_top = [0u8; 0x30];
        wr(&mut dev_top, 0, cl);
        wr(&mut dev_top, 4, cl);
        wr(&mut dev_top, 12, 0x0080);
        wr(&mut dev_top, 16, 0x1000);
        let mut dev_p = [0u8; 56];
        wr(&mut dev_p, 4, cl);
        dev_p[48] = 2;
        wr(&mut dev_top, 24, dev_p.len() as u32);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut dev_top,
                &mut dev_p,
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&dev_top, 40), 0);
        let dev = rd(&dev_top, 8);

        let mut mem_top = [0u8; 0x30];
        wr(&mut mem_top, 0, cl);
        wr(&mut mem_top, 4, dev);
        wr(&mut mem_top, 8, 0x3e99);
        wr(&mut mem_top, 12, memory::CLASS_SYSTEM);
        wr(&mut mem_top, 16, 0x1000);
        let mut sys_p = [0u8; memory::PARAMS];
        sys_p[0..4].copy_from_slice(&1u32.to_le_bytes());
        sys_p[24..28].copy_from_slice(&(1u32 << 25).to_le_bytes());
        sys_p[64..72].copy_from_slice(&0x2000u64.to_le_bytes());
        wr(&mut mem_top, 24, sys_p.len() as u32);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut mem_top,
                &mut sys_p,
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&mem_top, 40), 0);
        assert!(matches!(
            node.classes.memory.find(cl, 0x3e99).unwrap().backing,
            Backing::System { .. }
        ));
        assert!(!has_client_root(cl));

        // 1. Failed native GSP stop on last close must quarantine `cl` and keep its sysmem pinned.
        let freed = crate::rmapi_node::gpu_release_with_ops(
            &mut node,
            &mut os,
            &mut eng,
            0,
            |_, _| true,
            |_, _| false,
        );
        assert_eq!(freed, 0);
        assert!(os.freed.is_empty());
        assert!(crate::rmapi_node::is_client_dma_quarantined(&node, cl));
        assert!(node.server.is_client_teardown_only(cl));

        // 2. Owner root free RM_FREE(cl, 0, cl) must reject (non-zero RM status on either
        // dispatch path) and NOT release `cl` or its DMA pages.
        let mut root_free_top = [0u8; 0x10];
        wr(&mut root_free_top, 0, cl);
        wr(&mut root_free_top, 4, 0);
        wr(&mut root_free_top, 8, cl);
        if let Some(rc) = pre(
            &mut node,
            &mut eng,
            who.owner,
            true,
            0x29,
            &mut root_free_top,
            &mut [],
            &mut [],
        ) {
            assert_eq!(rc, 0);
        } else {
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x29,
                        control_node: true,
                    },
                    &mut root_free_top,
                    &mut [],
                    &mut [],
                    &mut writes,
                ),
                0
            );
        }
        assert_ne!(rd(&root_free_top, 12), 0);
        assert!(os.freed.is_empty());

        // 3. File close for `who.owner` must NOT free `cl` or its DMA pages.
        assert_eq!(node.close_full(&mut os, &mut eng, who.owner), 0);
        assert!(os.freed.is_empty());

        // 4. Quarantined GPU remove must keep `cl`'s device and sysmem pinned.
        assert_eq!(
            node.detach_full_except(&mut os, &mut eng, gpu_id, |_, owner| {
                owner == Some(u64::MAX - 2)
            }),
            0
        );
        assert!(os.freed.is_empty());
        assert!(node.classes.memory.find(cl, 0x3e99).is_some());

        // 5. Caller-owned client whose GPU enters DMA quarantine directly (before owner
        // migration) must hit the owner-only root-free DMA guard in `pre` -> Some(0) +
        // ST_INVALID_STATE without freeing pages.
        let mut cl_live_top = [0u8; 0x30];
        wr(&mut cl_live_top, 12, 0x0);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut cl_live_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&cl_live_top, 40), 0);
        let cl_live = rd(&cl_live_top, 8);
        node.server.record_client_gpu(cl_live, gpu_id);
        assert_eq!(node.server.client_owner(cl_live), Some(who.owner));
        crate::gsp_bringup::mark_native_quarantine_for_test(gpu_id);

        let mut live_root_free = [0u8; 0x10];
        wr(&mut live_root_free, 0, cl_live);
        wr(&mut live_root_free, 4, 0);
        wr(&mut live_root_free, 8, cl_live);
        assert_eq!(
            pre(
                &mut node,
                &mut eng,
                who.owner,
                true,
                0x29,
                &mut live_root_free,
                &mut [],
                &mut [],
            ),
            Some(0)
        );
        assert_eq!(rd(&live_root_free, 12), ST_INVALID_STATE);
        assert!(node.server.is_client_teardown_only(cl_live));
        assert!(os.freed.is_empty());

        crate::gsp_bringup::reset_native_quarantine_for_test();
        clear_all_mirrors_for_test();
    }

    #[test]
    fn confirmed_gpu_stop_clears_dependency_so_later_session_failure_does_not_quarantine_other_gpu_client()
    {
        let _guard = lock_mirror();
        let _qguard = crate::gsp_bringup::test_quarantine_lock();
        crate::gsp_bringup::reset_native_quarantine_for_test();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine,
            client::UserWrites,
            memory::{self, Backing},
            node::Call,
            server::Caller,
        };

        let mut node = Box::new(Node::new());
        let gpu_a = 0x2001u32;
        let gpu_b = 0x2002u32;
        node.gpus.add(test_gsp_gpu(0, 3, gpu_a)).unwrap();
        node.gpus.add(test_gsp_gpu(1, 4, gpu_b)).unwrap();
        node.gpu_open(0).unwrap();
        node.gpu_open(1).unwrap();

        let who = Caller {
            owner: 0xfeed_cafe,
            pid: 5151,
            admin: true,
            gpu_access: 3,
            pinned: false,
        };
        let mut os = TrackOs {
            freed: Vec::new(),
            next_tok: 200,
        };
        let mut eng = NoEngine;
        let mut writes = UserWrites::default();

        // Allocate multi-GPU client `cl` with devices on both GPU A and GPU B, plus sysmem on B.
        let mut cl_top = [0u8; 0x30];
        wr(&mut cl_top, 12, 0x0);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut cl_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&cl_top, 40), 0);
        let cl = rd(&cl_top, 8);

        for (inst, handle) in [(0u32, 0x2080u32), (1u32, 0x2081u32)] {
            let mut dev_top = [0u8; 0x30];
            wr(&mut dev_top, 0, cl);
            wr(&mut dev_top, 4, cl);
            wr(&mut dev_top, 8, handle);
            wr(&mut dev_top, 12, 0x80);
            wr(&mut dev_top, 16, 0x1000);
            let mut dev_p = [0u8; 56];
            wr(&mut dev_p, 0, inst);
            wr(&mut dev_p, 4, cl);
            dev_p[48] = 2;
            wr(&mut dev_top, 24, dev_p.len() as u32);
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x2b,
                        control_node: true,
                    },
                    &mut dev_top,
                    &mut dev_p,
                    &mut [],
                    &mut writes,
                ),
                0
            );
            assert_eq!(rd(&dev_top, 40), 0);
        }

        let mut mem_top = [0u8; 0x30];
        wr(&mut mem_top, 0, cl);
        wr(&mut mem_top, 4, 0x2081);
        wr(&mut mem_top, 8, 0x3ea0);
        wr(&mut mem_top, 12, memory::CLASS_SYSTEM);
        wr(&mut mem_top, 16, 0x1000);
        let mut sys_p = [0u8; memory::PARAMS];
        sys_p[0..4].copy_from_slice(&1u32.to_le_bytes());
        sys_p[24..28].copy_from_slice(&(1u32 << 25).to_le_bytes());
        sys_p[64..72].copy_from_slice(&0x2000u64.to_le_bytes());
        wr(&mut mem_top, 24, sys_p.len() as u32);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut mem_top,
                &mut sys_p,
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&mem_top, 40), 0);
        assert!(matches!(
            node.classes.memory.find(cl, 0x3ea0).unwrap().backing,
            Backing::System { .. }
        ));
        assert!(node.server.client_has_gpu_dep(cl, gpu_a));
        assert!(node.server.client_has_gpu_dep(cl, gpu_b));

        // 1. Confirmed stop of GPU A clears `cl`'s stale GPU A dependency while keeping GPU B.
        let freed = crate::rmapi_node::gpu_release_with_ops(
            &mut node,
            &mut os,
            &mut eng,
            0,
            |_, _| true,
            |_, _| true,
        );
        assert_eq!(freed, 1);
        assert!(!node.server.client_has_gpu_dep(cl, gpu_a));
        assert!(node.server.client_has_gpu_dep(cl, gpu_b));

        // 2. A later session on GPU A starts for another client `cl2` and fails stop (quarantined).
        node.gpu_open(0).unwrap();
        let who2 = Caller {
            owner: 0xbeef_1234,
            pid: 5152,
            admin: true,
            gpu_access: 1,
            pinned: false,
        };
        let mut cl2_top = [0u8; 0x30];
        wr(&mut cl2_top, 12, 0x0);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who2,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut cl2_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&cl2_top, 40), 0);
        let cl2 = rd(&cl2_top, 8);
        let mut dev2_top = [0u8; 0x30];
        wr(&mut dev2_top, 0, cl2);
        wr(&mut dev2_top, 4, cl2);
        wr(&mut dev2_top, 8, 0x2082);
        wr(&mut dev2_top, 12, 0x80);
        wr(&mut dev2_top, 16, 0x1000);
        let mut dev2_p = [0u8; 56];
        wr(&mut dev2_p, 0, 0);
        wr(&mut dev2_p, 4, cl2);
        dev2_p[48] = 2;
        wr(&mut dev2_top, 24, dev2_p.len() as u32);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who2,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut dev2_top,
                &mut dev2_p,
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&dev2_top, 40), 0);

        crate::gsp_bringup::mark_native_quarantine_for_test(gpu_a);
        let failed = crate::rmapi_node::gpu_release_with_ops(
            &mut node,
            &mut os,
            &mut eng,
            0,
            |_, _| true,
            |_, _| false,
        );
        assert_eq!(failed, 0);

        // `cl2` (touched failed Session 2 on GPU A) MUST be quarantined, while `cl` (only used
        // cleanly stopped Session 1 on GPU A and continues on GPU B) MUST remain unaffected.
        assert!(crate::rmapi_node::is_client_dma_quarantined(&node, cl2));
        assert!(is_client_teardown_only(&node, cl2));
        assert!(!crate::rmapi_node::is_client_dma_quarantined(&node, cl));
        assert!(!is_client_teardown_only(&node, cl));

        let mut ctrl_b = [0u8; 0x20];
        wr(&mut ctrl_b, 0, cl);
        wr(&mut ctrl_b, 4, 0x2081);
        wr(&mut ctrl_b, 8, 0x0080_0201);
        assert_eq!(
            teardown_only_client_status(&node, who.owner, who.pid, true, 0x2a, &ctrl_b),
            None
        );

        // Promoting quarantined clients on `who.owner` and closing `who.owner` frees `cl` and its
        // GPU B sysmem cleanly instead of pinning it under QUARANTINED_UNCONFIRMED_OWNER.
        crate::rmapi_node::promote_quarantined_clients_of_owner(&mut node, who.owner);
        assert_eq!(node.server.client_owner(cl), Some(who.owner));
        assert_eq!(node.close_full(&mut os, &mut eng, who.owner), 1);
        assert_eq!(os.freed.len(), 1);

        crate::gsp_bringup::reset_native_quarantine_for_test();
        clear_all_mirrors_for_test();
    }

    #[test]
    fn quarantine_gpu_clients_resumes_across_batches_above_32() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine, client::UserWrites, node::Call, server::Caller,
        };

        let mut node = Box::new(Node::new());
        let gpu_a = 0x3001u32;
        let gpu_b = 0x3002u32;
        let mut os = TrackOs {
            freed: Vec::new(),
            next_tok: 300,
        };
        let mut eng = NoEngine;
        let mut writes = UserWrites::default();
        let who = Caller {
            owner: 0xabcd_0001,
            pid: 6161,
            admin: true,
            gpu_access: 1,
            pinned: false,
        };

        let mut matched = Vec::new();
        let mut unrelated = Vec::new();
        for i in 0..45u32 {
            let mut top = [0u8; 0x30];
            wr(&mut top, 12, 0x0);
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x2b,
                        control_node: true,
                    },
                    &mut top,
                    &mut [],
                    &mut [],
                    &mut writes,
                ),
                0
            );
            let cl = rd(&top, 8);
            if i % 9 == 0 {
                node.server.record_client_gpu(cl, gpu_b);
                unrelated.push(cl);
            } else {
                node.server.record_client_gpu(cl, gpu_a);
                matched.push(cl);
            }
        }
        assert_eq!(matched.len(), 40);
        assert_eq!(unrelated.len(), 5);

        crate::rmapi_node::quarantine_gpu_clients(&mut node, gpu_a);
        for cl in matched {
            assert_eq!(node.server.client_owner(cl), Some(u64::MAX - 2));
        }
        for cl in unrelated {
            assert_eq!(node.server.client_owner(cl), Some(who.owner));
        }
    }

    #[test]
    fn native_forwarded_device_alloc_records_gpu_dep_before_failed_stop_teardown() {
        let _guard = lock_mirror();
        #[cfg(feature = "host")]
        let _engine_lock = crate::rmapi_node::lock_test_engine_pool();
        let _qguard = crate::gsp_bringup::test_quarantine_lock();
        crate::gsp_bringup::reset_native_quarantine_for_test();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine, client::UserWrites, node::Call, server::Caller,
        };

        let gpu_id = 0x4001u32;
        let mut node = Box::new(Node::new());
        let mut os = TrackOs {
            freed: Vec::new(),
            next_tok: 400,
        };
        let mut eng = NoEngine;
        let mut writes = UserWrites::default();
        let who = Caller {
            owner: 0x1122_3344,
            pid: 7171,
            admin: true,
            gpu_access: 1,
            pinned: false,
        };

        let mut cl_top = [0u8; 0x30];
        wr(&mut cl_top, 12, 0x0);
        assert_eq!(
            node.execute_full(
                &mut os,
                &mut eng,
                &Call {
                    caller: who,
                    escape: 0x2b,
                    control_node: true,
                },
                &mut cl_top,
                &mut [],
                &mut [],
                &mut writes,
            ),
            0
        );
        assert_eq!(rd(&cl_top, 40), 0);
        let cl = rd(&cl_top, 8);
        assert!(!node.server.client_has_gpu_dep(cl, gpu_id));

        // Native forwarded class 0x80 device allocation bypasses execute_full and records through
        // `on_gsp_legacy_object_alloc`. Even after `on_gsp_gpu_teardown` wipes `node.classes`
        // during a failed stop, `on_native_gsp_gpu_stopped(gpu_id, true)` must still quarantine `cl`.
        crate::rmapi_node::with_rmapi_node_ptr_for_test(&mut node, || unsafe {
            assert_eq!(
                crate::rmapi_node::on_gsp_legacy_object_alloc(gpu_id, cl, cl, 0x2080, 0x0080, 0),
                Ok(true)
            );
            crate::rmapi_node::on_gsp_gpu_teardown(gpu_id);
            crate::rmapi_node::on_native_gsp_gpu_stopped(gpu_id, true);
        });
        assert!(node.server.client_has_gpu_dep(cl, gpu_id));
        assert_eq!(node.server.client_owner(cl), Some(u64::MAX - 2));

        crate::gsp_bringup::reset_native_quarantine_for_test();
        clear_all_mirrors_for_test();
    }

    #[test]
    fn gpu_dependencies_above_eight_retire_individually_and_skip_unrelated_clients() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        use nv_rs_core::rmapi::{
            channel::NoEngine, client::UserWrites, node::Call, server::Caller,
        };

        let mut node = Box::new(Node::new());
        let mut os = TrackOs {
            freed: Vec::new(),
            next_tok: 500,
        };
        let mut eng = NoEngine;
        let mut writes = UserWrites::default();
        let who = Caller {
            owner: 0x5566_7788,
            pid: 8181,
            admin: true,
            gpu_access: 1,
            pinned: false,
        };

        let mut alloc_client = |node: &mut Node| -> u32 {
            let mut top = [0u8; 0x30];
            wr(&mut top, 12, 0x0);
            assert_eq!(
                node.execute_full(
                    &mut os,
                    &mut eng,
                    &Call {
                        caller: who,
                        escape: 0x2b,
                        control_node: true,
                    },
                    &mut top,
                    &mut [],
                    &mut [],
                    &mut writes,
                ),
                0
            );
            assert_eq!(rd(&top, 40), 0);
            rd(&top, 8)
        };

        let cl_many = alloc_client(&mut node);
        let cl_other = alloc_client(&mut node);
        for g in 1..=10u32 {
            node.server.record_client_gpu(cl_many, 0x5000 + g);
        }
        node.server.record_client_gpu(cl_other, 0x6001);

        // All 10 recorded GPUs match without latching a permanent fail-closed overflow for unused GPUs.
        for g in 1..=10u32 {
            assert!(node.server.client_has_gpu_dep(cl_many, 0x5000 + g));
        }
        assert!(!node.server.client_has_gpu_dep(cl_many, 0x500b));

        // Retiring GPUs 1..=8 leaves 9 and 10 live and never invokes the callback for `cl_other`.
        let mut other_visits = 0usize;
        for g in 1..=8u32 {
            node.server.clear_gpu_dep_matching(0x5000 + g, |c, _| {
                if c == cl_other {
                    other_visits += 1;
                }
                true
            });
            assert!(!node.server.client_has_gpu_dep(cl_many, 0x5000 + g));
        }
        assert_eq!(other_visits, 0);
        assert!(node.server.client_has_gpu_dep(cl_many, 0x5009));
        assert!(node.server.client_has_gpu_dep(cl_many, 0x500a));
        assert!(!node.server.client_has_gpu_dep(cl_many, 0x500b));

        // Retiring the 9th and 10th GPUs clears them cleanly too.
        node.server.clear_gpu_dep_matching(0x5009, |_, _| true);
        assert!(!node.server.client_has_gpu_dep(cl_many, 0x5009));
        assert!(node.server.client_has_gpu_dep(cl_many, 0x500a));
        node.server.clear_gpu_dep_matching(0x500a, |_, _| true);
        assert!(!node.server.client_has_any_gpu_dep(cl_many, true, |_| true));
    }

    #[test]
    fn unrelated_close_on_healthy_gpu_does_not_probe_retained_roots_on_hung_gpu() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let hung_gpu = 0x7001u32;
        let healthy_gpu = 0x7002u32;
        let retained_owner = u64::MAX - 1;
        let healthy_owner = 0x8888u64;
        let cl_retained = 0xc1e0_0001u32;
        let cl_healthy = 0xc1e0_0002u32;

        assert!(add(Mirror {
            gpu: hung_gpu,
            owner: retained_owner,
            client: cl_retained,
            object: cl_retained,
            class: CLASS_ROOT,
            unconfirmed: true,
            ..EMPTY
        }));
        assert!(add(Mirror {
            gpu: healthy_gpu,
            owner: healthy_owner,
            client: cl_healthy,
            object: cl_healthy,
            class: CLASS_ROOT,
            ..EMPTY
        }));

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut probed_gpus = Vec::new();
        let (confirmed_gpus, confirmed_len) = close_with(
            &mut gpu_nice,
            healthy_owner,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || 10_000_000_000,
            |gpu, _client| {
                probed_gpus.push(gpu);
                Ok(())
            },
            |_| panic!("healthy close must not fail"),
        );
        assert_eq!(&confirmed_gpus[..confirmed_len], &[healthy_gpu]);

        // Scoped retry only runs for GPUs confirmed during this close (`healthy_gpu`), never `hung_gpu`.
        for &gpu in &confirmed_gpus[..confirmed_len] {
            retry_retained_clients_for_gpu_with(
                &mut gpu_nice,
                retained_owner,
                Some(gpu),
                RETRY_COOLDOWN_NS,
                || 10_000_000_000,
                |g, _c| {
                    probed_gpus.push(g);
                    Ok(())
                },
            );
        }
        assert_eq!(probed_gpus, vec![healthy_gpu]);
        assert!(has_client_root_on_gpu(hung_gpu, cl_retained));

        clear_all_mirrors_for_test();
    }

    #[test]
    fn close_excludes_gpu_from_confirmed_retry_when_later_root_free_fails_and_schedules_retry() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        let gpu_a = 0x7101u32;
        let gpu_b = 0x7102u32;
        let owner = 0x9999u64;
        let retained_owner = u64::MAX - 1;
        let cl1 = 0xc1e1_0001u32;
        let cl2 = 0xc1e1_0002u32;
        let cl3 = 0xc1e1_0003u32;

        // Owner has two clients on gpu_a (first succeeds, second fails) and one on gpu_b (succeeds).
        for (gpu, cl) in [(gpu_a, cl1), (gpu_a, cl2), (gpu_b, cl3)] {
            assert!(add(Mirror {
                gpu,
                owner,
                client: cl,
                object: cl,
                class: CLASS_ROOT,
                ..EMPTY
            }));
        }

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let now_ns = 1_000_000_000u64;
        let mut failed_clients = Vec::new();
        let (confirmed_gpus, confirmed_len) = close_with(
            &mut gpu_nice,
            owner,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_gpu, cl| if cl == cl2 { Err(ST_TIMEOUT) } else { Ok(()) },
            |cl| failed_clients.push(cl),
        );
        // gpu_a's earlier success on cl1 was superseded by cl2's failure, so only gpu_b stays confirmed.
        assert_eq!(failed_clients, vec![cl2]);
        assert_eq!(&confirmed_gpus[..confirmed_len], &[gpu_b]);

        // Background retry delay reflects gpu_a's remaining cooldown and clears once reclaimed.
        assert_eq!(
            next_retained_retry_delay_ms_with(retained_owner, now_ns, &[]),
            (RETRY_COOLDOWN_NS / 1_000_000) as u32
        );
        assert_eq!(
            next_retained_retry_delay_ms_with(retained_owner, now_ns + 10_000_000_000, &[]),
            ((RETRY_COOLDOWN_NS - 10_000_000_000) / 1_000_000) as u32
        );

        retry_retained_clients_with(
            &mut gpu_nice,
            retained_owner,
            RETRY_COOLDOWN_NS,
            || now_ns + RETRY_COOLDOWN_NS,
            |_gpu, _cl| Ok(()),
        );
        assert_eq!(
            next_retained_retry_delay_ms_with(retained_owner, now_ns + RETRY_COOLDOWN_NS, &[]),
            0
        );

        clear_all_mirrors_for_test();
    }

    #[test]
    fn async_retained_retry_polls_without_blocking_times_out_and_reclaims_on_recovery() {
        let _guard = lock_mirror();
        clear_all_mirrors_for_test();

        use crate::ga10x_gsp::AsyncFreePoll;

        let gpu = 0x7201u32;
        let retained_owner = u64::MAX - 1;
        let cl1 = 0xc1e2_0001u32;
        let cl2 = 0xc1e2_0002u32;
        for cl in [cl1, cl2] {
            assert!(add(Mirror {
                gpu,
                owner: retained_owner,
                client: cl,
                object: cl,
                class: CLASS_ROOT,
                unconfirmed: true,
                ..EMPTY
            }));
        }

        let mut gpu_nice = nv_rs_core::gpu_nice::GpuNiceTable::new();
        let mut now_ns = 1_000_000_000u64;
        let mut next_seq = 10u32;
        let mut started = Vec::new();
        let mut cancelled = Vec::new();
        let mut reply_ready = false;

        // 1. Due GPU submits ONE non-blocking probe, returns immediately with 100 ms poll delay.
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |g, cl| {
                let s = next_seq;
                next_seq += 1;
                started.push((g, cl, s));
                Ok(Some(s))
            },
            |_g, _cl, _seq| {
                if reply_ready {
                    AsyncFreePoll::Ready(Ok(0))
                } else {
                    AsyncFreePoll::Pending
                }
            },
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(delay, RETAINED_PROBE_POLL_MS);
        assert_eq!(started, vec![(gpu, cl1, 10)]);
        assert!(has_client_root_on_gpu(gpu, cl1));
        assert!(has_client_root_on_gpu(gpu, cl2));

        // Synchronous retry must NOT send a duplicate FREE while `gpu` has a pending async probe.
        let mut sync_calls = 0usize;
        retry_retained_clients_for_gpu_with(
            &mut gpu_nice,
            retained_owner,
            Some(gpu),
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_g, _c| {
                sync_calls += 1;
                Ok(())
            },
        );
        assert_eq!(sync_calls, 0);

        // 2. Intermediate poll before 10 s deadline keeps waiting without starting another probe.
        now_ns += 5_000_000_000;
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |g, cl| {
                started.push((g, cl, 99));
                Ok(Some(99))
            },
            |_g, _cl, _seq| AsyncFreePoll::Pending,
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(delay, RETAINED_PROBE_POLL_MS);
        assert_eq!(started.len(), 1);
        assert!(cancelled.is_empty());

        // 3. Past 10 s deadline: probe is cancelled, 30 s cooldown is armed, returns 30_000 ms.
        now_ns += 5_000_000_000;
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |g, cl| {
                started.push((g, cl, 99));
                Ok(Some(99))
            },
            |_g, _cl, _seq| AsyncFreePoll::Pending,
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(cancelled, vec![(gpu, 10)]);
        assert_eq!(delay, (RETRY_COOLDOWN_NS / 1_000_000) as u32);
        assert!(has_client_root_on_gpu(gpu, cl1));

        // 4. After 30 s cooldown expires and GPU recovers with immediate replies, each pass still
        // enforces at most ONE submission per GPU and schedules a 100 ms follow-up for cl2.
        now_ns += RETRY_COOLDOWN_NS;
        reply_ready = true;
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |g, cl| {
                let s = next_seq;
                next_seq += 1;
                started.push((g, cl, s));
                Ok(Some(s))
            },
            |_g, _cl, _seq| {
                if reply_ready {
                    AsyncFreePoll::Ready(Ok(0))
                } else {
                    AsyncFreePoll::Pending
                }
            },
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(delay, RETAINED_PROBE_POLL_MS);
        assert!(!has_client_root_on_gpu(gpu, cl1));
        assert!(has_client_root_on_gpu(gpu, cl2));

        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns + 100_000_000,
            |g, cl| {
                let s = next_seq;
                next_seq += 1;
                started.push((g, cl, s));
                Ok(Some(s))
            },
            |_g, _cl, _seq| AsyncFreePoll::Ready(Ok(0)),
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(delay, 0);
        assert!(!has_client_root_on_gpu(gpu, cl2));

        // 5. Completing an older pending probe MUST NOT clear a newer GPU cooldown armed after it started.
        let cl3 = 0xc1e2_0003u32;
        let cl4 = 0xc1e2_0004u32;
        for cl in [cl3, cl4] {
            assert!(add(Mirror {
                gpu,
                owner: retained_owner,
                client: cl,
                object: cl,
                class: CLASS_ROOT,
                unconfirmed: true,
                ..EMPTY
            }));
        }
        now_ns += 1_000_000_000;
        let _ = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |g, cl| {
                let s = next_seq;
                next_seq += 1;
                started.push((g, cl, s));
                Ok(Some(s))
            },
            |_g, _cl, _seq| AsyncFreePoll::Pending,
            |g, s| cancelled.push((g, s)),
        );
        // Newer close failure on `gpu` arms cooldown while cl3's probe is pending.
        note_gpu_retry_backoff(gpu, now_ns + 50_000_000, RETRY_COOLDOWN_NS);
        let mut probed_cl4 = false;
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns + 100_000_000,
            |_g, cl| {
                if cl == cl4 {
                    probed_cl4 = true;
                }
                Ok(Some(999))
            },
            |_g, _cl, _seq| AsyncFreePoll::Ready(Ok(0)),
            |g, s| cancelled.push((g, s)),
        );
        assert!(!has_client_root_on_gpu(gpu, cl3));
        assert!(has_client_root_on_gpu(gpu, cl4));
        assert!(!probed_cl4, "newer GPU cooldown must block immediate cl4 probe");
        assert!(gpu_in_retry_backoff(gpu, now_ns + 100_000_000));
        assert!(delay > RETAINED_PROBE_POLL_MS);

        // 6. `EBUSY` (host posted-event FIFO full) yields for 100 ms without arming 30 s cooldown.
        now_ns += RETRY_COOLDOWN_NS + 200_000_000;
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |_g, _cl| Err(crate::ga10x_gsp::EBUSY),
            |_g, _cl, _seq| AsyncFreePoll::Pending,
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(delay, RETAINED_PROBE_POLL_MS);
        assert!(!gpu_in_retry_backoff(gpu, now_ns));
        assert!(has_client_root_on_gpu(gpu, cl4));

        // 7. A definite per-root nonzero RM status keeps that root pinned with per-root backoff
        // without arming a GPU-wide cooldown, so the next pass advances to another eligible root
        // while preserving the one-submission-per-GPU limit.
        clear_all_mirrors_for_test();
        let cl_fail = 0xc1e2_0005u32;
        let cl_ok = 0xc1e2_0006u32;
        for cl in [cl_fail, cl_ok] {
            assert!(add(Mirror {
                gpu,
                owner: retained_owner,
                client: cl,
                object: cl,
                class: CLASS_ROOT,
                unconfirmed: true,
                ..EMPTY
            }));
        }
        let mut probed = Vec::new();
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |_g, cl| {
                probed.push(cl);
                Ok(Some(777))
            },
            |_g, cl, _seq| {
                if cl == cl_fail {
                    AsyncFreePoll::Ready(Ok(0x57)) // definite non-timeout RM status
                } else {
                    AsyncFreePoll::Ready(Ok(0))
                }
            },
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(probed, vec![cl_fail], "at most one submission per GPU per pass");
        assert!(!gpu_in_retry_backoff(gpu, now_ns));
        assert!(has_client_root_on_gpu(gpu, cl_fail));
        assert!(has_client_root_on_gpu(gpu, cl_ok));
        assert_eq!(
            delay, RETAINED_PROBE_POLL_MS,
            "sibling eligible root cl_ok must be scheduled in 100 ms"
        );

        now_ns += 100_000_000;
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |_g, cl| {
                probed.push(cl);
                Ok(Some(778))
            },
            |_g, cl, _seq| {
                if cl == cl_ok {
                    AsyncFreePoll::Ready(Ok(0))
                } else {
                    AsyncFreePoll::Ready(Ok(0x57))
                }
            },
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(
            probed,
            vec![cl_fail, cl_ok],
            "second pass must advance past failing cl_fail to cl_ok"
        );
        assert!(has_client_root_on_gpu(gpu, cl_fail));
        assert!(!has_client_root_on_gpu(gpu, cl_ok));
        assert!(
            delay > RETAINED_PROBE_POLL_MS,
            "with only per-root-backed-off cl_fail left, wait for its cooldown ({delay} ms)"
        );

        // 8. Synchronous retry also honors per-root backoff and definite RM refusal without
        // arming a GPU-wide cooldown that would block sibling eligible roots.
        let cl_sync_ok = 0xc1e2_0007u32;
        assert!(add(Mirror {
            gpu,
            owner: retained_owner,
            client: cl_sync_ok,
            object: cl_sync_ok,
            class: CLASS_ROOT,
            unconfirmed: true,
            ..EMPTY
        }));
        let mut sync_probed = Vec::new();
        retry_retained_clients_for_gpu_with(
            &mut gpu_nice,
            retained_owner,
            Some(gpu),
            RETRY_COOLDOWN_NS,
            || now_ns,
            |_g, cl| {
                sync_probed.push(cl);
                if cl == cl_sync_ok {
                    Ok(())
                } else {
                    Err(0x57)
                }
            },
        );
        assert_eq!(
            sync_probed,
            vec![cl_sync_ok],
            "sync retry must skip per-root-backed-off cl_fail and free sibling cl_sync_ok"
        );
        assert!(!has_client_root_on_gpu(gpu, cl_sync_ok));
        assert!(has_client_root_on_gpu(gpu, cl_fail));

        // 9. Bounded VAS TLB retirement (`EBUSY` after confirmed FREE) keeps the root parked
        // (host backing stays pinned) and advances in 100 ms steps without a 30 s cooldown,
        // while still letting a sibling root submit its GSP-RM FREE in the same pass.
        now_ns += RETRY_COOLDOWN_NS;
        mark_client_free_confirmed(gpu, cl_fail);
        let cl_sib = 0xc1e2_0008u32;
        assert!(add(Mirror {
            gpu,
            owner: retained_owner,
            client: cl_sib,
            object: cl_sib,
            class: CLASS_ROOT,
            unconfirmed: true,
            ..EMPTY
        }));
        let mut step9_probed = Vec::new();
        let delay = step_retained_clients_async_with(
            &mut gpu_nice,
            retained_owner,
            None,
            RETRY_COOLDOWN_NS,
            RETAINED_PROBE_TIMEOUT_NS,
            || now_ns,
            |_g, cl| {
                step9_probed.push(cl);
                if cl == cl_fail {
                    Err(crate::ga10x_gsp::EBUSY)
                } else {
                    Ok(Some(889))
                }
            },
            |_g, cl, _seq| {
                if cl == cl_sib {
                    AsyncFreePoll::Ready(Ok(0))
                } else {
                    AsyncFreePoll::Ready(Err(crate::ga10x_gsp::EBUSY))
                }
            },
            |g, s| cancelled.push((g, s)),
        );
        assert_eq!(
            step9_probed,
            vec![cl_fail, cl_sib],
            "free_confirmed EBUSY on cl_fail must not starve sibling cl_sib FREE submission"
        );
        assert_eq!(delay, RETAINED_PROBE_POLL_MS);
        assert!(!gpu_in_retry_backoff(gpu, now_ns));
        assert!(has_client_root_on_gpu(gpu, cl_fail));
        assert!(!has_client_root_on_gpu(gpu, cl_sib));

        clear_all_mirrors_for_test();
    }
}
