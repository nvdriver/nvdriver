// Shared offline PMU FBQ + BAR2 mock harness (`include!("pmu_bringup_mock.rs");`).
use core::{
    cell::{Cell, RefCell},
    hint::black_box,
    marker::PhantomData,
    ops::Range,
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    pmu_events,
    pmu_fbq::{
        self, FixedSurface, Io, Queue, Transport, COMMAND_ELEMENT, ELEMENTS, HPQ_HEAD, LPQ_HEAD,
        LPQ_OFFSET, MESSAGE_ELEMENT, MSGQ_HEAD, MSGQ_OFFSET, MSGQ_TAIL, REQUEST_OFFSET,
    },
    pmu_irq_service as irq,
    registers::RegisterIo,
};
use std::collections::{BTreeMap, VecDeque};

mod clock {
    use core::cell::Cell;
    thread_local! { pub static NS: Cell<u64> = const { Cell::new(0) }; }
    pub struct LinuxClock;
    impl LinuxClock {
        pub fn monotonic_ns(self) -> u64 {
            NS.get()
        }
    }
}

struct MockRegisters {
    cpuctl: Cell<u32>,
    icd_sel: Cell<u32>,
    extra: BTreeMap<u32, u32>,
    strict_reads: bool,
}
impl MockRegisters {
    fn with_extra(extra: impl IntoIterator<Item = (u32, u32)>, strict_reads: bool) -> Self {
        Self {
            cpuctl: Cell::new(0),
            icd_sel: Cell::new(0),
            extra: extra.into_iter().collect(),
            strict_reads,
        }
    }
    fn pci_token(&self) -> u32 {
        0
    }
}
impl RegisterIo for MockRegisters {
    fn read32(&mut self, off: u32) -> Result<u32, NvStatus> {
        Ok(match off {
            0x0010_a100 => self.cpuctl.get(),
            0x0010_a20c => match self.icd_sel.get() >> 8 {
                0x15 => 0x0002_3695,
                0x14 => 0x0000_ff00,
                0x0e => 0x0000_0042,
                _ => 0,
            },
            other => match self.extra.get(&other) {
                Some(&v) => v,
                None if self.strict_reads => panic!("unexpected register read {other:#x}"),
                None => 0,
            },
        })
    }
    fn write32(&mut self, off: u32, val: u32) -> Result<(), NvStatus> {
        if off == 0x0010_a200 {
            self.icd_sel.set(val);
        } else if self.strict_reads {
            assert_eq!(off, 0x0010_a200);
        }
        Ok(())
    }
}

fn nv_rs_pci_gpu_id(_: u32) -> u32 {
    0
}
thread_local! { static POWER_LOGS: RefCell<Vec<(u32, u32, u32, u32)>> = const { RefCell::new(Vec::new()) }; }
fn reset_power_logs() {
    POWER_LOGS.with(|v| v.borrow_mut().clear());
}
fn nv_rs_pmu_power_log(_: u32, stage: u32, a: u32, b: u32, c: u32) {
    POWER_LOGS.with(|v| v.borrow_mut().push((stage, a, b, c)));
}
macro_rules! field {
    ($io:ident, $f:ident) => {
        &mut *$io.state.$f.borrow_mut()
    };
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Silent,
    Reject,
    Before,
    Copy,
    Ack,
    Fw(u8),
    AutoReply,
}
#[derive(Clone, Copy, Debug)]
struct PostedCmd {
    req_off: u32,
    seq: u8,
    unit: u8,
    func: u8,
}
trait MockTransport {
    fn transport(&self) -> &RefCell<Transport>;
}
trait MockHooks {
    /// `Ok(true)` schedules auto-reply (unless `Silent`/`Before`); `Ok(false)` lets the hook own reply/timeout; `Err` rejects.
    fn on_post(&mut self, _bus: &mut MockBus, _cmd: PostedCmd) -> Result<bool, NvStatus> {
        Ok(true)
    }
    fn on_auto_reply(&mut self, _bus: &mut MockBus, _cmd: PostedCmd) {}
    fn on_cmd_read(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

// Standalone host fixture linked against non-test `libnv_rs_core.rlib`, which
// cannot import `pmu_fbq::tests` (`#[cfg(test)]`) frame builders directly.
#[allow(clippy::too_many_arguments)]
fn custom_msg(
    unit: u8,
    size: u8,
    length: u16,
    b5: u8,
    b6: u8,
    seq: u8,
    flags: u8,
    number: u16,
) -> [u8; MESSAGE_ELEMENT as usize] {
    let mut msg = [0u8; MESSAGE_ELEMENT as usize];
    (msg[0], msg[1], msg[3], msg[5], msg[6], msg[0x14], msg[0x15]) =
        (unit, size, seq, b5, b6, seq, flags);
    msg[0xa..0xc].copy_from_slice(&length.to_le_bytes());
    msg[0xc..0xe].copy_from_slice(&number.to_le_bytes());
    let covered = ((usize::from(length) + 7) & !3).min(msg.len());
    let sum = msg[..covered]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |acc, &w| acc.wrapping_add(u16::from_le_bytes(w)));
    msg[0xe..0x10].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    msg
}

const MIN_SURFACE_LEN: usize = pmu_fbq::BUILD_FIELDS[1] as usize + pmu_fbq::BUILD_FIELD_BYTES;
struct MockBus {
    regs: BTreeMap<u32, u32>,
    surface: Vec<u8>,
    bar2_writes: usize,
    bar2_write_log: Vec<(u32, usize)>,
    bar2_read_log: Vec<(u32, usize)>,
    mode: Mode,
    posts: Vec<u8>,
    pending_auto: VecDeque<PostedCmd>,
    fail_on_func: Option<u8>,
    fw_on_func: Option<(u8, u8)>,
    number: u16,
    msgq_enqueued: usize,
}
impl MockBus {
    fn new(surface_len: usize, fill: u8) -> Self {
        assert!(surface_len >= MIN_SURFACE_LEN, "surface too small for FBQ");
        let mut bus = Self {
            regs: BTreeMap::from([
                (MSGQ_TAIL, 0),
                (MSGQ_HEAD, 1),
                (LPQ_HEAD, 0),
                (HPQ_HEAD, 0),
                (irq::IRQSTAT, irq::BIT_MESSAGE),
                (irq::IRQMASK, 0x387d),
                (irq::IRQDEST, 0x1_0072),
                (irq::MAILBOX0, 0),
            ]),
            surface: vec![fill; surface_len],
            bar2_writes: 0,
            bar2_write_log: Vec::new(),
            bar2_read_log: Vec::new(),
            mode: Mode::AutoReply,
            posts: Vec::new(),
            pending_auto: VecDeque::new(),
            fail_on_func: None,
            fw_on_func: None,
            number: 1,
            msgq_enqueued: 0,
        };
        let mut init = [0u8; MESSAGE_ELEMENT as usize];
        (init[0], init[1]) = (pmu_fbq::UNIT_INIT, 0x3c);
        init[0x20..0x26].copy_from_slice(&[0x00, 0x01, 0x00, 0x04, 0x34, 0x12]);
        bus.surface_put_bytes(MSGQ_OFFSET, &init);
        bus
    }
    fn surface_u32(&self, off: u32) -> u32 {
        u32::from_le_bytes(self.surface[off as usize..][..4].try_into().unwrap())
    }
    fn surface_put_bytes(&mut self, off: u32, bytes: &[u8]) {
        self.surface[off as usize..][..bytes.len()].copy_from_slice(bytes);
    }
    fn bar2_bytes_written_in(&self, r: Range<u32>) -> usize {
        self.bar2_write_log
            .iter()
            .filter_map(|&(o, n)| r.contains(&o).then_some(n))
            .sum()
    }
    fn bar2_reads_in(&self, r: Range<u32>) -> Vec<(u32, usize)> {
        self.bar2_read_log
            .iter()
            .copied()
            .filter(|(o, _)| r.contains(o))
            .collect()
    }
    fn clear_bar2_log(&mut self) {
        self.bar2_writes = 0;
        self.bar2_write_log.clear();
    }
    fn next_msg_number(&mut self) -> u16 {
        let n = self.number;
        self.number = n.wrapping_add(1);
        n
    }
    fn msgq_state(&self) -> (usize, u32, u32) {
        (
            self.msgq_enqueued,
            self.regs[&MSGQ_HEAD],
            self.regs[&MSGQ_TAIL],
        )
    }
    fn enqueue_raw(&mut self, raw: &[u8; MESSAGE_ELEMENT as usize]) {
        let head = self.regs[&MSGQ_HEAD];
        self.surface_put_bytes(MSGQ_OFFSET + head * MESSAGE_ELEMENT, raw);
        self.regs.insert(MSGQ_HEAD, (head + 1) % ELEMENTS);
        self.regs.insert(irq::IRQSTAT, irq::BIT_MESSAGE);
        self.msgq_enqueued += 1;
    }
    fn enqueue_reply_with_flags(&mut self, unit: u8, seq: u8, flags: u8) {
        let num = self.next_msg_number();
        self.enqueue_raw(&custom_msg(unit, 24, 20, 0x0f, 4, seq, flags, num));
    }
    fn enqueue_reply(&mut self, seq: u8) {
        self.enqueue_reply_with_flags(pmu_fbq::UNIT_INIT, seq, 0);
    }
}

struct PmuMockIo<'a, 'b, S, R, H> {
    state: &'a S,
    registers: R,
    bus: MockBus,
    hooks: H,
    _borrow: PhantomData<&'b ()>,
}

impl<S, R, H> core::ops::Deref for PmuMockIo<'_, '_, S, R, H> {
    type Target = MockBus;
    fn deref(&self) -> &MockBus {
        &self.bus
    }
}
impl<S, R, H> core::ops::DerefMut for PmuMockIo<'_, '_, S, R, H> {
    fn deref_mut(&mut self) -> &mut MockBus {
        &mut self.bus
    }
}

impl<'a, 'b, S: MockTransport, R, H: MockHooks> PmuMockIo<'a, 'b, S, R, H> {
    fn started(state: &'a S, registers: R, hooks: H, surface_len: usize, fill: u8) -> Self {
        let mut io = Self {
            state,
            registers,
            bus: MockBus::new(surface_len, fill),
            hooks,
            _borrow: PhantomData,
        };
        let mut t = state.transport().borrow_mut();
        assert_eq!(t.receive_init(&mut io), Ok(NvStatus::OK));
        t.interrupt_entry = Some(irq::Gate::running(irq::STATE_INIT_DONE));
        io
    }
    fn is_fixed_surface_held(&self, s: FixedSurface) -> bool {
        self.state.transport().borrow().is_fixed_surface_held(s)
    }
    fn surface_at(&self, off: u32, n: usize) -> Result<u32, NvStatus> {
        assert!((off as usize)
            .checked_add(n)
            .is_some_and(|e| e <= self.bus.surface.len()));
        Ok(off)
    }
    fn bar2_bytes(
        &mut self,
        off: u32,
        n: usize,
        mut f: impl FnMut(usize) -> u8,
    ) -> Result<(), NvStatus> {
        self.bus.bar2_writes += 1;
        self.bus.bar2_write_log.push((off, n));
        self.bus.surface[off as usize..][..n]
            .iter_mut()
            .enumerate()
            .for_each(|(i, d)| *d = f(i));
        Ok(())
    }
    fn bar2_read_bytes(&mut self, off: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.bus.bar2_read_log.push((off, out.len()));
        out.copy_from_slice(&self.bus.surface[off as usize..][..out.len()]);
        Ok(())
    }
}

impl<S, R, H: MockHooks> Io for PmuMockIo<'_, '_, S, R, H> {
    type Timeout = ();
    fn read32(&mut self, r: u32) -> Result<u32, NvStatus> {
        if self.bus.mode == Mode::Before && r == MSGQ_HEAD {
            return Err(pmu_fbq::INVALID_STATE);
        }
        Ok(*self.bus.regs.get(&r).unwrap_or(&0))
    }
    fn write32(&mut self, r: u32, v: u32) -> Result<(), NvStatus> {
        if r == LPQ_HEAD || r == HPQ_HEAD {
            let start = (if r == LPQ_HEAD {
                LPQ_OFFSET
            } else {
                pmu_fbq::HPQ_OFFSET
            }) + self.bus.regs[&r] * COMMAND_ELEMENT;
            let req_off = start + REQUEST_OFFSET;
            let cmd = PostedCmd {
                req_off,
                seq: self.bus.surface[start as usize + 0x0b],
                unit: self.bus.surface[req_off as usize + 1],
                func: self.bus.surface[req_off as usize + 2],
            };
            if self.bus.mode == Mode::Reject || self.bus.fail_on_func == Some(cmd.func) {
                return Err(pmu_fbq::INVALID_STATE);
            }
            let q0 = self.bus.msgq_state();
            let auto_reply = match self.hooks.on_post(&mut self.bus, cmd) {
                Ok(auto) => {
                    let q1 = self.bus.msgq_state();
                    let delta = q1.0.checked_sub(q0.0).unwrap();
                    assert!(if auto {
                        q1 == q0
                    } else {
                        delta <= 1 && (q0.1 + delta as u32) % ELEMENTS == q1.1 && q1.2 == q0.2
                    });
                    auto
                }
                Err(err) => {
                    assert_eq!(self.bus.msgq_state(), q0, "rejected on_post enqueued");
                    return Err(err);
                }
            };
            self.bus.posts.push(cmd.seq);
            if auto_reply && !matches!(self.bus.mode, Mode::Silent | Mode::Before) {
                self.bus.pending_auto.push_back(cmd);
            }
        }
        if self.bus.mode == Mode::Ack && r == irq::IRQSCLR {
            return Err(pmu_fbq::INVALID_STATE);
        }
        let (k, val) = match r {
            irq::IRQSCLR => (irq::IRQSTAT, self.bus.regs[&irq::IRQSTAT] & !v),
            irq::IRQSSET => (irq::IRQSTAT, self.bus.regs[&irq::IRQSTAT] | v),
            _ => (r, v),
        };
        self.bus.regs.insert(k, val);
        Ok(())
    }
    fn surface_read(&mut self, o: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if o < MSGQ_OFFSET {
            if self.bus.mode == Mode::Copy {
                return Err(pmu_fbq::INVALID_STATE);
            }
            self.hooks.on_cmd_read()?;
        }
        out.copy_from_slice(&self.bus.surface[o as usize..][..out.len()]);
        Ok(())
    }
    fn surface_write(&mut self, o: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.bus.surface_put_bytes(o, bytes);
        Ok(())
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        if self.bus.mode == Mode::Before || self.bus.regs[&MSGQ_HEAD] != self.bus.regs[&MSGQ_TAIL] {
            self.bus.regs.insert(irq::IRQSTAT, irq::BIT_MESSAGE);
            return Ok(true);
        }
        if matches!(self.bus.mode, Mode::Silent | Mode::Reject) {
            return Ok(false);
        }
        let Some(cmd) = self.bus.pending_auto.pop_front() else {
            return Ok(false);
        };
        self.bus.surface[cmd.req_off as usize + 5] = match (self.bus.fw_on_func, self.bus.mode) {
            (Some((target, fw)), _) if cmd.func == target => fw,
            (None, Mode::Fw(fw)) => fw,
            _ => 0,
        };
        let q_before = self.bus.msgq_state();
        self.hooks.on_auto_reply(&mut self.bus, cmd);
        assert_eq!(self.bus.msgq_state(), q_before, "on_auto_reply enqueued");
        self.bus.enqueue_reply(cmd.seq);
        Ok(true)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        Ok(pmu_fbq::TIMEOUT)
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn falcon_lookup(&mut self, _: u32) -> Result<Option<bool>, NvStatus> {
        Ok(None)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0x1010)
    }
    fn event(
        &mut self,
        _: Option<&'static pmu_events::Handler>,
        _: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}
