//! The GM204 direct (non-light-secure) FECS image load: stock 580.178.04
//! `_nv027341rm`, reached as the FECS ops slot `+0x80` that `_nv005875rm`
//! installs on its `bt{24,25}` branch — the branch HAL chip 0x19 (GM204)
//! takes. Stock never light-secures FECS/GPCCS on GM204 (no LS records,
//! RESULTS.md 2b/2c), so the falcons boot from the driver-written image.
//!
//! Evidence (disassembly of `nv-kernel.o_binary`, cache nvk-full.asm):
//!
//! * `_nv027631rm` (0x62b9d0): the falcon2 reset `0x409a3c =
//!   (read & 0xffffff00) | 0xc0` (the low byte cleared, then `or 0xc0`),
//!   tail-calling `_nv027634rm`. NOT part of GM204's ops table (no reference
//!   on this path), so GM204 does not reset here. Reproducing it on hardware
//!   additionally proved harmful: with the falcon not enabled, `0x409a3c`
//!   reads as a PRI fault (`0xbadf5040`, wpr0b probes) and writing the
//!   faulting value back leaves the CPU held in reset (`CPUCTL` read 0, the
//!   GPCCS block aliased faults). The driver-side reset is therefore not
//!   reproduced: GM204's flow is hook → load → start.
//! * `_nv027341rm` (0x629ed0), in order:
//!     1. read `0x409620`, keep the low byte — the IMEM capacity in 256-byte
//!        lines (`629f1e`..`629f56`, `movzbl %al`);
//!     2. `0x4091c0 = 0x1000000` (DMEM port control, bit 24), then one word
//!        per iteration of the DMEM image (`obj+1e0`, count `obj+1e8>>2` =
//!        rounded-to-4 bytes) to `0x4091c4` (`629f4c`..`629fc2`);
//!     3. `0x409180 = 0x1000000` (IMEM port control), `0x409188 = 0` (256-byte
//!        line index), then one word per instruction image byte word to
//!        `0x409184`; after every 64th word (`and $0x3f` of the count) the
//!        line counter increments and is written zero-extended to `0x409188`
//!        (`movzwl %r14w`) (`629fe2`..`62a0b2`);
//!     4. zero-fill: bound = `min(capacity_byte << 8, (loaded & !0xff) +
//!        0x200)` (compare `62a0c6`..`62a0cd`, `cmova` picks the smaller);
//!        skipped when bound <= loaded. Each 4-byte step writes 0 to
//!        `0x409184`; when the byte offset reaches a 256-byte boundary the
//!        line counter increments and is written (`62a0e0`..`62a12b`). An
//!        empty image takes the `62a1d0` path: bound = min(capacity, 0x200),
//!        offset 0 never bumps.
//!     5. the ops+0x70 hook: `_nv027634rm` (0x629e80) calls Graphics+0x1368
//!        — `_nv031679rm` (0x64b730; installed by `_nv005889rm` `c0658a` for
//!        chips 0x18..0x1f) = `write(0x409840 + 4*edx, ecx)` → with the
//!        hook's args (0, 0xffffffff): `0x409840 = 0xffffffff` — then writes
//!        `0x40910c = 0`. The Graphics+0x1368 call's other effect
//!        (`_nv020591rm` on the other object's table) is driver-internal
//!        deferred work; no falcon register is touched by it.
//!     6. `0x409100 = 2` (CPUCTL START). No BOOTVEC write anywhere.
//! * The `obj+1f0`/`obj+1f4` byte sums the original keeps feed only the RM
//!   debug print `_nv047869rm` (branches on the debug flags `+0x90e` /
//!   `+0x4de2`); they have no hardware effect and are not reproduced.
//!
//! GPCCS: the driver has **no** GPCCS image writer on this path — there is
//! no `0x40c1xx` IMEM/DMEM port write anywhere in the object. GPCCS's image
//! (FECS ops object `+1f8`, attached by `_nv033231rm`) is consumed by FECS
//! itself. The driver only clears the alias (`_nv027632rm`: `0x40c10c = 0`,
//! after the same Graphics+0x1368 call) and starts the CPU
//! (`_nv027637rm`): plain `0x40c100 = 2` outside the loaded state {2,3},
//! which takes the object `+0x5d8` hook and writes `0x40ca68 = 0x11`
//! instead. The bases come from `_nv027553rm`: `0x40c000`/`0x40c400`, or
//! `driver_state+0x1858 + 0xc000/0xc400` when that word is non-zero.
//!
//! Not reproduced: the driver-internal deferred-callback dispatch, the
//! byte-sum bookkeeping, and the multi-object plumbing of the original ops
//! table. What is reproduced is the exact falcon register sequence.
use super::gr_golden::Io;
use super::gr_images::Engine;

/// FECS falcon base `0x409000` and the registers of `_nv027341rm`.
pub const FECS_IMEM_CAPACITY: u32 = 0x0409_620;
pub const FECS_IMEM_CTRL: u32 = 0x0409_180;
pub const FECS_IMEM_DATA: u32 = 0x0409_184;
pub const FECS_IMEM_LINE: u32 = 0x0409_188;
pub const FECS_DMEM_CTRL: u32 = 0x0409_1c0;
pub const FECS_DMEM_DATA: u32 = 0x0409_1c4;
pub const FECS_CPUCTL: u32 = 0x0409_100;
/// Written 0 by the ops+0x70 hook before the start.
pub const FECS_CPUCTL_ALIAS: u32 = 0x0409_10c;
/// The +0x1368 hook's method-argument word 0 (`_nv031679rm` with idx 0).
pub const FECS_OS_DATA: u32 = 0x0409_840;
/// The falcon2 reset register (`_nv027631rm`).
pub const FECS2_RESET: u32 = 0x0409_a3c;
/// GPCCS falcon base `0x40c000` (the `_nv027553rm` default pair).
pub const GPCCS_CPUCTL: u32 = 0x040c_100;
pub const GPCCS_CPUCTL_ALIAS: u32 = 0x040c_10c;
/// `_nv027637rm`'s write on the loaded {2,3} path.
pub const GPCCS_REG_A68: u32 = 0x040c_a68;
/// The port control value both IMEM and DMEM writes use (bit 24 set).
pub const PORT_CTRL: u32 = 0x0100_0000;
/// The start bit of CPUCTL (`_nv027638rm` writes 2).
pub const CPUCTL_START: u32 = 2;

/// What the load did, for bring-up notes and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FecsLoadNotes {
    /// IMEM capacity in bytes (`(0x409620 & 0xff) << 8`).
    pub capacity_bytes: u32,
    /// DMEM words written (the rounded-to-4 data image).
    pub dmem_words: u32,
    /// IMEM instruction words written.
    pub imem_words: u32,
    /// Zero-fill bound (min of capacity and align+0x200).
    pub zero_bound: u32,
    /// Zero bytes actually written (bound - loaded, 0 when skipped).
    pub zero_bytes: u32,
}

/// The word iterator of the original: `count = rounded_bytes >> 2` words, the
/// tail below a full word zero-padded (never read past the borrowed region).
/// Byte-at-a-time so no memcpy reaches the kernel object.
fn words(image: &[u8], rounded_bytes: u32) -> impl Iterator<Item = u32> + '_ {
    let words = (rounded_bytes >> 2) as usize;
    (0..words).map(move |index| {
        let at = index * 4;
        let mut word = 0u32;
        for (lane, byte) in image[at..].iter().take(4).enumerate() {
            word |= u32::from(*byte) << (8 * lane);
        }
        word
    })
}

/// `_nv027341rm` with the `_nv027634rm` hook writes, in the original order.
/// No falcon2 reset: stock GM204's ops path never reaches `_nv027631rm` (see
/// the module notes), and on hardware the reset register reads as a PRI
/// fault before the falcon is enabled. `fecs` is the FECS engine view of the
/// selected netlist (`gr_images::Images::fecs`).
pub fn fecs_direct_load<I: Io>(io: &mut I, fecs: &Engine<'_>) -> FecsLoadNotes {
    // 1. The IMEM capacity byte.
    let capacity_bytes = (io.read32(FECS_IMEM_CAPACITY) & 0xff) << 8;
    // 2. DMEM control then the data words.
    io.write32(FECS_DMEM_CTRL, PORT_CTRL);
    let mut dmem_words = 0u32;
    for word in words(fecs.data.region.bytes, fecs.data.rounded_bytes) {
        io.write32(FECS_DMEM_DATA, word);
        dmem_words += 1;
    }
    // 3. IMEM control, line index 0, then the instruction words with the
    //    post-group line bumps.
    io.write32(FECS_IMEM_CTRL, PORT_CTRL);
    io.write32(FECS_IMEM_LINE, 0);
    let mut imem_words = 0u32;
    let mut line = 0u32;
    for word in words(
        fecs.instructions.region.bytes,
        fecs.instructions.rounded_bytes,
    ) {
        io.write32(FECS_IMEM_DATA, word);
        imem_words += 1;
        if imem_words & 63 == 0 {
            line += 1;
            io.write32(FECS_IMEM_LINE, line & 0xffff);
        }
    }
    // 4. The zero-fill bound and loop.
    let loaded = imem_words * 4;
    let align_bound = (loaded & 0xffff_ff00).wrapping_add(0x200);
    let zero_bound = capacity_bytes.min(align_bound);
    let mut zero_bytes = 0u32;
    let mut offset = loaded;
    while offset < zero_bound {
        if offset != 0 && offset & 0xff == 0 {
            line += 1;
            io.write32(FECS_IMEM_LINE, line & 0xffff);
        }
        io.write32(FECS_IMEM_DATA, 0);
        offset += 4;
        zero_bytes += 4;
    }
    // 5. The ops+0x70 hook's hardware writes: `0x409840 = 0xffffffff`
    //    (`_nv031679rm`, idx 0) and `0x40910c = 0`.
    io.write32(FECS_OS_DATA, 0xffff_ffff);
    io.write32(FECS_CPUCTL_ALIAS, 0);
    // 6. Start.
    io.write32(FECS_CPUCTL, CPUCTL_START);
    FecsLoadNotes {
        capacity_bytes,
        dmem_words,
        imem_words,
        zero_bound,
        zero_bytes,
    }
}

/// `_nv027632rm`'s register write (the Graphics+0x1368 deferred call before
/// it is driver-internal and not reproduced).
pub fn gpccs_clear_alias<I: Io>(io: &mut I) {
    io.write32(GPCCS_CPUCTL_ALIAS, 0);
}

/// `_nv027637rm`'s plain path: start the GPCCS CPU. Only valid once FECS has
/// loaded GPCCS's image — the driver writes no GPCCS image itself, so the
/// caller must have evidence the falcon is resident before starting it.
pub fn gpccs_start_loaded<I: Io>(io: &mut I) {
    io.write32(GPCCS_CPUCTL, CPUCTL_START);
}

#[cfg(test)]
#[path = "gr_fecs_direct_tests.rs"]
mod tests;
