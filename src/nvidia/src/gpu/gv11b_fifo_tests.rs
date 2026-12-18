extern crate std;

use super::*;
use std::vec::Vec;

/// Register file that records writes and delays; `mc_enable` holds what was written.
struct Mock {
    regs: [(u32, u32); 11],
    log: Vec<(char, u32, u32)>,
    stuck_mc: bool,
}

impl Mock {
    fn new() -> Self {
        Self {
            regs: [
                (MC_ENABLE, 0x4000_1000),
                (0x4_012c, 0x0001_0000),
                (0x4_212c, 0x0001_0000),
                (0x4_412c, 0x0001_0000),
                (FIFO_USERD_WRITEBACK, 0x0000_0300),
                (0x4_013c, 0xc000_0000),
                (0x4_213c, 0xc000_0000),
                (0x4_413c, 0xc000_0000),
                (0x4_0140, 0x0000_0003),
                (0x4_2140, 0x0000_0003),
                (0x4_4140, 0x0000_0003),
            ],
            log: Vec::new(),
            stuck_mc: false,
        }
    }
    fn get(&self, reg: u32) -> u32 {
        self.regs
            .iter()
            .find(|r| r.0 == reg)
            .map_or(0xbad0_da00, |r| r.1)
    }
}

impl Io for Mock {
    fn read32(&mut self, offset: u32) -> u32 {
        self.get(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.log.push(('w', offset, value));
        if offset == MC_ENABLE && self.stuck_mc {
            return;
        }
        if let Some(r) = self.regs.iter_mut().find(|r| r.0 == offset) {
            r.1 = value;
        }
    }
    fn delay_us(&mut self, us: u32) {
        self.log.push(('d', us, 0));
    }
}

#[test]
fn reset_enable_hw_follows_nvgpu_order() {
    let mut m = Mock::new();
    assert_eq!(reset_enable_hw(&mut m), NvStatus::OK);
    assert_eq!(
        m.log,
        [
            ('w', MC_ENABLE, 0x4000_1000),
            ('d', 20, 0),
            ('d', 20, 0),
            ('w', MC_ENABLE, 0x4000_1100),
            ('d', 20, 0),
            ('w', 0x4_012c, u32::MAX),
            ('w', 0x4_212c, u32::MAX),
            ('w', 0x4_412c, u32::MAX),
            ('w', 0x2a30, u32::MAX),
            ('w', 0x2a0c, 0x8001_86a0),
            ('w', 0x4_0108, u32::MAX),
            ('w', 0x4_0148, u32::MAX),
            ('w', 0x4_010c, 0xc000_0000),
            ('w', 0x4_014c, 0x2),
            ('w', 0x4_2108, u32::MAX),
            ('w', 0x4_2148, u32::MAX),
            ('w', 0x4_210c, 0xc000_0000),
            ('w', 0x4_214c, 0x2),
            ('w', 0x4_4108, u32::MAX),
            ('w', 0x4_4148, u32::MAX),
            ('w', 0x4_410c, 0xc000_0000),
            ('w', 0x4_414c, 0x2),
            ('w', 0x2a00, u32::MAX),
            ('w', 0x2100, u32::MAX),
            ('w', 0x2140, 0x2181_0103),
            ('w', 0x2528, 0x8000_0000),
            ('w', FIFO_USERD_WRITEBACK, 0x364),
        ]
    );
}

#[test]
fn reset_enable_hw_fails_when_mc_enable_does_not_stick() {
    let mut m = Mock::new();
    m.stuck_mc = true;
    assert_eq!(reset_enable_hw(&mut m), GENERIC);
}

#[test]
fn reset_enable_hw_stops_on_pri_error() {
    let mut m = Mock::new();
    m.regs[1].0 = 0x9999;
    assert_ne!(reset_enable_hw(&mut m), NvStatus::OK);
    assert!(!m.log.iter().any(|e| e.1 == FIFO_USERD_WRITEBACK));
}

// `top_device_info` words read on Jetson AGX Xavier silicon.
struct T194Top;
impl Io for T194Top {
    fn read32(&mut self, offset: u32) -> u32 {
        const W: [u32; 12] = [
            0x8006_183e,
            0x8000_0003,
            0x0040_0205,
            0x8802_8c3e,
            0x8000_004f,
            0x0010_407d,
            0x8c03_0e3e,
            0x8000_004f,
            0x0410_4085,
            0x8423_aa3e,
            0x8000_004f,
            0x0810_408d,
        ];
        W.get(((offset - TOP_DEVICE_INFO) / 4) as usize)
            .copied()
            .unwrap_or(0)
    }
    fn write32(&mut self, _offset: u32, _value: u32) {}
    fn delay_us(&mut self, _us: u32) {}
}

#[test]
fn lce_devices_decode_t194_device_info() {
    assert_eq!(
        lce_reset_mask(&mut T194Top),
        Ok((1 << 6) | (1 << 7) | (1 << 21))
    );
}

#[test]
fn lce_devices_t194_engines_and_runlists() {
    // LCE0/1 are engines 2/3 on runlist 0 (GRCE), LCE2 is engine 1 on runlist 1.
    let d = lce_devices(&mut T194Top).unwrap();
    assert_eq!(
        (d[0].engine, d[0].runlist, d[0].reset_bit),
        (Some(2), Some(0), Some(6))
    );
    assert_eq!(
        (d[1].engine, d[1].runlist, d[1].reset_bit),
        (Some(3), Some(0), Some(7))
    );
    assert_eq!(
        (d[2].engine, d[2].runlist, d[2].reset_bit),
        (Some(1), Some(1), Some(21))
    );
}

#[test]
fn engine_holds_tsg_follows_ctx_status() {
    // Silicon value after a killed process: LCE0 busy, loading TSG 0.
    assert!(engine_holds_tsg(0xb000_b000, 0));
    assert!(!engine_holds_tsg(0xb000_b000, 1));
    // Valid TSG 1 on LCE2; GR with no context.
    assert!(engine_holds_tsg(0x1001_3001, 1));
    assert!(!engine_holds_tsg(0x1001_3001, 0));
    assert!(!engine_holds_tsg(0x3000_1000, 0));
    // Switching: either id.
    assert!(engine_holds_tsg(0x0005_e003, 5) && engine_holds_tsg(0x0005_e003, 3));
}

/// Register file for the ctxsw-timeout service: pending engines plus per-engine info words.
struct Timeout {
    pending: u32,
    info: [u32; 4],
    log: Vec<(char, u32, u32)>,
}
impl Io for Timeout {
    fn read32(&mut self, offset: u32) -> u32 {
        self.log.push(('r', offset, 0));
        match offset {
            0x2a30 => self.pending,
            0x3200..=0x320c => self.info[((offset - 0x3200) / 4) as usize],
            _ => 0xbad0_da00,
        }
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.log.push(('w', offset, value));
    }
    fn delay_us(&mut self, _us: u32) {}
}

#[test]
fn service_ctxsw_timeout_snaps_info_then_clears_engines_read() {
    // Engines 0 (GR) and 2 (LCE0) as read on Xavier after a killed process.
    let mut io = Timeout {
        pending: 0x5,
        info: [0x0000_4000, 0x1111_1111, 0x4000_4000, 0x2222_2222],
        log: Vec::new(),
    };
    let t = service_ctxsw_timeout(&mut io).unwrap();
    assert_eq!(t.engines, 0x5);
    assert_eq!(t.info, [0x0000_4000, 0, 0x4000_4000, 0]);
    assert_eq!(
        io.log,
        [
            ('r', 0x2a30, 0),
            ('r', 0x3200, 0),
            ('r', 0x3208, 0),
            ('w', 0x2a30, 0x5),
        ]
    );
}

#[test]
fn service_ctxsw_timeout_idle_writes_nothing() {
    let mut io = Timeout {
        pending: 0,
        info: [0; 4],
        log: Vec::new(),
    };
    assert_eq!(service_ctxsw_timeout(&mut io), Ok(CtxswTimeout::default()));
    assert_eq!(io.log, [('r', 0x2a30, 0)]);
}

#[test]
fn service_ctxsw_timeout_keeps_readable_engines_and_clears_all_pending() {
    // Engine 2's info word is a PRI error: engine 0's snapshot survives and both are cleared.
    let mut io = Timeout {
        pending: 0x5,
        info: [0x0000_4000, 0, 0xbad0_da00, 0],
        log: Vec::new(),
    };
    let t = service_ctxsw_timeout(&mut io).unwrap();
    assert_eq!((t.engines, t.unreadable), (0x5, 0x4));
    assert_eq!(t.info, [0x0000_4000, 0, 0, 0]);
    assert_eq!(io.log.last(), Some(&('w', 0x2a30, 0x5)));
}

#[test]
fn service_ctxsw_timeout_stops_when_the_pending_mask_is_unreadable() {
    let mut io = Timeout {
        pending: 0xbad0_da00,
        info: [0; 4],
        log: Vec::new(),
    };
    assert!(service_ctxsw_timeout(&mut io).is_err());
    assert!(!io.log.iter().any(|e| e.0 == 'w'));
}
