//! L2 cache layout of each memory partition (FBP) on GM20x, Pascal and Volta, for
//! `NV2080_CTRL_CMD_FB_GET_LTC_INFO_FOR_FBP` (`0x20801328`, 580.178.04 `_nv057670rm`).

const NUM_FBPS: u64 = 0x2_2438; // NV_PTOP_SCAL_NUM_FBPS
const NUM_LTC_PER_FBP: u64 = 0x2_2450; // NV_PTOP_SCAL_NUM_LTC_PER_FBP
const FUSE_FBP: u64 = 0x2_1d38; // NV_FUSE_STATUS_OPT_FBP: 1 = partition disabled
const FUSE_LTC_FBP: u64 = 0x2_1d70; // One word for each partition: 1 = LTC disabled
const CBC_PARAM: u64 = 0x17_e480; // NV_PLTCG_LTCS_LTSS_CBC_PARAM: slices per LTC in [31:28]

const MAX_FBPS: usize = 8;

/// L2 units (LTCs) and L2 slices of each partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L2Layout {
    fbp_mask: u32,
    slice_mask: u32,
    ltc_masks: [u8; MAX_FBPS],
}

impl L2Layout {
    /// Reads the layout after devinit. `None` when one read fails (`try_rd` gives `None`), when a
    /// register does not answer or its value is not possible, and on the other chips: GM107 and
    /// GM108 (`0x110`) need no register. A fuse word of 0 is valid: nothing is disabled.
    pub fn read(architecture: u32, try_rd: impl Fn(u64) -> Option<u32>) -> Option<Self> {
        if !matches!(architecture, 0x120 | 0x130 | 0x140) {
            return None;
        }
        let rd = |offset| try_rd(offset).filter(|v| v >> 20 != 0xbad && *v != u32::MAX);
        let fbps = rd(NUM_FBPS)? & 0x1f;
        let ltcs = rd(NUM_LTC_PER_FBP)? & 0x1f;
        let slices = (rd(CBC_PARAM)? >> 28) * ltcs;
        if !(1..=MAX_FBPS as u32).contains(&fbps) || ltcs > 8 || !(1..32).contains(&slices) {
            return None;
        }
        let mut ltc_masks = [0; MAX_FBPS];
        for (fbp, mask) in (0u64..).zip(ltc_masks.iter_mut().take(fbps as usize)) {
            *mask = (!rd(FUSE_LTC_FBP + 4 * fbp)? & ((1 << ltcs) - 1)) as u8;
        }
        Some(Self {
            fbp_mask: !rd(FUSE_FBP)? & ((1 << fbps) - 1),
            slice_mask: (1 << slices) - 1,
            ltc_masks,
        })
    }

    /// LTC mask and slice mask of one partition; both 0 when the chip has no such partition
    /// (stock divergence SD-122).
    /// As in stock (`_nv044763rm`), a disabled LTC does not change the slice mask.
    pub fn partition(&self, fbp: u8) -> [u32; 2] {
        let Some(&ltcs) = self.ltc_masks.get(usize::from(fbp)) else {
            return [0; 2];
        };
        let present = self.fbp_mask >> fbp & 1 != 0;
        [u32::from(ltcs), if present { self.slice_mask } else { 0 }]
    }
}
