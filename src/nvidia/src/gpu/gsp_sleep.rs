//! What GSP-RM needs to save its state for a system sleep and to go on from it, for the 580 GSP ABI.
//!
//! Stock (610.57.04 open sources): `kgspPrepareSuspendResumeData_TU102` makes the save area and its metadata,
//! `_fbsrInitGsp` tells GSP-RM where they are, `UNLOADING_GUEST_DRIVER` with `bInPMTransition` saves WPR2 there, and the
//! resume boots with the metadata in place of `GspFwWprMeta` (`kgspSetupGspFmcArgs_GH100`).
use crate::le;

pub const SR_META_MAGIC: u64 = 0x8a3b_b9e6_c6c3_9d93;
pub const SR_META_REVISION: u64 = 2;
/// `sizeof(GspFwSRMeta)`, the same as `sizeof(GspFwWprMeta)`.
pub const SR_META_BYTES: usize = 256;
const SR_META_FLAGS: usize = 0xa0;

/// `NV2080_CTRL_CMD_INTERNAL_FBSR_INIT`.
pub const CMD_FBSR_INIT: u32 = 0x2080_0ac2;
pub const FBSR_INIT_BYTES: usize = 24;

/// `NV0080_CTRL_CMD_FB_GET_COMPBIT_STORE_INFO`.
pub const CMD_COMPBIT_STORE_INFO: u32 = 0x0080_1306;
/// Room for its parameters in every release.
pub const COMPBIT_STORE_MAX_BYTES: usize = 128;
/// `cbcRegionSize`, which the GMCAPI releases added at the end.
const COMPBIT_STORE_REGION_SIZE: usize = 80;

/// The parameter size of [`CMD_COMPBIT_STORE_INFO`] in the release in effect: GSP-RM refuses any other.
pub fn compbit_store_bytes(gmc: bool) -> Option<usize> {
    use crate::rmapi::{abi::Abi, server};
    let abi = if gmc { Abi::Gmc } else { Abi::R580 };
    server::control_info_in(abi, CMD_COMPBIT_STORE_INFO).map(|m| m.param_size as usize)
}

/// The bytes that stock saves for the store (`memmgrStateLoad`): `cbcRegionSize`, before GMCAPI `Size`.
pub fn compbit_store_size(params: &[u8]) -> u64 {
    if params.len() > COMPBIT_STORE_REGION_SIZE {
        le::u64(params, COMPBIT_STORE_REGION_SIZE)
    } else {
        le::u64(params, 0)
    }
}

/// `NV2080_CTRL_GPU_SET_POWER_STATE_GPU_LEVEL_3` for a suspend, `_7` for a hibernation.
const fn level(hibernate: bool) -> u32 {
    if hibernate {
        7
    } else {
        3
    }
}

/// `GPU_STATE_FLAGS_PM_SUSPEND` and `GPU_STATE_FLAGS_PM_HIBERNATE`, the flags of a resume (`gpuResumeFromStandby`,
/// `gpuResumeFromHibernate`).
const fn resume_flags(hibernate: bool) -> u32 {
    if hibernate {
        1 << 4
    } else {
        1 << 3
    }
}

/// `GSP_SR_INIT_ARGUMENTS` in the 580 `GSP_ARGUMENTS_CACHED`, after the 0x20 bytes of the queue arguments.
const RM_ARGS_SR: usize = 0x20;

/// `_kgspSetFwWprLayoutOffset`: on GH100 and later the boot firmware chooses these offsets, and GSP-RM reports them in
/// its static info (`fwWprLayoutOffset`). The driver's copy of `GspFwWprMeta` has zeros there until then.
pub fn set_layout_offsets(wpr_meta: &mut [u8], non_wpr_heap: u64, frts: u64) {
    le::set::u64(wpr_meta, 0x60, non_wpr_heap);
    le::set::u64(wpr_meta, 0x98, frts);
}

/// Bytes from the end of the non-WPR heap to the end of FRTS: what GSP-RM saves. `None` when the offsets were not set
/// ([`set_layout_offsets`]) or do not make sense.
pub fn save_area_bytes(wpr_meta: &[u8]) -> Option<u64> {
    let page = wpr_meta.get(..SR_META_BYTES)?;
    let at = |offset: usize| le::u64(page, offset);
    let (heap, heap_size, frts, frts_size) = (at(0x60), at(0x68), at(0x98), at(0xa0));
    if heap == 0 || frts == 0 || frts_size == 0 {
        return None;
    }
    let bytes = frts
        .checked_add(frts_size)?
        .checked_sub(heap.checked_add(heap_size)?)?;
    (bytes != 0 && bytes.is_multiple_of(4096)).then_some(bytes)
}

/// Bytes of GSP-RM's own video memory: from `kernel_end`, where the kernel side's ends, to the end of the non-WPR
/// heap, and the VGA workspace (`memmgrStateLoad`'s `hGspHeapSysMemHandle`). `None` as in [`save_area_bytes`].
pub fn heap_bytes(wpr_meta: &[u8], kernel_end: u64) -> Option<u64> {
    let page = wpr_meta.get(..SR_META_BYTES)?;
    let end = le::u64(page, 0x60).checked_add(le::u64(page, 0x68))?;
    let bytes = end
        .checked_sub(kernel_end)?
        .checked_add(le::u64(page, 0xc0))?;
    (kernel_end != 0 && bytes != 0 && bytes < 1 << 30 && bytes.is_multiple_of(4096))
        .then_some(bytes)
}

/// Writes `GspFwSRMeta`: `radix3` is the table of the save area, `flags` those of `GspFwWprMeta`.
pub fn write_sr_meta(out: &mut [u8; SR_META_BYTES], radix3: u64, bytes: u64, flags: u8) {
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(0); // no `memset` call in the kernel object
    }
    le::set::u64(out, 0x00, SR_META_MAGIC);
    le::set::u64(out, 0x08, SR_META_REVISION);
    le::set::u64(out, 0x10, radix3);
    le::set::u64(out, 0x18, bytes);
    le::set::u32(out, SR_META_FLAGS, u32::from(flags));
}

/// `NV2080_CTRL_INTERNAL_FBSR_INIT_PARAMS`: `memory` is the system memory object that video memory is copied to.
pub fn fbsr_init_params(
    client: u32,
    memory: u32,
    power_off: bool,
    sr_meta: u64,
) -> [u8; FBSR_INIT_BYTES] {
    let mut out = [0; FBSR_INIT_BYTES];
    le::set::u32(&mut out, 0, client);
    le::set::u32(&mut out, 4, memory);
    out[8] = u8::from(power_off);
    le::set::u64(&mut out, 16, sr_meta);
    out
}

/// `rpc_unloading_guest_driver_v1F_07` for a sleep: `bInPMTransition` 1, `bGc6Entering` 0, `newLevel`.
pub fn unload_for_sleep(hibernate: bool) -> [u8; 8] {
    let mut out = [1, 0, 0, 0, 0, 0, 0, 0];
    le::set::u32(&mut out, 4, level(hibernate));
    out
}

/// Turns the arguments of a normal boot into those of a resume (`kgspPopulateGspRmInitArgs`).
pub fn set_resume_args(rm_args: &mut [u8], hibernate: bool) {
    le::set::u32(rm_args, RM_ARGS_SR, level(hibernate));
    le::set::u32(rm_args, RM_ARGS_SR + 4, resume_flags(hibernate));
    le::set::array(rm_args, RM_ARGS_SR + 8, [1u8]);
}

/// The bytes of the arguments that the two functions below may change, from the start of the page.
pub const RM_ARGS_BYTES: usize = 0x60;

/// [`set_resume_args`] for `GSP_ARGUMENTS_CACHED` of the GMCAPI releases (620.85.02 `kgspPopulateGspRmInitArgs_IMPL`
/// with `pGspInitArgs`): the PM transition is the only flag, so the stack is not in DMEM as on a normal boot.
pub fn set_resume_args_gmc(rm_args: &mut [u8], hibernate: bool) {
    use crate::gpu::gsp_gmc::rm_args as at;
    le::set::u64(rm_args, at::flags(), at::flag_in_pm_transition());
    le::set::u32(rm_args, at::sr_init(), level(hibernate));
    le::set::u32(rm_args, at::sr_init() + 4, resume_flags(hibernate));
}

/// `GmcApiGspSuspendParams.flags` for a sleep: `PM_TRANSITION`, and `HIBERNATE` for a hibernation.
pub const fn gmc_suspend_flags(hibernate: bool) -> u64 {
    if hibernate {
        1 | 1 << 2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wpr_meta(heap: u64, heap_size: u64, frts: u64, frts_size: u64) -> [u8; 256] {
        let mut page = [0; 256];
        for (offset, value) in [
            (0x60, heap),
            (0x68, heap_size),
            (0x98, frts),
            (0xa0, frts_size),
        ] {
            le::set::u64(&mut page, offset, value);
        }
        page
    }

    #[test]
    fn the_save_area_is_wpr2_up_to_the_end_of_frts() {
        let page = wpr_meta(0x3_e000_0000, 0x22_0000, 0x3_f000_0000, 0x10_0000);
        assert_eq!(
            save_area_bytes(&page),
            Some(0x1000_0000 + 0x10_0000 - 0x22_0000)
        );
        assert_eq!(
            save_area_bytes(&wpr_meta(0, 0x22_0000, 0, 0x10_0000)),
            None,
            "not filled in"
        );
        assert_eq!(
            save_area_bytes(&wpr_meta(0x9000, 0x1000, 0x1000, 0x1000)),
            None,
            "FRTS below the heap"
        );
        assert_eq!(
            save_area_bytes(&wpr_meta(u64::MAX, 0x1000, 0x1000, 0x1000)),
            None,
            "overflow"
        );
        assert_eq!(save_area_bytes(&page[..100]), None);
    }

    #[test]
    fn the_heap_area_ends_with_the_non_wpr_heap() {
        let mut page = wpr_meta(0x3_e600_0000, 0x22_0000, 0x3_f000_0000, 0x10_0000);
        le::set::u64(&mut page, 0xc0, 0x2_0000);
        assert_eq!(
            heap_bytes(&page, 0x3_e5f2_0000),
            Some(0xe_0000 + 0x22_0000 + 0x2_0000)
        );
        assert_eq!(
            heap_bytes(&page, 0x3_f000_0000),
            None,
            "the kernel side's memory ends above it"
        );
        assert_eq!(heap_bytes(&page, 0), None);
    }

    #[test]
    fn the_offsets_come_from_the_static_info() {
        let mut page = wpr_meta(0, 0x22_0000, 0, 0x10_0000);
        assert_eq!(save_area_bytes(&page), None);
        set_layout_offsets(&mut page, 0x3_e000_0000, 0x3_f000_0000);
        assert_eq!(
            page,
            wpr_meta(0x3_e000_0000, 0x22_0000, 0x3_f000_0000, 0x10_0000)
        );
    }

    #[test]
    fn sr_meta_layout() {
        let mut out = [0xff; SR_META_BYTES];
        write_sr_meta(&mut out, 0x1234_5000, 0x20_0000, 0x5);
        assert_eq!(le::u64(&out, 0), SR_META_MAGIC);
        assert_eq!(le::u64(&out, 8), 2);
        assert_eq!(le::u64(&out, 0x10), 0x1234_5000);
        assert_eq!(le::u64(&out, 0x18), 0x20_0000);
        assert!(
            out[0x20..0xa0].iter().all(|&b| b == 0),
            "the firmware's own fields start as zero"
        );
        assert_eq!(le::u32(&out, 0xa0), 5);
        assert!(out[0xa4..].iter().all(|&b| b == 0));
    }

    #[test]
    fn messages() {
        assert_eq!(unload_for_sleep(false), [1, 0, 0, 0, 3, 0, 0, 0]);
        assert_eq!(unload_for_sleep(true), [1, 0, 0, 0, 7, 0, 0, 0]);
        let p = fbsr_init_params(0xc1, 0xcaf, true, 0xab_cdef_0000);
        assert_eq!((le::u32(&p, 0), le::u32(&p, 4), p[8]), (0xc1, 0xcaf, 1));
        assert!(p[9..16].iter().all(|&b| b == 0));
        assert_eq!(le::u64(&p, 16), 0xab_cdef_0000);
    }

    #[test]
    fn requests_have_the_size_each_release_wants() {
        use crate::profile::{set_thread_override, PROFILES};
        assert_eq!(compbit_store_bytes(false), Some(80), "580");
        for p in PROFILES {
            set_thread_override(Some(Some(p)));
            // another size: check where `cbcRegionSize` is
            assert_eq!(compbit_store_bytes(true), Some(88), "{}", p.version);
            let init = p.tables.methods.iter().find(|m| m.id == CMD_FBSR_INIT);
            assert_eq!(
                init.map(|m| m.param_size as usize),
                Some(FBSR_INIT_BYTES),
                "{}",
                p.version
            );
        }
        set_thread_override(None);
        let mut params = [0; 88];
        le::set::u64(&mut params, 0, 5);
        le::set::u64(&mut params, 80, 7);
        assert_eq!(
            (
                compbit_store_size(&params[..80]),
                compbit_store_size(&params)
            ),
            (5, 7)
        );
    }

    #[test]
    fn gmc_resume_args_set_only_the_flags_and_the_level() {
        use crate::gpu::gsp_gmc::rm_args as at;
        let mut args = [0x77; RM_ARGS_BYTES];
        set_resume_args_gmc(&mut args, false);
        assert_eq!(le::u64(&args, at::flags()), 1, "no stack in DMEM");
        assert_eq!(
            (
                le::u32(&args, at::sr_init()),
                le::u32(&args, at::sr_init() + 4)
            ),
            (3, 8)
        );
        assert_eq!(args.iter().filter(|&&b| b != 0x77).count(), 16);
        assert_eq!((gmc_suspend_flags(false), gmc_suspend_flags(true)), (1, 5));
    }

    #[test]
    fn resume_args_keep_the_rest_of_the_page() {
        let mut args = [0x77; 0x60];
        set_resume_args(&mut args, true);
        assert_eq!(
            (le::u32(&args, 0x20), le::u32(&args, 0x24), args[0x28]),
            (7, 16, 1)
        );
        set_resume_args(&mut args, false);
        assert_eq!(
            (le::u32(&args, 0x20), le::u32(&args, 0x24), args[0x28]),
            (3, 8, 1)
        );
        assert!(args[..0x20].iter().chain(&args[0x29..]).all(|&b| b == 0x77));
    }
}
