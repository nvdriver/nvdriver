#define nv_rs_pci_read32 clock_base_read32
#define nv_rs_pci_write32 clock_base_write32
#define nv_rs_clock_store_alloc clock_base_alloc
#define nv_rs_clock_store_free clock_base_free
#define nv_rs_clock_store_process_context clock_base_process_context
#include "ffi.c"
#undef nv_rs_clock_store_alloc
#undef nv_rs_clock_store_free
#undef nv_rs_clock_store_process_context
#undef nv_rs_pci_read32
#undef nv_rs_pci_write32
static unsigned clock_reads;static u32 strap;
int nv_rs_pci_read32(struct nv_rs_pci *pci,u64 offset,u32 *value)
{if(pci->removed)return -ENODEV;if(offset==0x2125c)return -EIO;assert(offset==0x101000);clock_reads++;*value=strap;return 0;}
int nv_rs_pci_write32(struct nv_rs_pci *pci,u64 offset,u32 value)
{(void)pci;(void)offset;(void)value;assert(!"clock store must never write MMIO");return -EIO;}
static bool process=true;static size_t allocations;static unsigned fail_after;
bool nv_rs_clock_store_process_context(void){return process;}
void *nv_rs_clock_store_alloc(size_t bytes){void*p;if(!process||!bytes)return NULL;if(fail_after&&!--fail_after)return NULL;assert(fixture_module_pins()>0);p=calloc(1,bytes);if(p)allocations++;return p;}
int nv_rs_clock_store_free(void*p){if(!process)return -EWOULDBLOCK;if(p){assert(fixture_module_pins()>0);assert(allocations);allocations--;free(p);}return 0;}
unsigned fixture_clock_reads(void){return clock_reads;}
size_t fixture_clock_allocations(void){return allocations;}
void fixture_clock_process(bool allowed){process=allowed;}
void fixture_clock_fail_after(unsigned count){fail_after=count;}

void fixture_clock_reset(u32 value){clock_reads=0;strap=value;}
