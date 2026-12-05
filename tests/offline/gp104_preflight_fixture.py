#!/usr/bin/env python3
"""Run the GP104 WPR and reservation-state fixture with the workspace toolchain."""
import os
from pathlib import Path
import subprocess
import tempfile

root = Path(__file__).resolve().parents[2]
os.chdir(root)
source = (root / "src/nvidia/kernel/gp104_preflight.rs").read_text()


def section(start, end):
    return source[source.index(start):source.index(end)]


# Use the production phase and WPR code; only the adapter register transport
# is mocked. The Linux module build checks the concrete owner and lock glue.

fixture = """
use std::sync::atomic::{AtomicU64, Ordering};
use nv_rs_core::gpu::gp104_top_reservation::{Plan, TARGET_PCI_ID};
""" + section("const BUSY:", "const NOTE_START_MIB:").replace("pub(super) ", "") + section(
    "struct Claim", "/// A successful preflight"
) + section("#[derive(Debug, Eq", "pub(super) fn private_wpr") + section("fn checked_word", "impl WprIo for LockedGpuRegisters") + source[source.index("fn read_wpr_word") :] + """
#[derive(Default)]
struct Io {
    index:u32, selects:Vec<u32>, mismatch:Option<usize>, fail:Option<usize>,
    unstable:bool, invalid:bool,
}
impl WprIo for Io {
    fn select(&mut self, index:u32)->Result<(),i32>{
        self.selects.push(index);
        let n=self.selects.len();
        if self.mismatch!=Some(n){self.index=index;}
        if self.fail==Some(n){Err(-19)}else{Ok(())}
    }
    fn read_word(&mut self)->Result<u32,i32>{
        if self.invalid {return Ok(u32::MAX);}
        Ok(self.index | if self.unstable && self.selects.len()==5 {0x10}else{0})
    }
}
#[test]
fn reads_both_regions_twice_and_restores_the_original_selector(){
    let mut io=Io{index:1,..Default::default()};
    assert_eq!(read_stable_wpr(&mut io),Ok([2,3,4,5]));
    assert_eq!(io.selects,[2,3,4,5,2,3,4,5,1]);
    assert_eq!(io.index,1);
}
#[test]
fn unstable_second_read_or_unaccepted_selector_cannot_admit(){
    let mut io=Io{index:1,unstable:true,..Default::default()};
    assert_eq!(read_stable_wpr(&mut io),Err(WprFailure{errno:-5,restore:None}));
    assert_eq!(io.index,1);
    let mut io=Io{index:1,mismatch:Some(1),..Default::default()};
    assert_eq!(read_stable_wpr(&mut io),Err(WprFailure{errno:-5,restore:None}));
    assert_eq!(io.selects,[2,1]);
}
#[test]
fn selector_write_can_fail_after_mutation_and_first_error_is_preserved(){
    let mut io=Io{index:1,fail:Some(1),mismatch:Some(2),..Default::default()};
    assert_eq!(read_stable_wpr(&mut io),Err(WprFailure{errno:-19,restore:Some(-5)}));
    assert_eq!(io.selects,[2,1]);
}
#[test]
fn unavailable_initial_selector_does_not_issue_writes(){
    let mut io=Io{invalid:true,..Default::default()};
    assert_eq!(read_stable_wpr(&mut io),Err(WprFailure{errno:-5,restore:None}));
    assert!(io.selects.is_empty());
}
#[test]
fn pending_errors_unpublish_but_registered_or_quarantined_state_stays(){
    let state=AtomicU64::new(0);
    {
        let _claim=Claim::start(&state).unwrap();
        assert_eq!(Claim::start(&state).err(),Some(-16));
    }
    assert_eq!(state.load(Ordering::Acquire),0);
    {
        let claim=Claim::start(&state).unwrap();
        claim.quarantine();
    }
    assert_eq!(Claim::start(&state).err(),Some(-5));
    let state=AtomicU64::new(0);
    {
        let claim=Claim::start(&state).unwrap();
        let plan=Plan::from_snapshot(TARGET_PCI_ID,0x134000a1,0x109,0,16,[2,3,4,5]).unwrap();
        claim.register(plan);
    }
    assert_eq!(state.load(Ordering::Acquire),(8144u64 << 32) | 8128);
    assert_eq!(Claim::start(&state).err(),Some(-16));
}
#[test]
fn pending_and_quarantined_owners_have_no_live_pma_reservation(){
    let state=AtomicU64::new(0);
    assert_eq!(registered_range(state.load(Ordering::Acquire)),None);
    let claim=Claim::start(&state).unwrap();
    assert_eq!(registered_range(state.load(Ordering::Acquire)),None);
    let plan=Plan::from_snapshot(TARGET_PCI_ID,0x134000a1,0x109,0,16,[2,3,4,5]).unwrap();
    claim.register(plan);
    assert_eq!(registered_range(state.load(Ordering::Acquire)),Some(plan.scratch()));
    claim.quarantine();
    assert_eq!(registered_range(state.load(Ordering::Acquire)),None);
}
#[test]
fn uvm_pin_accepts_caller_supplied_address_above_pma_issuance_limit(){
    use nv_rs_core::uvm::interface_dispatch::{UvmGpuDescriptor,UvmInterfaceRegistry};
    use nv_rs_abi::NvStatus;
    let plan=Plan::from_snapshot(TARGET_PCI_ID,0x134000a1,0x109,0,16,[2,3,4,5]).unwrap();
    let start=plan.scratch().start;
    let uuid=[0x87;16];
    let mut reg=UvmInterfaceRegistry::new(false,false);
    reg.add_probed_gpu(UvmGpuDescriptor::tesla_v100(uuid,TARGET_PCI_ID,start)).unwrap();
    let (session,_)=reg.session_create().unwrap();
    let dev=reg.device_create(session,&uuid).unwrap();
    assert_eq!(reg.get_fb_info(dev).unwrap().max_allocatable_address,start-1);
    reg.set_gpu_pma_base(&uuid,start);
    assert_ne!(reg.pma_alloc_pages(dev,4096,&mut [0]),NvStatus::OK);
    assert_eq!(reg.pma_pin_pages(dev,&[start],4096),NvStatus::OK);
}
"""

with tempfile.TemporaryDirectory() as work:
    out = Path(work)
    rustc = os.environ.get("RUSTC", "rustc")
    abi = out / "libnv_rs_abi.rlib"
    core = out / "libnv_rs_core.rlib"
    binary = out / "fixture"
    src = out / "fixture.rs"
    src.write_text(fixture)
    flags = [rustc, "--edition=2024"]
    subprocess.run(flags + [
        "--crate-name", "nv_rs_abi", "--crate-type=rlib",
        "src/common/abi/src/lib.rs", "-o", abi,
    ], check=True)
    subprocess.run(flags + [
        "--crate-name", "nv_rs_core", "--crate-type=rlib", "src/nvidia/src/lib.rs",
        "--extern", f"nv_rs_abi={abi}", "-o", core,
    ], check=True)
    subprocess.run(flags + [
        "--test", src, "--extern", f"nv_rs_core={core}", "--extern", f"nv_rs_abi={abi}",
        "-L", f"dependency={out}", "-o", binary,
    ], check=True)
    subprocess.run([binary], check=True)
