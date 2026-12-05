#[path = "../src/nvidia/src/gpu/gp100_cold_devinit.rs"]
mod gp100_cold_devinit;
#[path = "../src/nvidia/src/gpu/gp100_cold_devinit_pio.rs"]
mod gp100_cold_devinit_pio;
#[path = "../src/nvidia/src/gpu/gp100_vbios_devinit.rs"]
mod gp100_vbios_devinit;

use gp100_cold_devinit::{run, PostState};
use gp100_cold_devinit_pio::{Backend, FakeRegisterIo, PMU_BASE};
use std::{env, fs};

#[derive(Default)]
struct Fake {
    registers: Vec<(u32, u32)>,
    dmem: Vec<(u32, u32)>,
    dmem_control: u32,
    starts: u32,
}

impl Fake {
    fn get(&self, register: u32) -> u32 {
        self.registers
            .iter()
            .find(|item| item.0 == register)
            .map_or(0, |item| item.1)
    }
    fn set(&mut self, register: u32, value: u32) {
        if let Some(item) = self.registers.iter_mut().find(|item| item.0 == register) {
            item.1 = value;
        } else {
            self.registers.push((register, value));
        }
    }
    fn dmem_get(&self, address: u32) -> u32 {
        self.dmem
            .iter()
            .find(|item| item.0 == address)
            .map_or(0, |item| item.1)
    }
    fn dmem_set(&mut self, address: u32, value: u32) {
        if let Some(item) = self.dmem.iter_mut().find(|item| item.0 == address) {
            item.1 = value;
        } else {
            self.dmem.push((address, value));
        }
    }
}

impl FakeRegisterIo for Fake {
    type Error = ();

    fn read32(&mut self, register: u32) -> Result<u32, ()> {
        if register == PMU_BASE + 0x1c0 {
            return Ok(self.dmem_control);
        }
        if register == PMU_BASE + 0x1c4 {
            let address = self.dmem_control & 0x00ff_fffc;
            let value = self.dmem_get(address);
            if self.dmem_control & (1 << 25) != 0 {
                self.dmem_control = self.dmem_control.wrapping_add(4);
            }
            return Ok(value);
        }
        Ok(self.get(register))
    }

    fn write32(&mut self, register: u32, value: u32) -> Result<(), ()> {
        if register == PMU_BASE + 0x1c0 {
            self.dmem_control = value;
        } else if register == PMU_BASE + 0x1c4 {
            let address = self.dmem_control & 0x00ff_fffc;
            self.dmem_set(address, value);
            if self.dmem_control & (1 << 24) != 0 {
                self.dmem_control = self.dmem_control.wrapping_add(4);
            }
        } else {
            self.set(register, value);
            if register == PMU_BASE + 0x100 && value == 2 {
                self.starts += 1;
                if self.starts == 1 {
                    self.set(PMU_BASE + 0x040, 0x2000);
                }
            }
        }
        Ok(())
    }

    fn wait_one_ms(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

fn main() {
    let path = env::args()
        .nth(1)
        .expect("usage: fixture <complete GP100 PROM>");
    let rom = fs::read(path).expect("read PROM fixture");
    let mut backend = Backend::fake_only(Fake::default());
    run(&rom, PostState::Required, &mut backend).expect("offline fake sequence");
    let evidence = backend.evidence();
    assert!(evidence.sequence_complete);
    assert!(!evidence.physical_post_confirmed);
    assert_eq!(evidence.resets, 2);
    println!(
        "complete={} physical_post={} resets={} reads={} writes={}",
        evidence.sequence_complete,
        evidence.physical_post_confirmed,
        evidence.resets,
        evidence.reads,
        evidence.writes
    );
}
