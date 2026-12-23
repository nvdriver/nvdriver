include!("pmu_bringup_mock.rs");

use nv_rs_core::gpu::pmu_volt::{
    self, SS_OFF_VOLT_RAIL_GET_STATUS as BASE, SS_SIZE_VOLT_RAIL_GET_STATUS as SIZE,
    VOLT_RAIL_STATUS_ENTRY_BYTES as ENTRY, VOLT_RAIL_STATUS_HDR_BYTES as HDR,
};

struct State {
    transport: RefCell<Transport>,
    budget: RefCell<Option<u64>>,
    volt_pacing: RefCell<pmu_volt::VoltAskPacing>,
    status_shape: RefCell<Option<(u32, u16)>>,
    volt_rpc_buf: RefCell<[u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            transport: RefCell::default(),
            budget: RefCell::default(),
            volt_pacing: RefCell::default(),
            status_shape: RefCell::default(),
            volt_rpc_buf: RefCell::new([0; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]),
        }
    }
}
impl MockTransport for State {
    fn transport(&self) -> &RefCell<Transport> {
        &self.transport
    }
}

type ScaleLog = (u32, u32, u32, u32, u32);
thread_local! {
    static SCALE_LOGS: RefCell<Vec<ScaleLog>> = const { RefCell::new(Vec::new()) };
    static FORBID_SET: Cell<bool> = const { Cell::new(false) };
}
fn reset_logs() {
    reset_power_logs();
    SCALE_LOGS.with(|v| v.borrow_mut().clear());
    FORBID_SET.set(false);
}
fn scale_logs() -> Vec<ScaleLog> {
    SCALE_LOGS.with(|v| v.borrow().clone())
}

#[allow(clippy::too_many_arguments)]
fn nv_rs_volt_scale_log(_: u32, a: u32, b: u32, c: u32, d: u32, e: u32, _: u32, _: u32) {
    SCALE_LOGS.with(|v| v.borrow_mut().push((a, b, c, d, e)));
}
fn nv_rs_os_busy_us(_: u32) {
    assert!(!FORBID_SET.get(), "unexpected VOLT_SET_VOLTAGE delay");
}

struct VoltHooks {
    live_uv: u32,
    max_limit_uv: u32,
    set_rpcs: Vec<u32>,
}
impl VoltHooks {
    fn volt_set_target(bus: &MockBus, cmd: PostedCmd) -> Option<u32> {
        (cmd.unit == pmu_volt::UNIT_VOLT && cmd.func == pmu_volt::FUNC_VOLT_SET_VOLTAGE)
            .then(|| bus.surface_u32(cmd.req_off + 0x1c))
    }
}
impl MockHooks for VoltHooks {
    fn on_post(&mut self, bus: &mut MockBus, cmd: PostedCmd) -> Result<bool, NvStatus> {
        if let Some(target) = Self::volt_set_target(bus, cmd) {
            self.set_rpcs.push(target);
        }
        Ok(true)
    }
    fn on_auto_reply(&mut self, bus: &mut MockBus, cmd: PostedCmd) {
        let (class_id, copy_out) = (
            bus.surface[cmd.req_off as usize + 0x10],
            bus.surface[cmd.req_off as usize + 0x11],
        );
        if cmd.unit == pmu_volt::UNIT_VOLT && cmd.func == pmu_volt::FUNC_VOLT_RAIL_GET_VOLTAGE {
            bus.surface_put_bytes(cmd.req_off + 16, &self.live_uv.to_le_bytes());
        } else if let Some(target) = Self::volt_set_target(bus, cmd) {
            self.live_uv = target;
        } else if cmd.unit == pmu_volt::UNIT_VOLT
            && cmd.func == pmu_volt::FUNC_BOARDOBJ_GRP_CMD
            && class_id == pmu_volt::CLASS_VOLT_RAIL
            && copy_out == 1
        {
            let entry = BASE + HDR as u32;
            bus.surface_put_bytes(entry + 12, &self.live_uv.to_le_bytes());
            bus.surface_put_bytes(entry + 32, &self.max_limit_uv.to_le_bytes());
        }
    }
}

type PmuIo<'a, 'b> = PmuMockIo<'a, 'b, State, MockRegisters, VoltHooks>;
fn start_volt<'a>(state: &'a State) -> PmuIo<'a, 'a> {
    let regs = MockRegisters::with_extra([(0x0002_0340, 0x00a0), (0x0002_0344, 0x0043)], true);
    let hooks = VoltHooks {
        live_uv: 800_000,
        max_limit_uv: 875_000,
        set_rpcs: Vec::new(),
    };
    let io = PmuIo::started(state, regs, hooks, (BASE + SIZE) as usize, 0xa5);
    *state.status_shape.borrow_mut() = Some((1, 1));
    io
}
impl PmuIo<'_, '_> {
    fn held(&self) -> bool {
        self.is_fixed_surface_held(FixedSurface::VoltRailStatus)
    }
    fn status_bytes_written(&self) -> usize {
        self.bus.bar2_bytes_written_in(BASE..BASE + SIZE)
    }
}

/* PRODUCTION */

#[test]
fn silent_timeout_guards_status_surface_and_late_reply_recovers() {
    reset_logs();
    let state = State::default();
    let mut io = start_volt(&state);

    io.mode = Mode::Silent;
    let (st1, rail1) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st1, pmu_fbq::TIMEOUT.0);
    assert!(rail1.is_none());
    assert!(io.held());
    assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);

    // Retry while held: zero BAR2 writes, zero command posts, returns STATE_IN_USE.
    io.clear_bar2_log();
    let posts_before = io.posts.len();
    io.mode = Mode::Reject;
    let (st2, rail2) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st2, pmu_fbq::STATE_IN_USE.0);
    assert!(rail2.is_none());
    assert_eq!(io.bar2_writes, 0);
    assert_eq!(io.status_bytes_written(), 0);
    assert_eq!(io.posts.len(), posts_before);
    assert!(io.held());

    // Enqueue late reply for seq 1; retry retires it and proceeds to stage & succeed.
    io.enqueue_reply(1);
    io.mode = Mode::AutoReply;
    let (st3, rail3) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st3, 0);
    let parsed = rail3.expect("expected parsed rail status");
    assert_eq!((parsed.cur_uv, parsed.max_limit_uv), (800_000, 875_000));
    assert!(!io.held());
    assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);
    assert_eq!(
        io.bar2_reads_in(BASE..BASE + SIZE),
        vec![(BASE + HDR as u32, ENTRY)]
    );
}

#[test]
fn truncated_foreign_reply_keeps_volt_rail_owner_held_and_blocks_rewrite() {
    for &(size, length) in &[
        (16u8, 12u16),
        (20, 16),
        (21, 17),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        reset_logs();
        let state = State::default();
        let mut io = start_volt(&state);

        // 1. Cancel LPQ VOLT_RAIL_GET_STATUS (seq 1).
        io.mode = Mode::Silent;
        let (st0, _) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st0, pmu_fbq::TIMEOUT.0);
        assert!(io.held());

        // 2. Cancel HPQ inline RPC (seq 2).
        let mut hpq = [0u8; 0x20];
        hpq[1] = pmu_fbq::UNIT_INIT;
        hpq[2] = 0x09;
        let hpq_res = {
            let transport = field!(io, transport);
            transport.execute_on(&mut io, Queue::High, &mut hpq)
        };
        assert_eq!(hpq_res, Ok(pmu_fbq::TIMEOUT));

        // 3. Seed self.message[20]=1 with non-reply event (0xf, 5), then enqueue
        //    a truncated (0xf, 4) reply for seq 2.
        io.clear_bar2_log();
        let num1 = io.next_msg_number();
        let num2 = io.next_msg_number();
        let seed = custom_msg(0x0f, 24, 20, 0x0f, 5, 1, 0, num1);
        let trunc = custom_msg(0x0f, size, length, 0x0f, 4, 2, 0, num2);
        io.enqueue_raw(&seed);
        io.enqueue_raw(&trunc);
        io.mode = Mode::Reject;

        let (st, rail) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(
            st,
            0x80 | (pmu_fbq::NOT_SUPPORTED.0 & 0x7f),
            "{size}/{length}"
        );
        assert!(rail.is_none());
        assert!(io.held(), "{size}/{length}");
        assert_eq!(io.status_bytes_written(), 0, "{size}/{length}");

        // 4. Valid 24-byte reply for foreign seq 2 retires only seq 2; owner 1 stays held.
        io.enqueue_reply(2);
        let (st_foreign, rail_foreign) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st_foreign, pmu_fbq::STATE_IN_USE.0, "{size}/{length}");
        assert!(rail_foreign.is_none());
        assert!(io.held(), "{size}/{length}");
        assert_eq!(io.status_bytes_written(), 0, "{size}/{length}");

        // 5. Genuine 24-byte reply for seq 1 clears owner and permits restaging.
        io.enqueue_reply(1);
        io.mode = Mode::AutoReply;
        let (st_ok, rail_ok) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st_ok, 0);
        assert!(rail_ok.is_some());
        assert!(!io.held());
        assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);
    }
}

#[test]
fn all_three_callers_block_restaging_and_volt_set_while_held() {
    reset_logs();
    let state = State::default();
    let mut io = start_volt(&state);
    io.hooks.live_uv = 800_000;
    io.hooks.max_limit_uv = 875_000;

    // Seed held owner via silent status call.
    io.mode = Mode::Silent;
    let (st0, _) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st0, pmu_fbq::TIMEOUT.0);
    assert!(io.held());

    // 1) Startup caller (`runtime_pmu_volt_init_and_scale`): zero status writes, zero SET.
    io.clear_bar2_log();
    io.hooks.set_rpcs.clear();
    FORBID_SET.set(true);
    io.mode = Mode::AutoReply;
    let init = runtime_pmu_volt_init_and_scale(&mut io, 850_000);
    assert!(!init.raised);
    assert_eq!(io.status_bytes_written(), 0);
    assert!(io.hooks.set_rpcs.is_empty());
    let logs = scale_logs();
    assert_eq!(logs.last().unwrap().1, 0);
    assert_eq!(logs.last().unwrap().2, 0xee00 | pmu_fbq::STATE_IN_USE.0);

    // 2) Live caller (`runtime_pmu_volt_ask`): zero status writes, zero SET, answered=false.
    clock::NS.set(5_000_000_000);
    let (observed_uv, answered) = runtime_pmu_volt_ask(&mut io, 0, Some(800_000), 850_000);
    assert!(!answered);
    assert_eq!(observed_uv, Some(800_000));
    assert_eq!(io.status_bytes_written(), 0);
    assert!(io.hooks.set_rpcs.is_empty());

    // 3) Restore caller (`runtime_pmu_volt_restore_to`): Err(cur_uv), zero status writes/SET.
    let rest = runtime_pmu_volt_restore_to(&mut io, 800_000, 750_000, true);
    assert_eq!(rest, Err(800_000));
    assert_eq!(io.status_bytes_written(), 0);
    assert!(io.hooks.set_rpcs.is_empty());
    FORBID_SET.set(false);

    // 4) After genuine late reply retires seq 1, live ask issues VOLT_SET and
    //    publication recording and auto-reply both agree on the stepped target.
    io.enqueue_reply(1);
    let (stepped_uv, stepped_answered) = runtime_pmu_volt_ask(&mut io, 0, Some(800_000), 825_000);
    assert!(stepped_answered);
    assert_eq!(stepped_uv, Some(825_000));
    assert!(!io.held());
    assert_eq!(io.hooks.set_rpcs, vec![825_000]);
    assert_eq!(io.hooks.live_uv, 825_000);
}

#[test]
fn volt_load_uses_shared_encoder_and_checks_halt_on_error() {
    for (name, fail_load, fw_err, cpuctl, expected) in [
        ("ok", false, None, 0u32, (0u32, 0u32)),
        ("fw_56", false, Some(1u8), 0x10, (0x56, 0x56)),
        ("fw_65", false, Some(4u8), 0x00, (0x65, 0x65)),
        ("err_c0", true, None, 0x10, (0xc0, 0xc0)),
    ] {
        reset_logs();
        let state = State::default();
        let mut io = start_volt(&state);
        io.mode = Mode::AutoReply;
        io.registers.cpuctl.set(cpuctl);
        if fail_load {
            io.fail_on_func = Some(pmu_volt::FUNC_VOLT_LOAD);
        }
        if let Some(fw) = fw_err {
            io.fw_on_func = Some((pmu_volt::FUNC_VOLT_LOAD, fw));
        }

        let res = runtime_pmu_volt_load(&mut io, None);
        assert_eq!(res, expected, "case {name}");
        assert_eq!(
            io.state.transport.borrow().has_failed(),
            expected.0 != 0 && cpuctl == 0x10,
            "halt latch case {name}"
        );
    }
}

#[test]
fn pacing_and_halt_margins_preserved_across_pre_and_post_retirement_errors() {
    const S: u64 = 1_000_000_000;
    reset_logs();
    let state = State::default();
    let mut io = start_volt(&state);

    io.mode = Mode::Silent;
    clock::NS.set(0);
    assert_eq!(
        runtime_pmu_volt_step_live(&mut io, Some(800_000), 850_000),
        Some(800_000)
    );
    assert!(io.held());

    // Sustained pre-retirement service error (Before -> 0xc0) keeps exponential backoff.
    io.mode = Mode::Before;
    let mut now = 0u64;
    for expected_wait_s in [1u64, 2, 4, 8, 16, 32, 32] {
        let due = now + expected_wait_s * S;
        assert!(!io.state.volt_pacing.borrow().due(due - 1));
        assert!(io.state.volt_pacing.borrow().due(due));
        clock::NS.set(due);
        assert_eq!(
            runtime_pmu_volt_step_live(&mut io, Some(800_000), 850_000),
            Some(800_000)
        );
        assert!(io.held());
        now = due;
    }

    // Unconfirmed/PRI-fault CPUCTL does not latch transport failure.
    for cpuctl in [0u32, 0xbad0_0010, u32::MAX] {
        io.registers.cpuctl.set(cpuctl);
        pmu_handle_if_halted(&mut io, 0);
        assert!(!io.state.transport.borrow().has_failed());
    }
    // Confirmed halt (0x10) latches failure and clears cached status shape.
    *io.state.status_shape.borrow_mut() = Some((1, 2));
    io.registers.cpuctl.set(0x10);
    pmu_handle_if_halted(&mut io, 0);
    assert!(io.state.transport.borrow().has_failed());
    assert!(io.state.status_shape.borrow().is_none());

    // Post-retirement Ack error on a fresh transport resets backoff (`answered=true`).
    let state2 = State::default();
    let mut io2 = start_volt(&state2);
    io2.mode = Mode::Ack;
    clock::NS.set(2 * S);
    let (_, answered2) = runtime_pmu_volt_ask(&mut io2, 0, Some(800_000), 850_000);
    assert!(answered2);
    assert!(!io2.held());
}

#[test]
fn answered_fw_errors_and_pre_publication_failures_do_not_hold_surface() {
    for mode in [
        Mode::Fw(4),
        Mode::Fw(0x13),
        Mode::Fw(1),
        Mode::Reject,
        Mode::Copy,
        Mode::Ack,
    ] {
        reset_logs();
        let state = State::default();
        let mut io = start_volt(&state);
        io.mode = mode;
        let (st, rail) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_ne!(st, 0, "mode {mode:?}");
        assert!(rail.is_none(), "mode {mode:?}");
        assert!(!io.held(), "mode {mode:?} must not hold surface");

        io.clear_bar2_log();
        io.mode = Mode::AutoReply;
        let (st_ok, rail_ok) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st_ok, 0, "mode {mode:?}");
        assert!(rail_ok.is_some(), "mode {mode:?}");
        assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);
    }
}
