from test_tu116_revoke import function,ROOT
from pathlib import Path
import subprocess,tempfile
pin=function('rmapi_node.rs','unsafe fn pin_peer_extent<')
release=function('rmapi_node.rs','unsafe fn release_peer_pin(')
unpin=function('rmapi_node.rs','pub unsafe extern "C" fn nv_rs_rmapi_dmabuf_unpin(')
src=r"""
use core::ptr;
use nv_rs_core::rmapi::channel::NoEngine;
use nv_rs_core::rmapi::memory::{Table,Object,Backing};
static mut LIVE_ENGINES:NoEngine=NoEngine;
use nv_rs_core::rmapi::slab::{RmAlloc,SlotStorage,VecStorage};
struct H;
struct V<T>(Vec<T>);
impl RmAlloc for H {type Slots<T>=V<Option<T>>;type Vec<T>=V<T>;}
impl<T> SlotStorage<T> for V<Option<T>> {
 const EMPTY: Self=V(Vec::new());
 fn as_slice(&self)->&[Option<T>]{&self.0}
 fn as_mut_slice(&mut self)->&mut[Option<T>]{&mut self.0}
 fn push_none(&mut self)->Option<usize>{self.0.push(None);Some(self.0.len()-1)}
 fn pop_slot(&mut self){self.0.pop();}
}
impl<T> VecStorage<T> for V<T>{
 const EMPTY: Self=V(Vec::new());
 fn as_slice(&self)->&[T]{&self.0}
 fn as_mut_slice(&mut self)->&mut[T]{&mut self.0}
 fn clear(&mut self){self.0.clear()}
 fn pop(&mut self)->Option<T>{self.0.pop()}
 fn reserve_total(&mut self,min_cap:usize)->bool{self.0.try_reserve(min_cap.saturating_sub(self.0.len())).is_ok()}
 fn try_push(&mut self,v:T)->bool{self.0.push(v);true}
}
struct Classes { memory: Table<H> }
pub struct Node { classes: Classes }
static mut RMAPI_NODE_PTR:*mut Node=std::ptr::null_mut();
pub struct DmabufPin {gpu:u32,scatter_id:u32,offset:u64,bytes:u64,dyn_bar1_cookie:u64,bar1_deferred:u32,runtime_bar1:u32}
fn bar1_dynamic_unmap(_:u32,_:u64){panic!("peer extents only use the permanent BAR1 prefix")}
fn valid(n:*mut Node)->bool{!n.is_null()}
"""+pin+release+unpin+r"""
fn main(){
 let mut n=Node{classes:Classes{memory:Table::new()}};
 let b=Backing::Video{offset:0x2000000,bytes:131072,page:65536,pte_kind:0,scatter_id:0};
 n.classes.memory.insert(Object{client:2,handle:3,gpu:5,size:131072,backing:b,p2p:0,duped:false,device_read_only:false}).unwrap();
 unsafe{
 RMAPI_NODE_PTR=&raw mut n;
 for kind in [6,7,0xfe,2] {
 let backing=Backing::Video{offset:0x4000000,bytes:131072,page:65536,pte_kind:kind,scatter_id:0};
 n.classes.memory.insert(Object{client:2,handle:4,gpu:5,size:131072,backing,p2p:0,duped:false,device_read_only:false}).unwrap();
 assert!(pin_peer_extent::<false>(2,4,5,0,4096,false).is_none());
 assert!(pin_peer_extent::<true>(2,4,5,0,8192,false).is_none());
 let read=pin_peer_extent::<false>(2,4,5,0,131072,true);
 assert_eq!(read.is_some(),kind==6);
 if let Some((held,_))=read {release_peer_pin(held);}
 let probe=pin_peer_extent::<true>(2,4,5,0,4096,false);
 assert_eq!(probe.is_some(),kind==6,"mapper-only generic kind");
 if let Some((held,addr))=probe {assert_eq!(addr,0x4000000);release_peer_pin(held);}
 n.classes.memory.remove(2,4).unwrap();
 assert!(!n.classes.memory.has_backing_ref(5,backing));
 }
 for (g,o,l) in [(7,0,4096),(5,0,0),(5,131072,4096),(5,u64::MAX,4096)]{
 assert!(pin_peer_extent::<false>(2,3,g,o,l,false).is_none());}
 let (a,addr)=pin_peer_extent::<false>(2,3,5,4096,65536,false).unwrap();
 assert_eq!(addr,0x2001000);
 let (c,_)=pin_peer_extent::<false>(2,3,5,0,4096,false).unwrap();
 n.classes.memory.remove(2,3).unwrap();
 assert!(n.classes.memory.has_backing_ref(5,b));
 release_peer_pin(c);
 assert!(n.classes.memory.has_backing_ref(5,b));
 release_peer_pin(a);
 assert!(!n.classes.memory.has_backing_ref(5,b));

 // Native BAR1 pins are per DMA chunk. Exercise the real video allocator:
 // 320 MiB in two runs separated by a 32 MiB allocation. Both runs are
 // individually shorter than the request, and the original RM handle goes
 // away before the last DMA attachment does.
 use nv_rs_core::rmapi::memory::{VideoRegion,PARAMS,PAGE_2M};
 const M:u64=1<<20;
 let gpu=0x2800;
 let blocker=Backing::Video{offset:128*M,bytes:32*M,page:PAGE_2M,pte_kind:0,scatter_id:0};
 n.classes.memory.insert(Object{client:2,handle:5,gpu,size:32*M,backing:blocker,p2p:0,duped:false,device_read_only:false}).unwrap();
 let mut block=[0u8;PARAMS];
 block[..4].copy_from_slice(&0xc1d00001u32.to_le_bytes());
 block[24..28].copy_from_slice(&(3u32<<27).to_le_bytes());
 block[64..72].copy_from_slice(&(320*M).to_le_bytes());
 let region=VideoRegion{base:0,last:352*M-1};
 let video=n.classes.memory.video_alloc_for_arch(gpu,&mut block,&region,true).unwrap();
 assert_ne!(video.scatter_id,0);
 let backing=Backing::Video{offset:video.offset,bytes:video.size,page:video.page,pte_kind:6,scatter_id:video.scatter_id};
 n.classes.memory.insert(Object{client:2,handle:6,gpu,size:video.size,backing,p2p:0,duped:false,device_read_only:false}).unwrap();
 let obj=n.classes.memory.find(2,6).unwrap();
 assert_eq!(n.classes.memory.video_phys_at(&obj,128*M),Some((160*M,192*M)));
 assert!(pin_peer_extent::<false>(2,6,gpu,96*M,64*M,true).is_none());
 let mut held=Vec::new();
 for (i,p) in [0,64,160,224,288].into_iter().enumerate(){
    let (pin,phys)=pin_peer_extent::<false>(2,6,gpu,i as u64*64*M,64*M,true).unwrap();
    assert_eq!(phys,p*M);
    held.push(pin);
 }
 n.classes.memory.remove(2,6).unwrap();
 while let Some(pin)=held.pop(){
    assert_eq!(n.classes.memory.video_phys_at(&obj,128*M),Some((160*M,192*M)));
    assert!(n.classes.memory.has_backing_ref(gpu,backing));
    release_peer_pin(pin);
 }
 assert_eq!(n.classes.memory.video_phys_at(&obj,128*M),None);
 assert!(!n.classes.memory.has_backing_ref(gpu,backing));
 }
}
"""
with tempfile.TemporaryDirectory() as d:
 p=Path(d)/'pin.rs'; p.write_text(src)
 import json
 output=subprocess.check_output(['cargo','build','-p','nv-rs-core','--lib','--message-format=json'],cwd=ROOT,text=True)
 libs={r['target']['name']:Path(f) for r in map(json.loads,output.splitlines()) if r['reason']=='compiler-artifact' for f in r['filenames'] if f.endswith('.rlib')}
 args=['rustc','--edition=2021',str(p),'-o',d+'/pin']
 for name in ['nv_rs_core','nv_rs_abi']:
  lib=libs[name]
  args.extend(['-L','dependency='+str(lib.parent)])
  args.extend(['--extern',name+'='+str(lib)])
 subprocess.run(args,check=True)
 subprocess.run([d+'/pin'],check=True)
 print('RM peer pin: bounds, requester mismatch, handle removal, 320 MiB scatter chain, last reference PASS')
