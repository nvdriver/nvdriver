import pathlib,subprocess,tempfile
s=(pathlib.Path(__file__).resolve().parents[1]/'kernel-open/nvidia/uvm_node.c').read_text()
start=s.index('static int nv_peer_slot(')
route=s[s.index('#define NV_PEER_PAIRS'):s.index('#define NV_PEER_ROUTES')]+s[start:s.index('\n}',start)+2]
a=s.index('static bool nv_peer_extent(')
b=s.index('\n}',a)+2
with tempfile.TemporaryDirectory() as d:
 p=pathlib.Path(d)/'check.c'
 p.write_text("""#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint64_t u64;
"""+route+s[a:b]+"""
int main(void){
 unsigned hits=0, mask=0;
 for(unsigned a=0;a<256;a++) for(unsigned b=0;b<256;b++){
    int slot=nv_peer_slot(true,a,b);
    unsigned other=a==0x29?b:a;
    bool ok=(a==0x29 || b==0x29) && (other==0x21 || (other>=0x25 && other<=0x28));
    assert(nv_peer_slot(false,a,b)==(ok?0:-1));
    if(!ok){assert(slot==-1);continue;}
    assert(slot>=0 && slot<10 && !(mask & (1u<<slot)));
    mask|=1u<<slot; hits++;
 }
 assert(hits==10 && mask==1023);
 assert(nv_peer_extent(1,0x1000,65536,65536,0xffffffff));
 assert(!nv_peer_extent(2,0x1000,65536,65536,0xffffffff));
 assert(!nv_peer_extent(1,0x1000,4096,65536,0xffffffff));
 assert(!nv_peer_extent(1,0x1000,65536,4096,0xffffffff));
 assert(!nv_peer_extent(1,0x1001,4096,4096,0xffffffff));
 assert(!nv_peer_extent(1,0x1000,0,0,0xffffffff));
 assert(!nv_peer_extent(1,0xfffff000,8192,8192,0xffffffff));
 assert(!nv_peer_extent(1,UINT64_MAX-4095,8192,8192,UINT64_MAX));
}""")
 subprocess.run(['cc','-Werror','-Wall',str(p),'-o',d+'/check'],check=True)
 subprocess.run([d+'/check'],check=True)
 print('SG range tests PASS')
