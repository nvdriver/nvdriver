//! Link training against a simulated DP sink. The sink keeps its own DPCD, answers the lane
//! status from what both ends were programmed with, and records every step, so a test sees
//! the whole conversation. All capability bytes are synthetic.
extern crate std;
use super::*;
use crate::nvkms::modes::NvkmsModeTiming;
use std::vec;
use std::vec::Vec;

/// What the AUX driver returns for a request the sink did not answer (`AuxError::HwError`).
const UNANSWERED: NvStatus = NvStatus(crate::gpu::display::display_channels::NV_ERR_GENERIC);

const SRC: SourceCaps = SourceCaps {
    max_rate: LinkRate::Hbr2,
    max_lanes: 4,
    tps3: true,
    tps4: false,
    enhanced_framing: true,
    downspread: false,
    max_swing: 3,
    max_pre_emphasis: 3,
};

fn timing(pclk_khz: u32, h: [u32; 4], v: [u32; 4]) -> NvkmsModeTiming {
    NvkmsModeTiming {
        pixel_clock_khz: pclk_khz,
        hdisplay: h[0],
        hsync_start: h[1],
        hsync_end: h[2],
        htotal: h[3],
        vdisplay: v[0],
        vsync_start: v[1],
        vsync_end: v[2],
        vtotal: v[3],
        ..NvkmsModeTiming::default()
    }
}

/// 3840x2160@60 reduced blanking (533.25 MHz): needs HBR2 x4.
fn uhd60() -> NvkmsModeTiming {
    timing(533_250, [3840, 3888, 3920, 4000], [2160, 2163, 2168, 2222])
}

fn fhd60() -> NvkmsModeTiming {
    timing(148_500, [1920, 2008, 2052, 2200], [1080, 1084, 1089, 1125])
}

/// Receiver capabilities: DPCD 1.2, `rate` x `lanes`, enhanced framing, 8b/10b.
fn caps(rate: LinkRate, lanes: u8, tps3: bool) -> [u8; dpcd::RECEIVER_CAP_BYTES] {
    let mut c = [0u8; dpcd::RECEIVER_CAP_BYTES];
    c[0] = 0x12;
    c[1] = rate.bw_code();
    c[2] = lanes | 0x80 | if tps3 { dpcd::TPS3_SUPPORTED } else { 0 };
    c[3] = dpcd::MAX_DOWNSPREAD_0_5;
    c[6] = dpcd::CODING_8B10B;
    c
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ev {
    LinkConfig(LinkRate, u8),
    SorPattern(TrainingPattern),
    Drive([LaneDrive; 4]),
    LinkOff,
    Status,
    Adjust,
    Write(u32, u8),
}

struct SimSink {
    dpcd: [u8; 0x700],
    /// Clock recovery locks only at or below this rate.
    cr_max_rate: LinkRate,
    /// Lanes at or above this index never lock.
    good_lanes: u8,
    /// Swing level each lane needs for clock recovery.
    cr_swing: u8,
    /// Pre-emphasis level each lane needs for equalization.
    eq_pre_emphasis: u8,
    /// Requests of any kind the sleeping sink leaves without an answer.
    asleep: u32,
    /// Sink fails an AUX read of this address.
    fail_read: Option<u32>,
    /// Sink fails this many AUX writes to `TRAINING_PATTERN_SET`.
    fail_pattern_writes: u32,
    /// Sink fails this many AUX writes that turn the pattern off (`TRAINING_PATTERN_SET` = 0).
    fail_pattern_off_writes: u32,
    // Source side as programmed; in effect at once.
    sor_cfg: Option<LinkConfig>,
    sor_pattern: TrainingPattern,
    sor_drive: [LaneDrive; 4],
    log: Vec<Ev>,
    delay_total: u64,
}

impl SimSink {
    fn new(rate: LinkRate, lanes: u8, tps3: bool) -> Self {
        let mut dpcd = [0u8; 0x700];
        let c = caps(rate, lanes, tps3);
        dpcd[..c.len()].copy_from_slice(&c);
        Self {
            dpcd,
            cr_max_rate: LinkRate::Hbr3,
            good_lanes: 4,
            cr_swing: 0,
            eq_pre_emphasis: 0,
            asleep: 0,
            fail_read: None,
            fail_pattern_writes: 0,
            fail_pattern_off_writes: 0,
            sor_cfg: None,
            sor_pattern: TrainingPattern::Disabled,
            sor_drive: [LaneDrive::default(); 4],
            log: Vec::new(),
            delay_total: 0,
        }
    }

    fn sink_rate(&self) -> Option<LinkRate> {
        [LinkRate::Rbr, LinkRate::Hbr, LinkRate::Hbr2, LinkRate::Hbr3]
            .into_iter()
            .find(|r| r.bw_code() == self.dpcd[0x100])
    }

    fn sink_lanes(&self) -> u8 {
        self.dpcd[0x101] & 0x1f
    }

    fn sink_pattern(&self) -> u8 {
        self.dpcd[0x102] & 0xf
    }

    fn sink_lane_drive(&self, l: usize) -> LaneDrive {
        let b = self.dpcd[0x103 + l];
        LaneDrive {
            swing: b & 3,
            pre_emphasis: (b >> 3) & 3,
        }
    }

    /// Both ends agree on the rate, lane count, pattern and the drive of lane `l`.
    fn consistent(&self, l: usize) -> bool {
        let Some(cfg) = self.sor_cfg else {
            return false;
        };
        let pattern_ok = matches!(
            (self.sor_pattern, self.sink_pattern()),
            (TrainingPattern::Tps1, 1)
                | (TrainingPattern::Tps2, 2)
                | (TrainingPattern::Tps3, 3)
                | (TrainingPattern::Tps4, 7)
        );
        Some(cfg.rate) == self.sink_rate()
            && cfg.lanes == self.sink_lanes()
            && pattern_ok
            && self.sor_drive[l] == self.sink_lane_drive(l)
    }

    fn status(&self) -> [u8; 6] {
        let lanes = self.sink_lanes() as usize;
        let rate_ok = self.sink_rate().is_some_and(|r| r <= self.cr_max_rate);
        let eq_pattern = self.sink_pattern() >= 2;
        let mut s = [0u8; 6];
        let mut all_eq = lanes > 0;
        for l in 0..lanes.min(4) {
            let d = self.sink_lane_drive(l);
            let cr = rate_ok
                && (l as u8) < self.good_lanes
                && self.consistent(l)
                && d.swing >= self.cr_swing;
            let eq = cr && eq_pattern && d.pre_emphasis >= self.eq_pre_emphasis;
            all_eq &= eq;
            let nib = (cr as u8) | if eq { 0x6 } else { 0 };
            s[l / 2] |= nib << ((l % 2) * 4);
            // Ask for one more swing level until clock recovery, then for pre-emphasis.
            let (vs, pe) = if !cr {
                ((d.swing + 1).min(3), d.pre_emphasis.min(2 - d.swing.min(2)))
            } else if eq_pattern && !eq {
                (d.swing, (d.pre_emphasis + 1).min(3 - d.swing))
            } else {
                (d.swing, d.pre_emphasis)
            };
            s[4 + l / 2] |= (vs | (pe << 2)) << ((l % 2) * 4);
        }
        if all_eq {
            s[2] |= dpcd::INTERLANE_ALIGN_DONE;
        }
        s
    }

    fn sor_patterns(&self) -> Vec<TrainingPattern> {
        self.log
            .iter()
            .filter_map(|e| match e {
                Ev::SorPattern(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    fn link_configs(&self) -> Vec<(LinkRate, u8)> {
        self.log
            .iter()
            .filter_map(|e| match e {
                Ev::LinkConfig(r, l) => Some((*r, *l)),
                _ => None,
            })
            .collect()
    }

    fn writes_to(&self, addr: u32) -> Vec<u8> {
        self.log
            .iter()
            .filter_map(|e| match e {
                Ev::Write(a, v) if *a == addr => Some(*v),
                _ => None,
            })
            .collect()
    }

    fn count(&self, ev: Ev) -> usize {
        self.log.iter().filter(|e| **e == ev).count()
    }

    /// Whether the sink is awake for this request.
    fn answers(&mut self) -> Result<(), NvStatus> {
        if self.asleep > 0 {
            self.asleep -= 1;
            return Err(UNANSWERED);
        }
        Ok(())
    }
}

impl DpcdAux for SimSink {
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus> {
        assert!(!buf.is_empty() && buf.len() <= 16);
        self.answers()?;
        if self.fail_read == Some(addr) {
            return Err(crate::rmapi::status::TIMEOUT);
        }
        if addr == dpcd::LANE0_1_STATUS {
            self.log.push(Ev::Status);
            let s = self.status();
            buf.copy_from_slice(&s[..buf.len()]);
            return Ok(());
        }
        if addr == dpcd::ADJUST_REQUEST_LANE0_1 {
            assert_eq!(buf.len(), dpcd::ADJUST_BYTES);
            self.log.push(Ev::Adjust);
            let s = self.status();
            buf.copy_from_slice(&s[4..6]);
            return Ok(());
        }
        let a = addr as usize;
        buf.copy_from_slice(&self.dpcd[a..a + buf.len()]);
        Ok(())
    }

    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus> {
        assert!(!data.is_empty() && data.len() <= 16);
        self.answers()?;
        if addr == dpcd::TRAINING_PATTERN_SET && self.fail_pattern_writes > 0 {
            self.fail_pattern_writes -= 1;
            return Err(crate::rmapi::status::TIMEOUT);
        }
        if addr == dpcd::TRAINING_PATTERN_SET && data[0] == 0 && self.fail_pattern_off_writes > 0 {
            self.fail_pattern_off_writes -= 1;
            return Err(crate::rmapi::status::TIMEOUT);
        }
        for (i, b) in data.iter().enumerate() {
            let a = addr + i as u32;
            self.dpcd[a as usize] = *b;
            self.log.push(Ev::Write(a, *b));
        }
        Ok(())
    }
}

impl DpSorLink for SimSink {
    fn set_link_config(&mut self, cfg: &LinkConfig) -> Result<(), NvStatus> {
        self.sor_cfg = Some(*cfg);
        self.log.push(Ev::LinkConfig(cfg.rate, cfg.lanes));
        Ok(())
    }

    fn set_training_pattern(&mut self, pattern: TrainingPattern) -> Result<(), NvStatus> {
        self.sor_pattern = pattern;
        self.log.push(Ev::SorPattern(pattern));
        Ok(())
    }

    fn set_drive(&mut self, lanes: u8, drive: &[LaneDrive; 4]) -> Result<(), NvStatus> {
        let mut d = [LaneDrive::default(); 4];
        d[..lanes as usize].copy_from_slice(&drive[..lanes as usize]);
        self.sor_drive = d;
        self.log.push(Ev::Drive(d));
        Ok(())
    }

    fn link_off(&mut self) -> Result<(), NvStatus> {
        self.sor_cfg = None;
        self.log.push(Ev::LinkOff);
        Ok(())
    }

    fn delay_us(&mut self, us: u32) {
        self.delay_total += u64::from(us);
    }
}

fn rgb888(t: &NvkmsModeTiming) -> (u32, u32) {
    (t.pixel_clock_khz, 24)
}

#[test]
fn trains_hbr2_x4_first_time_with_tps3() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.cr_swing = 1;
    sink.eq_pre_emphasis = 1;
    let (pclk, bpp) = rgb888(&uhd60());
    let t = train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!(t.config.rate, LinkRate::Hbr2);
    assert_eq!(t.config.lanes, 4);
    assert!(t.config.enhanced_framing);
    assert!(!t.config.downspread, "the source does not spread");
    assert_eq!(t.attempts, 1);
    let want = LaneDrive {
        swing: 1,
        pre_emphasis: 1,
    };
    assert_eq!(t.drive, [want; 4]);
    // Sink woken, link configured, 8b/10b selected, no down-spread.
    assert_eq!(sink.writes_to(dpcd::SET_POWER), vec![1]);
    assert_eq!(sink.writes_to(dpcd::LINK_BW_SET), vec![0x14]);
    assert_eq!(sink.writes_to(dpcd::LANE_COUNT_SET), vec![0x84]);
    assert_eq!(sink.writes_to(dpcd::DOWNSPREAD_CTRL), vec![0]);
    assert_eq!(sink.writes_to(dpcd::CHANNEL_CODING_SET), vec![1]);
    // TPS1 then TPS3, both unscrambled, then pattern off with the descrambler on.
    assert_eq!(
        sink.writes_to(dpcd::TRAINING_PATTERN_SET),
        vec![0x21, 0x23, 0x00]
    );
    assert_eq!(
        sink.sor_patterns(),
        vec![
            TrainingPattern::Tps1,
            TrainingPattern::Tps3,
            TrainingPattern::Disabled
        ]
    );
    assert_eq!(sink.sor_pattern, TrainingPattern::Disabled);
    assert_eq!(sink.count(Ev::LinkOff), 0);
    // Clock recovery as stock: the source pattern and drive first, then the DPCD burst, then
    // the status read; the adjust read only after a failed status.
    let pos = |ev: Ev| sink.log.iter().position(|e| *e == ev).unwrap();
    let tps1 = pos(Ev::SorPattern(TrainingPattern::Tps1));
    let burst = pos(Ev::Write(dpcd::TRAINING_PATTERN_SET, 0x21));
    assert_eq!(sink.log[tps1 + 1], Ev::Drive([LaneDrive::default(); 4]));
    assert_eq!(burst, tps1 + 2);
    assert_eq!(sink.log[burst + 5], Ev::Status);
    assert_eq!(sink.log[burst + 6], Ev::Adjust);
    // Pattern off: the sink first, then the source.
    let off = pos(Ev::Write(dpcd::TRAINING_PATTERN_SET, 0));
    assert_eq!(sink.log[off + 1], Ev::SorPattern(TrainingPattern::Disabled));
    assert_eq!(sink.log.len(), off + 2);
    // CR: 10 us settle, 100 us, one adjust (10 + 10 us), 100 us; EQ: 400 us, one round of
    // 10 + 400 us.
    assert_eq!(sink.delay_total, 10 + 100 + 20 + 100 + 400 + 410);
}

#[test]
fn cr_failing_at_hbr2_falls_back_to_hbr() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.cr_max_rate = LinkRate::Hbr;
    let (pclk, bpp) = rgb888(&fhd60());
    let t = train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!(
        (t.config.rate, t.config.lanes, t.attempts),
        (LinkRate::Hbr, 4, 2)
    );
    assert_eq!(
        sink.link_configs(),
        vec![(LinkRate::Hbr2, 4), (LinkRate::Hbr, 4)]
    );
    assert_eq!(sink.writes_to(dpcd::LINK_BW_SET), vec![0x14, 0x0a]);
    // The failed HBR2 attempt raised the swing to the top and stopped there, without EQ.
    let second = sink
        .log
        .iter()
        .position(|e| *e == Ev::LinkConfig(LinkRate::Hbr, 4))
        .unwrap();
    let hbr2 = &sink.log[..second];
    assert!(!hbr2.contains(&Ev::SorPattern(TrainingPattern::Tps3)));
    let top = LaneDrive {
        swing: 3,
        pre_emphasis: 0,
    };
    assert!(hbr2.contains(&Ev::Drive([top; 4])));
    // Pattern off between the attempts.
    assert_eq!(
        sink.writes_to(dpcd::TRAINING_PATTERN_SET),
        vec![0x21, 0x00, 0x21, 0x23, 0x00]
    );
}

#[test]
fn eq_takes_several_adjust_cycles() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.eq_pre_emphasis = 3;
    let (pclk, bpp) = rgb888(&uhd60());
    let t = train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!(t.attempts, 1);
    let want = LaneDrive {
        swing: 0,
        pre_emphasis: 3,
    };
    assert_eq!(t.drive, [want; 4]);
    // CR: one status read. EQ: each round reads the adjust request first, so pre-emphasis
    // 1, 2, 3 take three rounds, three status reads and three lane-set updates (written
    // alone; the EQ pattern goes to TRAINING_PATTERN_SET by itself).
    assert_eq!(sink.count(Ev::Status), 4);
    assert_eq!(sink.count(Ev::Adjust), 3);
    let pe3 = (3 << dpcd::PRE_EMPHASIS_SHIFT) | dpcd::MAX_PRE_EMPHASIS_REACHED;
    assert_eq!(
        sink.writes_to(dpcd::TRAINING_LANE0_SET),
        vec![0, 0x08, 0x10, pe3]
    );
    // A DP 1.2 sink with no interval: 100 us before the CR read, 400 us after the EQ pattern
    // and before each EQ read, 10 us between each drive change and its DPCD write.
    assert_eq!(sink.delay_total, 10 + 100 + 400 + 3 * (10 + 400));
}

#[test]
fn eq_that_never_converges_stops_after_six_rounds_and_falls_back() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    // Pre-emphasis 3 is only reachable at swing 0, but CR needs swing 1.
    sink.cr_swing = 1;
    sink.eq_pre_emphasis = 3;
    let (pclk, bpp) = rgb888(&fhd60());
    let r = train_link(&mut sink, &SRC, pclk, bpp);
    assert_eq!(r, Err(TrainError::Exhausted));
    // Every rate at 4 lanes, then 2 lanes; 1 lane only at HBR2 (HBR x1 cannot carry it).
    assert_eq!(
        sink.link_configs(),
        vec![
            (LinkRate::Hbr2, 4),
            (LinkRate::Hbr, 4),
            (LinkRate::Rbr, 4),
            (LinkRate::Hbr2, 2),
            (LinkRate::Hbr, 2),
            (LinkRate::Hbr2, 1),
        ]
    );
    // Each config: 2 CR reads + 6 EQ rounds.
    assert_eq!(EQ_MAX_TRIES, 6);
    assert_eq!(sink.count(Ev::Status), 6 * (2 + 6));
    assert_eq!(sink.count(Ev::LinkOff), 1);
    assert_eq!(sink.sor_pattern, TrainingPattern::Disabled);
    assert_eq!(sink.dpcd[dpcd::TRAINING_PATTERN_SET as usize], 0);
}

#[test]
fn sink_without_tps3_equalizes_with_tps2() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, false);
    sink.eq_pre_emphasis = 1;
    let (pclk, bpp) = rgb888(&uhd60());
    let t = train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!((t.config.rate, t.config.lanes), (LinkRate::Hbr2, 4));
    assert_eq!(
        sink.sor_patterns(),
        vec![
            TrainingPattern::Tps1,
            TrainingPattern::Tps2,
            TrainingPattern::Disabled
        ]
    );
    assert_eq!(
        sink.writes_to(dpcd::TRAINING_PATTERN_SET),
        vec![0x21, 0x22, 0x00]
    );
}

#[test]
fn source_without_tps3_equalizes_with_tps2() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    let src = SourceCaps { tps3: false, ..SRC };
    let (pclk, bpp) = rgb888(&fhd60());
    train_link(&mut sink, &src, pclk, bpp).unwrap();
    assert!(sink.sor_patterns().contains(&TrainingPattern::Tps2));
    assert!(!sink.sor_patterns().contains(&TrainingPattern::Tps3));
}

#[test]
fn bad_lanes_force_a_lane_reduction() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.good_lanes = 2;
    let (pclk, bpp) = rgb888(&fhd60());
    let t = train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!(
        (t.config.rate, t.config.lanes, t.attempts),
        (LinkRate::Hbr2, 2, 4)
    );
    assert_eq!(
        sink.link_configs(),
        vec![
            (LinkRate::Hbr2, 4),
            (LinkRate::Hbr, 4),
            (LinkRate::Rbr, 4),
            (LinkRate::Hbr2, 2),
        ]
    );
    assert_eq!(
        sink.writes_to(dpcd::LANE_COUNT_SET),
        vec![0x84, 0x84, 0x84, 0x82]
    );
}

/// A sink that keeps asking for the current levels and never locks.
struct Stuck(SimSink);

impl DpcdAux for Stuck {
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus> {
        self.0.dpcd_read(addr, buf)?;
        if addr == dpcd::LANE0_1_STATUS || addr == dpcd::ADJUST_REQUEST_LANE0_1 {
            buf.fill(0);
        }
        Ok(())
    }
    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus> {
        self.0.dpcd_write(addr, data)
    }
}

impl DpSorLink for Stuck {
    fn set_link_config(&mut self, cfg: &LinkConfig) -> Result<(), NvStatus> {
        self.0.set_link_config(cfg)
    }
    fn set_training_pattern(&mut self, p: TrainingPattern) -> Result<(), NvStatus> {
        self.0.set_training_pattern(p)
    }
    fn set_drive(&mut self, lanes: u8, d: &[LaneDrive; 4]) -> Result<(), NvStatus> {
        self.0.set_drive(lanes, d)
    }
    fn link_off(&mut self) -> Result<(), NvStatus> {
        self.0.link_off()
    }
    fn delay_us(&mut self, us: u32) {
        self.0.delay_us(us)
    }
}

#[test]
fn cr_gives_up_after_five_tries_at_one_swing() {
    let mut s = Stuck(SimSink::new(LinkRate::Rbr, 1, false));
    let r = train_link(&mut s, &SRC, 25_175, 24);
    assert_eq!(r, Err(TrainError::Exhausted));
    assert_eq!(s.0.link_configs(), vec![(LinkRate::Rbr, 1)]);
    assert_eq!(s.0.count(Ev::Status), CR_MAX_SAME_SWING as usize);
}

#[test]
fn mode_larger_than_the_best_link_is_refused_before_training() {
    let mut sink = SimSink::new(LinkRate::Hbr, 4, true);
    let (pclk, bpp) = rgb888(&uhd60());
    assert_eq!(
        train_link(&mut sink, &SRC, pclk, bpp),
        Err(TrainError::ModeTooLarge)
    );
    assert!(sink.link_configs().is_empty());
}

#[test]
fn aux_failure_is_a_hardware_error() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.fail_read = Some(dpcd::LANE0_1_STATUS);
    assert_eq!(
        train_link(&mut sink, &SRC, 148_500, 24),
        Err(TrainError::Hw(crate::rmapi::status::TIMEOUT))
    );
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.dpcd[0] = 0;
    assert_eq!(
        train_link(&mut sink, &SRC, 148_500, 24),
        Err(TrainError::BadCaps)
    );
}

#[test]
fn source_and_sink_limits_cap_the_first_config() {
    let sink = SinkCaps::parse(&caps(LinkRate::Hbr3, 4, true)).unwrap();
    let c = initial_config(&SRC, &sink, 148_500, 24).unwrap();
    assert_eq!((c.rate, c.lanes), (LinkRate::Hbr2, 4));
    let sink = SinkCaps::parse(&caps(LinkRate::Hbr, 2, true)).unwrap();
    let c = initial_config(&SRC, &sink, 148_500, 24).unwrap();
    assert_eq!((c.rate, c.lanes), (LinkRate::Hbr, 2));
    // A non-standard MAX_LINK_RATE rounds down to a standard rate.
    let mut raw = caps(LinkRate::Hbr2, 4, true);
    raw[1] = 0x0c;
    assert_eq!(SinkCaps::parse(&raw).unwrap().max_rate(), LinkRate::Hbr);
}

#[test]
fn fallback_lowers_the_rate_then_halves_the_lanes() {
    use LinkRate::*;
    let sink = SinkCaps::parse(&caps(Hbr2, 4, true)).unwrap();
    let mut order = Vec::new();
    let mut c = initial_config(&SRC, &sink, 25_175, 24);
    while let Some(cfg) = c {
        order.push((cfg.rate, cfg.lanes));
        c = next_fallback(&cfg, &SRC, &sink, 25_175, 24);
    }
    assert_eq!(
        order,
        vec![
            (Hbr2, 4),
            (Hbr, 4),
            (Rbr, 4),
            (Hbr2, 2),
            (Hbr, 2),
            (Rbr, 2),
            (Hbr2, 1),
            (Hbr, 1),
            (Rbr, 1),
        ]
    );
    // 4K60 only fits HBR2 x4: nothing to fall back to.
    let c = initial_config(&SRC, &sink, 533_250, 24).unwrap();
    assert_eq!(next_fallback(&c, &SRC, &sink, 533_250, 24), None);
}

#[test]
fn lane_drive_requests_are_clamped_and_flagged() {
    let src = SourceCaps {
        max_swing: 2,
        max_pre_emphasis: 2,
        ..SRC
    };
    assert_eq!(
        LaneDrive::requested(3, 3, &src),
        LaneDrive {
            swing: 2,
            pre_emphasis: 1
        }
    );
    assert_eq!(LaneDrive::requested(0, 3, &src).pre_emphasis, 2);
    let d = LaneDrive {
        swing: 2,
        pre_emphasis: 1,
    };
    assert_eq!(
        d.dpcd_value(&src),
        2 | dpcd::MAX_SWING_REACHED | (1 << 3) | dpcd::MAX_PRE_EMPHASIS_REACHED
    );
    assert_eq!(LaneDrive::default().dpcd_value(&SRC), 0);
    assert_eq!(TrainingPattern::Tps1.dpcd_value(), 0x21);
    assert_eq!(TrainingPattern::Tps4.dpcd_value(), 0x07);
    assert_eq!(TrainingPattern::Disabled.dpcd_value(), 0x00);
}

#[test]
fn tps4_when_both_ends_support_it() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.dpcd[3] |= dpcd::TPS4_SUPPORTED;
    let src = SourceCaps { tps4: true, ..SRC };
    let (pclk, bpp) = rgb888(&uhd60());
    train_link(&mut sink, &src, pclk, bpp).unwrap();
    assert_eq!(
        sink.sor_patterns(),
        vec![
            TrainingPattern::Tps1,
            TrainingPattern::Tps4,
            TrainingPattern::Disabled
        ]
    );
    // TPS4 is sent scrambled: no SCRAMBLING_DISABLE.
    assert_eq!(
        sink.writes_to(dpcd::TRAINING_PATTERN_SET),
        vec![0x21, 0x07, 0x00]
    );
    // One end without it: TPS3.
    let caps = SinkCaps::parse(&sink.dpcd[..16].try_into().unwrap()).unwrap();
    assert!(caps.tps4);
    assert_eq!(eq_pattern(&SRC, &caps), TrainingPattern::Tps3);
    assert_eq!(eq_pattern(&src, &caps), TrainingPattern::Tps4);
}

#[test]
fn a_sleeping_sink_is_woken_first() {
    for asleep in [1, WAKE_TRIES - 1] {
        let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
        sink.asleep = asleep;
        let (pclk, bpp) = rgb888(&uhd60());
        train_link(&mut sink, &SRC, pclk, bpp).unwrap();
        assert_eq!(sink.log[0], Ev::Write(dpcd::SET_POWER, 1));
    }
}

#[test]
fn a_sink_that_never_wakes_leaves_the_source_alone() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.asleep = WAKE_TRIES;
    let (pclk, bpp) = rgb888(&uhd60());
    assert_eq!(
        train_link(&mut sink, &SRC, pclk, bpp),
        Err(TrainError::Hw(UNANSWERED))
    );
    assert!(sink.log.is_empty());
}

#[test]
fn the_cr_burst_is_tried_three_times() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.fail_pattern_writes = DPCD_WRITE_TRIES - 1;
    let (pclk, bpp) = rgb888(&uhd60());
    train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!(
        sink.writes_to(dpcd::TRAINING_PATTERN_SET),
        vec![0x21, 0x23, 0x00]
    );
}

#[test]
fn a_hardware_error_still_turns_the_pattern_off_on_both_ends() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.fail_pattern_writes = DPCD_WRITE_TRIES;
    let (pclk, bpp) = rgb888(&uhd60());
    assert_eq!(
        train_link(&mut sink, &SRC, pclk, bpp),
        Err(TrainError::Hw(crate::rmapi::status::TIMEOUT))
    );
    assert_eq!(sink.count(Ev::Status), 0);
    assert_eq!(sink.writes_to(dpcd::TRAINING_PATTERN_SET), vec![0x00]);
    assert_eq!(sink.sor_pattern, TrainingPattern::Disabled);
    assert_eq!(sink.count(Ev::LinkOff), 0);
}

#[test]
fn a_transient_pattern_off_failure_is_retried() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.fail_pattern_off_writes = DPCD_WRITE_TRIES - 1;
    let (pclk, bpp) = rgb888(&uhd60());
    train_link(&mut sink, &SRC, pclk, bpp).unwrap();
    assert_eq!(sink.sink_pattern(), 0, "the sink left the pattern");
    assert_eq!(sink.sor_pattern, TrainingPattern::Disabled);
}

#[test]
fn a_pattern_off_that_never_lands_still_switches_the_source_back() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.fail_pattern_off_writes = DPCD_WRITE_TRIES;
    let (pclk, bpp) = rgb888(&uhd60());
    assert_eq!(
        train_link(&mut sink, &SRC, pclk, bpp),
        Err(TrainError::Hw(crate::rmapi::status::TIMEOUT))
    );
    assert_eq!(sink.sor_pattern, TrainingPattern::Disabled);
}

#[test]
fn fixed_training_does_not_fall_back() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    sink.cr_max_rate = LinkRate::Hbr;
    let (pclk, bpp) = rgb888(&fhd60());
    let want = LinkConfig {
        rate: LinkRate::Hbr2,
        lanes: 4,
        enhanced_framing: true,
        downspread: false,
    };
    assert_eq!(
        train_link_fixed(&mut sink, &SRC, &want, pclk, bpp),
        Err(TrainError::Exhausted)
    );
    assert_eq!(sink.link_configs(), vec![(LinkRate::Hbr2, 4)]);
    assert_eq!(sink.writes_to(dpcd::LINK_BW_SET), vec![0x14]);
    assert_eq!(sink.sink_pattern(), 0);
    assert_eq!(sink.count(Ev::LinkOff), 1);
}

#[test]
fn fixed_training_trains_the_configuration_asked_for() {
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    let (pclk, bpp) = rgb888(&fhd60());
    let want = LinkConfig {
        rate: LinkRate::Hbr,
        lanes: 2,
        enhanced_framing: true,
        downspread: false,
    };
    let t = train_link_fixed(&mut sink, &SRC, &want, pclk, bpp).unwrap();
    assert_eq!((t.config, t.attempts), (want, 1));
    assert_eq!(sink.link_configs(), vec![(LinkRate::Hbr, 2)]);
}

#[test]
fn fixed_training_refuses_what_the_ends_do_not_share() {
    let (pclk, bpp) = rgb888(&fhd60());
    for (rate, lanes) in [(LinkRate::Hbr3, 4), (LinkRate::Hbr2, 3), (LinkRate::Rbr, 8)] {
        let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
        let want = LinkConfig {
            rate,
            lanes,
            enhanced_framing: true,
            downspread: false,
        };
        assert_eq!(
            train_link_fixed(&mut sink, &SRC, &want, pclk, bpp),
            Err(TrainError::Unsupported)
        );
        assert!(sink.log.is_empty(), "{:?}", sink.log);
    }
    let mut sink = SimSink::new(LinkRate::Hbr2, 4, true);
    let (pclk, bpp) = rgb888(&uhd60());
    let want = LinkConfig {
        rate: LinkRate::Rbr,
        lanes: 1,
        enhanced_framing: true,
        downspread: false,
    };
    assert_eq!(
        train_link_fixed(&mut sink, &SRC, &want, pclk, bpp),
        Err(TrainError::ModeTooLarge)
    );
    assert!(sink.log.is_empty());
}

#[test]
fn mode_fits_refuses_a_product_that_overflows() {
    let cfg = LinkConfig {
        rate: LinkRate::Hbr3,
        lanes: 4,
        enhanced_framing: true,
        downspread: false,
    };
    assert!(!mode_fits(&cfg, u32::MAX, u32::MAX));
    assert!(mode_fits(&cfg, 148_500, 24));
}

#[test]
fn read_intervals_follow_the_dpcd_revision() {
    let mut raw = caps(LinkRate::Hbr2, 4, true);
    let s = SinkCaps::parse(&raw).unwrap();
    assert_eq!((s.cr_interval_us(), s.eq_interval_us()), (100, 400));
    raw[0x0e] = 2;
    let s = SinkCaps::parse(&raw).unwrap();
    assert_eq!((s.cr_interval_us(), s.eq_interval_us()), (8000, 8000));
    raw[0] = 0x14;
    let s = SinkCaps::parse(&raw).unwrap();
    assert_eq!((s.cr_interval_us(), s.eq_interval_us()), (100, 8000));
    raw[0x0e] = 0x80 | 9;
    let s = SinkCaps::parse(&raw).unwrap();
    assert_eq!(s.eq_interval_us(), 16_000);
}

#[test]
fn lane_status_decode() {
    let s = LaneStatus::new([0x77, 0x17, 0x01, 0x00, 0x21, 0xc3]);
    assert!(s.cr_done(4));
    assert!(!s.eq_done(4));
    assert!(s.eq_done(2));
    assert_eq!(s.adjust(0), (1, 0));
    assert_eq!(s.adjust(1), (2, 0));
    assert_eq!(s.adjust(2), (3, 0));
    assert_eq!(s.adjust(3), (0, 3));
    assert!(!LaneStatus::new([0x11, 0x10, 0, 0, 0, 0]).cr_done(4));
    assert!(!s.cr_done(0));
}
