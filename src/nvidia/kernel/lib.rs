//! Copied-buffer FFI for the isolated nvidia-rsctl control device.
#![cfg_attr(not(feature = "host"), no_std)]
mod acr_bringup;
mod adapter_start;
mod bar1_bringup;
mod bar1_dynamic_hw;
mod bar2_io;
#[allow(dead_code)]
mod bar2_tables;
#[allow(dead_code)]
mod clock;
#[allow(dead_code)]
mod clock_store;
#[cfg(feature = "codegen_audit")]
mod codegen_audit;
#[allow(dead_code)]
mod device_software;
#[cfg(not(nv_rs_edu_guest))]
mod devinit_bringup;
#[allow(dead_code)]
mod dma;
#[allow(dead_code)]
mod fault_bar2;
#[allow(dead_code)]
mod fault_owner;
#[allow(dead_code)]
mod fault_ring;
#[allow(dead_code)]
mod fault_thread;
#[allow(dead_code)]
mod fifo;
mod fifo_bringup;
#[allow(dead_code)]
mod fifo_ids;
#[allow(dead_code)]
mod fifo_init;
#[allow(dead_code)]
mod fifo_memory;
#[allow(dead_code)]
mod fifo_methods;
#[allow(dead_code)]
mod fifo_ramfc;
#[allow(dead_code)]
mod fifo_reset;
#[allow(dead_code)]
mod firmware;
mod firmware_pack;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_events;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_gsp;
#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
mod ga10x_kchan;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_mem;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_objects;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_scrub;
#[allow(dead_code)]
mod gpu;
#[allow(dead_code)]
mod gpu_registry;
mod gr_bringup;
mod gsp_bringup;
#[cfg(not(nv_rs_edu_guest))]
mod gsp_route;
#[allow(dead_code)]
mod gv11b_platform;
#[allow(dead_code)]
mod hypervisor;
#[allow(dead_code)]
mod instance;
#[allow(dead_code)]
mod irq;
mod kernel_vec;
#[allow(dead_code)]
mod lsf_image;
#[allow(dead_code)]
mod mmu_init;
#[allow(dead_code)]
mod modeset_ffi;
#[allow(dead_code)]
mod nano_timer;
#[allow(dead_code)]
mod native_channel;
#[allow(dead_code)]
mod native_program;
mod nvdec_bringup;
#[allow(dead_code)]
mod page_tables;
#[allow(dead_code)]
mod pci;
#[allow(dead_code)]
mod pf_software;
mod pmu_bringup;
mod protocol;
#[allow(dead_code)]
mod registry;
#[allow(dead_code)]
mod rm_device_controls;
#[allow(dead_code)]
mod rm_devices;
mod rmapi_engine;
mod rmapi_node;
#[allow(dead_code)]
mod rom;
#[allow(dead_code)]
mod rom_acquire;
#[allow(dead_code)]
mod rom_cache;
#[allow(dead_code)]
mod rom_fw;
#[allow(dead_code)]
mod rom_source;
#[allow(dead_code)]
mod runtime_threads;
#[allow(dead_code)]
mod scheduling;
#[allow(dead_code)]
mod shared_bar2;
#[allow(dead_code)]
mod small_vm;
#[allow(dead_code)]
mod software_manager;
#[allow(dead_code)]
mod system_memory;
mod system_memory_ffi;
#[allow(dead_code)]
mod system_os;
#[allow(dead_code)]
mod system_platform;
#[allow(dead_code)]
mod thread;
#[allow(dead_code)]
mod thread_state;
#[allow(dead_code)]
mod timeout_runtime;
#[allow(dead_code)]
mod timer;
#[allow(dead_code)]
mod timer_event;
#[allow(dead_code)]
mod uvm_interface_ffi;
mod uvm_node;
#[allow(dead_code)]
mod vram;
#[allow(dead_code)]
mod wpr_shadow;
use core::{mem, ptr, slice};
use protocol::{Device, File};
#[cfg(not(feature = "host"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("ud2", options(noreturn, nostack))
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("brk #0", options(noreturn, nostack))
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    loop {}
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_protocol_version() -> u32 {
    2
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_capabilities() -> u64 {
    0
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_device_size() -> usize {
    mem::size_of::<Device>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_file_size() -> usize {
    mem::size_of::<File>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_state_align() -> usize {
    mem::align_of::<Device>().max(mem::align_of::<File>())
}
fn valid<T>(p: *mut T) -> bool {
    !p.is_null() && (p as usize).is_multiple_of(mem::align_of::<T>())
}
// C provides valid exclusive storage and holds device/file mutexes. No wire
// user pointer is dereferenced in the Rust layer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_device_init(p: *mut Device) -> i32 {
    unsafe {
        if !valid(p) {
            return -22;
        }
        // Device is an EventTable made of zero-valid numeric/bool fields. Do not add
        // non-zero-valid variants here without changing this in-place initialization.
        for i in 0..mem::size_of::<Device>() {
            ptr::write_volatile(p.cast::<u8>().add(i), 0);
        }
        0
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_open(d: *mut Device, f: *mut File) -> i32 {
    unsafe {
        if !valid(d) || !valid(f) {
            return -22;
        }
        match (&mut *d).open_handle() {
            Ok(handle) => {
                // Static valid template copied as MaybeUninit bytes preserves padding and
                // avoids large automatic File temporaries/GOT memcpy calls in kernel code.
                let src = ptr::addr_of!(protocol::EMPTY_FILE).cast::<mem::MaybeUninit<u8>>();
                let dst = f.cast::<mem::MaybeUninit<u8>>();
                for i in 0..mem::size_of::<File>() {
                    ptr::write_volatile(dst.add(i), ptr::read_volatile(src.add(i)));
                }
                ptr::write(ptr::addr_of_mut!((*f).handle), Some(handle));
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_close(d: *mut Device, f: *mut File) -> i32 {
    unsafe {
        if !valid(d) || !valid(f) {
            return -22;
        }
        (&mut *d).close(&mut *f)
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_ioctl(
    d: *mut Device,
    f: *mut File,
    command: u32,
    data: *mut u8,
    length: usize,
) -> i32 {
    unsafe {
        if !valid(d) || !valid(f) || data.is_null() || length > protocol::OUTER_MAX {
            return -22;
        }
        (&mut *d).ioctl(&mut *f, command, slice::from_raw_parts_mut(data, length))
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_event_selftest() -> i32 {
    use nv_rs_core::events::{EventError, EventTable};
    let mut t = EventTable::<2, 1>::new();
    let Ok(f) = t.open_file() else { return -22 };
    let Ok(e) = t.allocate(f, 7, 9) else {
        return -22;
    };
    let Ok(p) = t.begin_post(e) else { return -22 };
    if t.close_file(f) != Err(EventError::Busy) {
        return -22;
    }
    if t.finish_post(p).is_err() {
        return -22;
    }
    if t.event_state(e) != Err(EventError::Stale) {
        return -22;
    }
    if t.close_file(f).is_err() {
        return -22;
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nested_plan(
    command: u32,
    data: *const u8,
    length: usize,
    pointer: *mut u64,
    size: *mut usize,
) -> i32 {
    unsafe {
        if data.is_null() || !valid(pointer) || !valid(size) || length > protocol::OUTER_MAX {
            return -22;
        }
        match protocol::nested_plan(command, slice::from_raw_parts(data, length)) {
            Ok((address, bytes)) => {
                ptr::write(pointer, address);
                ptr::write(size, bytes);
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rm_ioctl(
    d: *mut Device,
    f: *mut File,
    command: u32,
    data: *mut u8,
    length: usize,
    nested: *mut u8,
    nested_length: usize,
) -> i32 {
    unsafe {
        if !valid(d)
            || !valid(f)
            || data.is_null()
            || length > protocol::OUTER_MAX
            || nested_length > isize::MAX as usize
        {
            return -22;
        }
        let params = if nested_length == 0 {
            None
        } else {
            if nested.is_null() {
                return -22;
            }
            Some(slice::from_raw_parts_mut(nested, nested_length))
        };
        (&mut *d).rm_ioctl(
            &mut *f,
            command,
            slice::from_raw_parts_mut(data, length),
            params,
        )
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rm_preflight(
    d: *mut Device,
    f: *mut File,
    command: u32,
    data: *mut u8,
    length: usize,
) -> i32 {
    unsafe {
        if !valid(d) || !valid(f) || data.is_null() || length > protocol::OUTER_MAX {
            return -22;
        }
        (&mut *d).rm_preflight(&mut *f, command, slice::from_raw_parts_mut(data, length))
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nested_copy_error(
    command: u32,
    data: *mut u8,
    length: usize,
    output: bool,
) -> i32 {
    unsafe {
        if data.is_null() || length > protocol::OUTER_MAX {
            return -22;
        }
        protocol::nested_copy_error(command, slice::from_raw_parts_mut(data, length), output)
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_pci_admitted(
    class: u8,
    subclass: u32,
    vendor: u16,
    device: u16,
    subvendor: u16,
    subdevice: u16,
) -> bool {
    nv_rs_core::hardware::pci_admitted(class, subclass, vendor, device, subvendor, subdevice)
}

/// CPU manager startup precedes PCI registration; shutdown follows all owner
/// queues. Failed shutdown retains its resources and must prevent module unload.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_software_manager_init() -> i32 {
    hypervisor::BuildProduct::current()
        .map_err(|_| -95)
        .and_then(|product| {
            let hypervisor_type =
                nv_rs_core::hypervisor::detect_current_x86(product.is_vgx_hyper());
            software_manager::initialize(hypervisor_type)
        })
        .and_then(|()| runtime_threads::initialize())
        .map_or_else(|error| error, |()| 0)
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_software_manager_shutdown() -> i32 {
    runtime_threads::shutdown()
        .and_then(|()| software_manager::shutdown())
        .map_or_else(|error| error, |()| 0)
}
/// # Safety
/// Caller owns a live managed GPU base and invokes the actual software adapter
/// factory boundary, not PCI preparation. Physical HAL/access-policy admission
/// is held by the parent RM procedure. This constructs CPU state only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_software_prepare(storage: *mut gpu::KernelGpu) -> i32 {
    unsafe {
        let lease = match gpu::GpuLease::acquire_pinned(storage) {
            Ok(lease) => lease,
            Err(error) => return error,
        };
        let mut guard = match lease.lock_register_io() {
            Ok(guard) => guard,
            Err(error) => return error,
        };
        guard
            .with_power(|guard| {
                device_software::prepare(&lease, guard).map_err(|error| error.kernel)?;
                adapter_start::configure_timeout(
                    &lease,
                    guard,
                    nv_rs_gpu_software_prepare as *const () as u64,
                )
            })
            .and_then(|result| result)
            .map_or_else(|error| error, |()| 0)
    }
}

/// Polls live GSP-RM telemetry for `/sys/class/hwmon` on an active GA10x+ GPU.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_hwmon_poll(
    gpu_id: u32,
    out: *mut nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::hwmon_poll(gpu_id, out)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, out);
        -19
    }
}

/// Polls live core logic voltage (mV) for `/sys/class/hwmon` (`in0_input`) on a GMCAPI GSP-RM GPU.
/// Caller must hold `nv_rs_rmapi_node_lock` (acquired non-blockingly via `nv_rs_rmapi_node_trylock`).
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_hwmon_poll_volt(gpu_id: u32, volt_mv_out: *mut u32) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::hwmon_poll_volt(gpu_id, volt_mv_out)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, volt_mv_out);
        -19
    }
}

/// Retries pending static thermal limit discovery (`temp1_max`/`temp1_crit`) on a GMCAPI GSP-RM
/// GPU after RUSD attachment if boot discovery hit a transient RPC failure.
/// Caller must hold `nv_rs_rmapi_node_lock` (acquired non-blockingly via `nv_rs_rmapi_node_trylock`).
/// Returns `0` once limits are settled (ready or permanently unsupported), `1` if still pending,
/// or `-ENODEV` (`-19`) if the GPU/transport is unavailable.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_hwmon_retry_limits(gpu_id: u32) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::hwmon_retry_limits(gpu_id)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gpu_id;
        -19
    }
}

/// Clears the kernel `POLL_HWMON` RUSD request on a GMCAPI GPU when `hwmon_poll_ms` is switched
/// to `0`, reconciling the firmware polling mask while preserving client-owned RUSD masks.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_hwmon_disarm_rusd(gpu_id: u32) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::hwmon_disarm_rusd(gpu_id)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gpu_id;
        -19
    }
}

/// Lock-free seqlock reader decoding a 615/620/621 DMA-coherent `NV00DE_SHARED_DATA` buffer
/// into an `HwmonSample` without holding `nv_rs_rmapi_node_lock` or issuing any GSP RPC.
///
/// When non-null, `out_stamps` must point to writable storage for `RUSD_LIVE_STAMP_COUNT` (11)
/// aligned `u64` entries receiving per-channel producer `lastModifiedTimestamp` values;
/// `out_power_src` receives the selected power source tag and `out_power_cap_ts` receives the
/// `powerLimitGpu` producer timestamp when non-null.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_hwmon_read_rusd_620(
    kaddr: *const core::ffi::c_void,
    len: u32,
    out: *mut nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
    out_stamps: *mut u64,
    out_power_src: *mut u8,
    out_power_cap_ts: *mut u64,
) -> i32 {
    use nv_rs_core::gpu::hwmon_telemetry::{
        decode_rusd_620_hwmon_sample_with_stamps, RUSD_LIVE_STAMP_COUNT,
    };
    use nv_rs_core::rmapi::rusd::SHARED_DATA_BYTES_620;

    let base = kaddr as usize;
    let limit = len as usize;
    if kaddr.is_null()
        || !valid(out)
        || (base & 7) != 0
        || limit < SHARED_DATA_BYTES_620
        || (!out_stamps.is_null() && !valid(out_stamps))
        || (!out_power_src.is_null() && !valid(out_power_src))
        || (!out_power_cap_ts.is_null() && !valid(out_power_cap_ts))
    {
        return -22; // -EINVAL
    }
    let (sample, stamps, power_src, power_cap_ts) = decode_rusd_620_hwmon_sample_with_stamps(|off| {
        if off > limit - 8 || (off & 7) != 0 {
            return 0;
        }
        // SAFETY: `kaddr` is an 8-byte-aligned kernel virtual mapping of at least `len` bytes
        // protected by leaf mutex `slot->rusd_lock` (drained by `nv_rs_hwmon_detach_rusd`
        // before RUSD teardown); volatile load is required because GSP-RM writes concurrently.
        unsafe { core::ptr::read_volatile((base + off) as *const u64) }
    });
    // SAFETY: `out` passed `valid(out)` above (non-null and properly aligned for `HwmonSample`).
    unsafe { core::ptr::write(out, sample) };
    if !out_stamps.is_null() {
        for (i, &ts) in stamps.iter().enumerate().take(RUSD_LIVE_STAMP_COUNT) {
            // SAFETY: caller provides `RUSD_LIVE_STAMP_COUNT` (11) aligned `u64` entries when non-null.
            unsafe { core::ptr::write(out_stamps.add(i), ts) };
        }
    }
    if !out_power_src.is_null() {
        // SAFETY: `out_power_src` passed `valid(out_power_src)` above.
        unsafe { core::ptr::write(out_power_src, power_src) };
    }
    if !out_power_cap_ts.is_null() {
        // SAFETY: `out_power_cap_ts` passed `valid(out_power_cap_ts)` above.
        unsafe { core::ptr::write(out_power_cap_ts, power_cap_ts) };
    }
    0
}

/// Applies AC/battery power-source state (`0x2080_205b`) on an active GA10x+ GPU.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_set_power_source(
    gpu_id: u32,
    on_battery: u32,
    out_aux_state: *mut u32,
    out_has_aux: *mut bool,
) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::set_power_source(gpu_id, on_battery, out_aux_state, out_has_aux)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, on_battery, out_aux_state, out_has_aux);
        -19
    }
}

/// Applies ACPI D-notifier aux power state (`0x2080_2092`) on an active GA10x+ GPU.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_set_aux_power_state(
    gpu_id: u32,
    aux_state: u32,
    out_aux_state: *mut u32,
    out_has_aux: *mut bool,
) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::set_aux_power_state(gpu_id, aux_state, out_aux_state, out_has_aux)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, aux_state, out_aux_state, out_has_aux);
        -19
    }
}

/// Synchronizes live sysfs GSP-RM clock offsets and GPC clock ceiling onto all active GA10x+ GPUs.
/// Returns `true` when every active GPU settled cleanly, or `false` if a bounded retry is needed.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_sync_clock_overrides() -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::sync_clock_overrides()
    }
    #[cfg(nv_rs_edu_guest)]
    {
        true
    }
}

/// Synchronizes live sysfs opt-in laptop TGP target onto all active mobile GA10x+ GPUs.
/// Returns `0` when settled, `1` when bounded apply retries remain, `2` for a fresh apply retry
/// that resets apply backoff after a clean restore, or `3` when an unconfirmed rollback/restore
/// still requires retrying until confirmed.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_sync_laptop_tgp_overrides() -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::sync_laptop_tgp_overrides()
    }
    #[cfg(nv_rs_edu_guest)]
    {
        0
    }
}

#[cfg(test)]
mod hwmon_rusd_ffi_tests {
    use super::nv_rs_hwmon_read_rusd_620;
    use core::ffi::c_void;
    use nv_rs_core::gpu::hwmon_telemetry::{
        HwmonSample, VALID_GPC_CLK, VALID_GPU_UTIL, VALID_MEM_CLK, VALID_MEM_UTIL, VALID_POWER,
        VALID_POWER_CAP, VALID_PSTATE, VALID_TEMP,
    };
    use nv_rs_core::rmapi::rusd::{
        OFF_620_AVG_POWER_USAGE, OFF_620_CLK_PUBLIC_DOMAIN_INFOS, OFF_620_PERF_CURRENT_PSTATE,
        OFF_620_PERF_DEV_UTIL, OFF_620_POWER_LIMIT_GPU, OFF_620_TEMP_GPU,
        SHARED_DATA_BYTES_620,
    };

    fn write_u32(buf: &mut [u64], byte_off: usize, value: u32) {
        let idx = byte_off / 8;
        let shift = (byte_off % 8) * 8;
        let mask = !(0xffff_ffffu64 << shift);
        buf[idx] = (buf[idx] & mask) | ((value as u64) << shift);
    }

    fn write_u64(buf: &mut [u64], byte_off: usize, value: u64) {
        buf[byte_off / 8] = value;
    }

    #[test]
    fn hwmon_read_rusd_620_validates_args_and_decodes_aligned_buffer() {
        let mut out = HwmonSample::default();
        let mut stamps = [0u64; nv_rs_core::gpu::hwmon_telemetry::RUSD_LIVE_STAMP_COUNT];
        let mut power_src = 0xffu8;
        let mut power_cap_ts = 0xffffu64;
        let mut buf = [0u64; SHARED_DATA_BYTES_620 / 8];
        let ptr = buf.as_ptr() as *const c_void;

        assert_eq!(
            nv_rs_hwmon_read_rusd_620(
                core::ptr::null(),
                SHARED_DATA_BYTES_620 as u32,
                &mut out,
                stamps.as_mut_ptr(),
                &mut power_src,
                &mut power_cap_ts,
            ),
            -22
        );
        assert_eq!(
            nv_rs_hwmon_read_rusd_620(
                ptr,
                SHARED_DATA_BYTES_620 as u32,
                core::ptr::null_mut(),
                stamps.as_mut_ptr(),
                &mut power_src,
                &mut power_cap_ts,
            ),
            -22
        );
        assert_eq!(
            nv_rs_hwmon_read_rusd_620(
                // SAFETY: `buf` is at least 3,184 bytes long, so offsetting by 4 bytes stays in-bounds.
                unsafe { (ptr as *const u8).add(4) as *const c_void },
                SHARED_DATA_BYTES_620 as u32,
                &mut out,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            ),
            -22
        );
        assert_eq!(
            nv_rs_hwmon_read_rusd_620(
                ptr,
                (SHARED_DATA_BYTES_620 - 8) as u32,
                &mut out,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            ),
            -22
        );

        // Zeroed buffer: succeeds with valid_mask == 0 and zero producer stamps so sysfs reports -ENODATA.
        assert_eq!(
            nv_rs_hwmon_read_rusd_620(
                ptr,
                SHARED_DATA_BYTES_620 as u32,
                &mut out,
                stamps.as_mut_ptr(),
                &mut power_src,
                &mut power_cap_ts,
            ),
            0
        );
        assert_eq!(out.valid_mask, 0);
        assert_eq!(
            stamps,
            [0u64; nv_rs_core::gpu::hwmon_telemetry::RUSD_LIVE_STAMP_COUNT]
        );
        assert_eq!(power_src, nv_rs_core::gpu::hwmon_telemetry::RUSD_POWER_SRC_NONE);
        assert_eq!(power_cap_ts, 0);

        // Populate all 8 live RUSD channels with distinct committed sequence numbers / timestamps.
        write_u64(&mut buf, OFF_620_TEMP_GPU, 102);
        write_u32(&mut buf, OFF_620_TEMP_GPU + 8, (48u32 << 8) + 128); // 48.5 C
        write_u64(&mut buf, OFF_620_AVG_POWER_USAGE, 204);
        write_u32(&mut buf, OFF_620_AVG_POWER_USAGE + 8, 125_000); // 125 W
        write_u64(&mut buf, OFF_620_POWER_LIMIT_GPU, 206);
        write_u32(&mut buf, OFF_620_POWER_LIMIT_GPU + 12, 450_000); // 450 W
        write_u64(&mut buf, OFF_620_CLK_PUBLIC_DOMAIN_INFOS, 306);
        write_u32(&mut buf, OFF_620_CLK_PUBLIC_DOMAIN_INFOS + 12, 2_520_000); // 2520 MHz
        write_u32(&mut buf, OFF_620_CLK_PUBLIC_DOMAIN_INFOS + 20, 10_501_000); // 10501 MHz
        write_u64(&mut buf, OFF_620_PERF_DEV_UTIL, 408);
        write_u32(&mut buf, OFF_620_PERF_DEV_UTIL + 8, 37);
        write_u32(&mut buf, OFF_620_PERF_DEV_UTIL + 12, 19);
        write_u64(&mut buf, OFF_620_PERF_CURRENT_PSTATE, 510);
        write_u32(&mut buf, OFF_620_PERF_CURRENT_PSTATE + 8, 1 << 8); // P8

        assert_eq!(
            nv_rs_hwmon_read_rusd_620(
                buf.as_ptr() as *const c_void,
                SHARED_DATA_BYTES_620 as u32,
                &mut out,
                stamps.as_mut_ptr(),
                &mut power_src,
                &mut power_cap_ts,
            ),
            0
        );
        assert_eq!(
            out.valid_mask,
            VALID_TEMP
                | VALID_POWER
                | VALID_POWER_CAP
                | VALID_GPC_CLK
                | VALID_MEM_CLK
                | VALID_GPU_UTIL
                | VALID_MEM_UTIL
                | VALID_PSTATE
        );
        assert_eq!(out.temp_mc, 48_500);
        assert_eq!(out.power_uw, 125_000_000);
        assert_eq!(out.power_cap_uw, 450_000_000);
        assert_eq!(out.gpc_mhz, 2_520);
        assert_eq!(out.mem_mhz, 10_501);
        assert_eq!(out.gpu_util_pct, 37);
        assert_eq!(out.mem_util_pct, 19);
        assert_eq!(out.pstate, 8);
        assert_eq!(stamps, [102, 0, 0, 204, 0, 306, 306, 408, 408, 510, 0]);
        assert_eq!(power_src, nv_rs_core::gpu::hwmon_telemetry::RUSD_POWER_SRC_AVG);
        assert_eq!(power_cap_ts, 206);
    }
}
