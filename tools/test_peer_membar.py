"""CPU-only Turing downgrade: exact command and failure ordering, no MMIO."""
from test_tu116_revoke import function,ROOT
from pathlib import Path
import subprocess,tempfile
s=(ROOT/'src/nvidia/kernel/ga10x_mem.rs').read_text()
method='fn tu116_peer_revoke(' if 'fn tu116_peer_revoke(' in s else 'fn tlb_invalidate('
call='m.tu116_peer_revoke()' if 'peer' in method else 'm.tlb_invalidate(0)'
src=r'''
use std::cell::RefCell;
mod fw {pub const VF_MMU_INVALIDATE:u32=0xb830b0;}
const VF_MMU_INVALIDATE_PDB:u32=0xb830a0;
const VF_MMU_INVALIDATE_UPDB:u32=0xb830a4;
const ETIMEDOUT:i32=-110;
mod ga10x_gsp {pub fn poll_busy(_:u64,mut cond:impl FnMut()->bool)->bool{(0..3).any(|_|cond())}}
struct Reg{reads:RefCell<Vec<u32>>,writes:RefCell<Vec<(u32,u32)>>}
impl Reg{
 fn rd(&self,r:u32)->u32{assert_eq!(r,fw::VF_MMU_INVALIDATE);self.reads.borrow_mut().remove(0)}
 fn wr(&self,r:u32,v:u32){self.writes.borrow_mut().push((r,v))}
}
struct Mem{regs:Reg}
impl Mem{
'''+function('ga10x_mem.rs','fn invalidate_wait(')+function('ga10x_mem.rs',method)+r'''}
fn main(){
 let busy=1<<31;
 for (reads,ok,count) in [(vec![busy,0,busy,0],true,1),(vec![busy;3],false,0),(vec![0,busy,busy,busy],false,1),(vec![u32::MAX;3],false,0)]{
 let m=Mem{regs:Reg{reads:RefCell::new(reads),writes:RefCell::new(vec![])}};
 assert_eq!(CALL.is_ok(),ok);
 assert_eq!(*m.regs.writes.borrow(),vec![(0xb830b0,0x800000c3);count]);
 }
}
'''.replace('CALL',call)
with tempfile.TemporaryDirectory() as t:
 exe=Path(t)/'check'
 subprocess.run(['rustc','--edition=2021','-Adead_code','-','-o',exe],input=src,text=True,check=True)
 subprocess.run([exe],check=True)
print('Turing ACK_GLOBAL + SYS_MEMBAR: exact write, pre/post timeout, lost device PASS')
