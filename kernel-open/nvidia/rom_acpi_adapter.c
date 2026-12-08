// SPDX-License-Identifier: MIT
/* Exact Linux _ROM leaf used by580049576, with retained driver-owned PCI. */
#ifdef NV_RS_ROM_ACPI_HOST_FIXTURE
#include "rom_acpi_mock.h"
#else
#include <linux/acpi.h>
#include <linux/slab.h>
#include <linux/interrupt.h>
#include <linux/preempt.h>
#include <linux/string.h>
#endif
#include "rom_acpi_adapter.h"
int nv_rs_rom_acpi_read(struct nv_rs_pci *pci,u32 offset,u32 bytes,
                       void *destination,u32 *nv_status)
{
    int result=0;
    if(!nv_status)return -EINVAL;
    if(!destination){*nv_status=0x3d;return 0;}
    if(bytes>4096){*nv_status=0x1f;return 0;}
    if(!pci||!nv_rs_pci_get(pci))return -ENODEV;
    if(nv_rs_pci_is_removed(pci)){result=-ENODEV;goto out;}
#if defined(CONFIG_ACPI) || defined(NV_RS_ROM_ACPI_HOST_FIXTURE)
    {
        struct device *device=nv_rs_pci_device(pci);
        acpi_handle handle=device?ACPI_HANDLE(device):NULL;
        struct acpi_buffer output={ACPI_ALLOCATE_BUFFER,NULL};
        union acpi_object arguments[2],*rom;
        struct acpi_object_list input={2,arguments};
        acpi_status status;
        if(!handle)goto prom;
        if(in_interrupt()||irqs_disabled()||in_atomic()){*nv_status=0x56;goto out;}
        arguments[0].type=ACPI_TYPE_INTEGER;arguments[0].integer.value=offset;
        arguments[1].type=ACPI_TYPE_INTEGER;arguments[1].integer.value=bytes;
        status=acpi_evaluate_object(handle,"_ROM",&input,&output);
        if(ACPI_FAILURE(status)){kfree(output.pointer);goto prom;}
        rom=output.pointer;
        if(!rom||rom->type!=ACPI_TYPE_BUFFER||rom->buffer.length<bytes||(!rom->buffer.pointer&&bytes)){
            kfree(output.pointer);goto prom;
        }
        if(nv_rs_pci_is_removed(pci)){result=-ENODEV;kfree(output.pointer);goto out;}
        if(bytes)memcpy(destination,rom->buffer.pointer,bytes);
        kfree(output.pointer);*nv_status=0;
        goto out;
    }
prom:
#endif
    /* Server platforms omit ACPI _ROM and the card has no ROM BAR: read the
       VBIOS image from BAR0 NV_PROM_DATA (0x300000), the same window Devinit
       and InfoROM use. */
    {
        u32 i;
        if((u64)offset+(u64)bytes>0x100000u){*nv_status=0xffff;goto out;}
        for(i=0;i<bytes;i+=4){
            u32 word=0;
            if(nv_rs_pci_read32(pci,0x300000ull+(u64)offset+i,&word)){
                *nv_status=0xffff;goto out;
            }
            {
                u32 n=bytes-i;
                if(n>4)n=4;
                memcpy((u8*)destination+i,&word,n);
            }
        }
        *nv_status=0;
    }
out:
    nv_rs_pci_put(pci);return result;
}
