//! Synchronous TU116 allocation clears. The RM node lock serializes submissions,
//! completion and teardown. Based on nvdriver PR #932 (cf08d0e9), using the
//! current shared GSP kernel-channel constructor and its DMA lifetime rules.
use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{self as gsp, EINVAL, EIO, ETIMEDOUT};
use crate::ga10x_kchan::{self as channel, KchanConfig, KchanNotes, KernelCeChannel};
use core::sync::atomic::{fence, Ordering};
use nv_rs_core::gpu::{gv100_ce_scrub as ce, kchan::SCRUB_SPEC};

const GEO: nv_rs_core::gpu::kchan::Geometry = SCRUB_SPEC.geometry;
const SEM: u32 = GEO.zero_word.unwrap();
const SEM_VA: u64 = GEO.pb_va + SEM as u64;
const _: () = {
    assert!(GEO.fits() && GEO.gpfifo_entries.is_power_of_two());
    assert!(GEO.pb_va < (1 << 40) && ce::MAX_PUSH_DWORDS * 4 <= GEO.gpfifo_offset as usize);
    assert!(SEM >= GEO.gpfifo_offset + GEO.gpfifo_entries * 8);
};
// TU102 usermode doorbell (NV_VIRTUAL_FUNCTION_FULL_PHYS_OFFSET + DOORBELL)
// and NvControl.GPPut, as in the Turing submit path in #932.
const DOORBELL: u32 = 0x00bb_0090;
const GP_PUT: u64 = 0x8c;

static CONFIG: KchanConfig = KchanConfig {
    spec: SCRUB_SPEC,
    request_userd_sysmem: false,
    slot: |g| &mut g.scrub.ch,
    pick_ce: channel::pick_first_async_ce,
    notes: KchanNotes {
        copy_engine: b"scrub CE (engine, runlist, pbdma, grce)\0",
        chosen: b"scrub selected (ce, runlist, pbdma, engine)\0",
        rpc: b"scrub RPC (step, object, status, errno)\0",
        mapped: b"scrub mapped (dma, runs, pages, cache)\0",
        built: b"scrub built (chid, tsg, token, root)\0",
        userd: b"scrub USERD (sysmem, address, reason)\0",
        client_free: b"scrub FREE (status, errno)\0",
        free_unconfirmed: b"scrub FREE unconfirmed (chid, tsg)\0",
        tlb_failed: b"scrub invalidate failed (chid, tsg)\0",
        ids_kept: b"scrub retired (chid, tsg, instance)\0",
    },
};

/// One outstanding push per GPU. All-zero is the initial state.
pub(crate) struct Scrubber {
    ch: KernelCeChannel,
    words: [u32; ce::MAX_PUSH_DWORDS],
    put: u32,
    seq: u32,
    disabled: bool,
    // A physical CE write may still be in flight. All client-heap
    // consumers, including scanout, must reject reuse for this session.
    pub(crate) blocked: bool,
}

#[inline(never)]
fn submit(g: &mut Ga10xGpu, count: usize, seq: u32) -> Result<(), i32> {
    let s = &mut g.scrub;
    if count == 0 || count > s.words.len() || !s.ch.build.channel || s.ch.held || s.ch.userd_sysmem
    {
        return Err(EINVAL);
    }
    for (i, &word) in s.words[..count].iter().enumerate() {
        s.ch.pb_write(i as u32 * 4, word)?;
    }
    let entry = ce::encode_gpfifo_entry_user(GEO.pb_va, count as u32);
    let at = GEO.gpfifo_offset + s.put * 8;
    s.ch.pb_write(at, entry[0])?;
    s.ch.pb_write(at + 4, entry[1])?;
    // Never accept a stale completion, including after a sequence wrap.
    s.ch.pb_write(SEM, 0)?;
    fence(Ordering::SeqCst);
    let next = (s.put + 1) & (GEO.gpfifo_entries - 1);
    let put = s.ch.userd + GP_PUT;
    g.mem.wr32(put, next);
    if g.mem.rd32(put) != next {
        return Err(EIO);
    }
    g.mem.fb_flush()?;
    g.mem.regs.wr(DOORBELL, s.ch.token);
    if !gsp::poll_sleep(2_000_000, || s.ch.pb_read(SEM) == seq) {
        return Err(ETIMEDOUT);
    }
    fence(Ordering::Acquire);
    s.put = next;
    s.seq = seq;
    Ok(())
}

#[inline(never)]
fn clear(g: &mut Ga10xGpu, mut phys: u64, mut bytes: u64) -> Result<(), i32> {
    while bytes != 0 {
        let seq = g.scrub.seq.wrapping_add(1).max(1);
        let (words, done) =
            ce::encode_turing_zero_push(phys, bytes, SEM_VA, seq, &mut g.scrub.words)
                .ok_or(EINVAL)?;
        if done == 0 || done > bytes {
            return Err(EINVAL);
        }
        submit(g, words, seq)?;
        phys += done;
        bytes -= done;
    }
    Ok(())
}

/// Test the first allocation with nonzero markers at both ends. The allocation
/// is still private to RM. No caller receives it before the complete clear.
#[inline(never)]
fn first_clear(g: &mut Ga10xGpu, phys: u64, bytes: u64) -> Result<(), i32> {
    let class = g.ce_classes().ok_or(EINVAL)?.copy;
    let count = ce::encode_init_push_class(class, SEM_VA, 1, &mut g.scrub.words).ok_or(EINVAL)?;
    submit(g, count, 1)?;
    let last = phys + bytes - 4;
    g.mem.wr32(phys, 0xabcd_1234);
    g.mem.wr32(last, 0x5678_ef90);
    g.mem.fb_flush()?;
    if g.mem.rd32(phys) != 0xabcd_1234 || g.mem.rd32(last) != 0x5678_ef90 {
        return Err(EIO);
    }
    clear(g, phys, bytes)?;
    if g.mem.rd32(phys) != 0 || g.mem.rd32(last) != 0 {
        return Err(EIO);
    }
    gsp::note(
        g.pci,
        b"TU116 scrub verified (ce, class, chid, bytes)\0",
        g.scrub.ch.ce as u64,
        class as u64,
        g.scrub.ch.chid as u64,
        bytes,
    );
    Ok(())
}

#[inline(never)]
pub(crate) fn zero(g: &mut Ga10xGpu, phys: u64, bytes: u64) -> Result<(), i32> {
    if g.scrub.blocked {
        return Err(EIO);
    }
    let end = phys.checked_add(bytes).ok_or(EINVAL)?;
    if g.scrub.disabled
        || bytes < 0x1_0000
        || (phys | bytes) & 4095 != 0
        || phys < g.mem.client_base
        || end - 1 > g.mem.client_last
        || g.boot_id().chip_id != 0x168
        || g.gmc()
        || !crate::uvm_node::native_bar1_enabled()
    {
        return g.mem.zero(phys, bytes);
    }
    let result = if g.scrub.seq == 0 {
        if let Err(f) = channel::build(g, &CONFIG) {
            // The constructor owns rollback. No physical push has been issued.
            g.scrub.disabled = true;
            gsp::note(
                g.pci,
                b"TU116 scrub unavailable (step, status, errno)\0",
                f.step as u64,
                f.status as u64,
                channel::errno_note(Some(f.errno)),
                0,
            );
            return g.mem.zero(phys, bytes);
        }
        first_clear(g, phys, bytes)
    } else {
        clear(g, phys, bytes)
    };
    if let Err(e) = result {
        // A timeout can leave a physical write in flight. Never reuse the
        // buffer on the CPU until GSP free AND invalidation are confirmed.
        g.scrub.disabled = true;
        teardown(g);
        g.scrub.blocked = g.scrub.ch.build.client || g.scrub.ch.tlb_pending;
        gsp::error(
            g.pci,
            b"TU116 scrub failed (errno, seq, bytes, blocked)\0",
            e.unsigned_abs() as u64,
            g.scrub.seq as u64,
            bytes,
            g.scrub.blocked as u64,
        );
        if g.scrub.blocked {
            return Err(e);
        }
        return g.mem.zero(phys, bytes);
    }
    Ok(())
}

pub(crate) fn teardown(g: &mut Ga10xGpu) {
    if g.scrub.ch.build.client || g.scrub.ch.tlb_pending {
        // Never recycle a channel ID while a late event might name it.
        let _ = channel::release(g, &CONFIG);
    }
}

pub(crate) fn after_dma_stop(g: &mut Ga10xGpu) {
    g.scrub.ch.free_after_dma_stop();
}
