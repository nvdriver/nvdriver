"""Regression tests for `_pmu_bringup_harness.py` and `pmu_bringup_mock.rs`."""
import importlib
import sys
import unittest

if __package__:
    from ._pmu_bringup_harness import ROOT, compile_and_run, extract_functions
else:
    from _pmu_bringup_harness import ROOT, compile_and_run, extract_functions

MOCK_CONTRACT_RS = r"""
include!("pmu_bringup_mock.rs");
#[derive(Default)] struct S { transport: RefCell<Transport> }
impl MockTransport for S { fn transport(&self) -> &RefCell<Transport> { &self.transport } }
#[derive(Default)] struct H { reject: bool, reject_enq: bool, manual: bool, raw_head: bool, auto_enq: bool, auto: Vec<PostedCmd> }
impl MockHooks for H {
    fn on_post(&mut self, bus: &mut MockBus, cmd: PostedCmd) -> Result<bool, NvStatus> {
        if self.reject_enq { self.reject_enq = false; bus.enqueue_reply(cmd.seq); return Err(pmu_fbq::INVALID_STATE); }
        if self.reject { self.reject = false; return Err(pmu_fbq::INVALID_STATE); }
        if self.raw_head { self.raw_head = false; bus.regs.insert(MSGQ_HEAD, (bus.regs[&MSGQ_HEAD] + 1) % ELEMENTS); return Ok(false); }
        if self.manual { self.manual = false; bus.enqueue_reply_with_flags(0x12, cmd.seq, 0); return Ok(false); }
        Ok(true)
    }
    fn on_auto_reply(&mut self, bus: &mut MockBus, cmd: PostedCmd) {
        if self.auto_enq { self.auto_enq = false; bus.enqueue_reply(cmd.seq); }
        self.auto.push(cmd);
    }
}
fn caught(f: impl FnOnce()) -> bool { std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() }
#[test]
fn mock_bounds_aliasing_hooks_and_hpq_fw_status() {
    let (s, base) = (S::default(), MIN_SURFACE_LEN as u32);
    let mut io = PmuMockIo::started(&s, MockRegisters::with_extra([], false), H::default(), MIN_SURFACE_LEN + 16, 0xa5);
    io.surface_at(base, 16).unwrap();
    io.bar2_bytes(base, 4, |i| (0x10 + i) as u8).unwrap();
    let mut buf = [0u8; 4];
    io.surface_read(base, &mut buf).unwrap();
    assert_eq!((io.bar2_writes, io.bar2_bytes_written_in(base..base + 16), buf), (1, 4, [0x10, 0x11, 0x12, 0x13]));
    io.surface_write(base + 4, &[1, 2, 3, 4]).unwrap();
    io.bar2_read_bytes(base + 4, &mut buf).unwrap();
    assert_eq!((buf, io.bar2_reads_in(base..base + 16)), ([1, 2, 3, 4], vec![(base + 4, 4)]));
    io.clear_bar2_log();
    assert!(io.bar2_writes == 0 && caught(|| { let _ = io.bar2_bytes(base + 16, 1, |_| 0); }));
    let mut req = [0u8; 0x20];
    (req[1], req[2], io.hooks.reject) = (pmu_fbq::UNIT_INIT, 0x09, true);
    assert_eq!(s.transport.borrow_mut().execute_on(&mut io, Queue::Low, &mut req), Err(pmu_fbq::INVALID_STATE));
    assert!(io.posts.is_empty() && io.pending_auto.is_empty() && io.regs[&LPQ_HEAD] == 0 && !io.interrupt_pass().unwrap());
    io.hooks.manual = true;
    assert_eq!(s.transport.borrow_mut().execute_on(&mut io, Queue::Low, &mut req), Ok(NvStatus::OK));
    assert!(io.posts.len() == 1 && io.pending_auto.is_empty() && io.hooks.auto.is_empty() && !io.interrupt_pass().unwrap());
    let lpq_st = (LPQ_OFFSET + REQUEST_OFFSET + 5) as usize;
    (io.surface[lpq_st], io.mode) = (0x77, Mode::Fw(4));
    assert_eq!(s.transport.borrow_mut().execute_on(&mut io, Queue::High, &mut req), Ok(pmu_fbq::TIMEOUT));
    assert_eq!((req[5], io.surface[lpq_st], io.hooks.auto[0].unit, io.hooks.auto[0].req_off),
               (4, 0x77, pmu_fbq::UNIT_INIT, pmu_fbq::HPQ_OFFSET + REQUEST_OFFSET));
    // Two simultaneous outstanding auto-replies across LPQ and HPQ preserve queue/seq association.
    (io.mode, io.fw_on_func) = (Mode::AutoReply, Some((0x22, 0x05)));
    let (lpq_i, hpq_i) = (io.regs[&LPQ_HEAD], io.regs[&HPQ_HEAD]);
    let (ls, hs) = (LPQ_OFFSET + lpq_i * COMMAND_ELEMENT, pmu_fbq::HPQ_OFFSET + hpq_i * COMMAND_ELEMENT);
    let (lr, hr) = (ls + REQUEST_OFFSET, hs + REQUEST_OFFSET);
    (io.surface[ls as usize + 0x0b], io.surface[lr as usize + 1], io.surface[lr as usize + 2], io.surface[lr as usize + 5]) = (11, pmu_fbq::UNIT_INIT, 0x21, 0);
    (io.surface[hs as usize + 0x0b], io.surface[hr as usize + 1], io.surface[hr as usize + 2], io.surface[hr as usize + 5]) = (22, pmu_fbq::UNIT_INIT, 0x22, 0);
    io.write32(LPQ_HEAD, (lpq_i + 1) % ELEMENTS).unwrap();
    io.write32(HPQ_HEAD, (hpq_i + 1) % ELEMENTS).unwrap();
    assert_eq!(io.pending_auto.len(), 2);
    for (exp_seq, exp_req, exp_lpq_fw, exp_hpq_fw) in [(11u8, lr, 0u8, 0u8), (22u8, hr, 0u8, 5u8)] {
        let tail = io.regs[&MSGQ_TAIL];
        assert!(io.interrupt_pass().unwrap());
        let msg_seq = io.surface[(MSGQ_OFFSET + tail * MESSAGE_ELEMENT) as usize + 0x14];
        assert_eq!((msg_seq, io.surface[lr as usize + 5], io.surface[hr as usize + 5]), (exp_seq, exp_lpq_fw, exp_hpq_fw));
        let last = *io.hooks.auto.last().unwrap();
        assert_eq!((last.seq, last.req_off), (exp_seq, exp_req));
        io.write32(MSGQ_TAIL, (tail + 1) % ELEMENTS).unwrap();
    }
    assert!(io.pending_auto.is_empty() && !io.interrupt_pass().unwrap());
    io.fw_on_func = None;
    for h in [H { reject_enq: true, ..Default::default() }, H { raw_head: true, ..Default::default() }, H { auto_enq: true, ..Default::default() }] {
        assert!(caught(|| { let sx = S::default(); let mut ix = PmuMockIo::started(&sx, MockRegisters::with_extra([], false), h, MIN_SURFACE_LEN, 0); let _ = sx.transport.borrow_mut().execute_on(&mut ix, Queue::Low, &mut req); }));
    }
    for mode in [Mode::Silent, Mode::Reject, Mode::Before, Mode::Copy, Mode::Ack] {
        io.mode = mode;
        if mode == Mode::Silent { assert_eq!(s.transport.borrow_mut().execute_on(&mut io, Queue::Low, &mut req), Ok(pmu_fbq::TIMEOUT)); assert!(io.pending_auto.is_empty()); }
    }
    let _ = (clock::LinuxClock.monotonic_ns(), io.registers.pci_token(), io.is_fixed_surface_held(FixedSurface::VoltRailStatus),
             nv_rs_pci_gpu_id(0), nv_rs_pmu_power_log(0, 0, 0, 0, 0), reset_power_logs(), io.surface_u32(base),
             black_box({ let t = field!(io, transport); t.is_ready() }));
}
"""


class PmuBringupHarnessTests(unittest.TestCase):
    def test_dotted_imports_extraction_and_mock_contracts(self):
        added = str(ROOT) not in sys.path
        if added:
            sys.path.insert(0, str(ROOT))
        try:
            for m in ("test_pmu_volt_rail_status", "test_pmu_startup_budget", "test_pmu_bringup_harness"):
                self.assertEqual(importlib.import_module(f"tests.offline.{m}").__name__, f"tests.offline.{m}")
        finally:
            if added:
                sys.path.remove(str(ROOT))
        sample = ('/*\nconst S: &str = "x";\nfn f_raw() {}\n*/\nmacro_rules! ig { ($($t:tt)*) => {}; }\n'
                  'ig!(\nconst S: &str = "p";\nfn f_cg() {}\n);\nig![\nconst S: &str = "b";\nfn f_cg() {}\n];\n'
                  'pub(super) const S: &str = "a;b";\npub(in crate::pmu_bringup) const R: &str = r#"c;d"#;\nconst A: [u8; 4] = [0u8; 4];\n'
                  'const LT: bool = 1 < 2;\nconst GT: bool = 2 > 1;\n'
                  'pub(crate) fn f_raw() -> &\'static str { r#"\n}\n"# }\npub fn f_cmt() -> char { /* /*\n}\n*/ */ \'}\' }\n'
                  'pub(in crate::pmu_bringup) const fn f_cont() -> &\'static str { "a\\\n}b" }\n'
                  'pub unsafe fn f_cg() -> Buf<{ 1 + 1 }> { Buf([7, 8]) }\n'
                  'pub(super) fn f_sup() -> u8 { 9 }\n')
        extracted = extract_functions(sample, ["f_raw", "f_cmt", "f_cont", "f_cg", "f_sup"], ("S", "R", "A", "LT"))
        self.assertNotIn("GT", extracted)
        compile_and_run('struct Buf<const N: usize>([u8; N]);\n' + extracted
                        + '#[test] fn ok() {\n    // SAFETY: test-only synthetic unsafe fn with no preconditions.\n'
                        + '    assert_eq!((S, R, A, LT, f_cont(), unsafe { f_cg() }.0, f_sup()), ("a;b", "c;d", [0; 4], true, "a}b", [7, 8], 9));\n'
                        + '    assert!(f_raw().contains(\'}\') && f_cmt() == \'}\');\n}\n',
                        "harness_extract_test", include_mock=False)
        compile_and_run(MOCK_CONTRACT_RS, "pmu_mock_contract", include_mock=True)


if __name__ == "__main__":
    unittest.main()
