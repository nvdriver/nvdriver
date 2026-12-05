//! Run from the repository root with the workspace toolchain.
//!
//! ```sh
//! out=target/p104-pramin-offline
//! mkdir -p "$out"
//! rustc --edition 2024 --crate-name nv_rs_abi --crate-type rlib src/common/abi/src/lib.rs -o "$out/libnv_rs_abi.rlib"
//! rustc --edition 2024 --crate-name nv_rs_core --crate-type rlib src/nvidia/src/lib.rs --extern nv_rs_abi="$out/libnv_rs_abi.rlib" -o "$out/libnv_rs_core.rlib"
//! rustc --edition 2024 --test tests/offline/gp104_pramin_fixture.rs --extern nv_rs_core="$out/libnv_rs_core.rlib" -L "dependency=$out" -o "$out/fixture"
//! "$out/fixture"
//! ```
//!
//! The kernel build checks the production GpuLease/LockedGpuRegisters adapter;
//! this fixture compiles the same backend against a fault-injected BAR model.

#![allow(dead_code)]

#[path = "../../src/nvidia/kernel/gp104_scratch_io.rs"]
mod gp104_scratch_io;

use gp104_scratch_io::{Gp104ScratchIo, SelectorFault};
use nv_rs_core::gpu::gp104_scratch::{Error, Phase, Scratch, ScratchIo};

const BASE: u64 = 0xfffc;
const END: u64 = 0x10008;
const SAVED: u32 = 0xa000_0002;

mod gpu {
    use std::{collections::BTreeMap, rc::Rc};

    use super::SAVED;

    #[derive(Clone)]
    pub(crate) struct GpuLease(Rc<()>);

    impl GpuLease {
        pub(crate) fn new() -> Self {
            Self(Rc::new(()))
        }
    }

    pub(crate) struct PciIdentity {
        pub(crate) is_virtfn: bool,
    }

    pub(crate) struct BootRegisters {
        pub(crate) boot0: u32,
        pub(crate) boot42: u32,
    }

    pub(crate) struct LockedGpuRegisters {
        owner: GpuLease,
        pub(crate) boot0: u32,
        pub(crate) is_vf: bool,
        pub(crate) selector: u32,
        pub(crate) words: BTreeMap<u64, u32>,
        pub(crate) writes: Vec<(u32, u32)>,
        pub(crate) reads: usize,
        pub(crate) fail_write_number: Option<usize>,
        pub(crate) ignore_write_number: Option<usize>,
        pub(crate) fail_vram_reads: bool,
        pub(crate) detach_checks: usize,
    }

    impl LockedGpuRegisters {
        pub(crate) fn new(owner: &GpuLease) -> Self {
            Self {
                owner: owner.clone(),
                boot0: 0x1340_00a1,
                is_vf: false,
                selector: SAVED,
                words: BTreeMap::new(),
                writes: Vec::new(),
                reads: 0,
                fail_write_number: None,
                ignore_write_number: None,
                fail_vram_reads: false,
                detach_checks: 0,
            }
        }

        pub(crate) fn matches_gpu(&self, gpu: &GpuLease) -> bool {
            Rc::ptr_eq(&self.owner.0, &gpu.0)
        }

        pub(crate) fn probe_inputs(&self) -> Result<(PciIdentity, BootRegisters), i32> {
            Ok((
                PciIdentity {
                    is_virtfn: self.is_vf,
                },
                BootRegisters {
                    boot0: self.boot0,
                    boot42: 0,
                },
            ))
        }

        pub(crate) fn read(&mut self, offset: u32) -> Result<u32, i32> {
            self.reads += 1;
            if offset == 0x1700 {
                return Ok(self.selector);
            }
            if self.fail_vram_reads {
                return Err(-19);
            }
            Ok(*self.words.get(&self.address(offset)).unwrap_or(&0))
        }

        pub(crate) fn write(&mut self, offset: u32, word: u32) -> Result<(), i32> {
            self.writes.push((offset, word));
            let number = self.writes.len();
            if self.ignore_write_number != Some(number) {
                if offset == 0x1700 {
                    self.selector = word;
                } else {
                    self.words.insert(self.address(offset), word);
                }
            }
            if self.fail_write_number == Some(number) {
                return Err(-19);
            }
            Ok(())
        }

        fn address(&self, offset: u32) -> u64 {
            assert!((0x70_0000..=0x70_fffc).contains(&offset));
            (u64::from(self.selector & 0x00ff_ffff) << 16) + u64::from(offset - 0x70_0000)
        }
    }
}

use gpu::{GpuLease, LockedGpuRegisters};

fn attach<'a>(owner: &GpuLease, lock: &'a mut LockedGpuRegisters) -> Gp104ScratchIo<'a> {
    unsafe { Gp104ScratchIo::attach(owner, lock, BASE..END, END, None) }.unwrap()
}

#[test]
fn rejects_stale_owner_vf_and_other_chips_without_register_access() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    assert!(matches!(
        unsafe { Gp104ScratchIo::attach(&GpuLease::new(), &mut lock, BASE..END, END, None) },
        Err(-19)
    ));
    lock.is_vf = true;
    assert!(matches!(
        unsafe { Gp104ScratchIo::attach(&owner, &mut lock, BASE..END, END, None) },
        Err(-95)
    ));
    lock.is_vf = false;
    lock.boot0 = 0;
    assert!(matches!(
        unsafe { Gp104ScratchIo::attach(&owner, &mut lock, BASE..END, END, None) },
        Err(-95)
    ));
    assert_eq!(lock.reads, 0);
    assert!(lock.writes.is_empty());
}

#[test]
fn rejects_unaligned_outside_and_wrapping_ranges_before_mmio() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    for range in [BASE + 1..END, END..END + 4, (1 << 40)..(1 << 40) + 4] {
        assert!(matches!(
            unsafe { Gp104ScratchIo::attach(&owner, &mut lock, range, END, None) },
            Err(-22)
        ));
    }
    let mut io = attach(&owner, &mut lock);
    for (address, words) in [
        (BASE - 4, 1),
        (BASE + 1, 1),
        (END - 4, 2),
        (BASE, 0),
        (u64::MAX - 3, 2),
    ] {
        assert_eq!(io.write_words(address, &[1, 2][..words]), Err(-22));
    }
    assert_eq!(io.read_word(END), Err(-22));
    assert_eq!(lock.reads, 0);
    assert!(lock.writes.is_empty());
}

#[test]
fn crossing_a_window_boundary_preserves_selector_and_raw_payload() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    let mut io = attach(&owner, &mut lock);
    assert!(io.matches_owner(&owner.clone()));
    assert!(!io.matches_owner(&GpuLease::new()));
    io.write_words(BASE, &[10, u32::MAX, 0xbadf_1301]).unwrap();
    assert_eq!(io.read_word(BASE + 4), Ok(u32::MAX));
    assert_eq!(io.read_word(BASE + 8), Ok(0xbadf_1301));
    assert_eq!(
        &lock.writes[..6],
        &[
            (0x1700, 0xa000_0000),
            (0x70_fffc, 10),
            (0x1700, 0xa000_0001),
            (0x70_0000, u32::MAX),
            (0x70_0004, 0xbadf_1301),
            (0x1700, SAVED),
        ]
    );
    assert_eq!(lock.selector, SAVED);
}

#[test]
fn rejects_non_vram_and_invalid_initial_selector_without_writes() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    for (selector, errno) in [(0xa100_0002, -95), (u32::MAX, -5), (0xbad0_0000, -5)] {
        lock.selector = selector;
        assert_eq!(attach(&owner, &mut lock).read_word(BASE), Err(errno));
    }
    assert!(lock.writes.is_empty());
}

#[test]
fn selector_readback_mismatch_prevents_vram_access_and_restores_selector() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    lock.ignore_write_number = Some(1);
    let mut io = attach(&owner, &mut lock);
    assert_eq!(io.write_words(BASE, &[1]), Err(-5));
    assert_eq!(io.selector_fault(), None);
    assert_eq!(lock.writes, [(0x1700, 0xa000_0000), (0x1700, SAVED)]);
    assert!(lock.words.is_empty());
}

#[test]
fn selector_write_can_fail_after_it_changes_and_is_still_restored() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    lock.fail_write_number = Some(1);
    assert_eq!(attach(&owner, &mut lock).write_words(BASE, &[1]), Err(-19));
    assert_eq!(lock.selector, SAVED);
    assert!(lock.words.is_empty());
}

#[test]
fn restore_mismatch_poisons_session_until_verified_selector_recovery() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    lock.ignore_write_number = Some(3);
    let mut io = attach(&owner, &mut lock);
    assert_eq!(io.write_words(BASE, &[9]), Err(-5));
    assert_eq!(
        io.selector_fault(),
        Some(SelectorFault {
            saved: SAVED,
            errno: -5
        })
    );
    assert_eq!(io.read_word(BASE), Err(-5));
    assert_eq!(io.verify_detached(), Err(-5));
    io.recover_selector().unwrap();
    assert_eq!(io.selector_fault(), None);
    assert_eq!(io.read_word(BASE), Ok(9));
    assert_eq!(lock.selector, SAVED);
    assert_eq!(
        lock.writes
            .iter()
            .filter(|(offset, _)| *offset != 0x1700)
            .count(),
        1
    );
}

#[test]
fn payload_error_keeps_first_errno_and_exposes_restore_failure() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    lock.fail_vram_reads = true;
    lock.ignore_write_number = Some(2);
    let mut io = attach(&owner, &mut lock);
    assert_eq!(io.read_word(BASE), Err(-19));
    assert_eq!(
        io.selector_fault(),
        Some(SelectorFault {
            saved: SAVED,
            errno: -5
        })
    );
}

#[test]
fn partial_write_reaches_scratch_and_missing_detach_remains_fail_closed() {
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    // Capture reads three words (six selector stores). The second
    // word of stage reports failure after its payload reaches the window.
    lock.fail_write_number = Some(10);
    let mut io = attach(&owner, &mut lock);
    let snapshot: Box<[u32]> = Box::new([0; 3]);
    let mut scratch = Scratch::capture(BASE, owner.clone(), &mut io, snapshot).unwrap();
    assert_eq!(scratch.stage(&mut io, &[4, 5, 6]), Err(Error::Io(-19)));
    assert_eq!(scratch.phase(), Phase::NeedsRestore);
    assert_eq!(scratch.restore(&mut io), Err(Error::NotDetached(-95)));
    assert_eq!(scratch.phase(), Phase::Quarantined);
    assert_eq!(lock.words.get(&BASE), Some(&4));
    assert_eq!(lock.words.get(&(BASE + 4)), Some(&5));
    assert_eq!(lock.words.get(&(BASE + 8)), None);
    assert_eq!(lock.selector, SAVED);
}

#[test]
fn a_supplied_checker_uses_the_borrowed_guard_and_preserves_its_error() {
    fn reject(lock: &mut LockedGpuRegisters) -> Result<(), i32> {
        lock.detach_checks += 1;
        Err(-16)
    }
    let owner = GpuLease::new();
    let mut lock = LockedGpuRegisters::new(&owner);
    let mut io =
        unsafe { Gp104ScratchIo::attach(&owner, &mut lock, BASE..END, END, Some(reject)) }.unwrap();
    assert_eq!(io.verify_detached(), Err(-16));
    assert_eq!(lock.detach_checks, 1);
    assert!(lock.writes.is_empty());
}
