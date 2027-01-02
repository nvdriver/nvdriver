"""CPU only. Compile SG5/SG6 production functions, inject replies at the RPC boundary."""
from pathlib import Path
import subprocess
import tempfile
from test_tu116_revoke import ROOT, function

route = 'gsp_route.rs'
objs = 'ga10x_objects.rs'
source = (ROOT / 'src/nvidia/kernel' / route).read_text()
latch = source.partition('// BEGIN peer channel evidence')[2].partition('// END peer channel evidence')[0]
# Use the actual NVOS00 dispatch through its group-return path. The native
# server accepts repeated frees of a missing object with status zero.
dispatch = source.split('0x29 if top.len() >= 16 => {', 1)[1].split('            if st != 0 {', 1)[0]
stop = (ROOT / 'src/nvidia/src/uvm/channel_stop.rs').read_text().split('#[cfg(test)]')[0]
body = r"""
mod ioctl { pub fn put32(p:&mut [u8],i:usize,v:u32){p[i..i+4].copy_from_slice(&v.to_le_bytes());} }
mod channel_stop {
""" + stop + r"""}
use channel_stop::ChannelStop;
mod alloc {
 const EINVAL:i32=-22;
 const EIO:i32=-5;
 const RM_ALLOC_HEADER_BYTES:usize=24;
 const SCRATCH_BYTES:usize=32;
 mod function {pub const GSP_RM_ALLOC:u32=1;}
 mod fw {
  pub use crate::fw::{rd32,wr32};
  pub fn copy(b:&mut [u8],p:&[u8]){b.copy_from_slice(p)}
 }
 pub struct Gpu{scratch:*mut u8, reply:Result<(u32,usize),(i32,bool)>}
 impl Gpu{
  fn scratch(&mut self,n:usize)->Result<&mut [u8],i32>{
   if n>SCRATCH_BYTES{return Err(EINVAL)}
   Ok(unsafe{core::slice::from_raw_parts_mut(self.scratch,n)})
  }
  fn rpc_reply(&self,n:usize)->&[u8]{
   assert_eq!(n,SCRATCH_BYTES);
   unsafe{core::slice::from_raw_parts(self.scratch,n)}
  }
  fn rpc_scratch_staged(&mut self,_:u32,_:usize)->Result<(u32,usize),(i32,bool)>{self.reply}
 """ + function('ga10x.rs','pub fn rm_alloc_staged(') + r"""}
 #[test] fn alloc_publication(){
  let mut scratch=[0u8;SCRATCH_BYTES];
  for (reply,want) in [
    (Err((-110,false)),Err((-110,false))),
    (Err((-110,true)),Err((-110,true))),
    (Ok((0,16)),Err((EIO,true))),
    (Ok((7,0)),Ok(7)),(Ok((0,24)),Ok(0))
  ]{
   let mut g=Gpu{scratch:scratch.as_mut_ptr(),reply};
   assert_eq!(g.rm_alloc_staged(1,2,3,4,&mut []),want);
   assert_eq!(g.rm_alloc_staged(1,2,3,4,&mut [0;16]),Err((EINVAL,false)));
  }
 }
}
mod ga10x_objects {
 pub fn reconcile_retained_handle(_:&mut crate::alloc::Gpu,_:u32,_:u32)->Result<(),i32>{Ok(())}
}
mod nv_rs_core {pub mod rmapi {pub mod status {
 pub struct Status(pub u32);
 pub const TIMEOUT:Status=Status(0x65);
}}}
""" + function('ga10x.rs','fn is_ga10x_ambiguous_staged(') + r"""
type Reply=Result<u32,i32>;
const FREE_PAYLOAD_BYTES:usize=16;
const SCRATCH_BYTES:usize=16;
const EINVAL:i32=-22;
const EIO:i32=-5;
mod function {pub const FREE:u32=1;}
mod fw {
 pub fn wr32(b:&mut [u8],i:usize,v:u32)->Result<(),()>{crate::ioctl::put32(b,i,v);Ok(())}
 pub fn rd32(b:&[u8],i:usize)->Result<u32,()>{Ok(u32::from_le_bytes(b.get(i..i+4).ok_or(())?.try_into().unwrap()))}
}
#[derive(Copy,Clone)] struct Chan{free_deferred:bool,stop_refused:bool,alloc_pending:bool,client:u32,peer_space_id:u64,handle:u32,tsg:u32,engine:u32}
impl Chan {""" + function(objs,'fn occupied(') + function(objs,'fn may_use_space(') + '}' + '#[derive(Clone,Copy)]' + function(objs,'enum PeerCheck') + r"""
struct Objects{chan:[Chan;1],tsg:[Chan;1]}
impl Objects {
 fn active_channels(&self)->&[Chan]{&self.chan}
""" + function(objs,'fn channel_slot(') + function(objs,'fn chan(') + r"""
 fn chan_tsg(&self,_:usize)->Option<usize>{None}
""" + function(objs,'fn client_has_channels(') + function(objs,'fn visit_client_spaces(') + function(objs,'fn has_peer_blocker(') + function(objs,'fn no_live_channels(') + function(objs,'fn tracks_channel(') + function(objs,'fn space_idle(') + r"""}
struct Golden{held:bool}
struct Ga10xGpu{golden_held:Golden,gpu_id:u32,objs:Objects,scratch:*mut u8,rpc:Result<(u32,usize),i32>,status:u32,published:bool,pci:u32,stop:Reply,evict:Reply}
impl Ga10xGpu {
 fn scratch(&mut self,_:usize)->Result<&mut [u8],i32>{let s=unsafe{std::slice::from_raw_parts_mut(self.scratch,16)};s.fill(0);Ok(s)}
 fn rpc_scratch_staged(&mut self,_:u32,_:usize)->Result<(u32,usize),(i32,bool)>{
  let object=unsafe{core::ptr::read_unaligned(self.scratch.add(8) as *const u32)};
  gsp_route::record_rpc(object);
  if matches!(self.rpc,Ok((_,16))){unsafe{std::ptr::copy_nonoverlapping(self.status.to_le_bytes().as_ptr(),self.scratch.add(12),4)}}self.rpc.map_err(|e|(e,self.published))}
 fn rm_control_staged(&self,_:u32,_:u32,cmd:u32,_:&mut[u8])->Result<u32,(i32,bool)>{
    let reply=if cmd==channel_stop::STOP_CHANNEL{self.stop}else{self.evict};
    reply.map_err(|e|(e,self.published))
 }
""" + function('ga10x.rs','fn rm_free(') + function('ga10x.rs','fn rm_free_staged(') + r"""}
mod ga10x_gsp {pub fn error(_:u32,_:&[u8],_:u64,_:u64,_:u64,_:u64){}}
mod ga10x {
 use super::*;
 pub static HELD:std::sync::atomic::AtomicBool=std::sync::atomic::AtomicBool::new(false);
 pub fn get(gpu_id:u32)->Option<Box<Ga10xGpu>>{
 let c=Chan{free_deferred:false,stop_refused:false,alloc_pending:false,client:1,peer_space_id:0,handle:0,tsg:0,engine:1};
 Some(Box::new(Ga10xGpu{golden_held:Golden{held:HELD.load(std::sync::atomic::Ordering::SeqCst)},gpu_id,objs:Objects{chan:[c],tsg:[c]},scratch:std::ptr::null_mut(),rpc:Ok((0,16)),status:0,published:true,pci:0,stop:Ok(0),evict:Ok(0)}))}
}
mod objs {
 use super::*;
 pub const ST_OBJECT_NOT_FOUND:u32=0x57;
 pub fn obj_free(g:&mut Ga10xGpu,_:u32,_:u32){g.objs.chan[0].handle=0;}
 pub fn retire_channels_host(_: &mut Ga10xGpu,client:u32,object:Option<u32>){
    assert_eq!((client,object),(1,Some(42)));gsp_route::record_rpc(103)
 }
}
static HELD_SPACES:std::sync::Mutex<Vec<(u32,u64)>>=std::sync::Mutex::new(Vec::new());
unsafe fn nv_rs_peer_hold_space(gpu:u32,space:u64){HELD_SPACES.lock().unwrap().push((gpu,space))}
mod gsp_route {
""" + "#[derive(Clone, Copy, Debug, PartialEq, Eq)]" + function("gsp_route.rs", "pub(crate) enum PeerRevoke") + r"""
 pub fn tu116_peer_revoke_status(_:u32)->PeerRevoke{PeerRevoke::Complete}
 mod device {
    use super::{PeerRevoke,peer_session_slot,Ordering,channel_uncertain};
    static CALLS:super::AtomicU64=super::AtomicU64::new(0);
    struct Mem{v3:bool}
    struct Gpu{gpu_id:u32,mem:Mem}
    mod ga10x{use super::*;pub fn get(gpu_id:u32)->Option<Gpu>{Some(Gpu{gpu_id,mem:Mem{v3:false}})}}
    impl Mem{fn tu116_peer_revoke(&self)->Result<(),(i32,bool)>{
        match CALLS.fetch_add(1,Ordering::SeqCst){0=>Err((-5,false)),1=>Err((-5,true)),_=>Ok(())}
    }}
""" + function(route,'pub(crate) fn tu116_peer_revoke_status(') + r"""
    #[test] fn submitted_revoke_is_never_replayed(){
        let gpu=0x2100;
        super::peer_session_published(gpu);
        assert_eq!(tu116_peer_revoke_status(gpu),PeerRevoke::BeforeSubmit);
        assert_eq!(tu116_peer_revoke_status(gpu),PeerRevoke::Blocked);
        assert_eq!(tu116_peer_revoke_status(gpu),PeerRevoke::Blocked);
        assert_eq!(CALLS.load(Ordering::SeqCst),2);
        super::peer_session_published(gpu);
        assert_eq!(tu116_peer_revoke_status(gpu),PeerRevoke::Complete);
    }
 }


 use super::*;
 use objs::ST_OBJECT_NOT_FOUND;
 const ST_NO_MEMORY:u32=7;
 const ST_BUSY_RETRY:u32=3;
 const ST_INVALID_OBJECT_HANDLE:u32=0x22;
 const ST_INVALID_STATE:u32=0x40;
 const ST_INVALID_CLIENT:u32=0x23;
 #[derive(Clone,Copy)]pub struct Mirror{pub owner:u64,pub gpu:u32,pub client:u32,pub parent:u32,pub object:u32,pub class:u32,pub used:bool,pub free_reply_lost:bool,pub firmware_absent:bool,pub detached_device:u32,pub retired:Option<u32>}
 fn add(_:Mirror)->bool{false}
 const CLASS_ROOT:u32=0;
 const EMPTY:Mirror=Mirror{owner:0,free_reply_lost:false,firmware_absent:false,detached_device:0,retired:None,used:false,client:0,parent:0,object:0,class:0,gpu:0};
 static mut ROWS:[Mirror;6]=[EMPTY;6];
 pub fn table()->&'static mut [Mirror;6]{unsafe{&mut *core::ptr::addr_of_mut!(ROWS)}}
 fn mirror_hi()->usize{6}
 fn clear_mirror_slot(i:usize){table()[i].used=false;}
 fn find_root(_:u32,_:u32)->Option<Mirror>{Some(EMPTY)}
 fn find_slot_matching(c:u32,h:u32,f:impl Fn(&Mirror)->bool)->Option<usize>{table().iter().position(|m|m.used&&m.client==c&&m.object==h&&f(m))}
 fn find_slot(c:u32,h:u32)->Option<usize>{table().iter().position(|m|m.used&&m.client==c&&m.object==h)}
 fn find(c:u32,h:u32)->Option<Mirror>{table().iter().find(|m|m.used&&m.client==c&&m.object==h).copied()}
 fn trace(_:&[u8],_:u32,_:u32,_:u32,_:u32){}
 mod nv_rs_core {
 pub mod rmapi {pub mod system {
 pub struct GpuTable(pub bool);
 impl GpuTable {pub fn native_teardown(&self,gpu:u32)->bool{
     self.0 && matches!(gpu,0x2800|0x2900)
 }}
 }}
 pub mod gpu_nice {pub struct GpuNiceTable; impl GpuNiceTable{pub fn remove_object(&self,_:u32,_:u32){}}}}
 fn drop_mirror_slot(nice:&mut nv_rs_core::gpu_nice::GpuNiceTable,g:Option<&mut Ga10xGpu>,release:bool,i:usize,client:u32,e:Mirror){
    clear_mirror_slot(i);
    if e.class==0xa06c || is_gsp_channel_class(e.class) || e.class==0x2080 {nice.remove_object(client,e.object)}
    if release {if let Some(g)=g {objs::obj_free(g,client,e.object)}}
 }
 pub fn drop_test_tree(g:Option<&mut Ga10xGpu>,gpu:u32,h:u32){let release=g.is_some();drop_subtree(&mut nv_rs_core::gpu_nice::GpuNiceTable,g,release,gpu,1,h)}
 struct Node{gpus:nv_rs_core::rmapi::system::GpuTable,gpu_nice:nv_rs_core::gpu_nice::GpuNiceTable}
 static CALLS:std::sync::Mutex<Vec<u32>>=std::sync::Mutex::new(Vec::new());
 pub fn record_rpc(object:u32){CALLS.lock().unwrap().push(object)}
 pub fn retry_native_drain(){record_rpc(0)}
 // Model the upstream single-object RPC. A successful group FREE also
 // sweeps its children through the real drop_subtree orphan check.
 type Staged=Result<u32,(i32,bool)>;
 static CHILD_REPLY:std::sync::Mutex<(u32,Staged)>=std::sync::Mutex::new((42,Ok(0)));
 fn rm_free_one(nice:&mut nv_rs_core::gpu_nice::GpuNiceTable,root:u32,parent:u32,object:u32,drop_on_failure:bool,retry:bool)->Option<Reply>{
    let m=find(root,object)?;
    assert_eq!(parent, m.parent);
    record_rpc(object);
    let (target,reply)=*CHILD_REPLY.lock().unwrap();
    let r=group_retry_result(m,retry,if object==target{reply}else{Ok(0)});
    if r==Ok(0)||drop_on_failure{
        let mut g=ga10x::get(m.gpu).unwrap();
        drop_subtree(nice,Some(&mut g),r==Ok(0),m.gpu,root,object);
    }
    Some(r)
 }
 pub fn group_close(gpu:u32,native:bool,reply:Reply,explicit:bool)->(Option<Reply>,Vec<u32>){
    let d=Mirror{used:true,gpu,client:1,parent:1,object:5,class:0x80,..EMPTY};
    let tsg=Mirror{parent:5,object:8,class:0xa06c,..d};
    let channel=Mirror{parent:8,object:42,class:0xc46f,..d};
    *table()=[d,tsg,channel,Mirror{object:43,..channel},Mirror{parent:5,object:44,..channel},
        Mirror{client:2,parent:8,object:45,..channel}];
    CALLS.lock().unwrap().clear();
    let target=if explicit{43}else{42};
    *CHILD_REPLY.lock().unwrap()=(target,reply.map_err(|e|(e,true)));
    let r=rm_free_object(&mut nv_rs_core::gpu_nice::GpuNiceTable,&nv_rs_core::rmapi::system::GpuTable(native),1,5,8,explicit,false);
    assert!(table()[0].used&&table()[4].used&&table()[5].used);
    if native&&reply!=Ok(0){
        assert!(table()[1].used&&table()[3].used);
        assert_eq!(table()[2].used,target==42);
    }
    else{assert!(!table()[1].used&&!table()[2].used&&!table()[3].used)}
    *table()=[EMPTY;6];
    (r,std::mem::take(&mut *CALLS.lock().unwrap()))
 }
 struct Server;
 impl Server{fn client_owner(&self,_:u32)->Option<u64>{Some(11)}}
 struct Classes;
 impl Classes{fn find(&self,_:u32,_:u32)->Option<()>{None}}
 struct FreeNode{server:Server,classes:Classes,gpus:nv_rs_core::rmapi::system::GpuTable,gpu_nice:nv_rs_core::gpu_nice::GpuNiceTable}
 fn clear_pre_unmapped_dma(){}
 fn rd(b:&[u8],i:usize)->u32{fw::rd32(b,i).unwrap()}
 use crate::ioctl::put32 as wr;
 #[allow(unused_variables)] // parent is read only by the non-group fallback
 fn post_group(top:&mut [u8],owner:u64){
    let node=&mut FreeNode{server:Server,classes:Classes,gpus:nv_rs_core::rmapi::system::GpuTable(true),gpu_nice:nv_rs_core::gpu_nice::GpuNiceTable};
 """ + dispatch + r"""
    panic!("native group bypassed NVOS00 dispatch");
 }
 fn free(owner:u64)->u32{
    let mut top=[0;16];
    wr(&mut top,0,1);
    wr(&mut top,4,0xdead); // NVOS00 ignores the supplied parent
    wr(&mut top,8,8);
    post_group(&mut top,owner);
    rd(&top,12)
 }
 pub fn check_retry(target:u32,reply:Staged,want:u32,last:Staged) {
    let tsg=Mirror{used:true,gpu:0x2800,client:1,parent:5,object:8,class:0xa06c,owner:11,free_reply_lost:false,firmware_absent:false,detached_device:0,retired:None};
    *table()=[tsg,Mirror{parent:8,object:42,class:0xc46f,..tsg},Mirror{parent:1,object:5,class:0x80,..tsg},EMPTY,EMPTY,EMPTY];
    CALLS.lock().unwrap().clear();
    *CHILD_REPLY.lock().unwrap()=(target,reply);
    assert_eq!(free(11),want);
    if want==0 {
        assert_eq!(*CALLS.lock().unwrap(),vec![42,8]);
        assert!(!table()[0].used&&!table()[1].used);
        CALLS.lock().unwrap().clear();
        return;
    }
    assert!(table()[0].used);
    assert_eq!(table()[1].used,target==42);
    assert_eq!(table()[usize::from(target==42)].free_reply_lost,matches!(reply,Err((_,true))|Ok(0x65)));
    assert_eq!(free(12),ST_INVALID_OBJECT_HANDLE);
    *CHILD_REPLY.lock().unwrap()=(target,last);
    let unsent=reply==Err((-110,false));
    if unsent && target==8 {
        assert_eq!(free(11),objs::ST_OBJECT_NOT_FOUND);
        assert!(table()[0].used && !table()[0].free_reply_lost);
        assert!(!table()[1].used);
        *table()=[EMPTY;6];
        CALLS.lock().unwrap().clear();
        return;
    }
    assert_eq!(free(11),0);
    let calls=if target==8 {vec![42,0,8,8]} else if unsent {
        // The first sent child FREE reports absence. Only the group can confirm.
        vec![42,42,8]
    } else {vec![42,42,0,8]};
    assert_eq!(*CALLS.lock().unwrap(),calls);
    assert!(!table()[0].used&&!table()[1].used);
    CALLS.lock().unwrap().clear();
 }
""" + function(route,'fn mark_free_reply_lost(') + function(route,'fn group_retry_result(') + function(route,'fn explicit_native_group_free(') + function(route,'fn status(') + function(route,'fn native_channel_free(') + function(route,'fn rm_free_object(') + r"""
 // Record upstream CUDA limit cleanup on both sides of the device FREE.
 fn disable_cuda_limit_for_teardown(g:&mut Ga10xGpu,gpu:u32,client:u32,dev:Option<u32>){
    assert_eq!((gpu,client,dev),(g.gpu_id,1,Some(5)));record_rpc(101)
 }
 fn stash_pending_cuda_limit_disables(g:&mut Ga10xGpu,gpu:u32,client:u32,dev:Option<u32>){
    assert_eq!((gpu,client,dev),(g.gpu_id,1,Some(5)));record_rpc(102)
 }
 pub fn device_close(g:&mut Ga10xGpu, native:bool, refuse_first:bool)->Vec<u32>{
    let mut node=Node{gpus:nv_rs_core::rmapi::system::GpuTable(native),gpu_nice:nv_rs_core::gpu_nice::GpuNiceTable};
    let detached_device=if node.gpus.native_teardown(g.gpu_id){5}else{0};
    let d=Mirror{owner:0,used:true,gpu:g.gpu_id,client:1,parent:1,object:5,class:0x80,free_reply_lost:false,firmware_absent:false,detached_device,retired:None};
    table()[0]=d;
    table()[1]=Mirror{parent:5,object:42,class:0xc46f,..d};
    CALLS.lock().unwrap().clear();
    if refuse_first {
        g.status=5;
        release_detached_device(&mut node,g,d);
        assert_eq!(std::mem::take(&mut *CALLS.lock().unwrap()),vec![42,101,103]);
        assert!(table()[0].used&&table()[1].used);
        assert!(channel_evidence_intact(g.gpu_id));
        // Removing the other GPU cannot waive this channel's acknowledgement.
        node.gpus=nv_rs_core::rmapi::system::GpuTable(false);
        g.status=0;
    }
    release_detached_device(&mut node,g,d);
    assert!(!table()[0].used&&!table()[1].used);
    std::mem::take(&mut *CALLS.lock().unwrap())
 }
 pub fn close_channels(g:&mut Ga10xGpu)->bool {
   let before=table().iter().filter(|m|m.used).count();
   assert!(close_native_channels(&mut nv_rs_core::gpu_nice::GpuNiceTable,g,1,None));
   table().iter().filter(|m|m.used).count()<before
 }
""" + function('gsp_retire.rs','fn pending_root_free_confirmed(') + function(route,'fn free_retryable(') + function(route,'fn release_detached_device(') + function(route,'fn close_native_channels(') + function(route,'fn err(') + latch + r"""
 fn clear_pending_root_for(_:u32,_:u32){}
 fn mirrors()->&'static [Mirror;6]{table()}
 fn mirrors_of(c:u32,h:u32)->impl Iterator<Item=(usize,Mirror)> {
    table().iter().copied().enumerate().filter(move |(_,m)|m.used&&m.client==c&&m.object==h)
 }
 const MAX_SUBTREE_DEPTH:usize=16;
 """ + function(route,'fn depth_below(') + function(route,'fn each_deepest_first(') + function(route,'fn drop_tree(') + function(route,'fn drop_subtree(') + 'pub ' + function(route,'fn drop_client(') + 'pub ' + function(route,'fn note_bulk_free(') + 'pub ' + function(route,'fn retire_client_mirrors(') + function(route,'fn is_gsp_channel_class(') + function(route,'pub(crate) fn peer_evidence_ready(') + function(route,'pub(crate) fn peer_evidence_ready_for(') + function(route,'pub(crate) fn peer_channels_gone(') + function(route,'pub(crate) fn peer_space_idle(') + 'pub ' + function(route,'fn record(') + 'pub ' + function(objs,'fn rm_free_confirmed(') + r"""}
unsafe fn nv_rs_peer_drainable(_:usize)->bool{true}
unsafe fn nv_rs_peer_read_status(_:usize)->i32{0}
mod rmapi_node {pub fn tu116_pair(_:u32,_:u32)->bool{true} pub unsafe fn flush_one_gpu_tlb(_:u32,_:u64)->bool{true}}
#[derive(PartialEq)] enum PeerLeaseState{Mapped,Retired}
struct Pin{gpu:u32} struct Lease{state:PeerLeaseState,owner:usize,pin:Option<Pin>,requester_session:u64,owner_session:u64}
struct Tree{peer_fence_retries:u8,gpu_id:u32,rm_space_id:u64,root_phys:u64,peer_mappings:Vec<Option<Lease>>}
""" + function(objs,'fn stop_channel(') + '#[derive(Clone,Copy,Debug,Eq,PartialEq)]' + function('uvm_node.rs','enum PeerBlocker') + function('uvm_node.rs','fn peer_read_drain(') + 'impl Tree {' + function('uvm_node.rs','fn drain_peer_batch(') + function('uvm_node.rs','fn detached_drain(') + r"""}
fn drain(a:u32,b:Option<u32>)->bool{Tree{peer_fence_retries:0,gpu_id:a,rm_space_id:1,root_phys:1,peer_mappings:b.map(|gpu|Some(Lease{state:PeerLeaseState::Mapped,owner:1,pin:Some(Pin{gpu}),requester_session:gsp_route::peer_session(a),owner_session:gsp_route::peer_session(gpu)})).into_iter().collect()}.detached_drain().is_ok()}
fn check(g:u32,good:bool){
 assert!(drain(101,Some(102)));
 assert_eq!(drain(g,Some(101)),good,"requester {g}");
 assert_eq!(drain(101,Some(g)),good,"owner {g}");
 assert_eq!(drain(g,None),good,"local {g}");
}
#[test] fn early_group_before_device(){
 // Exercise both the high-priority pre-free pass and an explicit group FREE.
 for explicit in [false,true] {
    let (reply,calls)=gsp_route::group_close(0x2900,true,Ok(0),explicit);
    assert_eq!(reply,Some(Ok(0)));
    assert_eq!(calls,vec![42,0,43,8]);
    check(0x2900,true);
 }
 let (reply,calls)=gsp_route::group_close(0x2900,true,Ok(0x65),false);
 assert_eq!((reply,calls),(Some(Ok(0x65)),vec![42]));
 check(0x2900,false);
 gsp_route::peer_session_published(0x2900);
 let (reply,calls)=gsp_route::group_close(0x2900,true,Err(-110),false);
 assert_eq!((reply,calls),(Some(Err(-110)),vec![42]));
 check(0x2900,false);
 let (reply,calls)=gsp_route::group_close(0x2800,true,Ok(5),true);
 assert_eq!((reply,calls),(Some(Ok(5)),vec![42,0,43]));
 check(0x2800,true);
 let (reply,calls)=gsp_route::group_close(0x2700,true,Ok(0),false);
 assert_eq!((reply,calls),(Some(Ok(0)),vec![8]));
 check(0x2700,false);
 gsp_route::check_retry(42,Err((-110,true)),0x40,Ok(0));
 gsp_route::check_retry(42,Ok(5),5,Ok(0));
 check(0x2800,true);
 for target in [42,8] {
    gsp_route::check_retry(target,Ok(0x65),0x65,Ok(objs::ST_OBJECT_NOT_FOUND));
    for published in [false,true] {
        gsp_route::check_retry(target,Err((-110,published)),0x40,Ok(objs::ST_OBJECT_NOT_FOUND));
    }
    let status=if target==42 {0} else {objs::ST_OBJECT_NOT_FOUND};
    gsp_route::check_retry(target,Ok(objs::ST_OBJECT_NOT_FOUND),status,Ok(0));
 }
 check(0x2800,false);
}
#[test] fn closing_native_client(){
 for (id,rpc,status,success) in [(41,Ok((0,16)),0,true),(42,Err(-110),0,false),
     (43,Ok((0,16)),5,false),(44,Ok((0,15)),0,false),(45,Ok((7,16)),0,false),(46,Err(-110),0,false),(47,Ok((0,16)),0x65,false)] {
    let mut buf=[0u8;16]; let mut g=ga10x::get(id).unwrap();
    g.scratch=buf.as_mut_ptr();g.rpc=rpc;g.status=status;g.published=id!=46;
    let m=gsp_route::Mirror{owner:0,client:1,parent:1,object:42,gpu:id,class:0xc46f,used:true,free_reply_lost:false,firmware_absent:false,detached_device:0,retired:None};
    g.objs.chan[0].handle=42;
    gsp_route::table()[0]=m;
    gsp_route::table()[1]=gsp_route::Mirror{client:2,parent:2,object:43,..m};
    assert_eq!(gsp_route::close_channels(&mut g),success);
    assert_eq!(g.objs.no_live_channels(),success);
    assert_eq!(gsp_route::table()[0].used,!success);
    assert_eq!(gsp_route::table()[0].free_reply_lost,matches!(id,42|44|47));
    assert!(!gsp_route::table()[1].free_reply_lost);
    assert!(gsp_route::table()[1].used);
    assert_eq!(u32::from_le_bytes(buf[8..12].try_into().unwrap()),42);
    // A later bulk client FREE is never evidence for a failed individual FREE.
    gsp_route::drop_client(id,1);gsp_route::table()[1].used=false;
    check(id,success);
    assert!(!gsp_route::close_channels(&mut g));
 }
}
#[test] fn retry_device_after_refusal(){
 let gpu=0x2800;
 gsp_route::peer_session_published(gpu);
 let mut buf=[0u8;16];let mut g=ga10x::get(gpu).unwrap();
 g.scratch=buf.as_mut_ptr();g.objs.chan[0].handle=42;
 assert_eq!(gsp_route::device_close(&mut g,true,true),vec![42,101,5,102]);
 check(gpu,true);
}
#[test] fn device_before_client(){
 for (id,on,rpc,expected,good) in [(0x2800,true,Ok((0,16)),vec![42,101,5,102],true),
        (0x2900,true,Ok((0,15)),vec![42,101,5,102],false),
        (0x2700,true,Ok((0,16)),vec![101,5,102],false),
        (0x2800,false,Ok((0,16)),vec![101,5,102],false)] {
    let mut buf=[0u8;16];let mut g=ga10x::get(id).unwrap();
    g.scratch=buf.as_mut_ptr();g.rpc=rpc;g.objs.chan[0].handle=42;
    assert_eq!(gsp_route::device_close(&mut g,on,false),expected);
    assert!(!gsp_route::close_channels(&mut g));
    check(id,good);
 }
}
#[test] fn group_opt_out(){
 let (reply,calls)=gsp_route::group_close(0x2900,false,Ok(0),false);
 assert_eq!((reply,calls),(Some(Ok(0)),vec![8]));
 check(0x2900,false);
}
#[test] fn successor_does_not_authorize_old_dma(){
 let gpu=0x2500;
 let mut old=Tree{peer_fence_retries:0,gpu_id:gpu,rm_space_id:1,root_phys:1,peer_mappings:vec![Some(Lease{
  state:PeerLeaseState::Mapped,owner:1,pin:Some(Pin{gpu:102}),requester_session:gsp_route::peer_session(gpu),owner_session:0})]};
 gsp_route::channel_uncertain(gpu);
 assert!(!old.detached_drain().is_ok());
 gsp_route::peer_session_published(gpu);
 assert!(drain(gpu,Some(102)));
 assert!(!old.detached_drain().is_ok());
}
#[test] fn confirmed_bulk_isolates_previous_work(){
 let gpu=0x2600;
 gsp_route::peer_session_published(gpu);
 let original=gsp_route::peer_session(gpu);
 assert!(!gsp_route::peer_requester_matches(gpu,0));
 let mut old=Tree{peer_fence_retries:0,gpu_id:101,rm_space_id:1,root_phys:1,peer_mappings:vec![Some(Lease{
  state:PeerLeaseState::Mapped,owner:1,pin:Some(Pin{gpu}),requester_session:0,owner_session:gsp_route::peer_session(gpu)})]};
 assert!(old.detached_drain().is_ok());
 let channel=gsp_route::Mirror{owner:0,client:1,parent:1,object:42,gpu,class:0xc46f,used:true,free_reply_lost:false,firmware_absent:false,detached_device:0,retired:None};
 gsp_route::table()[0]=channel;
 let mut g=ga10x::get(gpu).unwrap();
 g.objs.chan[0].handle=42;
 g.objs.chan[0].peer_space_id=7;
 for r in [Err((-110,false)), Ok(5)] {
    assert!(!gsp_route::note_bulk_free(&g,1,true,r));
    assert!(gsp_route::channel_evidence_intact(gpu));
    assert!(HELD_SPACES.lock().unwrap().is_empty());
 }
 assert!(gsp_route::note_bulk_free(&g,1,true,Ok(0)));
 assert_eq!(std::mem::take(&mut *HELD_SPACES.lock().unwrap()),vec![(gpu,7)]);
 gsp_route::retire_client_mirrors(gpu,1,true);
 assert!(old.detached_drain().is_ok());
 assert!(drain(101,Some(gpu)) && drain(gpu,Some(101)));
 assert_eq!(gsp_route::peer_session(gpu),original);
 assert!(gsp_route::peer_requester_matches(gpu,original));
 assert!(!gsp_route::peer_requester_matches(gpu,original+1));
 gsp_route::peer_session_published(gpu);
 assert!(!gsp_route::peer_requester_matches(gpu,original));
 assert!(old.detached_drain().is_err());
 // A channel without a matching local record cannot be scoped.
 g.objs.chan[0].handle=0;
 gsp_route::table()[0]=channel;
 assert!(gsp_route::note_bulk_free(&g,1,true,Ok(0)));
 assert_eq!(std::mem::take(&mut *HELD_SPACES.lock().unwrap()),vec![(gpu,0)]);
 for r in [Err((-110,true)),Ok(0x65),Ok(0x57),Ok(0x23)] {
    assert!(!gsp_route::note_bulk_free(&g,1,true,r));
    assert!(!gsp_route::note_bulk_free(&g,1,true,Ok(0)));
    gsp_route::retire_client_mirrors(gpu,1,true);
    check(gpu,false);
    gsp_route::peer_session_published(gpu);
    gsp_route::table()[0]=channel;
 }
 gsp_route::table()[0]=gsp_route::Mirror{free_reply_lost:true,..channel};
 assert!(!gsp_route::note_bulk_free(&g,1,true,Ok(0)));
 gsp_route::retire_client_mirrors(gpu,1,true);
 check(gpu,false);
}
#[test] fn golden_retry(){
 assert!(gsp_route::rm_free_confirmed(Ok(0x57)));
 assert!(!gsp_route::rm_free_confirmed(Err(-5)));
 assert!(!gsp_route::rm_free_confirmed(Ok(0x22)));
 use std::sync::atomic::Ordering::SeqCst;
 ga10x::HELD.store(true,SeqCst);
 assert!(!gsp_route::peer_evidence_ready(88));
 ga10x::HELD.store(false,SeqCst);
 assert!(gsp_route::peer_evidence_ready(88));
 gsp_route::channel_uncertain(89);
 assert!(!gsp_route::peer_evidence_ready(89));
}
#[test] fn unrelated_space(){
 let mut g=ga10x::get(97).unwrap();
 let c=&mut g.objs.chan[0];c.handle=42;c.client=3;c.peer_space_id=7;
 assert!(!g.objs.space_idle(7));
 assert!(g.objs.space_idle(8));
 assert!(g.objs.tracks_channel(3,42));
 assert!(!g.objs.tracks_channel(4,42));
 g.objs.chan[0].peer_space_id=0;
 assert!(!g.objs.space_idle(8));
}
#[test] fn disappear(){
 for id in 21..=25 {
 let mut g=ga10x::get(id).unwrap();
 let m=gsp_route::Mirror{owner:0,client:1,parent:1,object:42,gpu:id,class:0xc46f,used:true,free_reply_lost:false,firmware_absent:false,detached_device:0,retired:None};
 gsp_route::table()[0]=m;
 assert!(!drain(101,Some(id)),"mirror without Chan");
 match id {
  21=>gsp_route::drop_test_tree(Some(&mut g),id,42),
  22=>gsp_route::drop_test_tree(None,id,42),
  23=>gsp_route::drop_client(id,1),
  _=>{gsp_route::table()[0].parent=2;
      gsp_route::table()[1]=gsp_route::Mirror{object:2,class:0xa06c,..m};
      gsp_route::drop_test_tree(if id==24{Some(&mut g)}else{None},id,2);}
 }
 assert!(!gsp_route::table()[0].used);check(id,id==21);
 }}
#[test] fn rollback(){
 for (id,rpc,status,good) in [(1,Ok((0,16)),0,true),(2,Err(-110),0,false),(3,Ok((0,16)),7,false),(4,Ok((1,16)),0,false),(5,Ok((0,12)),0,false)]{
 let mut buf=[0u8;16];let mut g=ga10x::get(id).unwrap();g.scratch=buf.as_mut_ptr();g.rpc=rpc;g.status=status;g.objs.chan[0].handle=42;
 let m=gsp_route::Mirror{owner:0,client:1,parent:2,object:42,gpu:id,class:0xc46f,used:true,free_reply_lost:false,firmware_absent:false,detached_device:0,retired:None};
 assert!(gsp_route::record(&mut g,m).is_err());
 assert_eq!(g.objs.no_live_channels(),good,"local release {id}");
 g.rpc=Ok((0,16));g.status=0;assert!(gsp_route::record(&mut g,m).is_err());check(id,good);
 }}
#[test] fn short_free(){let mut buf=[0u8;16];let mut g=ga10x::get(9).unwrap();g.scratch=buf.as_mut_ptr();g.rpc=Ok((0,15));
 assert_eq!(g.rm_free_staged(1,2,3),Err((EIO,true)));
 assert_eq!(g.rm_free(1,2,3),Err(EIO));
 g.rpc=Err(-110);
 for published in [false,true] {
    g.published=published;
    assert_eq!(g.rm_free_staged(1,2,3),Err((-110,published)));
    assert_eq!(g.rm_free(1,2,3),Err(-110));
 }
}
#[test] fn missing_evict(){
 let mut g=ga10x::get(31).unwrap();g.objs.chan[0].handle=42;
 let _=stop_channel(&mut g,1,0,42,false);check(31,false);
 let mut ce=ga10x::get(32).unwrap();ce.objs.chan[0].handle=42;ce.objs.chan[0].engine=2;
 let _=stop_channel(&mut ce,1,0,42,false);check(32,true);
}
#[test] fn unsent_controls_only_block_the_channel_until_retry(){
 for (id,s,e) in [(201,Err(-110),Ok(0)),(202,Ok(0),Err(-110)),(203,Err(-110),Err(-110))] {
    let mut g=ga10x::get(id).unwrap();
    g.objs.chan[0].handle=42;
    g.stop=s;g.evict=e;g.published=false;
    let outcome=stop_channel(&mut g,1,2,42,false);
    if s.is_err(){assert_eq!(outcome,ChannelStop::Unconfirmed);}
    assert!(g.objs.has_peer_blocker(PeerCheck::Drain));
    assert!(gsp_route::channel_evidence_intact(id));
    g.objs.chan[0].peer_space_id=7;
    assert!(g.objs.has_peer_blocker(PeerCheck::MapRequester(7)));
    assert!(!g.objs.has_peer_blocker(PeerCheck::MapRequester(8)));
    assert!(!g.objs.has_peer_blocker(PeerCheck::MapOwner));
    g.stop=Ok(0);g.evict=Ok(0);g.published=true;
    assert_eq!(stop_channel(&mut g,1,2,42,false),ChannelStop::Stopped);
    assert!(!g.objs.has_peer_blocker(PeerCheck::Drain));
    check(id,true);
 }
}
#[test] fn stops(){
 for (id,s,e,good) in [(11,Ok(0),Ok(0),true),(12,Err(-110),Ok(0),false),(13,Ok(9),Ok(0),false),(14,Ok(0),Err(-110),false),(15,Ok(0),Ok(8),false),(16,Err(-110),Err(-110),false),(17,Ok(0),Ok(0),false),(18,Ok(0x65),Ok(0),false),(19,Ok(0),Ok(0x65),false)]{
 let mut g=ga10x::get(id).unwrap();g.stop=s;g.evict=e;if id!=17{g.objs.chan[0].handle=42;}
 let outcome=stop_channel(&mut g,1,2,42,false);
 if id==17 {assert!(outcome==ChannelStop::Unconfirmed);}
 if matches!(id,13|15){
    assert!(g.objs.has_peer_blocker(PeerCheck::Drain));
    g.stop=Ok(0);g.evict=Ok(0);
    let _=stop_channel(&mut g,1,2,42,false);
    assert!(!g.objs.has_peer_blocker(PeerCheck::Drain));
    check(id,true);
 } else {
    g.objs.chan[0].handle=0;check(id,good);
 }
 }}
"""
with tempfile.TemporaryDirectory() as d:
    path = Path(d) / 'channel.rs'
    path.write_text(body)
    subprocess.run(['rustc','--edition=2021','--test','-Adead_code',str(path),'-o',d+'/test'],check=True)
    subprocess.run([d+'/test','--test-threads=1','--skip','early_group_before_device'],check=True)
    subprocess.run([d+'/test','--exact','early_group_before_device'],check=True)
    if latch:
        # Use a new process for the terminal evidence table overflow test.
        path.write_text(body + """
#[test] fn exhaustion(){
 for id in (0..31).chain([u32::MAX]) {
  for _ in 0..3 {gsp_route::channel_uncertain(id);}
  check(id,false);
 }
 gsp_route::channel_uncertain(500);
 assert!(!drain(101,Some(102)));
}
""")
        subprocess.run(['rustc','--edition=2021','--test','-Adead_code',str(path),'-o',d+'/test'],check=True)
        subprocess.run([d+'/test','--exact','exhaustion'],check=True)
