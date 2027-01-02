"""CPU-only: compile the production dispatch/allocator bodies against fault-injected boundaries."""
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]

def function(file, signature):
    s = (ROOT / 'src/nvidia/kernel' / file).read_text().split(signature, 1)[1]
    depth = 1
    body = s[s.index('{') + 1:]
    for i, c in enumerate(body):
        depth += (c == '{') - (c == '}')
        if not depth:
            return signature + s[:s.index('{') + 1] + body[:i] + '}'
    raise ValueError(signature)

class Revoke(unittest.TestCase):
    def test_registered_tree_cannot_be_claimed_twice(self):
        f = function('uvm_node.rs', 'fn alloc_tree(') + function('uvm_node.rs', 'fn alloc_tree_with_identity(')
        prog = '''use std::ptr;
mod nv_rs_core { pub mod uvm { pub mod va_space {
 #[derive(Debug,PartialEq)]
 pub enum CreatedGpuVaSpace { New(u64), Borrowed }
}}}
use nv_rs_core::uvm::va_space::CreatedGpuVaSpace::{New,Borrowed};
type NvStatus=u32;
mod status{pub const INVALID_STATE:u32=1;pub const NO_MEMORY:u32=2;}
const LOST_SERVICE_REFUSAL:NvStatus=3;
fn r620_service_lost(gpu:u32)->bool{gpu==3}
mod rmapi_node{
 pub unsafe fn uvm_rm_space_id(_:u32,_:u32)->u64{7}
 pub fn external_identity(_:u32,_:u32)->Option<(u64,u32)>{Some((7,1))}
}
enum TreeHold { Normal }
impl TreeHold {fn takes_new_mappings(&self)->bool{true}}
struct SysmemPageTree{active:bool,token:u64,rm_space_id:u64,hold:TreeHold}
impl SysmemPageTree {
 unsafe fn init_empty(dst:*mut Self){
    unsafe {dst.write(Self{active:false,token:0,rm_space_id:0,hold:TreeHold::Normal})};
 }
 fn init(&mut self,t:u64,_:u32,id:u64)->bool{self.active=true;self.token=t;self.rm_space_id=id;true}
}
struct Pool(Vec<SysmemPageTree>);
impl Pool{
 fn iter(&self)->std::slice::Iter<'_,SysmemPageTree>{self.0.iter()}
 fn iter_mut(&mut self)->std::slice::IterMut<'_,SysmemPageTree>{self.0.iter_mut()}
 unsafe fn push_with(&mut self,init:impl FnOnce(*mut SysmemPageTree))->Option<usize>{
    let mut slot=std::mem::MaybeUninit::uninit();
    init(slot.as_mut_ptr());
    self.0.push(unsafe{slot.assume_init()});
    Some(self.0.len()-1)
 }
 fn as_mut_slice(&mut self)->&mut [SysmemPageTree]{&mut self.0}
}
static mut PAGE_TREES:Pool=Pool(Vec::new());
static mut SEM_POOLS:()=();
fn retry_tree_removal(_: &mut SysmemPageTree,_:&mut ())->Result<(),NvStatus>{panic!("active root retired")}
''' + f + '''\nfn main(){
 assert_eq!(alloc_tree_with_identity(6,1,6,||None),Err(status::INVALID_STATE));
 assert_eq!(alloc_tree_with_identity(6,1,6,||Some((6,2))),Err(status::INVALID_STATE));
 assert_eq!(alloc_tree_with_identity(6,1,6,||Some((8,1))),Err(status::INVALID_STATE));
 assert_eq!(alloc_tree(7,3),Err(LOST_SERVICE_REFUSAL));
 assert_eq!(alloc_tree(7,1),Ok(New(7)));
 assert_eq!(alloc_tree(7,3),Err(LOST_SERVICE_REFUSAL));
 // create_gpu_va_space checks GPU identity before calling alloc_tree.
 // A borrowed token cannot be rebound or destroyed by a duplicate registration.
 assert!(!matches!(alloc_tree(7,2),Ok(New(_))));
 assert_eq!(alloc_tree(7,1),Ok(Borrowed));
 assert_eq!(alloc_tree(8,1),Err(status::INVALID_STATE));
 assert_eq!(unsafe { (&*ptr::addr_of!(PAGE_TREES)).0.len() },1);
}'''
        with tempfile.TemporaryDirectory() as d:
            src = pathlib.Path(d) / 'test.rs'; src.write_text(prog)
            subprocess.run(['rustc','--edition=2024',str(src),'-o',d+'/test'],check=True)
            subprocess.run([d+'/test'],check=True)

    def test_timeout_not_acknowledged(self):
        f = function('rmapi_node.rs', 'unsafe fn flush_gpu_tlb_completed(')
        # Debug output permits both the old unit return and the new bool.
        prog = '''use std::ptr;
enum InvalidateMembar {Sys}
mod gsp_route {pub fn ga10x_flush(g:u32,_:super::InvalidateMembar)->Option<bool>{match g {1=>Some(false),2=>Some(true),_=>None}} pub fn ga10x_flush_all()->(bool,bool){(true,false)}}
struct Engines; static mut LIVE_ENGINES:Engines=Engines;
impl Engines {fn flush_gpu_tlb_completed(&mut self,g:u32,_:u64)->(bool,bool){assert_ne!(g,1);(g==3,g==3)}}
''' + f + '''\nfn main(){ for (g,want) in [(1,false),(2,true),(3,true),(4,false),(0,false)] {assert_eq!(format!("{:?}",unsafe{flush_gpu_tlb_completed(g,10)}),want.to_string());}}'''
        with tempfile.TemporaryDirectory() as d:
            src = pathlib.Path(d) / 'test.rs'; src.write_text(prog)
            subprocess.run(['rustc', '--edition=2024', str(src), '-o', d+'/test'], check=True)
            subprocess.run([d+'/test'], check=True)

if __name__ == '__main__': unittest.main()
