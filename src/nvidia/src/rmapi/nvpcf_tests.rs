extern crate std;

use super::*;
use std::vec;
use std::vec::Vec;

/// A firmware stand-in: one scripted reply per (revision, sub-function), every call recorded.
#[derive(Default)]
struct Firmware {
    replies: Vec<(u32, u32, Result<Vec<u8>, NvStatus>)>,
    calls: Vec<(u32, u32, Vec<u8>)>,
    /// A bridge that reports more bytes than the block holds, as an unbounded flattening could.
    overstate: Option<u16>,
}

impl Firmware {
    fn reply(mut self, rev: u32, subfunc: u32, bytes: &[u8]) -> Self {
        self.replies.push((rev, subfunc, Ok(bytes.to_vec())));
        self
    }
    fn fail(mut self, rev: u32, subfunc: u32, st: NvStatus) -> Self {
        self.replies.push((rev, subfunc, Err(st)));
        self
    }
    fn calls_of(&self, rev: u32, subfunc: u32) -> usize {
        self.calls
            .iter()
            .filter(|(r, s, _)| *r == rev && *s == subfunc)
            .count()
    }
}

impl Acpi for Firmware {
    fn nvpcf_dsm(&mut self, rev: u32, subfunc: u32, data: &mut [u8], size: &mut u16) -> NvStatus {
        let len = usize::from(*size);
        self.calls.push((rev, subfunc, data[..len].to_vec()));
        // A function the ASL does not have: `acpi_evaluate_object` fails.
        let Some((_, _, reply)) = self
            .replies
            .iter()
            .find(|(r, s, _)| *r == rev && *s == subfunc)
        else {
            return OPERATING_SYSTEM;
        };
        match reply {
            Ok(bytes) => {
                if bytes.len() > len {
                    *size = bytes.len() as u16;
                    return status::BUFFER_TOO_SMALL;
                }
                data[..bytes.len()].copy_from_slice(bytes);
                *size = self.overstate.unwrap_or(bytes.len() as u16);
                status::OK
            }
            Err(st) => *st,
        }
    }
}

/// The supported-function bitmaps of a laptop with NVPCF 2.x: sub-functions 0, 1, 2, 8 and 9.
const SUPPORTED_2X: [u8; 4] = [0x07, 0x03, 0x00, 0x00];

fn firmware_2x() -> Firmware {
    Firmware::default().reply(DSM_REV_2X, DSM_GET_SUPPORTED, &SUPPORTED_2X)
}

fn params(sub_func: u32, gpu_id: u32) -> Vec<u8> {
    let mut p = vec![0u8; PARAMS_SIZE];
    idx::put_u32(&mut p, off::GPU_ID, gpu_id);
    idx::put_u32(&mut p, off::SUB_FUNC, sub_func);
    p
}

fn probed(fw: &mut Firmware) -> DsmCache {
    let mut cache = DsmCache::new();
    cache.probe(fw);
    cache
}

/// Appends the two's-complement checksum byte `_validateConfigStaticTable_2x` checks.
fn with_checksum(mut tables: Vec<u8>) -> Vec<u8> {
    let sum = tables.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    tables.push((!sum).wrapping_add(1));
    tables
}

/// A system-device header (2.0, Intel CPU, NVIDIA GPU) and a v2.2 controller table with one
/// Dynamic Boost (PPAB) entry that supports battery.
fn static_v22() -> Vec<u8> {
    with_checksum(vec![
        0x20, 0x03, 0x01, 0x00, // sysdev header, common: cpu 0 (Intel), gpu 0
        0x22, 0x04, 0x05, 0x01, // controller v2.2 header: 1 entry of 5 bytes
        0x01, 0x01, 0x00, 0x00, 0x00, // PPAB, param0 bit 0: DC support
    ])
}

#[test]
fn probe_caches_the_2x_bitmap_and_marks_1x_failed() {
    let mut fw = firmware_2x();
    let cache = probed(&mut fw);
    assert_eq!(cache.nvpcf_2x.status, SupportStatus::Success);
    assert_eq!(cache.nvpcf_2x.len, 4);
    assert_eq!(cache.nvpcf.status, SupportStatus::Failed);
    // `_acpiDsmSupportedFuncCacheInit` order: 2.x, then 1.x; 8 zero bytes as argument 3.
    assert_eq!(fw.calls[0], (DSM_REV_2X, 0, vec![0u8; 8]));
    assert_eq!(fw.calls[1].0, DSM_REV_1X);
    let mut again = cache;
    again.probe(&mut fw);
    assert_eq!(fw.calls.len(), 2, "the probe runs once per GPU");
}

#[test]
fn get_supported_answers_from_the_cache() {
    let mut fw = firmware_2x();
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_SUPPORTED, 0x100);
    let calls = fw.calls.len();
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    assert_eq!(idx::u32(&p, off::SUPPORTED_FUNCS), 0x0307);
    assert_eq!(
        fw.calls.len(),
        calls,
        "a cached get-supported never reaches the firmware"
    );
}

#[test]
fn without_nvpcf_in_the_firmware_every_case_is_not_supported() {
    let mut fw = Firmware::default();
    let mut cache = probed(&mut fw);
    for case in [
        CASE_2X_GET_SUPPORTED,
        CASE_2X_GET_STATIC,
        CASE_2X_GET_DYNAMIC,
    ] {
        let mut p = params(case, 0x100);
        assert_eq!(
            get_power_mode_info(
                &mut fw,
                Some(&mut cache),
                true,
                &mut p,
                &mut [0u8; SCRATCH_SIZE]
            ),
            status::NOT_SUPPORTED,
            "case {case}"
        );
    }
    // After the failed probe no sub-function but the cached get-supported is tried again.
    assert_eq!(fw.calls.len(), 2);
}

#[test]
fn an_unknown_gpu_is_an_invalid_request_before_any_acpi_call() {
    let mut fw = firmware_2x();
    let mut p = params(CASE_2X_GET_SUPPORTED, 0x200);
    assert_eq!(
        get_power_mode_info(&mut fw, None, true, &mut p, &mut [0u8; SCRATCH_SIZE]),
        status::INVALID_REQUEST
    );
    assert!(fw.calls.is_empty());
}

#[test]
fn get_static_v22_fills_the_dynamic_boost_controller() {
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_STATIC_CONFIG_TABLES, &static_v22());
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_STATIC, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    assert_eq!(p[off::VERSION], 0x22);
    assert_eq!(idx::u16(&p, off::SAMPLING_PERIOD), 100);
    assert_eq!(idx::u16(&p, off::SAMPLING_MULTI), 1);
    assert_eq!(p[off::FILTER_TYPE], 0);
    assert_eq!(p[off::FILTER_PARAM], 232);
    assert_eq!(p[off::IS_BOOST_CONTROLLER], 1);
    assert_eq!(idx::u16(&p, off::INC_RATIO), 3686);
    assert_eq!(idx::u16(&p, off::DEC_RATIO), 4096);
    assert_eq!(p[off::SUPPORT_BATT], 1);
    assert_eq!((p[off::CPU_TYPE], p[off::GPU_TYPE]), (0, 0));
    // Argument 3 is the whole 255-byte buffer.
    assert_eq!(fw.calls.last().unwrap().2.len(), 255);
}

#[test]
fn get_static_v20_reads_the_entry_and_its_sampling_period() {
    let tables = with_checksum(vec![
        0x20, 0x03, 0x01, 0x11, // sysdev: cpu 1 (AMD), gpu 1
        0x21, 0x05, 0x02, 0x0f, 0x01, // controller v2.1 header: 1 entry of 15 bytes
        0x32, 0x00, // sampling period 50 ms
        0x01, 0x02, 0x00, // PPAB, sampling multiplier 2
        0x01, 0x40, 0x34, 0x12, // filter: moving max, window 0x40, reserved 0x1234
        0x00, 0x0e, 0x00, 0x10, // gains: increase 0x0e00, decrease 0x1000
        0x00, 0x00, 0x00, 0x00, // param1: no DC support
    ]);
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_STATIC_CONFIG_TABLES, &tables);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_STATIC, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    assert_eq!(p[off::VERSION], 0x21);
    assert_eq!(idx::u16(&p, off::SAMPLING_PERIOD), 50);
    assert_eq!(idx::u16(&p, off::SAMPLING_MULTI), 2);
    assert_eq!((p[off::FILTER_TYPE], p[off::FILTER_PARAM]), (1, 0x40));
    assert_eq!(idx::u16(&p, off::FILTER_RESERVED), 0x1234);
    assert_eq!(idx::u16(&p, off::INC_RATIO), 0x0e00);
    assert_eq!(idx::u16(&p, off::DEC_RATIO), 0x1000);
    assert_eq!(p[off::SUPPORT_BATT], 0);
    assert_eq!((p[off::CPU_TYPE], p[off::GPU_TYPE]), (1, 1));
}

#[test]
fn get_static_with_a_bad_checksum_is_not_supported() {
    let mut tables = static_v22();
    *tables.last_mut().unwrap() ^= 1;
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_STATIC_CONFIG_TABLES, &tables);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_STATIC, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::NOT_SUPPORTED
    );
}

#[test]
fn get_dynamic_2x_scales_the_offsets_to_milliwatts() {
    let mut reply = vec![0x22, 0x05, 0x10, 0x1c, 0x01];
    reply.extend_from_slice(&[0x50, 0x00, 0x00, 0x00]); // common param0: CTGP +80 units
    reply.extend_from_slice(&[0u8; 12]);
    let entry: [u32; 7] = [
        1 << 9,      // DC disabled, AC enabled
        0xfff0_0028, // TPP target +40 units; DC TPP -16 units (ignored at 2.2)
        0x0000_00a0, // max output +160 units
        0x0000_ffd8, // min output -40 units
        5000,
        6000,
        7000, // ROS reserve and TSP limits (2.3, 2.4)
    ];
    for word in entry {
        reply.extend_from_slice(&word.to_le_bytes());
    }
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_DYNAMIC_PARAMS, &reply);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_DYNAMIC, 0x100);
    p[off::VERSION] = 0x22;
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    let at = |o: usize| idx::u32(&p, o) as i32;
    assert_eq!(at(off::CTGP_OFFSET), 10_000);
    assert_eq!(at(off::TARGET_TPP_OFFSET), 5_000);
    assert_eq!(at(off::MAX_OUTPUT_OFFSET), 20_000);
    assert_eq!(at(off::MIN_OUTPUT_OFFSET), -5_000);
    assert_eq!((p[off::ENABLE_FOR_AC], p[off::ENABLE_FOR_DC]), (1, 0));
    assert_eq!(at(off::MAX_OUTPUT_BATT_OFFSET), 10_000_000);
    // 2.2 needs the DC limits table: no DC offsets; ROS and TSP overrides start at 2.3 and 2.4.
    assert_eq!(at(off::TARGET_TPP_BATT_OFFSET), 0);
    assert_eq!(at(off::DC_ROS_RESERVE_OVERRIDE), 0);
    // The request: the packed header with the caller's version, then GET and zero entries.
    let request = &fw.calls.last().unwrap().2;
    assert_eq!(request.len(), 245);
    assert_eq!(&request[..5], &[0x22, 0x05, 0x10, 0x1c, 0x00]);
}

#[test]
fn get_dynamic_2x_refuses_a_reply_of_another_version() {
    let mut reply = vec![0x23, 0x05, 0x10, 0x1c, 0x00];
    reply.extend_from_slice(&[0u8; 16]);
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_DYNAMIC_PARAMS, &reply);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_DYNAMIC, 0x100);
    p[off::VERSION] = 0x22;
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::INVALID_DATA
    );
}

#[test]
fn dc_limits_v10_reads_the_entries_and_checks_their_thresholds() {
    let entry = |soc: u8, current: u32, rest: u32, min: u32, max: u32| {
        let mut e = vec![soc];
        for w in [current, rest, min, max] {
            e.extend_from_slice(&w.to_le_bytes());
        }
        e
    };
    let mut table = vec![0x10, 0x04, 0x11, 0x02];
    table.extend(entry(100, 9000, 15000, 10000, 45000));
    table.extend(entry(30, 6000, 12000, 8000, 25000));
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_DC_SYSTEM_POWER_LIMITS_TABLE, &table);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_DC_SYSTEM_POWER_LIMITS, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    assert_eq!(idx::u32(&p, off::SYS_PWR_INDEX), 2);
    let second = off::SYS_PWR_GET_INFO + off::SYS_PWR_ENTRY_SIZE;
    assert_eq!(p[second], 30);
    assert_eq!(idx::u32(&p, second + 16), 25000);
    assert_eq!(
        (
            p[off::IS_TSP_SUPPORTED],
            p[off::SYS_PWR_LIMITS_TABLE_VERSION]
        ),
        (0, 0x10)
    );
    assert_eq!(idx::u32(&p, off::TYPE), 1);

    table[4] = 99; // the first threshold must be 100 %
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_DC_SYSTEM_POWER_LIMITS_TABLE, &table);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_GET_DC_SYSTEM_POWER_LIMITS, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::INVALID_STATE
    );
}

#[test]
fn cpu_tdp_limit_sends_the_packed_request() {
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_CPU_TDP_LIMIT_CONTROL, &[0, 0, 0, 0]);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_CPU_TDP_LIMIT_CONTROL, 0x100);
    idx::put_u32(&mut p, off::CPU_TDP_MW, 45_000);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    let request = &fw.calls.last().unwrap().2;
    let mut expected = vec![0x10, 0x03, 0x04];
    expected.extend_from_slice(&45_000u32.to_le_bytes());
    assert_eq!(request, &expected);
}

#[test]
fn a_sub_function_outside_the_bitmap_never_reaches_the_firmware() {
    // Bit 9 (CPU TDP control) cleared.
    let mut fw = Firmware::default().reply(DSM_REV_2X, DSM_GET_SUPPORTED, &[0x07, 0x01, 0, 0]);
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_2X_CPU_TDP_LIMIT_CONTROL, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::NOT_SUPPORTED
    );
    assert_eq!(fw.calls_of(DSM_REV_2X, DSM_2X_CPU_TDP_LIMIT_CONTROL), 0);
}

#[test]
fn the_1x_cases_are_615s_alone() {
    let mut fw = Firmware::default()
        .reply(DSM_REV_1X, DSM_GET_SUPPORTED, &[0x05, 0, 0, 0])
        .reply(
            DSM_REV_1X,
            DSM_1X_GET_DYNAMIC_PARAMS,
            &[0x10, 4, 2, 0, 4, 0, 0, 0, 0x50, 0, 0x3c, 0],
        );
    let mut cache = probed(&mut fw);
    let mut p = params(CASE_1X_GET_DYNAMIC, 0x100);
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            false,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::NOT_SUPPORTED,
        "580 has no 1.x case"
    );
    assert_eq!(
        get_power_mode_info(
            &mut fw,
            Some(&mut cache),
            true,
            &mut p,
            &mut [0u8; SCRATCH_SIZE]
        ),
        status::OK
    );
    assert_eq!(idx::u32(&p, off::TPP), 0x50);
    assert_eq!(idx::u32(&p, off::RATED_TGP), 0x3c);
}

#[test]
fn a_dsm_error_code_as_the_bitmap_fails_the_probe() {
    let mut fw =
        Firmware::default().reply(DSM_REV_2X, DSM_GET_SUPPORTED, &0x8000_0002u32.to_le_bytes());
    let cache = probed(&mut fw);
    assert_eq!(cache.nvpcf_2x.status, SupportStatus::Failed);
    assert_eq!(cache.nvpcf_2x.len, 0);
}

#[test]
fn a_probe_refused_as_invalid_argument_is_retried_against_the_cache() {
    let mut fw = Firmware::default().fail(DSM_REV_2X, DSM_GET_SUPPORTED, status::INVALID_ARGUMENT);
    let cache = probed(&mut fw);
    // The retry meets the FAILED status the first call set and answers from the empty cache.
    assert_eq!(fw.calls_of(DSM_REV_2X, DSM_GET_SUPPORTED), 1);
    assert_eq!(cache.nvpcf_2x.status, SupportStatus::Failed);
}

#[test]
fn the_parameter_block_ends_where_the_c_struct_does() {
    assert_eq!(
        off::IS_TSP_SUPPORTED,
        off::SYS_PWR_GET_INFO + 32 * off::SYS_PWR_ENTRY_SIZE
    );
    assert_eq!(off::CPU_TDP_CONTROL_TYPE + 4, PARAMS_SIZE);
}

#[test]
fn a_reply_longer_than_its_block_is_refused_before_any_parser_reads_it() {
    // Thirty-two entries claimed in a 245-byte block, and a bridge that says it wrote 1024 bytes:
    // trusted, the entry loop would read past the block.
    let mut reply = vec![0x22, 0x05, 0x10, 0x1c, 0x20];
    reply.extend_from_slice(&[0u8; 16]);
    let mut fw = firmware_2x().reply(DSM_REV_2X, DSM_2X_GET_DYNAMIC_PARAMS, &reply);
    let mut cache = probed(&mut fw);
    fw.overstate = Some(DSM_PARAM_MAX);
    let mut p = params(CASE_2X_GET_DYNAMIC, 0x100);
    p[off::VERSION] = 0x22;
    let st = get_power_mode_info(
        &mut fw,
        Some(&mut cache),
        true,
        &mut p,
        &mut [0u8; SCRATCH_SIZE],
    );
    assert_ne!(st, status::OK);
}

#[test]
fn an_overstated_get_supported_reply_fails_the_probe_without_caching_it() {
    // Trusted, a 1024-byte length would cache past the 8-byte bitmap block.
    let mut fw = firmware_2x();
    fw.overstate = Some(DSM_PARAM_MAX);
    let cache = probed(&mut fw);
    assert_eq!(cache.nvpcf_2x.status, SupportStatus::Failed);
    assert_eq!(cache.nvpcf_2x.len, 0);
}
