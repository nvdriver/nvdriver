//! Inputs of the GM107 golden GR context on the legacy (pre-GSP Maxwell) runtime: the active GPCs
//! and TPCs, and the sizes of the three global context buffers, as 580.178.04 derives them.
//!
//! - GPC count: the fuse word `0x2_2430`, bits 4:0 (`_nv018541rm`, as `gr_init` reads it).
//! - TPCs of GPC `g`: `0x50_2608 + g * 0x8000`, bits 4:0 (`_nv033435rm`, as `gr_init` reads it).
//! - Buffer sizes: `gr_global_buffers` with [`GM10X_FAMILY`] (`BUNDLE_CB`, `PAGEPOOL`,
//!   `ATTRIBUTE_CB`), the attribute buffer for the chip maximum of TPCs.
//!
//! The caller maps the buffers and the context into a scratch address space, binds it to FECS and
//! runs [`gr_golden::create_golden_diag_gm107`](super::gr_golden::create_golden_diag_gm107).
use super::gp100_gr_init::read;
use super::gp104_gr_boot::{
    global_ctx_buffers_for_family, REGION_SW_BUNDLE_INIT, REGION_SW_CTX_LOAD, REGION_SW_METHOD_INIT,
};
use super::gr_global_buffers::{pagepool, GM10X_FAMILY};
use super::gr_golden::{GlobalCtxBuffers, GoldenRegions, Io, GPC_STRIDE, GPC_UNICAST_BASE};
use super::gr_netlist::Netlist;
use crate::rmapi::status::{INVALID_ARGUMENT, INVALID_STATE};
use nv_rs_abi::NvStatus;

/// `_nv018541rm`: the GPC count, bits 4:0.
const FUSE_GPC_COUNT: u32 = 0x2_2430;
/// `_nv033435rm`: the TPC count of a GPC, bits 4:0, at this offset in its unicast window.
const GPC_TPC_COUNT: u32 = 0x2608;
/// GM107 and GM108 have one GPC; a GM10x never has more than this.
pub const MAX_GPCS: u32 = 2;
/// At most five TPCs per GM10x GPC.
pub const MAX_TPCS_PER_GPC: u32 = 5;
const PAGE: u64 = 0x1000;

/// The geometry fields of [`GoldenRegions`] from the hardware, with the netlist's regions 4, 5
/// and 7 (`sw_bundle_init`, `sw_ctx_load`, `sw_method_init`). Their shape is checked by
/// `validate_regions_gm107` before the golden sequence uses them. `INVALID_ARGUMENT` when the
/// netlist lacks one, `INVALID_STATE` when the counts are not a GM10x's.
pub fn regions<'a, I: Io>(io: &mut I, netlist: &'a [u8]) -> Result<GoldenRegions<'a>, NvStatus> {
    let parsed = Netlist::parse(
        netlist,
        crate::gpu::legacy_hal::pre_gsp_boot::GM107_GR_NETLIST_LIMITS,
    )
    .map_err(|_| INVALID_ARGUMENT)?;
    let region = |id| parsed.get(id).map(|r| r.bytes).ok_or(INVALID_ARGUMENT);
    let (sw_bundle_init, sw_ctx_load, sw_method_init) = (
        region(REGION_SW_BUNDLE_INIT)?,
        region(REGION_SW_CTX_LOAD)?,
        region(REGION_SW_METHOD_INIT)?,
    );
    let gpcs = read(io, FUSE_GPC_COUNT)? & 0x1f;
    if !(1..=MAX_GPCS).contains(&gpcs) {
        return Err(INVALID_STATE);
    }
    let mut regions = GoldenRegions {
        sw_bundle_init,
        sw_ctx_load,
        sw_method_init,
        gpc_count: gpcs as u8,
        ..GoldenRegions::default()
    };
    let mut total = 0u32;
    for gpc in 0..gpcs {
        let tpcs = read(io, GPC_UNICAST_BASE + gpc * GPC_STRIDE + GPC_TPC_COUNT)? & 0x1f;
        if !(1..=MAX_TPCS_PER_GPC).contains(&tpcs) {
            return Err(INVALID_STATE);
        }
        regions.gpc_tpc_counts[gpc as usize] = tpcs as u8;
        total += tpcs;
    }
    regions.tpc_count = total as u8;
    Ok(regions)
}

/// Page-rounded sizes of the three global context buffers.
#[derive(Clone, Copy, Debug)]
pub struct BufferSizes {
    pub bundle: u64,
    pub pagepool: u64,
    pub attrib: u64,
    /// The exact sizes the golden sequence is told (VAs zero).
    exact: GlobalCtxBuffers,
}

impl BufferSizes {
    /// Stock's GM10x sizes. `ATTRIBUTE_CB` is sized for the chip maximum, as stock caches it
    /// before InitLocked (`gr_global_buffers`), not for the active TPCs. `PAGEPOOL` is the size
    /// without `GPU+0x52fc`, the flag stock leaves clear on GM107.
    pub fn gm10x() -> Option<Self> {
        let round = |bytes: u32| u64::from(bytes).div_ceil(PAGE) * PAGE;
        let exact = global_ctx_buffers_for_family(&GM10X_FAMILY, 0, 0, 0)?;
        let pool = pagepool(&GM10X_FAMILY, false)?;
        Some(Self {
            bundle: round(exact.bundle_cb_size),
            pagepool: round(pool.bytes),
            attrib: round(exact.attrib_cb_size),
            exact,
        })
    }

    /// The buffers at `bundle_va`, `pagepool_va` and `attrib_va`, as the golden sequence takes them.
    pub fn at(&self, bundle_va: u64, pagepool_va: u64, attrib_va: u64) -> GlobalCtxBuffers {
        GlobalCtxBuffers {
            bundle_cb_va: bundle_va,
            pagepool_va,
            attrib_cb_va: attrib_va,
            ..self.exact
        }
    }
}

#[cfg(test)]
#[path = "gm107_golden_tests.rs"]
mod tests;
