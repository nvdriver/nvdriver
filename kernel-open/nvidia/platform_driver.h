/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PLATFORM_DRIVER_H
#define NV_RS_PLATFORM_DRIVER_H
#ifndef NV_RS_PLATFORM_HOST_FIXTURE
#include <linux/types.h>
#else
#include <stdbool.h>
#include <stdint.h>
#endif

#define NV_RS_GV11B_BOOT42_CHIP_MASK 0x3ffU
#define NV_RS_GV11B_BOOT42_CHIP_ID   0x15bU
#define NV_RS_PLAT_DOMAIN            0xffffU
#define NV_RS_PLAT_BUS               0U
#define NV_RS_PLAT_SLOT              0U
#define NV_RS_PLAT_FUNC              0U
#define NV_RS_PLAT_GPU_ID            (((NV_RS_PLAT_DOMAIN) << 16) | ((NV_RS_PLAT_BUS) << 8) | (NV_RS_PLAT_SLOT))
#define NV_RS_GV11B_PCI_VENDOR       0x10deU
#define NV_RS_GV11B_PCI_DEVICE       0x015bU

#define NV_RS_PMC_INTR_0_OFF         0x100U
#define NV_RS_PMC_INTR_1_OFF         0x104U
#define NV_RS_PMC_INTR_EN_CLEAR_0    0x140U
#define NV_RS_PMC_INTR_EN_CLEAR_1    0x144U
#define NV_RS_PBUS_BAR2_BLOCK_OFF    0x1714U
#define NV_RS_GV11B_INST_BLOCK_BYTES 4096U
#define NV_RS_GV11B_FW_COUNT         10U

struct nv_rs_platform_gpu;

int nv_rs_platform_driver_register(void);
void nv_rs_platform_driver_unregister(void);

static inline bool nv_rs_platform_is_gv11b(u32 boot42)
{
    return ((boot42 >> 20) & NV_RS_GV11B_BOOT42_CHIP_MASK) == NV_RS_GV11B_BOOT42_CHIP_ID;
}

bool nv_rs_platform_is_removed(struct nv_rs_platform_gpu *g);
int nv_rs_platform_read32(struct nv_rs_platform_gpu *g, u64 offset, u32 *value);
int nv_rs_platform_write32(struct nv_rs_platform_gpu *g, u64 offset, u32 value);
int nv_rs_platform_bar0_info(struct nv_rs_platform_gpu *g, u64 *physical, u64 *bytes);
u32 nv_rs_platform_boot0(const struct nv_rs_platform_gpu *g);
u32 nv_rs_platform_boot42(const struct nv_rs_platform_gpu *g);
int nv_rs_platform_irq_stall(const struct nv_rs_platform_gpu *g);
int nv_rs_platform_irq_nonstall(const struct nv_rs_platform_gpu *g);
unsigned int nv_rs_platform_dma_bits(const struct nv_rs_platform_gpu *g);
int nv_rs_platform_load_gv11b_fw(struct nv_rs_platform_gpu *g);
void nv_rs_platform_release_gv11b_fw(struct nv_rs_platform_gpu *g);
int nv_rs_platform_alloc_inst_block(struct nv_rs_platform_gpu *g, u64 *dma_out, u32 *bar2_reg_out);
void nv_rs_platform_free_inst_block(struct nv_rs_platform_gpu *g);
int nv_rs_platform_bind_bar2(struct nv_rs_platform_gpu *g);
int nv_rs_platform_irq_register(struct nv_rs_platform_gpu *g);
void nv_rs_platform_irq_unregister(struct nv_rs_platform_gpu *g);
unsigned long nv_rs_platform_irq_count(const struct nv_rs_platform_gpu *g);
#endif
