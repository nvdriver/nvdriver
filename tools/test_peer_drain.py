from test_tu116_revoke import function
from pathlib import Path
import subprocess,tempfile

def check(body):
    with tempfile.TemporaryDirectory() as d:
        f=Path(d)/'check.rs';f.write_text(body)
        subprocess.run(['rustc','-Adead_code','--edition=2021',str(f),'-o',d+'/check'],check=True)
        subprocess.run([d+'/check'],check=True)

page_retired = function('uvm_node.rs', 'fn page_retired(')
mapped_overlap = function('uvm_node.rs', 'fn mapped_overlap(')
retire='\n'.join(function('uvm_node.rs', 'fn '+name+'(') for name in
                 ('finish_peer_unmap', 'finish_tlb_recovery', 'has_retired_leases'))
check("""
#[derive(PartialEq,Eq,Clone,Copy,Debug)]
enum PeerLeaseState {Prepared,Mapped,Retired,Uncleared}
struct Win {bytes:u64}
struct Mapping {va:u64,window:Win,state:PeerLeaseState,remaining:usize,retired:Vec<usize>}
impl Mapping {
"""+page_retired+mapped_overlap+"""
 fn release(&mut self,_:usize){panic!("premature DMA release after TLB only")}
}
const PAGE_4K:u64=4096;
fn retire_peer_pages(words:&mut[usize],pages:std::ops::Range<usize>)->usize{
 let before=words[0].count_ones();for i in pages{words[0]|=1<<i;}(words[0].count_ones()-before) as usize
}
struct Tree{peer_mappings:Vec<Option<Mapping>>,tlb_rollback_pending:bool}
impl Tree {"""+retire+"""}
fn retry_peer_drain() {}
fn mapping(va:u64)->Option<Mapping>{
 Some(Mapping{va,window:Win{bytes:8192},state:PeerLeaseState::Mapped,remaining:2,retired:vec![0]})
}
fn main(){
 for partial in [false,true] {
  let mut t=Tree{peer_mappings:vec![mapping(4096)],tlb_rollback_pending:false};
  if partial {
   assert!(t.finish_peer_unmap(4096,8192,true,true));
   assert!(t.finish_peer_unmap(4096,8192,true,true));
   let lease=t.peer_mappings[0].as_ref().unwrap();
   assert_eq!(lease.remaining,1);
   assert_eq!(lease.mapped_overlap(4096,8192),None);
   assert_eq!(lease.mapped_overlap(4096,12288),Some(4096..12288));
   assert!(t.finish_peer_unmap(8192,12288,true,true));
  } else {assert!(t.finish_peer_unmap(4096,12288,true,true));}
  assert_eq!(t.peer_mappings[0].as_ref().unwrap().state,PeerLeaseState::Retired);
  assert!(!t.tlb_rollback_pending);
 }
 for revoked in [false,true] {
  let mut t=Tree{peer_mappings:vec![mapping(4096),mapping(12288),mapping(20480)],tlb_rollback_pending:false};
  assert!(!t.finish_peer_unmap(8192,20480,false,revoked));
  assert!(t.tlb_rollback_pending);
  t.finish_tlb_recovery();
  assert!(t.tlb_rollback_pending);
  for i in [0,1] {
   let m=t.peer_mappings[i].as_ref().unwrap();
   assert_eq!(m.state,PeerLeaseState::Uncleared);
   assert_eq!(m.remaining,2);
  }
  assert_eq!(t.peer_mappings[2].as_ref().unwrap().state,PeerLeaseState::Mapped);
 }
 let mut t=Tree{peer_mappings:vec![mapping(4096),mapping(12288)],tlb_rollback_pending:false};
 assert!(!t.finish_peer_unmap(8192,20480,true,false));
 assert!(t.tlb_rollback_pending);
 t.finish_tlb_recovery();
 assert!(!t.tlb_rollback_pending);
 assert_eq!(t.peer_mappings[0].as_ref().unwrap().remaining,1);
 assert_eq!(t.peer_mappings[0].as_ref().unwrap().state,PeerLeaseState::Mapped);
 assert_eq!(t.peer_mappings[1].as_ref().unwrap().state,PeerLeaseState::Retired);
}
""")
print('full/partial retirement, failed PTE store quarantine and revoke recovery PASS')
blocker='#[derive(Clone,Copy,Debug,Eq,PartialEq)]' + function('uvm_node.rs','enum PeerBlocker')
f=blocker+function('uvm_node.rs','fn peer_read_drain(')
check(f+"""
fn main(){
 for fail in 0..=5 {
  let mut count=0;
  let result=peer_read_drain(|step|{assert_eq!(step,count);count+=1;step!=fail},
                             ||{assert!(fail>=4);0});
  assert_eq!(result.is_ok(),fail==5);assert_eq!(count,(fail+1).min(5));
 }
 for status in [-19,-5,1,2] {
  let result=peer_read_drain(|step|{assert!(step<4);true},||status);
  assert_eq!(result,Err(if matches!(status,1|2) {PeerBlocker::TimedRetry}else{PeerBlocker::Evidence}));
 }
}
""")
print('endpoint, channel, invalidate, transaction and final validation failures PASS')
batch=function('uvm_node.rs','fn drain_peer_batch(')
drain=batch+function('uvm_node.rs','fn detached_drain(')
check("""
use std::sync::atomic::{AtomicU32,Ordering};
static FAIL:AtomicU32=AtomicU32::new(0);
static VALID:AtomicU32=AtomicU32::new(0);
fn bad(n:u32)->bool{FAIL.load(Ordering::SeqCst)==n}
unsafe fn nv_rs_peer_drainable(_:usize)->bool{!bad(if VALID.fetch_add(1,Ordering::SeqCst)==0 {1}else{6})}
unsafe fn nv_rs_peer_read_status(_:usize)->i32{i32::from(bad(5))}
mod rmapi_node {pub unsafe fn flush_one_gpu_tlb(_:u32,_:u64)->bool{panic!("plain invalidate on peer path")}}
mod gsp_route {pub fn peer_session(_:u32)->u64{1} """ + "#[derive(Clone, Copy, Debug, PartialEq, Eq)]" + function("gsp_route.rs", "pub(crate) enum PeerRevoke") + r"""
 pub fn tu116_peer_revoke_status(g:u32)->PeerRevoke{
    assert_eq!(g,2);
    if super::bad(4){PeerRevoke::Blocked}
    else if super::bad(7){PeerRevoke::BeforeSubmit}
    else{PeerRevoke::Complete}
 } pub fn peer_evidence_ready(g:u32)->bool{g==2 || !super::bad(g)} pub fn peer_space_idle(g:u32,_:u64)->bool{!super::bad(g)}}
struct Pin {gpu:u32}
#[derive(PartialEq)] enum PeerLeaseState{Retired}
struct Lease {state:PeerLeaseState,requester_session:u64,owner_session:u64,owner:usize,pin:Option<Pin>}
struct Tree {peer_fence_retries:u8,gpu_id:u32,rm_space_id:u64,root_phys:u64,peer_mappings:Vec<Option<Lease>>}
"""+f+"impl Tree {"+drain+"""}
fn main(){
 let mut t=Tree{peer_fence_retries:0,gpu_id:2,rm_space_id:1,root_phys:4096,peer_mappings:vec![Some(Lease{state:PeerLeaseState::Retired,requester_session:1,owner_session:1,owner:1,pin:Some(Pin{gpu:3})})]};
 for fault in 0..=6 {FAIL.store(fault,Ordering::SeqCst);VALID.store(0,Ordering::SeqCst);let result=t.detached_drain();
 assert_eq!(result.is_ok(),fault==0);
 assert_eq!(result==Err(PeerBlocker::TimedRetry),fault==5);}
 for _ in 0..2 {
    FAIL.store(7,Ordering::SeqCst);
    for _ in 0..3 {assert_eq!(t.detached_drain(),Err(PeerBlocker::TimedRetry));}
    assert_eq!(t.detached_drain(),Err(PeerBlocker::Evidence));
    FAIL.store(0,Ordering::SeqCst);
    assert_eq!(t.detached_drain(),Ok(()));
 }
 FAIL.store(4,Ordering::SeqCst);
 assert_eq!(t.detached_drain(),Err(PeerBlocker::Evidence));
 FAIL.store(0,Ordering::SeqCst);t.peer_mappings[0].as_mut().unwrap().pin=None;assert_eq!(t.detached_drain(),Err(PeerBlocker::Evidence));
}
""")
print('production drain: missing pin and six failure points PASS')
distinct=function('uvm_node.rs','fn distinct_peer_cookies(')
destroy=function('uvm_node.rs','fn destroy_detached(')
check(blocker+"""
use std::sync::atomic::{AtomicBool,Ordering};
static NATIVE:AtomicBool=AtomicBool::new(false);
fn native_bar1_enabled()->bool {NATIVE.load(Ordering::SeqCst)}
static LOCKED:AtomicBool=AtomicBool::new(false);
unsafe fn nv_rs_peer_retire_begin(owner:usize)->bool{if owner==0{return false} assert!(!LOCKED.swap(true,Ordering::SeqCst));true}
unsafe fn nv_rs_peer_drainable(owner:usize)->bool{assert!(LOCKED.load(Ordering::SeqCst)); owner!=0}
unsafe fn nv_rs_peer_retire_end(){assert!(LOCKED.swap(false,Ordering::SeqCst))}
struct Lease{owner:usize}
struct SemaphorePoolTable;
struct Tree{peer_mappings:Vec<Option<Lease>>,drain:bool,destroyed:bool,peer_retry_pending:bool}
impl Tree{
 fn detached_drain(&self)->Result<(),PeerBlocker>{self.drain.then_some(()).ok_or(PeerBlocker::TimedRetry)}
 fn destroy(&mut self,_:&mut SemaphorePoolTable){assert!(LOCKED.load(Ordering::SeqCst));assert!(!self.destroyed);self.destroyed=true;}
"""+distinct+destroy+"""}
fn main(){
 for (owners,ok) in [(vec![1,2,3,4,5],true),(vec![1,2,0],false),(vec![1,2,2],false),(vec![1,2,3,4,5,6,7,8,9,10],true),((1..=11).collect(),false)] {
 let mut t=Tree{peer_mappings:owners.into_iter().map(|owner|Some(Lease{owner})).collect(),drain:true,destroyed:false,peer_retry_pending:false};
 assert_eq!(t.distinct_peer_cookies() && t.destroy_detached(&mut SemaphorePoolTable),ok);assert_eq!(t.destroyed,ok);assert!(!LOCKED.load(Ordering::SeqCst));
 }
 NATIVE.store(true,Ordering::SeqCst);
 for n in [6,1024,1025] {
    let mut t=Tree{peer_mappings:(1..=n).map(|owner|Some(Lease{owner})).collect(),drain:true,destroyed:false,peer_retry_pending:false};
    assert_eq!(t.distinct_peer_cookies() && t.destroy_detached(&mut SemaphorePoolTable),n<=1024);assert_eq!(t.destroyed,n<=1024);assert!(!LOCKED.load(Ordering::SeqCst));
 }
 for (drain,owner,extra,ok) in [(false,1,false,false),(true,0,false,false),(true,1,true,false),(true,1,false,true)] {
 let mut t=Tree{peer_mappings:vec![Some(Lease{owner}),extra.then_some(Lease{owner})],drain,destroyed:false,peer_retry_pending:false};
 assert_eq!(t.distinct_peer_cookies() && t.destroy_detached(&mut SemaphorePoolTable),ok);assert_eq!(t.peer_retry_pending,!drain);assert_eq!(t.destroyed,ok);assert!(!LOCKED.load(Ordering::SeqCst));
 }
}
""")
print('endpoint removal race, duplicate lease and locked teardown PASS')

lifecycle = "\n".join(function('uvm_node.rs', 'fn ' + name + '(') for name in (
    'publish_peer_leases', 'finish_installing_peer_leases', 'pci_retirement_safe', 'has_retired_leases', 'reclaim_retired',
    'retire_detached_peers', 'retry_detached_invalidation'))
check("""
use std::sync::atomic::{AtomicBool,AtomicUsize,Ordering::SeqCst};
static LOCKED:AtomicBool=AtomicBool::new(false);
static BLOCK:AtomicUsize=AtomicUsize::new(0);
static RELEASES:AtomicUsize=AtomicUsize::new(0);
unsafe fn nv_rs_peer_retire_begin(owner:usize)->bool{
 if BLOCK.load(SeqCst)==owner{return false}
 assert!(!LOCKED.swap(true,SeqCst)); true
}
unsafe fn nv_rs_peer_valid(owner:usize)->bool{
 assert!(LOCKED.load(SeqCst)); BLOCK.load(SeqCst)!=owner
}
unsafe fn nv_rs_peer_retire_end(){assert!(LOCKED.swap(false,SeqCst))}
#[derive(PartialEq,Eq,Clone,Copy)]
enum PeerLeaseState {Installing,Mapped,Retired,Uncleared}
static FENCES:AtomicUsize=AtomicUsize::new(0);
static IDLE:AtomicBool=AtomicBool::new(true);
static PENDING:AtomicUsize=AtomicUsize::new(0);
unsafe fn nv_rs_peer_drainable(owner:usize)->bool{owner!=0}
unsafe fn nv_rs_peer_read_status(owner:usize)->i32{let p=PENDING.load(SeqCst);if p==owner{1}else if p==1024+owner{2}else{0}}
mod gsp_route{
 use super::*;
 pub fn peer_session(_:u32)->u64{1}
 pub fn peer_space_idle(_:u32,_:u64)->bool{IDLE.load(SeqCst)}
 pub fn peer_evidence_ready(g:u32)->bool{g!=4}
""" + "#[derive(Clone, Copy, Debug, PartialEq, Eq)]" + function("gsp_route.rs", "pub(crate) enum PeerRevoke") + r"""
 pub fn tu116_peer_revoke_status(_:u32)->PeerRevoke{FENCES.fetch_add(1,SeqCst);PeerRevoke::Complete}
}
struct Pin{gpu:u32}
struct Lease{state:PeerLeaseState,owner:usize,pin:Option<Pin>,requester_session:u64,owner_session:u64}
impl Lease{
 fn release(&mut self,_:usize){
  assert!(LOCKED.load(SeqCst) && self.state==PeerLeaseState::Retired);
  RELEASES.fetch_add(1,SeqCst);
 }
}
static ROOT_BUSY:AtomicBool=AtomicBool::new(false);
static CLEARS:AtomicUsize=AtomicUsize::new(0);
fn rm_root_in_use(_:u64,_:u32,_:u64,_:bool)->bool{ROOT_BUSY.load(SeqCst)}
fn native_bar1_enabled()->bool{true}
fn gpu_dma_retained(_:u32)->bool{false}
unsafe fn nv_rs_peer_dma_drainable(owner:usize)->bool{owner!=0}
mod rmapi_node{pub unsafe fn flush_one_gpu_tlb(_:u32,_:u64)->bool{panic!("unexpected flush")}}
type NvStatus=u32;
mod status{pub const BUSY_RETRY:u32=1;}
struct SemaphorePoolTable;
#[derive(Default)]
struct Tree{
 peer_fence_retries:u8,gpu_id:u32,rm_space_id:u64,peer_mappings:Vec<Option<Lease>>,dev:usize,
 tlb_rollback_pending:bool,peer_retry_pending:bool,vid_lost:bool,quarantine_unset_pending:bool,root_phys:u64
}
"""+f+"""impl Tree{
 fn root_vid(&self)->bool{false}
 fn clear_inbound_ptes(&mut self, index:usize)->bool{
    let m=self.peer_mappings[index].as_ref().unwrap();
    assert!(m.owner_session==1 && m.requester_session==1 && m.state==PeerLeaseState::Mapped);
    CLEARS.fetch_add(1,SeqCst);
    m.owner!=3
 }
 fn destroy(&mut self,_:&mut SemaphorePoolTable){panic!("stale lease must keep the tree")}
 fn retry(&mut self){
    assert_eq!(self.retry_detached_invalidation(&mut SemaphorePoolTable,|_,_|panic!("plain flush")),Err(status::BUSY_RETRY));
    assert!(!LOCKED.load(SeqCst));
 }
"""+drain+distinct+destroy+lifecycle+"""}
fn main(){
 use PeerLeaseState::*;
 let new=|owner|Some(Lease{state:Installing,owner,pin:Some(Pin{gpu:2}),requester_session:1,owner_session:1});
 let mut t=Tree{peer_fence_retries:0,gpu_id:1,rm_space_id:1,peer_mappings:vec![new(1),new(2)],dev:1,..Tree::default()};
 assert!(!t.pci_retirement_safe(true) && t.pci_retirement_safe(false));
 for blocked in [1,2] {
  BLOCK.store(blocked,SeqCst);
  assert!(!t.publish_peer_leases());
  assert!(t.peer_mappings.iter().flatten().all(|l|l.state==Installing));
  assert!(!LOCKED.load(SeqCst));
 }
 BLOCK.store(0,SeqCst);
 assert!(t.publish_peer_leases());
 for cycle in 0..1025 {
  assert!(t.peer_mappings.iter().flatten().all(|l|l.state==Mapped));
  t.peer_mappings[0].as_mut().unwrap().state=Retired;
  for (drained,pending,blocked) in [(false,false,0),(true,true,0),(true,false,1)] {
   IDLE.store(drained,SeqCst);t.tlb_rollback_pending=pending;BLOCK.store(blocked,SeqCst);
   t.reclaim_retired();
   assert_eq!(RELEASES.load(SeqCst),cycle);
  }
  BLOCK.store(0,SeqCst);t.reclaim_retired();
  assert!(t.peer_mappings[0].is_none() && t.peer_mappings[1].is_some());
  assert_eq!(RELEASES.load(SeqCst),cycle+1);
  t.peer_mappings[0]=new(1);
  assert!(t.publish_peer_leases() && !LOCKED.load(SeqCst));
 }
 // Stale epoch, missing evidence, PCI wait and gate closure must each
 // retain only that lease. Include a healthy entry in the final bitmap word.
 t.peer_mappings=(1..=1024).map(new).collect();
 for m in t.peer_mappings.iter_mut().flatten(){m.state=Retired;}
 t.peer_mappings[0].as_mut().unwrap().owner_session=0;
 t.peer_mappings[1].as_mut().unwrap().pin=Some(Pin{gpu:4});
 t.peer_mappings[2].as_mut().unwrap().requester_session=0;
 PENDING.store(4,SeqCst);
 BLOCK.store(5,SeqCst);
 FENCES.store(0,SeqCst);
 assert!(t.reclaim_retired());
 assert_eq!(FENCES.load(SeqCst),1);
 assert_eq!(t.peer_mappings.iter().flatten().map(|m|m.owner).collect::<Vec<_>>(),[1,2,3,4,5]);
 PENDING.store(1024+4,SeqCst);
 assert!(t.reclaim_retired());
 assert!(t.peer_mappings[3].is_some());
 PENDING.store(0,SeqCst);
 BLOCK.store(0,SeqCst);
 assert!(!t.reclaim_retired());
 assert_eq!(t.peer_mappings.iter().flatten().map(|m|m.owner).collect::<Vec<_>>(),[1,2,3]);
 // Detach without a prior unmap. One replaced owner must not retain
 // another owner's mapping. Keep failed stores and stale requester pins.
 for stale_state in [Mapped,Retired] {
    t.peer_mappings=(1..=4).map(new).collect();
    for m in t.peer_mappings.iter_mut().flatten(){m.state=Mapped;}
    let stale=t.peer_mappings[0].as_mut().unwrap();
    stale.pin=Some(Pin{gpu:3});
    stale.owner_session=0;
    stale.state=stale_state;
    t.peer_mappings[3].as_mut().unwrap().requester_session=0;
    CLEARS.store(0,SeqCst);
    RELEASES.store(0,SeqCst);
    ROOT_BUSY.store(true,SeqCst);t.retry();
    ROOT_BUSY.store(false,SeqCst);
    t.tlb_rollback_pending=true;t.retry();t.tlb_rollback_pending=false;
    t.peer_mappings[1].as_mut().unwrap().owner=1;t.retry();
    t.peer_mappings[1].as_mut().unwrap().owner=2;
    assert_eq!(CLEARS.load(SeqCst),0);
    PENDING.store(2,SeqCst);t.retry();
    assert!(t.peer_retry_pending);
    assert_eq!(RELEASES.load(SeqCst),0);
    PENDING.store(0,SeqCst);BLOCK.store(2,SeqCst);t.retry();
    assert_eq!(RELEASES.load(SeqCst),0);
    BLOCK.store(0,SeqCst);t.retry();t.retry();
    assert_eq!(CLEARS.load(SeqCst),2);
    assert_eq!(RELEASES.load(SeqCst),1);
    assert!(t.peer_mappings[0].as_ref().unwrap().state==stale_state);
    assert!(t.peer_mappings[1].is_none());
    assert!(t.peer_mappings[2].as_ref().unwrap().state==Uncleared);
    assert!(t.peer_mappings[3].as_ref().unwrap().state==Mapped);
 }
}
""")
print('publication under endpoint gate, 1025 drained slot reuses and mixed-owner detach PASS')

check(r"""
use std::{ptr, sync::atomic::{AtomicBool,AtomicUsize,Ordering::SeqCst}};
static FAIL_FIRST: AtomicBool = AtomicBool::new(true);
static FREED: AtomicUsize = AtomicUsize::new(0);
static TLB_FLUSH_PENDING: AtomicBool = AtomicBool::new(true);
use std::mem;
fn publish_and_schedule_deferred_tlb_drain(){TLB_FLUSH_PENDING.store(true,SeqCst);}
#[derive(PartialEq)]
enum TreeHold { Normal, Unstopped, Kept }
struct Removed(u64);
impl Removed {
 fn set(&mut self,index:usize){self.0 |= 1<<index}
 fn test(&self,index:usize)->bool{self.0 & (1<<index)!=0}
}
struct SysmemPageTree {
    generation:u64, vid_lost:bool, stopped:bool, vid_loss:u64, hold:TreeHold,
    managed_unmap_skipped:bool, tlb_flush_needed:bool, flush_failure_known:bool,
    active: bool, gpu_id: u32, owner: usize, closed_owner: u16, drain_flush_failed: bool
}
static mut PAGE_TREES: [SysmemPageTree;2] = [
    SysmemPageTree{active:true,generation:1,vid_lost:false,stopped:false,vid_loss:0,hold:TreeHold::Normal,managed_unmap_skipped:false,tlb_flush_needed:false,flush_failure_known:false,gpu_id:1,owner:usize::MAX,closed_owner:11,drain_flush_failed:false},
    SysmemPageTree{active:true,generation:1,vid_lost:false,stopped:false,vid_loss:0,hold:TreeHold::Normal,managed_unmap_skipped:false,tlb_flush_needed:false,flush_failure_known:false,gpu_id:2,owner:usize::MAX,closed_owner:22,drain_flush_failed:false}
];
const PAGE_4K:u64=4096;
#[derive(Clone,Copy)]
enum SplitTlb { Locked, TryLock }
impl SysmemPageTree {
    """ + function('uvm_node.rs','fn owes_tlb_flush(') + r"""
    fn unmap_range_for_free(&mut self,base:u64,len:u64,mode:SplitTlb)->bool{
        assert!(matches!(mode, SplitTlb::Locked));
        assert_eq!((base,len),(u64::from(self.gpu_id)*PAGE_4K,PAGE_4K));
        self.gpu_id!=1 || !FAIL_FIRST.load(SeqCst)
    }
}
struct ManagedRange {removed_from:Removed,closed_generation:u64,vid_losses:u64,unheld_unmap_pending:bool,base:u64, unmap_pending:bool, pending_free:bool, owner:usize, closed_owner:u16, pages:u32, cpu_pages:usize}
impl ManagedRange {
    fn empty()->Self{Self{removed_from:Removed(0),closed_generation:0,vid_losses:0,unheld_unmap_pending:false,base:0,unmap_pending:false,pending_free:false,owner:0,closed_owner:0,pages:0,cpu_pages:0}}
""" + function('uvm_node.rs','fn matches_tree(') + function('uvm_node.rs','fn left_in_tree(') + function('uvm_node.rs','fn unmap_from_unheld_trees(') + r"""
}
static mut MANAGED_RANGES: [ManagedRange;2] = [
    ManagedRange{removed_from:Removed(0),closed_generation:1,vid_losses:0,unheld_unmap_pending:false,base:1*PAGE_4K,unmap_pending:true,pending_free:true,owner:usize::MAX,closed_owner:11,pages:1,cpu_pages:1},
    ManagedRange{removed_from:Removed(0),closed_generation:1,vid_losses:0,unheld_unmap_pending:false,base:2*PAGE_4K,unmap_pending:true,pending_free:true,owner:usize::MAX,closed_owner:22,pages:1,cpu_pages:2}
];
fn managed_tlb_flushed(tree:&SysmemPageTree,locked:bool)->bool{
    assert!(locked);
    tree.gpu_id!=1 || !FAIL_FIRST.load(SeqCst)
}
fn free_managed_backing_pages(n:usize,p:usize){
    assert_eq!(n,1);
    assert_eq!(FREED.fetch_or(p,SeqCst)&p,0);
}
""" + function('uvm_node.rs','fn managed_slot_held(') + function('uvm_node.rs','fn managed_teardown_blocked(') + function('uvm_node.rs','fn drain_deferred_tlb_and_frees(') + r"""
fn main(){
    drain_deferred_tlb_and_frees(true);
    assert!(TLB_FLUSH_PENDING.load(SeqCst));
    assert_eq!(FREED.load(SeqCst),2);
    FAIL_FIRST.store(false,SeqCst);
    drain_deferred_tlb_and_frees(true);
    assert!(!TLB_FLUSH_PENDING.load(SeqCst));
    assert_eq!(FREED.load(SeqCst),3);
    drain_deferred_tlb_and_frees(true);
}
""")
print('managed retries retain only the affected closed owner and free exactly once PASS')

# A blocked peer must not keep the timer running, even if the worker has
# to resume from its cursor more than once. A state change wakes all of them.
check(r"""
use std::sync::atomic::{AtomicU64,AtomicUsize,Ordering::SeqCst};
const PENDING_TREE_RETRY_BATCH:usize=2;
static PEER_DRAIN_EVENT:AtomicU64=AtomicU64::new(1);
static WAKEUPS:AtomicUsize=AtomicUsize::new(0);
mod uvm_interface_ffi {
 pub fn queue_backing_reclaim(){super::WAKEUPS.fetch_add(1,super::SeqCst);}
}
type NvStatus=u32;
struct SemaphorePoolTable;
#[derive(PartialEq)]
enum TreeHold{PendingInvalidation}
struct SysmemPageTree{
 active:bool,hold:TreeHold,peer_mappings:Vec<Option<usize>>,parked_peer_event:u64,peer_retry_pending:bool,tries:u32
}
impl SysmemPageTree{
 fn removal_pending(&self)->bool{true}
}
""" + function('uvm_node.rs','fn retry_peer_drain(') +
      function('uvm_node.rs','fn retry_pending_tree_removals(') + r"""
fn main(){
 let mut trees:Vec<_>=(0..5).map(|i|SysmemPageTree{
    active:true,hold:TreeHold::PendingInvalidation,
    peer_mappings:vec![Some(i)],parked_peer_event:0,peer_retry_pending:false,tries:0
 }).collect();
 let mut cursor=0;
 let mut pools=SemaphorePoolTable;
 // PCI completion needs no RM wakeup. Recheck once, then stop polling
 // when evidence becomes the only remaining blocker.
 let mut pci=[SysmemPageTree{active:true,hold:TreeHold::PendingInvalidation,
    peer_mappings:vec![Some(5)],parked_peer_event:0,peer_retry_pending:false,tries:0}];
 for ready in [false,true] {
    assert_eq!(retry_pending_tree_removals(&mut pci,&mut pools,&mut cursor,|t,_|{
        t.tries+=1;t.peer_retry_pending=!ready;
        if ready{t.active=false;Ok(())}else{Err(1)}
    }),!ready);
 }
 assert_eq!(pci[0].tries,2);
 assert!(!pci[0].active);
 assert_eq!(WAKEUPS.load(SeqCst),0);
 let mut pass=|trees:&mut [SysmemPageTree],ready:bool|{
    retry_pending_tree_removals(trees,&mut pools,&mut cursor,|t,_|{
        t.tries+=1;
        if ready{t.active=false;Ok(())}else{Err(1)}
    })
 };
 for more in [true,true,false,false]{assert_eq!(pass(&mut trees,false),more);}
 assert!(trees.iter().all(|t|t.active && t.tries==1));
 retry_peer_drain();
 assert_eq!(WAKEUPS.load(SeqCst),1);
 for more in [true,true,false]{assert_eq!(pass(&mut trees,true),more);}
 assert!(trees.iter().all(|t|!t.active && t.tries==2));
}
""")
print('blocked peer trees park across bounded batches and retry on new evidence PASS')

# Provider removal touches only still-live runs of the removed owner. The
# backing pin outlives DMA withdrawal, including when a channel stays open.
withdraw = ''.join(function('uvm_node.rs', 'fn ' + name + '(') for name in (
    'clear_inbound_ptes', 'withdraw_provider', 'has_retired_leases', 'finish_tlb_recovery', 'ensure_tlb_clean'))
check("""
use std::sync::atomic::{AtomicUsize,Ordering::SeqCst};
const PAGE_4K:u64=4096;
static FAIL:AtomicUsize=AtomicUsize::new(0);
static STAGE:AtomicUsize=AtomicUsize::new(0);
fn gpu_dma_retained(_:u32)->bool{false}
mod gsp_route {
 use super::*;
 // Current generation 8, same requester since 7. Generation 6 was replaced.
 pub fn peer_requester_matches(_:u32,generation:u64)->bool{(7..=8).contains(&generation)}
 pub fn tu116_peer_revoke(_:u32)->bool{
    assert_eq!(STAGE.swap(1,SeqCst),0);
    FAIL.load(SeqCst)!=2
 }
}
// A withdrawn cookie remains registered and drainable for backing retirement.
static DETACHED:AtomicUsize=AtomicUsize::new(0);
unsafe fn nv_rs_peer_dma_drainable(cookie:usize)->bool{
 assert!(matches!(cookie,29|30));
 DETACHED.load(SeqCst) & (1<<cookie)==0
}
unsafe fn nv_rs_peer_read_status(_:usize)->i32{
 assert_eq!(STAGE.swap(2,SeqCst),1);
 match FAIL.load(SeqCst){3=>1,4=>-5,_=>0}
}
unsafe fn nv_rs_peer_retire_begin(_:usize)->bool{
 assert_eq!(STAGE.swap(3,SeqCst),2);
 FAIL.load(SeqCst)!=5
}
unsafe fn nv_rs_peer_withdraw_dma(cookie:usize)->bool{
 assert_eq!(STAGE.swap(4,SeqCst),3);
 if FAIL.load(SeqCst)==6{return false}
 DETACHED.fetch_or(1<<cookie,SeqCst);
 true
}
unsafe fn nv_rs_peer_retire_end(){assert_eq!(STAGE.swap(5,SeqCst),4)}
struct Pin{gpu:u32}
struct Win{bytes:u64}
#[derive(Clone,Copy,PartialEq,Debug)]
enum PeerLeaseState{Mapped,Retired,Prepared,Uncleared}
struct Lease{state:PeerLeaseState,owner:usize,pin:Option<Pin>,requester_session:u64,
             window:Win,va:u64,retired:Vec<usize>}
impl Lease {"""+page_retired+"""}
#[derive(PartialEq)]
enum TreeHold{Normal,PendingInvalidation}
static ROOT_USED:AtomicUsize=AtomicUsize::new(0);
fn rm_root_in_use(space:u64,gpu:u32,root:u64,sysmem:bool)->bool{
 assert_eq!((space,gpu,root,sysmem),(3,21,4096,true));
 ROOT_USED.load(SeqCst)!=0
}
type NvStatus=u32;
mod status{pub const INVALID_STATE:u32=1;}
fn retry_peer_drain(){}
struct Tree{gpu_id:u32,vid_lost:bool,peer_mappings:Vec<Option<Lease>>,clears:Vec<(u64,u64)>,
 pdb_detached:bool,quarantine_unset_pending:bool,hold:TreeHold,rm_space_id:u64,root_phys:u64,tlb_rollback_pending:bool}
impl Tree{
 fn root_vid(&self)->bool{false}
 fn retry_pending_big_restore(&mut self)->Result<(),NvStatus>{Ok(())}
 fn retry_pending_orphan_clear(&mut self)->Result<(),NvStatus>{Ok(())}
 fn flush_tlb_checked(&mut self)->Result<(),NvStatus>{self.finish_tlb_recovery();Ok(())}
 fn unmap_range(&mut self,va:u64,len:u64)->bool{
    assert_eq!(STAGE.load(SeqCst),0);
    self.clears.push((va/PAGE_4K,len/PAGE_4K));
    FAIL.load(SeqCst)!=1
 }
""" + withdraw + """
}
fn main(){
 use PeerLeaseState::*;
 for failure in 0..=6{
    FAIL.store(failure,SeqCst);
    STAGE.store(0,SeqCst);
    DETACHED.store(0,SeqCst);
    let lease=|gpu,state,requester_session|Some(Lease{state,owner:gpu as usize,pin:Some(Pin{gpu}),
        requester_session,window:Win{bytes:67*PAGE_4K},va:PAGE_4K,retired:vec![2,1]});
    let mut t=Tree{gpu_id:21,vid_lost:false,clears:vec![],pdb_detached:false,quarantine_unset_pending:false,
        hold:TreeHold::Normal,rm_space_id:3,root_phys:4096,tlb_rollback_pending:true,peer_mappings:vec![
        lease(28,Mapped,7),lease(29,Mapped,6),lease(29,Uncleared,7),lease(29,Mapped,7)]};
    t.withdraw_provider(29);
    let m=t.peer_mappings[3].as_ref().unwrap();
    assert!(m.pin.is_some());
    assert_eq!(m.state,if failure==0{Retired}else{Mapped});
    assert_eq!(STAGE.load(SeqCst),[5,0,1,2,2,3,5][failure]);
    if failure!=1 {assert_eq!(t.clears,[(1,1),(3,62),(66,2)]);}
    if failure==0 {
        t.clears.clear();
        STAGE.store(0,SeqCst);
        t.withdraw_provider(29);
        assert!(t.clears.is_empty());
        assert_eq!(STAGE.load(SeqCst),0);
        // A second cookie still needs a fence. The first must not consume
        // that fence or repeat its PCI status read, even on a later pass.
        let mut next=lease(29,Retired,7);
        next.as_mut().unwrap().owner=30;
        t.peer_mappings.push(next);
        t.withdraw_provider(29);
        assert_eq!(STAGE.load(SeqCst),5);
        assert_eq!(DETACHED.load(SeqCst),(1<<29)|(1<<30));
        STAGE.store(0,SeqCst);
        t.withdraw_provider(29);
        assert_eq!(STAGE.load(SeqCst),0);
    }
    DETACHED.store(0,SeqCst);
    // Requester-first removal reaches the same checked withdrawal path.
    t.peer_mappings=vec![lease(29,Mapped,7)];
    t.clears.clear();
    STAGE.store(0,SeqCst);
    t.withdraw_provider(21);
    assert_eq!(STAGE.load(SeqCst),[5,0,1,2,2,3,5][failure]);
    let outbound=t.peer_mappings[0].as_ref().unwrap();
    assert!(outbound.pin.is_some());
    assert_eq!(outbound.state,if failure==0{Retired}else{Mapped});
    DETACHED.store(0,SeqCst);
    t.peer_mappings=vec![lease(29,Uncleared,7)];
    t.clears.clear();
    STAGE.store(0,SeqCst);
    t.pdb_detached=true;
    t.quarantine_unset_pending=true;
    t.withdraw_provider(29);
    assert_eq!(STAGE.load(SeqCst),0);
    t.quarantine_unset_pending=false;
    ROOT_USED.store(1,SeqCst);
    t.withdraw_provider(29);
    assert_eq!(STAGE.load(SeqCst),0);
    ROOT_USED.store(0,SeqCst);
    t.withdraw_provider(29);
    assert_eq!(STAGE.load(SeqCst),[5,5,1,2,2,3,5][failure]);
    assert!(t.clears.is_empty());
    let m=t.peer_mappings[0].as_ref().unwrap();
    assert!(m.pin.is_some() && m.state==Uncleared);
    if failure==0 || failure==1 {
        STAGE.store(0,SeqCst);
        t.withdraw_provider(29);
        assert_eq!(STAGE.load(SeqCst),0);
    }
    assert_eq!(t.ensure_tlb_clean(),Err(status::INVALID_STATE));
    assert!(t.tlb_rollback_pending);
    t.peer_mappings.clear();
    assert!(t.ensure_tlb_clean().is_ok());
 }
}
""")
print('provider withdrawal skips reused pages, gates DMA detach and retains pins PASS')
