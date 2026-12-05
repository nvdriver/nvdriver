extern crate std;

use super::super::gp100_cold_devinit::{Phase, Transport};
use super::*;
use std::{boxed::Box, vec};

struct Fake {
    prom: Box<[u8; PROM_BYTES]>,
    provenance: PromProvenance,
    id: Identity,
    owner: bool,
    dma: bool,
    samples: std::vec::Vec<PhysicalState>,
    writes: u32,
    fail: bool,
    consumes: u32,
    dmem: std::collections::BTreeMap<u32, u32>,
}
impl Fake {
    fn new(prom: Box<[u8; PROM_BYTES]>) -> Self {
        Self {
            prom,
            provenance: PromProvenance {
                pcir_chain_bytes: gp100_vbios_devinit::GP100_PCIR_CHAIN_BYTES as u32,
                authenticated_bytes: AUTHENTICATED_BYTES as u32,
                pcir_chain_sha256: EXPECTED_PCIR_CHAIN_SHA256,
                authenticated_sha256: EXPECTED_AUTHENTICATED_SHA256,
            },
            id: Identity {
                vendor: 0x10de,
                device: 0x15f8,
                subsystem_vendor: 0x10de,
                subsystem_device: 0x118f,
            },
            owner: true,
            dma: false,
            samples: vec![
                PhysicalState {
                    boot0: 0x130000a1,
                    post_status: 0,
                    cstatus: 0
                };
                2
            ],
            writes: 0,
            fail: false,
            consumes: 0,
            dmem: Default::default(),
        }
    }
}
impl Transport for Fake {
    type Error = u32;
    fn phase(&mut self, _: Phase) {}
    fn reset_pmu(&mut self) -> Result<(), u32> {
        self.writes += 1;
        if self.fail {
            Err(77)
        } else {
            Ok(())
        }
    }
    fn write_imem_word(&mut self, _: u32, _: u32, _: bool) -> Result<(), u32> {
        self.writes += 1;
        Ok(())
    }
    fn write_dmem_word(&mut self, a: u32, v: u32) -> Result<(), u32> {
        self.writes += 1;
        self.dmem.insert(a, v);
        Ok(())
    }
    fn read_dmem_word(&mut self, a: u32) -> Result<u32, u32> {
        Ok(*self.dmem.get(&a).unwrap_or(&match a {
            0x54 => 0x100,
            0x108 => 0x200,
            0x110 => 0x300,
            _ => 0,
        }))
    }
    fn write_devinit_status(&mut self, _: u32) -> Result<(), u32> {
        self.writes += 1;
        Ok(())
    }
    fn read_devinit_status(&mut self) -> Result<u32, u32> {
        Ok(0x2000)
    }
    fn execute(&mut self, _: u32) -> Result<(), u32> {
        self.writes += 1;
        Ok(())
    }
    fn wait_one_ms(&mut self) -> Result<(), u32> {
        Ok(())
    }
}
impl OwnedBar0Transport for Fake {
    fn identity(&mut self) -> Result<Identity, u32> {
        Ok(self.id)
    }
    fn owner_live(&mut self) -> bool {
        self.owner
    }
    fn dma_active(&mut self) -> bool {
        self.dma
    }
    fn read_prom(&mut self, d: &mut [u8; PROM_BYTES]) -> Result<(), u32> {
        d.copy_from_slice(self.prom.as_ref());
        Ok(())
    }
    fn prom_provenance(&mut self, saved: &[u8; PROM_BYTES]) -> Result<PromProvenance, u32> {
        if saved != self.prom.as_ref() {
            return Err(89);
        }
        Ok(self.provenance)
    }
    fn physical_state(&mut self) -> Result<PhysicalState, u32> {
        if self.samples.is_empty() {
            Err(88)
        } else {
            Ok(self.samples.remove(0))
        }
    }
    fn consume(&mut self) -> Result<(), u32> {
        self.consumes += 1;
        Ok(())
    }
}
fn empty_prom() -> Box<[u8; PROM_BYTES]> {
    vec![0; PROM_BYTES].into_boxed_slice().try_into().unwrap()
}

fn rom() -> Box<[u8; PROM_BYTES]> {
    std::fs::read(std::env::var("GP100_PROM").unwrap())
        .unwrap()
        .into_boxed_slice()
        .try_into()
        .ok()
        .unwrap()
}

#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn inspect_is_read_only() {
    let mut s = empty_prom();
    let mut a = Attempt::new(Fake::new(rom()));
    assert_eq!(
        a.inspect(&mut s).unwrap().provenance.authenticated_sha256,
        EXPECTED_AUTHENTICATED_SHA256
    );
    assert_eq!(a.transport().writes, 0);
    assert_eq!(a.state(), State::Inspected);
    assert!(a.into_clean_transport().is_ok())
}
#[test]
fn exact_opt_in_required() {
    let mut s = empty_prom();
    let mut a = Attempt::new(Fake::new(empty_prom()));
    assert_eq!(a.run_once("wrong", &mut s).unwrap_err().code(), 1002);
    assert_eq!(a.transport().writes, 0);
    assert!(a.into_clean_transport().is_ok())
}
#[test]
fn dma_refused_before_write() {
    let mut s = empty_prom();
    let mut f = Fake::new(empty_prom());
    f.dma = true;
    let mut a = Attempt::new(f);
    assert_eq!(a.run_once(OPT_IN_TOKEN, &mut s).unwrap_err().code(), 1004);
    assert_eq!(a.transport().writes, 0);
    assert_eq!(a.state(), State::Refused)
}
#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn first_write_error_quarantines() {
    let mut s = empty_prom();
    let mut f = Fake::new(rom());
    f.fail = true;
    let mut a = Attempt::new(f);
    assert_eq!(a.run_once(OPT_IN_TOKEN, &mut s).unwrap_err().code(), 1100);
    assert_eq!(a.state(), State::Quarantined);
    assert!(a.into_clean_transport().is_err())
}
#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn complete_holds_and_matches_measured_stock_cstatus() {
    let mut s = empty_prom();
    let mut f = Fake::new(rom());
    f.samples.extend_from_slice(
        &[PhysicalState {
            boot0: 0x130000a1,
            post_status: 2,
            cstatus: 0x209,
        }; 2],
    );
    let mut a = Attempt::new(f);
    let c = a.run_once(OPT_IN_TOKEN, &mut s).unwrap();
    assert_eq!(c.physical.cstatus, 0x209);
    assert!(c.post_confirmed);
    assert_eq!(c.expected_cstatus, 0x209);
    assert!(c.cstatus_matches_stock_checkpoint);
    assert!(!c.memory_ready);
    assert_eq!(a.state(), State::CompleteHeld);
    assert!(a.into_clean_transport().is_err())
}

#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn different_raw_cstatus_is_retained_but_not_memory_ready() {
    let mut s = empty_prom();
    let mut f = Fake::new(rom());
    f.samples.extend_from_slice(
        &[PhysicalState {
            boot0: 0x130000a1,
            post_status: 2,
            cstatus: 0x208,
        }; 2],
    );
    let mut a = Attempt::new(f);
    let c = a.run_once(OPT_IN_TOKEN, &mut s).unwrap();
    assert!(c.post_confirmed);
    assert!(!c.cstatus_matches_stock_checkpoint);
    assert!(!c.memory_ready);
    assert_eq!(a.state(), State::CompleteHeld);
    assert!(a.into_clean_transport().is_err());
}

#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn inspected_can_repeat_full_preflight_then_consume_once() {
    let mut s = empty_prom();
    let mut f = Fake::new(rom());
    f.samples.extend_from_slice(
        &[PhysicalState {
            boot0: 0x130000a1,
            post_status: 0,
            cstatus: 0,
        }; 2],
    );
    f.samples.extend_from_slice(
        &[PhysicalState {
            boot0: 0x130000a1,
            post_status: 2,
            cstatus: 0x209,
        }; 2],
    );
    let mut a = Attempt::new(f);
    a.inspect(&mut s).unwrap();
    assert_eq!(a.transport().consumes, 0);
    let c = a.run_once(OPT_IN_TOKEN, &mut s).unwrap();
    assert!(!c.memory_ready);
    assert_eq!(a.state(), State::CompleteHeld);
    assert_eq!(a.run_once(OPT_IN_TOKEN, &mut s).unwrap_err().code(), 1001);
    assert_eq!(a.transport().consumes, 1);
}
#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn absent_physical_post_quarantines() {
    let mut s = empty_prom();
    let mut f = Fake::new(rom());
    f.samples.extend_from_slice(
        &[PhysicalState {
            boot0: 0x130000a1,
            post_status: 0,
            cstatus: 0,
        }; 2],
    );
    let mut a = Attempt::new(f);
    assert_eq!(a.run_once(OPT_IN_TOKEN, &mut s).unwrap_err().code(), 1201);
    assert_eq!(a.state(), State::Quarantined)
}
#[test]
fn wrong_prom_refused_without_write() {
    let mut s = empty_prom();
    let mut f = Fake::new(empty_prom());
    f.prom[0] ^= 1;
    f.provenance.authenticated_sha256 = [0; 32];
    let mut a = Attempt::new(f);
    assert_eq!(a.run_once(OPT_IN_TOKEN, &mut s).unwrap_err().code(), 1007);
    assert_eq!(a.transport().writes, 0)
}

#[test]
#[ignore = "requires a captured ROM in GP100_PROM; run with --ignored"]
fn unauthenticated_raw_tail_is_not_a_parser_or_launch_input() {
    let mut s = empty_prom();
    let mut f = Fake::new(rom());
    f.prom[AUTHENTICATED_BYTES + 0x123] ^= 0x5a;
    let mut a = Attempt::new(f);
    let inspected = a.inspect(&mut s).unwrap();
    assert_eq!(
        inspected.provenance.authenticated_sha256,
        EXPECTED_AUTHENTICATED_SHA256
    );
    assert_eq!(a.transport().writes, 0);
}

#[test]
#[ignore = "requires two captured ROMs; provide GP100_PROM and GP100_PROM_ALT and run with --ignored"]
fn both_captured_roms_have_one_identical_authenticated_devinit_plan() {
    let other = std::env::var_os("GP100_PROM_ALT")
        .expect("GP100_PROM_ALT must identify the second capture");
    let first = rom();
    let second: Box<[u8; PROM_BYTES]> = std::fs::read(other)
        .unwrap()
        .into_boxed_slice()
        .try_into()
        .ok()
        .unwrap();
    assert_ne!(&first[..], &second[..]);
    assert_eq!(
        &first[..AUTHENTICATED_BYTES],
        &second[..AUTHENTICATED_BYTES]
    );
    let mut a = gp100_vbios_devinit::empty_plan(&first[..AUTHENTICATED_BYTES]);
    let mut b = gp100_vbios_devinit::empty_plan(&second[..AUTHENTICATED_BYTES]);
    gp100_vbios_devinit::parse_authenticated_into(&first[..AUTHENTICATED_BYTES], &mut a).unwrap();
    gp100_vbios_devinit::parse_authenticated_into(&second[..AUTHENTICATED_BYTES], &mut b).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.declared_end, gp100_vbios_devinit::GP100_PCIR_CHAIN_BYTES);
    assert_eq!(a.source_end(), AUTHENTICATED_BYTES);
}
