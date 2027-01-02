// SPDX-License-Identifier: MIT
//! GM206 (`HAL 0x1c`) light-secure PMU RTOS start, direct-DMEM ACR RPC transport, and LS
//! FECS/GPCCS startup with real context-size discovery.
//!
//! Stock `580.178.04` ground truth for `GM200/GM204/GM206`:
//! - Direct DMEM queues (not FBQ): `OBJPMU+0x330 = _nv052500rm` leaves `PMU+0x58c == 0`.
//!   Command queue registers are `pmu_queue::GM200_QUEUES` (`head = 0x10a4a0`, `tail = 0x10a4b0`,
//!   `msgq = 0x10a4c8`/`0x10a4cc`).
//! - Plain DMEM port (no `0x10a268` boundary read or bit 28 protected mode): `OBJFALCON+0x1e0 =
//!   _nv028456rm` uses `falcon_dmem::Port::plain(0x10a000)`.
//! - Super-surface size: `pmu_surface_size::super_surface(0x1c, || false).bytes == 0x7_9500`
//!   (`0x7_a000` rounded to 4 KiB pages), mapped at `0x400_0000` (`SURFACE_VA`).
//! - Clock domain `0x13`: `ClockManager+0x138 = _nv020155rm`, `+0x198 = _nv021004rm`
//!   (`pmu_level::clock_domain_13_classified`).
//! - ACR RPCs (`_nv016743rm`): sent on DMEM queue 1 (`LPQ`) with `output_bytes = 0` and
//!   `request[4] = STATUS_PRESET` (`0x1b`): `Region(1, 0)`, `Bootstrap(FECS, true)`,
//!   `Bootstrap(GPCCS, true)`.
//! - Once `FECS` and `GPCCS` are verified in light-secure mode (`SCTL & 3 == 1`), the PMU is
//!   immediately reset so no RTOS remains running on laptop hardware while WPR1 stays locked.
use super::{
    bar0_poll::is_pri_fault_word,
    falcon_dmem::{self, Port},
    gsp_hs_falcon::flcn_off::FALCON_RM,
    legacy_hal::pre_gsp_boot::{
        push_fecs_method, start_falcon, start_loaded_gpccs_fecs, valid_legacy_fecs_ctx_size,
        FALCON_CPUCTL, FALCON_DMACTL_SCRUBBING, FECS_FALCON_BASE, FECS_METHOD_DISCOVER_IMAGE_SIZE,
        FECS_METHOD_DISCOVER_PM_IMAGE_SIZE, FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE,
        FECS_METHOD_WATCHDOG, GPCCS_FALCON_BASE, NV_PMC_ENABLE, NV_PMC_ENABLE_PMU_BIT,
        PMU_FALCON_BASE,
    },
    ofa_nvjpg::FALCON_SCTL_OFF,
    pmu_dmem,
    pmu_fbq::{self, bootstrap_request, region_request, FALCON_FECS, FALCON_GPCCS, STATUS_PRESET},
    pmu_init,
    pmu_irq_service::{BIT_MESSAGE, IRQSTAT},
    pmu_level::{clock_domain_13_classified, ClockDomain13, CLOCK_MUX},
    pmu_ls_start::{
        dmem_bytes, Arguments, ARGUMENT_BYTES, BOOT0, BOOTVEC, CPUCTL, CTXACK, DEBUG1, DMACTL,
        HWCFG, INSTANCE, IRQMCLR, IRQSCLR, ITFEN, MAILBOX0, OS, PMU_BASE, TRANSFER_INDEX,
    },
    pmu_queue::{Publisher, GM200_QUEUES},
    pmu_reply::{self, Message},
    pmu_sequence::{self, Sequences},
    registers::RegisterIo,
};
use crate::{le::idx, mmu::placement::DISPLAY_FUSE};
use nv_rs_abi::NvStatus;

/// `pmu_surface_size::super_surface(0x1c, || false).bytes`.
pub const GM206_SUPER_SURFACE_BYTES: u32 = 0x7_9500;
/// 128 x 4 KiB = 512 KiB (`0x8_0000 >= 0x7_a000`), fits inside a single 16 KiB `PdeSize::Eighth` PT.
pub const GM206_SURFACE_MAPPED_PAGES: u64 = 128;
/// 4 KiB-aligned surface size zeroed in VRAM before starting the PMU RTOS.
pub const GM206_SURFACE_ZERO_BYTES: u64 = 0x7_a000;
pub const GM206_SURFACE_VA: u64 = 0x400_0000;
/// `OS` (`0x10a080`) word matching the stock `580.178.04` GM206 PMU LS image.
pub const GM206_PMU_OS_VERSION: u32 = 0x249_8436;

/// Largest FECS context image accepted (12 MiB, matching `gp100_secure_boot::graphics`).
const MAX_IMAGE_BYTES: u32 = 0xc0_0000;
/// Watchdog timeout pushed to FECS before querying context sizes.
const WATCHDOG_DATA: u32 = 0x3fff_ffff;
const LIGHT_SECURE: u32 = 1;
const HALTED: u32 = 0x10;
const INSTANCE_VALID: u32 = 1 << 30;
const INSTANCE_BITS: u32 = 0x0fff_ffff | INSTANCE_VALID;
const TRANSFERS: [u32; 5] = [4, 0, 4, 5, 6];
const DEBUG_INDEX: u32 = PMU_BASE + 0x200;
const DEBUG_DATA: u32 = PMU_BASE + 0x20c;
const FECS_MAILBOX0: u32 = 0x0040_9800;
const WAIT_STEP_US: u32 = 100;
const WAIT_TIMEOUT_US: u32 = 2_000_000;
const WAIT_ITERS: u32 = WAIT_TIMEOUT_US / WAIT_STEP_US;
const SCRUB_ITERS: u32 = 10_000;
const REPLY_BYTES: usize = 32;
const DMA_INDEX_VIRTUAL: u32 = 1;

/// Heap-allocated working state keeping kernel stack frames small.
pub struct State {
    pub sequences: Sequences,
    pub scratch: [u8; pmu_init::MAX_FRAME],
    pub reply: [u8; REPLY_BYTES],
}

/// Resets an already-allocated [`State`] in place without constructing a stack temporary.
pub fn reset_state(state: &mut State) {
    state.sequences.reset_with_port(Port::plain(PMU_BASE));
    idx::zero(&mut state.scratch);
    idx::zero(&mut state.reply);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Stage {
    Handover = 1,
    Clock = 2,
    Arguments = 3,
    StartPmu = 4,
    WaitInit = 5,
    ReceiveInit = 6,
    RegionRpc = 7,
    BootstrapFecs = 8,
    BootstrapGpccs = 9,
    VerifyLs = 10,
    ResetPmu = 11,
    StartFalcons = 12,
    FecsReady = 13,
    DiscoverSizes = 14,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootError {
    pub stage: Stage,
    pub detail: u32,
}

/// [`BootError::detail`] of a bind wait that ran out; the wanted state is in the low bits.
const BIND_TIMEOUT: u32 = 0x00b1_0000;
/// [`BootError::detail`] of an IMEM/DMEM scrub wait that ran out.
const SCRUB_TIMEOUT: u32 = 0x00c0_0001;

impl BootError {
    /// Whether [`rebind_pmu_inst`] or [`reset_pmu`] failed because a bounded wait ran out.
    pub fn is_wait_timeout(self) -> bool {
        (self.stage == Stage::Handover && self.detail & 0xffff_0000 == BIND_TIMEOUT)
            || (self.stage == Stage::ResetPmu && self.detail == SCRUB_TIMEOUT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootNotes {
    pub clock_khz: u32,
    pub clock_mux: u32,
    pub falcon_value: u16,
    pub fecs_sctl: u32,
    pub gpccs_sctl: u32,
    pub fecs_cpuctl: u32,
    pub gpccs_cpuctl: u32,
    pub main_ctx: u32,
    pub zcull_ctx: u32,
    pub pm_ctx: u32,
}

const fn valid_bar0(value: u32) -> bool {
    !is_pri_fault_word(value)
}

fn read_valid<R: RegisterIo>(io: &mut R, reg: u32, stage: Stage) -> Result<u32, BootError> {
    let val = io.read32(reg).map_err(|st| BootError {
        stage,
        detail: 0x0080_0000 | st.0,
    })?;
    if !valid_bar0(val) {
        return Err(BootError {
            stage,
            detail: val & 0x00ff_ffff,
        });
    }
    Ok(val)
}

fn write_reg<R: RegisterIo>(io: &mut R, reg: u32, val: u32, stage: Stage) -> Result<(), BootError> {
    io.write32(reg, val).map_err(|st| BootError {
        stage,
        detail: 0x0080_0000 | st.0,
    })
}

fn instance_word(inst: u64) -> u32 {
    ((inst >> 12) as u32 & 0x0fff_ffff) | INSTANCE_VALID
}

fn write_transfers<R: RegisterIo>(io: &mut R, stage: Stage) -> Result<(), BootError> {
    for (index, &value) in TRANSFERS.iter().enumerate() {
        write_reg(io, TRANSFER_INDEX + index as u32 * 4, value, stage)?;
    }
    Ok(())
}

fn wait_bind_state<R: RegisterIo>(
    io: &mut R,
    want: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), BootError> {
    for _ in 0..SCRUB_ITERS {
        write_reg(io, DEBUG_INDEX, 0x30e, Stage::Handover)?;
        if let Ok(v) = io.read32(DEBUG_DATA) {
            if valid_bar0(v) && ((v >> 12) & 7) == want {
                return Ok(());
            }
        }
        delay_us(1);
    }
    Err(BootError {
        stage: Stage::Handover,
        detail: BIND_TIMEOUT | want,
    })
}

/// Binds a video-memory instance block to the Maxwell Gen2 PMU Falcon
/// (`gm200_pmu_flcn_bind_inst`), for the ACR load and the handover check.
///
/// Not shared with `gp100_secure_boot::pmu::bind`: that one needs a `Host` with a clock and a
/// scheduler, and its error has no [`Stage`] and detail for the bring-up note.
#[inline(never)]
pub fn rebind_pmu_inst<R: RegisterIo>(
    io: &mut R,
    pmu_inst: u64,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), BootError> {
    let itfen = read_valid(io, ITFEN, Stage::Handover)?;
    write_reg(io, ITFEN, itfen | 1, Stage::Handover)?;
    write_transfers(io, Stage::Handover)?;
    let dbg1 = read_valid(io, DEBUG1, Stage::Handover)?;
    write_reg(io, DEBUG1, dbg1 | (1 << 16), Stage::Handover)?;
    write_reg(io, INSTANCE, instance_word(pmu_inst), Stage::Handover)?;
    wait_bind_state(io, 5, delay_us)?;
    write_reg(io, IRQSCLR, 8, Stage::Handover)?;
    let ctxack = read_valid(io, CTXACK, Stage::Handover)?;
    write_reg(io, CTXACK, ctxack | 2, Stage::Handover)?;
    wait_bind_state(io, 0, delay_us)
}

#[inline(never)]
fn check_handover<R: RegisterIo>(
    io: &mut R,
    pmu_inst: u64,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), BootError> {
    let sctl = read_valid(io, PMU_BASE + FALCON_SCTL_OFF, Stage::Handover)?;
    let cpuctl = read_valid(io, CPUCTL, Stage::Handover)?;
    if (sctl & 3) != LIGHT_SECURE {
        return Err(BootError {
            stage: Stage::Handover,
            detail: sctl & 0xffff,
        });
    }
    if (cpuctl & HALTED) == 0 {
        return Err(BootError {
            stage: Stage::Handover,
            detail: 0x0001_0000 | (cpuctl & 0xffff),
        });
    }
    let inst_ok = io
        .read32(INSTANCE)
        .is_ok_and(|v| valid_bar0(v) && (v & INSTANCE_BITS) == instance_word(pmu_inst));
    if !inst_ok {
        rebind_pmu_inst(io, pmu_inst, delay_us)?;
    } else {
        let mut transfers_ok = true;
        for (index, &want) in TRANSFERS.iter().enumerate() {
            let reg = TRANSFER_INDEX + index as u32 * 4;
            if !io.read32(reg).is_ok_and(|v| v == want) {
                transfers_ok = false;
                break;
            }
        }
        if !transfers_ok {
            write_transfers(io, Stage::Handover)?;
        }
    }
    Ok(())
}

#[inline(never)]
fn read_pmu_clock<R: RegisterIo>(io: &mut R) -> Result<(u32, u32), BootError> {
    let mux = read_valid(io, CLOCK_MUX, Stage::Clock)?;
    match clock_domain_13_classified(io, false, false) {
        Ok(ClockDomain13::Khz(khz)) if khz != 0 => Ok((khz, mux)),
        _ => Err(BootError {
            stage: Stage::Clock,
            detail: mux & 0x00ff_ffff,
        }),
    }
}

#[inline(never)]
fn write_arguments<R: RegisterIo>(io: &mut R, clock_khz: u32) -> Result<u32, BootError> {
    let fuse = read_valid(io, DISPLAY_FUSE, Stage::Arguments)?;
    let hwcfg = read_valid(io, HWCFG, Stage::Arguments)?;
    let dmem = dmem_bytes(hwcfg);
    let offset = dmem.checked_sub(ARGUMENT_BYTES as u32).ok_or(BootError {
        stage: Stage::Arguments,
        detail: dmem,
    })?;
    let args = Arguments {
        cpu_frequency_hz: clock_khz.wrapping_mul(1000),
        surface_address: GM206_SURFACE_VA,
        surface_params: (DMA_INDEX_VIRTUAL << 29) | GM206_SUPER_SURFACE_BYTES,
        flags: if fuse & 1 == 0 { 4 } else { 0 },
        word_cb0: 0,
    }
    .to_bytes();
    let port = Port::plain(PMU_BASE);
    match falcon_dmem::write(io, port, offset, &args) {
        Ok(NvStatus::OK) => {}
        Ok(st) | Err(st) => {
            return Err(BootError {
                stage: Stage::Arguments,
                detail: st.0,
            });
        }
    }
    let mut rb = [0u8; ARGUMENT_BYTES];
    match falcon_dmem::read(io, port, offset, &mut rb) {
        Ok(NvStatus::OK) => {
            let mut wrong = 0u32;
            let mut hidden = 0u32;
            for (expected, actual) in args.as_chunks::<4>().0.iter().zip(rb.as_chunks::<4>().0) {
                let want = idx::u32(expected, 0);
                let got = idx::u32(actual, 0);
                if got != want {
                    wrong += 1;
                    if is_pri_fault_word(got) {
                        hidden += 1;
                    }
                }
            }
            if wrong != 0 && hidden != (ARGUMENT_BYTES / 4) as u32 {
                return Err(BootError {
                    stage: Stage::Arguments,
                    detail: 0x00a0_0000 | wrong,
                });
            }
        }
        Ok(st) | Err(st) => {
            return Err(BootError {
                stage: Stage::Arguments,
                detail: st.0,
            });
        }
    }
    Ok(dmem)
}

/// Require valid, idle DMA controls before using the graphics Falcons.
pub fn wait_graphics_scrub(
    io: &mut impl RegisterIo,
    include_pmu: bool,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    for _ in 0..SCRUB_ITERS {
        let mut idle = true;
        for reg in [FECS_FALCON_BASE + 0x10c, GPCCS_FALCON_BASE + 0x10c, DMACTL] {
            if reg == DMACTL && !include_pmu {
                break;
            }
            idle &= io
                .read32(reg)
                .is_ok_and(|word| valid_bar0(word) && word & FALCON_DMACTL_SCRUBBING == 0);
        }
        if idle {
            return Ok(());
        }
        delay_us(1);
    }
    Err(NvStatus(0xffff))
}

/// Quiesces and resets the GM206 PMU Falcon (`NV_PMC_ENABLE` bit 13 cycle + scrub wait +
/// `FALCON_RM = BOOT0`). Same steps as `gp100_secure_boot::pmu::reset`, and not shared with it
/// for the reason given at [`rebind_pmu_inst`].
#[inline(never)]
pub fn reset_pmu<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), BootError> {
    if let Ok(itfen) = io.read32(ITFEN) {
        if valid_bar0(itfen) {
            let _ = io.write32(ITFEN, itfen & !3);
        }
    }
    let _ = io.write32(IRQMCLR, u32::MAX);
    let pmc = read_valid(io, NV_PMC_ENABLE, Stage::ResetPmu)?;
    write_reg(
        io,
        NV_PMC_ENABLE,
        pmc & !NV_PMC_ENABLE_PMU_BIT,
        Stage::ResetPmu,
    )?;
    let off = read_valid(io, NV_PMC_ENABLE, Stage::ResetPmu)?;
    if (off & NV_PMC_ENABLE_PMU_BIT) != 0 {
        return Err(BootError {
            stage: Stage::ResetPmu,
            detail: off & 0x00ff_ffff,
        });
    }
    delay_us(10);
    write_reg(
        io,
        NV_PMC_ENABLE,
        off | NV_PMC_ENABLE_PMU_BIT,
        Stage::ResetPmu,
    )?;
    let _ = read_valid(io, NV_PMC_ENABLE, Stage::ResetPmu)?;
    let _ = io.write32(MAILBOX0, 0);
    let mut scrubbed = false;
    for _ in 0..SCRUB_ITERS {
        if let Ok(dma) = io.read32(DMACTL) {
            if valid_bar0(dma) && (dma & FALCON_DMACTL_SCRUBBING) == 0 {
                scrubbed = true;
                break;
            }
        }
        delay_us(1);
    }
    if !scrubbed {
        return Err(BootError {
            stage: Stage::ResetPmu,
            detail: SCRUB_TIMEOUT,
        });
    }
    let boot0 = read_valid(io, BOOT0, Stage::ResetPmu)?;
    write_reg(io, PMU_BASE + FALCON_RM, boot0, Stage::ResetPmu)
}

#[inline(never)]
fn wait_init_message<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), BootError> {
    for _ in 0..WAIT_ITERS {
        if matches!(pmu_dmem::messages_queued(io), Ok(true)) {
            return Ok(());
        }
        if let Ok(cpuctl) = io.read32(CPUCTL) {
            if valid_bar0(cpuctl) && (cpuctl & HALTED) != 0 {
                let mb0 = io.read32(MAILBOX0).unwrap_or(0);
                return Err(BootError {
                    stage: Stage::WaitInit,
                    detail: 0x00d0_0000 | (mb0 & 0xffff),
                });
            }
        }
        delay_us(WAIT_STEP_US);
    }
    let mb0 = io.read32(MAILBOX0).unwrap_or(0);
    Err(BootError {
        stage: Stage::WaitInit,
        detail: 0x00ee_0000 | (mb0 & 0xffff),
    })
}

fn clear_message_irq<R: RegisterIo>(io: &mut R) {
    if let Ok(irq) = io.read32(IRQSTAT) {
        if valid_bar0(irq) && (irq & BIT_MESSAGE) != 0 {
            let _ = io.write32(IRQSCLR, BIT_MESSAGE);
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn send_acr_rpc<R: RegisterIo>(
    io: &mut R,
    stage: Stage,
    init: &mut pmu_init::Init,
    publisher: &mut Publisher,
    reply_rx: &mut pmu_reply::Receiver,
    state: &mut State,
    mut request: [u8; pmu_fbq::ACR_REQUEST_BYTES],
    delay_us: &mut impl FnMut(u32),
) -> Result<(), BootError> {
    request[4] = STATUS_PRESET;
    let submitted = state
        .sequences
        .submit(
            init,
            publisher,
            io,
            pmu_sequence::Request {
                queue: 1,
                payload: &request,
                output_bytes: 0,
            },
        )
        .map_err(|err| {
            let code = match err {
                pmu_sequence::Error::Rejected(st) => 0x0010_0000 | (st.0 & 0xffff),
                pmu_sequence::Error::SequencesBusy => 0x0020_0001,
                pmu_sequence::Error::MemoryBusy => 0x0020_0002,
                pmu_sequence::Error::QueueFull => 0x0020_0003,
                pmu_sequence::Error::DeadlineExpired => 0x0020_0004,
                pmu_sequence::Error::PublisherFaulted(st) => 0x0030_0000 | (st.0 & 0xffff),
                pmu_sequence::Error::InFlight(_, st) => 0x0040_0000 | (st.0 & 0xffff),
                pmu_sequence::Error::HeadUncertain(_, st) => 0x0050_0000 | (st.0 & 0xffff),
            };
            BootError {
                stage,
                detail: code,
            }
        })?;
    for _ in 0..WAIT_ITERS {
        clear_message_irq(io);
        match reply_rx.receive(io, init.queues[2], &mut state.scratch) {
            Ok(Some(frame)) => match pmu_reply::classify(frame) {
                Ok(Message::Event(_)) => {}
                Ok(Message::Command { sequence, flags }) => {
                    if sequence != submitted.ticket.sequence {
                        return Err(BootError {
                            stage,
                            detail: 0x00e0_0000 | u32::from(sequence),
                        });
                    }
                    let fw_byte = {
                        let reply = state
                            .sequences
                            .read_reply(io, &init.command_memory, sequence, flags, &mut state.reply)
                            .map_err(|st| BootError {
                                stage,
                                detail: 0x0070_0000 | (st.0 & 0xffff),
                            })?;
                        reply[5]
                    };
                    let _ = state
                        .sequences
                        .retire(&mut init.command_memory, sequence, |_| Ok(()));
                    let fw_status = pmu_reply::firmware_status(fw_byte);
                    if fw_status != NvStatus::OK {
                        return Err(BootError {
                            stage,
                            detail: 0x00f0_0000 | u32::from(fw_byte),
                        });
                    }
                    return Ok(());
                }
                Err(st) => {
                    return Err(BootError {
                        stage,
                        detail: 0x0060_0000 | (st.0 & 0xffff),
                    });
                }
            },
            Ok(None) => {
                if let Ok(cpuctl) = io.read32(CPUCTL) {
                    if valid_bar0(cpuctl) && (cpuctl & HALTED) != 0 {
                        let mb0 = io.read32(MAILBOX0).unwrap_or(0);
                        return Err(BootError {
                            stage,
                            detail: 0x00d0_0000 | (mb0 & 0xffff),
                        });
                    }
                }
                delay_us(WAIT_STEP_US);
            }
            Err(st) => {
                return Err(BootError {
                    stage,
                    detail: 0x0061_0000 | (st.0 & 0xffff),
                });
            }
        }
    }
    Err(BootError {
        stage,
        detail: 0x00ee_0000,
    })
}

#[inline(never)]
fn wait_fecs_mailbox<R: RegisterIo>(
    io: &mut R,
    stage: Stage,
    ready: impl Fn(u32) -> bool,
    delay_us: &mut impl FnMut(u32),
) -> Result<u32, BootError> {
    for _ in 0..WAIT_ITERS {
        let val = io.read32(FECS_MAILBOX0).map_err(|st| BootError {
            stage,
            detail: 0x0080_0000 | st.0,
        })?;
        if valid_bar0(val) && ready(val) {
            return Ok(val);
        }
        delay_us(WAIT_STEP_US);
    }
    let fecs = io.read32(FECS_FALCON_BASE + FALCON_CPUCTL).unwrap_or(0);
    let gpccs = io.read32(GPCCS_FALCON_BASE + FALCON_CPUCTL).unwrap_or(0);
    Err(BootError {
        stage,
        detail: ((gpccs & 0xff) << 8) | (fecs & 0xff),
    })
}

#[inline(never)]
fn run_pmu_and_bootstrap<R: RegisterIo>(
    io: &mut R,
    dmem: u32,
    boot_vector: u32,
    state: &mut State,
    delay_us: &mut impl FnMut(u32),
) -> Result<(u16, u32, u32), BootError> {
    write_reg(io, BOOTVEC, boot_vector, Stage::StartPmu)?;
    start_falcon(io, PMU_FALCON_BASE).map_err(|_| BootError {
        stage: Stage::StartPmu,
        detail: 1,
    })?;
    write_reg(io, OS, GM206_PMU_OS_VERSION, Stage::StartPmu)?;

    wait_init_message(io, delay_us)?;
    clear_message_irq(io);

    let mut init_rx = pmu_init::Receiver::default();
    let mut init = pmu_dmem::receive_init_with_port(
        &mut init_rx,
        io,
        dmem,
        &mut state.scratch,
        Port::plain(PMU_BASE),
    )
    .map_err(|err| {
        let detail = match err {
            pmu_init::Error::Read(st) => 0x0010_0000 | (st.0 & 0xffff),
            pmu_init::Error::InvalidFrame => 0x0020_0001,
            pmu_init::Error::Firmware(code) => 0x00f0_0000 | u32::from(code),
            pmu_init::Error::InvalidDmem => 0x0020_0002,
            pmu_init::Error::CommandMemory(st) => 0x0030_0000 | (st.0 & 0xffff),
            pmu_init::Error::TailUncertain(st) => 0x0040_0000 | (st.0 & 0xffff),
            pmu_init::Error::AlreadyReceived => 0x0020_0003,
        };
        BootError {
            stage: Stage::ReceiveInit,
            detail,
        }
    })?;

    let mut publisher = Publisher::with_port(GM200_QUEUES, Port::plain(PMU_BASE));
    let mut reply_rx = pmu_reply::Receiver::with_port(Port::plain(PMU_BASE));
    state.sequences.reset_with_port(Port::plain(PMU_BASE));

    send_acr_rpc(
        io,
        Stage::RegionRpc,
        &mut init,
        &mut publisher,
        &mut reply_rx,
        state,
        region_request(1, 0),
        delay_us,
    )?;
    send_acr_rpc(
        io,
        Stage::BootstrapFecs,
        &mut init,
        &mut publisher,
        &mut reply_rx,
        state,
        bootstrap_request(FALCON_FECS, true),
        delay_us,
    )?;
    send_acr_rpc(
        io,
        Stage::BootstrapGpccs,
        &mut init,
        &mut publisher,
        &mut reply_rx,
        state,
        bootstrap_request(FALCON_GPCCS, true),
        delay_us,
    )?;

    let fecs_sctl = read_valid(io, FECS_FALCON_BASE + FALCON_SCTL_OFF, Stage::VerifyLs)?;
    let gpccs_sctl = read_valid(io, GPCCS_FALCON_BASE + FALCON_SCTL_OFF, Stage::VerifyLs)?;
    if (fecs_sctl & 3) != LIGHT_SECURE || (gpccs_sctl & 3) != LIGHT_SECURE {
        return Err(BootError {
            stage: Stage::VerifyLs,
            detail: ((gpccs_sctl & 0xffff) << 16) | (fecs_sctl & 0xffff),
        });
    }
    Ok((init.falcon_value, fecs_sctl, gpccs_sctl))
}

#[inline(never)]
fn start_and_discover_fecs<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<(u32, u32, u32, u32, u32), BootError> {
    start_loaded_gpccs_fecs(io).map_err(|_| BootError {
        stage: Stage::StartFalcons,
        detail: 1,
    })?;
    wait_fecs_mailbox(io, Stage::FecsReady, |v| (v & 1) != 0, delay_us)?;
    push_fecs_method(io, FECS_METHOD_WATCHDOG, WATCHDOG_DATA).map_err(|_| BootError {
        stage: Stage::DiscoverSizes,
        detail: 1,
    })?;
    let mut sizes = [0u32; 3];
    for (slot, method) in sizes.iter_mut().zip([
        FECS_METHOD_DISCOVER_IMAGE_SIZE,
        FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE,
        FECS_METHOD_DISCOVER_PM_IMAGE_SIZE,
    ]) {
        push_fecs_method(io, method, 0).map_err(|_| BootError {
            stage: Stage::DiscoverSizes,
            detail: method,
        })?;
        *slot = wait_fecs_mailbox(io, Stage::DiscoverSizes, |v| v != 0, delay_us)?;
        if !valid_legacy_fecs_ctx_size(*slot) || *slot > MAX_IMAGE_BYTES {
            return Err(BootError {
                stage: Stage::DiscoverSizes,
                detail: *slot & 0x00ff_ffff,
            });
        }
    }
    let fecs_cpuctl = io.read32(FECS_FALCON_BASE + FALCON_CPUCTL).unwrap_or(0);
    let gpccs_cpuctl = io.read32(GPCCS_FALCON_BASE + FALCON_CPUCTL).unwrap_or(0);
    Ok((sizes[0], sizes[1], sizes[2], fecs_cpuctl, gpccs_cpuctl))
}

/// Runs the full GM206 light-secure PMU -> FECS/GPCCS bootstrap sequence after `ACR_LOAD` has
/// locked WPR1 and left the PMU halted in light-secure mode.
///
/// The PMU is unconditionally reset on both success (after verifying FECS and GPCCS in LS mode)
/// and on any error after starting the PMU RTOS.
#[inline(never)]
pub fn bootstrap_fecs_gpccs<R: RegisterIo>(
    io: &mut R,
    pmu_inst: u64,
    boot_vector: u32,
    state: &mut State,
    delay_us: &mut impl FnMut(u32),
) -> Result<BootNotes, BootError> {
    check_handover(io, pmu_inst, delay_us)?;
    let (clock_khz, clock_mux) = read_pmu_clock(io)?;
    let dmem = write_arguments(io, clock_khz)?;

    let boot_res = run_pmu_and_bootstrap(io, dmem, boot_vector, state, delay_us);
    // Unconditionally reset the PMU RTOS once it has been started: FECS and GPCCS do not need it,
    // and halting it protects laptop power/voltage rails while WPR1 stays locked.
    let reset_res = reset_pmu(io, delay_us);
    reset_res?;
    let (falcon_value, fecs_sctl, gpccs_sctl) = boot_res?;

    let (main_ctx, zcull_ctx, pm_ctx, fecs_cpuctl, gpccs_cpuctl) =
        start_and_discover_fecs(io, delay_us)?;
    Ok(BootNotes {
        clock_khz,
        clock_mux,
        falcon_value,
        fecs_sctl,
        gpccs_sctl,
        fecs_cpuctl,
        gpccs_cpuctl,
        main_ctx,
        zcull_ctx,
        pm_ctx,
    })
}

#[cfg(test)]
#[path = "gm206_ls_boot_tests.rs"]
mod tests;
