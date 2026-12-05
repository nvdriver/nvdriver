//! Explicit same-owner GP104 SEC2 load. All backing is VRAM. A consumed attempt
//! retains its original words and owner until a future verified retirement.

use crate::{
    adapter_start::effective_vram_limit_mb,
    gp104_preflight::{check_issuer_limit, private_wpr},
    gp104_scratch_io::{Gp104ScratchIo, SelectorFault},
    gpu::GpuLease,
    gpu_registry::{self, Key},
};
use core::{
    ffi::c_void,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    slice,
};
use nv_rs_core::{
    gpu::{
        firmware_pack::Pack,
        firmware_unpack::Workspace,
        gp104_acr_gate::{self as gate, AcceptedLoad, Admission, Layout, Sec2},
        gp104_pmu, gp104_pmu_bind,
        gp104_scratch::{Scratch, ScratchIo},
        gp104_sec2_bound::{self as sec2, PreparedHs, CAPTURE_LAYOUT},
        gp104_top_reservation::{AllocationBounds, Plan, TARGET_PCI_ID},
        lsf_entry::AllocationRequest,
        nvdec_hs_run::SCRATCH_TAIL_BYTES,
        vbios_devinit::REG_DEVINIT_COMPLETED,
    },
    mmu::vram::{Range, LOCAL_MEMORY_RANGE},
    uvm::interface_dispatch::PmaScratchReservation,
};

unsafe extern "C" {
    fn nv_rs_uvm_kvzalloc(size: usize) -> *mut c_void;
    fn nv_rs_uvm_kvfree(ptr: *mut c_void);
    fn nv_rs_os_busy_us(us: u32);
    fn nv_rs_os_sleep_us(us: u32);
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
}

const FRAMEBUFFER: u64 = 8192 << 20;
const WPR_INPUT_BYTES: usize = 811008;
const MIN_PACK_BYTES: usize = 135832;

struct Words {
    raw: NonNull<u32>,
    count: usize,
}

impl Words {
    fn new(count: usize) -> Result<Self, i32> {
        let bytes = count.checked_mul(4).ok_or(-22)?;
        let raw = NonNull::new(unsafe { nv_rs_uvm_kvzalloc(bytes) }.cast()).ok_or(-12)?;
        Ok(Self { raw, count })
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.raw.as_ptr().cast(), self.count * 4) }
    }
}

impl Deref for Words {
    type Target = [u32];

    fn deref(&self) -> &[u32] {
        unsafe { slice::from_raw_parts(self.raw.as_ptr(), self.count) }
    }
}

impl DerefMut for Words {
    fn deref_mut(&mut self) -> &mut [u32] {
        unsafe { slice::from_raw_parts_mut(self.raw.as_ptr(), self.count) }
    }
}

impl Drop for Words {
    fn drop(&mut self) {
        unsafe { nv_rs_uvm_kvfree(self.raw.as_ptr().cast()) }
    }
}

/// The private probe retains this allocation even if attach or WPR ownership
/// is unconfirmed after a write. No RM/UVM descriptor exists during this hold.
pub(crate) struct Retained {
    /// Present unless the record exists only to carry a selector fault from a failed capture.
    scratch: Option<Scratch<GpuLease, Words>>,
    binding: PmaScratchReservation,
    accepted: Option<AcceptedLoad>,
    pmu_input: Option<gp104_pmu::Firmware>,
    pmu: Option<PmuHold>,
    fecs_attempted: bool,
    fecs_context_bytes: Option<u32>,
    /// Original PRAMIN selector when a restore could not be confirmed. `selector_fault`'s
    /// accessor requires the caller to retain it, so it lives with the record the probe keeps.
    selector_fault: Option<SelectorFault>,
}

// The parent retains the full private allocator exclusion. This inner
// Scratch holds every original page this mode may overwrite, including the
// primary FBQ when the separate preparation option is set.
struct PmuHold {
    _placement: gp104_pmu_bind::Placement,
    backing: Option<Scratch<GpuLease, Words>>,
    instance: Option<u32>,
    selector_fault: Option<SelectorFault>,
}

impl Retained {
    pub(crate) fn has_verified_fecs(&self) -> bool {
        self.fecs_context_bytes.is_some()
    }

    pub(crate) fn pma_binding(&self, lease: &GpuLease) -> Option<PmaScratchReservation> {
        let accepted = self.accepted?;
        let root = self.binding.range;
        if !self
            .scratch
            .as_ref()?
            .owner()
            .is_some_and(|owner| owner.same_owner(lease))
            || accepted.wpr.start < root.start
            || accepted.wpr.end > root.end
        {
            return None;
        }
        Some(self.binding)
    }
}

struct Transport<'a, 'r> {
    io: Gp104ScratchIo<'r>,
    lease: &'a GpuLease,
    key: Key,
    binding: PmaScratchReservation,
    bounds: AllocationBounds,
    prepared: &'a PreparedHs<'a>,
}

impl ScratchIo<GpuLease> for Transport<'_, '_> {
    fn matches_owner(&self, owner: &GpuLease) -> bool {
        self.io.matches_owner(owner)
            && gpu_registry::private_gp104_reservation(self.key, owner)
                .is_ok_and(|binding| binding == self.binding)
    }

    fn read_word(&mut self, address: u64) -> Result<u32, i32> {
        self.io.read_word(address)
    }

    fn read_words(&mut self, address: u64, words: &mut [u32]) -> Result<(), i32> {
        self.io.read_words(address, words)?;
        // The archive rejected wholly unreadable PRAMIN payload pages.
        // The bulk capture also spans holes, so only check pages that
        // intersect payloads. Normal word-for-word write verification is
        // allowed to read 0xffffffff as an actual data word.
        let layout = CAPTURE_LAYOUT;
        if address == layout.wpr.start
            && words.len()
                == span_words(Range {
                    start: address,
                    end: layout.sec2_tables.end,
                })
        {
            for (index, page) in words.chunks(1024).enumerate() {
                let start = address + index as u64 * 4096;
                let is_payload = [
                    layout.wpr,
                    layout.shadow,
                    layout.hs_image,
                    layout.sec2_tables,
                ]
                .iter()
                .any(|span| start < span.end && span.start < start + 4096);
                if is_payload
                    && page
                        .iter()
                        .all(|&word| word == u32::MAX || word >> 20 == 0xbad)
                {
                    return Err(-5);
                }
            }
        }
        Ok(())
    }

    fn write_words(&mut self, address: u64, words: &[u32]) -> Result<(), i32> {
        self.io.write_words(address, words)
    }

    fn verify_detached(&mut self) -> Result<(), i32> {
        Err(-95)
    }
}

impl gate::AcrIo<GpuLease> for Transport<'_, '_> {
    fn admission(&mut self, reservation: Range) -> Result<Admission, i32> {
        if reservation != self.binding.range || !self.matches_owner(self.lease) {
            return Err(-19);
        }
        let io = self.io.registers();
        Ok(Admission {
            boot0: io.read(0)?,
            post: io.read(REG_DEVINIT_COMPLETED)?,
            cstatus: io.read(LOCAL_MEMORY_RANGE)?,
            bounds: self.bounds,
        })
    }

    fn sec2(&mut self) -> Result<Sec2, i32> {
        let io = self.io.registers();
        Ok(Sec2 {
            cpuctl: io.read(0x87100)?,
            mailbox0: io.read(0x87040)?,
            mailbox1: io.read(0x87044)?,
            instance: io.read(0x87054)?,
            context_state: io.read(0x870dc)?,
        })
    }

    fn wpr(&mut self) -> Result<[u32; 4], i32> {
        private_wpr(self.io.registers())
    }

    fn load_signed_sec2(&mut self, layout: Layout) -> Result<u32, i32> {
        if layout != CAPTURE_LAYOUT || !self.matches_owner(self.lease) {
            return Err(-19);
        }
        sec2::bootstrap(self.io.registers(), self.prepared, || unsafe {
            nv_rs_os_busy_us(1)
        })
        .map(|()| 0)
        .map_err(|error| {
            note(self.lease.pci_token(), 0x4c47_0392, error.stage as u32);
            note(self.lease.pci_token(), 0x4c47_0393, error.status.0);
            if error.status.0 == 0x65 {
                -110
            } else {
                -5
            }
        })
    }

    fn retire_signed(&mut self, _: Layout) -> Result<(), i32> {
        Err(-95)
    }
}

fn note(pci: *mut c_void, code: u32, value: u32) {
    unsafe { nv_rs_bringup_note(pci, code, value) };
}

fn gate_error(pci: *mut c_void, failure: gate::Failure) -> i32 {
    note(pci, 0x4c47_0391, failure.stage as u32);
    match failure.cause {
        gate::Cause::Transport(err) => err,
        gate::Cause::WrongOwner => -19,
        _ => -5,
    }
}

fn span_words(range: Range) -> usize {
    ((range.end - range.start) / 4) as usize
}

#[inline(never)]
fn init_workspace(storage: &mut Words) -> &mut Workspace {
    use core::{mem::MaybeUninit, ptr};
    static TEMPLATE: Workspace = Workspace::new();
    const _: () = assert!(core::mem::align_of::<Workspace>() <= core::mem::align_of::<u32>());
    let source = ptr::addr_of!(TEMPLATE).cast::<MaybeUninit<u8>>();
    let target = storage.raw.as_ptr().cast::<MaybeUninit<u8>>();
    for index in 0..core::mem::size_of::<Workspace>() {
        unsafe { ptr::write_volatile(target.add(index), ptr::read_volatile(source.add(index))) };
    }
    unsafe { &mut *storage.raw.as_ptr().cast::<Workspace>() }
}

#[inline(never)]
fn execute(
    lease: &GpuLease,
    key: Key,
    pack: &Pack<'_>,
    wpr_input: &[u8],
    out: &mut *mut c_void,
) -> Result<(), i32> {
    let pci = lease.pci_token();
    let binding = gpu_registry::private_gp104_reservation(key, lease)?;
    note(pci, 0x4c47_03d0, 3);
    let layout = &CAPTURE_LAYOUT;
    if layout.wpr.start < binding.range.start || layout.sec2_tables.end > binding.range.end {
        return Err(-22);
    }
    let pmu_input = gp104_pmu::Firmware::from_archive(wpr_input);
    let mut wpr = Words::new(span_words(layout.wpr))?;
    let request =
        AllocationRequest::for_lsf(wpr_input.len() as u32, false, false, false).map_err(|_| -22)?;
    if request.allocation_bytes as usize != wpr.count * 4 {
        return Err(-22);
    }
    for (out, input) in wpr.bytes_mut().iter_mut().zip(wpr_input) {
        *out = core::hint::black_box(*input);
    }
    // Workspace uses zero as its initial value. Keep the existing constructor
    // and allocate it off-stack for the hardened kernel build.
    let mut workspace_storage = Words::new(core::mem::size_of::<Workspace>().div_ceil(4))?;
    let workspace = init_workspace(&mut workspace_storage);
    // The decoder keeps signatures and metadata in CPU scratch after the HS
    // image. PreparedHs exposes only the decoded image for VRAM staging.
    let mut image = Words::new(span_words(layout.hs_image) + SCRATCH_TAIL_BYTES.div_ceil(4))?;
    let mut loader = Words::new(4096 / 4)?;
    let mut tables = Words::new(span_words(layout.sec2_tables))?;
    let snapshot = Words::new(span_words(Range {
        start: layout.wpr.start,
        end: layout.sec2_tables.end,
    }))?;

    note(pci, 0x4c47_03d0, 4);
    let mut registers = unsafe { lease.lock_register_io()? };
    // Same exact fuse register and debug selector as the archived GP104 preparation.
    let fuse = registers.read(0x10_ac08)?;
    if fuse == u32::MAX || fuse >> 20 == 0xbad {
        return Err(-5);
    }
    note(pci, 0x4c47_03d2, u32::from(fuse & 0x10_0000 != 0));
    note(pci, 0x4c47_03d0, 5);
    let prepared = sec2::prepare(
        pack,
        fuse & 0x10_0000 != 0,
        layout,
        request.attributes,
        workspace,
        image.bytes_mut(),
        loader.bytes_mut(),
    )
    .map_err(|_| -22)?;
    note(pci, 0x4c47_03d0, 6);
    sec2::compose_tables(&prepared, &mut tables).map_err(|_| -22)?;
    note(pci, 0x4c47_03d0, 7);
    let wpr_on_entry = private_wpr(&mut registers)?;
    let cstatus = registers.read(LOCAL_MEMORY_RANGE)?;
    let count = ((binding.range.end - binding.range.start) >> 20) as u32;
    let plan = Plan::from_snapshot(
        TARGET_PCI_ID,
        lease.boot()?.boot0,
        cstatus,
        0,
        count,
        wpr_on_entry,
    )
    .map_err(|_| -22)?;
    if plan.scratch() != binding.range {
        return Err(-22);
    }
    note(pci, 0x4c47_03d0, 8);
    let bounds = check_issuer_limit(plan, effective_vram_limit_mb(pci))?;
    let io = unsafe {
        Gp104ScratchIo::attach(
            lease,
            &mut registers,
            binding.range.start..binding.range.end,
            FRAMEBUFFER,
            None,
        )?
    };
    note(pci, 0x4c47_03d0, 9);
    let mut transport = Transport {
        io,
        lease,
        key,
        binding,
        bounds,
        prepared: &prepared,
    };
    retain_and_load(
        &mut transport,
        plan,
        snapshot,
        &wpr,
        &tables,
        pmu_input,
        out,
    )
}

#[inline(never)]
fn retain_and_load(
    transport: &mut Transport<'_, '_>,
    plan: Plan,
    snapshot: Words,
    wpr: &Words,
    tables: &Words,
    pmu_input: Option<gp104_pmu::Firmware>,
    out: &mut *mut c_void,
) -> Result<(), i32> {
    let lease = transport.lease;
    let pci = lease.pci_token();
    let key = transport.key;
    let binding = transport.binding;
    let layout = CAPTURE_LAYOUT;
    // The PRAMIN snapshot reads change and restore the selector, so any fault has to outlive
    // this call: build the owner record first and hand it out on failure, or the next attach
    // accepts a selector that may point into scratch as the original.
    let raw = NonNull::new(
        unsafe { nv_rs_uvm_kvzalloc(core::mem::size_of::<Retained>()) }.cast::<Retained>(),
    )
    .ok_or(-12)?;
    let captured = Scratch::capture(layout.wpr.start, lease.try_clone()?, transport, snapshot);
    let fault = transport.io.selector_fault();
    let scratch = match captured {
        Ok(scratch) => scratch,
        Err(_) => {
            unsafe {
                raw.as_ptr().write(Retained {
                    scratch: None,
                    binding,
                    accepted: None,
                    pmu_input,
                    pmu: None,
                    fecs_attempted: false,
                    fecs_context_bytes: None,
                    selector_fault: fault,
                });
            }
            if fault.is_some() {
                *out = raw.as_ptr().cast();
                note(pci, 0x4c47_0391, 1);
            } else {
                unsafe { nv_rs_uvm_kvfree(raw.as_ptr().cast()) };
            }
            return Err(-5);
        }
    };
    if let Err(error) = gate::verify_before_staging(&scratch, plan, layout, transport) {
        let fault = transport.io.selector_fault();
        unsafe {
            raw.as_ptr().write(Retained {
                scratch: Some(scratch),
                binding,
                accepted: None,
                pmu_input,
                pmu: None,
                fecs_attempted: false,
                fecs_context_bytes: None,
                selector_fault: fault,
            });
        }
        if fault.is_some() {
            *out = raw.as_ptr().cast();
            note(pci, 0x4c47_0392, 1);
        } else {
            unsafe { nv_rs_uvm_kvfree(raw.as_ptr().cast()) };
            // A clean gate failure wrote nothing, so it stays retryable.
            return Err(gate_error(pci, error));
        }
        return Err(-5);
    }
    unsafe {
        raw.as_ptr().write(Retained {
            scratch: Some(scratch),
            binding,
            accepted: None,
            pmu_input,
            pmu: None,
            fecs_attempted: false,
            fecs_context_bytes: None,
            selector_fault: transport.io.selector_fault(),
        });
    }
    *out = raw.as_ptr().cast();
    let state = unsafe { &mut *raw.as_ptr() };
    note(pci, 0x4c47_0390, 1);
    let hs = transport.prepared.image();
    let hs_words = unsafe { slice::from_raw_parts(hs.as_ptr().cast::<u32>(), hs.len() / 4) };
    // Reached only after a successful gate, so the snapshot is present; the fault-carrying
    // record is never staged.
    let snapshot = state.scratch.as_mut().ok_or(-5)?;
    snapshot
        .stage_spans(
            transport,
            &[
                (layout.wpr.start, wpr),
                (layout.shadow.start, wpr),
                (layout.hs_image.start, hs_words),
                (layout.sec2_tables.start, tables),
            ],
        )
        .map_err(|error| match error {
            nv_rs_core::gpu::gp104_scratch::Error::Io(err) => err,
            _ => -5,
        })?;
    note(pci, 0x4c47_0390, 2);
    let accepted = gate::accept_load(snapshot, plan, layout, transport)
        .map_err(|error| gate_error(pci, error))?
        .accepted();
    gpu_registry::commit_private(key, lease, || {
        state.accepted = Some(accepted);
    })?;
    note(pci, 0x4c47_0394, (accepted.wpr.start >> 12) as u32);
    note(pci, 0x4c47_0395, (accepted.wpr.end >> 12) as u32);
    Ok(())
}

struct FecsIo<'a> {
    regs: &'a mut crate::gpu::LockedGpuRegisters,
    lease: &'a GpuLease,
    key: Key,
    binding: PmaScratchReservation,
    accepted: AcceptedLoad,
}

impl nv_rs_core::gpu::registers::RegisterIo for FecsIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::read32(self.regs, offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::write32(self.regs, offset, value)
    }
}

impl nv_rs_core::gpu::gp104_fecs::HeldIo for FecsIo<'_> {
    fn verify_hold(&mut self) -> Result<(), i32> {
        if gpu_registry::private_gp104_reservation(self.key, self.lease)? != self.binding {
            return Err(-19);
        }
        let regs = &mut *self.regs;
        if regs.read(0)? != self.lease.boot()?.boot0
            || regs.read(REG_DEVINIT_COMPLETED)? != 2
            || regs.read(LOCAL_MEMORY_RANGE)? != 0x208
            || regs.read(0x87100)? != self.accepted.sec2.cpuctl
            || regs.read(0x87054)? != self.accepted.sec2.instance
        {
            return Err(-5);
        }
        if !gate::matches_held_wpr(private_wpr(regs)?, self.accepted) {
            return Err(-5);
        }
        // WPR selector reads may have raced PCI removal after the first check.
        gpu_registry::commit_private(self.key, self.lease, || {})
    }
}

impl FecsIo<'_> {
    fn verify_pmu_hold(&mut self, policy: gp104_pmu_bind::ResetPolicy) -> Result<(), i32> {
        use nv_rs_core::gpu::gp104_fecs::HeldIo;

        self.verify_hold()?;
        if policy == gp104_pmu_bind::ResetPolicy::PreserveAcrState {
            if self.regs.read(0x87040)? != self.accepted.sec2.mailbox0
                || self.regs.read(0x87044)? != self.accepted.sec2.mailbox1
                || self.regs.read(0x870dc)? != self.accepted.sec2.context_state
            {
                return Err(-5);
            }
            gpu_registry::commit_private(self.key, self.lease, || {})?;
        }
        Ok(())
    }
}

#[inline(never)]
fn note_preserved_bind_failure(io: &mut FecsIo<'_>, pci: *mut c_void, instance: u32) {
    use nv_rs_core::gpu::pmu_ls_start as pmu;

    // One bounded, read-only snapshot at rejection. Keep raw BADF words
    // distinguishable from transport failures, and qualify both by validity.
    let mut valid = 0;
    for (index, register) in [
        pmu::PMU_BASE + 0x08,
        pmu::BIND_DONE,
        pmu::BIND_STATE,
        pmu::REG_10A050,
        pmu::PMU_BASE + 0x54,
        pmu::INSTANCE,
        pmu::CPUCTL,
        pmu::PMU_BASE + 0x240,
        pmu::BOOTVEC,
        pmu::DMACTL,
        pmu::ENGINE_RESET,
        pmu::IDLESTATE,
        pmu::ITFEN,
        pmu::DEBUG1,
    ]
    .into_iter()
    .enumerate()
    {
        let value = io.regs.read(register).unwrap_or(u32::MAX);
        if value != u32::MAX && value >> 20 != 0xbad {
            valid |= 1 << index;
        }
        note(pci, 0x4c47_0411 + index as u32, value);
    }
    note(pci, 0x4c47_0410, valid);
    note(pci, 0x4c47_041f, instance);
}

#[inline(never)]
fn note_pre_ack_sample(pci: *mut c_void, sample: &gp104_pmu_bind::PreAckSample) {
    note(pci, 0x4c47_0420, sample.cause as u32);
    note(pci, 0x4c47_0421, sample.failed);
    note(pci, 0x4c47_0422, sample.attempted);
    note(pci, 0x4c47_0423, sample.valid);
    note(pci, 0x4c47_0424, sample.missing);
    for (index, value) in sample.values.iter().copied().enumerate() {
        note(pci, 0x4c47_0425 + index as u32, value);
    }
}

#[inline(never)]
fn bind_private_pmu(
    io: &mut FecsIo<'_>,
    hold: &mut Retained,
    prepare_fbq: bool,
    policy: gp104_pmu_bind::ResetPolicy,
) -> Result<(), i32> {
    let pci = io.lease.pci_token();
    if hold.pmu.is_some() {
        return Err(-16);
    }
    io.verify_pmu_hold(policy)?;
    if hold.pmu_input.is_none() {
        return Err(-22);
    }
    let place = gp104_pmu_bind::Placement::from_reservation(hold.binding.range).ok_or(-22)?;
    if let Err(status) = gp104_pmu_bind::inspect(io, policy) {
        use nv_rs_core::gpu::pmu_ls_start as pmu;

        note(pci, 0x4c47_03e0, status.0);
        for (index, register) in [
            pmu::REG_10A050,
            pmu::PMU_BASE + 0x54,
            pmu::INSTANCE,
            pmu::PMU_BASE + 0x08,
            pmu::CPUCTL,
            pmu::IDLESTATE,
            pmu::DMACTL,
        ]
        .into_iter()
        .enumerate()
        {
            note(pci, 0x4c47_03e1 + index as u32, io.regs.read(register).unwrap_or(u32::MAX));
        }
        if policy == gp104_pmu_bind::ResetPolicy::PreserveAcrState {
            for (index, register) in [pmu::PMU_BASE + 0x240, pmu::BOOTVEC, pmu::ENGINE_RESET]
                .into_iter()
                .enumerate()
            {
                note(pci, 0x4c47_03e8 + index as u32, io.regs.read(register).unwrap_or(u32::MAX));
            }
        }
        return Err(-16);
    }
    let tables = place.tables();
    let fbq = place.fbq();
    let span = Range {
        start: tables.start,
        end: if prepare_fbq { fbq.end } else { tables.end },
    };
    let mut image = Words::new(span_words(span))?;
    let (table_words, surface_words) = image.split_at_mut(span_words(tables));
    place.compose(table_words).map_err(|_| -22)?;
    if prepare_fbq {
        place.compose_primary_fbq(surface_words).map_err(|_| -22)?;
    }
    let snapshot = Words::new(span_words(span))?;
    let owner = io.lease.try_clone()?;
    let mut scratch_io = unsafe {
        Gp104ScratchIo::attach(io.lease, io.regs, span.start..span.end, FRAMEBUFFER, None)?
    };

    // PRAMIN snapshot reads also change and restore its selector. Remember
    // the attempt before opening that window and keep any unresolved fault.
    let pending = hold.pmu.insert(PmuHold {
        _placement: place,
        backing: None,
        instance: None,
        selector_fault: None,
    });
    note(pci, 0x4c47_03b1, (tables.start >> 12) as u32);
    note(pci, 0x4c47_03b2, (place.fbq().start >> 12) as u32);
    note(pci, 0x4c47_03b0, 1);
    if prepare_fbq {
        note(pci, 0x4c47_03c0, 1);
    }
    let captured = Scratch::capture(span.start, owner, &mut scratch_io, snapshot);
    pending.selector_fault = scratch_io.selector_fault();
    let captured = captured.map_err(|_| -5)?;
    let staged = pending
        .backing
        .insert(captured)
        .stage(&mut scratch_io, &image);
    pending.selector_fault = scratch_io.selector_fault();
    staged.map_err(|error| match error {
        nv_rs_core::gpu::gp104_scratch::Error::Io(err) => err,
        _ => -5,
    })?;
    io.verify_pmu_hold(policy)?;
    note(pci, 0x4c47_03b0, 2);
    if prepare_fbq {
        note(pci, 0x4c47_03c0, 2);
    }
    let mut observe = |point: gp104_pmu_bind::ResidencyPoint, sample: gp104_pmu_bind::ResidencySample| {
        note(pci, 0x4c47_0400, point as u32);
        for (index, value) in sample.values.into_iter().enumerate() {
            note(pci, 0x4c47_0401 + index as u32, value);
        }
        note(pci, 0x4c47_0407, sample.valid);
    };
    let instance = gp104_pmu_bind::bind(
        io,
        place,
        policy,
        |us| unsafe { nv_rs_os_busy_us(us) },
        if prepare_fbq { Some(&mut observe) } else { None },
    )
    .map_err(|error| {
        note(pci, 0x4c47_03b3, error.stage as u32);
        note(pci, 0x4c47_03b4, error.status.0);
        if let Some(sample) = &error.pre_ack {
            note_pre_ack_sample(pci, sample);
        }
        if policy == gp104_pmu_bind::ResetPolicy::PreserveAcrState {
            note_preserved_bind_failure(io, pci, place.instance());
        }
        if error.status == nv_rs_core::gpu::pmu_ls_start::TIMEOUT {
            -110
        } else {
            -5
        }
    })?;
    io.verify_pmu_hold(policy)?;
    gpu_registry::commit_private(io.key, io.lease, || pending.instance = Some(instance))?;
    note(pci, 0x4c47_03b5, instance);
    note(pci, 0x4c47_03b0, 3);
    if prepare_fbq {
        // The checkpoint does not authenticate IMEM or authorize START.
        note(pci, 0x4c47_03c0, 3);
    }
    Ok(())
}

// Observation only: the SEC2 hold does not establish a PMU FBQ binding.
// Even an already-running PMU and plausible cursors cannot authorize INIT ACK.
fn pmu_preflight(io: &mut FecsIo<'_>, pci: *mut c_void, signed_input: bool) -> Result<(), i32> {
    use nv_rs_core::gpu::{gp104_fecs::HeldIo, pmu_fbq as fbq, registers::RegisterIo};
    io.verify_hold()?;
    if !signed_input {
        note(pci, 0x4c47_03a0, 1);
        return Err(-22);
    }
    let offsets = [
        gp104_pmu::PMU_CPUCTL,
        gp104_pmu::PMU_HWCFG,
        fbq::GP104_COMMAND_HEAD,
        fbq::GP104_COMMAND_HEAD + 4,
        fbq::GP104_COMMAND_TAIL,
        fbq::GP104_COMMAND_TAIL + 4,
        fbq::MSGQ_HEAD,
        fbq::MSGQ_TAIL,
    ];
    let mut valid = 0;
    let mut samples = [0; 8];
    for (index, offset) in offsets.into_iter().enumerate() {
        if let Ok(value) = io.read32(offset) {
            if value != u32::MAX && value >> 20 != 0xbad {
                valid |= 1 << index;
            }
            samples[index] = value;
            note(pci, 0x4c47_03a2 + index as u32, value);
        }
    }
    note(pci, 0x4c47_03a1, valid);
    io.verify_hold()?;
    let (stage, error) = if valid != 0xff
        || samples[2..].iter().any(|cursor| *cursor >= fbq::ELEMENTS)
    {
        (2, -5)
    } else if samples[0] != gp104_pmu::STOCK_PMU_CPUCTL || samples[1] != gp104_pmu::STOCK_PMU_HWCFG
    {
        (3, -11)
    } else {
        (4, -95)
    };
    note(pci, 0x4c47_03a0, stage);
    Err(error)
}

/// # Safety
/// Caller serializes the private probe and provides the original retained
/// ACR object. Restoration, publication and module removal are excluded.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gp104_probe_private_fecs(
    pci: *mut c_void,
    key: *const Key,
    hold: *mut Retained,
    mode: u32,
) -> i32 {
    if mode > 4 || key.is_null() || !key.is_aligned() || hold.is_null() || !hold.is_aligned() {
        return -22;
    }
    let key = unsafe { key.read() };
    let result = (|| {
        let lease = unsafe { gpu_registry::acquire_private(key, pci)? };
        let hold = unsafe { &mut *hold };
        if hold.fecs_attempted {
            return Err(-16);
        }
        let accepted = hold.accepted.ok_or(-95)?;
        if hold.scratch.as_ref().map(|s| s.phase())
            != Some(nv_rs_core::gpu::gp104_scratch::Phase::Protected)
            || hold.pma_binding(&lease) != Some(hold.binding)
        {
            return Err(-19);
        }
        let mut regs = unsafe { lease.lock_register_io()? };
        let mut io = FecsIo {
            regs: &mut regs,
            lease: &lease,
            key,
            binding: hold.binding,
            accepted,
        };
        match mode {
            2 | 3 => {
                return bind_private_pmu(
                    &mut io, hold, mode == 3, gp104_pmu_bind::ResetPolicy::Existing,
                );
            }
            4 => {
                return bind_private_pmu(
                    &mut io, hold, true, gp104_pmu_bind::ResetPolicy::PreserveAcrState,
                );
            }
            1 => return pmu_preflight(&mut io, pci, hold.pmu_input.is_some()),
            _ if hold.pmu.is_some() => return Err(-16),
            _ => {}
        }
        hold.fecs_attempted = true;
        match nv_rs_core::gpu::gp104_fecs::discover(&mut io, || unsafe { nv_rs_os_sleep_us(2000) })
        {
            Ok(receipt) => {
                gpu_registry::commit_private(key, &lease, || {
                    hold.fecs_context_bytes = Some(receipt.main_context_bytes);
                })?;
                note(pci, 0x4c47_0397, receipt.main_context_bytes);
                Ok(())
            }
            Err(error) => Err(fecs_error(pci, error)),
        }
    })();
    result.map_or_else(|error| error, |()| 0)
}

fn fecs_error(pci: *mut c_void, error: nv_rs_core::gpu::gp104_fecs::Failure) -> i32 {
    use nv_rs_core::gpu::gp104_fecs::Failure::*;
    let (stage, errno) = match error {
        HoldBefore(err) => (1, err),
        State(state) => {
            note(pci, 0x4c47_0398, state.fecs_control);
            note(pci, 0x4c47_0399, state.gpccs_control);
            note(pci, 0x4c47_039a, state.mailbox);
            (2, -95)
        }
        Frontend(offset, value) => {
            note(pci, 0x4c47_0398, offset);
            note(pci, 0x4c47_0399, value);
            (3, -95)
        }
        Register(offset, status) => {
            note(pci, 0x4c47_0398, offset);
            note(pci, 0x4c47_0399, status.0);
            (4, -5)
        }
        Unavailable(offset, value) => {
            note(pci, 0x4c47_0398, offset);
            note(pci, 0x4c47_0399, value);
            (5, -5)
        }
        Reply(value) => {
            note(pci, 0x4c47_039a, value);
            (6, -5)
        }
        Timeout => (7, -110),
        HoldAfter(err) => (8, err),
    };
    note(pci, 0x4c47_0396, stage);
    errno
}

/// # Safety
/// C passes the checked private owner's key and immutable, SHA-verified
/// firmware bytes. The one-shot probe retains out across every dirty failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gp104_bootstrap_private(
    pci: *mut c_void,
    key: *const Key,
    fw: *const u8,
    fw_len: usize,
    wpr: *const u8,
    wpr_len: usize,
    out: *mut *mut c_void,
) -> i32 {
    if key.is_null()
        || !key.is_aligned()
        || out.is_null()
        || !out.is_aligned()
        || fw.is_null()
        || fw_len != MIN_PACK_BYTES
        || wpr.is_null()
        || wpr_len != WPR_INPUT_BYTES
    {
        return -22;
    }
    let out = unsafe { &mut *out };
    if !out.is_null() {
        return -16;
    }
    let key = unsafe { key.read() };
    let result = (|| {
        note(pci, 0x4c47_03d0, 1);
        let lease = unsafe { gpu_registry::acquire_private(key, pci)? };
        let pack = Pack::parse(unsafe { slice::from_raw_parts(fw, fw_len) }).map_err(|_| -22)?;
        note(pci, 0x4c47_03d0, 2);
        execute(
            &lease,
            key,
            &pack,
            unsafe { slice::from_raw_parts(wpr, wpr_len) },
            out,
        )
    })();
    result.map_or_else(
        |error| {
            note(pci, 0x4c47_03d1, error as u32);
            error
        },
        |()| 0,
    )
}
