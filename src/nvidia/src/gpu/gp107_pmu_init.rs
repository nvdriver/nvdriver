//! Bounded first INIT verification for the authenticated GP107 PMU.
//!
//! The transaction owns the firmware, framebuffer bytes, register lock and DMA
//! mappings. It stages an instance block and a zeroed framebuffer surface before
//! calling the Load routine in NVIDIA's driver. A successful probe still stops the Falcon before
//! the caller starts ACR unload or restores any VRAM.

use super::{pmu_fbq, pmu_irq_service, pmu_ls_start};
use nv_rs_abi::NvStatus;

const PAGE: u64 = 0x1000;
pub const SURFACE_BYTES: u32 = 0x20_7a00;
pub const SURFACE_VA: u64 = 0x400_0000;
/// One instance, one root, three directories and two small-page tables.
pub const INSTANCE_BYTES: u64 = 7 * PAGE;

const INIT_WAIT_LINE: u32 = 0x32c;
const INVALID_STATE: NvStatus = NvStatus(0x40);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Framebuffer {
    pub instance: u64,
    pub surface: u64,
    pub end: u64,
}

impl Framebuffer {
    /// Reserve the PMU address-space pages and surface inside the owner's
    /// saved framebuffer range. `start` follows all ACR-owned pages.
    pub fn place(start: u64, limit: u64) -> Result<Self, NvStatus> {
        if start & (PAGE - 1) != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let surface = start
            .checked_add(INSTANCE_BYTES)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let bytes = u64::from(SURFACE_BYTES).div_ceil(PAGE) * PAGE;
        let end = surface
            .checked_add(bytes)
            .filter(|end| *end <= limit)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        // The bind subtracts no aperture bits, so both the instance block and
        // surface pages must fit the 40-bit (28-bit 4 KiB page number) field.
        if start >> 40 != 0 || (end - 1) >> 40 != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(Self {
            instance: start,
            surface,
            end,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub arguments: [u8; pmu_ls_start::ARGUMENT_BYTES],
    pub falcon_value: u16,
    pub build: [[u8; pmu_fbq::BUILD_FIELD_BYTES]; 2],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Init(NvStatus),
    /// The owner must keep framebuffer/DMA storage reserved until the
    /// Falcon is confirmed stopped.
    Stop {
        status: NvStatus,
        init_error: Option<NvStatus>,
    },
}

const SURFACE_ALIGNED_BYTES: u64 = (SURFACE_BYTES as u64).div_ceil(PAGE) * PAGE;

fn valid_range_40bit(start: u64, len: u64) -> Option<u64> {
    if start & (PAGE - 1) != 0 || len == 0 {
        return None;
    }
    let end = start.checked_add(len)?;
    if start >> 40 != 0 || (end - 1) >> 40 != 0 {
        return None;
    }
    Some(end)
}

fn valid_inputs(inputs: &pmu_ls_start::Inputs) -> bool {
    if inputs.surface_bytes != SURFACE_BYTES {
        return false;
    }
    let Some(inst_end) = valid_range_40bit(inputs.instance_address, INSTANCE_BYTES) else {
        return false;
    };
    let Some(surf_end) = valid_range_40bit(inputs.surface_address, SURFACE_ALIGNED_BYTES) else {
        return false;
    };
    // Instance block and PMU surface ranges must be disjoint.
    inst_end <= inputs.surface_address || surf_end <= inputs.instance_address
}

/// Start a signed GP107 PMU on the caller's framebuffer and take a real INIT
/// message. The caller owns the transport and must quiesce the Falcon before
/// releasing the framebuffer or DMA mapping, including on partial failure.
pub fn start<S: pmu_ls_start::Io + pmu_fbq::Io>(
    io: &mut S,
    inputs: &pmu_ls_start::Inputs,
    transport: &mut pmu_fbq::Transport,
    mut poll_delay: impl FnMut(),
) -> Result<Receipt, NvStatus> {
    if !valid_inputs(inputs) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if !transport.is_pascal() || transport.is_ready() || transport.has_failed() {
        return Err(INVALID_STATE);
    }
    let load = pmu_ls_start::load(io, inputs)?;
    if load.status != NvStatus::OK {
        return Err(load.status);
    }
    if load.state != pmu_irq_service::STATE_STARTED {
        return Err(INVALID_STATE);
    }
    wait_init(io, transport, &mut poll_delay)?;
    transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
        pmu_irq_service::STATE_INIT_DONE,
    ));
    Ok(Receipt {
        arguments: load.arguments,
        falcon_value: transport.falcon_value(),
        build: transport.build,
    })
}

/// Exercise the normal direct Load path and require a valid INIT received
/// through the PMU interrupt service. The consumer supplies the read-only
/// clock/fuse providers and memory operations through the existing traits.
/// The stop callback must quiesce PMU DMA even on partial startup failures.
pub fn verify<S: pmu_ls_start::Io + pmu_fbq::Io>(
    io: &mut S,
    inputs: &pmu_ls_start::Inputs,
    poll_delay: impl FnMut(),
    after_init: impl FnOnce(&mut S, &mut pmu_fbq::Transport) -> Result<(), NvStatus>,
    stop: impl FnOnce(&mut S, &mut pmu_fbq::Transport) -> Result<(), NvStatus>,
) -> Result<Receipt, Error> {
    if !valid_inputs(inputs) {
        return Err(Error::Init(NvStatus::INVALID_ARGUMENT));
    }

    let mut transport = pmu_fbq::Transport::for_pascal();
    let result = (|| {
        let receipt = start(io, inputs, &mut transport, poll_delay)?;
        after_init(io, &mut transport)?;
        Ok(receipt)
    })();
    let stopped = stop(io, &mut transport);
    transport.shut_down();
    stopped.map_err(|status| Error::Stop {
        status,
        init_error: result.as_ref().err().copied(),
    })?;
    result.map_err(Error::Init)
}

fn wait_init<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut pmu_fbq::Transport,
    poll_delay: &mut impl FnMut(),
) -> Result<(), NvStatus> {
    let gate = pmu_irq_service::Gate::running(pmu_irq_service::STATE_STARTED);
    let mut scratch = [0; 0x18];
    let mut timeout = io.timeout_start()?;
    loop {
        if io.interrupt_pass()? {
            let pass = pmu_irq_service::service(io, transport, &gate, &mut scratch)?;
            if let Some(status) = pass.init {
                return match (status, transport.is_ready()) {
                    (NvStatus::OK, true) => Ok(()),
                    (NvStatus::OK, false) => Err(INVALID_STATE),
                    _ => Err(status),
                };
            }
        }
        let status = io.timeout_check(&mut timeout, INIT_WAIT_LINE)?;
        if status != NvStatus::OK {
            return Err(status);
        }
        poll_delay();
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::pmu_irq_service::tests::Model;
    use std::vec;

    #[test]
    fn lays_out_both_small_page_tables_and_surface() {
        let base = 0x1_1234_5000;
        let memory = Framebuffer::place(base, base + 0x20f000).unwrap();
        assert_eq!(
            memory,
            Framebuffer {
                instance: base,
                surface: base + 0x7000,
                end: base + 0x20f000,
            }
        );
        assert_eq!(
            Framebuffer::place(base, memory.end - 1),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert_eq!(
            Framebuffer::place(base + 1, memory.end),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            Framebuffer::place(1 << 40, (1 << 40) + 0x20f000),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn succeeds_only_after_the_firmware_init_interrupt() {
        let mut model = Model::new(0, 1);
        let mut init = vec![0; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x20..0x26].copy_from_slice(&[0x00, 0x01, 0x00, 0x02, 0x34, 0x12]);
        model
            .deliveries
            .push((1, 1, vec![(pmu_fbq::MSGQ_OFFSET as usize, init)]));
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_pascal();
        assert!(!transport.is_ready());

        assert_eq!(wait_init(&mut model, &mut transport, &mut || {}), Ok(()));
        assert!(transport.is_ready());
        assert_eq!(transport.falcon_value(), 0x1234);
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 1);
    }

    #[test]
    fn preserves_a_firmware_init_timeout() {
        let mut model = Model::new(0, 1);
        let mut init = vec![0; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x26] = 4;
        model
            .deliveries
            .push((1, 1, vec![(pmu_fbq::MSGQ_OFFSET as usize, init)]));
        let mut transport = pmu_fbq::Transport::for_pascal();
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || {}),
            Err(pmu_fbq::TIMEOUT)
        );
        assert!(transport.has_failed());
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 1);
    }

    #[test]
    fn a_pending_bit_without_init_is_a_failure() {
        let mut model = Model::new(0, 1);
        model.deliveries.push((1, 1, vec![]));
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_pascal();
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || {}),
            Err(INVALID_STATE)
        );
        assert!(!transport.is_ready());
    }

    #[test]
    fn an_empty_queue_times_out() {
        let mut model = Model::new(0, 0);
        model.reads.insert(pmu_irq_service::IRQSTAT, vec![0]);
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_pascal();
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || {}),
            Err(pmu_fbq::TIMEOUT)
        );
        assert!(!transport.is_ready());
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 0);
    }

    const SENTINEL_LOAD_ERR: NvStatus = NvStatus(0x55);

    struct StartStub {
        fbq: Model,
        load_err: Option<NvStatus>,
        load_calls: usize,
    }

    impl StartStub {
        fn new(fbq: Model, load_err: Option<NvStatus>) -> Self {
            Self {
                fbq,
                load_err,
                load_calls: 0,
            }
        }
    }

    impl pmu_fbq::Io for StartStub {
        type Timeout = <Model as pmu_fbq::Io>::Timeout;
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.fbq.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.fbq.write32(offset, value)
        }
        fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
            self.fbq.surface_read(offset, out)
        }
        fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
            self.fbq.surface_write(offset, bytes)
        }
        fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
            self.fbq.timeout_start()
        }
        fn timeout_check(
            &mut self,
            timeout: &mut Self::Timeout,
            line: u32,
        ) -> Result<NvStatus, NvStatus> {
            self.fbq.timeout_check(timeout, line)
        }
        fn bus_flush(&mut self) -> Result<(), NvStatus> {
            self.fbq.bus_flush()
        }
        fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
            self.fbq.interrupt_pass()
        }
        fn init_done(&mut self) -> Result<(), NvStatus> {
            self.fbq.init_done()
        }
        fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
            self.fbq.gpu_section(begin)
        }
        fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
            self.fbq.falcon_lookup(falcon)
        }
    }

    impl pmu_ls_start::Io for StartStub {
        type Timeout = ();
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(match offset {
                pmu_ls_start::ENGINE_RESET_STATUS => 1 << 4,
                pmu_ls_start::BIND_DONE => 1,
                pmu_ls_start::HWCFG => 0x100 << 9,
                _ => 0,
            })
        }
        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(())
        }
        fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
            Ok(())
        }
        fn timeout_check(
            &mut self,
            _timeout: &mut Self::Timeout,
            _line: u32,
        ) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }
        fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(())
        }
        fn feature_state(&mut self, _feature: u32, _engine: u32) -> Result<u32, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(0)
        }
        fn record_feature(
            &mut self,
            _feature: u32,
            _engine: u32,
            _on: bool,
        ) -> Result<(), NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(())
        }
        fn vbios_slot_238(&mut self, _argument: u32) -> Result<u32, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(0)
        }
        fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(NvStatus::OK)
        }
        fn page_size(&mut self, _memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(NvStatus::OK)
        }
        fn address_space_map(
            &mut self,
            _memory: pmu_ls_start::Memory,
        ) -> Result<Result<u64, NvStatus>, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(Ok(SURFACE_VA))
        }
        fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(NvStatus::OK)
        }
        fn bus_flush(&mut self) -> Result<(), NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(())
        }
        fn surface_store_address(&mut self, _address: u64) -> Result<bool, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(true)
        }
        fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(Ok(540_000))
        }
        fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok((NvStatus::OK, false))
        }
        fn state_dump(&mut self) -> Result<(), NvStatus> {
            self.load_calls += 1;
            if let Some(err) = self.load_err {
                return Err(err);
            }
            Ok(())
        }
    }

    fn sample_inputs() -> pmu_ls_start::Inputs {
        let mut inputs = pmu_ls_start::Inputs::traced_v100();
        inputs.instance_address = 0x1_0000_0000;
        inputs.surface_address = 0x1_0000_7000;
        inputs.surface_bytes = SURFACE_BYTES;
        inputs.buffer = false;
        inputs.gcx = false;
        inputs.lpwr_gating = false;
        inputs.second_surface = false;
        inputs
    }

    fn ready_init_model() -> Model {
        let mut model = Model::new(0, 1);
        let mut init = vec![0; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x20..0x26].copy_from_slice(&[0x00, 0x01, 0x00, 0x02, 0x34, 0x12]);
        model
            .deliveries
            .push((1, 1, vec![(pmu_fbq::MSGQ_OFFSET as usize, init)]));
        model.checks.push(pmu_fbq::TIMEOUT.0);
        model
    }

    #[test]
    fn volta_failed_firmware_init_still_returns_invalid_state() {
        let mut model = Model::new(0, 1);
        let mut init = vec![0; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x26] = 4;
        model
            .deliveries
            .push((1, 1, vec![(pmu_fbq::MSGQ_OFFSET as usize, init)]));
        let mut transport = pmu_fbq::Transport::default();
        assert!(!transport.is_pascal());
        let gate = pmu_irq_service::Gate::running(pmu_irq_service::STATE_STARTED);
        let mut scratch = [0; 0x18];
        assert_eq!(
            pmu_irq_service::service(&mut model, &mut transport, &gate, &mut scratch),
            Err(INVALID_STATE)
        );
    }

    #[test]
    fn start_rejects_bad_inputs_overlapping_ranges_and_non_pascal_transport() {
        let mut stub = StartStub::new(Model::new(0, 0), Some(SENTINEL_LOAD_ERR));
        let inputs = sample_inputs();

        // Non-Pascal (Volta default) transport is refused before touching IO.
        let mut non_pascal = pmu_fbq::Transport::default();
        assert_eq!(
            start(&mut stub, &inputs, &mut non_pascal, || {}),
            Err(INVALID_STATE)
        );
        assert_eq!(stub.load_calls, 0);

        // Failed transport is refused before touching IO.
        let mut failed = pmu_fbq::Transport::for_pascal();
        failed.mark_failed();
        assert_eq!(
            start(&mut stub, &inputs, &mut failed, || {}),
            Err(INVALID_STATE)
        );
        assert_eq!(stub.load_calls, 0);

        let mut t = pmu_fbq::Transport::for_pascal();
        // Misaligned surface address, bad surface size, overlapping ranges, and 40-bit overflow.
        let mut bad_surface = inputs;
        bad_surface.surface_address |= 0x10;
        assert_eq!(
            start(&mut stub, &bad_surface, &mut t, || {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut bad_bytes = inputs;
        bad_bytes.surface_bytes = SURFACE_BYTES - 1;
        assert_eq!(
            start(&mut stub, &bad_bytes, &mut t, || {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut overlapping = inputs;
        overlapping.surface_address = overlapping.instance_address;
        assert_eq!(
            start(&mut stub, &overlapping, &mut t, || {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut surf_past_40bit = inputs;
        surf_past_40bit.surface_address = (1u64 << 40) - PAGE;
        assert_eq!(
            start(&mut stub, &surf_past_40bit, &mut t, || {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut inst_past_40bit = inputs;
        inst_past_40bit.instance_address = (1u64 << 40) - PAGE;
        assert_eq!(
            start(&mut stub, &inst_past_40bit, &mut t, || {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(stub.load_calls, 0);
    }

    #[test]
    fn start_and_verify_succeed_and_transition_to_init_done() {
        let mut stub = StartStub::new(ready_init_model(), None);
        let inputs = sample_inputs();
        let events = core::cell::RefCell::new(vec![]);
        let receipt = verify(
            &mut stub,
            &inputs,
            || {},
            |_, transport| {
                events.borrow_mut().push("after_init");
                assert!(transport.is_ready());
                assert_eq!(
                    transport.interrupt_entry,
                    Some(pmu_irq_service::Gate::running(
                        pmu_irq_service::STATE_INIT_DONE
                    ))
                );
                Ok(())
            },
            |_, _| {
                events.borrow_mut().push("stop");
                Ok(())
            },
        )
        .expect("verify should succeed on clean load + INIT");
        assert_eq!(receipt.falcon_value, 0x1234);
        assert_eq!(*events.borrow(), vec!["after_init", "stop"]);
        assert!(stub.load_calls > 0);
    }

    #[test]
    fn verify_runs_stop_on_init_or_after_init_failure_and_surfaces_stop_error() {
        let mut stub = StartStub::new(Model::new(0, 0), Some(SENTINEL_LOAD_ERR));

        // Invalid inputs fail before calling stop.
        let mut bad = sample_inputs();
        bad.surface_bytes = 0;
        let mut stop_called = false;
        let res = verify(
            &mut stub,
            &bad,
            || {},
            |_, _| Ok(()),
            |_, _| {
                stop_called = true;
                Ok(())
            },
        );
        assert_eq!(res, Err(Error::Init(NvStatus::INVALID_ARGUMENT)));
        assert!(!stop_called);

        // Valid inputs that fail during load still run stop and preserve init_error when stop fails.
        let valid = sample_inputs();
        let res2 = verify(
            &mut stub,
            &valid,
            || {},
            |_, _| Ok(()),
            |_, _| {
                stop_called = true;
                Err(pmu_fbq::TIMEOUT)
            },
        );
        assert!(stop_called);
        assert_eq!(
            res2,
            Err(Error::Stop {
                status: pmu_fbq::TIMEOUT,
                init_error: Some(SENTINEL_LOAD_ERR),
            })
        );

        // Clean start followed by after_init failure still runs stop and propagates after_init error.
        let mut ok_stub = StartStub::new(ready_init_model(), None);
        let mut stop_after_cb = false;
        let res3 = verify(
            &mut ok_stub,
            &valid,
            || {},
            |_, _| Err(NvStatus(0x33)),
            |_, _| {
                stop_after_cb = true;
                Ok(())
            },
        );
        assert!(stop_after_cb);
        assert_eq!(res3, Err(Error::Init(NvStatus(0x33))));

        // Framebuffer::place rejects end crossing the 40-bit boundary.
        let near_top = (1u64 << 40) - PAGE;
        assert_eq!(
            Framebuffer::place(near_top, near_top + 0x20f000),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }
}
