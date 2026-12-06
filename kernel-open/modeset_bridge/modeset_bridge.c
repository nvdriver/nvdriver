// SPDX-License-Identifier: MIT
/* Standalone RM<->Modeset symbol bridge module (`nvidia_rs_modeset_bridge.ko`).
 *
 * Exports `nvidia_get_rm_ops` with exact 580.178.04 C prototype and Linux
 * CONFIG_MODVERSIONS CRC, forwarding every modeset RM operation into
 * `nvidia_rs.ko`'s Rust `nv_rs_modeset_*` state machine. */
#include <linux/module.h>
#include <linux/jiffies.h>
#include <linux/delay.h>
#include <linux/types.h>
#include <linux/jiffies.h>
#include <linux/delay.h>
#include <linux/workqueue.h>

#include "nv_modeset_abi.h"

extern u32 nv_rs_modeset_get_rm_ops(void *rm_ops);
extern int nv_rs_modeset_alloc_stack(void **sp);
extern void nv_rs_modeset_free_stack(void *sp);
extern u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);
extern int nv_rs_modeset_open_gpu(u32 gpu_id, void *sp);
extern void nv_rs_modeset_close_gpu(u32 gpu_id, void *sp);
extern void nv_rs_modeset_op(void *sp, void *ops_cmd);
extern int nv_rs_modeset_set_callbacks(const void *cb);
extern bool nv_rs_modeset_display_tick(void);
extern void nv_rs_modeset_native_tick(void);

static bool debug_trace;
static bool diag_dump;

extern void nv_rs_modeset_diag_counts(u64 *tick, u64 *engine, u32 *maps);
extern bool nv_rs_modeset_diag_entry(u32 i, u32 *h, u64 *va, u64 *len);
extern bool nv_rs_modeset_diag_chan(u32 i, u32 *h, u32 *put, u32 *get, u32 *size, u32 *idle);
extern void nv_rs_modeset_diag_events(u64 *posts, u64 *seq);
extern u32 nv_rs_modeset_diag_method(u32 slot, u32 *out);
extern u32 nv_rs_modeset_diag_page(u32 slot_idx, u32 off, u32 *out);
extern u32 nv_rs_modeset_peek_bar0(u32 off, u32 *value);
extern u32 nv_rs_modeset_poke_bar0(u32 off, u32 value);

static void diag_emit(void)
{
	u64 tick = 0, engine = 0;
	u32 maps = 0, i;

	nv_rs_modeset_diag_counts(&tick, &engine, &maps);
	pr_info("nvidia_rs_modeset_bridge: DIAG tick=%llu engine=%llu maps=%u\n",
		tick, engine, maps);
	for (i = 0; i < 128; i++) {
		u32 h = 0;
		u64 va = 0, len = 0;

		if (!nv_rs_modeset_diag_entry(i, &h, &va, &len))
			continue;
		pr_info("nvidia_rs_modeset_bridge: DIAG map[%u] h=0x%x va=0x%llx len=0x%llx\n",
			i, h, va, len);
	}
	for (i = 0; i < 64; i++) {
		u32 h = 0, put = 0, get = 0, size = 0, idle = 0;

		if (!nv_rs_modeset_diag_chan(i, &h, &put, &get, &size, &idle))
			continue;
		pr_info("nvidia_rs_modeset_bridge: DIAG chan[%u] h=0x%x put=0x%x get=0x%x size=0x%x idle=%u\n",
			i, h, put, get, size, idle);
	}
	{
		u64 posts = 0, seq = 0;

		{
			static const u32 offs[3] = { 0x0, 0x1000, 0x2000 };
			u32 pi, pj, pk;

			for (pi = 0; pi < 8; pi++) {
				for (pj = 0; pj < 3; pj++) {
					u32 pg[32];

					if (nv_rs_modeset_diag_page(pi, offs[pj], pg))
						continue;
					for (pk = 0; pk < 32; pk += 8)
						pr_info("nvidia_rs_modeset_bridge: DIAG page[%u] off=%04x w%02u=%08x %08x %08x %08x %08x %08x %08x %08x\n",
							pi, offs[pj], pk, pg[pk], pg[pk+1], pg[pk+2], pg[pk+3],
							pg[pk+4], pg[pk+5], pg[pk+6], pg[pk+7]);
				}
			}
		}
		nv_rs_modeset_diag_events(&posts, &seq);
		pr_info("nvidia_rs_modeset_bridge: DIAG events posts=%llu method_seq=%llu\n",
			posts, seq);
	}
	{
		u64 posts = 0, seq = 0;
		static const u32 regs[] = {
			0x610010, 0x610014, 0x610018, 0x610020, 0x610034,
			0x610038, 0x610838, 0x611038, 0x611838,
			0x611800, 0x611804, 0x611808, 0x61180c,
			0x611a00, 0x611a04, 0x611a08, 0x611a0c,
			0x611858, 0x61185c, 0x611868, 0x61186c, 0x611870,
			0x680000, 0x680004, 0x640000, 0x640004,
			0x681000, 0x681004, 0x682000, 0x682004, 0x683000, 0x683004,
			0x684000, 0x684004, 0x685000, 0x685004, 0x686000, 0x686004,
			0x687000, 0x687004, 0x688000, 0x688004,
			0x619200, 0x619204, 0x619208, 0x61920c, 0x619280, 0x619284,
			0x619288, 0x61928c, 0x6192c0, 0x619a80, 0x619a84,
			0x61c280, 0x61c284, 0x61ca80, 0x61ca84,
		};

		for (i = 0; i < ARRAY_SIZE(regs); i++) {
			u32 v = 0;

			if (!nv_rs_modeset_peek_bar0(regs[i], &v))
				pr_info("nvidia_rs_modeset_bridge: DIAG bar0[%06x]=%08x\n",
					regs[i], v);
		}
		nv_rs_modeset_diag_events(&posts, &seq);
		for (i = 0; i < seq && i < 16; i++) {
			u32 rec[30];

			if (nv_rs_modeset_diag_method(i, rec))
				break;
			if (!rec[0] && !rec[1])
				continue;
			pr_info("nvidia_rs_modeset_bridge: DIAG meth[%u] seq=%llu chan=0x%x get=0x%x put=0x%x h=%08x %08x %08x %08x %08x %08x %08x %08x %08x %08x %08x %08x %08x %08x %08x %08x w=%08x %08x %08x %08x %08x %08x %08x %08x\n",
				i, ((u64)rec[1] << 32) | rec[0], rec[3], rec[4], rec[5],
				rec[6], rec[7], rec[8], rec[9], rec[10], rec[11], rec[12], rec[13],
				rec[14], rec[15], rec[16], rec[17], rec[18], rec[19], rec[20], rec[21],
				rec[22], rec[23], rec[24], rec[25], rec[26], rec[27], rec[28], rec[29]);
		}
	}
}
module_param(debug_trace, bool, 0644);
MODULE_PARM_DESC(debug_trace, "Enable verbose dmesg tracing of nvidia_get_rm_ops and RM ops");

static bool vblank_probe;
static int vblank_probe_set(const char *val, const struct kernel_param *kp);

static const struct kernel_param_ops vblank_probe_ops = {
	.set = vblank_probe_set,
	.get = param_get_bool,
};

module_param_cb(vblank_probe, &vblank_probe_ops, &vblank_probe, 0644);
MODULE_PARM_DESC(vblank_probe, "Write 1: clear PDISP head-timing status, wait 50ms, re-read (live vblank check)");

static int vblank_probe_set(const char *val, const struct kernel_param *kp)
{
	int rc = kstrtobool(val, &vblank_probe);
	u32 before = 0, after = 0, v;

	if (rc || !vblank_probe)
		return rc;
	nv_rs_modeset_peek_bar0(0x611800, &before);
	nv_rs_modeset_peek_bar0(0x611c00, &v);
	pr_info("nvidia_rs_modeset_bridge: VBLANK probe head0 stat=%08x rm_stat=%08x\n", before, v);
	nv_rs_modeset_poke_bar0(0x611800, before); /* W1C clear */
	msleep(50);
	nv_rs_modeset_peek_bar0(0x611800, &after);
	nv_rs_modeset_peek_bar0(0x611c00, &v);
	pr_info("nvidia_rs_modeset_bridge: VBLANK probe head0 after50=%08x rm_stat=%08x %s\n",
		after, v, after ? "LIVE (engine is timing!)" : "silent");
	return 0;
}

module_param(diag_dump, bool, 0644);
MODULE_PARM_DESC(diag_dump, "Write 1 to dump tick counters and the live map table to dmesg");

/* Display-engine progress cadence. The engine completes push buffers on its own;
 * `nv_rs_modeset_display_tick` publishes that completion (GET = PUT) into the
 * channel object page NVKMS polls. NVKMS waits for it without re-entering the
 * RM, so the tick is the engine's independent completion path. 0 disables it. */
static uint display_tick_ms = 2;
module_param(display_tick_ms, uint, 0644);
MODULE_PARM_DESC(display_tick_ms,
		 "Display-engine completion tick in ms while a channel is mapped (0 = off)");

static void display_tick_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(display_tick_work, display_tick_fn);
/* Set once at module exit; the callback checks it before re-arming itself so
 * `cancel_delayed_work_sync`'s "must not requeue itself" rule holds. */
static bool display_tick_stopping;

static void display_tick_fn(struct work_struct *work)
{
	unsigned int ms;
	bool engine_active;

	if (READ_ONCE(display_tick_stopping))
		return;
	if (READ_ONCE(diag_dump)) {
		WRITE_ONCE(diag_dump, false);
		diag_emit();
	}
	ms = READ_ONCE(display_tick_ms);
	if (!ms) {
		/* Emulated progress is disabled, but native GSP event delivery must
		 * keep polling (MSI delivery is not available on this box). Keep a
		 * slow poll so a later write can re-enable the fast cadence. */
		nv_rs_modeset_native_tick();
		schedule_delayed_work(&display_tick_work, msecs_to_jiffies(200));
		return;
	}
	/* Fast cadence only while the display engine owns a mapped channel; the
	 * engine has nothing to complete otherwise, so back off instead of
	 * spinning a workqueue for the module's lifetime. */
	engine_active = nv_rs_modeset_display_tick();
	schedule_delayed_work(&display_tick_work,
			      msecs_to_jiffies(engine_active ? ms : 200));
}

static int bridge_alloc_stack(nvidia_modeset_stack_ptr *sp)
{
	return nv_rs_modeset_alloc_stack((void **)sp);
}

static void bridge_free_stack(nvidia_modeset_stack_ptr sp)
{
	nv_rs_modeset_free_stack((void *)sp);
}

static NvU32 bridge_enumerate_gpus(nv_gpu_info_t *gpu_info)
{
	NvU32 count = nv_rs_modeset_enumerate_gpus((void *)gpu_info);

	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: enumerate_gpus -> %u\n", count);
	return count;
}

static int bridge_open_gpu(NvU32 gpu_id, nvidia_modeset_stack_ptr sp)
{
	int rc = nv_rs_modeset_open_gpu(gpu_id, (void *)sp);

	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: open_gpu(0x%x) -> %d\n", gpu_id, rc);
	return rc;
}

static void bridge_close_gpu(NvU32 gpu_id, nvidia_modeset_stack_ptr sp)
{
	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: close_gpu(0x%x)\n", gpu_id);
	nv_rs_modeset_close_gpu(gpu_id, (void *)sp);
}

static void bridge_op(nvidia_modeset_stack_ptr sp, void *ops_cmd)
{
	u32 op = ops_cmd ? *(u32 *)ops_cmd : 0xffffffffU;

	nv_rs_modeset_op((void *)sp, ops_cmd);
	if (debug_trace && ops_cmd) {
		const u32 *p = (const u32 *)((const u8 *)ops_cmd + 8);
		switch (op) {
		case NV_RM_KERNEL_OP_ALLOC: {
			/* 0x30-byte NVOS64 block; status at +0x28. */
			const u32 *ap = (const u32 *)(unsigned long)(*(const u64 *)(p + 4));
			pr_info("nvidia_rs_modeset_bridge: op(ALLOC cli=0x%x cl=0x%x obj=0x%x%s p0=0x%x p1=0x%x) -> 0x%x\n",
				p[0], p[3], p[2],
				(p[3] == NV_RM_DISP_CLASS_COMMON || (p[3] & 0x00f0U) == 0x0070U)
					? " [DISP]" : "",
				ap ? ap[0] : 0xdead, ap ? ap[1] : 0xdead,
				p[10]);
			break;
		}
		case NV_RM_KERNEL_OP_CONTROL:
			pr_info("nvidia_rs_modeset_bridge: op(CTRL hClient=0x%x hObj=0x%x cmd=0x%x%s sz=%u) -> 0x%x\n",
				p[0], p[1], p[2],
				(p[2] >> 16) == NV_RM_DISP_CLASS_COMMON ? " [NV0073]" : "",
				p[6], p[7]);
			break;
		case NV_RM_KERNEL_OP_FREE:
			pr_info("nvidia_rs_modeset_bridge: op(FREE hObj=0x%x) -> 0x%x\n",
				p[2], p[3]);
			break;
		case NV_RM_KERNEL_OP_ALLOC_MEMORY:
			pr_info("nvidia_rs_modeset_bridge: op(ALLOC_MEM cl=0x%x obj=0x%x) -> 0x%x\n",
				p[3], p[2], p[10]);
			break;
		case NV_RM_KERNEL_OP_VID_HEAP_CONTROL: {
			/* ops_cmd+8 is the NVOS32_PARAMETERS pointer; status at +0x14. */
			const u32 *nh = (const u32 *)(unsigned long)*(const u64 *)p;
			pr_info("nvidia_rs_modeset_bridge: op(VID_HEAP fn=0x%x) -> 0x%x\n",
				nh ? nh[2] : 0, nh ? nh[5] : 0xffffffffU);
			break;
		}
		case NV_RM_KERNEL_OP_MAP_MEMORY: {
			u64 va = (u64)(u32)p[8] | ((u64)(u32)p[9] << 32);

			pr_info("nvidia_rs_modeset_bridge: op(MAP_MEM hMem=0x%x off=0x%llx len=0x%x fl=0x%x va=0x%llx) -> 0x%x\n",
				p[2], (u64)(u32)p[4] | ((u64)(u32)p[5] << 32),
				p[6], p[11], va, p[10]);
			break;
		}
		case NV_RM_KERNEL_OP_UNMAP_MEMORY:
			pr_info("nvidia_rs_modeset_bridge: op(UNMAP_MEM hMem=0x%x) -> 0x%x\n",
				p[2], p[6]);
			break;
		case NV_RM_KERNEL_OP_MAP_MEMORY_DMA:
			pr_info("nvidia_rs_modeset_bridge: op(MAP_MEM_DMA hDma=0x%x hMem=0x%x) -> 0x%x\n",
				p[2], p[3], p[14]);
			break;
		case NV_RM_KERNEL_OP_UNMAP_MEMORY_DMA:
			pr_info("nvidia_rs_modeset_bridge: op(UNMAP_MEM_DMA hDma=0x%x hMem=0x%x) -> 0x%x\n",
				p[2], p[3], p[10]);
			break;
		case NV_RM_KERNEL_OP_DUP_OBJECT:
			pr_info("nvidia_rs_modeset_bridge: op(DUP_OBJ hObj=0x%x) -> 0x%x\n",
				p[2], p[6]);
			break;
		case NV_RM_KERNEL_OP_ALLOC_CTX_DMA2:
			pr_info("nvidia_rs_modeset_bridge: op(ALLOC_CTX_DMA2 cl=0x%x obj=0x%x) -> 0x%x\n",
				p[3], p[2], p[12]);
			break;
		case NV_RM_KERNEL_OP_BIND_CTX_DMA:
			pr_info("nvidia_rs_modeset_bridge: op(BIND_CTX_DMA) -> 0x%x\n", p[3]);
			break;
		default:
			pr_info("nvidia_rs_modeset_bridge: op(UNKNOWN 0x%x)\n", op);
			break;
		}
	}
}

static int bridge_set_callbacks(const nvidia_modeset_callbacks_t *cb)
{
	int rc = nv_rs_modeset_set_callbacks((const void *)cb);

	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: set_callbacks(%ps) -> %d\n", cb, rc);
	return rc;
}

NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *rm_ops)
{
	NV_STATUS status = nv_rs_modeset_get_rm_ops((void *)rm_ops);

	if (status == 0 && rm_ops) {
		rm_ops->alloc_stack = bridge_alloc_stack;
		rm_ops->free_stack = bridge_free_stack;
		rm_ops->enumerate_gpus = bridge_enumerate_gpus;
		rm_ops->open_gpu = bridge_open_gpu;
		rm_ops->close_gpu = bridge_close_gpu;
		rm_ops->op = bridge_op;
		rm_ops->set_callbacks = bridge_set_callbacks;
	}
	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: nvidia_get_rm_ops -> 0x%x\n", status);
	return status;
}
EXPORT_SYMBOL(nvidia_get_rm_ops);

static int __init nv_rs_modeset_bridge_init(void)
{
	pr_info("nvidia_rs_modeset_bridge: loaded (580.178.04 RM<->Modeset bridge)\n");
	/* Always arm the poll: display_tick_ms == 0 backs off to 200 ms inside
	 * display_tick_fn, so diag_dump is still processed and a later parameter
	 * write can re-enable the fast cadence without a module reload. */
	schedule_delayed_work(&display_tick_work,
			      msecs_to_jiffies(display_tick_ms ? display_tick_ms : 200));
	return 0;
}

static void __exit nv_rs_modeset_bridge_exit(void)
{
	WRITE_ONCE(display_tick_stopping, true);
	cancel_delayed_work_sync(&display_tick_work);
	/* A callback that had already passed the flag check may have requeued
	 * itself once; with the flag set it cannot do so again. */
	cancel_delayed_work_sync(&display_tick_work);
	pr_info("nvidia_rs_modeset_bridge: unloaded\n");
}

module_init(nv_rs_modeset_bridge_init);
module_exit(nv_rs_modeset_bridge_exit);

MODULE_LICENSE("Dual MIT/GPL");
MODULE_VERSION("580.178.04");
MODULE_DESCRIPTION("Clean-room Rust nvidia_rs RM<->Modeset symbol bridge for stock nvidia-modeset.ko");
