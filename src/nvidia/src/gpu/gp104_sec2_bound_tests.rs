use super::*;
extern crate std;
use std::vec::Vec;

pub(in crate::gpu) struct ReplayRegs {
    instance: u32,
    started: bool,
    pending: bool,
    bad_mailbox: bool,
    bind_pending: bool,
    bind_timeout: bool,
    bind_ack: bool,
    flush_timeout: bool,
    invalidate_written: bool,
    writes: Vec<(u32, u32)>,
}

impl ReplayRegs {
    pub(in crate::gpu) fn new(layout: Layout) -> Self {
        Self {
            instance: layout.instance_word(),
            started: false,
            pending: false,
            bad_mailbox: false,
            bind_pending: false,
            bind_timeout: false,
            bind_ack: false,
            flush_timeout: false,
            invalidate_written: false,
            writes: Vec::new(),
        }
    }

    pub(in crate::gpu) fn detached(layout: Layout) -> Self {
        let mut registers = Self::new(layout);
        registers.instance = 0;
        registers
    }

    pub(in crate::gpu) fn started(&self) -> bool {
        self.started
    }
}

impl RegisterIo for ReplayRegs {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        use super::super::legacy_hal::mmu_v2_pascal as mmu;
        match offset {
            0x70000 => return Ok(u32::from(self.flush_timeout)),
            mmu::NV_PFB_PRI_MMU_CTRL => {
                return Ok(0x0001_0000 | if self.invalidate_written { 1 << 15 } else { 0 });
            }
            0x87008 => {
                return Ok(
                    if self.bind_pending && !self.bind_ack && !self.bind_timeout {
                        8
                    } else {
                        0
                    },
                )
            }
            0x870dc => {
                return Ok(
                    if self.bind_pending && !self.bind_ack && !self.bind_timeout {
                        0x5000
                    } else {
                        0
                    },
                )
            }
            0x87048 | 0x87604 | 0x87090 | 0x870a4 | 0x87004 | 0x87058 => return Ok(0),
            _ => {}
        }
        Ok(match offset - acr_load::SEC2_BASE {
            INSTANCE => self.instance,
            HWCFG => 0x2042_0100,
            DMEM_BOUNDARY => 1,
            flcn::CPUCTL => flcn::CPUCTL_HALTED,
            flcn::MAILBOX0 if self.started && self.pending => MAILBOX_PENDING,
            flcn::MAILBOX0 if self.started && self.bad_mailbox => 0x1d,
            flcn::MAILBOX0 | MAILBOX1 => 0,
            other => panic!("unexpected register {other:#x}"),
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        use super::super::legacy_hal::mmu_v2_pascal as mmu;
        match offset {
            mmu::NV_PFB_PRI_MMU_INVALIDATE => self.invalidate_written = true,
            0x87054 => {
                assert!(self.invalidate_written);
                self.instance = value;
            }
            0x870a4 => self.bind_pending = true,
            0x87058 => self.bind_ack = true,
            _ => {}
        }
        if offset == acr_load::SEC2_BASE + flcn::CPUCTL {
            assert_eq!(value, flcn::CPUCTL_STARTCPU);
            self.started = true;
        }
        Ok(())
    }
}

fn fixture() -> PreparedHs<'static> {
    let mut metadata = [0; 16];
    put(&mut metadata, 0, 3);
    put(&mut metadata, 12, 256);
    PreparedHs {
        layout: &CAPTURE_LAYOUT,
        image: &[],
        descriptor: &[0; 0x54],
        bootloader: &[0x42; 256],
        metadata,
    }
}

#[test]
fn gp104_bound_leaf_matches_archive_start_and_requires_same_instance() {
    let firmware = fixture();
    let mut regs = ReplayRegs::new(*firmware.layout);
    regs.instance ^= 1;
    assert_eq!(run_bound(&mut regs, &firmware, || true), Err(Error::Layout));
    assert!(regs.writes.is_empty());

    let mut regs = ReplayRegs::new(*firmware.layout);
    assert_eq!(run_bound(&mut regs, &firmware, || true), Ok(NvStatus::OK));
    let base = acr_load::SEC2_BASE;
    assert_eq!(regs.writes[0], (base + flcn::DMEMC, 0x0100_0000));
    assert_eq!(regs.writes[22], (base + 0x180, 0x0100_ff00));
    assert_eq!(regs.writes[23], (base + 0x188, 3));
    assert_eq!(
        &regs.writes[regs.writes.len() - 3..],
        &[
            (base + flcn::MAILBOX0, 0xfe),
            (base + flcn::BOOTVEC, 0x300),
            (base + flcn::CPUCTL, flcn::CPUCTL_STARTCPU),
        ]
    );
}

#[test]
fn gp104_bound_leaf_rejects_pending_and_unload_mailbox_as_load_success() {
    let firmware = fixture();
    let mut regs = ReplayRegs::new(*firmware.layout);
    regs.pending = true;
    assert_eq!(run_bound(&mut regs, &firmware, || false), Ok(flcn::TIMEOUT));
    assert!(regs.started());

    let mut regs = ReplayRegs::new(*firmware.layout);
    regs.bad_mailbox = true;
    assert_eq!(
        run_bound(&mut regs, &firmware, || true),
        Ok(acr_load::GENERIC)
    );
}

#[test]
fn gp104_bootstrap_does_not_start_before_flush_and_bind_completion() {
    let firmware = fixture();
    let mut regs = ReplayRegs::detached(*firmware.layout);
    bootstrap(&mut regs, &firmware, || {}).unwrap();
    assert!(regs.started && regs.bind_ack);
    assert_eq!(regs.writes[0], (0x70000, 1));
    assert_eq!(regs.instance, firmware.layout.instance_word());

    let mut regs = ReplayRegs::detached(*firmware.layout);
    regs.flush_timeout = true;
    let error = bootstrap(&mut regs, &firmware, || {}).unwrap_err();
    assert_eq!(error.stage, BootstrapStage::Flush);
    assert_eq!(error.status, flcn::TIMEOUT);
    assert_eq!(regs.writes, [(0x70000, 1)]);

    let mut regs = ReplayRegs::detached(*firmware.layout);
    regs.bind_timeout = true;
    let error = bootstrap(&mut regs, &firmware, || {}).unwrap_err();
    assert_eq!(error.stage, BootstrapStage::Bind);
    assert_eq!(error.status, flcn::TIMEOUT);
    assert!(!regs.started);
    assert!(!regs.bind_ack);

    let mut regs = ReplayRegs::detached(*firmware.layout);
    regs.bad_mailbox = true;
    let error = bootstrap(&mut regs, &firmware, || {}).unwrap_err();
    assert_eq!(error.stage, BootstrapStage::SignedLoad);
    assert!(regs.started);
}
