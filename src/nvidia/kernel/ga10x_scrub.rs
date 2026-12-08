//! Internal hardware Copy Engine (CE) physical-VRAM zero-scrubber for GSP-RM GPUs
//! (Turing through Blackwell, `0xc5b5..=0xcab5`).
//!
//! Allocates a private GSP-RM client, device, subdevice, small kernel-managed VA space
//! (`0x90f1`), kernel-privileged channel on an exposed async CE runlist, and CE object.
//! GPFIFO, pushbuffer, and 1-word completion semaphore live in 3 coherent sysmem DMA pages
//! mapped into the scrubber's VA space; `LAUNCH_DMA` zeroes arbitrary physical VRAM offsets
//! (`SET_DST_PHYS_MODE = LOCAL_FB`, `DST_TYPE_PHYSICAL | REMAP_ENABLE | DISABLE_PLC`)
//! independent of BAR1 aperture size and with zero VRAM page-table churn.
//!
//! All entry points run under the RM API node's lock.

use core::sync::atomic::{fence, Ordering};

use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{self, DmaBuf, EINVAL, EIO, ENOMEM, ENOSPC, ETIMEDOUT};
use crate::ga10x_objects::{self as objs, SysPool};
use nv_rs_core::gpu::ga10x_gsp as fw;
use nv_rs_core::gpu::gv100_ce_scrub::{self as ce, MAX_PUSH_DWORDS};

unsafe extern "C" {
    fn nv_rs_os_tgid() -> u32;
}

const STATE_UNINIT: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_FAILED: u8 = 2;

const SCRUB_CLIENT: u32 = 0xc1e0_f002;
const SCRUB_DEVICE: u32 = 0xcaf0_0100;
const SCRUB_SUBDEV: u32 = 0xcaf0_0101;
const SCRUB_GROUP: u32 = 0xcaf0_0102;
const SCRUB_VAS: u32 = 0xbaba_0142;
const SCRUB_CHAN: u32 = 0xbaba_0145;
const SCRUB_CE: u32 = 0xbaba_0146;

/// Private 3-page GPU VA layout above GSP-RM's server-reserved range (`0x1_0000_0000..0x1_2000_0000`)
/// and below `2^40` so 8-bit `GP_ENTRY1_GET_HI` (bits 39:32) holds the address directly.
const SCRUB_GPFIFO_VA: u64 = 0x0000_0002_0000_0000;
const SCRUB_PB_VA: u64 = 0x0000_0002_0000_1000;
const SCRUB_SEM_VA: u64 = 0x0000_0002_0000_2000;

const GPFIFO_OFF: u64 = 0x0000;
const PB_OFF: u64 = 0x1000;
const SEM_OFF: u64 = 0x2000;
const RING_BYTES: u64 = 0x3000;
const GPFIFO_ENTRIES: u32 = 512;

/// `NV_VIRTUAL_FUNCTION_FULL_PHYS_OFFSET + NV_VIRTUAL_FUNCTION_DOORBELL` (`0x00b8_0000 + 0x3_0090`),
/// shared across Turing through Blackwell (`kfifoUpdateUsermodeDoorbell_{TU102,GA100}`).
const VF_DOORBELL: u32 = 0x00bb_0090;
/// `GPPut` dword offset inside `USERD` (`Nv*Control.GPPut`).
const USERD_GPPUT_OFF: u64 = 0x8c;

const INIT_TIMEOUT_US: u64 = 500_000;
const SCRUB_TIMEOUT_US: u64 = 2_000_000;

/// Off-stack pushbuffer scratch (all callers hold `nv_rs_rmapi_node_lock`).
static mut SCRUB_PB_WORDS: [u32; MAX_PUSH_DWORDS] = [0; MAX_PUSH_DWORDS];
static mut SCRUB_PB_BYTES: [u8; MAX_PUSH_DWORDS * 4] = [0; MAX_PUSH_DWORDS * 4];

/// Per-GPU internal CE scrubber state. Valid all-zero (`STATE_UNINIT`).
pub(crate) struct CeScrubber {
    state: u8,
    client_live: bool,
    chan_live: bool,
    engine: u32,
    copy_class: u32,
    work_token: u32,
    chid: u32,
    inst_pa: u64,
    userd_pa: u64,
    mthd_pa: u64,
    mthd_size: u64,
    ring: DmaBuf,
    gp_put: u32,
    seq: u32,
}

impl CeScrubber {
    /// Releases the coherent ring DMA buffer after `gsp.fini()` confirms GSP-RM and falcons
    /// are stopped (covers the rare case where an earlier `rm_free` failed during runtime).
    #[inline(never)]
    pub(crate) fn free_ring_after_gsp_stop(&mut self, sys: &mut SysPool) {
        if self.ring.live {
            sys.free_dma_buf(&mut self.ring);
        }
    }
}

/// Releases all kernel-side resources once GSP-RM no longer holds `SCRUB_CLIENT`.
#[inline(never)]
fn release_resources(g: &mut Ga10xGpu) {
    objs::vas_release_handle(g, SCRUB_CLIENT, SCRUB_VAS);
    if g.scrub.inst_pa != 0 {
        g.mem.free(g.scrub.inst_pa, 0x1000);
        g.scrub.inst_pa = 0;
    }
    if g.scrub.userd_pa != 0 {
        g.mem.free(g.scrub.userd_pa, 0x1000);
        g.scrub.userd_pa = 0;
    }
    if g.scrub.mthd_pa != 0 {
        let (pa, sz) = (g.scrub.mthd_pa, g.scrub.mthd_size);
        g.scrub.mthd_pa = 0;
        g.scrub.mthd_size = 0;
        g.sys.free(pa, sz);
    }
    if g.scrub.ring.live {
        g.sys.free_dma_buf(&mut g.scrub.ring);
    }
    if g.scrub.chid != 0 {
        let chid = g.scrub.chid;
        g.scrub.chid = 0;
        g.objs.free_internal_chid(chid);
    }
}

/// Retires the CE scrubber channel: stops and frees `SCRUB_CLIENT` in GSP-RM and releases
/// kernel-side backing only once GSP-RM confirms the free. Returns `true` when retired cleanly.
#[inline(never)]
fn retire(g: &mut Ga10xGpu) -> bool {
    g.scrub.state = STATE_FAILED;
    if g.scrub.client_live {
        if g.scrub.chan_live {
            let mut stop_p = [1u8]; // NVA06F_CTRL_CMD_STOP_CHANNEL (bImmediate = 1)
            let _ = g.rm_control(SCRUB_CLIENT, SCRUB_CHAN, 0xa06f_0112, &mut stop_p);
        }
        let freed = g.rm_free(SCRUB_CLIENT, 0, SCRUB_CLIENT);
        if freed != Ok(0) {
            ga10x_gsp::error(
                g.pci,
                b"CE scrubber: client free failed (status, errno), retaining buffers\0",
                u64::from(freed.unwrap_or(u32::MAX)),
                freed.err().unwrap_or(0) as u64,
                0,
                0,
            );
            return false;
        }
        g.scrub.client_live = false;
        g.scrub.chan_live = false;
    }
    release_resources(g);
    true
}

/// Submits `dwords` already encoded in `SCRUB_PB_WORDS`, rings `VF_DOORBELL`, and waits for the
/// completion semaphore at `SEM_OFF` to equal `seq`.
#[inline(never)]
fn submit_and_wait(g: &mut Ga10xGpu, dwords: usize, seq: u32, timeout_us: u64) -> Result<(), i32> {
    if dwords == 0 || dwords > MAX_PUSH_DWORDS || !g.scrub.ring.live {
        return Err(EINVAL);
    }
    let pb_bytes = dwords * 4;
    unsafe {
        let words = &*core::ptr::addr_of!(SCRUB_PB_WORDS);
        let bytes = &mut *core::ptr::addr_of_mut!(SCRUB_PB_BYTES);
        for (i, &w) in words.iter().take(dwords).enumerate() {
            let le = w.to_le_bytes();
            let o = i * 4;
            bytes[o] = le[0];
            bytes[o + 1] = le[1];
            bytes[o + 2] = le[2];
            bytes[o + 3] = le[3];
        }
        g.scrub
            .ring
            .write(g.sys.dma_mut(), PB_OFF, &bytes[..pb_bytes])?;
    }
    let gp = ce::encode_gpfifo_entry_user(SCRUB_PB_VA, dwords as u32);
    let mut gp_bytes = [0u8; 8];
    let _ = fw::wr32(&mut gp_bytes, 0, gp[0]);
    let _ = fw::wr32(&mut gp_bytes, 4, gp[1]);
    let slot = u64::from(g.scrub.gp_put & (GPFIFO_ENTRIES - 1));
    g.scrub
        .ring
        .write(g.sys.dma_mut(), GPFIFO_OFF + slot * 8, &gp_bytes)?;
    fence(Ordering::SeqCst);

    let next_put = (g.scrub.gp_put + 1) & (GPFIFO_ENTRIES - 1);
    g.mem.wr32(g.scrub.userd_pa + USERD_GPPUT_OFF, next_put);
    let _ = g.mem.rd32(g.scrub.userd_pa + USERD_GPPUT_OFF);
    g.mem.fb_flush()?;
    g.mem.regs.wr(VF_DOORBELL, g.scrub.work_token);
    g.scrub.gp_put = next_put;

    let ring = &g.scrub.ring;
    let dma = g.sys.dma();
    if ga10x_gsp::poll_sleep(timeout_us, || ring.rd32(dma, SEM_OFF) == seq) {
        g.scrub.seq = seq;
        Ok(())
    } else {
        Err(ETIMEDOUT)
    }
}

#[inline(never)]
fn init_inner(g: &mut Ga10xGpu) -> Result<(), i32> {
    let (chan_class, copy_class) = g.ce_classes().ok_or(EINVAL)?;
    let (engine, runlist) =
        ce::select_async_ce_engine(&g.runlist, &g.runlist_valid, |e| g.mem.engine_exposed(e))
            .ok_or(ENOSPC)?;

    let mut mthd_sz_b = [0u8; 4];
    let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
    let st = g.rm_control(ic, is, 0x2080_2a08, &mut mthd_sz_b)?;
    let mthd_size = u64::from(u32::from_le_bytes(mthd_sz_b));
    if st != 0 || mthd_size == 0 || mthd_size > 0x4_0000 {
        return Err(EIO);
    }

    let chid = g.objs.alloc_internal_chid().ok_or(ENOSPC)?;
    g.scrub.chid = chid;
    g.scrub.engine = engine;
    g.scrub.copy_class = copy_class;
    g.scrub.work_token = objs::work_submit_token_for(g, runlist, chid);

    g.scrub.inst_pa = g.mem.alloc(0x1000, 0x1000).ok_or(ENOMEM)?;
    g.scrub.userd_pa = g.mem.alloc(0x1000, 0x1000).ok_or(ENOMEM)?;
    g.scrub.mthd_pa = g.sys.alloc(mthd_size)?;
    g.scrub.mthd_size = mthd_size;

    g.sys.alloc_dma_buf(&mut g.scrub.ring, RING_BYTES)?;
    let ring_dma = g.scrub.ring.addr();

    let l = objs::channel_layout(g);
    let mut pb = crate::ga10x_mem::params(l.bytes.max(120))?;

    // 1. Private internal GSP-RM client, device, subdevice, and kernel-managed VA space.
    {
        let p = &mut pb.get()[..120];
        fw::zero(p);
        fw::wr32(p, 0, SCRUB_CLIENT).map_err(|_| EINVAL)?;
        fw::wr32(p, 4, u32::MAX).map_err(|_| EINVAL)?;
        fw::copy(&mut p[8..17], b"nvidia_rs");
        g.scrub.client_live = true;
        let st = g.rm_alloc(SCRUB_CLIENT, 0, SCRUB_CLIENT, 0, p)?;
        if st != 0 {
            g.scrub.client_live = false;
            return Err(EIO);
        }
    }
    for (parent, object, class, len) in [
        (SCRUB_CLIENT, SCRUB_DEVICE, 0x80u32, 0x38usize),
        (SCRUB_DEVICE, SCRUB_SUBDEV, 0x2080, 4),
        (SCRUB_DEVICE, SCRUB_VAS, 0x90f1, 0x38),
    ] {
        let p = &mut pb.get()[..len];
        fw::zero(p);
        let st = g.rm_alloc(SCRUB_CLIENT, parent, object, class, p)?;
        if st != 0 {
            return Err(EIO);
        }
    }

    let (st, root) = objs::vas_kernel_side(g, SCRUB_CLIENT, SCRUB_VAS, 0)?;
    if st != 0 {
        return Err(EIO);
    }

    // 2. Map 3 coherent sysmem pages (GPFIFO, pushbuffer, completion semaphore) into SCRUB_VAS.
    for page in 0..3u64 {
        g.mem.map4k(
            root,
            SCRUB_GPFIFO_VA + page * 0x1000,
            ring_dma + page * 0x1000,
            true,
        )?;
    }
    g.mem.fb_flush()?;
    g.mem.tlb_invalidate(root)?;

    // 3. Kernel-privileged CE channel under SCRUB_DEVICE with implicit physical TSG.
    {
        let p = &mut pb.get()[..l.bytes];
        fw::zero(p);
        let e = |_| EINVAL;
        fw::wr64(p, 0x08, SCRUB_GPFIFO_VA).map_err(e)?;
        fw::wr32(p, 0x10, GPFIFO_ENTRIES).map_err(e)?;
        let flags = (1u32 << 21) | ((chid / 8) << 12) | ((chid % 8) << 8) | (1 << 5);
        fw::wr32(p, 0x14, flags).map_err(e)?;
        fw::wr32(p, 0x1c, SCRUB_VAS).map_err(e)?;
        fw::wr32(p, l.engine_type, engine).map_err(e)?;
        objs::put_memdesc(p, l.instance_mem, g.scrub.inst_pa, 0x1000, 2, 1)?;
        objs::put_memdesc(p, l.userd_mem, g.scrub.userd_pa, 0x200, 2, 1)?;
        objs::put_memdesc(p, l.ramfc_mem, g.scrub.inst_pa, 0x200, 2, 1)?;
        objs::put_memdesc(p, l.mthdbuf_mem, g.scrub.mthd_pa, mthd_size, 1, 0)?;
        fw::wr32(p, l.h_phys_channel_group, SCRUB_GROUP).map_err(e)?;
        fw::wr32(p, l.internal_flags, 0x16).map_err(e)?; // PRIVILEGE KERNEL, notifiers NONE
        fw::wr32(p, l.process_id, unsafe { nv_rs_os_tgid() }).map_err(e)?;
        let st = g.rm_alloc(SCRUB_CLIENT, SCRUB_DEVICE, SCRUB_CHAN, chan_class, p)?;
        if st != 0 {
            return Err(EIO);
        }
        g.scrub.chan_live = true;
    }

    // 4. Allocate CE class object (`NVC0B5_ALLOCATION_PARAMETERS`: version=1, engineType=engine).
    {
        let mut ce_p = [0u8; 8];
        fw::wr32(&mut ce_p, 0, 1).map_err(|_| EINVAL)?;
        fw::wr32(&mut ce_p, 4, engine).map_err(|_| EINVAL)?;
        let st = g.rm_alloc(SCRUB_CLIENT, SCRUB_CHAN, SCRUB_CE, copy_class, &mut ce_p)?;
        if st != 0 {
            return Err(EIO);
        }
    }

    // 5. Schedule channel (`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE`: bEnable = 1).
    {
        let mut sched_p = [1u8, 0, 0];
        let st = g.rm_control(SCRUB_CLIENT, SCRUB_CHAN, 0xa06f_0103, &mut sched_p)?;
        if st != 0 {
            return Err(EIO);
        }
    }

    // 6. Self-test: SET_OBJECT(copy_class) on subchannel 4 + 1-word semaphore release (seq = 1).
    let dwords = unsafe {
        let words = &mut *core::ptr::addr_of_mut!(SCRUB_PB_WORDS);
        ce::encode_init_push_class(copy_class, SCRUB_SEM_VA, 1, words)
    }
    .ok_or(EINVAL)?;
    submit_and_wait(g, dwords, 1, INIT_TIMEOUT_US)?;

    g.scrub.state = STATE_ACTIVE;
    ga10x_gsp::note(
        g.pci,
        b"CE scrubber active (engine, class, chid, token)\0",
        u64::from(engine),
        u64::from(copy_class),
        u64::from(chid),
        u64::from(g.scrub.work_token),
    );
    Ok(())
}

#[inline(never)]
fn ensure_init(g: &mut Ga10xGpu) {
    if g.scrub.state != STATE_UNINIT {
        return;
    }
    if let Err(e) = init_inner(g) {
        ga10x_gsp::note(
            g.pci,
            b"CE scrubber disabled, falling back to CPU zero (errno, engine, class)\0",
            e as u64,
            u64::from(g.scrub.engine),
            u64::from(g.scrub.copy_class),
            0,
        );
        let _ = retire(g);
    }
}

/// Zeroes `[phys, phys + bytes)` of physical VRAM using the hardware CE scrubber when available,
/// falling back to `Ga10xMem::zero` (BAR1 / PRAMIN) if the CE scrubber is unavailable or cleanly
/// retired. Fails closed (`Err(ETIMEDOUT)`) if a timed-out CE submission cannot be retired.
#[inline(never)]
pub(crate) fn zero_vram(g: &mut Ga10xGpu, phys: u64, bytes: u64) -> Result<(), i32> {
    if bytes == 0 {
        return Ok(());
    }
    if g.scrub.state == STATE_UNINIT {
        ensure_init(g);
    }
    if g.scrub.state != STATE_ACTIVE {
        // A timed-out physical write can still target a range returned by a
        // later allocation. Retry retirement before exposing any new VRAM.
        if g.scrub.client_live && !retire(g) {
            return Err(ETIMEDOUT);
        }
        return g.mem.zero(phys, bytes);
    }

    let mut cur = phys;
    let mut rem = bytes;
    while rem > 0 {
        let seq = g.scrub.seq.wrapping_add(1).max(1);
        let encoded = unsafe {
            let words = &mut *core::ptr::addr_of_mut!(SCRUB_PB_WORDS);
            ce::encode_phys_memset_zero_push(cur, rem, SCRUB_SEM_VA, seq, true, true, words)
        };
        let Some((dwords, covered)) = encoded else {
            return g.mem.zero(cur, rem);
        };
        if dwords == 0 || covered == 0 {
            return g.mem.zero(cur, rem);
        }
        if let Err(e) = submit_and_wait(g, dwords, seq, SCRUB_TIMEOUT_US) {
            ga10x_gsp::error(
                g.pci,
                b"CE scrubber timeout/error, retiring (errno, phys, bytes, seq)\0",
                e as u64,
                cur,
                covered,
                u64::from(seq),
            );
            return if retire(g) {
                g.mem.zero(cur, rem)
            } else {
                Err(ETIMEDOUT)
            };
        }
        cur = cur.wrapping_add(covered);
        rem -= covered;
    }
    Ok(())
}

/// Tears down the CE scrubber channel and frees its GSP-RM client, VA space, VRAM, and DMA pages.
#[inline(never)]
pub(crate) fn teardown(g: &mut Ga10xGpu) {
    if g.scrub.state != STATE_UNINIT || g.scrub.client_live || g.scrub.ring.live {
        let _ = retire(g);
    }
}
