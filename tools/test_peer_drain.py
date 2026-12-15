from test_tu116_revoke import function
from pathlib import Path
import subprocess,tempfile

def check(body):
    with tempfile.TemporaryDirectory() as d:
        f=Path(d)/'check.rs';f.write_text(body)
        subprocess.run(['rustc','-Adead_code','--edition=2021',str(f),'-o',d+'/check'],check=True)
        subprocess.run([d+'/check'],check=True)

retire=function('uvm_node.rs','fn retire_peer_range(')
check("""
#[derive(PartialEq,Eq,Clone,Copy,Debug)]
enum PeerLeaseState {Prepared,Mapped,Retired}
struct Win {bytes:u64}
struct Mapping {va:u64,window:Win,state:PeerLeaseState,remaining:usize,retired:Vec<usize>}
impl Mapping {
 fn overlap(&self,b:u64,e:u64)->std::ops::Range<u64>{b.max(self.va)..e.min(self.va+self.window.bytes)}
 fn release(&mut self,_:usize){panic!("premature DMA release after TLB only")}
}
const PAGE_4K:u64=4096;
fn retire_peer_pages(words:&mut[usize],pages:std::ops::Range<usize>)->usize{
 let before=words[0].count_ones();for i in pages{words[0]|=1<<i;}(words[0].count_ones()-before) as usize
}
struct Tree{peer_mappings:Vec<Option<Mapping>>,dev:usize}
impl Tree {"""+retire+"""}
fn main(){
 for partial in [false,true] {
 let mut t=Tree{peer_mappings:vec![Some(Mapping{va:4096,window:Win{bytes:8192},state:PeerLeaseState::Mapped,remaining:2,retired:vec![0]})],dev:1};
 if partial {t.retire_peer_range(4096,8192);t.retire_peer_range(4096,8192);
 assert_eq!(t.peer_mappings[0].as_ref().unwrap().remaining,1);t.retire_peer_range(8192,12288);}
 else {t.retire_peer_range(4096,12288);}
 assert_eq!(t.peer_mappings[0].as_ref().unwrap().state,PeerLeaseState::Retired);
 }
}
""")
print('full/partial retirement holds backing PASS')
f=function('uvm_node.rs','fn peer_read_drain(')
check(f+"""
fn main(){
 for fail in 0..=6 {
  let mut count=0;
  let good=peer_read_drain(|step|{assert_eq!(step,count);count+=1;step!=fail});
  assert_eq!(good,fail==6);assert_eq!(count,(fail+1).min(6));
 }
}
""")
print('endpoint, channel, invalidate, transaction and final validation failures PASS')
drain=function('uvm_node.rs','fn detached_drain(')
check("""
use std::sync::atomic::{AtomicU32,Ordering};
static FAIL:AtomicU32=AtomicU32::new(0);
static VALID:AtomicU32=AtomicU32::new(0);
fn bad(n:u32)->bool{FAIL.load(Ordering::SeqCst)==n}
unsafe fn nv_rs_peer_valid(_:usize)->bool{!bad(if VALID.fetch_add(1,Ordering::SeqCst)==0 {1}else{6})}
unsafe fn nv_rs_peer_reads_complete(_:usize)->bool{!bad(5)}
mod rmapi_node {pub unsafe fn flush_one_gpu_tlb(_:u32,_:u64)->bool{panic!("plain invalidate on peer path")}}
mod gsp_route {pub fn tu116_peer_revoke(g:u32)->bool{assert_eq!(g,2);!super::bad(4)} pub fn channel_evidence_intact(_:u32)->bool{true} pub fn peer_channels_gone(g:u32)->bool{!super::bad(g)}}
struct Pin {gpu:u32}
struct Lease {owner:usize,pin:Option<Pin>}
struct Tree {gpu_id:u32,root_phys:u64,peer_mappings:Vec<Option<Lease>>}
"""+f+"impl Tree {"+drain+"""}
fn main(){
 let mut t=Tree{gpu_id:2,root_phys:4096,peer_mappings:vec![Some(Lease{owner:1,pin:Some(Pin{gpu:3})})]};
 for fault in 0..=6 {FAIL.store(fault,Ordering::SeqCst);VALID.store(0,Ordering::SeqCst);assert_eq!(t.detached_drain(),fault==0);}
 FAIL.store(0,Ordering::SeqCst);t.peer_mappings[0].as_mut().unwrap().pin=None;assert!(!t.detached_drain());
}
""")
print('production drain: missing pin and six failure points PASS')
destroy=function('uvm_node.rs','fn destroy_detached(')
check("""
use std::sync::atomic::{AtomicBool,Ordering};
static NATIVE:AtomicBool=AtomicBool::new(false);
fn native_bar1_enabled()->bool {NATIVE.load(Ordering::SeqCst)}
static LOCKED:AtomicBool=AtomicBool::new(false);
unsafe fn nv_rs_peer_retire_begin(owner:usize)->bool{if owner==0{return false} assert!(!LOCKED.swap(true,Ordering::SeqCst));true}
unsafe fn nv_rs_peer_valid(owner:usize)->bool{assert!(LOCKED.load(Ordering::SeqCst)); owner!=0}
unsafe fn nv_rs_peer_retire_end(){assert!(LOCKED.swap(false,Ordering::SeqCst))}
struct Lease{owner:usize}
struct SemaphorePoolTable;
struct Tree{peer_mappings:Vec<Option<Lease>>,drain:bool,destroyed:bool}
impl Tree{
 fn detached_drain(&self)->bool{self.drain}
 fn destroy(&mut self,_:&mut SemaphorePoolTable){assert!(LOCKED.load(Ordering::SeqCst));assert!(!self.destroyed);self.destroyed=true;}
"""+destroy+"""}
fn main(){
 for (owners,ok) in [(vec![1,2,3,4,5],true),(vec![1,2,0],false),(vec![1,2,2],false),(vec![1,2,3,4,5,6],false)] {
 let mut t=Tree{peer_mappings:owners.into_iter().map(|owner|Some(Lease{owner})).collect(),drain:true,destroyed:false};
 assert_eq!(t.destroy_detached(&mut SemaphorePoolTable),ok);assert_eq!(t.destroyed,ok);assert!(!LOCKED.load(Ordering::SeqCst));
 }
 NATIVE.store(true,Ordering::SeqCst);
 for n in [6,1024,1025] {
    let mut t=Tree{peer_mappings:(1..=n).map(|owner|Some(Lease{owner})).collect(),drain:true,destroyed:false};
    assert_eq!(t.destroy_detached(&mut SemaphorePoolTable),n<=1024);assert_eq!(t.destroyed,n<=1024);assert!(!LOCKED.load(Ordering::SeqCst));
 }
 for (drain,owner,extra,ok) in [(false,1,false,false),(true,0,false,false),(true,1,true,false),(true,1,false,true)] {
 let mut t=Tree{peer_mappings:vec![Some(Lease{owner}),extra.then_some(Lease{owner})],drain,destroyed:false};
 assert_eq!(t.destroy_detached(&mut SemaphorePoolTable),ok);assert_eq!(t.destroyed,ok);assert!(!LOCKED.load(Ordering::SeqCst));
 }
}
""")
print('endpoint removal race, duplicate lease and locked teardown PASS')
