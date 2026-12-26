//! GP10x AUX HAL against a register model of the AUX block and a DP sink. The sink answers
//! the way a GTX 1060 did on hardware: no transaction while the pad is powered down or the
//! port is not acquired (bit 16 stays set), `0x800f` is a native write that a read-only DPCD
//! NACKs, `0x810f` is an address-only write that ACKs with no data, `0x900f` is the native
//! read. The DPCD and EDID contents are synthetic patterns.
extern crate std;
use super::*;
use nv_rs_abi::NvStatus;
use std::vec::Vec;

pub(crate) const PORT: u32 = 2;
pub(crate) const PAD: u32 = 2;

pub(crate) struct AuxSink {
    pub(crate) pad_mode: u32,
    pub(crate) pad_pwr: u32,
    pub(crate) own: u32,
    pub(crate) settle: u32,
    pub(crate) ctl: u32,
    pub(crate) stat: u32,
    pub(crate) addr: u32,
    pub(crate) data_wr: [u32; 4],
    pub(crate) data_rd: [u32; 4],
    pub(crate) hpd: bool,
    pub(crate) dpcd: [u8; 0x100],
    pub(crate) edid: [u8; 256],
    pub(crate) i2c_off: usize,
    /// DEFER replies to give before answering.
    pub(crate) defers: u32,
    /// AUXSTAT[11:8] error flags for the next reply.
    pub(crate) err_flags: u32,
    /// Replaces AUXSTAT[7:0] on ACK when set.
    pub(crate) count_override: Option<u32>,
    /// Fails the OWN write that releases the port (bit 16 set).
    pub(crate) fail_release: bool,
    /// Fails the next AUXCTL write after a started transaction answered (the closing strobe).
    pub(crate) fail_closing_strobe: bool,
    /// AUXSTAT reads to fail before they answer again (a transient I/O error).
    pub(crate) fail_stat_reads: u32,
    pub(crate) ctl_log: Vec<u32>,
    pub(crate) writes: Vec<(u32, u32)>,
}

impl AuxSink {
    pub(crate) fn new() -> Self {
        let mut dpcd = [0u8; 0x100];
        let mut i = 0;
        while i < dpcd.len() {
            dpcd[i] = (i as u8).wrapping_mul(7).wrapping_add(0x12);
            i += 1;
        }
        let mut edid = [0u8; 256];
        let mut i = 0;
        while i < edid.len() {
            edid[i] = (i as u8) ^ 0xa5;
            i += 1;
        }
        Self {
            pad_mode: 0x23a2,
            pad_pwr: 1,
            own: 0x0001_00fa,
            settle: 0x190,
            ctl: 0x0000_9000,
            stat: 0x1000_0000,
            addr: 0x21,
            data_wr: [0; 4],
            data_rd: [0; 4],
            hpd: true,
            dpcd,
            edid,
            i2c_off: 0,
            defers: 0,
            err_flags: 0,
            count_override: None,
            fail_release: false,
            fail_closing_strobe: false,
            fail_stat_reads: 0,
            ctl_log: Vec::new(),
            writes: Vec::new(),
        }
    }

    pub(crate) fn port_reg(off: u32) -> u32 {
        AUX_BASE + PORT * AUX_STRIDE + off
    }

    fn fill_rd(&mut self, bytes: &[u8]) {
        let mut buf = [0u8; 16];
        buf[..bytes.len()].copy_from_slice(bytes);
        for j in 0..4 {
            self.data_rd[j] =
                u32::from_le_bytes([buf[4 * j], buf[4 * j + 1], buf[4 * j + 2], buf[4 * j + 3]]);
        }
    }

    fn respond(&mut self, v: u32) {
        if self.pad_pwr & 1 != 0 || self.own & (1 << 16) != 0 {
            return; // No transaction, TRANSACTREQ stays set.
        }
        self.ctl = v & !(1 << 16);
        let nib = (v >> 12) & 0xf;
        let addr_only = v & 0x100 != 0;
        let n = if addr_only {
            0
        } else {
            (v & 0xff) as usize + 1
        };
        let ready = if self.hpd { 0x1000_0000 } else { 0 };
        if self.defers > 0 {
            self.defers -= 1;
            let reply = if nib & 8 != 0 { 2 } else { 8 };
            self.stat = ready | (reply << 16);
            return;
        }
        let (reply, count) = match nib {
            9 if !addr_only => {
                let a = self.addr as usize;
                let bytes: Vec<u8> = self.dpcd[a..a + n].to_vec();
                self.fill_rd(&bytes);
                (0, n)
            }
            8 if addr_only => (0, 0),
            8 if self.addr < 0x100 => (1, 0), // read-only DPCD caps: NACK
            8 => (0, n),
            0 | 4 if self.addr == 0x50 && !addr_only => {
                self.i2c_off = (self.data_wr[0] & 0xff) as usize;
                (0, n)
            }
            0 | 4 if addr_only => (0, 0),
            1 | 5 if addr_only => (0, 0),
            1 | 5 if self.addr == 0x50 => {
                let o = self.i2c_off;
                let bytes: Vec<u8> = self.edid[o..o + n].to_vec();
                self.fill_rd(&bytes);
                // A short reply moves the sink's cursor by the bytes it returned.
                self.i2c_off += self.count_override.map_or(n, |c| (c as usize).min(n));
                (0, n)
            }
            0 | 1 | 4 | 5 => (4, 0), // I2C NACK
            _ => (1, 0),
        };
        let count = if reply == 0 {
            self.count_override.unwrap_or(count as u32)
        } else {
            count as u32
        };
        self.stat = ready | (reply << 16) | (self.err_flags << 8) | count;
    }
}

impl RegisterIo for AuxSink {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let p = Self::port_reg;
        if offset == p(0x28) && self.fail_stat_reads > 0 {
            self.fail_stat_reads -= 1;
            return Err(NvStatus(0xffff));
        }
        Ok(if offset == p(0x24) {
            self.ctl
        } else if offset == p(0x28) {
            let ready = if self.hpd { 0x1000_0000 } else { 0 };
            (self.stat & !0x1000_0000) | ready
        } else if offset == p(0x20) {
            self.addr
        } else if offset == p(0x38) {
            self.own
        } else if offset == p(0x3c) {
            self.settle
        } else if (p(0x10)..p(0x20)).contains(&offset) {
            self.data_rd[((offset - p(0x10)) / 4) as usize]
        } else if offset == 0xd970 + PAD * 0x50 {
            self.pad_mode
        } else if offset == 0xd97c + PAD * 0x50 {
            self.pad_pwr
        } else {
            0
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let p = Self::port_reg;
        if offset == p(0x38) && value & (1 << 16) != 0 && self.fail_release {
            return Err(NvStatus(0xffff));
        }
        self.writes.push((offset, value));
        if offset == p(0x24) {
            self.ctl_log.push(value);
            if value & (1 << 16) != 0 {
                self.ctl = value;
                self.respond(value);
            } else if self.fail_closing_strobe
                && self.ctl_log.len() >= 2
                && self.ctl_log[self.ctl_log.len() - 2] & (1 << 16) != 0
            {
                self.fail_closing_strobe = false;
                return Err(NvStatus(0xffff));
            } else {
                self.ctl = value;
            }
        } else if offset == p(0x28) {
            self.stat = value;
        } else if offset == p(0x20) {
            self.addr = value;
        } else if offset == p(0x38) {
            self.own = value;
        } else if (p(0x00)..p(0x10)).contains(&offset) {
            self.data_wr[((offset - p(0x00)) / 4) as usize] = value;
        } else if offset == 0xd970 + PAD * 0x50 {
            self.pad_mode = value;
        } else if offset == 0xd97c + PAD * 0x50 {
            self.pad_pwr = value;
        }
        Ok(())
    }
}

fn strobe_start(ctl: u32) -> [u32; 5] {
    [
        0x8000_0000 | ctl,
        ctl,
        0x0001_0000 | ctl,
        0x8000_0000 | ctl,
        ctl,
    ]
}

#[test]
fn auxctl_request_is_the_wire_nibble_encoding() {
    assert_eq!(auxctl_request(wire::NATIVE_READ, false, 16), 0x900f);
    assert_eq!(
        auxctl_request(wire::I2C_WRITE | wire::I2C_MOT, false, 1),
        0x4000
    );
    assert_eq!(
        auxctl_request(wire::I2C_READ | wire::I2C_MOT, false, 16),
        0x500f
    );
    assert_eq!(auxctl_request(wire::I2C_READ, true, 0), 0x1100);
    assert_eq!(auxctl_request(wire::NATIVE_WRITE, true, 0), 0x8100);
    assert_eq!(auxctl_request(wire::NATIVE_WRITE, false, 16), 0x800f);
    // Not the encodings a DPCD read must avoid: 0x800f (native write), 0x810f (address-only).
    let read16 = auxctl_request(wire::NATIVE_READ, false, 16);
    assert_ne!(read16, 0x800f);
    assert_ne!(read16, 0x810f);
}

#[test]
fn sink_model_reproduces_the_hardware_replies_to_wrong_encodings() {
    // Driving the model with the wrong encodings gives what the 1060 gave, so a HAL that
    // regressed to them fails the data assertions below.
    let mut s = AuxSink::new();
    s.pad_pwr = 0;
    s.own = 0xfa;
    s.addr = 0;
    s.write32(AuxSink::port_reg(0x24), 0x0001_800f).unwrap();
    assert_eq!((s.stat >> 16) & 0xf, 1, "0x800f NACKs");
    s.write32(AuxSink::port_reg(0x24), 0x0001_810f).unwrap();
    assert_eq!((s.stat >> 16) & 0xf, 0, "0x810f ACKs");
    assert_eq!(s.stat & 0xff, 0, "0x810f: with no data");
    s.write32(AuxSink::port_reg(0x24), 0x0001_900f).unwrap();
    assert_eq!(s.stat & 0xff, 16, "0x900f reads 16 bytes");
}

#[test]
fn native_dpcd_read_issues_the_stock_ordered_writes() {
    let mut s = AuxSink::new();
    let mut t = 0u32;
    let mut delay = |us: u32| t += us;
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    assert_eq!(s.pad_pwr & 1, 0, "pad powered up");
    let mut out = [0u8; 16];
    let done = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 16, &mut out, &mut delay).unwrap();
    pad.restore(&mut s, false);
    assert_eq!(
        done,
        AuxDone {
            reply: REPLY_ACK,
            count: 16
        }
    );
    assert_eq!(&out[..], &s.dpcd[..16]);
    // GOP leftover AUXCTL 0x9000 is cleared by the 0xffff0e00 mask.
    assert_eq!(s.ctl_log, strobe_start(0x900f).to_vec());
    assert_eq!(s.ctl_log[0], 0x8000_900f);
    assert_eq!(s.ctl_log[2], 0x0001_900f);
    // Order: pad up, acquire, ADDR, AUXCTL..., release, pad down.
    let regs: Vec<u32> = s.writes.iter().map(|w| w.0).collect();
    let pos = |r: u32| regs.iter().position(|&x| x == r).unwrap();
    let own = AuxSink::port_reg(0x38);
    assert_eq!(regs[0], 0xd97c + PAD * 0x50);
    assert!(pos(own) < pos(AuxSink::port_reg(0x20)));
    assert!(pos(AuxSink::port_reg(0x20)) < pos(AuxSink::port_reg(0x24)));
    assert_eq!(s.writes[s.writes.len() - 2], (own, 0x0001_00fa), "released");
    assert_eq!(
        *s.writes.last().unwrap(),
        (0xd97c + PAD * 0x50, 1),
        "pad restored"
    );
    assert!(
        !s.writes.iter().any(|w| w.0 == AuxSink::port_reg(0x00)),
        "no DATA_WR on a read"
    );
}

#[test]
fn without_pad_power_the_start_never_completes() {
    let mut s = AuxSink::new();
    let mut t = 0u32;
    let mut delay = |us: u32| t += us;
    let mut out = [0u8; 16];
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 16, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::NoCompletion));
    assert_eq!(r.unwrap_err().nv_status(), 0x65);
    assert!(t >= 40_000);
    assert_eq!(s.own & (1 << 16), 1 << 16, "released after the timeout");
}

#[test]
fn native_write_to_read_only_dpcd_nacks_and_address_only_acks() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    let d = aux_write(
        &mut s,
        PORT,
        wire::NATIVE_WRITE,
        0,
        &[0u8; 16],
        false,
        &mut delay,
    )
    .unwrap();
    assert_eq!(d.reply, 1);
    let d = aux_write(&mut s, PORT, wire::NATIVE_WRITE, 0, &[], true, &mut delay).unwrap();
    assert_eq!(d, AuxDone { reply: 0, count: 0 });
    assert_eq!(s.ctl_log[s.ctl_log.len() - 3], 0x0001_8100);
    let d = aux_write(
        &mut s,
        PORT,
        wire::NATIVE_WRITE,
        0x100,
        &[0x14, 0x84],
        false,
        &mut delay,
    )
    .unwrap();
    assert_eq!(d, AuxDone { reply: 0, count: 2 });
    assert_eq!(s.data_wr[0] & 0xffff, 0x8414);
    assert_eq!(s.ctl_log[s.ctl_log.len() - 3], 0x0001_8001);
    pad.restore(&mut s, false);
}

#[test]
fn edid_block_reads_over_i2c_over_aux_in_the_observed_sequence() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    let mut edid = [0u8; 256];
    read_edid_block(&mut s, PORT, 0, &mut edid[..128], &mut delay).unwrap();
    let first: Vec<u32> = s.ctl_log.clone();
    read_edid_block(&mut s, PORT, 0x80, &mut edid[128..], &mut delay).unwrap();
    pad.restore(&mut s, false);
    assert_eq!(&edid[..], &s.edid[..]);
    let mut want = strobe_start(0x4000).to_vec();
    for _ in 0..8 {
        want.extend_from_slice(&strobe_start(0x500f));
    }
    want.extend_from_slice(&strobe_start(0x1100));
    assert_eq!(first, want);
    assert_eq!(s.pad_pwr, 1);
}

#[test]
fn defer_is_retried_twice_then_times_out() {
    let mut s = AuxSink::new();
    let mut t = 0u32;
    let mut out = [0u8; 16];
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.defers = 2;
    {
        let mut delay = |us: u32| t += us;
        let d = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 4, &mut out, &mut delay).unwrap();
        assert_eq!(d.count, 4);
    }
    assert_eq!(t, 800);
    let starts = s.ctl_log.iter().filter(|&&c| c & (1 << 16) != 0).count();
    assert_eq!(starts, 3);
    s.ctl_log.clear();
    s.defers = 3;
    let mut delay = |_us: u32| {};
    let r = aux_read(&mut s, PORT, wire::I2C_READ, 0x50, 4, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::Defer(REPLY_I2C_DEFER)));
    assert_eq!(r.unwrap_err().nv_status(), 0x65);
    assert_eq!(r.unwrap_err().reply_type(), 8);
    // Each retry re-strobes before the next start.
    assert_eq!(
        s.ctl_log,
        [
            0x8000_1003,
            0x1003,
            0x1_1003,
            0x8000_1003,
            0x1003,
            0x1_1003,
            0x8000_1003,
            0x1003,
            0x1_1003
        ]
    );
    pad.restore(&mut s, false);
}

#[test]
fn a_faulted_settle_readback_fails_the_acquire_at_once() {
    let mut s = AuxSink::new();
    s.pad_pwr = 0;
    s.settle = 0xffff_ffff;
    s.stat = 0x00f0_0000; // busy
    let mut t = 0u32;
    let mut delay = |us: u32| t += us;
    let mut out = [0u8; 16];
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 16, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::Io));
    assert_eq!(t, 0, "no settle wait on a fault word");
    assert_eq!(s.own & (1 << 16), 1 << 16, "released");
}

#[test]
fn a_large_settle_value_is_capped() {
    let mut s = AuxSink::new();
    s.pad_pwr = 0;
    s.settle = 0x00ff_ffff;
    s.stat = 0x00f0_0000; // busy for good
    let mut t = 0u32;
    let mut delay = |us: u32| t += us;
    let mut out = [0u8; 16];
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 16, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::AcquireTimeout));
    assert!(t <= 40_000, "waited {t} us");
    assert!(t >= 400, "the 400 us minimum still applies");
}

#[test]
fn a_failed_release_fails_a_completed_transfer() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.fail_release = true;
    let mut out = [0u8; 16];
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 16, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::Io));
    // An earlier transfer error is kept over the release failure.
    s.hpd = true;
    s.err_flags = 1;
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 16, &mut out, &mut delay);
    assert!(matches!(r, Err(AuxError::HwError(_))));
    s.fail_release = false;
    pad.restore(&mut s, false);
}

#[test]
fn edid_offset_write_failing_after_it_started_still_sends_the_stop() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.fail_closing_strobe = true;
    let mut out = [0u8; 128];
    let r = read_edid_block(&mut s, PORT, 0, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::Io), "the offset write's error is kept");
    assert!(
        s.ctl_log.contains(&0x0001_1100),
        "the address-only STOP went out: {:x?}",
        s.ctl_log
    );
    assert!(
        !s.ctl_log.contains(&0x0001_500f),
        "no read after the failed offset write"
    );
    pad.restore(&mut s, false);
}

#[test]
fn edid_offset_write_acked_short_reads_nothing_and_sends_the_stop() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.count_override = Some(0);
    let mut out = [0u8; 128];
    let r = read_edid_block(&mut s, PORT, 0x80, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::HwError(0)));
    assert!(
        s.ctl_log.contains(&0x0001_1100),
        "the address-only STOP went out: {:x?}",
        s.ctl_log
    );
    assert!(
        !s.ctl_log.contains(&0x0001_500f),
        "no read after the short offset write"
    );
    pad.restore(&mut s, false);
}

#[test]
fn edid_offset_write_rejected_before_it_started_sends_no_stop() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    s.hpd = false;
    let mut out = [0u8; 128];
    let r = read_edid_block(&mut s, PORT, 0, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::NotReady));
    assert!(s.ctl_log.is_empty(), "{:x?}", s.ctl_log);
}

#[test]
fn edid_offset_write_with_a_pre_start_io_error_sends_no_stop() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    // The gate's AUXSTAT read fails once; a STOP sent afterwards would go through.
    s.fail_stat_reads = 1;
    let mut out = [0u8; 128];
    let r = read_edid_block(&mut s, PORT, 0, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::Io));
    assert!(
        s.ctl_log.is_empty(),
        "nothing started, no STOP: {:x?}",
        s.ctl_log
    );
    assert_eq!(s.fail_stat_reads, 0);
    pad.restore(&mut s, false);
}

#[test]
fn ready_gate_blocks_before_any_write() {
    let mut s = AuxSink::new();
    s.hpd = false;
    let mut delay = |_us: u32| {};
    let mut out = [0u8; 16];
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 1, &mut out, &mut delay);
    assert_eq!(r, Err(AuxError::NotReady));
    assert!(s.writes.is_empty());
}

#[test]
fn error_flags_write_auxstat_back() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.err_flags = 0x1;
    let mut out = [0u8; 16];
    let r = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 1, &mut out, &mut delay);
    let Err(AuxError::HwError(stat)) = r else {
        panic!("{r:?}")
    };
    assert!(s.writes.contains(&(AuxSink::port_reg(0x28), stat)));
    pad.restore(&mut s, false);
}

#[test]
fn reply_count_is_clamped_to_the_request() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.count_override = Some(0x20);
    let mut out = [0u8; 16];
    let d = aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 4, &mut out, &mut delay).unwrap();
    assert_eq!(d.count, 4);
    pad.restore(&mut s, false);
}

#[test]
fn pad_power_is_restored_only_if_it_was_down() {
    let mut s = AuxSink::new();
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    pad.restore(&mut s, true);
    assert_eq!(s.pad_pwr, 0, "kept up while a DP output is active");
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    s.writes.clear();
    pad.restore(&mut s, false);
    assert_eq!(s.pad_pwr, 0, "was already up: left up");
    assert!(s.writes.is_empty());
    s.pad_mode = 0xe3a1; // I2C mode (the HDMI pad after the GOP)
    assert_eq!(AuxPad::power_up(&mut s, PAD), Err(AuxError::PadNotAux));
    assert_eq!(AuxPad::power_up(&mut s, 7), Err(AuxError::InvalidArgument));
}

#[test]
fn entry_points_take_only_their_own_nibbles() {
    let mut s = AuxSink::new();
    let mut delay = |_us: u32| {};
    let mut out = [0u8; 16];
    let bad = Err(AuxError::InvalidArgument);
    assert_eq!(
        aux_read(&mut s, PORT, wire::NATIVE_WRITE, 0, 1, &mut out, &mut delay),
        bad
    );
    assert_eq!(
        aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 17, &mut out, &mut delay),
        bad
    );
    assert_eq!(
        aux_read(&mut s, PORT, wire::NATIVE_READ, 0, 0, &mut out, &mut delay),
        bad
    );
    assert_eq!(
        aux_read(&mut s, 7, wire::NATIVE_READ, 0, 1, &mut out, &mut delay),
        bad
    );
    assert_eq!(
        aux_read_addr_only(&mut s, PORT, wire::NATIVE_READ, 0, &mut delay),
        bad
    );
    assert_eq!(
        aux_write(&mut s, PORT, wire::NATIVE_READ, 0, &[1], false, &mut delay),
        bad
    );
    assert_eq!(
        aux_write(&mut s, PORT, wire::NATIVE_WRITE, 0, &[], false, &mut delay),
        bad
    );
    assert!(s.writes.is_empty());
}

#[test]
fn nv0073_cmd_maps_to_the_wire_nibble() {
    assert_eq!(wire_nibble(0x9), Some(wire::NATIVE_READ));
    assert_eq!(wire_nibble(0x8), Some(wire::NATIVE_WRITE));
    assert_eq!(wire_nibble(0xa), None);
    assert_eq!(wire_nibble(0x1), Some(wire::I2C_READ));
    assert_eq!(wire_nibble(0x5), Some(wire::I2C_READ | wire::I2C_MOT));
    assert_eq!(wire_nibble(0x4), Some(wire::I2C_WRITE | wire::I2C_MOT));
    assert_eq!(wire_nibble(0x2), Some(wire::I2C_WRITE_STATUS));
    assert_eq!(wire_nibble(0x3), None);
    assert!(is_read_nibble(9) && is_read_nibble(5) && !is_read_nibble(8) && !is_read_nibble(4));
}
