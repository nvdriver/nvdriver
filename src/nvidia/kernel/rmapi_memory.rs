//! Operating-system side of the RM API memory objects on the driver's own nodes
//! (`rmapi::memory::OsMemory`), backed by `kernel-open/nvidia/rmapi_node.c`.
//!
//! No hardware is touched: pages come from the kernel's page allocator and are mapped into
//! the CPU's address spaces only. What the original additionally does for the GPU (DMA/IOMMU
//! mapping of pages, page-table memory, BAR1 mappings, the cache flush registers) is
//! answered NOT_SUPPORTED or is a no-op here; each method says which.
//!
//! The provider holds no state. Allocations are records the C side keeps (bounded in total
//! pages) and names by a token; every call runs with the node mutex held.
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};
use nv_rs_abi::NvStatus;
use nv_rs_core::rmapi::alloc_registry::{
    AllocLedger, AllocRecord, DmaMapLedger, DmaMapRecord, FileMappingLedger, FileMappingRecord,
    GpuSlotLedger, SysmemPagePool, UvmCpuDmaLedger, UvmCpuDmaRecord, UvmCpuDmaSlot,
};
use nv_rs_core::rmapi::memory::{MappingContext, OsMemory, OsToken};
use nv_rs_core::rmapi::status;

use crate::kernel_vec::KernelVec;

unsafe extern "C" {
    fn nv_rs_rmapi_os_alloc_pages(
        count: u64,
        page: u64,
        contiguous: bool,
        cache: u32,
        token: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_free_pages(token: u64);
    fn nv_rs_rmapi_os_lock_user_pages(
        address: u64,
        count: u64,
        writable: bool,
        token: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_unlock_user_pages(token: u64);
    fn nv_rs_rmapi_os_kernel_map(token: u64, size: u64) -> u32;
    fn nv_rs_rmapi_os_kernel_unmap(token: u64);
    fn nv_rs_rmapi_os_user_map(
        token: u64,
        page_index: u64,
        page_offset: u32,
        address: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_match_offset(token: u64, address: u64, page_index: *mut u64) -> u32;
    fn nv_rs_rmapi_os_add_context(
        descriptor: i32,
        protection: u32,
        token: u64,
        page_index: u64,
        caching: u32,
    ) -> u32;
    fn nv_rs_rmapi_os_map_register(
        gpu_id: u32,
        offset: u64,
        length: u64,
        write_only: bool,
        descriptor: i32,
        address: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_map_video(
        gpu_id: u32,
        offset: u64,
        length: u64,
        descriptor: i32,
        address: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_kernel_write(token: u64, offset: u64, bytes: *const u8, length: usize)
        -> u32;
    fn nv_rs_rmapi_os_page_dma(gpu_id: u32, token: u64, page_index: u64, dma_out: *mut u64) -> u32;
    fn nv_rs_rmapi_os_flush_gpu_cache();
    fn nv_rs_rmapi_os_ctl_fd_owner(descriptor: i32) -> u64;
}

/// The kernel's memory services for the RM API nodes. Use only under the node mutex.
pub struct KernelOs;

impl OsMemory for KernelOs {
    /// One zeroed kernel page per 4 KiB page. Big and huge granules and contiguous runs of
    /// more than one page are NOT_SUPPORTED; past the node's page budget NO_MEMORY (0x51).
    /// The cache type is recorded only: the pages keep the kernel's cached attribute.
    fn alloc_pages(
        &mut self,
        _gpu: u32,
        count: u64,
        page: u64,
        contiguous: bool,
        cache: u32,
        _node: i32,
    ) -> Result<OsToken, NvStatus> {
        let mut token = 0u64;
        // SAFETY: the out pointer is a live local; the caller holds the node mutex.
        match unsafe { nv_rs_rmapi_os_alloc_pages(count, page, contiguous, cache, &mut token) } {
            0 => Ok(token),
            error => Err(NvStatus(error)),
        }
    }
    /// Drops the object's hold on the pages. A file that carries a mapping context of the
    /// allocation keeps the record, and user mappings keep their pages, until they go.
    fn free_pages(&mut self, _gpu: u32, pages: OsToken, _: u64, _: bool, _: u32) {
        // SAFETY: tokens are looked up, not dereferenced; node mutex held.
        unsafe { nv_rs_rmapi_os_free_pages(pages) }
    }
    /// A kernel mapping of the whole allocation (the page's own address for one page,
    /// `vmap` for more).
    fn kernel_map(&mut self, _gpu: u32, pages: OsToken, size: u64) -> Result<(), NvStatus> {
        // SAFETY: as for `free_pages`.
        match unsafe { nv_rs_rmapi_os_kernel_map(pages, size) } {
            0 => Ok(()),
            error => Err(NvStatus(error)),
        }
    }
    fn kernel_unmap(&mut self, _gpu: u32, pages: OsToken) {
        // SAFETY: as for `free_pages`.
        unsafe { nv_rs_rmapi_os_kernel_unmap(pages) }
    }
    /// As the original's open layer: the physical address of the page plus the offset.
    /// Nothing is mapped until the process calls mmap on the file of the mapping context.
    fn user_map(
        &mut self,
        pages: OsToken,
        page_index: u64,
        page_offset: u32,
        _size: u64,
        _protection: u32,
    ) -> Result<u64, NvStatus> {
        let mut address = 0u64;
        // SAFETY: the out pointer is a live local; node mutex held.
        match unsafe { nv_rs_rmapi_os_user_map(pages, page_index, page_offset, &mut address) } {
            0 => Ok(address),
            error => Err(NvStatus(error)),
        }
    }
    /// Nothing to undo on Linux (`nv_free_user_mapping` is empty).
    fn user_unmap(&mut self, _: OsToken, _: u64) {}
    fn match_offset(&mut self, pages: OsToken, address: u64) -> Option<u64> {
        let mut index = 0u64;
        // SAFETY: the out pointer is a live local; node mutex held.
        (unsafe { nv_rs_rmapi_os_match_offset(pages, address, &mut index) } == 0).then_some(index)
    }
    /// Stores the context in the control file the descriptor names, for its mmap handler.
    fn add_context(&mut self, context: &MappingContext) -> NvStatus {
        // SAFETY: plain values; node mutex held; the C side takes and drops its own
        // reference to the file.
        NvStatus(unsafe {
            nv_rs_rmapi_os_add_context(
                context.descriptor,
                context.protection,
                context.pages,
                context.page_index,
                context.caching,
            )
        })
    }
    /// Pins user-space pages for class 0x71 (`NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`).
    fn lock_user_pages(
        &mut self,
        address: u64,
        count: u64,
        writable: bool,
    ) -> Result<OsToken, NvStatus> {
        let mut token = 0u64;
        // SAFETY: out pointer is a live local; caller holds the node mutex.
        match unsafe { nv_rs_rmapi_os_lock_user_pages(address, count, writable, &mut token) } {
            0 => Ok(token),
            error => Err(NvStatus(error)),
        }
    }
    fn unlock_user_pages(&mut self, pages: OsToken, _: u64, _: bool) {
        // SAFETY: tokens are looked up, not dereferenced; node mutex held.
        unsafe { nv_rs_rmapi_os_unlock_user_pages(pages) }
    }
    fn lookup_user_io(&mut self, _: u64, _: u64) -> NvStatus {
        status::NOT_SUPPORTED
    }
    fn register_user_pages(
        &mut self,
        _gpu: u32,
        lock: OsToken,
        _pages: u64,
        _writable: bool,
    ) -> Result<OsToken, NvStatus> {
        Ok(lock)
    }
    fn unregister_user_pages(&mut self, _: u32, _: OsToken, _: u64) {}
    /// Page-table reservations for RM-managed virtual ranges (`NV50_MEMORY_VIRTUAL`):
    /// page tables are backed lazily by the runtime MMU/engine layer.
    fn reserve_page_tables(&mut self, _: u32, _: u64, _: u64) -> NvStatus {
        status::OK
    }
    /// Counts the request and touches nothing. The original writes 1 to BAR0 0x70000,
    /// 0x70010 and 0x70004 and polls each; that needs the GPU's register mapping.
    fn flush_gpu_cache(&mut self, _gpu: u32) {
        // SAFETY: no arguments; node mutex held.
        unsafe { nv_rs_rmapi_os_flush_gpu_cache() }
    }
    fn ctl_fd_owner(&self, fd: i32) -> Option<u64> {
        // SAFETY: node mutex held; C helper validates fd via fget/fput.
        let owner = unsafe { nv_rs_rmapi_os_ctl_fd_owner(fd) };
        (owner != 0).then_some(owner)
    }
    /// BAR1 video-memory mapping (`0x40` video memory / USERD).
    fn map_video(
        &mut self,
        gpu: u32,
        offset: u64,
        length: u64,
        descriptor: i32,
    ) -> Result<u64, NvStatus> {
        let mut address = 0u64;
        #[cfg(not(nv_rs_edu_guest))]
        let bar1_offset = offset.wrapping_add(super::bar1_identity_base(gpu));
        #[cfg(nv_rs_edu_guest)]
        let bar1_offset = offset;
        // SAFETY: out pointer is a live local; node mutex is held. The C side refuses a
        // descriptor whose device node is not `gpu`.
        match unsafe {
            nv_rs_rmapi_os_map_video(gpu, bar1_offset, length, descriptor, &mut address)
        } {
            0 => Ok(address),
            error => Err(NvStatus(error)),
        }
    }
    fn unmap_video(&mut self, _: u32, _: u64) {}
    /// BAR0 register-window mapping (`0xc361` usermode doorbell, `0x90e6` PMC page).
    fn map_register(
        &mut self,
        gpu: u32,
        offset: u64,
        length: u64,
        write_only: bool,
        descriptor: i32,
    ) -> Result<u64, NvStatus> {
        let mut address = 0u64;
        // SAFETY: out pointer is a live local; node mutex is held. The C side refuses a
        // descriptor whose device node is not `gpu`.
        match unsafe {
            nv_rs_rmapi_os_map_register(gpu, offset, length, write_only, descriptor, &mut address)
        } {
            0 => Ok(address),
            error => Err(NvStatus(error)),
        }
    }
    fn unmap_register(&mut self, _: u32, _: u64) {}
    fn kernel_write(&mut self, _gpu: u32, pages: OsToken, offset: u64, bytes: &[u8]) -> NvStatus {
        NvStatus(unsafe { nv_rs_rmapi_os_kernel_write(pages, offset, bytes.as_ptr(), bytes.len()) })
    }
    fn page_dma(&mut self, gpu: u32, pages: OsToken, page_index: u64) -> Result<u64, NvStatus> {
        let mut dma = 0u64;
        // SAFETY: the out pointer is a live local; the caller holds the node mutex.
        match unsafe { nv_rs_rmapi_os_page_dma(gpu, pages, page_index, &mut dma) } {
            0 => Ok(dma),
            error => Err(NvStatus(error)),
        }
    }
}

// ---------------------------------------------------------------------------
// Issue #142 Phase 1: Rust-owned allocation/refcount/budget registry
// (replaces manual `list_head`, `alloc->users`, `alloc->freed`, and page
// budget globals in `kernel-open/nvidia/rmapi_node.c`).
//
// All entry points below are serialized by `nv_rs_rmapi_alloc_lock` in C.
// ---------------------------------------------------------------------------

static mut ALLOC_LEDGER: AllocLedger = AllocLedger::new();
static mut ALLOC_SLOTS: KernelVec<Option<AllocRecord>> = KernelVec::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_can_admit(
    count: u64,
    user_pinned: bool,
    pool_pages: u64,
    total_max: u64,
    mem_max: u64,
) -> bool {
    let ledger = unsafe { &*ptr::addr_of!(ALLOC_LEDGER) };
    ledger.can_admit(count, user_pinned, pool_pages, total_max, mem_max)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_insert(
    alloc_ptr: *mut c_void,
    count: u64,
    user_pinned: bool,
    out_token: *mut u64,
) -> bool {
    if alloc_ptr.is_null() || out_token.is_null() {
        return false;
    }
    let ledger = unsafe { &mut *ptr::addr_of_mut!(ALLOC_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(ALLOC_SLOTS) };
    if let Some(tok) = ledger.insert(slots.as_mut_slice(), alloc_ptr as usize, count, user_pinned) {
        unsafe { *out_token = tok };
        return true;
    }
    if slots.push(None).is_none() {
        return false;
    }
    if let Some(tok) = ledger.insert(slots.as_mut_slice(), alloc_ptr as usize, count, user_pinned) {
        unsafe { *out_token = tok };
        return true;
    }
    false
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_find(token: u64) -> *mut c_void {
    let ledger = unsafe { &*ptr::addr_of!(ALLOC_LEDGER) };
    let slots = unsafe { &*ptr::addr_of!(ALLOC_SLOTS) };
    ledger.find_live(slots.as_slice(), token) as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_retain(token: u64) -> *mut c_void {
    let ledger = unsafe { &*ptr::addr_of!(ALLOC_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(ALLOC_SLOTS) };
    ledger.retain_live(slots.as_mut_slice(), token) as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_mark_freed_and_put(
    token: u64,
    out_ptr: *mut *mut c_void,
) -> bool {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(ALLOC_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(ALLOC_SLOTS) };
    let res = ledger.mark_freed_and_put(slots.as_mut_slice(), token);
    if !out_ptr.is_null() {
        unsafe { *out_ptr = res.ptr as *mut c_void };
    }
    res.destroy
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_put_ptr(alloc_ptr: *mut c_void) -> bool {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(ALLOC_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(ALLOC_SLOTS) };
    ledger.put_ptr(slots.as_mut_slice(), alloc_ptr as usize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_total_pages() -> u64 {
    let ledger = unsafe { &*ptr::addr_of!(ALLOC_LEDGER) };
    ledger.total_pages()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_pop_any() -> *mut c_void {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(ALLOC_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(ALLOC_SLOTS) };
    ledger.pop_any(slots.as_mut_slice()) as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_alloc_reg_release_storage() {
    let slots = unsafe { &mut *ptr::addr_of_mut!(ALLOC_SLOTS) };
    slots.clear_and_free();
    let dma_slots = unsafe { &mut *ptr::addr_of_mut!(DMA_MAP_SLOTS) };
    dma_slots.clear_and_free();
    let file_maps = unsafe { &mut *ptr::addr_of_mut!(FILE_MAP_SLOTS) };
    file_maps.clear_and_free();
}

static mut DMA_MAP_SLOTS: KernelVec<Option<DmaMapRecord>> = KernelVec::new();
static mut FILE_MAP_SLOTS: KernelVec<Option<FileMappingRecord>> = KernelVec::new();
static mut GPU_SLOTS: GpuSlotLedger = GpuSlotLedger::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_dma_reg_find(
    alloc_ptr: *mut c_void,
    gpu_id: u32,
    dev_ptr: *mut c_void,
) -> *mut c_void {
    let slots = unsafe { &*ptr::addr_of!(DMA_MAP_SLOTS) };
    DmaMapLedger::find(slots.as_slice(), alloc_ptr as usize, gpu_id, dev_ptr as usize)
        as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_dma_reg_insert(
    alloc_ptr: *mut c_void,
    gpu_id: u32,
    dev_ptr: *mut c_void,
    dm_ptr: *mut c_void,
) -> bool {
    if alloc_ptr.is_null() || dev_ptr.is_null() || dm_ptr.is_null() {
        return false;
    }
    let slots = unsafe { &mut *ptr::addr_of_mut!(DMA_MAP_SLOTS) };
    if DmaMapLedger::find(
        slots.as_slice(),
        alloc_ptr as usize,
        gpu_id,
        dev_ptr as usize,
    ) != 0
    {
        return false;
    }
    if DmaMapLedger::insert(
        slots.as_mut_slice(),
        alloc_ptr as usize,
        gpu_id,
        dev_ptr as usize,
        dm_ptr as usize,
    ) {
        return true;
    }
    if slots.push(None).is_none() {
        return false;
    }
    DmaMapLedger::insert(
        slots.as_mut_slice(),
        alloc_ptr as usize,
        gpu_id,
        dev_ptr as usize,
        dm_ptr as usize,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_dma_reg_pop_for_alloc(alloc_ptr: *mut c_void) -> *mut c_void {
    let slots = unsafe { &mut *ptr::addr_of_mut!(DMA_MAP_SLOTS) };
    DmaMapLedger::pop_for_alloc(slots.as_mut_slice(), alloc_ptr as usize) as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_dma_reg_pop_for_dev(dev_ptr: *mut c_void) -> *mut c_void {
    let slots = unsafe { &mut *ptr::addr_of_mut!(DMA_MAP_SLOTS) };
    DmaMapLedger::pop_for_dev(slots.as_mut_slice(), dev_ptr as usize) as *mut c_void
}

fn insert_file_map(
    mut insert: impl FnMut(&mut [Option<FileMappingRecord>]) -> Result<(), bool>,
) -> i32 {
    let slots = unsafe { &mut *ptr::addr_of_mut!(FILE_MAP_SLOTS) };
    match insert(slots.as_mut_slice()) {
        Ok(()) => 0,
        Err(true) => 1,
        Err(false) => {
            if slots.push(None).is_none() {
                return -12;
            }
            match insert(slots.as_mut_slice()) {
                Ok(()) => 0,
                Err(true) => 1,
                Err(false) => -12,
            }
        }
    }
}

/// Inserts a system-memory file mapping context for `owner`.
/// Returns 0 on success, 1 if `owner` already has a mapping (`STATE_IN_USE`), or -12 on OOM.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_map_insert_alloc(
    owner: u64,
    alloc_ptr: *mut c_void,
    page_index: u64,
    protection: u32,
    caching: u32,
) -> i32 {
    insert_file_map(|slots| {
        FileMappingLedger::insert_alloc(
            slots,
            owner,
            alloc_ptr as usize,
            page_index,
            protection,
            caching,
        )
    })
}

/// Inserts a BAR0/BAR1 IO file mapping context for `owner`.
/// Returns 0 on success, 1 if `owner` already has a mapping (`STATE_IN_USE`), or -12 on OOM.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_map_insert_io(
    owner: u64,
    io_phys: u64,
    io_bytes: u64,
    protection: u32,
    caching: u32,
) -> i32 {
    insert_file_map(|slots| {
        FileMappingLedger::insert_io(slots, owner, io_phys, io_bytes, protection, caching)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_map_get(owner: u64, out: *mut FileMappingRecord) -> bool {
    let slots = unsafe { &*ptr::addr_of!(FILE_MAP_SLOTS) };
    match FileMappingLedger::get(slots.as_slice(), owner) {
        Some(rec) => {
            if !out.is_null() {
                unsafe { *out = rec };
            }
            true
        }
        None => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_map_remove(owner: u64) -> *mut c_void {
    let slots = unsafe { &mut *ptr::addr_of_mut!(FILE_MAP_SLOTS) };
    match FileMappingLedger::remove(slots.as_mut_slice(), owner) {
        Some(rec) if !rec.is_io => rec.alloc_ptr as *mut c_void,
        _ => ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_slot_activate(
    minor: u32,
    gpu_id: u32,
    bar0: u64,
    bar0_size: u64,
    bar1: u64,
    bar1_size: u64,
) -> u32 {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(GPU_SLOTS) };
    ledger
        .activate(minor as usize, gpu_id, bar0, bar0_size, bar1, bar1_size)
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_slot_deactivate(minor: u32) -> u32 {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(GPU_SLOTS) };
    ledger.deactivate(minor as usize).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_slot_is_live_gen(minor: u32, generation: u32) -> bool {
    let ledger = unsafe { &*ptr::addr_of!(GPU_SLOTS) };
    ledger.is_live_gen(minor as usize, generation)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_slot_set_numa(minor: u32, status: i32) -> bool {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(GPU_SLOTS) };
    ledger.set_numa_status(minor as usize, status)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_slot_validate_bar0(
    minor: u32,
    generation: u32,
    offset: u64,
    length: u64,
    out_phys: *mut u64,
) -> bool {
    let ledger = unsafe { &*ptr::addr_of!(GPU_SLOTS) };
    match ledger.validate_bar0_map(minor as usize, generation, offset, length) {
        Some(phys) => {
            if !out_phys.is_null() {
                unsafe { *out_phys = phys };
            }
            true
        }
        None => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_slot_validate_bar1(
    minor: u32,
    generation: u32,
    aligned_off: u64,
    aligned_len: u64,
    raw_off: u64,
    out_io_phys: *mut u64,
    out_user_addr: *mut u64,
) -> bool {
    let ledger = unsafe { &*ptr::addr_of!(GPU_SLOTS) };
    match ledger.validate_bar1_map(
        minor as usize,
        generation,
        aligned_off,
        aligned_len,
        raw_off,
    ) {
        Some((io_phys, user_addr)) => {
            if !out_io_phys.is_null() {
                unsafe { *out_io_phys = io_phys };
            }
            if !out_user_addr.is_null() {
                unsafe { *out_user_addr = user_addr };
            }
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Issue #142 Phase 2/3: Rust-owned system-memory page pool (`SysmemPagePool`)
// and UVM CPU-to-DMA mapping registry (`UvmCpuDmaLedger`).
//
// `SYSMEM_POOL*` is serialized by `nv_rs_sysmem_pool_lock` in `rmapi_node.c`;
// `SYSMEM_POOL_LEN` provides a lock-free atomic snapshot for budget checks.
// `UVM_CPU_DMA_SLOTS` is serialized by `nv_rs_uvm_cpu_dma_lock` in `uvm_node.c`.
// ---------------------------------------------------------------------------

static mut SYSMEM_POOL: SysmemPagePool = SysmemPagePool::new();
static mut SYSMEM_POOL_SLOTS: KernelVec<usize> = KernelVec::new();
static SYSMEM_POOL_LEN: AtomicU64 = AtomicU64::new(0);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_sysmem_pool_len() -> u64 {
    SYSMEM_POOL_LEN.load(Ordering::Acquire)
}

/// Pushes a `struct page *` into the Rust-owned page pool.
/// Returns `true` if pooled, or `false` on OOM / null pointer (caller should `__free_page`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_sysmem_pool_push(page: *mut c_void) -> bool {
    let page_addr = page as usize;
    if page_addr == 0 {
        return false;
    }
    let pool = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL_SLOTS) };
    match pool.push(slots.as_mut_slice(), page_addr) {
        Ok(()) => {
            SYSMEM_POOL_LEN.store(pool.len() as u64, Ordering::Release);
            true
        }
        Err(false) => false,
        Err(true) => {
            let cur_cap = slots.len();
            let new_cap = if cur_cap == 0 {
                64
            } else {
                match cur_cap.checked_mul(2) {
                    Some(c) => c,
                    None => return false,
                }
            };
            let Some(mut grown) = KernelVec::<usize>::new_zeroed(new_cap) else {
                return false;
            };
            if !pool.repack(slots.as_slice(), grown.as_mut_slice()) {
                grown.clear_and_free();
                return false;
            }
            slots.clear_and_free();
            *slots = grown;
            if pool.push(slots.as_mut_slice(), page_addr).is_ok() {
                SYSMEM_POOL_LEN.store(pool.len() as u64, Ordering::Release);
                true
            } else {
                false
            }
        }
    }
}

/// Pops the hottest (most recently pooled) `struct page *`, or NULL if empty.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_sysmem_pool_pop() -> *mut c_void {
    let pool = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL_SLOTS) };
    let page = pool.pop_hot(slots.as_mut_slice()).unwrap_or(0);
    SYSMEM_POOL_LEN.store(pool.len() as u64, Ordering::Release);
    page as *mut c_void
}

/// Evicts one coldest `struct page *` while pooled count exceeds `retain_pages`, or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_sysmem_pool_pop_for_trim(retain_pages: u64) -> *mut c_void {
    let pool = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL_SLOTS) };
    let retain = usize::try_from(retain_pages).unwrap_or(usize::MAX);
    let page = pool
        .pop_cold_for_trim(slots.as_mut_slice(), retain)
        .unwrap_or(0);
    SYSMEM_POOL_LEN.store(pool.len() as u64, Ordering::Release);
    page as *mut c_void
}

/// Frees the backing storage of the Rust-owned sysmem page pool on node exit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_sysmem_pool_release_storage() {
    let pool = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(SYSMEM_POOL_SLOTS) };
    pool.reset();
    slots.clear_and_free();
    SYSMEM_POOL_LEN.store(0, Ordering::Release);
}

static mut UVM_CPU_DMA_LEDGER: UvmCpuDmaLedger = UvmCpuDmaLedger::new();
static mut UVM_CPU_DMA_SLOTS: KernelVec<UvmCpuDmaSlot> = KernelVec::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_find(
    cpu_ptr: *mut c_void,
    gpu_id: u32,
    dma_out: *mut u64,
) -> bool {
    let ledger = unsafe { &*ptr::addr_of!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &*ptr::addr_of!(UVM_CPU_DMA_SLOTS) };
    match ledger.find(slots.as_slice(), cpu_ptr as usize, gpu_id) {
        Some(dma) => {
            if !dma_out.is_null() {
                unsafe { *dma_out = dma };
            }
            true
        }
        None => false,
    }
}

/// Inserts a UVM CPU-to-DMA mapping record in O(1) average time.
/// Returns:
/// - `0`: inserted
/// - `1`: `(cpu_ptr, gpu_id)` already mapped (`*existing_dma_out` populated)
/// - `-12` (`-ENOMEM`): backing slab allocation failed
/// - `-22` (`-EINVAL`): null pointer input
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_insert(
    cpu_ptr: *mut c_void,
    page: *mut c_void,
    gpu_id: u32,
    dev: *mut c_void,
    dma: u64,
    existing_dma_out: *mut u64,
) -> i32 {
    if cpu_ptr.is_null() || page.is_null() || dev.is_null() {
        return -22;
    }
    let rec = UvmCpuDmaRecord {
        cpu_ptr: cpu_ptr as usize,
        page: page as usize,
        gpu_id,
        dev: dev as usize,
        dma,
    };
    let ledger = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_SLOTS) };
    match ledger.insert_reusing(slots.as_mut_slice(), rec) {
        Ok(()) => 0,
        Err(Some(existing)) => {
            if !existing_dma_out.is_null() {
                unsafe { *existing_dma_out = existing };
            }
            1
        }
        Err(None) => {
            if slots.len() >= (u32::MAX as usize) {
                return -12;
            }
            let Some(idx) = slots.push(UvmCpuDmaSlot::new_pending(rec)) else {
                return -12;
            };
            if ledger.link_appended(slots.as_mut_slice(), idx) {
                0
            } else {
                -12
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_pop_cpu(
    cpu_ptr: *mut c_void,
    out: *mut UvmCpuDmaRecord,
) -> bool {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_SLOTS) };
    match ledger.pop_for_cpu(slots.as_mut_slice(), cpu_ptr as usize) {
        Some(rec) => {
            if !out.is_null() {
                unsafe { *out = rec };
            }
            true
        }
        None => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_detach_dev(dev: *mut c_void) -> u32 {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_SLOTS) };
    ledger.detach_for_dev(slots.as_mut_slice(), dev as usize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_pop_detached(
    head: *mut u32,
    out: *mut UvmCpuDmaRecord,
) -> bool {
    if head.is_null() {
        return false;
    }
    let ledger = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_SLOTS) };
    let mut cur = unsafe { *head };
    let res = ledger.pop_detached(slots.as_mut_slice(), &mut cur);
    unsafe { *head = cur };
    match res {
        Some(rec) => {
            if !out.is_null() {
                unsafe { *out = rec };
            }
            true
        }
        None => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_pop_any(out: *mut UvmCpuDmaRecord) -> bool {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_SLOTS) };
    match ledger.pop_any(slots.as_mut_slice()) {
        Some(rec) => {
            if !out.is_null() {
                unsafe { *out = rec };
            }
            true
        }
        None => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_uvm_dma_release_storage() {
    let ledger = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_LEDGER) };
    let slots = unsafe { &mut *ptr::addr_of_mut!(UVM_CPU_DMA_SLOTS) };
    ledger.reset();
    slots.clear_and_free();
}
