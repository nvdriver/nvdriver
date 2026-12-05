#define nv_rs_pci_is_removed mock_pci_is_removed
#define nv_rs_pci_read32 mock_pci_read32
#define nv_rs_pci_write32 mock_pci_write32
#include "ffi.c"
#undef nv_rs_pci_read32
#undef nv_rs_pci_write32
#undef nv_rs_pci_is_removed
static pthread_mutex_t registry_lock=PTHREAD_MUTEX_INITIALIZER;
unsigned long nv_rs_gpu_registry_lock(void)
{ assert(!pthread_mutex_lock(&registry_lock));return 0; }
void nv_rs_gpu_registry_unlock(unsigned long flags)
{ assert(!flags);assert(!pthread_mutex_unlock(&registry_lock)); }

bool nv_rs_pci_is_removed(struct nv_rs_pci *pci)
{ return !pci || mock_pci_is_removed(pci); }
unsigned fixture_dma_users(struct nv_rs_pci *pci)
{ return pci->dma_users; }
