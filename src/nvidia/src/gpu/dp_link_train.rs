//! DisplayPort SST link training: the source-side state machine of DP 1.2 / DP 1.4a
//! (section 3.5.1.2 "Link Training"), independent of the GPU.
//!
//! The hardware sits behind two small traits: [`DpcdAux`] (native AUX reads and writes of the
//! sink's DPCD) and [`DpSorLink`] (the source's link rate, lane count, training pattern and
//! drive levels). The state machine itself is pure: it only calls those traits, so it runs
//! against a simulated sink in the tests and against the GP10x SOR (`gp10x_sor_dp_link`) on
//! hardware. A source write takes effect when it is made: there is no separate commit step
//! (stock's GP10x loop `_nv000913rm` has none).
//!
//! Sequence ([`train_link`]), in the order of stock's `_nv026557rm` / `_nv000913rm`:
//!
//! 1. wake the sink (`0x600` = D0, [`wake_sink`]) and read the receiver capability field (DPCD
//!    `0x000..0x00f`);
//! 2. pick the link configuration: the highest rate and lane count source and sink share, as
//!    long as the mode's bandwidth fits it ([`initial_config`]);
//! 3. clock recovery: the source sends TPS1 at the current drive, [`STEP_SETTLE_US`], then
//!    DPCD `TRAINING_PATTERN_SET` = TPS1 with the lane bytes in one burst (up to
//!    [`DPCD_WRITE_TRIES`] tries); after the read interval, the lane status. Until every lane
//!    has CR_DONE: the sink's ADJUST_REQUEST to the source drive, [`STEP_SETTLE_US`], the lane
//!    bytes, [`STEP_SETTLE_US`], and again; at most [`CR_MAX_SAME_SWING`] tries at one voltage
//!    swing, [`CR_MAX_TRIES`] in all, and stopping when every lane is at the source's maximum
//!    swing;
//! 4. channel equalization with TPS4 when both ends support it, else TPS3, else TPS2: the
//!    source pattern, then `TRAINING_PATTERN_SET`, the read interval, then at most
//!    [`EQ_MAX_TRIES`] rounds of adjust, drive, lane bytes, interval and lane status; failing at
//!    once when clock recovery is lost;
//! 5. on a failure, the next configuration ([`next_fallback`]): a lower rate at the same lane
//!    count, then half the lanes from the highest rate again, skipping every configuration
//!    the mode does not fit;
//! 6. after every configuration, passed or failed, and after a hardware error: DPCD `0x102` = 0
//!    (pattern off, descrambler on) first, then normal video from the source.
//!
//! No TU size, watermark or Main Stream Attributes here: on GP10x SST the SOR derives them from
//! the head raster (stock leaves its MSA / TU registers 0, `[R]`), and the NVKMS path has
//! `dp_dsc::calc_sst_watermark` where a watermark is needed.

use crate::gpu::dp_aux::{is_link_trained, DpcdCaps};
use crate::gpu::dp_dsc;
use nv_rs_abi::NvStatus;

/// DPCD addresses and fields used by link training (DP 1.4a, section 2.9.3).
pub mod dpcd {
    /// Receiver capability field, `0x000..=0x00f`.
    pub const DPCD_REV: u32 = 0x000;
    pub const RECEIVER_CAP_BYTES: usize = 16;
    /// `MAX_LANE_COUNT` (`0x002`) bit 6.
    pub const TPS3_SUPPORTED: u8 = 1 << 6;
    /// `MAX_DOWNSPREAD` (`0x003`) bit 0.
    pub const MAX_DOWNSPREAD_0_5: u8 = 1 << 0;
    /// `MAX_DOWNSPREAD` (`0x003`) bit 7 (DP 1.4).
    pub const TPS4_SUPPORTED: u8 = 1 << 7;
    /// `MAIN_LINK_CHANNEL_CODING` (`0x006`) bit 0: 8b/10b.
    pub const CODING_8B10B: u8 = 1 << 0;
    /// `TRAINING_AUX_RD_INTERVAL` (`0x00e`) bits 6:0.
    pub const AUX_RD_INTERVAL_MASK: u8 = 0x7f;

    pub const LINK_BW_SET: u32 = 0x100;
    pub const LANE_COUNT_SET: u32 = 0x101;
    pub const ENHANCED_FRAME_EN: u8 = 1 << 7;
    pub const TRAINING_PATTERN_SET: u32 = 0x102;
    pub const SCRAMBLING_DISABLE: u8 = 1 << 5;
    pub const TRAINING_LANE0_SET: u32 = 0x103;
    pub const MAX_SWING_REACHED: u8 = 1 << 2;
    pub const PRE_EMPHASIS_SHIFT: u8 = 3;
    pub const MAX_PRE_EMPHASIS_REACHED: u8 = 1 << 5;
    pub const DOWNSPREAD_CTRL: u32 = 0x107;
    pub const SPREAD_AMP_0_5: u8 = 1 << 4;
    /// `MAIN_LINK_CHANNEL_CODING_SET`, the byte after `DOWNSPREAD_CTRL`.
    pub const CHANNEL_CODING_SET: u32 = 0x108;

    /// `LANE0_1_STATUS`; the six status bytes run `0x202..=0x207`.
    pub const LANE0_1_STATUS: u32 = 0x202;
    pub const STATUS_BYTES: usize = 6;
    pub const LANE_CR_DONE: u8 = 1 << 0;
    pub const INTERLANE_ALIGN_DONE: u8 = 1 << 0;
    /// `ADJUST_REQUEST_LANE0_1`; `0x206..=0x207`, the last two of the six status bytes.
    pub const ADJUST_REQUEST_LANE0_1: u32 = 0x206;
    pub const ADJUST_BYTES: usize = 2;

    pub const SET_POWER: u32 = 0x600;
    pub const SET_POWER_D0: u8 = 0x01;
}

/// Clock-recovery tries at one voltage swing before the configuration fails (DP 1.2).
pub const CR_MAX_SAME_SWING: u32 = 5;
/// Clock-recovery tries in all at one configuration (DP 1.4a: ten loop iterations).
pub const CR_MAX_TRIES: u32 = 10;
/// Channel-equalization rounds at one configuration (stock `_nv000913rm`).
pub const EQ_MAX_TRIES: u32 = 6;
/// Tries of the `TRAINING_PATTERN_SET` + lane-set burst that starts clock recovery (stock
/// `_nv000913rm`).
pub const DPCD_WRITE_TRIES: u32 = 3;
/// Tries of the write that wakes the sink: stock's minimum (`_nv001005kms` of nvidia-modeset, which
/// also goes on for at least 2 ms; this many unanswered requests take longer).
pub const WAKE_TRIES: u32 = 40;
/// Wait between a source drive change and the matching DPCD write, and after the lane bytes
/// of a clock-recovery adjust (stock `_nv000913rm`, `os_delay_us(10)`).
pub const STEP_SETTLE_US: u32 = 10;
/// Clock-recovery read interval when the sink does not ask for longer (DP 1.2).
pub const CR_INTERVAL_US: u32 = 100;
/// Channel-equalization read interval when `TRAINING_AUX_RD_INTERVAL` is 0.
pub const EQ_INTERVAL_US: u32 = 400;
/// Unit of a non-zero `TRAINING_AUX_RD_INTERVAL`; values above 4 are reserved and clamped.
pub const AUX_RD_INTERVAL_UNIT_US: u32 = 4000;
const AUX_RD_INTERVAL_MAX: u8 = 4;

/// Main-link rate (8b/10b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkRate {
    Rbr,
    Hbr,
    Hbr2,
    Hbr3,
}

impl LinkRate {
    /// The `LINK_BW_SET` / `MAX_LINK_RATE` code.
    pub const fn bw_code(self) -> u8 {
        match self {
            Self::Rbr => dp_dsc::DP_LINK_BW_1_62 as u8,
            Self::Hbr => dp_dsc::DP_LINK_BW_2_70 as u8,
            Self::Hbr2 => dp_dsc::DP_LINK_BW_5_40 as u8,
            Self::Hbr3 => dp_dsc::DP_LINK_BW_8_10 as u8,
        }
    }

    /// The highest standard rate at or below a raw `MAX_LINK_RATE` byte.
    pub const fn from_max_link_rate(raw: u8) -> Option<Self> {
        match dp_dsc::dp14_norm_link_bw(raw) {
            Some(dp_dsc::DP_LINK_BW_8_10) => Some(Self::Hbr3),
            Some(dp_dsc::DP_LINK_BW_5_40) => Some(Self::Hbr2),
            Some(dp_dsc::DP_LINK_BW_2_70) => Some(Self::Hbr),
            Some(_) => Some(Self::Rbr),
            None => None,
        }
    }

    /// Rate in units of 10 Mb/s per lane (`162`, `270`, `540`, `810`).
    pub const fn rate_10m(self) -> u64 {
        match dp_dsc::dp14_rate_10m(self.bw_code() as u32) {
            Some(r) => r,
            None => 0,
        }
    }

    /// Per-lane bit rate in kb/s, the unit of a link clock (`1_620_000` for RBR).
    pub const fn link_khz(self) -> u32 {
        (self.rate_10m() * 10_000) as u32
    }

    /// The next lower rate.
    pub const fn lower(self) -> Option<Self> {
        match self {
            Self::Rbr => None,
            Self::Hbr => Some(Self::Rbr),
            Self::Hbr2 => Some(Self::Hbr),
            Self::Hbr3 => Some(Self::Hbr2),
        }
    }
}

/// A main-link configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkConfig {
    pub rate: LinkRate,
    /// 1, 2 or 4.
    pub lanes: u8,
    pub enhanced_framing: bool,
    /// The source spreads its link clock (0.5 % down-spread).
    pub downspread: bool,
}

impl LinkConfig {
    /// Usable video bandwidth in bits per second (8b/10b, down-spread margin).
    pub const fn bandwidth_bps(&self) -> u64 {
        dp_dsc::dp14_available_bw_bps(self.rate.rate_10m(), self.lanes as u32, false)
    }

    /// The source's mask of active lanes.
    pub const fn lane_mask(&self) -> u8 {
        match lanes_mask(self.lanes) {
            Some(m) => m,
            None => 0xf,
        }
    }
}

/// Mask of the first `lanes` lanes (bit `n` = lane `n`) for the lane counts DP uses; `None`
/// for any other count.
pub const fn lanes_mask(lanes: u8) -> Option<u8> {
    match lanes {
        1 => Some(0x1),
        2 => Some(0x3),
        4 => Some(0xf),
        _ => None,
    }
}

/// Training pattern, as written to DPCD `TRAINING_PATTERN_SET` and to the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrainingPattern {
    /// No pattern: normal, scrambled video.
    Disabled,
    Tps1,
    Tps2,
    Tps3,
    /// DP 1.4; equalization uses it when both ends support it.
    Tps4,
}

impl TrainingPattern {
    /// `TRAINING_PATTERN_SET`: the pattern in bits 3:0 and, while TPS1..TPS3 run,
    /// `SCRAMBLING_DISABLE` (those are sent unscrambled; TPS4 is scrambled).
    pub const fn dpcd_value(self) -> u8 {
        match self {
            Self::Disabled => 0,
            Self::Tps1 => 1 | dpcd::SCRAMBLING_DISABLE,
            Self::Tps2 => 2 | dpcd::SCRAMBLING_DISABLE,
            Self::Tps3 => 3 | dpcd::SCRAMBLING_DISABLE,
            Self::Tps4 => 7,
        }
    }
}

/// Voltage swing and pre-emphasis level of one lane, `0..=3` each, `swing + pre_emphasis <= 3`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneDrive {
    pub swing: u8,
    pub pre_emphasis: u8,
}

/// What the source can drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceCaps {
    pub max_rate: LinkRate,
    pub max_lanes: u8,
    pub tps3: bool,
    pub tps4: bool,
    pub enhanced_framing: bool,
    pub downspread: bool,
    /// Highest voltage swing level (`0..=3`).
    pub max_swing: u8,
    /// Highest pre-emphasis level (`0..=3`).
    pub max_pre_emphasis: u8,
}

impl LaneDrive {
    /// Applies a sink's request within the source's limits: levels clamped to the source's
    /// maxima and `swing + pre_emphasis <= 3`.
    pub const fn requested(swing: u8, pre_emphasis: u8, src: &SourceCaps) -> Self {
        let swing = if swing > src.max_swing {
            src.max_swing
        } else {
            swing
        };
        let mut pe = if pre_emphasis > src.max_pre_emphasis {
            src.max_pre_emphasis
        } else {
            pre_emphasis
        };
        if swing + pe > 3 {
            pe = 3 - swing;
        }
        Self {
            swing,
            pre_emphasis: pe,
        }
    }

    /// `TRAINING_LANEx_SET`, with MAX_SWING_REACHED at the source's top swing and
    /// MAX_PRE_EMPHASIS_REACHED at the top pre-emphasis for this swing.
    pub const fn dpcd_value(self, src: &SourceCaps) -> u8 {
        let mut v = (self.swing & 3) | ((self.pre_emphasis & 3) << dpcd::PRE_EMPHASIS_SHIFT);
        if self.swing >= src.max_swing {
            v |= dpcd::MAX_SWING_REACHED;
        }
        if self.pre_emphasis >= src.max_pre_emphasis || self.swing + self.pre_emphasis >= 3 {
            v |= dpcd::MAX_PRE_EMPHASIS_REACHED;
        }
        v
    }
}

/// The sink's receiver capabilities that training uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkCaps {
    /// `DPCD_REV`, `MAX_LINK_RATE`, `MAX_LANE_COUNT`, enhanced framing.
    pub base: DpcdCaps,
    pub tps3: bool,
    pub tps4: bool,
    pub max_downspread: bool,
    pub coding_8b10b: bool,
    /// `TRAINING_AUX_RD_INTERVAL` bits 6:0.
    pub aux_rd_interval: u8,
}

impl SinkCaps {
    /// Decodes DPCD `0x000..=0x00f`. `None` for a sink without a usable rate or lane count.
    pub fn parse(raw: &[u8; dpcd::RECEIVER_CAP_BYTES]) -> Option<Self> {
        let base = DpcdCaps::parse(&[raw[0], raw[1], raw[2], raw[3]]);
        if base.dpcd_rev == 0
            || LinkRate::from_max_link_rate(base.max_link_rate_270mhz).is_none()
            || dp_dsc::dp14_norm_lanes(base.max_lane_count).is_none()
        {
            return None;
        }
        Some(Self {
            base,
            tps3: raw[2] & dpcd::TPS3_SUPPORTED != 0,
            tps4: raw[3] & dpcd::TPS4_SUPPORTED != 0,
            max_downspread: raw[3] & dpcd::MAX_DOWNSPREAD_0_5 != 0,
            coding_8b10b: raw[6] & dpcd::CODING_8B10B != 0,
            aux_rd_interval: raw[0x0e] & dpcd::AUX_RD_INTERVAL_MASK,
        })
    }

    pub const fn max_rate(&self) -> LinkRate {
        match LinkRate::from_max_link_rate(self.base.max_link_rate_270mhz) {
            Some(r) => r,
            None => LinkRate::Rbr,
        }
    }

    pub const fn max_lanes(&self) -> u8 {
        match dp_dsc::dp14_norm_lanes(self.base.max_lane_count) {
            Some(n) => n as u8,
            None => 1,
        }
    }

    const fn interval_units(&self) -> u32 {
        let i = if self.aux_rd_interval > AUX_RD_INTERVAL_MAX {
            AUX_RD_INTERVAL_MAX
        } else {
            self.aux_rd_interval
        };
        i as u32
    }

    /// Wait before reading the clock-recovery status: 100 us, or the sink's interval on a
    /// DP 1.2/1.3 sink (DP 1.4 fixed CR at 100 us).
    pub const fn cr_interval_us(&self) -> u32 {
        if self.base.dpcd_rev >= 0x14 || self.interval_units() == 0 {
            CR_INTERVAL_US
        } else {
            self.interval_units() * AUX_RD_INTERVAL_UNIT_US
        }
    }

    /// Wait before reading the channel-equalization status.
    pub const fn eq_interval_us(&self) -> u32 {
        if self.interval_units() == 0 {
            EQ_INTERVAL_US
        } else {
            self.interval_units() * AUX_RD_INTERVAL_UNIT_US
        }
    }
}

/// DPCD `0x202..=0x207`: lane status, alignment and the sink's adjust requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneStatus {
    raw: [u8; dpcd::STATUS_BYTES],
}

impl LaneStatus {
    pub const fn new(raw: [u8; dpcd::STATUS_BYTES]) -> Self {
        Self { raw }
    }

    /// Status nibble of `lane` (`0..=3`): CR_DONE, CHANNEL_EQ_DONE, SYMBOL_LOCKED.
    pub const fn lane(&self, lane: usize) -> u8 {
        if lane >= 4 {
            return 0;
        }
        (self.raw[lane / 2] >> ((lane % 2) * 4)) & 0x0f
    }

    /// Clock recovery done on lanes `0..lanes`.
    pub const fn cr_done(&self, lanes: u8) -> bool {
        if lanes == 0 || lanes > 4 {
            return false;
        }
        let mut l = 0usize;
        while l < lanes as usize {
            if self.lane(l) & dpcd::LANE_CR_DONE == 0 {
                return false;
            }
            l += 1;
        }
        true
    }

    /// CR, EQ and symbol lock on lanes `0..lanes` plus inter-lane alignment.
    pub fn eq_done(&self, lanes: u8) -> bool {
        is_link_trained(lanes, self.raw[0], self.raw[1], self.raw[2])
    }

    /// The sink's requested `(swing, pre-emphasis)` for `lane` (`ADJUST_REQUEST_LANEx_y`).
    pub const fn adjust(&self, lane: usize) -> (u8, u8) {
        if lane >= 4 {
            return (0, 0);
        }
        let b = self.raw[4 + lane / 2] >> ((lane % 2) * 4);
        (b & 0x3, (b >> 2) & 0x3)
    }
}

/// Native DPCD access over AUX. A transfer is at most 16 bytes; an implementation fails a
/// NACK, a DEFER it gave up on, or a short reply.
pub trait DpcdAux {
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus>;
    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus>;
}

/// The source side of one DP link. Every operation takes effect when it returns.
pub trait DpSorLink {
    /// Programs the active lanes and the link rate.
    fn set_link_config(&mut self, cfg: &LinkConfig) -> Result<(), NvStatus>;
    /// Selects the pattern the source transmits.
    fn set_training_pattern(&mut self, pattern: TrainingPattern) -> Result<(), NvStatus>;
    /// Programs the drive levels of lanes `0..lanes`.
    fn set_drive(&mut self, lanes: u8, drive: &[LaneDrive; 4]) -> Result<(), NvStatus>;
    /// Takes the link down after training failed for good.
    fn link_off(&mut self) -> Result<(), NvStatus>;
    fn delay_us(&mut self, us: u32);
}

/// Why training ended without a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrainError {
    /// A hardware or AUX access failed.
    Hw(NvStatus),
    /// The receiver capability field is unusable (no DPCD, rate or lane count).
    BadCaps,
    /// The mode does not fit the best configuration source and sink share.
    ModeTooLarge,
    /// Every configuration the mode fits failed.
    Exhausted,
    /// The fixed configuration asked of [`train_link_fixed`] is beyond what source and sink
    /// share.
    Unsupported,
}

impl From<NvStatus> for TrainError {
    fn from(s: NvStatus) -> Self {
        Self::Hw(s)
    }
}

/// A trained link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trained {
    pub config: LinkConfig,
    pub drive: [LaneDrive; 4],
    /// Configurations tried, the trained one included.
    pub attempts: u8,
}

/// Where one configuration failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepFail {
    ClockRecovery,
    ChannelEq,
}

const fn common_rate(src: &SourceCaps, sink: &SinkCaps) -> LinkRate {
    let s = sink.max_rate();
    if (src.max_rate as u8) < (s as u8) {
        src.max_rate
    } else {
        s
    }
}

const fn config(rate: LinkRate, lanes: u8, src: &SourceCaps, sink: &SinkCaps) -> LinkConfig {
    LinkConfig {
        rate,
        lanes,
        enhanced_framing: src.enhanced_framing && sink.base.enhanced_framing,
        downspread: src.downspread && sink.max_downspread,
    }
}

/// The mode (`pclk_khz` at `bpp` bits per pixel) fits `cfg`. A product that does not fit in
/// 64 bits does not fit any link.
pub const fn mode_fits(cfg: &LinkConfig, pclk_khz: u32, bpp: u32) -> bool {
    match ((pclk_khz as u64) * 1000).checked_mul(bpp as u64) {
        Some(bps) => bps < cfg.bandwidth_bps(),
        None => false,
    }
}

/// The first configuration to train: the best rate and lane count source and sink share,
/// `None` when the mode does not fit it.
pub fn initial_config(
    src: &SourceCaps,
    sink: &SinkCaps,
    pclk_khz: u32,
    bpp: u32,
) -> Option<LinkConfig> {
    let lanes = if src.max_lanes < sink.max_lanes() {
        src.max_lanes
    } else {
        sink.max_lanes()
    };
    let lanes = match lanes {
        4.. => 4,
        2 | 3 => 2,
        _ => 1,
    };
    let cfg = config(common_rate(src, sink), lanes, src, sink);
    if mode_fits(&cfg, pclk_khz, bpp) {
        Some(cfg)
    } else {
        None
    }
}

/// The configuration after `cfg` failed: a lower rate at the same lane count, else half the
/// lanes from the best shared rate; only configurations the mode fits.
pub fn next_fallback(
    cfg: &LinkConfig,
    src: &SourceCaps,
    sink: &SinkCaps,
    pclk_khz: u32,
    bpp: u32,
) -> Option<LinkConfig> {
    if let Some(rate) = cfg.rate.lower() {
        let c = config(rate, cfg.lanes, src, sink);
        if mode_fits(&c, pclk_khz, bpp) {
            return Some(c);
        }
    }
    if cfg.lanes <= 1 {
        return None;
    }
    // A lower rate at half the lanes carries even less, so only the best rate is a candidate.
    let c = config(common_rate(src, sink), cfg.lanes / 2, src, sink);
    if mode_fits(&c, pclk_khz, bpp) {
        Some(c)
    } else {
        None
    }
}

/// `request` until it succeeds, at most `tries` times; the last error.
fn retried(tries: u32, mut request: impl FnMut() -> Result<(), NvStatus>) -> Result<(), NvStatus> {
    let mut n = 1u32;
    loop {
        match request() {
            Err(_) if n < tries => n += 1,
            r => return r,
        }
    }
}

/// Wakes the sink: `SET_POWER` = D0 until it answers. This goes before any other request to a dark
/// link (stock `_nv001005kms`): a sink sleeps once its link is gone, and does not answer the
/// request that wakes it (seen on a DisplayPort to VGA adapter; it answered the next one).
pub fn wake_sink<A: DpcdAux>(aux: &mut A) -> Result<(), NvStatus> {
    retried(WAKE_TRIES, || {
        aux.dpcd_write(dpcd::SET_POWER, &[dpcd::SET_POWER_D0])
    })
}

/// Reads and decodes the receiver capability field.
pub fn read_sink_caps<A: DpcdAux>(aux: &mut A) -> Result<SinkCaps, TrainError> {
    let mut raw = [0u8; dpcd::RECEIVER_CAP_BYTES];
    aux.dpcd_read(dpcd::DPCD_REV, &mut raw)?;
    SinkCaps::parse(&raw).ok_or(TrainError::BadCaps)
}

fn read_status<A: DpcdAux>(aux: &mut A) -> Result<LaneStatus, NvStatus> {
    let mut raw = [0u8; dpcd::STATUS_BYTES];
    aux.dpcd_read(dpcd::LANE0_1_STATUS, &mut raw)?;
    Ok(LaneStatus::new(raw))
}

/// The sink's ADJUST_REQUEST bytes alone (stock `_nv000926rm`), as a [`LaneStatus`] whose lane
/// status bytes are 0.
fn read_adjust<A: DpcdAux>(aux: &mut A) -> Result<LaneStatus, NvStatus> {
    let mut adj = [0u8; dpcd::ADJUST_BYTES];
    aux.dpcd_read(dpcd::ADJUST_REQUEST_LANE0_1, &mut adj)?;
    Ok(LaneStatus::new([0, 0, 0, 0, adj[0], adj[1]]))
}

/// Writes `TRAINING_PATTERN_SET` followed by `TRAINING_LANEx_SET` of every active lane in one
/// AUX burst (`with_pattern`), or the lane bytes alone.
fn write_lane_set<A: DpcdAux>(
    aux: &mut A,
    pattern: Option<TrainingPattern>,
    lanes: u8,
    drive: &[LaneDrive; 4],
    src: &SourceCaps,
) -> Result<(), NvStatus> {
    let mut buf = [0u8; 5];
    let mut n = 0usize;
    if let Some(p) = pattern {
        buf[0] = p.dpcd_value();
        n = 1;
    }
    let mut l = 0usize;
    while l < lanes as usize && l < 4 {
        buf[n] = drive[l].dpcd_value(src);
        n += 1;
        l += 1;
    }
    let addr = if pattern.is_some() {
        dpcd::TRAINING_PATTERN_SET
    } else {
        dpcd::TRAINING_LANE0_SET
    };
    aux.dpcd_write(addr, &buf[..n])
}

/// The sink's adjust requests for lanes `0..lanes`, within the source's limits.
fn adjusted(status: &LaneStatus, lanes: u8, src: &SourceCaps) -> [LaneDrive; 4] {
    let mut d = [LaneDrive::default(); 4];
    let mut l = 0usize;
    while l < lanes as usize && l < 4 {
        let (vs, pe) = status.adjust(l);
        d[l] = LaneDrive::requested(vs, pe, src);
        l += 1;
    }
    d
}

fn all_max_swing(drive: &[LaneDrive; 4], lanes: u8, src: &SourceCaps) -> bool {
    let mut l = 0usize;
    while l < lanes as usize && l < 4 {
        if drive[l].swing < src.max_swing {
            return false;
        }
        l += 1;
    }
    true
}

fn same_swing(a: &[LaneDrive; 4], b: &[LaneDrive; 4], lanes: u8) -> bool {
    let mut l = 0usize;
    while l < lanes as usize && l < 4 {
        if a[l].swing != b[l].swing {
            return false;
        }
        l += 1;
    }
    true
}

/// The `TRAINING_PATTERN_SET` + lane-set burst, up to [`DPCD_WRITE_TRIES`] tries.
fn write_pattern_and_lanes<A: DpcdAux>(
    aux: &mut A,
    pattern: TrainingPattern,
    lanes: u8,
    drive: &[LaneDrive; 4],
    src: &SourceCaps,
) -> Result<(), NvStatus> {
    retried(DPCD_WRITE_TRIES, || {
        write_lane_set(aux, Some(pattern), lanes, drive, src)
    })
}

/// New drive levels on both ends: the source, [`STEP_SETTLE_US`], then `TRAINING_LANEx_SET`
/// (stock `_nv000932rm`).
fn apply_drive<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    lanes: u8,
    drive: &[LaneDrive; 4],
    src: &SourceCaps,
) -> Result<(), NvStatus> {
    hw.set_drive(lanes, drive)?;
    hw.delay_us(STEP_SETTLE_US);
    write_lane_set(hw, None, lanes, drive, src)
}

/// Clock recovery (DP 1.4a 3.5.1.2.2). `Ok(Err(_))` is a training failure, `Err` a hardware
/// one.
fn clock_recovery<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    cfg: &LinkConfig,
    sink: &SinkCaps,
    src: &SourceCaps,
    drive: &mut [LaneDrive; 4],
) -> Result<Result<(), StepFail>, NvStatus> {
    let lanes = cfg.lanes;
    hw.set_training_pattern(TrainingPattern::Tps1)?;
    hw.set_drive(lanes, drive)?;
    hw.delay_us(STEP_SETTLE_US);
    write_pattern_and_lanes(hw, TrainingPattern::Tps1, lanes, drive, src)?;
    let mut same = 1u32;
    let mut tries = 0u32;
    loop {
        hw.delay_us(sink.cr_interval_us());
        let status = read_status(hw)?;
        if status.cr_done(lanes) {
            return Ok(Ok(()));
        }
        tries += 1;
        if tries >= CR_MAX_TRIES || all_max_swing(drive, lanes, src) {
            return Ok(Err(StepFail::ClockRecovery));
        }
        let next = adjusted(&read_adjust(hw)?, lanes, src);
        if same_swing(&next, drive, lanes) {
            same += 1;
            if same > CR_MAX_SAME_SWING {
                return Ok(Err(StepFail::ClockRecovery));
            }
        } else {
            same = 1;
        }
        *drive = next;
        apply_drive(hw, lanes, drive, src)?;
        hw.delay_us(STEP_SETTLE_US);
    }
}

/// The equalization pattern: TPS4 when both ends support it, else TPS3, else TPS2 (stock's
/// pick, `_nv023342rm`).
pub const fn eq_pattern(src: &SourceCaps, sink: &SinkCaps) -> TrainingPattern {
    if src.tps4 && sink.tps4 {
        TrainingPattern::Tps4
    } else if src.tps3 && sink.tps3 {
        TrainingPattern::Tps3
    } else {
        TrainingPattern::Tps2
    }
}

/// Channel equalization (DP 1.4a 3.5.1.2.3).
fn channel_eq<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    cfg: &LinkConfig,
    sink: &SinkCaps,
    src: &SourceCaps,
    drive: &mut [LaneDrive; 4],
) -> Result<Result<(), StepFail>, NvStatus> {
    let lanes = cfg.lanes;
    let pattern = eq_pattern(src, sink);
    hw.set_training_pattern(pattern)?;
    hw.dpcd_write(dpcd::TRAINING_PATTERN_SET, &[pattern.dpcd_value()])?;
    hw.delay_us(sink.eq_interval_us());
    let mut tries = 0u32;
    while tries < EQ_MAX_TRIES {
        *drive = adjusted(&read_adjust(hw)?, lanes, src);
        apply_drive(hw, lanes, drive, src)?;
        hw.delay_us(sink.eq_interval_us());
        let status = read_status(hw)?;
        if !status.cr_done(lanes) {
            return Ok(Err(StepFail::ClockRecovery));
        }
        if status.eq_done(lanes) {
            return Ok(Ok(()));
        }
        tries += 1;
    }
    Ok(Err(StepFail::ChannelEq))
}

/// Turns the training pattern off on both ends, sink first as stock (`_nv026557rm`):
/// `TRAINING_PATTERN_SET` = 0 (pattern off, descrambler on), then normal video from the
/// source. The DPCD write gets up to [`DPCD_WRITE_TRIES`] tries, as the TPS1 burst does; the
/// source is switched back even when every try fails; the first error is returned.
fn pattern_off<H: DpcdAux + DpSorLink>(hw: &mut H) -> Result<(), NvStatus> {
    let sink = retried(DPCD_WRITE_TRIES, || {
        hw.dpcd_write(
            dpcd::TRAINING_PATTERN_SET,
            &[TrainingPattern::Disabled.dpcd_value()],
        )
    });
    let source = hw.set_training_pattern(TrainingPattern::Disabled);
    sink.and(source)
}

/// Trains `cfg`: link configuration on both ends, clock recovery, channel equalization.
fn try_config<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    cfg: &LinkConfig,
    sink: &SinkCaps,
    src: &SourceCaps,
) -> Result<Result<[LaneDrive; 4], StepFail>, NvStatus> {
    hw.set_link_config(cfg)?;
    let mut lane_count = cfg.lanes;
    if cfg.enhanced_framing {
        lane_count |= dpcd::ENHANCED_FRAME_EN;
    }
    hw.dpcd_write(dpcd::LINK_BW_SET, &[cfg.rate.bw_code(), lane_count])?;
    let spread = if cfg.downspread {
        dpcd::SPREAD_AMP_0_5
    } else {
        0
    };
    if sink.coding_8b10b {
        hw.dpcd_write(dpcd::DOWNSPREAD_CTRL, &[spread, dpcd::CODING_8B10B])?;
    } else {
        hw.dpcd_write(dpcd::DOWNSPREAD_CTRL, &[spread])?;
    }
    let mut drive = [LaneDrive::default(); 4];
    if let Err(f) = clock_recovery(hw, cfg, sink, src, &mut drive)? {
        return Ok(Err(f));
    }
    if let Err(f) = channel_eq(hw, cfg, sink, src, &mut drive)? {
        return Ok(Err(f));
    }
    Ok(Ok(drive))
}

/// Trains the link for a mode of `pclk_khz` at `bpp` bits per pixel.
pub fn train_link<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    src: &SourceCaps,
    pclk_khz: u32,
    bpp: u32,
) -> Result<Trained, TrainError> {
    wake_sink(hw)?;
    let sink = read_sink_caps(hw)?;
    let cfg = initial_config(src, &sink, pclk_khz, bpp).ok_or(TrainError::ModeTooLarge)?;
    train_from(hw, src, &sink, cfg, pclk_khz, bpp, true)
}

/// Trains exactly `want`, with no fallback to another rate or lane count: for a caller that
/// cannot reconfigure the head and transport with the link, such as a retrain of a running
/// link in place. `Unsupported` before any write when source and sink do not share `want`,
/// `ModeTooLarge` when the mode does not fit it, `Exhausted` when the one attempt fails.
pub fn train_link_fixed<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    src: &SourceCaps,
    want: &LinkConfig,
    pclk_khz: u32,
    bpp: u32,
) -> Result<Trained, TrainError> {
    let sink = read_sink_caps(hw)?;
    let shared = lanes_mask(want.lanes).is_some()
        && want.lanes <= src.max_lanes
        && want.lanes <= sink.max_lanes()
        && (want.rate as u8) <= (common_rate(src, &sink) as u8)
        && (!want.enhanced_framing || (src.enhanced_framing && sink.base.enhanced_framing))
        && (!want.downspread || (src.downspread && sink.max_downspread));
    if !shared {
        return Err(TrainError::Unsupported);
    }
    if !mode_fits(want, pclk_khz, bpp) {
        return Err(TrainError::ModeTooLarge);
    }
    wake_sink(hw)?;
    train_from(hw, src, &sink, *want, pclk_khz, bpp, false)
}

/// Trains `cfg`, then each fallback the mode fits when `fallback`.
fn train_from<H: DpcdAux + DpSorLink>(
    hw: &mut H,
    src: &SourceCaps,
    sink: &SinkCaps,
    mut cfg: LinkConfig,
    pclk_khz: u32,
    bpp: u32,
    fallback: bool,
) -> Result<Trained, TrainError> {
    let mut attempts = 0u8;
    loop {
        attempts = attempts.saturating_add(1);
        let result = try_config(hw, &cfg, sink, src);
        let off = pattern_off(hw);
        let result = result?;
        off?;
        if let Ok(drive) = result {
            return Ok(Trained {
                config: cfg,
                drive,
                attempts,
            });
        }
        let next = if fallback {
            next_fallback(&cfg, src, sink, pclk_khz, bpp)
        } else {
            None
        };
        match next {
            Some(next) => cfg = next,
            None => {
                hw.link_off()?;
                return Err(TrainError::Exhausted);
            }
        }
    }
}

#[cfg(test)]
#[path = "dp_link_train_tests.rs"]
mod tests;
