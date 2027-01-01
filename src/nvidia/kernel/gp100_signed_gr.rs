//! Opt-in start of a GP100's graphics engine with signed firmware (module parameter
//! `gp100_signed_gr`, default 0).
//!
//! The pre-GSP path asks FECS for a context size without ever starting it. With the parameter on,
//! [`start`] runs `nv_rs_core::gpu::gp100_secure_boot`: the high-secure ACR on the PMU protects a
//! region of video memory that holds the firmware of FECS, GPCCS and the PMU, and the PMU's loads the
//! other two out of it. [`retire`] releases that region again, without which no other driver can
//! start the card.
//!
//! The firmware is that of driver 580.178.04 in `gp100.fw` ([`Records`]). Two files come from
//! linux-firmware's `nvidia/gp100`: the ACR's bootloader and its unload image, which releases the
//! region again (stock divergence SD-262).
use crate::{
    devinit_bringup::HeapBuf,
    firmware_pack::{FirmwareFile, LoadedPack},
    ga10x_gsp::Heap,
    gpu::{GpuLease, LockedGpuRegisters},
    gpu_registry::MAX_GPUS,
    pmu_bringup::RegsGoldenIo,
};
use core::{
    ffi::{c_void, CStr},
    mem::MaybeUninit,
    sync::atomic::{AtomicU64, Ordering},
};
use nv_rs_core::gpu::{
    firmware_pack::Pack,
    firmware_unpack::{self, Workspace},
    gp100_acr::{AcrFirmware, LoadRecords},
    gp100_gr_init::{self, Topology},
    gp100_inforom,
    ctxsw_dump::NV_PGRAPH_STATUS,
    gp100_open_loop::{Error as ClockError, OpenLoop, MAX_NDIV},
    gp100_secure_boot::{
        self as secure_boot,
        firmware::{boot_vector, PmuFirmware},
        graphics::ContextSizes,
        memory::{AcrImage, Images, Layout, REGION_BYTES, TABLE_BYTES},
        pmu::debug_mode,
        Error, Host, Session, Stage,
    },
    gr_golden::GoldenRegions,
    gr_netlist::{self, Netlist},
    pmu_fbq::Transport,
    pmu_pmgr::{IdlePstateGovernor, IdlePstateMode},
    registers::RegisterIo,
    thermal_power::{die_temperature_celsius, DieSensor},
    vbios_devinit::{parse_inforom_pbl_entries_with_checksum, PblEntries},
    wpr_blob::{self, Composed, Gp100Inputs, Placed},
};
use nv_rs_core::le::idx;

unsafe extern "C" {
    fn nv_rs_gp100_signed_gr() -> bool;
    fn nv_rs_gp100_gpc_ndiv() -> u32;
    fn nv_rs_idle_pstate() -> bool;
    fn nv_rs_idle_pstate_delay_s() -> u32;
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_gp100_check_stopped(pci: *mut c_void) -> i32;
    fn nv_rs_gp100_signed_gr_log(pci: *mut c_void, main: u32, zcull: u32, pm: u32);
    fn nv_rs_pci_signed_gr_begin(pci: *mut c_void) -> i32;
    fn nv_rs_pci_signed_gr_step(pci: *mut c_void) -> i32;
    fn nv_rs_pci_signed_gr_end(pci: *mut c_void);
    fn nv_rs_pci_bdf(
        pci: *mut c_void,
        domain: *mut u16,
        bus: *mut u8,
        device: *mut u8,
        function: *mut u8,
    ) -> bool;
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_legacy_fw_log(pci: *mut c_void, what: *const u8, err: i32);
    fn nv_rs_boot_input_sha256(buffer: *const c_void, bytes: usize, out: *mut [u8; 32]) -> i32;
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_os_schedule_tick();
}

/// What failed before the signed start wrote a register, a [`Prepare`] value, then the errno.
const NOTE_PREPARE_STEP: u32 = 0x4c47_0301;
/// [`check_in_use`] runs every 200 ms.
const CHECKS_PER_SECOND: u8 = 5;
/// The multiplier of the core clock after a move.
const NOTE_CLOCK: u32 = 0x4c47_0390;
/// The register and the word that ended the last move of a clock.
const NOTE_CLOCK_REGISTER: u32 = 0x4c47_0391;
const NOTE_CLOCK_WORD: u32 = 0x4c47_0392;
/// `gp100_gpc_ndiv` asked for more than [`MAX_NDIV`]: the multiplier asked for (SD-P100BOOST).
const NOTE_CLOCK_BOOST: u32 = 0x4c47_0393;
const NOTE_PREPARE_ERROR: u32 = 0x4c47_0302;

/// The numbers are those of the first code that started a Tesla P100 this way, so that logs stay
/// comparable. The gaps are steps this module does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum Prepare {
    /// PGRAPH's register list in the netlist is missing, or names other registers.
    NonContextList = 7,
    RegionImage = 8,
    LoadFirmware = 9,
    LoadImage = 10,
    UnloadFirmware = 11,
    PageTables = 12,
    /// The PMU's debug fuse, or its configuration word.
    DebugFuse = 13,
    /// The region has no place in this much video memory.
    VideoMemory = 14,
    /// `gp100.fw` is missing or no container, or an older one without the graphics records.
    Pack = 15,
    AcrRecords = 16,
    Netlist = 17,
    PmuFirmware = 18,
    /// The list of retired pages does not read, or one of them is where the region goes.
    RetiredPages = 19,
    /// A record of `gp100.fw` differs from its SHA-256, or the SHA-256 could not be computed.
    Checksum = 20,
    /// `p100_hbm_ndiv` asks for another memory clock.
    MemoryClock = 21,
    BootloaderFile = 0x100,
    UnloadFile = 0x101,
}

type Failed = (Prepare, i32);

/// The error number of [`Prepare::Checksum`] when a record is damaged.
const DAMAGED: i32 = -22;

const ACR_BOOTLOADER: &CStr = c"nvidia/gp100/acr/bl.bin";
const ACR_UNLOAD: &CStr = c"nvidia/gp100/acr/ucode_unload.bin";

/// The ACR's load image in `gp100.fw`: descriptor and size of the image, its layout, the production
/// and the debug signature, the patch location and the signature index.
const ACR_RECORDS: [(u32, usize); 6] = [
    (0x114_fb60, 0x3000),
    (0x114_fb78, 0x24),
    (0x114_fc50, 0x10),
    (0x114_fc68, 0x10),
    (0x114_fc80, 4),
    (0x114_fc98, 4),
];
const ACR_BYTES: usize = 0x304c;
/// Room for the decoded netlist.
const NETLIST_BYTES: usize = 0x2_0000;
/// Room for a decoded record of the region; the largest is the PMU's image with 0x2d000 bytes.
const REGION_RECORD_BYTES: usize = 0x4_0000;
/// The netlist regions `sw_bundle_init`, `sw_ctx_load`, `sw_non_ctx_load` and `sw_method_init`.
const REGION_BUNDLE_INIT: u32 = 4;
const REGION_CTX: u32 = 5;
const REGION_NONCTX: u32 = 6;
const REGION_METHOD_INIT: u32 = 7;
const PMU_HWCFG: u32 = 0x10_a108;

impl Host for LockedGpuRegisters {
    fn delay_us(&mut self, microseconds: u32) {
        // SAFETY: a bounded busy wait without arguments that could be invalid.
        unsafe { nv_rs_os_busy_us(microseconds) };
    }
    fn monotonic_ns(&mut self) -> u64 {
        crate::clock::LinuxClock.monotonic_ns()
    }
    fn tick(&mut self) {
        // SAFETY: the register lock is a mutex taken in process context, so its holder may sleep.
        unsafe { nv_rs_os_schedule_tick() };
    }
    fn note(&mut self, code: u32, value: u32) {
        // SAFETY: the token of the PCI function whose registers this guard holds locked.
        unsafe { nv_rs_bringup_note(self.pci_token(), code, value) };
    }
    fn before_step(&mut self, _stage: Stage) -> Result<(), Error> {
        step_gate(self.pci_token())
    }
    fn voltage_changed(&mut self) {
        publish_voltage_change(self.pci_token());
    }
}

/// Why this card may not take another firmware step: removed card, its own stop request, or a
/// stop that holds for every P100. `Ok` when it may.
fn step_gate(pci: *mut c_void) -> Result<(), Error> {
    // SAFETY: token of the adapter this guard holds.
    match unsafe { nv_rs_pci_signed_gr_step(pci) } {
        0 if STOPS.reason(card(pci)) == 0 => Ok(()),
        0 => Err(Error::Stopped),
        error => Err(step_error(error)),
    }
}

/// Stops every P100 as soon as one card sees a voltage register change. The stop is
/// published before that card's rollback, so another card refuses its next firmware step.
fn publish_voltage_change(pci: *mut c_void) {
    STOPS.add(card(pci), Stop::Voltage);
}

/// The error of a refused firmware step: removed card, or a stop request.
fn step_error(status: i32) -> Error {
    if status == -19 {
        Error::Absent
    } else {
        Error::Stopped
    }
}

/// Keeps the adapter's signed-start gate held from before any preparation write until
/// the start and its rollback return, so shutdown sees an in-flight start as active.
struct Active(*mut c_void);

impl Active {
    fn enter(pci: *mut c_void) -> Result<Self, i32> {
        // SAFETY: token of the live adapter the caller holds.
        match unsafe { nv_rs_pci_signed_gr_begin(pci) } {
            0 => Ok(Self(pci)),
            error => Err(error),
        }
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        // SAFETY: `enter` succeeded for this token and the gate is released once.
        unsafe { nv_rs_pci_signed_gr_end(self.0) };
    }
}

/// The records of `gp100.fw` that are used decoded.
struct Records {
    /// [`ACR_RECORDS`] one after the other.
    acr: HeapBuf,
    netlist: HeapBuf,
}

impl Records {
    #[inline(never)]
    fn decode(pack: &Pack<'_>) -> Result<Self, Failed> {
        // SAFETY: all-zero is a valid `Workspace`, which says so itself.
        let workspace = unsafe { Heap::<Workspace>::zeroed() };
        let mut workspace = workspace.ok_or((Prepare::AcrRecords, -12))?;
        let mut acr = HeapBuf::alloc(ACR_BYTES).ok_or((Prepare::AcrRecords, -12))?;
        let mut rest = acr.as_mut_slice();
        for &(descriptor, size) in &ACR_RECORDS {
            let (output, tail) = rest
                .split_at_mut_checked(size)
                .ok_or((Prepare::AcrRecords, -22))?;
            decode(pack, descriptor, output, workspace.get())
                .map_err(|error| (Prepare::AcrRecords, error))?;
            rest = tail;
        }
        let record = pack.descriptor(wpr_blob::GP100_NETLIST);
        let size = record.map_or(0, |record| record.header.decoded_size as usize);
        if size == 0 || size > NETLIST_BYTES {
            return Err((Prepare::Netlist, -22));
        }
        let mut netlist = HeapBuf::alloc(size).ok_or((Prepare::Netlist, -12))?;
        let output = netlist.as_mut_slice();
        decode(pack, wpr_blob::GP100_NETLIST, output, workspace.get())
            .map_err(|error| (Prepare::Netlist, error))?;
        Ok(Self { acr, netlist })
    }

    fn acr(&self) -> LoadRecords<'_> {
        let mut rest = self.acr.as_slice();
        let mut next = |index: usize| {
            let (record, tail) = rest.split_at(ACR_RECORDS[index].1);
            rest = tail;
            record
        };
        LoadRecords {
            image: next(0),
            layout: next(1),
            production: next(2),
            debug: next(3),
            patch_location: next(4),
            signature_index: next(5),
        }
    }

    /// One of the netlist's register lists; empty when it is not there.
    fn list(&self, id: u32) -> &[u8] {
        let bytes = self.netlist.as_slice();
        let limits = gr_netlist::Limits {
            max_bytes: bytes.len(),
            max_regions: 4096,
        };
        let netlist = Netlist::parse(bytes, limits).ok();
        let region = netlist.and_then(|netlist| netlist.get(id));
        region.map_or(&[], |region| region.bytes)
    }
}

/// Unpacks the records of the region once; the netlist is unpacked already. A checksum covers the
/// stored bytes, not the header that says how to unpack them.
#[inline(never)]
fn unpack_region_records(pack: &Pack<'_>) -> Result<(), i32> {
    // SAFETY: all-zero is a valid `Workspace`, which says so itself.
    let mut workspace = unsafe { Heap::<Workspace>::zeroed() }.ok_or(-12)?;
    let mut scratch = HeapBuf::alloc(REGION_RECORD_BYTES).ok_or(-12)?;
    let [_netlist, records @ ..] = &wpr_blob::GP100_IMAGE_RECORDS;
    for &descriptor in records {
        let record = pack.descriptor(descriptor).ok_or(-2)?;
        let size = record.header.decoded_size as usize;
        let output = scratch.as_mut_slice().get_mut(..size).ok_or(-22)?;
        decode(pack, descriptor, output, workspace.get())?;
    }
    Ok(())
}

/// Decodes a record of exactly the size of `output`.
#[inline(never)]
fn decode(
    pack: &Pack<'_>,
    descriptor: u32,
    output: &mut [u8],
    workspace: &mut Workspace,
) -> Result<(), i32> {
    let record = pack.descriptor(descriptor).ok_or(-2)?;
    let size = output.len();
    if record.header.decoded_size as usize != size {
        return Err(-22);
    }
    let limits = firmware_unpack::Limits {
        max_output: size,
        max_blocks: 4096,
        max_symbols: 1 << 24,
    };
    match firmware_unpack::unpack(record.header, record.stored, output, workspace, limits) {
        Ok(decoded) if decoded.bytes() == size => Ok(()),
        _ => Err(-22),
    }
}

/// Compares every record a start uses with the SHA-256 the extractor wrote for it. What reads the
/// records later would not notice each damage, a changed value in the netlist for one.
#[inline(never)]
fn compare_checksums(pack: &Pack<'_>) -> Result<(), Failed> {
    let acr = ACR_RECORDS.iter().map(|&(descriptor, _)| descriptor);
    for descriptor in acr.chain(wpr_blob::GP100_IMAGE_RECORDS) {
        // The caller knows that the image's records are there.
        let record = pack.descriptor(descriptor);
        let record = record.ok_or((Prepare::AcrRecords, -2))?;
        let (stored, mut sha256) = (record.stored, [0; 32]);
        // SAFETY: the bytes stay as they are while `pack` is borrowed, `sha256` is a local, and
        // `collect` runs in process context.
        let error = unsafe {
            nv_rs_boot_input_sha256(stored.as_ptr().cast(), stored.len(), &mut sha256)
        };
        if error != 0 {
            return Err((Prepare::Checksum, error));
        }
        if !idx::eq(&sha256, record.stored_sha256) {
            return Err((Prepare::Checksum, DAMAGED));
        }
    }
    Ok(())
}

/// Whether the module parameter `gp100_signed_gr` is on.
pub(super) fn enabled() -> bool {
    // SAFETY: gpu_owner.c returns a read-only (0400) module parameter; no argument, no state.
    unsafe { nv_rs_gp100_signed_gr() }
}

/// Whether the start may run on the board with PCI device id `device`: only the Tesla P100 PCIe
/// 16 GB has run it. The 12 GB and SXM2 boards have the same chip. On any other board it says so in
/// the log, and the caller takes the path of the parameter's value 0.
pub(super) fn board_tested(pci: *mut c_void, device: u16) -> bool {
    let tested = device == 0x15f8;
    if !tested {
        let what = c"gp100_signed_gr: not tested on this board, starting without it";
        log(pci, what, -95);
    }
    tested
}

/// The firmware of one start. Holding it needs no register access.
pub(super) struct Firmware {
    records: Records,
    bootloader: FirmwareFile,
    unload: FirmwareFile,
}

impl Firmware {
    #[inline(never)]
    fn load_acr(&self) -> Result<AcrFirmware<'_>, Failed> {
        AcrFirmware::from_records(&self.records.acr(), self.bootloader.bytes())
            .map_err(|_| (Prepare::LoadFirmware, -22))
    }

    #[inline(never)]
    fn unload_acr(&self) -> Result<AcrFirmware<'_>, Failed> {
        AcrFirmware::parse(self.unload.bytes(), self.bootloader.bytes())
            .map_err(|_| (Prepare::UnloadFirmware, -22))
    }

    /// PGRAPH's registers outside a context.
    fn sw_nonctx(&self) -> &[u8] {
        self.records.list(REGION_NONCTX)
    }
}

fn log(pci: *mut c_void, what: &CStr, error: i32) {
    // SAFETY: a NUL-terminated string and the token of the adapter the caller holds.
    unsafe { nv_rs_legacy_fw_log(pci, what.as_ptr().cast(), error) };
}

/// The region outlives the driver when its unload fails. Bounds that do not read count as protected.
fn log_protected(pci: *mut c_void) {
    let what = c"gp100_signed_gr: a video memory region is, or may be, STILL PROTECTED; cut the machine's power before NVIDIA's driver is loaded";
    log(pci, what, Error::Protected.errno());
}

/// A line for the log and its error number.
type Line = (&'static CStr, i32);

/// The reset that should have stopped the PMU failed. The lines about the voltage do not say
/// whether the PMU was stopped, because this one does.
const PMU_RUNS: Line = (
    c"gp100_signed_gr: the PMU was NOT STOPPED, its firmware may still change the voltage; end every program and shut the machine down",
    -5,
);

/// Why a card must not be started again before the module is loaded again. `gpu_owner.c` has a
/// text for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum Stop {
    /// A voltage register changed. This stops every GP100: the firmware is the same on all.
    Voltage = 1,
    /// The firmware did not do what was expected of it.
    Firmware = 2,
    /// The voltage registers do not read, so nobody knows whether they changed.
    Unreadable = 3,
    /// A register was not put back, or the region was not released. The next start would take what
    /// is there for the card's own value.
    Restore = 4,
}

impl Stop {
    fn of(session: &Session) -> Option<Self> {
        if session.voltage_changed() {
            Some(Self::Voltage)
        } else if session.distrusted() {
            Some(Self::Firmware)
        } else if session.unreadable() {
            Some(Self::Unreadable)
        } else if session.needs_stop() {
            Some(Self::Restore)
        } else {
            None
        }
    }
}

/// The stops since the module was loaded: 0, or a card and a [`Stop`]. Nothing takes one back.
struct Stops([AtomicU64; MAX_GPUS]);

static STOPS: Stops = Stops::new();

impl Stops {
    /// Stands for every card.
    const EVERY: u32 = u32::MAX;

    const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; MAX_GPUS])
    }

    fn add(&self, card: u32, stop: Stop) {
        let every = stop == Stop::Voltage;
        let card = if every { Self::EVERY } else { card };
        let entry = u64::from(card) << 32 | stop as u64;
        for slot in &self.0 {
            match slot.compare_exchange(0, entry, Ordering::AcqRel, Ordering::Acquire) {
                Err(taken) if (taken >> 32) as u32 != card => {}
                _ => return,
            }
        }
        // No slot is left, so every card stops.
        let entry = u64::from(Self::EVERY) << 32 | stop as u64;
        self.0[0].store(entry, Ordering::Release);
    }

    /// 0, or the first [`Stop`] that holds for `card`.
    fn reason(&self, card: u32) -> u32 {
        self.0
            .iter()
            .map(|slot| slot.load(Ordering::Acquire))
            .find(|&stop| stop != 0 && [card, Self::EVERY].contains(&((stop >> 32) as u32)))
            .map_or(0, |stop| stop as u32)
    }
}

/// The card's place in the machine, which stays the same when it is bound again, or
/// [`Stops::EVERY`] when nobody knows the place.
fn card(pci: *mut c_void) -> u32 {
    let (mut domain, mut bus, mut device, mut function) = (0u16, 0u8, 0u8, 0u8);
    // SAFETY: the token of an adapter the caller holds, and four locals.
    if !unsafe { nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut device, &mut function) } {
        return Stops::EVERY;
    }
    u32::from(domain) << 16 | u32::from(bus) << 8 | u32::from(device) << 3 | u32::from(function)
}

/// 0, or why this GP100 is not opened before the module is loaded again: a [`Stop`].
///
/// # Safety
/// `pci` is the token of a live adapter.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gp100_stop_reason(pci: *mut c_void) -> u32 {
    STOPS.reason(card(pci))
}

/// The end of a session that failed or was stopped. Only the session knows what the registers were,
/// so what was not put back gets one more try here. A region that is still protected does too: the
/// unload image does not run after a reset of GR that failed, and this call tries that reset again.
#[inline(never)]
fn finish<H: Host>(
    pci: *mut c_void,
    host: &mut H,
    session: &mut Session,
    unload: Option<AcrImage<'_>>,
) {
    if session.needs_stop() {
        // The session says below what is left.
        let _ = secure_boot::stop(host, session, unload);
    }
    if session.still_protected() {
        log_protected(pci);
    } else if session.needs_stop() {
        let what = c"gp100_signed_gr: the card's registers were NOT PUT BACK, see bringup note 4c470360; cut the machine's power before another driver uses the card";
        log(pci, what, -5);
    }
    if session.pmu_runs() {
        log(pci, PMU_RUNS.0, PMU_RUNS.1);
    }
    refuse_if_stopped(pci, session);
}

/// Refuses every later open when the session says that the card must not be started again.
fn refuse_if_stopped(pci: *mut c_void, session: &Session) {
    if let Some(stop) = Stop::of(session) {
        refuse(pci, stop);
    }
}

fn refuse(pci: *mut c_void, stop: Stop) {
    STOPS.add(card(pci), stop);
    let what = if stop == Stop::Voltage {
        c"gp100_signed_gr: STOPPED, every later open of a P100 is refused until the module is loaded again; look at the card first"
    } else {
        c"gp100_signed_gr: STOPPED, every later open of this card is refused until the module is loaded again; look at the card first"
    };
    log(pci, what, -5);
}

/// Notes and logs what failed before the signed start wrote a register.
fn report(pci: *mut c_void, (step, error): Failed) -> i32 {
    // SAFETY: the callers pass the token of the adapter they hold.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_PREPARE_STEP, step as u32);
        nv_rs_bringup_note(pci, NOTE_PREPARE_ERROR, error as u32);
    }
    let what = match step {
        // Its log line is out already.
        Prepare::Pack => return error,
        Prepare::Checksum if error == DAMAGED => {
            c"gp100_signed_gr: nvidia-rs/580.178.04/gp100.fw is damaged, a record does not match its checksum; extract it again (docs/INSTALL.md)"
        }
        Prepare::Checksum => {
            c"gp100_signed_gr: nvidia-rs/580.178.04/gp100.fw was not checked, the kernel computed no SHA-256 (CONFIG_CRYPTO_SHA256)"
        }
        Prepare::AcrRecords | Prepare::Netlist | Prepare::NonContextList => {
            c"gp100_signed_gr: nvidia-rs/580.178.04/gp100.fw lacks a usable record of the signed graphics start; extract it again (docs/INSTALL.md)"
        }
        Prepare::BootloaderFile => {
            c"gp100_signed_gr: nvidia/gp100/acr/bl.bin did not load; install linux-firmware's files for GP100"
        }
        Prepare::UnloadFile => {
            c"gp100_signed_gr: nvidia/gp100/acr/ucode_unload.bin did not load; install linux-firmware's files for GP100"
        }
        Prepare::LoadFirmware => {
            c"gp100_signed_gr: nvidia/gp100/acr/bl.bin or the ACR in gp100.fw is not usable"
        }
        Prepare::UnloadFirmware => {
            c"gp100_signed_gr: nvidia/gp100/acr/ucode_unload.bin is not usable"
        }
        Prepare::MemoryClock => {
            c"gp100_signed_gr: not started, the signed firmware and another memory clock (p100_hbm_ndiv, p100_hbm_ndiv_map) were never tried together; leave one of them out"
        }
        Prepare::VideoMemory => {
            c"gp100_signed_gr: not started, this much video memory has no place for the protected region"
        }
        Prepare::RetiredPages if error == -28 => {
            c"gp100_signed_gr: not started, a retired page of this card is where the protected region goes"
        }
        Prepare::RetiredPages => {
            c"gp100_signed_gr: not started, the list of retired pages does not read from the card's InfoROM"
        }
        Prepare::DebugFuse => c"gp100_signed_gr: not started, the PMU's registers do not read",
        Prepare::RegionImage
        | Prepare::LoadImage
        | Prepare::PageTables
        | Prepare::PmuFirmware => {
            c"gp100_signed_gr: not started, an image for the protected region was not made, see bringup note 4c470301"
        }
    };
    log(pci, what, error);
    error
}

/// Requests every firmware file and checks what a start uses of them, so that a missing or damaged
/// one fails the open before the card is set up. `pack` is the caller's `gp100.fw`, or the errno
/// that kept it from loading, which the caller has logged. `hbm_ndiv` is what `p100_hbm_ndiv` asks
/// for: anything but 0 is refused here, before the caller changes that clock.
/// # Safety
/// `pci` is the live adapter token of the calling owner, which is in sleepable process context
/// without spinlocks held.
pub(super) unsafe fn request(
    pci: *mut c_void,
    pack: Result<&LoadedPack, i32>,
    hbm_ndiv: u8,
) -> Result<Firmware, i32> {
    // Stock divergence SD-262.
    if hbm_ndiv != 0 {
        return Err(report(pci, (Prepare::MemoryClock, -22)));
    }
    // SAFETY: the caller's contract.
    unsafe { collect(pci, pack) }.map_err(|failed| report(pci, failed))
}

/// # Safety
/// As [`request`].
#[inline(never)]
unsafe fn collect(pci: *mut c_void, pack: Result<&LoadedPack, i32>) -> Result<Firmware, Failed> {
    let pack = pack.map_err(|error| (Prepare::Pack, error))?;
    let damaged = (Prepare::Checksum, DAMAGED);
    let pack = pack.pack().map_err(|_| damaged)?;
    let old = wpr_blob::Error::Unsupported(wpr_blob::Unsupported::Gp100GraphicsRecords);
    match wpr_blob::gp100_scratch_bytes(&pack) {
        Ok(_) => {}
        Err(error) if error == old => {
            // SAFETY: the text is NUL-terminated by its definition; `pci` is the caller's token.
            unsafe { nv_rs_legacy_fw_log(pci, wpr_blob::GP100_OLD_PACK_LOG.as_ptr(), -22) };
            return Err((Prepare::Pack, -22));
        }
        Err(_) => return Err(damaged),
    }
    compare_checksums(&pack)?;
    wpr_blob::check_gp100_stored_records(&pack).map_err(|_| (Prepare::AcrRecords, -22))?;
    let records = Records::decode(&pack)?;
    unpack_region_records(&pack).map_err(|error| (Prepare::AcrRecords, error))?;
    let file = |step, name: &CStr| {
        // SAFETY: the caller's contract; the name is NUL-terminated.
        unsafe { FirmwareFile::request(pci, name.as_ptr().cast()) }
            .map_err(|error| (step, error.errno()))
    };
    let firmware = Firmware {
        records,
        bootloader: file(Prepare::BootloaderFile, ACR_BOOTLOADER)?,
        unload: file(Prepare::UnloadFile, ACR_UNLOAD)?,
    };
    if !gp100_gr_init::sw_nonctx_ok(firmware.sw_nonctx()) {
        return Err((Prepare::NonContextList, -22));
    }
    firmware.load_acr()?;
    firmware.unload_acr()?;
    Ok(firmware)
}

/// FECS and GPCCS run, their context sizes are read, and the region is held until [`retire`].
#[must_use = "the region stays protected until `retire`"]
pub(super) struct SignedGr {
    /// Bytes of FECS's main context image.
    pub ctx_size: u32,
    sizes: ContextSizes,
    topology: Heap<Topology>,
    firmware: Firmware,
    unload_image: HeapBuf,
    held: Heap<Held>,
}

/// What [`retire`] has to undo. On the heap: with it in [`SignedGr`], a move of that one is a `memcpy`.
#[derive(Default)]
struct Held {
    session: Session,
    clocks: Clocks,
}

/// The open-loop clocks of the session (`gp100_gpc_ndiv`, stock divergence SD-5484).
#[derive(Default)]
struct Clocks {
    /// `None`: the clocks are as the VBIOS set them.
    clock: Option<OpenLoop>,
    /// A step failed, or the voltage is in doubt: from now on the clocks only go back. A restore
    /// that fails is tried again at the next check and at the release.
    lowering: bool,
    /// The error the log showed last, so that a restore tried every 200 ms says it once.
    shown: Option<ClockError>,
    /// `gp100_gpc_ndiv` at the start: where the clocks go again when work comes back after idle.
    wanted: u16,
    /// The VBIOS's clocks while the card has no work (`idle_pstate`, stock divergence SD-P100IDLE).
    idle: Idle,
}

/// The idle drop of the raised clocks (stock divergence SD-P100IDLE). Stock's Tesla P100 stays in
/// P0 and runs its core at 405 MHz, the VBIOS's clock, while it has no work, and at its application
/// clock while it has some (`docs/FIELD-REPORT-tesla-p100-stock-baseline.md`, "Clocks, power and
/// temperature" [O]). The raised clocks do the same here: master's idle governor
/// ([`IdlePstateGovernor`], `idle_pstate` and `idle_pstate_delay_s`) puts the VBIOS's words back
/// after that many seconds without work, and the first check with work raises them again.
#[derive(Default)]
struct Idle {
    governor: IdlePstateGovernor,
    /// `rmapi_node::gpu_activity_epoch` at the last check.
    epoch: u32,
    /// Checks since the governor's last second: it counts seconds, the checks come every 200 ms.
    checks: u8,
    /// The clocks are the VBIOS's because the card had no work, not because of an error.
    parked: bool,
}

impl Clocks {
    fn report<H: Host>(&mut self, pci: *mut c_void, host: &mut H, error: ClockError) {
        if self.shown != Some(error) {
            self.shown = Some(error);
            clock_error(pci, host, error);
        }
    }
}

impl SignedGr {
    /// The one line of a start that worked.
    pub(super) fn log_running(&self, pci: *mut c_void) {
        let ContextSizes { main, zcull, pm } = self.sizes;
        // SAFETY: the caller passes the token of the adapter it holds; the rest are numbers.
        unsafe { nv_rs_gp100_signed_gr_log(pci, main, zcull, pm) };
    }

    pub(super) fn topology(&self) -> &Topology {
        self.topology.as_ref()
    }

    /// The input of `gr_golden::gp100`: the geometry with `sw_ctx_load`, `sw_bundle_init` and
    /// `sw_method_init`. A list that the netlist does not have is empty, and the save refuses it.
    pub(super) fn golden_regions(&self) -> GoldenRegions<'_> {
        let records = &self.firmware.records;
        let mut regions = self.topology().regions();
        regions.sw_ctx_load = records.list(REGION_CTX);
        regions.sw_bundle_init = records.list(REGION_BUNDLE_INIT);
        regions.sw_method_init = records.list(REGION_METHOD_INIT);
        regions
    }
}

/// A default value, written in place: it is too large for the kernel's stack.
#[inline(never)]
fn on_heap<T: Default>() -> Option<Heap<T>> {
    // SAFETY: `MaybeUninit` takes any bit pattern, and the storage becomes one of `T` only after
    // the value was written.
    unsafe {
        let mut storage = Heap::<MaybeUninit<T>>::zeroed()?;
        storage.get().as_mut_ptr().write(T::default());
        Heap::from_raw(storage.into_raw().cast())
    }
}

/// The InfoROM's list of retired pages, as stored and as read.
struct PageList {
    object: [u8; 1536],
    entries: PblEntries,
}

/// The region's place in `vram_bytes` of video memory. There is only one, so the start is refused
/// when a page of it is retired, with ECC or without. It is also refused when the list does not
/// read: whether the memory is good would only show after the region is protected (stock divergence
/// SD-262).
#[inline(never)]
fn place(vram_bytes: u64, rom: impl FnMut(u64) -> Option<u32>) -> Result<Layout, Failed> {
    let layout = Layout::new(vram_bytes, &[]).ok_or((Prepare::VideoMemory, -28))?;
    // SAFETY: all-zero is a valid `PageList`: integers only.
    let list = unsafe { Heap::<PageList>::zeroed() };
    let mut list = list.ok_or((Prepare::RetiredPages, -12))?;
    let PageList { object, entries } = list.get();
    let unreadable = (Prepare::RetiredPages, -5);
    let bytes = match gp100_inforom::read_pbl_checked_presence(rom, object) {
        gp100_inforom::BlockFsPblRead::FoundClean(bytes) => bytes,
        // Every outcome without a readable list is refused, including the
        // confirmed-absent area: the layout has no retirement list to work
        // from, and whether the memory is good would only show after the
        // region is protected (SD-262).
        gp100_inforom::BlockFsPblRead::FoundFallback(_)
        | gp100_inforom::BlockFsPblRead::NotPresent
        | gp100_inforom::BlockFsPblRead::AbsentInArea
        | gp100_inforom::BlockFsPblRead::Failed => return Err(unreadable),
    };
    let object = object.get(..bytes).ok_or(unreadable)?;
    // Each block of the file system has a checksum, so nobody keeps that of the object up to date.
    parse_inforom_pbl_entries_with_checksum(object, false, entries).map_err(|_| unreadable)?;
    let with_ecc = entries.ecc_on.iter().take(entries.count);
    let without = entries.ecc_off.iter().take(entries.count);
    for &page in with_ecc.chain(without) {
        let retired = [u64::from(page) << 12];
        Layout::new(vram_bytes, &retired).ok_or((Prepare::RetiredPages, -28))?;
    }
    Ok(layout)
}

/// The buffers of one start. The WPR image leaves out the host's copies of the files.
struct Buffers {
    region: HeapBuf,
    tables: HeapBuf,
    load: HeapBuf,
    unload: HeapBuf,
}

/// An empty description. A value of its size must not be moved in the kernel.
#[inline(never)]
fn empty_description() -> Option<Heap<Composed>> {
    // SAFETY: only `Composed` is not all-zero valid, and every field of it is written here.
    unsafe {
        let mut storage = Heap::<MaybeUninit<Composed>>::zeroed()?;
        let composed = storage.get().as_mut_ptr();
        (&raw mut (*composed).total_bytes).write(0);
        (&raw mut (*composed).count).write(0);
        (&raw mut (*composed).request.logical_bytes).write(0);
        (&raw mut (*composed).request.allocation_bytes).write(0);
        (&raw mut (*composed).request.alignment).write(0);
        (&raw mut (*composed).request.attributes).write([0, 0]);
        for index in 0..wpr_blob::MAX_CLIENTS {
            // hygiene-allow: without it the compiler may turn the loop into a call of `memset`.
            let client: Option<Placed> = core::hint::black_box(None);
            (&raw mut (*composed).clients[index]).write(client);
        }
        Heap::from_raw(storage.into_raw().cast())
    }
}

/// The region: GPCCS, FECS and the PMU's firmware.
#[inline(never)]
fn region_image(
    pack: &Pack<'_>,
    layout: Layout,
    debug: bool,
    pmu_hwcfg: u32,
) -> Result<HeapBuf, i32> {
    let inputs = Gp100Inputs {
        region_base: layout.wpr(),
        pmu_debug_word: if debug { 1 << 20 } else { 0 },
        pmu_hwcfg,
    };
    let scratch_bytes = wpr_blob::gp100_scratch_bytes(pack).map_err(|_| -22)?;
    let mut scratch = HeapBuf::alloc(scratch_bytes).ok_or(-12)?;
    let mut region = HeapBuf::alloc(REGION_BYTES as usize).ok_or(-12)?;
    // SAFETY: all-zero is a valid `Workspace`, which says so itself.
    let mut workspace = unsafe { Heap::<Workspace>::zeroed() }.ok_or(-12)?;
    let mut composed = empty_description().ok_or(-12)?;
    wpr_blob::compose_gp100_into(
        pack,
        &inputs,
        workspace.get(),
        scratch.as_mut_slice(),
        region.as_mut_slice(),
        composed.get(),
    )
    .map_err(|_| -22)?;
    let composed = composed.as_ref();
    if composed.count != 3 || composed.total_bytes > REGION_BYTES {
        return Err(-27);
    }
    Ok(region)
}

/// The PMU's configuration word, with the size of its memories.
fn pmu_hwcfg(host: &mut impl Host) -> Result<u32, i32> {
    secure_boot::read(host, PMU_HWCFG).map_err(Error::errno)
}

#[inline(never)]
fn prepare(
    region: impl FnOnce() -> Result<HeapBuf, i32>,
    layout: Layout,
    debug: bool,
    load: &AcrFirmware<'_>,
    unload: &AcrFirmware<'_>,
) -> Result<Buffers, Failed> {
    let image = |step, bytes, fill: &dyn Fn(&mut [u8]) -> bool| {
        let mut buffer = HeapBuf::alloc(bytes).ok_or((step, -12))?;
        if fill(buffer.as_mut_slice()) {
            Ok(buffer)
        } else {
            Err((step, -22))
        }
    };
    Ok(Buffers {
        region: region().map_err(|error| (Prepare::RegionImage, error))?,
        tables: image(Prepare::PageTables, TABLE_BYTES, &|buffer| {
            layout.page_tables(buffer).is_ok()
        })?,
        load: image(Prepare::LoadImage, load.image_size(), &|buffer| {
            let (shadow, wpr) = (layout.shadow(), layout.wpr());
            load.load_image_with_shadow(shadow, wpr, REGION_BYTES, debug, buffer)
                .is_ok()
        })?,
        unload: image(Prepare::UnloadFirmware, unload.image_size(), &|buffer| {
            unload.unload_image(debug, buffer).is_ok()
        })?,
    })
}

/// Starts FECS and GPCCS. On an error nothing is held: the falcons are stopped and the region is
/// released again, or the log says that it is not. No channel may exist.
#[inline(never)]
pub(super) fn start(
    guard: &mut LockedGpuRegisters,
    firmware: Firmware,
    pack: Option<&LoadedPack>,
    vram_bytes: u64,
) -> Result<SignedGr, i32> {
    let pci = guard.pci_token();
    // Another card, or an earlier session of this one, may have stopped it since this open began.
    // SAFETY: the token of the adapter this guard holds.
    match unsafe { nv_rs_gp100_check_stopped(pci) } {
        0 => {}
        error => return Err(error),
    }
    let _active = match Active::enter(pci) {
        Ok(active) => active,
        Err(error) => {
            if error == Error::Stopped.errno() {
                log(pci, c"gp100_signed_gr: not started, a stop was requested", error);
            }
            return Err(error);
        }
    };
    #[cfg(test)]
    if tests::start_works() {
        let mut started = tests::running(firmware);
        // SAFETY: reads a module parameter.
        started.held.get().clocks = raise_clocks(pci, guard, unsafe { nv_rs_gp100_gpc_ndiv() });
        return Ok(started);
    }
    let failed = |failed: Failed| report(pci, failed);
    let load = firmware.load_acr().map_err(failed)?;
    let unload = firmware.unload_acr().map_err(failed)?;
    let layout = place(vram_bytes, |address| guard.read(address as u32).ok()).map_err(failed)?;
    let debug = debug_mode(guard).map_err(|error| failed((Prepare::DebugFuse, error.errno())))?;
    let hwcfg = pmu_hwcfg(guard).map_err(|error| failed((Prepare::DebugFuse, error)))?;
    let region = || {
        let pack = pack.and_then(|pack| pack.pack().ok()).ok_or(-22)?;
        region_image(&pack, layout, debug, hwcfg)
    };
    let buffers = prepare(region, layout, debug, &load, &unload).map_err(failed)?;
    let boot_vector = boot_vector(buffers.region.as_slice())
        .ok_or_else(|| failed((Prepare::PmuFirmware, -22)))?;
    let no_memory = || failed((Prepare::PmuFirmware, -12));
    let mut transport = on_heap::<Transport>().ok_or_else(no_memory)?;
    let mut held = on_heap::<Held>().ok_or_else(no_memory)?;
    // SAFETY: `Topology` holds only integers, for which all zeros is a value.
    let mut topology = unsafe { Heap::<Topology>::zeroed() }.ok_or_else(no_memory)?;
    let pmu = PmuFirmware {
        boot_vector,
        transport: transport.get(),
    };
    let images = Images {
        region: buffers.region.as_slice(),
        tables: buffers.tables.as_slice(),
        load: AcrImage {
            bytes: buffers.load.as_slice(),
            firmware: &load,
        },
        unload: AcrImage {
            bytes: buffers.unload.as_slice(),
            firmware: &unload,
        },
    };
    let mut started = secure_boot::start(guard, &mut held.get().session, layout, &images, pmu, |guard| {
        *topology.get() = gp100_gr_init::init(&mut RegsGoldenIo(guard), firmware.sw_nonctx())?;
        Ok(())
    });
    // A stop posted during the last step must not report a running engine.
    if started.is_ok() {
        if let Err(error) = step_gate(pci) {
            // The last step already wrote the region, so stop it here and let
            // `start_failed`/`finish` retry anything that remains while keeping
            // the stop request as the error.
            let _ = secure_boot::stop(guard, &mut held.get().session, Some(images.unload));
            started = Err(error);
        }
    }
    let unload = images.unload;
    let sizes = started.map_err(|error| start_failed(guard, &mut held.get().session, unload, error))?;
    // SAFETY: reads a module parameter.
    held.get().clocks = raise_clocks(pci, guard, unsafe { nv_rs_gp100_gpc_ndiv() });
    Ok(SignedGr {
        ctx_size: sizes.main,
        sizes,
        topology,
        firmware,
        unload_image: buffers.unload,
        held,
    })
}

/// The temperature of the chip, in whole degrees.
fn celsius(io: &mut impl RegisterIo) -> Option<i32> {
    die_temperature_celsius(Some(DieSensor::Indexed), |register| {
        io.read32(register).unwrap_or(u32::MAX)
    })
}

/// Moves the core clock from the 405 MHz of the VBIOS to multiplier `wanted` (stock divergence
/// SD-5484). Without that the card works too, so an error only gets a line in the log.
#[inline(never)]
fn raise_clocks<H: Host>(pci: *mut c_void, host: &mut H, wanted: u32) -> Clocks {
    let mut slot = Clocks::default();
    if wanted == 0 {
        return slot;
    }
    let wanted = u16::try_from(wanted).unwrap_or(u16::MAX);
    if wanted > MAX_NDIV {
        boost_refused(pci, host, wanted);
    }
    slot.wanted = wanted;
    // SAFETY: the token of the adapter the caller holds.
    slot.idle.epoch = crate::rmapi_node::gpu_activity_epoch(unsafe { nv_rs_pci_gpu_id(pci) });
    match OpenLoop::find(host, wanted) {
        Ok(clocks) => {
            slot.clock = Some(clocks);
            settle_clocks(pci, host, &mut slot);
        }
        Err(error) => slot.report(pci, host, error),
    }
    slot
}

/// A core clock above [`MAX_NDIV`] needs more than the boot voltage, and that voltage has to come
/// from this card's VBIOS V/F curve (stock divergence SD-P100BOOST). The curve does not decode yet:
/// the P100's VFE tables use `EQU_QUADRATIC_FXP`, whose coefficient format is not known
/// (`gp100_vfe`), and the LOGIC rail's regulator has a device type that no open source names
/// (`gp100_voltage::DEVICE_TYPE_1`). So the request runs at [`MAX_NDIV`], no voltage is written,
/// and the log says so, once per start.
#[inline(never)]
fn boost_refused<H: Host>(pci: *mut c_void, host: &mut H, wanted: u16) {
    host.note(NOTE_CLOCK_BOOST, u32::from(wanted));
    let what = c"gp100_clock: a core clock above 80 (1012.5 MHz) needs a voltage from this card's VBIOS V/F curve, which does not decode yet; it runs at 80 and no voltage is written, asked for";
    log(pci, what, i32::from(wanted));
}

/// Follows the temperature. After an error the clocks go back to those of the VBIOS and stay there.
#[inline(never)]
fn settle_clocks<H: Host>(pci: *mut c_void, host: &mut H, slot: &mut Clocks) {
    if slot.lowering {
        let _ = lower_clocks(pci, host, slot);
        return;
    }
    let Some(clocks) = slot.clock.as_mut() else { return };
    let before = clocks.ndiv();
    let degrees = celsius(host);
    match clocks.settle(host, degrees, H::delay_us) {
        Ok(()) if clocks.ndiv() == before => {}
        Ok(()) => {
            host.note(NOTE_CLOCK, u32::from(clocks.ndiv()));
            let what = if clocks.ndiv() > before {
                c"gp100_clock: raised at the voltage of the VBIOS, the core clock in steps of 12.656 MHz"
            } else {
                c"gp100_clock: lowered, the chip is hot or its temperature does not read, the core clock in steps of 12.656 MHz"
            };
            log(pci, what, i32::from(clocks.ndiv()));
        }
        Err(error) => {
            slot.report(pci, host, error);
            let _ = lower_clocks(pci, host, slot);
        }
    }
}

/// Whether the card has work: an RM call that scheduled some since the last check
/// (`rmapi_node::gpu_activity_epoch`), or graphics/compute busy now. A status that does not read
/// counts as work, so that a card in doubt keeps its clocks.
fn has_work<H: Host>(pci: *mut c_void, host: &mut H, idle: &mut Idle) -> bool {
    // SAFETY: the token of the adapter the caller holds.
    let epoch = crate::rmapi_node::gpu_activity_epoch(unsafe { nv_rs_pci_gpu_id(pci) });
    let scheduled = epoch != idle.epoch;
    idle.epoch = epoch;
    scheduled || host.read32(NV_PGRAPH_STATUS) != Ok(0)
}

/// One 200 ms check of the raised clocks: master's idle governor decides from the load whether
/// they belong at the VBIOS's (no work for `idle_pstate_delay_s`) or raised, and a raised clock
/// then follows the temperature. Stock divergence SD-P100IDLE.
#[inline(never)]
fn follow_load<H: Host>(pci: *mut c_void, host: &mut H, slot: &mut Clocks) {
    if slot.lowering || slot.wanted == 0 {
        settle_clocks(pci, host, slot);
        return;
    }
    let busy = has_work(pci, host, &mut slot.idle);
    // The seconds without work count from the last check with work.
    slot.idle.checks = if busy { 0 } else { slot.idle.checks + 1 };
    let second = slot.idle.checks >= CHECKS_PER_SECOND;
    if second {
        slot.idle.checks = 0;
    }
    // SAFETY: both read a module parameter.
    let (enabled, delay_s) = unsafe { (nv_rs_idle_pstate(), nv_rs_idle_pstate_delay_s()) };
    let mut governor = slot.idle.governor;
    let wanted = slot.wanted;
    governor.tick_with_clock_paced(
        enabled,
        delay_s,
        if busy { 100 } else { 0 },
        false,
        0,
        wanted,
        second,
        |mode, _| match mode {
            IdlePstateMode::LowPower => park_clocks(pci, host, slot),
            IdlePstateMode::Active => {
                unpark_clocks(pci, host, slot);
                true
            }
        },
    );
    slot.idle.governor = governor;
    if governor.mode() == IdlePstateMode::Active {
        settle_clocks(pci, host, slot);
    }
}

/// The card has had no work for `idle_pstate_delay_s`: the clocks go back to the VBIOS's, as
/// stock's do. Whether the governor may count the card as idle. A restore that fails turns into
/// [`lower_clocks`]: the clocks only go back from then on.
#[inline(never)]
fn park_clocks<H: Host>(pci: *mut c_void, host: &mut H, slot: &mut Clocks) -> bool {
    let Some(clocks) = slot.clock.as_mut() else {
        // Nothing raised: a controller that was never found stays so.
        return true;
    };
    match clocks.stop(host, H::delay_us) {
        Ok(()) => {
            let what = c"gp100_clock: no work, back at the clocks of the VBIOS, the core clock in steps of 12.656 MHz";
            log(pci, what, i32::from(clocks.ndiv()));
            host.note(NOTE_CLOCK, u32::from(clocks.ndiv()));
            slot.clock = None;
            slot.idle.parked = true;
            true
        }
        Err(error) => {
            slot.report(pci, host, error);
            let _ = lower_clocks(pci, host, slot);
            false
        }
    }
}

/// Work again after [`park_clocks`]: the controller is found again at the VBIOS's words, which
/// refuses any other word as the start does, and [`settle_clocks`] raises it.
#[inline(never)]
fn unpark_clocks<H: Host>(pci: *mut c_void, host: &mut H, slot: &mut Clocks) {
    if !core::mem::take(&mut slot.idle.parked) {
        return;
    }
    match OpenLoop::find(host, slot.wanted) {
        Ok(clocks) => slot.clock = Some(clocks),
        Err(error) => {
            // Somebody else moved a clock while this driver had none raised: it is theirs now.
            slot.report(pci, host, error);
            slot.lowering = true;
        }
    }
}

/// Puts the clocks back as the VBIOS set them, and keeps them there for the rest of the session.
/// A request that holds a word of somebody else is not written (`OpenLoop::stop`): the controller
/// is kept for the next try, and the error is `-EIO`.
#[inline(never)]
fn lower_clocks<H: Host>(pci: *mut c_void, host: &mut H, slot: &mut Clocks) -> Result<(), i32> {
    slot.lowering = true;
    let Some(clocks) = slot.clock.as_mut() else {
        return Ok(());
    };
    match clocks.stop(host, H::delay_us) {
        Ok(()) => {
            let what = c"gp100_clock: back at the clocks of the VBIOS, the core clock in steps of 12.656 MHz";
            log(pci, what, i32::from(clocks.ndiv()));
            slot.clock = None;
            Ok(())
        }
        Err(error) => {
            slot.report(pci, host, error);
            Err(-5)
        }
    }
}

#[inline(never)]
fn clock_error<H: Host>(pci: *mut c_void, host: &mut H, error: ClockError) {
    let (what, register, word) = match error {
        ClockError::Register(_) => (c"gp100_clock: the registers do not answer", 0, 0),
        ClockError::Chip(word) => (c"gp100_clock: not a GP100, no clock is changed", 0, word),
        ClockError::Request(register, word) => (
            c"gp100_clock: a clock is not as expected, see bringup notes 4c470391 and 4c470392",
            register,
            word,
        ),
    };
    host.note(NOTE_CLOCK_REGISTER, register);
    host.note(NOTE_CLOCK_WORD, word);
    log(pci, what, -5);
}

/// Logs why the library's start failed. It has undone by then what it could.
#[inline(never)]
fn start_failed(
    guard: &mut LockedGpuRegisters,
    session: &mut Session,
    unload: AcrImage<'_>,
    error: Error,
) -> i32 {
    let pci = guard.pci_token();
    let what = match error {
        Error::Refused => {
            c"gp100_signed_gr: this board refuses the signed ACR firmware (PMU mailbox 0x10)"
        }
        Error::Busy => {
            c"gp100_signed_gr: not started, an earlier driver left a runlist or BAR1 in use; the card was left as it was, reboot the machine"
        }
        Error::Protected => {
            c"gp100_signed_gr: not started, an earlier driver or start left a video memory region protected; cut the machine's power"
        }
        Error::Voltage => {
            c"gp100_signed_gr: a voltage register CHANGED while the PMU firmware ran; shut the machine down; see bringup notes 4c470367 and 4c47037c"
        }
        Error::Unreadable => {
            c"gp100_signed_gr: a voltage register did not read while the PMU firmware ran, see bringup notes 4c47037d and 4c47033x"
        }
        Error::PmuFirmware => {
            c"gp100_signed_gr: the PMU firmware did not answer as expected, see bringup notes 4c47037x and 4c47038x"
        }
        Error::Stopped => c"gp100_signed_gr: not started, a stop was requested before the next firmware step",
        _ => c"gp100_signed_gr: FECS and GPCCS did not start, see bringup notes 4c47033x",
    };
    log(pci, what, error.errno());
    finish(pci, guard, session, Some(unload));
    error.errno()
}

/// Compares the voltage while the card is in use, with the registers locked for a dozen reads. A
/// change, or a register that does not read, stops the PMU's firmware and refuses every later open.
/// What is open runs on, so that a program can end and the card can be released. A PMU that could
/// not be stopped is tried again at each call, and the log says so once.
/// # Safety
/// Sleepable process context, and the caller holds no register guard.
#[inline(never)]
pub(super) unsafe fn check_in_use(lease: &GpuLease, gr: &mut SignedGr) {
    // SAFETY: the caller's contract.
    let Ok(mut guard) = (unsafe { lease.lock_register_io() }) else {
        // Only for a card that is marked as removed, and a removal waits for this worker first.
        return;
    };
    let Held { session, clocks } = gr.held.get();
    let again = session.pmu_runs() && (session.distrusted() || session.unreadable());
    let result = secure_boot::check_in_use(&mut guard, session);
    let pci = guard.pci_token();
    for (what, error) in lines_in_use(again, result, session.pmu_runs()).into_iter().flatten() {
        log(pci, what, error);
    }
    if result.is_err() && !again {
        refuse_if_stopped(pci, session);
    }
    if session.distrusted() || session.unreadable() {
        let _ = lower_clocks(pci, &mut guard, clocks);
    } else {
        follow_load(pci, &mut guard, clocks);
    }
}

/// What a check while the card is in use tells the log. `again`: an earlier one has found something
/// and could not stop the PMU.
fn lines_in_use(again: bool, result: Result<(), Error>, pmu_runs: bool) -> [Option<Line>; 2] {
    let error = match result {
        Ok(()) if again => return [Some((c"gp100_signed_gr: the PMU is stopped now", 0)), None],
        Err(error) if !again => error,
        _ => return [None, None],
    };
    let what = if error == Error::Voltage {
        c"gp100_signed_gr: a voltage register CHANGED while the card was in use; end every program and shut the machine down"
    } else {
        c"gp100_signed_gr: a voltage register does not read any more; end every program on this card"
    };
    [Some((what, error.errno())), pmu_runs.then_some(PMU_RUNS)]
}

/// Stops the falcons and releases the region. The caller has stopped every channel. No error
/// returns before the falcons are stopped.
#[inline(never)]
pub(super) fn retire(guard: &mut LockedGpuRegisters, gr: SignedGr) -> Result<(), i32> {
    #[cfg(test)]
    tests::retired();
    let pci = guard.pci_token();
    let SignedGr {
        firmware,
        unload_image,
        mut held,
        ..
    } = gr;
    let Held { session, clocks } = held.get();
    // The clocks go back before the PMU is stopped. An error here does not keep the falcons
    // running: it is returned after the release, and the log says it again.
    clocks.shown = None;
    let clocks = lower_clocks(pci, guard, clocks);
    // `start` has parsed the same bytes. Should they have changed, the falcons are stopped anyway.
    let unload = firmware.unload_acr().ok();
    if unload.is_none() {
        let what = c"gp100_signed_gr: the unload firmware in memory is damaged";
        log(pci, what, -22);
    }
    let unload = unload.as_ref().map(|firmware| AcrImage {
        bytes: unload_image.as_slice(),
        firmware,
    });
    let released = release(pci, guard, session, unload);
    if clocks.is_err() {
        // A clock of this driver that is still raised would read as somebody else's at the next
        // start, which would then leave it alone, without the thermal fallback. As for any other
        // register that was not put back, the card does not open again before a reload.
        refuse(pci, Stop::Restore);
    }
    released.and(clocks)
}

/// The last part of [`retire`]. When the first try fails and the second one of [`finish`] leaves
/// nothing behind, the release worked: the next open is as good as any other.
#[inline(never)]
fn release<H: Host>(
    pci: *mut c_void,
    host: &mut H,
    session: &mut Session,
    unload: Option<AcrImage<'_>>,
) -> Result<(), i32> {
    let result = secure_boot::stop(host, session, unload);
    if let Err(error) = result {
        let what = match error {
            Error::Voltage => {
                c"gp100_signed_gr: a voltage register CHANGED while the card was open; shut the machine down"
            }
            Error::Unreadable => {
                c"gp100_signed_gr: a voltage register did not read when the card was released"
            }
            _ => c"gp100_signed_gr: the graphics engine was not released cleanly",
        };
        log(pci, what, error.errno());
    }
    finish(pci, host, session, unload);
    match (result, Stop::of(session)) {
        (Err(error), Some(_)) => Err(error.errno()),
        (Err(_), None) => {
            log(pci, c"gp100_signed_gr: the second try put everything back", 0);
            Ok(())
        }
        (Ok(()), _) => Ok(()),
    }
}

/// The registers cannot be locked, so [`retire`] cannot run: the region stays protected, and the
/// PMU's firmware runs on with nobody to compare the voltage.
pub(super) fn not_released(pci: *mut c_void, error: i32) {
    let what = c"gp100_signed_gr: no access to the registers, the region was not released";
    log(pci, what, error);
    log_protected(pci);
    log(pci, PMU_RUNS.0, PMU_RUNS.1);
    refuse(pci, Stop::Restore);
}

#[cfg(test)]
#[path = "gp100_signed_gr_tests.rs"]
pub(crate) mod tests;
