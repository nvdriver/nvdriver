//! `NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO` (`0x13b`): the platform power tables
//! `nvidia-powerd` reads from the system firmware's NVPCF device (`\_SB.NPCF`, ACPI HID
//! `NVDA0820`) through `_DSM`, before it runs Dynamic Boost.
//!
//! [A] Static reading of NVIDIA's open RM (MIT), 580.178.04 and 615.71.09:
//! `cliresCtrlCmdSystemNVPCFGetPowerModeInfo_IMPL` and its table parsers
//! (`src/nvidia/src/kernel/rmapi/client_resource.c`), `osCallACPI_DSM`
//! (`src/nvidia/arch/nvalloc/unix/src/os.c`), `checkDsmCall`, `cacheDsmSupportedFunction`,
//! `testIfDsmSubFunctionEnabled` and `_acpiDsmSupportedFuncCacheInit`
//! (`src/nvidia/src/kernel/platform/acpi_common.c`), and `nv_acpi_dsm_method`
//! (`kernel-open/nvidia/nv-acpi.c`), the same in both releases.
//!
//! The two releases differ only in the 1.x sub-functions (cases 0 and 1): 615 serves them, 580
//! answers them NOT_SUPPORTED. The parameter block is the same 876 bytes in both (580 names the
//! two DC-TSP words `...LimitmA`, 615 `...LimitOverridemA`); 620's 896-byte block, which adds a
//! user pointer, is refused before this handler by the ABI gate (`abi::native_body_applies`).
//!
//! Stock probes each `_DSM` function's supported sub-functions once, at GPU load
//! (`_acpiDsmSupportedFuncCacheInit`), and every later call is checked against that cache. This
//! control is the only reader of the NVPCF functions in nvdriver, so the probe runs at its first
//! call for the GPU instead ([`DsmCache::probe`]); the answers it gives are the same.

use crate::le;
use crate::le::idx;
use crate::resources::ResourceDescriptor;
use crate::rmapi::control_table::ControlMethod;
use crate::rmapi::memory::OsMemory;
use crate::rmapi::server::{NoObjects, ObjectRef, Objects, Scope};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// `NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO`.
pub const CMD_GET_POWER_MODE_INFO: u32 = 0x0000_013b;
/// `sizeof(NV0000_CTRL_SYSTEM_NVPCF_GET_POWER_MODE_INFO_PARAMS)` in 580.178.04 and 615.71.09.
pub const PARAMS_SIZE: usize = 876;

/// The scratch the handler borrows for the firmware's tables: the largest, the static tables'
/// 255 bytes, fits. It lives in the node, so no table is built on the stack (a `memset` call).
pub const SCRATCH_SIZE: usize = 256;

/// `NVPCF_ACPI_DSM_REVISION_ID` (`ACPI_DSM_FUNCTION_NVPCF`).
pub const DSM_REV_1X: u32 = 0x100;
/// `NVPCF_2X_ACPI_DSM_REVISION_ID` (`ACPI_DSM_FUNCTION_NVPCF_2X`).
pub const DSM_REV_2X: u32 = 0x200;
/// `MAX_DSM_SUPPORTED_FUNCS_RTN_LEN`: the bytes kept of a get-supported reply.
pub const SUPPORTED_FUNCS_LEN: usize = 8;
/// `NV_MAX_ACPI_DSM_PARAM_SIZE`: the largest argument 3 `nv_acpi_dsm_method` passes.
pub const DSM_PARAM_MAX: u16 = 1024;
/// `NVPCF0100_CTRL_CONFIG_2X_BUFF_SIZE_MAX`.
const CONFIG_2X_BUFF_SIZE_MAX: usize = 255;
/// `CONFIG_2X_BUFF_SIZE_MIN`.
const CONFIG_2X_BUFF_SIZE_MIN: u16 = 2;

// `subFunc` cases (`NVPCF0100_CTRL_CONFIG_DSM_*_CASE`).
const CASE_1X_GET_SUPPORTED: u32 = 0;
const CASE_1X_GET_DYNAMIC: u32 = 1;
const CASE_2X_GET_SUPPORTED: u32 = 2;
const CASE_2X_GET_DYNAMIC: u32 = 3;
const CASE_2X_GET_STATIC: u32 = 4;
const CASE_2X_GET_DC_SYSTEM_POWER_LIMITS: u32 = 5;
const CASE_2X_CPU_TDP_LIMIT_CONTROL: u32 = 6;

// `_DSM` sub-functions (`NVPCF0100_CTRL_CONFIG_DSM_*_FUNC_*`, `NV_ACPI_ALL_FUNC_SUPPORT`).
const DSM_GET_SUPPORTED: u32 = 0;
const DSM_1X_GET_DYNAMIC_PARAMS: u32 = 2;
const DSM_2X_GET_STATIC_CONFIG_TABLES: u32 = 1;
const DSM_2X_GET_DYNAMIC_PARAMS: u32 = 2;
const DSM_2X_GET_DC_SYSTEM_POWER_LIMITS_TABLE: u32 = 8;
const DSM_2X_CPU_TDP_LIMIT_CONTROL: u32 = 9;
/// `NV_ACPI_GENERIC_FUNC_START`: `checkDsmCall` refuses a sub-function at or above it.
const DSM_GENERIC_FUNC_START: u32 = 0x200;

/// `NVHG_ERROR_UNSPECIFIED` ..= `NVHG_ERROR_PARM_INVALID`: a 4-byte reply in this range is an
/// error code (`_isDsmError`).
const DSM_ERROR_FIRST: u32 = 0x8000_0001;
const DSM_ERROR_LAST: u32 = 0x8000_0003;

/// `NV_ERR_OPERATING_SYSTEM`.
pub const OPERATING_SYSTEM: NvStatus = NvStatus(0x59);

// Static tables (`platform/nvpcf.h`, `controller/sbios_table_version.h`).
const SYSDEV_VERSION_2X: u32 = 0x20;
const SYSDEV_HEADER_SIZE: u32 = 0x03;
const SYSDEV_COMMON_SIZE: u32 = 0x01;
const CTRL_V20_HEADER_SIZE: u32 = 0x05;
const CTRL_V20_COMMON_SIZE: u32 = 0x02;
const CTRL_V20_ENTRY_SIZE: u32 = 0x0f;
const CTRL_V22_HEADER_SIZE: u32 = 0x04;
const CTRL_V22_ENTRY_SIZE: u32 = 0x05;
const TABLE_VERSION_20: u32 = 0x20;
const TABLE_VERSION_21: u32 = 0x21;
const TABLE_VERSION_22: u32 = 0x22;
const TABLE_VERSION_23: u32 = 0x23;
const TABLE_VERSION_24: u32 = 0x24;
const TABLE_VERSION_25: u32 = 0x25;
const CLASS_PPAB: u32 = 1;
const CLASS_CTGP: u32 = 2;
/// `CONTROLLER_GRP_DEFAULT_*`: what a v2.2 table no longer carries.
const DEFAULT_BASE_SAMPLING_PERIOD_MS: u16 = 100;
const DEFAULT_SAMPLING_MULTIPLIER: u16 = 1;
const DEFAULT_EWMA_WEIGHT: u8 = 232;
const DEFAULT_INCREASE_GAIN_UFXP4_12: u16 = 3686;
const DEFAULT_DECREASE_GAIN_UFXP4_12: u16 = 4096;
/// `NVPCF0100_CTRL_CONTROLLER_FILTER_TYPE_EMWA`.
const FILTER_TYPE_EMWA: u8 = 0;

// Dynamic parameters.
const DYN_1X_VERSION: u8 = 0x10;
const DYN_1X_INPUT_CMD_GET_TPP: u32 = 0x04;
const DYN_2X_HEADER_SIZE: usize = 0x05;
const DYN_2X_COMMON_SIZE: usize = 0x10;
const DYN_2X_ENTRY_SIZE: usize = 0x1c;
const DYN_2X_ENTRY_MAX: usize = 8;
/// `NVPCF_DYNAMIC_PARAMS_2X_POWER_UNIT_MW`.
const DYN_2X_POWER_UNIT_MW: i32 = 125;
/// `QBOOST_LARGE_POSITIVE_MW`.
const QBOOST_LARGE_POSITIVE_MW: i32 = 10_000_000;

// DC system power limits.
const DC_LIMITS_VERSION_10: u32 = 0x10;
const DC_LIMITS_VERSION_20: u32 = 0x20;
const DC_LIMITS_HEADER_SIZE: u32 = 0x04;
const DC_LIMITS_1X_ENTRY_SIZE: u32 = 0x11;
const DC_LIMITS_2X_ENTRY_SIZE: u32 = 0x09;
const DC_LIMITS_MAX_ENTRIES: u32 = 8;
/// `NV0000_CTRL_SYSTEM_POWER_INFO_INDEX_MAX_SIZE`.
const SYS_PWR_INFO_MAX: u32 = 32;
/// `NVPCF_CTRL_SYSPWRLIMIT_TYPE_BASE`.
const SYSPWRLIMIT_TYPE_BASE: u32 = 1;

// CPU TDP limit control.
const CPU_TDP_VERSION: u8 = 0x10;
const CPU_TDP_HEADER_SIZE: u8 = 0x03;
const CPU_TDP_BODY_SIZE: u8 = 0x04;

/// Byte offsets in the 876-byte parameter block (natural alignment of the C struct).
mod off {
    pub const SUPPORTED_FUNCS: usize = 0;
    pub const GPU_ID: usize = 4;
    pub const TPP: usize = 8;
    pub const RATED_TGP: usize = 12;
    pub const SUB_FUNC: usize = 16;
    pub const CTGP_OFFSET: usize = 20;
    pub const TARGET_TPP_OFFSET: usize = 24;
    pub const MAX_OUTPUT_OFFSET: usize = 28;
    pub const MIN_OUTPUT_OFFSET: usize = 32;
    pub const CTGP_BATT_OFFSET: usize = 36;
    pub const TARGET_TPP_BATT_OFFSET: usize = 40;
    pub const MAX_OUTPUT_BATT_OFFSET: usize = 44;
    pub const MIN_OUTPUT_BATT_OFFSET: usize = 48;
    pub const DC_ROS_RESERVE_OVERRIDE: usize = 52;
    pub const DC_TSP_LONG: usize = 56;
    pub const DC_TSP_SHORT: usize = 60;
    pub const ENABLE_FOR_AC: usize = 64;
    pub const ENABLE_FOR_DC: usize = 65;
    pub const VERSION: usize = 66;
    pub const SAMPLING_PERIOD: usize = 68;
    pub const SAMPLING_MULTI: usize = 70;
    pub const FILTER_TYPE: usize = 72;
    pub const FILTER_PARAM: usize = 73;
    pub const FILTER_RESERVED: usize = 74;
    pub const IS_BOOST_CONTROLLER: usize = 76;
    pub const INC_RATIO: usize = 78;
    pub const DEC_RATIO: usize = 80;
    pub const SUPPORT_BATT: usize = 82;
    pub const CPU_TYPE: usize = 83;
    pub const GPU_TYPE: usize = 84;
    pub const SYS_PWR_INDEX: usize = 88;
    pub const SYS_PWR_GET_INFO: usize = 92;
    /// `NV0000_CTRL_CMD_SYSTEM_GET_SYSTEM_POWER_LIMIT`: a byte, then five `NvU32`.
    pub const SYS_PWR_ENTRY_SIZE: usize = 24;
    pub const IS_TSP_SUPPORTED: usize = 860;
    pub const SYS_PWR_LIMITS_TABLE_VERSION: usize = 861;
    pub const TYPE: usize = 864;
    pub const CPU_TDP_MW: usize = 868;
    pub const CPU_TDP_CONTROL_TYPE: usize = 872;
}

/// `nv_acpi_dsm_method` with the NVPCF GUID on `\_SB.NPCF._DSM`.
pub trait Acpi {
    /// `data[..*size]` is argument 3, a buffer; the reply is flattened into `data[..*size]`
    /// (`nv_acpi_extract_object`) and `*size` set to its length. `data` holds at least `*size`
    /// bytes.
    fn nvpcf_dsm(&mut self, rev: u32, subfunc: u32, data: &mut [u8], size: &mut u16) -> NvStatus;
}

/// The node's operating-system services carry the `_DSM` call ([`OsMemory::nvpcf_dsm`]).
impl<'a> Acpi for dyn OsMemory + 'a {
    fn nvpcf_dsm(&mut self, rev: u32, subfunc: u32, data: &mut [u8], size: &mut u16) -> NvStatus {
        OsMemory::nvpcf_dsm(self, rev, subfunc, data, size)
    }
}

/// `DSM_FUNC_STATUS_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupportStatus {
    Unknown,
    Success,
    Failed,
}

/// One `_DSM` function's entry of `pGpu->acpi.dsm[]`: the cached get-supported reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DsmSupport {
    pub status: SupportStatus,
    pub funcs: [u8; SUPPORTED_FUNCS_LEN],
    pub len: u16,
}

impl DsmSupport {
    pub const fn new() -> Self {
        Self {
            status: SupportStatus::Unknown,
            funcs: [0; SUPPORTED_FUNCS_LEN],
            len: 0,
        }
    }

    /// `osCallACPI_DSM` for one NVPCF function: `checkDsmCall`'s cache rules, the call, and
    /// `cacheDsmSupportedFunction` after a get-supported call.
    #[inline(never)]
    fn call<A: Acpi + ?Sized>(
        &mut self,
        acpi: &mut A,
        rev: u32,
        subfunc: u32,
        data: &mut [u8],
        size: &mut u16,
    ) -> NvStatus {
        if subfunc >= DSM_GENERIC_FUNC_START {
            return status::INVALID_ARGUMENT;
        }
        // `isDsmGetSuppFuncListCached`: any status but UNKNOWN, a failed probe included.
        if self.status != SupportStatus::Unknown {
            if subfunc == DSM_GET_SUPPORTED {
                if *size < self.len {
                    return status::BUFFER_TOO_SMALL;
                }
                *size = self.len;
                idx::copy(&mut data[..usize::from(self.len)], &self.funcs);
                return status::OK;
            }
            let st = self.test_enabled(subfunc);
            if st != status::OK {
                return st;
            }
        } else {
            // A sub-function before the probe: `NV_ASSERT_OR_RETURN(... == NV_ACPI_ALL_FUNC_SUPPORT)`.
            if subfunc != DSM_GET_SUPPORTED {
                return status::INVALID_ARGUMENT;
            }
            self.status = SupportStatus::Failed;
        }
        // `nv_acpi_dsm_method`: the NVPCF functions pass the whole in/out block as argument 3.
        if *size > DSM_PARAM_MAX || usize::from(*size) > data.len() {
            return status::INVALID_ARGUMENT;
        }
        let cap = *size;
        let st = acpi.nvpcf_dsm(rev, subfunc, data, size);
        // A reply never outgrows the block it was read into: a larger length is the bridge's fault,
        // never a length the parsers may trust.
        if *size > cap {
            *size = 0;
            return status::BUFFER_TOO_SMALL;
        }
        if st == status::OK && subfunc == DSM_GET_SUPPORTED {
            self.cache(data, *size);
        }
        st
    }

    /// `testIfDsmSubFunctionEnabled` (no override status exists for NVPCF).
    fn test_enabled(&self, subfunc: u32) -> NvStatus {
        match self.status {
            SupportStatus::Success => {
                let byte = (subfunc / 8) as usize;
                // `idx > suppFuncsLen`, as stock compares: a byte at the length still reads.
                if byte > usize::from(self.len) || byte >= SUPPORTED_FUNCS_LEN {
                    return status::NOT_SUPPORTED;
                }
                if self.funcs[byte] & (1u8 << (subfunc % 8)) == 0 {
                    return status::NOT_SUPPORTED;
                }
                status::OK
            }
            SupportStatus::Failed => OPERATING_SYSTEM,
            SupportStatus::Unknown => status::OBJECT_NOT_FOUND,
        }
    }

    /// `cacheDsmSupportedFunction`.
    fn cache(&mut self, data: &[u8], size: u16) {
        let len = usize::from(size);
        if len == 0 || len > SUPPORTED_FUNCS_LEN || is_dsm_error(status::OK, size, data) {
            return;
        }
        idx::copy(&mut self.funcs, &data[..len]);
        self.len = size;
        if self.funcs[0] & 1 != 0 {
            self.status = SupportStatus::Success;
        }
    }
}

impl Default for DsmSupport {
    fn default() -> Self {
        Self::new()
    }
}

/// The `gpuId` of a parameter block of [`PARAMS_SIZE`] bytes.
pub fn gpu_id(params: &[u8]) -> u32 {
    idx::u32(params, off::GPU_ID)
}

/// `_isDsmError`.
fn is_dsm_error(st: NvStatus, size: u16, data: &[u8]) -> bool {
    if st != status::OK {
        return true;
    }
    if size == 4 {
        let value = le::u32(data, 0);
        return (DSM_ERROR_FIRST..=DSM_ERROR_LAST).contains(&value);
    }
    false
}

/// The NVPCF entries of one GPU's `pGpu->acpi.dsm[]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DsmCache {
    pub probed: bool,
    /// `ACPI_DSM_FUNCTION_NVPCF`, revision 0x100.
    pub nvpcf: DsmSupport,
    /// `ACPI_DSM_FUNCTION_NVPCF_2X`, revision 0x200.
    pub nvpcf_2x: DsmSupport,
}

impl DsmCache {
    pub const fn new() -> Self {
        Self {
            probed: false,
            nvpcf: DsmSupport::new(),
            nvpcf_2x: DsmSupport::new(),
        }
    }

    /// `_acpiDsmSupportedFuncCacheInit` for the two NVPCF functions, in its loop's order
    /// (`ACPI_DSM_FUNCTION_NVPCF_2X` comes before `ACPI_DSM_FUNCTION_NVPCF`). Once per GPU.
    #[inline(never)]
    pub fn probe<A: Acpi + ?Sized>(&mut self, acpi: &mut A) {
        if self.probed {
            return;
        }
        self.probed = true;
        probe_one(&mut self.nvpcf_2x, acpi, DSM_REV_2X);
        probe_one(&mut self.nvpcf, acpi, DSM_REV_1X);
    }
}

impl Default for DsmCache {
    fn default() -> Self {
        Self::new()
    }
}

/// One iteration of `_acpiDsmSupportedFuncCacheInit`'s loop.
fn probe_one<A: Acpi + ?Sized>(support: &mut DsmSupport, acpi: &mut A, rev: u32) {
    if support.status == SupportStatus::Failed {
        return;
    }
    let mut funcs = [0u8; SUPPORTED_FUNCS_LEN];
    let mut size = SUPPORTED_FUNCS_LEN as u16;
    let mut st = support.call(acpi, rev, DSM_GET_SUPPORTED, &mut funcs, &mut size);
    if st == status::INVALID_ARGUMENT {
        // Stock retries with argument 3 as an integer (`bArg3isInteger`), which the Linux
        // `nv_acpi_dsm_method` does not pass on; the retry meets the status the first call set.
        size = SUPPORTED_FUNCS_LEN as u16;
        st = support.call(acpi, rev, DSM_GET_SUPPORTED, &mut funcs, &mut size);
    }
    if is_dsm_error(st, size, &funcs) {
        support.status = SupportStatus::Failed;
    }
}

/// The control. `cache` is the GPU's that `gpuId` names, `None` when no attached GPU has that
/// id; `with_1x` is whether the active interface serves the 1.x cases (615, not 580); `scratch`
/// holds at least [`SCRATCH_SIZE`] bytes.
#[inline(never)]
pub fn get_power_mode_info<A: Acpi + ?Sized>(
    acpi: &mut A,
    cache: Option<&mut DsmCache>,
    with_1x: bool,
    params: &mut [u8],
    scratch: &mut [u8],
) -> NvStatus {
    if params.len() < PARAMS_SIZE || scratch.len() < SCRATCH_SIZE {
        return status::INVALID_PARAM_STRUCT;
    }
    // `gpumgrGetGpuFromId(pParams->gpuId) == NULL`.
    let Some(cache) = cache else {
        return status::INVALID_REQUEST;
    };
    match idx::u32(params, off::SUB_FUNC) {
        CASE_1X_GET_SUPPORTED if with_1x => {
            get_supported(&mut cache.nvpcf, acpi, DSM_REV_1X, params)
        }
        CASE_2X_GET_SUPPORTED => get_supported(&mut cache.nvpcf_2x, acpi, DSM_REV_2X, params),
        CASE_1X_GET_DYNAMIC if with_1x => get_dynamic_1x(&mut cache.nvpcf, acpi, params),
        CASE_2X_GET_DYNAMIC => get_dynamic_2x(&mut cache.nvpcf_2x, acpi, params, scratch),
        CASE_2X_GET_STATIC => get_static(&mut cache.nvpcf_2x, acpi, params, scratch),
        CASE_2X_GET_DC_SYSTEM_POWER_LIMITS => {
            get_dc_limits(&mut cache.nvpcf_2x, acpi, params, scratch)
        }
        CASE_2X_CPU_TDP_LIMIT_CONTROL => cpu_tdp_limit(&mut cache.nvpcf_2x, acpi, params),
        _ => status::NOT_SUPPORTED,
    }
}

/// Cases 0 and 2: the get-supported reply lands in `supportedFuncs` itself.
#[inline(never)]
fn get_supported<A: Acpi + ?Sized>(
    support: &mut DsmSupport,
    acpi: &mut A,
    rev: u32,
    params: &mut [u8],
) -> NvStatus {
    let mut size = 4u16;
    let st = support.call(
        acpi,
        rev,
        DSM_GET_SUPPORTED,
        &mut params[off::SUPPORTED_FUNCS..off::SUPPORTED_FUNCS + 4],
        &mut size,
    );
    if st != status::OK {
        return status::NOT_SUPPORTED;
    }
    if idx::u32(params, off::SUPPORTED_FUNCS) & 1 == 0 || size != 4 {
        return status::NOT_SUPPORTED;
    }
    status::OK
}

/// Case 1: TPP and rated TGP from the 1.x dynamic table.
#[inline(never)]
fn get_dynamic_1x<A: Acpi + ?Sized>(
    support: &mut DsmSupport,
    acpi: &mut A,
    params: &mut [u8],
) -> NvStatus {
    // `CONTROLLER_DYNAMIC_TABLE_1X_ACPI`: a 4-byte header, then two `NvU32` entries.
    let mut table = [0u8; 12];
    table[0] = DYN_1X_VERSION;
    table[1] = 4;
    table[2] = 2;
    idx::put_u32(&mut table, 4, DYN_1X_INPUT_CMD_GET_TPP);
    let mut size = 12u16;
    if support.call(
        acpi,
        DSM_REV_1X,
        DSM_1X_GET_DYNAMIC_PARAMS,
        &mut table,
        &mut size,
    ) != status::OK
    {
        return status::NOT_SUPPORTED;
    }
    let entry = idx::u32(&table, 8);
    idx::put_u32(params, off::TPP, entry & 0xffff);
    idx::put_u32(params, off::RATED_TGP, entry >> 16);
    status::OK
}

/// A signed 16-bit field of a 2.x dynamic table, in mW.
fn mw(word: u32, shift: u32) -> i32 {
    DYN_2X_POWER_UNIT_MW * i32::from((word >> shift) as u16 as i16)
}

fn put_i32(params: &mut [u8], at: usize, value: i32) {
    idx::put_u32(params, at, value as u32);
}

/// Case 3: the Dynamic Boost offsets of the 2.x dynamic table.
#[inline(never)]
fn get_dynamic_2x<A: Acpi + ?Sized>(
    support: &mut DsmSupport,
    acpi: &mut A,
    params: &mut [u8],
    scratch: &mut [u8],
) -> NvStatus {
    const TOTAL: usize =
        DYN_2X_HEADER_SIZE + DYN_2X_COMMON_SIZE + DYN_2X_ENTRY_MAX * DYN_2X_ENTRY_SIZE;
    let version = params[off::VERSION];
    let data = &mut scratch[..TOTAL];
    idx::zero(data);
    // `DYNAMIC_PARAMS_HEADER_2X_PACKED`; the common part's input command is GET (0) and the
    // entries are zero.
    data[0] = version;
    data[1] = DYN_2X_HEADER_SIZE as u8;
    data[2] = DYN_2X_COMMON_SIZE as u8;
    data[3] = DYN_2X_ENTRY_SIZE as u8;
    let require_dc_limits_table = u32::from(version) >= TABLE_VERSION_22;
    let allow_dc_ros_override = u32::from(version) >= TABLE_VERSION_23;
    let support_dc_tsp = u32::from(version) >= TABLE_VERSION_24;
    let mut size = TOTAL as u16;
    if support.call(acpi, DSM_REV_2X, DSM_2X_GET_DYNAMIC_PARAMS, data, &mut size) != status::OK {
        return status::NOT_SUPPORTED;
    }
    let size = usize::from(size);
    if size < DYN_2X_HEADER_SIZE + DYN_2X_COMMON_SIZE {
        return status::INVALID_DATA;
    }
    if u32::from(data[0]) != u32::from(version) {
        return status::INVALID_DATA;
    }
    if usize::from(data[1]) != DYN_2X_HEADER_SIZE
        || usize::from(data[2]) != DYN_2X_COMMON_SIZE
        || usize::from(data[3]) != DYN_2X_ENTRY_SIZE
    {
        return status::INVALID_DATA;
    }
    let count = usize::from(data[4]);
    if size < DYN_2X_HEADER_SIZE + DYN_2X_COMMON_SIZE + count * DYN_2X_ENTRY_SIZE {
        return status::INVALID_DATA;
    }
    let common0 = le::u32(data, DYN_2X_HEADER_SIZE);
    for entry in 0..count {
        let at = DYN_2X_HEADER_SIZE + DYN_2X_COMMON_SIZE + entry * DYN_2X_ENTRY_SIZE;
        let param = |n: usize| le::u32(data, at + 4 * n);
        // SBIOS uses 1 for disable.
        params[off::ENABLE_FOR_AC] = u8::from(param(0) & (1 << 8) == 0);
        put_i32(params, off::CTGP_OFFSET, mw(common0, 0));
        put_i32(params, off::TARGET_TPP_OFFSET, mw(param(1), 0));
        put_i32(params, off::MAX_OUTPUT_OFFSET, mw(param(2), 0));
        put_i32(params, off::MIN_OUTPUT_OFFSET, mw(param(3), 0));
        params[off::ENABLE_FOR_DC] = u8::from(param(0) & (1 << 9) == 0);
        put_i32(
            params,
            off::MAX_OUTPUT_BATT_OFFSET,
            QBOOST_LARGE_POSITIVE_MW,
        );
        put_i32(params, off::MIN_OUTPUT_BATT_OFFSET, 0);
        if !require_dc_limits_table {
            // Stock reads the DC CTGP offset from the request's common block (`common`), not the
            // reply's (`commonOut`); the request's is the GET command, so this is always 0.
            put_i32(params, off::CTGP_BATT_OFFSET, 0);
            put_i32(params, off::TARGET_TPP_BATT_OFFSET, mw(param(1), 16));
        }
        if allow_dc_ros_override {
            idx::put_u32(params, off::DC_ROS_RESERVE_OVERRIDE, param(4));
        }
        if support_dc_tsp {
            idx::put_u32(params, off::DC_TSP_LONG, param(5));
            idx::put_u32(params, off::DC_TSP_SHORT, param(6));
        }
    }
    status::OK
}

/// Case 4: the static system-device and controller tables.
#[inline(never)]
fn get_static<A: Acpi + ?Sized>(
    support: &mut DsmSupport,
    acpi: &mut A,
    params: &mut [u8],
    scratch: &mut [u8],
) -> NvStatus {
    let data = &mut scratch[..CONFIG_2X_BUFF_SIZE_MAX];
    idx::zero(data);
    let mut size = CONFIG_2X_BUFF_SIZE_MAX as u16;
    if support.call(
        acpi,
        DSM_REV_2X,
        DSM_2X_GET_STATIC_CONFIG_TABLES,
        data,
        &mut size,
    ) != status::OK
    {
        return status::NOT_SUPPORTED;
    }
    if validate_static(data, size) != status::OK {
        return status::NOT_SUPPORTED;
    }
    // The checksum byte is not part of the tables.
    if parse_static(data, u32::from(size) - 1, params) != status::OK {
        return status::NOT_SUPPORTED;
    }
    status::OK
}

/// `_validateConfigStaticTable_2x`: the size, then the two's-complement checksum in the last byte.
fn validate_static(data: &[u8], size: u16) -> NvStatus {
    if size < CONFIG_2X_BUFF_SIZE_MIN || usize::from(size) > CONFIG_2X_BUFF_SIZE_MAX {
        return status::INVALID_DATA;
    }
    let last = usize::from(size) - 1;
    let mut sum = 0u8;
    for &byte in &data[..last] {
        sum = sum.wrapping_add(byte);
    }
    if (!sum).wrapping_add(1) != data[last] {
        return status::INVALID_DATA;
    }
    status::OK
}

/// `_controllerParseStaticTable_2x`.
fn parse_static(data: &[u8], size: u32, params: &mut [u8]) -> NvStatus {
    if size < SYSDEV_HEADER_SIZE {
        return status::NOT_SUPPORTED;
    }
    // Stock ignores the system-device parser's status: on a bad header the controller table is
    // read from offset 0.
    let controller = parse_sysdev(data, params);
    if size < controller {
        return status::NOT_SUPPORTED;
    }
    let table = &data[controller as usize..];
    let size = size - controller;
    let st = parse_controller_v22(table, size, params);
    if st == status::NOT_SUPPORTED {
        return parse_controller_v20(table, size, params);
    }
    st
}

/// `_sysDeviceParseStaticTable_2x`: the CPU and GPU types; the controller table's offset, 0 when
/// the header is not the one it knows.
fn parse_sysdev(data: &[u8], params: &mut [u8]) -> u32 {
    let (version, header, common) = (
        u32::from(le_u8(data, 0)),
        u32::from(le_u8(data, 1)),
        u32::from(le_u8(data, 2)),
    );
    if version != SYSDEV_VERSION_2X || header != SYSDEV_HEADER_SIZE || common != SYSDEV_COMMON_SIZE
    {
        return 0;
    }
    let param0 = le_u8(data, header as usize);
    params[off::CPU_TYPE] = param0 & 0x0f;
    params[off::GPU_TYPE] = param0 >> 4;
    header + common
}

/// A byte, zero past the end (`configReadStructure` reads the caller's whole buffer).
fn le_u8(data: &[u8], at: usize) -> u8 {
    data.get(at).copied().unwrap_or(0)
}

/// `_controllerParseStaticTable_v22`.
fn parse_controller_v22(table: &[u8], size: u32, params: &mut [u8]) -> NvStatus {
    if size < CTRL_V22_HEADER_SIZE {
        return status::NOT_SUPPORTED;
    }
    let version = u32::from(le_u8(table, 0));
    let header = u32::from(le_u8(table, 1));
    let entry_size = u32::from(le_u8(table, 2));
    let count = u32::from(le_u8(table, 3));
    if !matches!(
        version,
        TABLE_VERSION_22 | TABLE_VERSION_23 | TABLE_VERSION_24 | TABLE_VERSION_25
    ) {
        return status::NOT_SUPPORTED;
    }
    if header != CTRL_V22_HEADER_SIZE || entry_size != CTRL_V22_ENTRY_SIZE || count == 0 {
        return status::INVALID_DATA;
    }
    if header + count * entry_size != size {
        return status::INVALID_DATA;
    }
    let mut flags0 = 0u32;
    for entry in 0..count {
        let at = (header + entry * CTRL_V22_ENTRY_SIZE) as usize;
        flags0 = u32::from(le_u8(table, at));
        let param0 = le::u32(table, at + 1);
        match flags0 & 0xf {
            CLASS_PPAB => {
                // `_controllerBuildConfig_StaticTable_v22`, `_controllerBuildQboostConfig_StaticTable_v22`.
                idx::put_u16(params, off::SAMPLING_MULTI, DEFAULT_SAMPLING_MULTIPLIER);
                params[off::FILTER_TYPE] = FILTER_TYPE_EMWA;
                params[off::FILTER_PARAM] = DEFAULT_EWMA_WEIGHT;
                params[off::IS_BOOST_CONTROLLER] = 1;
                idx::put_u16(params, off::INC_RATIO, DEFAULT_INCREASE_GAIN_UFXP4_12);
                idx::put_u16(params, off::DEC_RATIO, DEFAULT_DECREASE_GAIN_UFXP4_12);
                params[off::SUPPORT_BATT] = (param0 & 1) as u8;
            }
            CLASS_CTGP => build_ctgp(params),
            _ => {}
        }
    }
    if version == TABLE_VERSION_25 {
        // The CPU TDP type is read from the last entry's flags, as stock does.
        let control = match (flags0 >> 1) & 0xf {
            1 => 1, // QBOOST_CPU_TDP_CONTROL_TYPE_DC_AC
            _ => 0, // QBOOST_CPU_TDP_CONTROL_TYPE_DC_ONLY
        };
        idx::put_u32(params, off::CPU_TDP_CONTROL_TYPE, control);
    }
    params[off::VERSION] = version as u8;
    idx::put_u16(
        params,
        off::SAMPLING_PERIOD,
        DEFAULT_BASE_SAMPLING_PERIOD_MS,
    );
    status::OK
}

/// `_controllerParseStaticTable_v20`, v2.0 and v2.1 tables.
fn parse_controller_v20(table: &[u8], size: u32, params: &mut [u8]) -> NvStatus {
    if size < CTRL_V20_HEADER_SIZE {
        return status::NOT_SUPPORTED;
    }
    let version = u32::from(le_u8(table, 0));
    let header = u32::from(le_u8(table, 1));
    let common = u32::from(le_u8(table, 2));
    let entry_size = u32::from(le_u8(table, 3));
    let count = u32::from(le_u8(table, 4));
    if !matches!(version, TABLE_VERSION_20 | TABLE_VERSION_21) {
        return status::NOT_SUPPORTED;
    }
    if header != CTRL_V20_HEADER_SIZE
        || common != CTRL_V20_COMMON_SIZE
        || entry_size != CTRL_V20_ENTRY_SIZE
        || count == 0
    {
        return status::INVALID_DATA;
    }
    if header + common + count * entry_size != size {
        return status::INVALID_DATA;
    }
    let period = le::u16(table, header as usize);
    if period == 0 {
        return status::INVALID_DATA;
    }
    idx::put_u16(params, off::SAMPLING_PERIOD, period);
    for entry in 0..count {
        let at = (header + common + entry * CTRL_V20_ENTRY_SIZE) as usize;
        // "1b1w3d": flags0, samplingMulti, filterParams, param0, param1.
        let flags0 = u32::from(le_u8(table, at));
        let sampling_multi = le::u16(table, at + 1);
        let filter = le::u32(table, at + 3);
        let param0 = le::u32(table, at + 7);
        let param1 = le::u32(table, at + 11);
        match flags0 & 0xf {
            CLASS_PPAB => {
                // `_controllerBuildConfig_StaticTable_v20`: the weight and the window size are
                // the same byte of the union.
                idx::put_u16(params, off::SAMPLING_MULTI, sampling_multi);
                params[off::FILTER_TYPE] = filter as u8;
                idx::put_u16(params, off::FILTER_RESERVED, (filter >> 16) as u16);
                params[off::FILTER_PARAM] = (filter >> 8) as u8;
                // `_controllerBuildQboostConfig_StaticTable_v20`.
                params[off::IS_BOOST_CONTROLLER] = 1;
                idx::put_u16(params, off::INC_RATIO, param0 as u16);
                idx::put_u16(params, off::DEC_RATIO, (param0 >> 16) as u16);
                params[off::SUPPORT_BATT] = (param1 & 1) as u8;
            }
            CLASS_CTGP => build_ctgp(params),
            _ => {}
        }
    }
    params[off::VERSION] = version as u8;
    status::OK
}

/// `_controllerBuildCtgpConfig_StaticTable_2x`: a CTGP controller has no Dynamic Boost.
fn build_ctgp(params: &mut [u8]) {
    idx::put_u16(params, off::SAMPLING_MULTI, DEFAULT_SAMPLING_MULTIPLIER);
    params[off::FILTER_TYPE] = FILTER_TYPE_EMWA;
    params[off::FILTER_PARAM] = 0;
    params[off::IS_BOOST_CONTROLLER] = 0;
    idx::put_u16(params, off::INC_RATIO, 0);
    idx::put_u16(params, off::DEC_RATIO, 0);
    params[off::SUPPORT_BATT] = 0;
}

/// Case 5: the DC system power limits (battery state of charge) table.
#[inline(never)]
fn get_dc_limits<A: Acpi + ?Sized>(
    support: &mut DsmSupport,
    acpi: &mut A,
    params: &mut [u8],
    scratch: &mut [u8],
) -> NvStatus {
    const TOTAL: usize =
        DC_LIMITS_HEADER_SIZE as usize + (DC_LIMITS_MAX_ENTRIES * DC_LIMITS_1X_ENTRY_SIZE) as usize;
    let data = &mut scratch[..TOTAL];
    idx::zero(data);
    let mut size = TOTAL as u16;
    if support.call(
        acpi,
        DSM_REV_2X,
        DSM_2X_GET_DC_SYSTEM_POWER_LIMITS_TABLE,
        data,
        &mut size,
    ) != status::OK
    {
        return status::NOT_SUPPORTED;
    }
    let version = u32::from(data[0]);
    params[off::IS_TSP_SUPPORTED] = u8::from(version >= DC_LIMITS_VERSION_20);
    params[off::SYS_PWR_LIMITS_TABLE_VERSION] = version as u8;
    idx::put_u32(params, off::TYPE, SYSPWRLIMIT_TYPE_BASE);
    let entry_size = match version {
        DC_LIMITS_VERSION_10 => DC_LIMITS_1X_ENTRY_SIZE,
        DC_LIMITS_VERSION_20 => DC_LIMITS_2X_ENTRY_SIZE,
        // Any other version: nothing more is read, and the control succeeds.
        _ => return status::OK,
    };
    let header = u32::from(data[1]);
    if header != DC_LIMITS_HEADER_SIZE {
        return status::INVALID_STATE;
    }
    if u32::from(data[2]) != entry_size {
        return status::INVALID_STATE;
    }
    let count = u32::from(data[3]);
    if count > DC_LIMITS_MAX_ENTRIES || count == 0 || count > SYS_PWR_INFO_MAX {
        return status::INVALID_STATE;
    }
    for entry in 0..count {
        let at = (header + entry * entry_size) as usize;
        let out = off::SYS_PWR_GET_INFO + entry as usize * off::SYS_PWR_ENTRY_SIZE;
        let soc = data[at];
        // 1.0: "1b4d", 2.0: "1b2d".
        let (current, rest, min_cpu, max_cpu, short) = if version == DC_LIMITS_VERSION_10 {
            (
                le::u32(data, at + 1),
                le::u32(data, at + 5),
                le::u32(data, at + 9),
                le::u32(data, at + 13),
                0,
            )
        } else {
            (le::u32(data, at + 1), 0, 0, u32::MAX, le::u32(data, at + 5))
        };
        params[out] = soc;
        idx::put_u32(params, out + 4, current);
        idx::put_u32(params, out + 8, rest);
        idx::put_u32(params, out + 12, min_cpu);
        idx::put_u32(params, out + 16, max_cpu);
        idx::put_u32(params, out + 20, short);
    }
    idx::put_u32(params, off::SYS_PWR_INDEX, count);
    // The first threshold is 100 %, and each next one strictly smaller.
    let mut previous = 99u8;
    for entry in 0..count as usize {
        let soc = params[off::SYS_PWR_GET_INFO + entry * off::SYS_PWR_ENTRY_SIZE];
        if entry == 0 {
            if soc != 100 {
                return status::INVALID_STATE;
            }
        } else if soc >= previous {
            return status::INVALID_STATE;
        }
        previous = soc;
    }
    status::OK
}

/// Case 6: asks the firmware to set the CPU's TDP limit to `cpuTdpmw`.
#[inline(never)]
fn cpu_tdp_limit<A: Acpi + ?Sized>(
    support: &mut DsmSupport,
    acpi: &mut A,
    params: &mut [u8],
) -> NvStatus {
    let mut data = [0u8; 7];
    data[0] = CPU_TDP_VERSION;
    data[1] = CPU_TDP_HEADER_SIZE;
    data[2] = CPU_TDP_BODY_SIZE;
    idx::put_u32(&mut data, 3, idx::u32(params, off::CPU_TDP_MW));
    let mut size = 7u16;
    if support.call(
        acpi,
        DSM_REV_2X,
        DSM_2X_CPU_TDP_LIMIT_CONTROL,
        &mut data,
        &mut size,
    ) != status::OK
    {
        return status::NOT_SUPPORTED;
    }
    status::OK
}

/// The client object's commands for a node that has an ACPI path: `0x13b` here, every other
/// command as [`NoObjects`] answers it.
pub struct Client<'a, A: Acpi + ?Sized> {
    pub acpi: &'a mut A,
    /// The cache of the GPU `gpuId` names, `None` when it is not attached.
    pub cache: Option<DsmCache>,
    pub with_1x: bool,
    /// The node's [`SCRATCH_SIZE`] bytes.
    pub scratch: &'a mut [u8],
}

impl<A: Acpi + ?Sized> Objects for Client<'_, A> {
    fn construct(
        &mut self,
        object: &ObjectRef,
        descriptor: &'static ResourceDescriptor,
        params: &mut [u8],
        scope: &Scope,
    ) -> NvStatus {
        NoObjects.construct(object, descriptor, params, scope)
    }
    fn destruct(&mut self, object: &ObjectRef) {
        NoObjects.destruct(object)
    }
    fn control(
        &mut self,
        object: &ObjectRef,
        method: &ControlMethod,
        params: &mut [u8],
    ) -> NvStatus {
        NoObjects.control(object, method, params)
    }
    fn client_control(&mut self, client: u32, cmd: u32, params: &mut [u8]) -> NvStatus {
        if cmd != CMD_GET_POWER_MODE_INFO {
            return NoObjects.client_control(client, cmd, params);
        }
        get_power_mode_info(
            self.acpi,
            self.cache.as_mut(),
            self.with_1x,
            params,
            self.scratch,
        )
    }
}

#[cfg(test)]
#[path = "nvpcf_tests.rs"]
mod tests;
