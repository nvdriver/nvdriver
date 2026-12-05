#[path = "../src/nvidia/src/gpu/gp100_cold_devinit.rs"]
mod gp100_cold_devinit;
#[path = "../src/nvidia/src/gpu/gp100_cold_devinit_pio.rs"]
mod gp100_cold_devinit_pio;
#[path = "../src/nvidia/src/gpu/gp100_vbios_devinit.rs"]
mod gp100_vbios_devinit;

use gp100_cold_devinit::{Phase, Transport};
use gp100_cold_devinit_pio::{Backend, Error, FakeRegisterIo, PMU_BASE};

#[derive(Default)]
struct Fake {
    values: std::collections::BTreeMap<u32, u32>,
    reads: Vec<u32>,
    bad_readback: Option<u32>,
    scrub_busy: bool,
    fail: Option<u32>,
}

impl FakeRegisterIo for Fake {
    type Error = u32;
    fn read32(&mut self, register: u32) -> Result<u32, u32> {
        self.reads.push(register);
        if self.fail == Some(register) {
            return Err(register);
        }
        if self.bad_readback == Some(register) {
            return Ok(0x55aa55aa);
        }
        if register == PMU_BASE + 0x10c && self.scrub_busy {
            return Ok(6);
        }
        Ok(*self.values.get(&register).unwrap_or(&0))
    }
    fn write32(&mut self, register: u32, value: u32) -> Result<(), u32> {
        if self.fail == Some(register) {
            return Err(register);
        }
        self.values.insert(register, value);
        Ok(())
    }
    fn wait_one_ms(&mut self) -> Result<(), u32> {
        Ok(())
    }
}

#[test]
fn exact_reset_is_bounded_and_not_post_evidence() {
    let mut backend = Backend::fake_only(Fake::default());
    backend.phase(Phase::DevinitReset);
    backend.reset_pmu().unwrap();
    let evidence = backend.evidence();
    assert_eq!(evidence.resets, 1);
    assert!(!evidence.physical_post_confirmed);
}

#[test]
fn reset_scrub_timeout_is_fail_closed() {
    let mut backend = Backend::fake_only(Fake {
        scrub_busy: true,
        ..Fake::default()
    });
    assert_eq!(
        backend.reset_pmu(),
        Err(Error::ScrubTimeout {
            samples: 11,
            last: 6
        })
    );
    assert_eq!(backend.evidence().resets, 0);
}

#[test]
fn control_readback_mismatch_is_fail_closed() {
    let mut backend = Backend::fake_only(Fake {
        bad_readback: Some(0x200),
        ..Fake::default()
    });
    assert!(matches!(
        backend.reset_pmu(),
        Err(Error::Readback {
            register: 0x200,
            ..
        })
    ));
    assert_eq!(backend.evidence().resets, 0);
}

#[test]
fn transport_error_preserves_register_identity() {
    let register = PMU_BASE + 0x048;
    let mut backend = Backend::fake_only(Fake {
        fail: Some(register),
        ..Fake::default()
    });
    assert_eq!(
        backend.reset_pmu(),
        Err(Error::Io {
            register,
            error: register
        })
    );
}

#[test]
fn address_overflow_is_fail_closed() {
    let mut backend = Backend::fake_only(Fake::default());
    assert_eq!(
        backend.write_dmem_word(u32::MAX - 3, 0),
        Err(Error::AddressOverflow {
            address: u32::MAX - 3
        })
    );
}

#[test]
fn pio_upload_does_not_invent_data_port_readback() {
    let mut backend = Backend::fake_only(Fake::default());
    backend.write_imem_word(0, 0x1122_3344, false).unwrap();
    backend.write_dmem_word(0, 0x5566_7788).unwrap();
    let fake = backend.into_inner();
    assert!(!fake.reads.contains(&(PMU_BASE + 0x184)));
    assert!(!fake.reads.contains(&(PMU_BASE + 0x1c4)));
}
