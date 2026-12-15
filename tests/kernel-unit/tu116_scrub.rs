//! Run the TU116 production submit loop against a synchronous channel double.
//! The real encoder and the scrubber geometry are supplied by nv_rs_core.
#![allow(dead_code)]
use std::cell::RefCell;
use std::collections::BTreeMap;

#[path = "../../src/nvidia/kernel/ga10x_scrub.rs"]
mod ga10x_scrub;

#[derive(Default)]
struct Model {
    words: BTreeMap<u32, u32>,
    fb: BTreeMap<u64, u32>,
    pushes: Vec<(u64, u64)>,
    cpu: Vec<(u64, u64)>,
    builds: u32,
    bells: u32,
    fail_build: bool,
    stall: u32,
    refuse_free: bool,
    fail_tlb: bool,
    fake_completion: bool,
}
thread_local! { static STATE:RefCell<Model> = RefCell::default(); }
fn model<R>(f: impl FnOnce(&mut Model) -> R) -> R {
    STATE.with_borrow_mut(f)
}

mod ga10x_gsp {
    pub const EINVAL: i32 = -22;
    pub const EIO: i32 = -5;
    pub const ETIMEDOUT: i32 = -110;
    pub fn note(_: (), _: &[u8], _: u64, _: u64, _: u64, _: u64) {}
    pub use note as error;
    pub fn poll_sleep(_: u64, mut f: impl FnMut() -> bool) -> bool {
        f()
    }
}
mod uvm_node {
    pub fn native_bar1_enabled() -> bool {
        true
    }
}
mod ga10x_kchan {
    use super::*;
    use nv_rs_core::gpu::kchan::{Build, Spec};
    pub struct KernelCeChannel {
        pub build: Build,
        pub held: bool,
        pub userd_sysmem: bool,
        pub tlb_pending: bool,
        pub token: u32,
        pub ce: u32,
        pub chid: u32,
        pub userd: u64,
    }
    impl KernelCeChannel {
        pub fn pb_write(&self, off: u32, x: u32) -> Result<(), i32> {
            model(|s| s.words.insert(off, x));
            Ok(())
        }
        pub fn pb_read(&self, off: u32) -> u32 {
            model(|s| s.words[&off])
        }
        pub fn free_after_dma_stop(&mut self) {}
    }
    type Note = &'static [u8];
    pub struct KchanNotes {
        pub copy_engine: Note,
        pub chosen: Note,
        pub rpc: Note,
        pub mapped: Note,
        pub built: Note,
        pub userd: Note,
        pub client_free: Note,
        pub free_unconfirmed: Note,
        pub tlb_failed: Note,
        pub ids_kept: Note,
    }
    pub const fn pick_first_async_ce() {}
    pub struct KchanConfig {
        pub spec: Spec,
        pub request_userd_sysmem: bool,
        pub slot: fn(&mut ga10x::Ga10xGpu) -> &mut KernelCeChannel,
        pub pick_ce: fn(),
        pub notes: KchanNotes,
    }
    pub struct Fail {
        pub step: u32,
        pub status: u32,
        pub errno: i32,
    }
    pub fn errno_note(_: Option<i32>) -> u64 {
        0
    }
    pub fn build(g: &mut ga10x::Ga10xGpu, c: &KchanConfig) -> Result<(), Fail> {
        if model(|s| {
            s.builds += 1;
            s.fail_build
        }) {
            return Err(Fail {
                step: 1,
                status: 1,
                errno: 0,
            });
        }
        let ch = (c.slot)(g);
        ch.userd = 0x1000;
        ch.build = Build {
            client: true,
            channel: true,
        };
        Ok(())
    }
    pub fn release(g: &mut ga10x::Ga10xGpu, c: &KchanConfig) -> bool {
        let ch = (c.slot)(g);
        model(|s| {
            ch.build.client = s.refuse_free;
            ch.tlb_pending = s.fail_tlb;
        });
        false
    }
}
mod ga10x {
    use super::*;
    use nv_rs_core::gpu::kchan::SCRUB_SPEC;
    pub struct Ga10xGpu {
        pub pci: (),
        pub mem: Mem,
        pub scrub: ga10x_scrub::Scrubber,
    }
    pub struct Mem {
        pub client_base: u64,
        pub client_last: u64,
        pub regs: Regs,
    }
    pub struct Regs;
    pub struct Boot {
        pub chip_id: u32,
    }
    pub struct Classes {
        pub copy: u32,
    }
    impl Ga10xGpu {
        pub fn boot_id(&self) -> Boot {
            Boot { chip_id: 0x168 }
        }
        pub fn gmc(&self) -> bool {
            false
        }
        pub fn ce_classes(&self) -> Option<Classes> {
            Some(Classes { copy: 0xc5b5 })
        }
    }
    impl Mem {
        pub fn zero(&self, p: u64, n: u64) -> Result<(), i32> {
            model(|s| s.cpu.push((p, n)));
            Ok(())
        }
        pub fn wr32(&self, p: u64, x: u32) {
            model(|s| s.fb.insert(p, x));
        }
        pub fn rd32(&self, p: u64) -> u32 {
            model(|s| s.fb[&p])
        }
        pub fn fb_flush(&self) -> Result<(), i32> {
            Ok(())
        }
    }
    impl Regs {
        pub fn wr(&self, r: u32, _: u32) {
            assert_eq!(r, 0xbb0090);
            let geo = SCRUB_SPEC.geometry;
            model(|s| {
                let slot = s.bells % geo.gpfifo_entries;
                s.bells += 1;
                assert_eq!(s.fb[&0x108c], s.bells % geo.gpfifo_entries);
                let sem = geo.zero_word.unwrap();
                assert_eq!(s.words[&sem], 0);
                if s.stall == s.bells {
                    return;
                }
                let count = s.words[&(geo.gpfifo_offset + slot * 8 + 4)] >> 10;
                let seq = s.words[&((count - 3) * 4)];
                if s.bells > 1 {
                    for i in (6..count - 6).step_by(7) {
                        let p = (u64::from(s.words[&((i + 1) * 4)]) << 32)
                            | u64::from(s.words[&((i + 2) * 4)]);
                        let n = u64::from(s.words[&((i + 4) * 4)]) * 16;
                        s.pushes.push((p, n));
                        if !s.fake_completion {
                            for (_, v) in s.fb.range_mut(p..p + n) {
                                *v = 0;
                            }
                        }
                    }
                }
                s.words.insert(sem, seq);
            });
        }
    }
}
fn gpu() -> ga10x::Ga10xGpu {
    model(|s| *s = Model::default());
    // Same all-zero initial channel state as the kernel's Heap::zeroed.
    let mut g: ga10x::Ga10xGpu = unsafe { std::mem::zeroed() };
    g.mem.client_base = 0x100000;
    g.mem.client_last = 0x17fffffff;
    g
}
use ga10x_scrub::zero;
const BASE: u64 = 0x1000000;
const GIB: u64 = 1 << 30;
#[test]
fn exact_extent_reuse_and_ring_wrap() {
    let mut g = gpu();
    zero(&mut g, BASE, GIB + 65536).unwrap();
    model(|s| {
        assert_eq!(
            s.pushes,
            [
                (BASE, GIB / 2),
                (BASE + GIB / 2, GIB / 2),
                (BASE + GIB, 65536)
            ]
        )
    });
    for _ in 0..4100 {
        zero(&mut g, BASE, 65536).unwrap();
    }
    model(|s| {
        assert_eq!(s.builds, 1);
        assert!(s.cpu.is_empty());
        assert_eq!(s.bells, 4103)
    });
}
#[test]
fn no_submit_for_small_or_unaligned_allocations() {
    let mut g = gpu();
    zero(&mut g, BASE, 4096).unwrap();
    zero(&mut g, BASE + 4, 65536).unwrap();
    assert!(zero(&mut g, u64::MAX - 4095, 65536).is_err());
    model(|s| {
        assert_eq!(s.builds, 0);
        assert_eq!(s.cpu.len(), 2)
    });
}
#[test]
fn no_ce_retries_after_constructor_refusal() {
    let mut g = gpu();
    model(|s| s.fail_build = true);
    for _ in 0..2 {
        zero(&mut g, BASE, GIB).unwrap();
    }
    model(|s| {
        assert_eq!(s.builds, 1);
        assert_eq!(s.cpu, [(BASE, GIB); 2])
    });
}
#[test]
fn readback_detects_false_completion() {
    let mut g = gpu();
    model(|s| s.fake_completion = true);
    zero(&mut g, BASE, GIB).unwrap();
    model(|s| assert_eq!(s.cpu, [(BASE, GIB)]));
}
#[test]
fn retry_entire_extent_only_after_retirement() {
    for (free, tlb) in [(true, true), (false, true), (true, false)] {
        let mut g = gpu();
        model(|s| {
            s.stall = 3;
            s.refuse_free = !free;
            s.fail_tlb = !tlb;
        });
        assert_eq!(zero(&mut g, BASE, GIB + 65536).is_ok(), free && tlb);
        assert_eq!(g.scrub.blocked, !(free && tlb));
        assert_eq!(zero(&mut g, BASE, 4096).is_ok(), free && tlb);
        model(|s| {
            if free && tlb {
                assert_eq!(s.cpu, [(BASE, GIB + 65536), (BASE, 4096)])
            } else {
                assert!(s.cpu.is_empty())
            }
        });
    }
}
