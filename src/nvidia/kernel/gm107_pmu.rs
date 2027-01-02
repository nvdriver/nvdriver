//! NVIDIA's PMU program on a GM107, from the start of the runtime to its end: opt-in with the
//! module parameter `gm107_pmu=1`, and off by default.
//!
//! The program comes from `gm20x.fw`. The driver writes it, a surface, the page tables and the
//! instance block into the top of the video memory, which the P4 session uses on its chip, starts
//! the Falcon (`pmu_ls_start::unsigned`) and waits for the first message of the program
//! (`pmu_gm107`). Nothing sends it work yet.
//!
//! The start replaces the program of the VBIOS that runs on the PMU while no driver does. Stock
//! replaces it too, and then sets the fan from the CPU. This driver does not set the fan of a
//! GM107, so the fan keeps the speed that it had.
use crate::{
    devinit_bringup::HeapBuf,
    firmware_pack::{self, LoadedPack},
    gp104_pmu_i2c::{pramin_zero_range, Bus},
    gpu::{GpuLease, LockedGpuRegisters},
    kernel_vec::{AutoKernelVec, KernelVec},
};
use core::{ffi::c_void, mem};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        bar0_poll::read32_checked_gpu_lost,
        firmware_pack::Pack,
        firmware_unpack::{self, Limits, Workspace},
        gr_level,
        legacy_hal::{mmu_v1, pre_gsp_boot, MmioOp},
        pmu_bar2,
        pmu_gm107::{self, Layout, Stopped},
        pmu_i2c::{CarveLayout, ReservedRange},
        pmu_level,
        pmu_ls_start::{
            self,
            unsigned::{self, InstanceMemory, Program, FLUSH_PAGE},
            Inputs,
        },
        pmu_space_gm107::{Mapping, START},
        registers::RegisterIo,
    },
    le::idx,
    mmu::pramin,
};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_os_sleep_us(microseconds: u32);
    fn nv_rs_gm107_pmu() -> bool;
}

/// What happened: 1 the program runs, 2 it detached at the stop, 3 a reset stopped it. Above
/// that, the step that failed ([`Step`]).
const NOTE_STAGE: u32 = 0x4c47_00c0;
/// The status behind a failed step or a reset.
const NOTE_STATUS: u32 = 0x4c47_00c1;
const RUNS: u32 = 1;
const DETACHED: u32 = 2;
const WAS_RESET: u32 = 3;

/// The step of the start that failed.
#[derive(Clone, Copy)]
enum Step {
    Firmware = 0x10,
    Memory = 0x11,
    Write = 0x12,
    Load = 0x13,
    FirstMessage = 0x14,
    Service = 0x15,
    Stop = 0x16,
}

const POLL_US: u32 = 10;
/// The steps of 10 us in the longest wait: 2 s.
const TIMEOUT_POLLS: u32 = 200_000;
/// The program of the recording sends its first message after 11 ms.
const FIRST_MESSAGE_SLEEP_US: u32 = 1_000;
const FIRST_MESSAGE_SLEEPS: u32 = 2_000;
const FAILED: NvStatus = NvStatus(0xffff);

/// Whether the user asked for the program.
pub(crate) fn enabled() -> bool {
    // SAFETY: the function takes nothing and returns a read-only module parameter.
    unsafe { nv_rs_gm107_pmu() }
}

fn note(pci: *mut c_void, code: u32, value: u32) {
    // SAFETY: the callers hold the lease of `pci`, and the function takes only plain values.
    unsafe { nv_rs_bringup_note(pci, code, value) };
}

/// The state of [`Session`]. It is in the heap and gets its values there, because it is too big for
/// the stack and for a copy without `memcpy`.
struct State {
    /// Whether the Falcon may still run the program without an error.
    running: bool,
    program: Option<Program>,
    session: pmu_gm107::Session,
    buffers: pmu_gm107::Buffers,
}

/// The program while it runs. [`stop`](Self::stop) has to end it.
pub(crate) struct Session {
    /// One [`State`], which needs no drop.
    storage: HeapBuf,
}

/// The record and the image of the program, unpacked.
struct Firmware {
    record: HeapBuf,
    image: HeapBuf,
}

impl Firmware {
    #[inline(never)]
    fn unpack(pack: &Pack<'_>) -> Option<Self> {
        let mut workspace = HeapBuf::alloc(mem::size_of::<Workspace>())?;
        let work = workspace.as_mut_slice().as_mut_ptr().cast::<Workspace>();
        // SAFETY: the buffer is zeroed, large enough and aligned for any type, and used only here.
        let work = unsafe { &mut *work };
        let mut part = |tag, limit: usize| {
            let found = pack.tagged(pmu_gm107::BUNDLE, tag)?;
            let bytes = found.header.decoded_size as usize;
            if bytes == 0 || bytes > limit {
                return None;
            }
            let mut buffer = HeapBuf::alloc(bytes)?;
            let limits = Limits {
                max_output: bytes,
                max_blocks: 4096,
                max_symbols: 1 << 24,
            };
            let output = buffer.as_mut_slice();
            let done = firmware_unpack::unpack(found.header, found.stored, output, work, limits);
            (done.ok()?.bytes() == bytes).then_some(buffer)
        };
        let record = part(pmu_gm107::TAG_LAYOUT, 0x1000)?;
        let image = part(pmu_gm107::TAG_IMAGE, pmu_gm107::IMAGE_BYTES as usize)?;
        (image.as_slice().len() == pmu_gm107::IMAGE_BYTES as usize)
            .then_some(Self { record, image })
    }
}

/// The part of the video memory for the PMU, if nothing else uses it.
#[inline(never)]
fn reserve(pci: *mut c_void, probed: Option<u64>, vram_bytes: u64) -> Option<Layout> {
    let mut retired = AutoKernelVec(KernelVec::<u64>::new());
    let mut reserved = AutoKernelVec(KernelVec::<ReservedRange>::new());
    // SAFETY: the caller holds the lease of `pci` and the RM API lock.
    let known = unsafe {
        crate::rmapi_node::legacy_pmu_i2c_carve_constraints(pci, &mut retired.0, &mut reserved.0)
    };
    if !known {
        return None;
    }
    let (retired, reserved) = (retired.0.as_slice(), reserved.0.as_slice());
    CarveLayout::from_vram(probed, vram_bytes, retired, reserved).map(|carve| Layout::new(&carve))
}

impl Session {
    #[inline(never)]
    fn empty() -> Option<Self> {
        let mut storage = HeapBuf::alloc(mem::size_of::<State>())?;
        let state = storage.as_mut_slice().as_mut_ptr().cast::<State>();
        // SAFETY: the buffer has the size of a `State` and the alignment of any type, and nothing else
        // refers to it. It is zeroed, which is valid for `buffers` (see `Buffers`), and every other
        // field gets its value here.
        unsafe {
            (&raw mut (*state).running).write(false);
            (&raw mut (*state).program).write(None);
            (&raw mut (*state).session).write(pmu_gm107::Session::default());
        }
        Some(Self { storage })
    }

    fn state(&mut self) -> &mut State {
        // SAFETY: `empty` made the one `State` in the storage, and this borrow of `self` is the only
        // way to it.
        unsafe { &mut *self.storage.as_mut_slice().as_mut_ptr().cast::<State>() }
    }

    /// Starts the program and waits for its first message. After a start that fails, the PMU is reset
    /// ([`Step::Stop`] in the log if that fails too). That is no reason to end the runtime, which works
    /// without the program.
    #[inline(never)]
    pub(crate) fn start(
        lease: &GpuLease,
        firmware: &Result<LoadedPack, firmware_pack::Error>,
        probed_vram: Option<u64>,
        vram_bytes: u64,
    ) -> Option<Self> {
        let pci = lease.pci_token();
        match Self::try_start(lease, firmware, probed_vram, vram_bytes) {
            Ok(session) => {
                note(pci, NOTE_STAGE, RUNS);
                Some(session)
            }
            Err((step, status)) => {
                note(pci, NOTE_STAGE, step as u32);
                note(pci, NOTE_STATUS, status.0);
                None
            }
        }
    }

    #[inline(never)]
    fn try_start(
        lease: &GpuLease,
        firmware: &Result<LoadedPack, firmware_pack::Error>,
        probed_vram: Option<u64>,
        vram_bytes: u64,
    ) -> Result<Self, (Step, NvStatus)> {
        let pack = firmware.as_ref().ok().and_then(|loaded| loaded.pack().ok());
        let firmware = pack
            .and_then(|pack| Firmware::unpack(&pack))
            .ok_or((Step::Firmware, NvStatus::INVALID_ARGUMENT))?;
        let layout = reserve(lease.pci_token(), probed_vram, vram_bytes)
            .ok_or((Step::Memory, NvStatus::NOT_SUPPORTED))?;
        let mut session = Session::empty().ok_or((Step::Memory, FAILED))?;
        let locked = || {
            // SAFETY: the runtime worker may sleep and holds no register lock.
            unsafe { lease.lock_register_io() }.map_err(|_| FAILED)
        };

        let mut guard = locked().map_err(|status| (Step::Write, status))?;
        // The start writes the address of the flush page again. This driver keeps the one in use.
        let flush_page = read32_checked_gpu_lost(&mut guard, FLUSH_PAGE)
            .map_err(|status| (Step::Load, status))?;
        let state = session.state();
        state.program = Program::new(
            firmware.record.as_slice(),
            START,
            pmu_gm107::IMAGE_BYTES,
            InstanceMemory::Framebuffer,
            u64::from(flush_page) << 8,
        );
        let unusable = (Step::Load, NvStatus::NOT_SUPPORTED);
        let program = state.program.as_ref().ok_or(unusable)?;
        // A program that an earlier stop could not end may still use the memory.
        match unsigned::reset(&mut PmuIo::new(&mut guard, None), program) {
            Ok(NvStatus::OK) => {}
            Ok(status) | Err(status) => return Err((Step::Load, status)),
        }
        let surface = write_memory(&mut guard, &layout, firmware.image.as_slice())
            .map_err(|status| (Step::Write, status))?;
        drop(firmware);
        let loaded = load(&mut guard, &layout, surface, program);
        drop(guard);
        let failed = match loaded {
            Ok(NvStatus::OK) => match session.wait_ready(&locked) {
                Ok(()) => {
                    session.state().running = true;
                    return Ok(session);
                }
                Err(status) => (Step::FirstMessage, status),
            },
            Ok(status) | Err(status) => (Step::Load, status),
        };
        session.stop(lease);
        Err(failed)
    }

    fn wait_ready(
        &mut self,
        locked: &impl Fn() -> Result<LockedGpuRegisters, NvStatus>,
    ) -> Result<(), NvStatus> {
        for _ in 0..FIRST_MESSAGE_SLEEPS {
            let mut guard = locked()?;
            self.service(&mut guard)?;
            if self.state().session.is_ready() {
                return Ok(());
            }
            drop(guard);
            // SAFETY: the runtime worker may sleep, and the register lock is free again.
            unsafe { nv_rs_os_sleep_us(FIRST_MESSAGE_SLEEP_US) };
        }
        Err(pmu_ls_start::TIMEOUT)
    }

    fn service(&mut self, guard: &mut LockedGpuRegisters) -> Result<(), NvStatus> {
        let state = self.state();
        let io = &mut PmuIo::new(guard, None);
        state.session.service(io, &mut state.buffers)
    }

    /// Takes the messages that the program sent since the last call, so that its queue never
    /// fills. After an error the program is left alone until [`stop`](Self::stop).
    #[inline(never)]
    pub(crate) fn tick(&mut self, lease: &GpuLease) {
        if !self.state().running {
            return;
        }
        // SAFETY: the runtime worker may sleep and holds no register lock.
        let Ok(mut guard) = (unsafe { lease.lock_register_io() }) else {
            return;
        };
        if let Err(status) = self.service(&mut guard) {
            self.state().running = false;
            note(lease.pci_token(), NOTE_STAGE, Step::Service as u32);
            note(lease.pci_token(), NOTE_STATUS, status.0);
        }
    }

    /// Stops the program, or resets the PMU if it does not answer.
    #[inline(never)]
    pub(crate) fn stop(mut self, lease: &GpuLease) {
        let pci = lease.pci_token();
        let state = self.state();
        // SAFETY: the runtime worker may sleep and holds no register lock.
        let stopped = unsafe { lease.lock_register_io() }
            .map_err(|_| FAILED)
            .and_then(|mut guard| {
                let io = &mut PmuIo::new(&mut guard, None);
                let program = state.program.as_ref().ok_or(FAILED)?;
                state.session.stop(io, &mut state.buffers, program)
            });
        let (stage, status) = match stopped {
            Ok(Stopped::Detached) => (DETACHED, NvStatus::OK),
            Ok(Stopped::Reset(status)) => (WAS_RESET, status),
            // The Falcon may still run. Its tables reach only its own part of the memory, which nothing
            // else uses, and the next start resets the engine before it writes there.
            Err(status) => (Step::Stop as u32, status),
        };
        note(pci, NOTE_STAGE, stage);
        if status != NvStatus::OK {
            note(pci, NOTE_STATUS, status.0);
        }
    }
}

/// Writes the image, the tables and the instance block. Returns the address of the surface for
/// the PMU.
#[inline(never)]
fn write_memory(
    guard: &mut LockedGpuRegisters,
    layout: &Layout,
    image: &[u8],
) -> Result<u64, NvStatus> {
    use pmu_bar2::Memory::Framebuffer;
    let mut page = HeapBuf::alloc(0x1000).ok_or(FAILED)?;
    let mut tables = layout.tables().ok_or(FAILED)?;
    let window = &mut pramin::Window::new();
    let zeros = page.as_slice();
    pramin_zero_range(guard, window, zeros, layout.root(), Layout::ZEROED_BYTES)?;
    let mut write = |address, bytes: &[u8]| {
        let result = window.write(&mut Bus(guard), address, bytes);
        if result.is_err() {
            // The window register is shared, so it goes back even if the write failed.
            let _ = window.recover(&mut Bus(guard));
        }
        result.map_err(|_| FAILED)
    };
    write(layout.image(), image)?;

    let mut map = |address, bytes| tables.map(Framebuffer, address, bytes).ok_or(FAILED);
    let program = map(layout.image(), pmu_gm107::IMAGE_BYTES.into())?;
    let surface = map(layout.surface(), pmu_gm107::SURFACE_BYTES.into())?;
    let address = surface.va;
    if program.va != START {
        return Err(FAILED);
    }
    let entries = page.as_mut_slice();
    for mapping in [program, surface] {
        put_entries(entries, mapping)?;
    }
    write(layout.table(), entries)?;

    let instance = tables.instance_words();
    let (offset, entry) = tables.root_entry();
    let words = page.as_mut_slice();
    idx::put_u64(words, 0, entry);
    write(layout.root() + offset, &words[..8])?;
    idx::put_u32(words, 0, instance.word_200);
    idx::put_u32(words, 4, instance.word_204);
    idx::put_u64(words, 8, instance.va_limit_208);
    write(layout.instance() + 0x200, &words[..16])?;
    Ok(address)
}

fn put_entries(page: &mut [u8], mapping: Mapping) -> Result<(), NvStatus> {
    for (offset, entry) in mapping {
        let at = offset as usize;
        let slot = page.get_mut(at..at + 8).ok_or(FAILED)?;
        idx::put_u64(slot, 0, entry);
    }
    Ok(())
}

#[inline(never)]
fn load(
    guard: &mut LockedGpuRegisters,
    layout: &Layout,
    surface: u64,
    program: &Program,
) -> Result<NvStatus, NvStatus> {
    let words = program.boot_words();
    let inputs = Inputs {
        instance_address: layout.instance(),
        surface_address: layout.surface(),
        surface_bytes: pmu_gm107::SURFACE_BYTES,
        // Stock maps one more buffer; the program starts without it.
        buffer: false,
        boot_vector: words.boot_vector,
        os_version: words.os_version,
        gpu_90c: false,
        gpu_916: false,
        gpu_6d59: false,
        argument_cb0: 0,
        gcx: false,
        lpwr_gating: false,
        second_surface: false,
    };
    let mut io = PmuIo::new(guard, Some((layout, surface)));
    pmu_ls_start::load_unsigned(&mut io, &inputs, program).map(|outcome| outcome.status)
}

/// What the shared code of the PMU asks of this driver.
struct PmuIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    /// The layout, and the address of the surface for the PMU: only for the start.
    memory: Option<(&'a Layout, u64)>,
}

impl<'a> PmuIo<'a> {
    fn new(guard: &'a mut LockedGpuRegisters, memory: Option<(&'a Layout, u64)>) -> Self {
        Self { guard, memory }
    }

    fn memory(&self) -> Result<(&'a Layout, u64), NvStatus> {
        self.memory.ok_or(NvStatus::NOT_SUPPORTED)
    }
}

impl RegisterIo for PmuIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        RegisterIo::read32(self.guard, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        RegisterIo::write32(self.guard, offset, value)
    }
}

impl gr_level::FuseDiagnostics for PmuIo<'_> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl pmu_ls_start::Io for PmuIo<'_> {
    type Timeout = u32;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        RegisterIo::read32(self, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        RegisterIo::write32(self, offset, value)
    }
    fn timeout_start(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn timeout_check(&mut self, polls: &mut u32, _line: u32) -> Result<NvStatus, NvStatus> {
        if *polls >= TIMEOUT_POLLS {
            return Ok(pmu_ls_start::TIMEOUT);
        }
        *polls += 1;
        // SAFETY: a busy wait that any context may do.
        unsafe { nv_rs_os_busy_us(POLL_US) };
        Ok(NvStatus::OK)
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn feature_state(&mut self, _feature: u32, _engine: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn record_feature(&mut self, _feature: u32, _engine: u32, _on: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    /// Only a start with a GCX object asks for it.
    fn vbios_slot_238(&mut self, _argument: u32) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn page_size(&mut self, _memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    /// The tables are in place before the start.
    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        match memory {
            pmu_ls_start::Memory::Surface => Ok(Ok(self.memory()?.1)),
            _ => Ok(Err(NvStatus::NOT_SUPPORTED)),
        }
    }
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    /// The TLB may still have entries of an earlier start, which used the same root.
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let (layout, _) = self.memory()?;
        let mut polls = pmu_ls_start::Io::timeout_start(self)?;
        while !mmu_v1::invalidate_space(self.guard.read(mmu_v1::NV_PFB_PRI_MMU_CTRL).map_err(|_| FAILED)?) {
            let status = self.timeout_check(&mut polls, 0)?;
            if status != NvStatus::OK {
                return Err(status);
            }
        }
        let ops = mmu_v1::encode_tlb_invalidate_mmio(mmu_v1::TlbInvalidateParams {
            pdb_phys: layout.root(),
            pdb_is_sysmem: false,
            all_va: true,
            all_pdb: false,
            hubtlb_only: false,
            sys_membar: false,
            ack_type: 0,
        });
        pre_gsp_boot::exec_mmio_ops(
            |op| match op {
                MmioOp::Write32 { reg, val } => self.guard.write(reg, val).map(|()| 0),
                MmioOp::Read32 { reg } => self.guard.read(reg),
                MmioOp::Poll32 { .. } => Err(-22),
            },
            &ops,
            // SAFETY: a busy wait that any context may do.
            || unsafe { nv_rs_os_busy_us(1) },
        )
        .map(drop)
        .map_err(|_| FAILED)
    }
    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        let mut bytes = [0u8; 8];
        idx::put_u64(&mut bytes, 0, address);
        let at = address + pmu_ls_start::SURFACE_ADDRESS_OFFSET;
        let mut window = pramin::Window::new();
        let written = window.write(&mut Bus(self.guard), at, &bytes);
        if written.is_err() {
            let _ = window.recover(&mut Bus(self.guard));
        }
        written.map(|()| true).map_err(|_| FAILED)
    }
    /// The registers of the clock are the same as on a GV100. With the values of the recording
    /// the function gives the 324 MHz that stock passes to the program.
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        pmu_level::clock_domain_13_khz(self, false, false)
    }
    /// One read of 0x21c04 on a GM107.
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        pmu_level::fuse_slot_150(self, false, false, false)
    }
    fn state_dump(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}
