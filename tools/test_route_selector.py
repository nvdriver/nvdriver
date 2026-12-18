from test_tu116_revoke import function
from pathlib import Path
import subprocess,tempfile
selector = r'''
use std::ptr;
use std::sync::atomic::{AtomicU32,Ordering};
static CALLS:AtomicU32=AtomicU32::new(0);
static BUSY:AtomicU32=AtomicU32::new(0);
const PAGE_4K:u64=4096;
unsafe fn nv_rs_probe_stage(_:u32,_:u32,_:u64){}
struct RmUserObject;
#[derive(Clone,Copy,PartialEq)]enum TreeHold{Normal,Kept}
#[derive(Clone,Copy)]struct SysmemPageTree{active:bool,owner:usize,token:u64,gpu_id:u32,rm_space_id:u64,dev:*mut u8,v3:bool,hold:TreeHold,pdb_detached:bool}
static mut CURRENT_UVM_FILE:usize=7;
static mut PAGE_TREES:Vec<SysmemPageTree>=Vec::new();
mod rmapi_node{pub fn external_identity(_:u32,h:u32)->Option<(u64,u32)>{Some((h as u64,h))}}
mod gsp_route{pub fn peer_channels_gone(g:u32)->bool{g!=super::BUSY.load(super::Ordering::SeqCst)}}
fn probe_owned_page(t:&SysmemPageTree,_:&RmUserObject,g:u32,o:u64){assert_eq!(t.gpu_id^g,0x300);assert_eq!(o,4096);CALLS.fetch_add(1,Ordering::SeqCst);}
'''+function('uvm_node.rs','fn probe_local_allocation(')+r'''
fn main(){
 let tree=|g:u32|SysmemPageTree{active:true,owner:7,token:g as u64,gpu_id:g,rm_space_id:g as u64,dev:ptr::dangling_mut(),v3:false,hold:TreeHold::Normal,pdb_detached:false};
 for (a,b) in [(0x2500,0x2600),(0x2600,0x2500)]{
  for n in 0..=17 {
   let mut x=tree(a);let mut y=tree(b);let mut off=4096;let mut len=4096;
   BUSY.store(0,Ordering::SeqCst);CALLS.store(0,Ordering::SeqCst);
   match n {1=>x.owner=8,2=>y.owner=8,3=>x.rm_space_id=0,4=>y.rm_space_id=9,5=>x.hold=TreeHold::Kept,
    6=>y.pdb_detached=true,7=>y.dev=ptr::null_mut(),8=>x.active=false,9=>y.v3=true,
    10=>BUSY.store(a,Ordering::SeqCst),11=>BUSY.store(b,Ordering::SeqCst),12=>off=1,13=>len=0,
    14=>off=u64::MAX-4095,15=>len=8192,16=>y=tree(0x2100),_=>()}
   unsafe {PAGE_TREES=if n==17 {vec![x,y,y]} else {vec![x,y]}};
   probe_local_allocation(a as u64,&RmUserObject,a,off,len,8192);
   assert_eq!(CALLS.load(Ordering::SeqCst),u32::from(n==0),"case {n}");
  }
 }
}
'''
with tempfile.TemporaryDirectory() as t:
 exe=Path(t)/'check'
 subprocess.run(['rustc','--edition=2021','-','-o',exe],input=selector,text=True,check=True)
 subprocess.run([exe],check=True)
print('selector: both directions, foreign file, aliases, range, channel, detached tree PASS')
