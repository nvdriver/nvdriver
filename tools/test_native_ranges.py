"""CPU checks for native multi-extent preparation, publication and DMA address limits."""
from pathlib import Path
import tempfile
import subprocess
from test_tu116_revoke import ROOT, function

kernel = ROOT / "src/nvidia/kernel"
core = ROOT / "src/nvidia/src"
uvm = (kernel / "uvm_node.rs").read_text()
multi = (core / "gpu/multi_gpu.rs").read_text()
c_file = (ROOT / "kernel-open/nvidia/uvm_node.c").read_text()

def section(s, start, end):
    a = s.index(start)
    return s[a:s.index(end,a)]

def body(signature):
    return function("uvm_node.rs", "fn " + signature + "(")

# Real preparation, lease storage, scatter splitting and PTE emission.
# Stub the device calls and memory table. Check every emitted PTE.
rust = r"""
#![allow(dead_code)]
use std::{ffi::c_void,ptr,cell::RefCell};
#[path = "KVEC"] mod kernel_vec;
use kernel_vec::KernelVec;
unsafe extern "C" { fn calloc(count:usize,bytes:usize)->*mut c_void; fn free(p:*mut c_void); }
#[no_mangle] unsafe extern "C" fn nv_rs_uvm_kvzalloc(size:usize)->*mut c_void {
    if cfg(|x| { x.alloc+=1; x.alloc==x.fail_alloc }) {return ptr::null_mut()}
    let p=calloc(1,size);
    if !p.is_null(){cfg(|x| x.blocks+=1);}
    p
}
#[no_mangle] unsafe extern "C" fn nv_rs_uvm_kvfree(p:*mut c_void) {
    if !p.is_null(){cfg(|x| x.blocks-=1);free(p);}
}
mod va_space {#[derive(Copy,Clone)]pub enum Protection {ReadOnly,ReadWrite,ReadWriteAtomic}}
#[path = "MMUPATH/mmu_v2.rs"] mod mmu_v2;
#[path = "MMUPATH/mmu_v3.rs"] mod mmu_v3;
use mmu_v2::{PAGE_4K,PAGE_2M};
use va_space::Protection;
extern crate self as nv_rs_abi;
pub type NvStatus=u32;
mod status{
 pub const INVALID_ACCESS_TYPE:u32=5;pub const BUSY_RETRY:u32=6;
 pub const OK:u32=0;pub const NOT_SUPPORTED:u32=1;pub const NO_MEMORY:u32=2;
 pub const INVALID_STATE:u32=3;pub const INVALID_ADDRESS:u32=4;pub const INVALID_ARGUMENT:u32=7;
}

struct RmUserObject{client:u32,object:u32}
const M:u64=1<<20;
const VA:u64=0x5_0000_0000;
const BAR:u64=0x10_0000_0000;
const DMA:u64=0x20_0000_0000;
const OFFSET:u64=3*PAGE_4K;
#[derive(Default)]
struct State{
    kind:u64,
    fail_publish:bool,fail_revoke:bool,fail_clear:bool,drains:usize,
    extents:Vec<(u64,u64,u64)>,aperture:u64,pins:usize,maps:usize,calls:usize,attempts:usize,
    alloc:usize,blocks:usize,fail_alloc:usize,fail_pin:usize,bad_phys:usize,fail_map:usize,stage:u32,map_errno:i32,incumbent:usize,
}
thread_local!{static STATE: RefCell<State> = RefCell::new(State::default());}
fn cfg<T>(f:impl FnOnce(&mut State)->T)->T { STATE.with(|x| f(&mut x.borrow_mut())) }
mod gsp_route{
 pub fn mmu_v3(_:u32)->bool{false}
 pub fn peer_session(_:u32)->u64{1}
 pub fn tu116_peer_revoke(_:u32)->bool{super::cfg(|x|!x.fail_revoke)}
 pub fn ga10x_peer_bar1_resource(g:u32,o:u32,p:u64,n:u64)->Option<u64>{
    assert_eq!((g,o),(0x2900,0x2800));
    super::peer_identity_resource(super::BAR,super::cfg(|x| x.aperture),p,n)
 }
}
mod rmapi_node{
 pub fn tu116_pair(_:u32,_:u32)->bool{false}
 pub unsafe fn ensure_p2p_peer_id(_:u32,_:u32)->Option<u8>{Some(4)}
 pub unsafe fn nvlink_link_count(a:u32,_:u32)->u32{u32::from(a==0x2900)}
 use super::*;
 pub struct DmabufPin{pub gpu:u32}
 pub unsafe fn flush_one_gpu_tlb(_:u32,_:u64)->bool{super::cfg(|x|!x.fail_publish)}
 pub fn native_pair(g:u32,o:u32)->bool{g==0x2900 && o==0x2800}
 pub unsafe fn visit_video_range(c:u32,h:u32,off:u64,_:u64,mut visit:impl FnMut(u64,u64,u64)->Result<(),NvStatus>)->Result<(),NvStatus>{
    assert_eq!((c,h,off),(1,2,OFFSET));
    for (delta,phys,n) in cfg(|x| x.extents.clone()){visit(delta,phys,n)?;}
    Ok(())
 }
 pub unsafe fn pin_peer_extent<const PROBE:bool>(c:u32,h:u32,g:u32,off:u64,n:u64,lab:bool)->Option<(DmabufPin,u64)>{
    assert!(!PROBE && lab);assert_eq!((c,h,g),(1,2,0x2800));
    let delta=off-OFFSET;
    cfg(|x|{
        x.attempts+=1;
        if x.attempts==x.fail_pin{return None}
        let &(d,p,_)=x.extents.iter().find(|&&(d,_,len)| d<=delta && delta+n<=d+len).unwrap();
        x.pins+=1;
        Some((DmabufPin{gpu:g},p+delta-d+if x.attempts==x.bad_phys {PAGE_4K} else {0}))
    })
 }
 pub unsafe fn release_peer_pin(_:DmabufPin){cfg(|x|x.pins-=1)}
}
unsafe fn nv_rs_probe_stage(_:u32,stage:u32,_:u64){cfg(|x|x.stage=stage)}
unsafe fn nv_rs_uvm_peer_map(_: *mut c_void, _:u32,resource:u64,n:u64,dma:*mut u64,owner:*mut *mut c_void,incumbent:*mut c_void,space:u64)->i32{
    assert_eq!(space, 17);
    cfg(|x|{
        assert_eq!(incumbent as usize,x.incumbent);
        x.calls+=1;
        if x.calls==x.fail_map{return x.map_errno.min(-1)}
        assert!(n>0 && n<=64*M && resource>=BAR);
        x.maps+=1;
        // IOVAs deliberately discontiguous at every physical chunk.
        *dma=DMA+(resource-BAR)+x.calls as u64*128*M;
        *owner=x.calls as *mut c_void;
        0
    })
}
unsafe fn nv_rs_uvm_schedule_deferred_drain(){cfg(|x|x.drains+=1)}
unsafe fn nv_rs_peer_retire_begin(_:*mut c_void)->bool{true}
unsafe fn nv_rs_peer_retire_end(){}
unsafe fn nv_rs_peer_valid(owner:*mut c_void)->bool{!owner.is_null()}
unsafe fn nv_rs_uvm_peer_unmap(_: *mut c_void, _: *mut c_void,_:u64,_:u64){cfg(|x|x.maps-=1)}
struct SysmemPageTree{
 rm_space_id:u64,gpu_id:u32,v1:bool,v3:bool,root_phys:u64,tlb_rollback_pending:bool,dev:*mut c_void,peer_mappings:KernelVec<Option<PeerMapping>>,
 ptes:Vec<(u64,u64,u64)>,failure:u64
}
""" + section(multi, "pub fn peer_identity_resource(", "pub const MAX_GPUS") + section(
    multi, "#[derive(Clone, Copy)]\npub struct PeerDmaWindow", "/// Mark pages retired") + section(
    uvm, "#[derive(Clone, Copy, PartialEq, Eq)]\nenum PeerLeaseState", "/// The pages of the 2 MiB window") + """
impl SysmemPageTree{
""" + "\n".join(body(name) for name in [
    "prepare_peer_dma", "take_prepared_peer_dma", "finish_peer_map", "publish_peer_leases", "finish_installing_peer_leases", "release_prepared"
]) + r"""
 fn encode_pte_sys_non_coherent_4k_kind(&self,dma:u64,p:Protection,cached:bool,kind:u64)->Option<u64>{Some(mmu_v2::make_pte_sys_non_coherent_4k_kind(dma,p,cached,kind))}
 fn map_pde0_2m_run(&mut self,va:u64,n:u64,mut pte:impl FnMut(u64)->u64)->Result<u64,u64>{
    for w in 0..n {
        let at=va+w*PAGE_2M;
        if self.failure==at{return Err(w)}
        self.ptes.push((at,pte(w),PAGE_2M));
    }
    Ok(n)
 }
 fn write_pte_4k(&mut self,va:u64,pte:u64)->bool{
    if self.failure==va{return false}
    self.ptes.push((va,pte,PAGE_4K)); true
 }
 fn unmap_range(&mut self,base:u64,len:u64)->bool{
    if cfg(|x|x.fail_clear){return false}
    let before:u64=self.ptes.iter().map(|p|p.2).sum();
    self.ptes.retain(|p|p.0<base || p.0>=base+len);
    assert_eq!(before-self.ptes.iter().map(|p|p.2).sum::<u64>(),len);
    true
 }
}
""" + "\n".join(body(name) for name in [
    "preflight_video_range", "peer_requires_bar1", "peer_has_nvlink", "native_chunks", "prepare_native_range", "install_native_run", "map_peer_bar1"
]) + r"""
fn run(x:State,len:u64,fail:u64)->(Result<(),u32>,usize,u32) {
 let kind=x.kind;
 cfg(|c|*c=x);
 let mut t=SysmemPageTree{rm_space_id:17,gpu_id:0x2900,v1:false,v3:false,root_phys:1,tlb_rollback_pending:false,dev:ptr::null_mut(),peer_mappings:KernelVec::new(),ptes:vec![],failure:fail};
 let mut result=prepare_native_range(&mut t,&RmUserObject{client:1,object:2},0x2800,VA,OFFSET,len);
 let count=cfg(|x| x.calls);
 let mut used=false;
 let mut mapped=0u64;
 let mut installing=Vec::new();
 if result.is_ok(){
    assert_eq!(cfg(|x|(x.maps,x.pins)),(count,count));
    for (delta,p,n) in cfg(|x|x.extents.clone()){
        result=install_native_run(&mut t,VA+delta,BAR+p,n,Protection::ReadWriteAtomic,kind,&mut used,&mut mapped);
        if result.is_err(){break}
    }
    assert!(used);
    if result.is_ok(){
        assert_eq!(mapped,len);
        let mut next=VA;
        for &(va,pte,n) in &t.ptes {
            let lease=t.peer_mappings.iter().flatten().find(|l|va>=l.va && va+n<=l.va+l.window.bytes).unwrap();
            assert_eq!(va,next);next+=n;
            assert_eq!(pte & 0xff,0x8f);
            assert_eq!(pte>>56,kind);
            assert_eq!(((pte>>8)&0x0000_3fff_ffff_ffff)<<12,lease.window.dma+(va-lease.va));
            let (delta,phys,_)=cfg(|x|*x.extents.iter().find(|&&(d,_,b)|va-VA>=d && va-VA+n<=d+b).unwrap());
            assert_eq!(lease.window.bar_phys+(va-lease.va),BAR+phys+((va-VA)-delta));
        }
        assert_eq!(next,VA+len);
    }else{
        assert_eq!(VA+mapped,fail);
    }
    let prefix=t.ptes.clone();
    installing.extend(t.peer_mappings.iter().flatten()
        .filter(|m|m.state==PeerLeaseState::Installing).map(|m|m.owner));
    let st=t.finish_peer_map(VA,mapped,result);
    if cfg(|x|x.fail_publish){
        assert_eq!(st,status::INVALID_STATE);
        assert_eq!(t.tlb_rollback_pending,cfg(|x|x.fail_clear||x.fail_revoke));
        result=Err(st);
    }else{assert_eq!(st,result.err().unwrap_or(status::OK));}
    assert_eq!(cfg(|x|x.drains),usize::from(result.is_err()));
    if result.is_err(){
        if cfg(|x|x.fail_clear){assert!(!prefix.is_empty());assert_eq!(t.ptes,prefix);}
        else{assert!(t.ptes.is_empty());}
    }
    let expected=if cfg(|x|x.fail_clear){PeerLeaseState::Uncleared}else if result.is_err(){PeerLeaseState::Retired}else{PeerLeaseState::Mapped};
    for l in t.peer_mappings.iter().flatten(){
        if installing.contains(&l.owner){assert!(l.state==expected);}
        else{assert!(result.is_err() && l.state==PeerLeaseState::Prepared);}
    }
 }
 t.release_prepared();
 assert_eq!(t.peer_mappings.iter().flatten().map(|m|m.owner).collect::<Vec<_>>(),installing);
 let held=t.peer_mappings.iter().flatten().count();
 assert_eq!(cfg(|x|(x.maps,x.pins)),(held,held));
 if !used {assert_eq!(held,0);} else {assert!(held>0);}
 for m in t.peer_mappings.iter_mut().flatten(){m.release(t.dev);}
 t.peer_mappings.clear_and_free();
 cfg(|x|assert_eq!((x.pins,x.maps,x.blocks),(0,0,0)));
 (result,count,cfg(|x| x.stage))
}
fn big()->State{State{extents:vec![(0,96*M,320*M)],aperture:8<<30,..Default::default()}}
fn check_lab_replacement(){
 cfg(|x|*x=State{fail_map:2,map_errno:-16,..big()});
 let mut t=SysmemPageTree{rm_space_id:17,gpu_id:0x2100,v1:false,v3:false,root_phys:1,tlb_rollback_pending:false,
     dev:ptr::null_mut(),peer_mappings:KernelVec::new(),ptes:vec![],failure:0};
 let pin=||{cfg(|x|x.pins+=1);Some(rmapi_node::DmabufPin{gpu:0x2900})};
 t.prepare_peer_dma(&mut pin(),0x2900,VA,BAR,PAGE_4K).unwrap();
 t.take_prepared_peer_dma(VA,BAR,PAGE_4K).unwrap();
 assert_eq!(t.finish_peer_map(VA,PAGE_4K,Ok(())),status::OK);
 cfg(|x|x.incumbent=1);
 let mut next=pin();
 let mut stage=|va|t.prepare_peer_dma(&mut next,0x2900,va,BAR+PAGE_4K,PAGE_4K);
 assert_eq!(stage(VA+PAGE_4K),Err(status::NOT_SUPPORTED));
 assert_eq!(stage(VA),Err(status::BUSY_RETRY));
 assert_eq!(cfg(|x|x.maps),1);
 assert_eq!(stage(VA),Ok(()));
 assert_eq!(cfg(|x|(x.maps,x.pins)),(2,2));
 t.release_prepared();
 assert_eq!(cfg(|x|(x.maps,x.pins)),(1,1));
 let old=t.peer_mappings.iter_mut().flatten().next().unwrap();
 assert!(old.state==PeerLeaseState::Mapped && old.owner as usize==1);
 old.release(t.dev);
 t.peer_mappings.clear_and_free();
 cfg(|x|assert_eq!((x.pins,x.maps,x.blocks),(0,0,0)));
}
fn main(){
 let t=SysmemPageTree{rm_space_id:17,gpu_id:0x2900,v1:false,v3:true,root_phys:1,tlb_rollback_pending:false,dev:ptr::null_mut(),peer_mappings:KernelVec::new(),ptes:vec![],failure:0};
 let nvlink=peer_has_nvlink(t.gpu_id,0x2800);
 assert!(!nvlink && peer_requires_bar1(&t,0x2800,nvlink));
 let check=|link|preflight_video_range(&t,&RmUserObject{client:1,object:2},OFFSET,2*PAGE_4K,Some((0x2800,link)));
 cfg(|x|{x.aperture=M;x.extents=vec![(0,0,PAGE_4K),(PAGE_4K,M,PAGE_4K)]});
 assert_eq!(check(nvlink),Err(status::NOT_SUPPORTED));
 assert_eq!(check(true),Ok(Some(4)));
 cfg(|x|x.aperture=2*M);
 assert_eq!(check(nvlink),Ok(None));
 check_lab_replacement();
 assert_eq!(run(big(),320*M,0),(Ok(()),5,0));
 for (fail_clear,fail_revoke) in [(false,false),(true,false),(false,true)]{
    assert!(run(State{fail_publish:true,fail_clear,fail_revoke,..big()},320*M,0).0.is_err());
 }
 assert_eq!(run(State{extents:vec![(0,96*M,5<<30)],..big()},5<<30,0),(Ok(()),80,0));
 let odd=129*M+4096;
 let scatter=||State{extents:vec![(0,96*M,odd),(odd,850*M+4096,320*M-odd)],..big()};
 // The unaligned segment boundary exercises both 2 MiB and 4 KiB PTEs.
 for kind in [0,6] {
    assert_eq!(run(State{kind,..scatter()},320*M,0),(Ok(()),6,0));
 }
 assert_eq!(run(State{aperture:256*M,..scatter()},320*M,0),(Err(1),0,21));
 assert_eq!(run(State{aperture:256*M,..big()},320*M,0),(Err(1),0,21));
 assert_eq!(run(State{aperture:256*M,extents:vec![(0,96*M,64*M)],..big()},64*M,0),(Ok(()),1,0));
 for (errno,expected) in [(-12,2),(-16,6),(-95,1)] {
    assert_eq!(run(State{fail_map:2,map_errno:errno,..big()},320*M,0),(Err(expected),2,19));
 }
 for i in 1..=5 {
    assert_eq!(run(State{fail_pin:i,..big()},320*M,0),(Err(1),i-1,18));
    assert_eq!(run(State{fail_map:i,..big()},320*M,0),(Err(1),i,19));
    assert_eq!(run(State{bad_phys:i,..big()},320*M,0),(Err(3),i-1,0));
    assert_eq!(run(big(),320*M,VA+(i as u64-1)*64*M+2*M).0,Err(2));
 }
 for i in 1..=7 {assert_eq!(run(State{fail_alloc:i,..big()},320*M,0).0,Err(2));}
 for extents in [vec![],vec![(0,1,4096)],vec![(0,4096,0)],vec![(4096,0,4096)],vec![(0,u64::MAX-4095,4096)],vec![(0,0,8192)]]{
    let (rc,n,_)=run(State{extents,..big()},4096,0);assert!(rc.is_err());assert_eq!(n,0);
 }
 let many=(0..1025).map(|i|(i*4096,i*8192,4096)).collect();
 assert_eq!(run(State{extents:many,..big()},1025*4096,0),(Err(1),0,22));
}
"""
c = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint64_t u64;
#define IORESOURCE_MEM 0x200
#define IORESOURCE_UNSET 0x20000000
#define IORESOURCE_DISABLED 0x10000000
struct resource { u64 start,end; int flags; };
#define PCI_BRIDGE_RESOURCE_NUM 4
struct pci_bus { struct pci_bus *parent; struct resource *r[8]; };
static struct resource *pci_bus_resource_n(struct pci_bus *b, unsigned i){
    return i<8 ? b->r[i] : NULL;
}
struct pci_bus_region { u64 start,end; };
/* PCI core visits all fixed slots (including NULL), then a packed
 * resource list. Ending the loop on the first hole hid the SG18 oops. */
#define pci_bus_for_each_resource(bus,res,i) \
    for(i=0; ((res)=pci_bus_resource_n((bus),i)) || (i)<PCI_BRIDGE_RESOURCE_NUM; ++i)
static void pcibios_resource_to_bus(struct pci_bus *b,struct pci_bus_region *region,struct resource *res){
    bool present=false;
    assert(b && res);
    for(unsigned i=0;i<8;i++) present |= b->r[i]==res;
    assert(present);
    region->start=res->start-0x1000;
    region->end=res->end-0x1000;
}
""" + section(c_file, "static bool nv_peer_iova_outside_mmio(", "static bool nv_peer_pair_suspended(") + r"""
int main(void){
    struct resource low={0x30001000,0xf0000fff,IORESOURCE_MEM};
    struct resource high={0x800001000ULL,0xa00000fffULL,IORESOURCE_MEM};
    struct pci_bus root={0},sub={.parent=&root},leaf={.parent=&sub};
    assert(!nv_peer_iova_outside_mmio(&leaf,0,4095));
    /* Exercise every sparse bridge shape plus the root bus, which
     * has no fixed windows and publishes root apertures as extras. */
    struct resource io={0,0xffff,0x100};
    root.r[4]=&io; root.r[5]=&low; root.r[6]=&high;
    for(unsigned mask=0;mask<16;mask++){
        for(unsigned j=0;j<4;j++) leaf.r[j]=mask&(1u<<j)?&io:NULL;
        assert(nv_peer_iova_outside_mmio(&leaf,0x1000,0x1fff));
        assert(!nv_peer_iova_outside_mmio(&leaf,0x30000000,0x30000fff));
        assert(!nv_peer_iova_outside_mmio(&leaf,0x800000000ULL,0x800000fffULL));
        for(unsigned j=0;j<4;j++){
            struct resource local={0x2000,0x2fff,IORESOURCE_MEM};
            struct resource *saved=leaf.r[j];
            leaf.r[j]=&local;
            assert(!nv_peer_iova_outside_mmio(&leaf,0x1000,0x1fff));
            leaf.r[j]=saved;
        }
    }
    for(unsigned j=0;j<4;j++)leaf.r[j]=NULL;
    assert(nv_peer_iova_outside_mmio(&leaf,0x100000000ULL,0x7ffffffffULL));
    assert(!nv_peer_iova_outside_mmio(&leaf,0x7fffff000ULL,0x800000000ULL));
    assert(!nv_peer_iova_outside_mmio(&leaf,0x9ffffffffULL,0xa00000fffULL));
    assert(nv_peer_iova_outside_mmio(&leaf,0xa00000000ULL,0xb00000000ULL));
    assert(!nv_peer_iova_outside_mmio(&leaf,0x2ffffff0,0x30000000));
    /* Use the 0x1000 CPU to bus offset above to model both test boots. */
    low.start=0xc0001000ULL; low.end=0xf0000fffULL;
    high.start=0x340001000ULL; high.end=0x8000000fffULL;
    assert(nv_peer_iova_outside_mmio(&leaf,0xbfe00000,0xbfffffff));
    assert(!nv_peer_iova_outside_mmio(&leaf,0xbfe01000,0xc0000fff));
    assert(!nv_peer_iova_outside_mmio(&leaf,0x33ffff000ULL,0x340000fffULL));
    assert(!nv_peer_iova_outside_mmio(&leaf,0x7f40000000ULL,0x7f401fffffULL));
    assert(!nv_peer_iova_outside_mmio(&leaf,0,UINT64_MAX));
    assert(!nv_peer_iova_outside_mmio(&leaf,1,0));
    assert(!nv_peer_iova_outside_mmio(NULL,0,4095));
    struct resource branch={0xbfe01000,0xc0000fff,IORESOURCE_MEM};
    sub.r[0]=&branch;
    assert(!nv_peer_iova_outside_mmio(&leaf,0xbfe00000,0xbfffffff));
    sub.r[0]=NULL;
    low.start=0x30001000;
    assert(!nv_peer_iova_outside_mmio(&leaf,0xbfe00000,0xbfffffff));
    high.flags|=IORESOURCE_UNSET;
    assert(nv_peer_iova_outside_mmio(&leaf,0x800000000ULL,0x800000fffULL));
    low.flags=IORESOURCE_DISABLED|IORESOURCE_MEM;
    assert(!nv_peer_iova_outside_mmio(&leaf,0,4095));
}
"""
with tempfile.TemporaryDirectory() as d:
    d = Path(d)
    rust = rust.replace("KVEC",str(kernel/"kernel_vec.rs")).replace("MMUPATH",str(core/"uvm"))
    subprocess.run(["rustc","--edition=2021","-","-o",d/"check"],text=True,input=rust,check=True)
    subprocess.run([d/"check"],check=True)
    print("PASS 64 MiB, 320 MiB, 5 GiB, scatter, discontiguous DMA addresses, aperture and lease limits")
    print("PASS allocations, pins, DMA and PTE fault injection, prefix rollback and cleanup")
    import os
    # Optionally compile with the host's actual three-argument iterator.
    if header := os.environ.get("NV_RS_PCI_HEADER"):
        text=Path(header).read_text()
        import re
        for name in ("__pci_bus_for_each_res1", "pci_bus_for_each_resource"):
            definition = re.search(r"^#[ \t]*define[ \t]+" + name + r"\([^,\n]+,[^,\n]+,[\w \t]+\)", text, re.M)
            if definition:
                break
        else:
            raise ValueError(f"No three-argument PCI resource iterator in {header}")
        lines = []
        for line in text[definition.start():].splitlines():
            lines.append(line)
            if not line.endswith("\\"):
                break
        macro = "\n".join(lines).replace(name + "(", "pci_bus_for_each_resource(", 1)
        c=c[:c.index("#define pci_bus_for_each_resource(")] + macro + "\n" + c[c.index("static void pcibios_resource_to_bus"):]
        print("Using installed PCI iterator",header)
    subprocess.run(["cc","-O2","-fsanitize=undefined","-fno-sanitize-recover=all","-Wall","-Wextra","-Werror","-x","c","-","-o",d/"bus"],text=True,input=c,check=True)
    subprocess.run([d/"bus"],check=True)
    print("PASS PCI root memory window checks and translated boundaries, sparse slots and extra windows")
