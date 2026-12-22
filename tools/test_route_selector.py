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

# Compile the bridge query and transport policies with synthetic device IDs.
# Model a cached mailbox ID even on a native-only route.
bridge = r'''
#![allow(dead_code, unused_unsafe)]
struct NvStatus(u32);
impl NvStatus {const INVALID_ARGUMENT:Self=Self(31); const OK:Self=Self(0);}
mod nv_rs_core {pub mod uvm {pub mod status {
    pub const BUSY_RETRY:crate::NvStatus=crate::NvStatus(67);
}}}
struct LockGuard;
impl LockGuard {fn acquire()->Self{Self}}
struct NodeTryGuard;
impl NodeTryGuard {fn acquire()->Option<Self>{Some(Self)}}
const INVALID_PEER_ID:u32=u32::MAX;
#[derive(Debug,PartialEq,Eq)]
pub enum UvmLinkType {None,Pcie,NvLink2}
struct PeerLink {
    link_type:UvmLinkType,peer_id_a_to_b:u32,peer_id_b_to_a:u32,
    egm_peer_id_a_to_b:u32,egm_peer_id_b_to_a:u32,optimal_write_ce_a:u32,
    optimal_write_ce_b:u32,total_line_rate_mbps:u32,bar1_dma_addr:[u64;2],bar1_dma_size:[u64;2],
}
type UvmGpuP2PCapsParams=(UvmLinkType,u32,u32);
struct Iface;
fn iface_mut()->Iface{Iface}
impl Iface {
    fn device_hw_ids(&self,d:u64)->Option<(u32,u32)>{Some((d as u32,0))}
    fn get_p2p_caps(&self,_:u64,_:u64,l:PeerLink)->Result<UvmGpuP2PCapsParams,NvStatus>{
        Ok((l.link_type,l.peer_id_a_to_b,l.peer_id_b_to_a))
    }
}
mod rmapi_node {
    fn tu116_pair(a:u32,b:u32)->bool{a==0x2900 || b==0x2900}
    pub fn nvlink_link_count(a:u32,b:u32)->u32{u32::from(a+b==3)}
    pub fn pcie_p2p_allowed(a:u32,b:u32)->bool{a+b==7}
    pub fn p2p_peer_ids(_:u32,_:u32)->Option<(u8,u8)>{Some((2,3))}
''' + function('rmapi_node.rs', 'pub(crate) unsafe fn p2p_transport_allowed(') + '''
}
''' + function('uvm_interface_ffi.rs', 'pub unsafe extern "C" fn nv_rs_uvm_iface_get_p2p_caps(') + '''
fn main(){
    use UvmLinkType::*;
    for (a,b,link) in [(0x2800,0x2900,None),(0x2500,0x2900,None),
                              (1,2,NvLink2),(3,4,Pcie),(5,6,None)] {
        for (x,y) in [(a,b),(b,a)] {
            let raw=link!=None;
            assert_eq!(unsafe{rmapi_node::p2p_transport_allowed(x,y)},raw);
            let mut caps=(None,0,0);
            assert_eq!(unsafe{nv_rs_uvm_iface_get_p2p_caps(x.into(),y.into(),&mut caps)},0);
            assert_eq!(caps.0,link);
            assert_eq!((caps.1,caps.2),if raw{(2,3)}else{(INVALID_PEER_ID,INVALID_PEER_ID)});
        }
    }
}
'''
with tempfile.TemporaryDirectory() as t:
    exe = Path(t) / 'bridge'
    subprocess.run(['rustc', '--edition=2021', '-', '-o', exe], input=bridge, text=True, check=True)
    subprocess.run([exe], check=True)
print('bridge: native-only, denied, raw PCIe and NVLink capability queries PASS')
