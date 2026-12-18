from test_tu116_revoke import ROOT,function
from pathlib import Path
import subprocess,tempfile
with tempfile.TemporaryDirectory() as d:
 f=Path(d)/'read.rs'
 f.write_text('''struct MappingAttributes { mapping_type:u32,caching_type:u32,format_type:u32,element_bits:u32,compression_type:u32 }
 '''+function('uvm_node.rs','fn lab_read_request(')+'''
 fn main(){
 let mut a=MappingAttributes{mapping_type:3,caching_type:0,format_type:0,element_bits:0,compression_type:0};
 for (g,o,ok) in [(0x2800,0x2900,true),(0x2900,0x2800,true),(0x2800,0x2800,false),(0x2900,0x2500,true),(0x2500,0x2600,false),(0x2900,0x2200,false),(0x2900,0x2501,false),(0,0x2900,false)] {
 for k in [0,2,6,7,0xfe] { for n in [0,4096,2097152,2097153] {
 assert_eq!(lab_read_request(g,o,k,n,&a),ok && (k==6 || k==0) && (n==4096 || n==2097152)); }} }
 for field in 0..5 { let v=match field {0=>&mut a.mapping_type,1=>&mut a.caching_type,2=>&mut a.format_type,3=>&mut a.element_bits,_=>&mut a.compression_type}; *v=if field<=1 {2} else {1};
 assert!(!lab_read_request(0x2800,0x2900,6,4096,&a));a=MappingAttributes{mapping_type:3,caching_type:0,format_type:0,element_bits:0,compression_type:0}; }
 for mt in [0,1,2,4] {a.mapping_type=mt;assert!(!lab_read_request(0x2800,0x2900,6,4096,&a));}
 }''')
 subprocess.run(['rustc','--edition=2021',str(f),'-o',d+'/test'],check=True);subprocess.run([d+'/test'],check=True)
print('VMM read pair, length, kind, protection, format, cache, compression PASS')
