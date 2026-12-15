from test_tu116_revoke import ROOT, function
import tempfile, subprocess
from pathlib import Path
c=(ROOT/'kernel-open/nvidia/uvm_node.c').read_text()
assert 'int nv_rs_peer_probe_once(' in c, 'missing synchronous probe'
sig='int nv_rs_peer_probe_once('
i=c.rindex('\n'+sig)+1
body=c[i:c.index('\n}',i)+2]
src=r'''
#include <assert.h>
#include <stddef.h>
#include <errno.h>
#include <stdbool.h>
typedef unsigned long long u64;
typedef unsigned u32;
static bool peer_route_probe,nv_peer_blocked,nv_peer_removing;
static int nv_peer_active,nv_peer_gate,nv_peer_probed,calls,unmaps,fail;
#define mutex_lock(p) assert(!(*(p))++)
#define mutex_unlock(p) assert((*(p))-- == 1)
#define atomic_read(p) (*(p))
#define atomic_inc(p) (++*(p))
#define BIT(x) (1U<<(x))
#define PAGE_SIZE 4096
#define capable(x) true
#define pr_info(...) ((void)0)
static int nv_peer_map_locked(void *d,u32 g,u64 r,u64 n,u64 *a,void **p,bool *pm_refused){
 assert(nv_peer_gate && !nv_peer_active && d && g && r && n==4096);
 if(fail==2){*pm_refused=true;return -EBUSY;}
 calls++;
 if(fail==3)return -EBUSY;
 if(fail)return -EIO;
 *a=0x8000;*p=d;return 0;
}
static void nv_rs_uvm_peer_unmap(void *d,void *p,u64 addr,u64 len){
 assert(nv_peer_gate && nv_peer_active==1 && d==p && addr==0x8000 && len==4096);
 nv_peer_active--;unmaps++;
}
''' + body + r'''
int main(void){
 int d;
 #define probe(g) nv_rs_peer_probe_once(&d,g,0x1000)
 assert(probe(0x2500)<0);peer_route_probe=true;
 nv_peer_blocked=true;assert(probe(0x2500)<0);nv_peer_blocked=false;
 nv_peer_removing=true;assert(probe(0x2500)<0);nv_peer_removing=false;
 nv_peer_active=1;assert(probe(0x2500)<0);nv_peer_active=0;
 assert(probe(0x2100)<0 && !calls);
 fail=1;assert(probe(0x2500)==-EIO && !unmaps && !nv_peer_active);
 fail=0;assert(probe(0x2500)<0 && calls==1);
 fail=2;assert(probe(0x2600)==-EBUSY && calls==1);fail=0;
 assert(probe(0x2600)==0 && unmaps==1 && calls==2);
 assert(probe(0x2600)<0 && calls==2 && !nv_peer_active && !nv_peer_gate);
 // A later DMA failure with the same errno must consume the probe.
 nv_peer_probed=0;fail=3;assert(probe(0x2500)==-EBUSY && calls==3);
 fail=0;assert(probe(0x2500)<0 && calls==3);
}
'''
with tempfile.TemporaryDirectory() as t:
 exe=Path(t)/'check'
 subprocess.run(['cc','-Wall','-Werror','-x','c','-','-o',exe],input=src,text=True,check=True)
 subprocess.run([exe],check=True)
print('probe: default off, blocked, busy, error, once per owner, synchronous detach PASS')
rust=r'''
use std::sync::atomic::{AtomicU32,Ordering};
static FAIL:AtomicU32=AtomicU32::new(0);
static STEP:AtomicU32=AtomicU32::new(0);
fn bad(i:u32)->bool {FAIL.load(Ordering::SeqCst)==i}
const PAGE_4K:u64=4096;
unsafe fn nv_rs_probe_stage(_:u32,_:u32,_:u64){}
struct RmUserObject{client:u32,object:u32}
struct SysmemPageTree{gpu_id:u32,dev:usize}
mod rmapi_node {
 use super::*;
 pub unsafe fn pin_peer_extent<const PROBE_ONLY:bool>(_:u32,_:u32,g:u32,o:u64,n:u64,_lab:bool)->Option<(u32,u64)>{
  assert_eq!((g,o,n),(0x2500,8192,4096)); assert_eq!(STEP.fetch_add(1,Ordering::SeqCst),0);
  (!bad(1)).then_some((5,0x200000))
 }
 pub unsafe fn release_peer_pin(p:u32){assert_eq!(p,5);assert!(STEP.load(Ordering::SeqCst)>0);STEP.fetch_add(10,Ordering::SeqCst);}
}
mod gsp_route {
 pub fn ga10x_peer_bar1_resource(a:u32,b:u32,p:u64,n:u64)->Option<u64>{
 assert_eq!((a,b,p,n),(0x2600,0x2500,0x200000,4096));(!super::bad(2)).then_some(0x30200000)}
}
unsafe fn nv_rs_peer_probe_once(d:usize,o:u32,r:u64)->i32{
 assert_eq!((d,o,r),(19,0x2500,0x30200000));assert_eq!(STEP.fetch_add(1,Ordering::SeqCst),1);if bad(3){-1}else{0}
}
''' + function('uvm_node.rs','fn probe_owned_page(') + r'''
fn main(){
 let t=SysmemPageTree{gpu_id:0x2600,dev:19};let m=RmUserObject{client:2,object:3};
 for (fault,expected) in [(1,1),(2,11),(3,12),(0,12)] {
 FAIL.store(fault,Ordering::SeqCst);STEP.store(0,Ordering::SeqCst);
 probe_owned_page(&t,&m,0x2500,8192);assert_eq!(STEP.load(Ordering::SeqCst),expected);
 }
}
'''
with tempfile.TemporaryDirectory() as t:
 exe=Path(t)/'check'
 subprocess.run(['rustc','--edition=2021','-','-o',exe],input=rust,text=True,check=True)
 subprocess.run([exe],check=True)
print('pin, prefix failure, DMA failure, synchronous success and last unpin PASS')
