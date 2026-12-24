//! Original device-info/PBDMA discovery and 100-byte engine records.
//! Reading/decoding topology never allocates a channel or establishes readiness.
use crate::gpu::{registers::RegisterIo, RuntimeVariant};
use nv_rs_abi::NvStatus;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Backend(NvStatus),
    Runtime,
    PbdmaCount,
    MalformedChain,
    IncompleteChain,
    UnknownEngine,
    RmType,
    NoPbdma,
    Length,
    RegisterFault,
}
#[derive(Clone, Copy, Debug)]
pub struct Metadata {
    pub descriptor: u32,
    pub rc_mask: u32,
    pub mc_index: u32,
    pub name: [u8; 16],
}
#[path = "engine_discovery_data.rs"]
mod data;

// Original RM's ENG_INVALID sentinel. The engine metadata database omits it:
// it identifies a PTOP device that is not a FIFO hardware engine. This is
// skipped only by the opt-in physical M40 activity scan below.
const INVALID_ENGINE_CLASS: u32 = 0xb33b_1500;
pub fn device_class(device_type: u32) -> u32 {
    data::DEVICE_CLASS_MAP
        .get(device_type as usize)
        .copied()
        .unwrap_or(0xb33b1500)
}
pub fn rm_engine_type(descriptor: u32) -> Result<u32, NvStatus> {
    data::RM_TYPES
        .iter()
        .find(|&&(desc, _)| desc == descriptor)
        .map(|&(_, ty)| ty)
        .ok_or(NvStatus::INVALID_ARGUMENT)
}
pub(super) fn metadata_rank(descriptor: u32) -> Result<usize, Error> {
    data::METADATA
        .iter()
        .position(|m| m.descriptor == descriptor)
        .ok_or(Error::UnknownEngine)
}
/// Exact GV100 DATA-entry helpers _nv027812rm and _nv028098rm.
pub fn decode_device_data(raw: u32) -> Result<(u8, u8), Error> {
    decode_device_data_for(raw, Profile::Gv100)
}

#[derive(Clone, Copy)]
pub enum Profile {
    Gv100,
    Gp104,
}

fn decode_device_data_for(raw: u32, profile: Profile) -> Result<(u8, u8), Error> {
    if raw & 0x40000000 != 0 || raw & 4 == 0 {
        Err(Error::MalformedChain)
    } else {
        // GP104 OBJFIFO+4f8 selects `_nv028097rm`, which keeps bits 7:3.
        let fault_mask = match profile {
            Profile::Gv100 => 0x7f,
            Profile::Gp104 => 0x1f,
        };
        Ok((((raw >> 26) & 15) as u8, ((raw >> 3) & fault_mask) as u8))
    }
}
/// Snapshot performs the constructor's actual bounded read order: CFG count,
/// runlist masks, CFG fault-ID base, then64 PTOP device-info words.
pub struct Topology {
    pub pbdma_count: u8,
    pub fault_id_base: u8,
    pub runlist_masks: [u32; 16],
    pub device_words: [u32; 64],
    /// KernelFifo+7c1. The selected GV100 binder _nv005820rm sets it, and the
    /// constructor then skips a device type that has no engine metadata
    /// instead of failing with 0x56. Physical tables contain such devices.
    pub skip_unknown_devices: bool,
}
impl Topology {
    pub const EMPTY: Self = Self {
        pbdma_count: 0,
        fault_id_base: 0,
        runlist_masks: [0; 16],
        device_words: [0; 64],
        skip_unknown_devices: false,
    };

    pub fn read<B: RegisterIo>(io: &mut B, variant: RuntimeVariant) -> Result<Self, Error> {
        let mut snapshot = Self::EMPTY;
        snapshot.read_into(io, variant)?;
        Ok(snapshot)
    }

    /// Fill caller-owned scratch storage without moving a snapshot on the
    /// kernel stack. Only active runlist masks are meaningful. A failed
    /// read leaves partial scratch that must never be published.
    pub(crate) fn read_into(
        &mut self,
        io: &mut impl RegisterIo,
        variant: RuntimeVariant,
    ) -> Result<(), Error> {
        self.read_into_for(io, variant, Profile::Gv100)
    }

    pub(crate) fn read_into_for(
        &mut self,
        io: &mut impl RegisterIo,
        variant: RuntimeVariant,
        profile: Profile,
    ) -> Result<(), Error> {
        if variant != RuntimeVariant::PfMonolithic {
            return Err(Error::Runtime);
        }
        self.skip_unknown_devices = true;
        let count = io.read32(0x2004).map_err(Error::Backend)? & 0xff;
        if count > 16 {
            return Err(Error::PbdmaCount);
        }
        for (i, mask) in self.runlist_masks[..count as usize].iter_mut().enumerate() {
            *mask = io.read32(0x2390 + i as u32 * 4).map_err(Error::Backend)?;
        }
        let fault_id_base = match profile {
            Profile::Gv100 => ((io.read32(0x2004).map_err(Error::Backend)? >> 16) & 0xff) as u8,
            // GP104 OBJFIFO+5e0 selects `_nv027827rm`. The local zero survives.
            Profile::Gp104 => 0,
        };
        for (i, word) in self.device_words.iter_mut().enumerate() {
            *word = io.read32(0x22700 + i as u32 * 4).map_err(Error::Backend)?;
        }
        self.pbdma_count = count as u8;
        self.fault_id_base = fault_id_base;
        Ok(())
    }
    pub fn pbdmas_for_runlist(&self, runlist: u8) -> Result<Pbdmas, Error> {
        if runlist >= 16 || self.pbdma_count > 16 {
            return Err(Error::PbdmaCount);
        }
        let mut out = Pbdmas {
            ids: [0; 2],
            fault_ids: [0; 2],
            count: 0,
        };
        for (id, mask) in self.runlist_masks[..self.pbdma_count as usize]
            .iter()
            .enumerate()
        {
            if mask & (1u32 << runlist) != 0 {
                if out.count == 2 {
                    return Err(Error::PbdmaCount);
                }
                out.ids[out.count as usize] = id as u32;
                out.fault_ids[out.count as usize] = u32::from(self.fault_id_base) + id as u32;
                out.count += 1;
            }
        }
        if out.count == 0 {
            return Err(Error::NoPbdma);
        }
        Ok(out)
    }
    pub fn engines(&self) -> Engines<'_> {
        self.engines_for(Profile::Gv100)
    }

    pub(crate) fn engines_for(&self, profile: Profile) -> Engines<'_> {
        Engines {
            topology: self,
            profile,
            index: 0,
            chain: Chain::EMPTY,
            ended: false,
            trailing: None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pbdmas {
    pub ids: [u32; 2],
    pub fault_ids: [u32; 2],
    pub count: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareEngine {
    pub descriptor: u32,
    pub rm_type: u32,
    pub rc_mask: u32,
    pub mc_index: u32,
    pub name: [u8; 16],
    pub fifo_tag: u8,
    pub runlist: u8,
    pub reset_bit: u8,
    pub interrupt_bit: u8,
    pub device_type: u32,
    pub instance: u8,
    pub mmu_fault_id: u8,
    pub pbdmas: Pbdmas,
}
#[derive(Clone, Copy)]
struct Chain {
    enumeration: Option<u32>,
    device_type: Option<u32>,
    data: Option<u32>,
}
impl Chain {
    const EMPTY: Self = Self {
        enumeration: None,
        device_type: None,
        data: None,
    };
    fn empty(&self) -> bool {
        self.enumeration.is_none() && self.device_type.is_none() && self.data.is_none()
    }
}
pub struct Engines<'a> {
    topology: &'a Topology,
    profile: Profile,
    index: usize,
    chain: Chain,
    ended: bool,
    trailing: Option<SkippedDevice>,
}
/// Fields a skipped device leaves in the constructor's staging row. The row
/// is reused by the next device, so only a device skipped after the last
/// accepted engine survives: the SOFTWARE record is then written over that
/// row and keeps these columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkippedDevice {
    pub reset_bit: u32,
    pub interrupt_bit: u32,
    pub device_type: u32,
    pub instance: u32,
    pub pbdma_fault_ids: [u32; 2],
}
impl Engines<'_> {
    /// The device skipped after the last accepted engine, once iteration ends.
    pub fn trailing_skipped(&self) -> Option<SkippedDevice> {
        self.trailing
    }
}
/// The activity observer needs only PBDMA routing metadata, not the 256-byte
/// PTOP snapshot. Keep that view separate so its kernel stack frame stays small.
trait EngineTopology {
    fn pbdmas_for_runlist(&self, runlist: u8) -> Result<Pbdmas, Error>;
    fn skip_unknown_devices(&self) -> bool;
}

impl EngineTopology for Topology {
    fn pbdmas_for_runlist(&self, runlist: u8) -> Result<Pbdmas, Error> {
        Topology::pbdmas_for_runlist(self, runlist)
    }

    fn skip_unknown_devices(&self) -> bool {
        self.skip_unknown_devices
    }
}

struct ActivityTopology<'a> {
    pbdma_count: u8,
    fault_id_base: u8,
    runlist_masks: &'a [u32; 16],
}

impl EngineTopology for ActivityTopology<'_> {
    fn pbdmas_for_runlist(&self, runlist: u8) -> Result<Pbdmas, Error> {
        if runlist >= 16 || self.pbdma_count > 16 {
            return Err(Error::PbdmaCount);
        }
        let mut out = Pbdmas {
            ids: [0; 2],
            fault_ids: [0; 2],
            count: 0,
        };
        for (id, mask) in self.runlist_masks[..usize::from(self.pbdma_count)]
            .iter()
            .enumerate()
        {
            if mask & (1u32 << runlist) != 0 {
                if out.count == 2 {
                    return Err(Error::PbdmaCount);
                }
                out.ids[out.count as usize] = id as u32;
                out.fault_ids[out.count as usize] = u32::from(self.fault_id_base) + id as u32;
                out.count += 1;
            }
        }
        if out.count == 0 {
            return Err(Error::NoPbdma);
        }
        Ok(out)
    }

    fn skip_unknown_devices(&self) -> bool {
        false
    }
}

impl Chain {
    fn skipped(self, topology: &Topology) -> Option<SkippedDevice> {
        let enumeration = self.enumeration?;
        let runlist = (enumeration >> 21) & 15;
        // The constructor copies the first two matching PBDMA fault IDs.
        let mut pbdma_fault_ids = [0; 2];
        let masks = &topology.runlist_masks[..usize::from(topology.pbdma_count.min(16))];
        for (lane, (id, _)) in pbdma_fault_ids.iter_mut().zip(
            masks
                .iter()
                .enumerate()
                .filter(|(_, mask)| *mask & (1 << runlist) != 0),
        ) {
            *lane = u32::from(topology.fault_id_base) + id as u32;
        }
        Some(SkippedDevice {
            reset_bit: (enumeration >> 9) & 31,
            interrupt_bit: (enumeration >> 15) & 31,
            device_type: self.device_type?,
            instance: (self.data? >> 26) & 15,
            pbdma_fault_ids,
        })
    }
    /// `Ok(None)` is a device the original skips: no engine metadata while
    /// KernelFifo+7c1 is set.
    fn decode<T: EngineTopology>(
        self,
        topology: &T,
        profile: Profile,
        skip_known_non_engine: bool,
    ) -> Result<Option<HardwareEngine>, Error> {
        let enumeration = self.enumeration.ok_or(Error::IncompleteChain)?;
        let device_type = self.device_type.ok_or(Error::IncompleteChain)?;
        let raw = self.data.ok_or(Error::IncompleteChain)?;
        // _nv027812rm takes the instance from any DATA word. _nv028098rm reads
        // the fault ID only when the ENUM word marks a host engine.
        let instance = ((raw >> 26) & 15) as u8;
        let class = device_class(device_type);
        let descriptor = class & 0xffffff00 | u32::from(instance);
        let Some(metadata) = data::METADATA.iter().find(|m| m.descriptor == descriptor) else {
            if enumeration & 0x20 != 0 {
                decode_device_data_for(raw, profile)?;
            }
            // The M40 activity observer may ignore only the known ENG_INVALID
            // mapping. Unknown device types and ordinary engine discovery retain
            // their original fail-closed / selected-binder behavior.
            if skip_known_non_engine
                && data::DEVICE_CLASS_MAP.get(device_type as usize) == Some(&INVALID_ENGINE_CLASS)
            {
                // The sentinel changes only the class interpretation. It does
                // not make a malformed PTOP chain valid.
                if enumeration & 0x38 != 0x38
                    || (enumeration & 4 == 0 && (enumeration >> 9) & 31 != 0)
                {
                    return Err(Error::MalformedChain);
                }
                return Ok(None);
            }
            return if topology.skip_unknown_devices() {
                Ok(None)
            } else {
                Err(Error::UnknownEngine)
            };
        };
        // Source asserts these validity/host flags before accepting known engine
        // metadata. Checked decoder rejects malformed chains instead.
        if enumeration & 0x38 != 0x38 || (enumeration & 4 == 0 && (enumeration >> 9) & 31 != 0) {
            return Err(Error::MalformedChain);
        }
        let (_, mmu_fault_id) = decode_device_data_for(raw, profile)?;
        let rm_type = rm_engine_type(descriptor).map_err(|_| Error::RmType)?;
        let runlist = ((enumeration >> 21) & 15) as u8;
        Ok(Some(HardwareEngine {
            descriptor,
            rm_type,
            rc_mask: metadata.rc_mask,
            mc_index: metadata.mc_index,
            name: metadata.name,
            fifo_tag: ((enumeration >> 26) & 15) as u8,
            runlist,
            reset_bit: ((enumeration >> 9) & 31) as u8,
            interrupt_bit: ((enumeration >> 15) & 31) as u8,
            device_type,
            instance,
            mmu_fault_id,
            pbdmas: topology.pbdmas_for_runlist(runlist)?,
        }))
    }
}
impl Iterator for Engines<'_> {
    type Item = Result<HardwareEngine, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        while self.index < 64 {
            let raw = self.topology.device_words[self.index];
            self.index += 1;
            match raw & 3 {
                0 => continue,
                1 => self.chain.data = Some(raw),
                2 => self.chain.enumeration = Some(raw),
                3 => self.chain.device_type = Some((raw >> 2) & 0x1fffffff),
                _ => unreachable!(),
            }
            if raw & 0x80000000 == 0 {
                let chain = self.chain;
                self.chain = Chain::EMPTY;
                match chain.decode(self.topology, self.profile, false) {
                    Ok(Some(engine)) => {
                        self.trailing = None;
                        return Some(Ok(engine));
                    }
                    Ok(None) => {
                        self.trailing = chain.skipped(self.topology);
                        continue;
                    }
                    Err(error) => return Some(Err(error)),
                }
            }
        }
        self.ended = true;
        if self.chain.empty() {
            None
        } else {
            Some(Err(Error::IncompleteChain))
        }
    }
}
/// Original table record:16 engine-data words,2 PBDMA IDs,2 fault IDs,
/// count at+80 and16-byte name at+84. Column15 is retained but unnamed.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineRecord {
    words: [u32; 21],
    name: [u8; 16],
}
impl EngineRecord {
    pub(super) const EMPTY: Self = Self {
        words: [0; 21],
        name: [0; 16],
    };
    pub(super) fn from_hardware(engine: HardwareEngine) -> Self {
        let mut row = Self::EMPTY;
        row.words[..11].copy_from_slice(&[
            engine.descriptor,
            u32::from(engine.fifo_tag),
            engine.rm_type,
            u32::from(engine.runlist),
            u32::from(engine.mmu_fault_id),
            engine.rc_mask,
            u32::from(engine.reset_bit),
            u32::from(engine.interrupt_bit),
            engine.mc_index,
            engine.device_type,
            u32::from(engine.instance),
        ]);
        row.words[12] = 1;
        row.words[16..18].copy_from_slice(&engine.pbdmas.ids);
        row.words[18..20].copy_from_slice(&engine.pbdmas.fault_ids);
        row.words[20] = u32::from(engine.pbdmas.count);
        row.name = engine.name;
        row
    }
    pub(super) fn software_from(source: &Self, staged: Option<SkippedDevice>) -> Self {
        let mut row = Self::EMPTY;
        if let Some(staged) = staged {
            row.words[6] = staged.reset_bit;
            row.words[7] = staged.interrupt_bit;
            row.words[9] = staged.device_type;
            row.words[10] = staged.instance;
            row.words[18..20].copy_from_slice(&staged.pbdma_fault_ids);
        }
        row.words[0] = 0x95a6f500;
        row.words[1] = u32::MAX;
        row.words[2] = 0x2d;
        row.words[3] = source.words[3];
        row.words[4] = u32::MAX;
        row.words[16..18].copy_from_slice(&source.words[16..18]);
        row.words[20] = source.words[20];
        row.name = *b"SOFTWARE\0\0\0\0\0\0\0\0";
        row
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != 100 {
            return Err(Error::Length);
        }
        let mut words = [0; 21];
        for (word, bytes) in words.iter_mut().zip(bytes[..84].as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        if words[20] > 2 {
            return Err(Error::PbdmaCount);
        }
        let mut name = [0; 16];
        name.copy_from_slice(&bytes[84..]);
        Ok(Self { words, name })
    }
    pub fn to_bytes(&self) -> [u8; 100] {
        let mut bytes = [0; 100];
        for (word, out) in self.words.iter().zip(bytes[..84].as_chunks_mut::<4>().0) {
            *out = word.to_le_bytes();
        }
        bytes[84..].copy_from_slice(&self.name);
        bytes
    }
    pub fn descriptor(&self) -> u32 {
        self.words[0]
    }
    pub fn pbdmas(&self) -> &[u32] {
        &self.words[16..16 + self.words[20] as usize]
    }
    /// The first PBDMA word as stored, whatever the count: the busy check
    /// _nv027871rm reads it without looking at the count.
    pub fn first_pbdma_word(&self) -> u32 {
        self.words[16]
    }
    pub fn fault_ids(&self) -> &[u32] {
        &self.words[18..18 + self.words[20] as usize]
    }
    pub fn name(&self) -> &[u8; 16] {
        &self.name
    }
}
/// Original _nv027765rm selects the first not-yet-used PBDMA for each copy
/// engine in table order. It changes ID0/count only, retaining fault-ID words
/// exactly as the original; no host scheduler state or HW mapping is modified.
pub fn normalize_copy_pbdmas(records: &mut [EngineRecord]) -> Result<(), Error> {
    for row in records.iter().filter(|r| r.descriptor() >> 8 == 0x793ceb) {
        if row.pbdmas().iter().any(|&id| id >= 512) {
            return Err(Error::PbdmaCount);
        }
    }
    let mut used = [0u64; 8];
    for row in records
        .iter_mut()
        .filter(|r| r.descriptor() >> 8 == 0x793ceb)
    {
        if let Some(id) = row
            .pbdmas()
            .iter()
            .copied()
            .find(|&id| used[id as usize / 64] & (1u64 << (id % 64)) == 0)
        {
            row.words[16] = id;
            row.words[20] = 1;
            used[id as usize / 64] |= 1u64 << (id % 64);
        }
    }
    Ok(())
}
/// Validated original data columns0..14. Opaque15 and input-only16/17 are not
/// silently given CPU-source enum meanings; original proprietary selectors differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Column(u8);
impl Column {
    pub fn new(value: u8) -> Result<Self, NvStatus> {
        if value < 15 {
            Ok(Self(value))
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }
    pub const DESCRIPTOR: Self = Self(0);
    pub const FIFO_TAG: Self = Self(1);
    pub const RUNLIST: Self = Self(3);
    pub const MMU_FAULT: Self = Self(4);
    pub const INTERRUPT_BIT: Self = Self(7);
    pub const MC_ENGINE: Self = Self(8);
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selector {
    Column(Column, u32),
    Index(u32),
    Pbdma(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub value: u32,
    pub record: usize,
    pub non_host_specific: bool,
}
fn locate(records: &[EngineRecord], selector: Selector) -> Result<usize, NvStatus> {
    match selector {
        Selector::Index(i) => {
            if (i as usize) < records.len() {
                Ok(i as usize)
            } else {
                Err(NvStatus::INVALID_ARGUMENT)
            }
        }
        Selector::Column(column, value) => records
            .iter()
            .position(|r| r.words[column.0 as usize] == value)
            .ok_or(NvStatus(0x57)),
        Selector::Pbdma(id) => records
            .iter()
            .position(|r| r.pbdmas().contains(&id))
            .ok_or(NvStatus(0x57)),
    }
}
pub fn translate(
    records: &[EngineRecord],
    selector: Selector,
    output: Column,
) -> Result<Translation, NvStatus> {
    let record = locate(records, selector)?;
    let row = &records[record];
    Ok(Translation {
        value: row.words[output.0 as usize],
        record,
        non_host_specific: matches!(output.0, 1 | 3 | 11 | 13 | 14) && row.words[12] == 0,
    })
}
pub fn translate_gv100_fault(
    records: &[EngineRecord],
    fault_id: u32,
    max_subcontexts: u32,
    output: Column,
) -> Result<Translation, NvStatus> {
    let gr = translate(
        records,
        Selector::Column(Column::DESCRIPTOR, 0xd334df00),
        Column::MMU_FAULT,
    )?
    .value;
    let id = if fault_id >= gr && fault_id < gr.wrapping_add(max_subcontexts) {
        gr
    } else {
        fault_id
    };
    translate(records, Selector::Column(Column::MMU_FAULT, id), output)
}
/// Exact GetEnginePbdmaIds lookup accepts index or a regular column; its missing
/// row status is INVALID_ARGUMENT, unlike Xlate's OBJECT_NOT_FOUND0x57.
pub fn engine_pbdmas(records: &[EngineRecord], selector: Selector) -> Result<&[u32], NvStatus> {
    if matches!(selector, Selector::Pbdma(_)) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let record = locate(records, selector).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    Ok(records[record].pbdmas())
}

/// Full cached constructor table includes a trailing SOFTWARE row. Hardware-only
/// snapshots must not be passed off as this completed original table.
pub fn hardware_engine_count(records: &[EngineRecord]) -> Result<usize, NvStatus> {
    if records.last().is_some_and(|r| r.descriptor() == 0x95a6f500) {
        Ok(records.len() - 1)
    } else {
        Err(NvStatus(0x40))
    }
}
/// One ordered hardware-reference observation from the completed cached engine
/// table. A clear observation is not full quiescence: fault-buffer draining,
/// FB flush and scheduling ownership are still required before PDB publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceObservation {
    BusyPbdma(u32),
    BusyEngine { descriptor: u32, fifo_tag: u32 },
    NoReferencesObserved,
}
pub fn observe_runlist_references<B: RegisterIo>(
    io: &mut B,
    variant: RuntimeVariant,
    records: &[EngineRecord],
    runlist: u8,
    channel: super::gv100_channel::Id,
    tsg: super::gv100_channel::Id,
) -> Result<ReferenceObservation, Error> {
    if variant != RuntimeVariant::PfMonolithic {
        return Err(Error::Runtime);
    }
    if runlist >= 16 {
        return Err(Error::MalformedChain);
    }
    let hardware_count = hardware_engine_count(records).map_err(Error::Backend)?;
    let pbdmas = engine_pbdmas(
        records,
        Selector::Column(Column::RUNLIST, u32::from(runlist)),
    )
    .map_err(Error::Backend)?;
    if pbdmas.iter().any(|&id| id >= 16)
        || records[..hardware_count]
            .iter()
            .any(|r| r.words[3] == u32::from(runlist) && r.words[1] >= 16)
    {
        return Err(Error::MalformedChain);
    }
    for &id in pbdmas {
        let raw = io.read32(0x3080 + id * 4).map_err(Error::Backend)?;
        if super::gv100_channel::pbdma_references_tsg(raw, tsg) {
            return Ok(ReferenceObservation::BusyPbdma(id));
        }
    }
    for row in &records[..hardware_count] {
        if row.words[3] == u32::from(runlist) {
            let tag = row.words[1];
            let raw = io.read32(0x2640 + tag * 8).map_err(Error::Backend)?;
            if super::gv100_channel::engine_references_channel_or_tsg(raw, channel, tsg) {
                return Ok(ReferenceObservation::BusyEngine {
                    descriptor: row.descriptor(),
                    fifo_tag: tag,
                });
            }
        }
    }
    Ok(ReferenceObservation::NoReferencesObserved)
}

/// Why a read-only physical-GPU activity sample is considered busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareActivity {
    Idle,
    GrBusy {
        pmc_enable: u32,
        current_context: u32,
        activity_pending: u32,
        status_refresh: u32,
    },
    UnknownEngine {
        ptop_word_index: u8,
        enumeration: u32,
        device_type: u32,
        data: u32,
    },
    FifoEngineBusy {
        fifo_tag: u8,
        status: u32,
    },
    /// A PBDMA has a loaded channel or is changing channel context.
    PbdmaBusy {
        pbdma: u8,
        status: u32,
    },
}

impl HardwareActivity {
    /// Unknown engine metadata is busy: it must never qualify an idle downshift.
    pub const fn is_busy(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// Read-only M40/GM200 PF activity observation.
///
/// This reads GR's active-context predicate and every recognized PTOP/FIFO
/// engine, including independent copy, video, and SEC2 engines. PTOP is
/// consumed as a stream to avoid constructing the full 256-byte device table
/// on the kernel stack. The stock `_nv027871rm` engine-status helper returns
/// bit 15 as its busy result; bit 31 alone is not treated as busy.
///
/// The M40's PTOP contains a device mapped to the known `ENG_INVALID` class
/// (`0xb33b1500`). Only that known sentinel is skipped here. Unknown device
/// types, malformed chains, register faults, and MMIO errors fail closed.
pub fn observe_hardware_activity<B: RegisterIo>(
    io: &mut B,
    variant: RuntimeVariant,
) -> Result<HardwareActivity, Error> {
    // These register reads are for a PF-monolithic runtime only. Reject VF/GSP
    // variants before touching PF-only GR/PFIFO registers.
    if variant != RuntimeVariant::PfMonolithic {
        return Err(Error::Runtime);
    }
    const PBDMA_STATUS: u32 = 0x3080;
    const PBDMA_CHAN_STATUS_MASK: u32 = 0x0000_e000;
    const ENGINE_STATUS: u32 = 0x2640;
    const GR_STATUS_REFRESH: u32 = 0x40_0700;
    const PMC_ENABLE: u32 = 0x200;
    const GR_CUR_CTX: u32 = 0x40_9b00;
    const GR_ACTIVITY_PENDING: u32 = 0x40_060c;

    let pmc_enable = io.read32(PMC_ENABLE).map_err(Error::Backend)?;
    let current_context = io.read32(GR_CUR_CTX).map_err(Error::Backend)?;
    let activity_pending = io.read32(GR_ACTIVITY_PENDING).map_err(Error::Backend)?;
    let status_refresh = io.read32(GR_STATUS_REFRESH).map_err(Error::Backend)?;
    for value in [
        pmc_enable,
        current_context,
        activity_pending,
        status_refresh,
    ] {
        if crate::gpu::bar0_poll::is_pri_fault_word(value) {
            return Err(Error::RegisterFault);
        }
    }
    if (pmc_enable & (1 << 12)) != 0
        && (current_context & 0x8000_0000) != 0
        && (activity_pending & 1) != 0
    {
        return Ok(HardwareActivity::GrBusy {
            pmc_enable,
            current_context,
            activity_pending,
            status_refresh,
        });
    }
    let cfg = io.read32(0x2004).map_err(Error::Backend)?;
    if crate::gpu::bar0_poll::is_pri_fault_word(cfg) {
        return Err(Error::RegisterFault);
    }
    let pbdma_count = cfg & 0xff;
    if pbdma_count > 16 {
        return Err(Error::PbdmaCount);
    }
    // Non-zero distinct initial values avoid a compiler-generated zero-fill;
    // only the prefix below pbdma_count is read or consumed.
    let mut runlist_masks = core::array::from_fn(|index| index as u32);
    for (i, mask) in runlist_masks[..pbdma_count as usize].iter_mut().enumerate() {
        let raw = io.read32(0x2390 + i as u32 * 4).map_err(Error::Backend)?;
        if crate::gpu::bar0_poll::is_pri_fault_word(raw) {
            return Err(Error::RegisterFault);
        }
        *mask = raw;
    }
    let fault_cfg = io.read32(0x2004).map_err(Error::Backend)?;
    if crate::gpu::bar0_poll::is_pri_fault_word(fault_cfg) {
        return Err(Error::RegisterFault);
    }
    let fault_id_base = ((fault_cfg >> 16) & 0xff) as u8;
    let topology = ActivityTopology {
        pbdma_count: pbdma_count as u8,
        fault_id_base,
        runlist_masks: &runlist_masks,
    };

    // Stream the 64 PTOP words. Only the active runlists and FIFO tags are
    // retained, not a full [u32; 64] device_words snapshot.
    let mut chain = Chain::EMPTY;
    let mut engine_count = 0usize;
    let mut active_runlists = 0u16;
    let mut active_tags = 0u16;
    for index in 0..64u32 {
        let raw = io.read32(0x22700 + index * 4).map_err(Error::Backend)?;
        match raw & 3 {
            0 => continue,
            1 => chain.data = Some(raw),
            2 => chain.enumeration = Some(raw),
            3 => chain.device_type = Some((raw >> 2) & 0x1fff_ffff),
            _ => unreachable!(),
        }
        if raw & 0x8000_0000 == 0 {
            let completed = chain;
            chain = Chain::EMPTY;
            match completed.decode(&topology, Profile::Gv100, true) {
                Ok(Some(engine)) => {
                    if engine.pbdmas.count == 0 {
                        return Err(Error::NoPbdma);
                    }
                    engine_count += 1;
                    active_runlists |= 1u16 << engine.runlist;
                    active_tags |= 1u16 << engine.fifo_tag;
                }
                Ok(None) => {}
                Err(Error::UnknownEngine) => {
                    return Ok(HardwareActivity::UnknownEngine {
                        ptop_word_index: index as u8,
                        enumeration: completed.enumeration.unwrap_or(0),
                        device_type: completed.device_type.unwrap_or(0),
                        data: completed.data.unwrap_or(0),
                    });
                }
                Err(error) => return Err(error),
            }
        }
    }
    if !chain.empty() {
        return Err(Error::IncompleteChain);
    }
    if engine_count == 0 {
        return Err(Error::UnknownEngine);
    }

    // Collect every PBDMA routed to an active runlist. Some runlists are
    // served by two PBDMAs; checking only ids[0] could incorrectly report idle
    // while the second PBDMA still has a channel loaded or is switching it.
    let mut active_pbdmas = 0u16;
    for runlist in 0..16u8 {
        if active_runlists & (1u16 << runlist) == 0 {
            continue;
        }
        let pbdmas = topology.pbdmas_for_runlist(runlist)?;
        for &pbdma in pbdmas.ids.iter().take(usize::from(pbdmas.count)) {
            if pbdma >= 16 {
                return Err(Error::PbdmaCount);
            }
            active_pbdmas |= 1u16 << pbdma;
        }
    }
    for pbdma in 0..16u8 {
        if active_pbdmas & (1u16 << pbdma) == 0 {
            continue;
        }
        let status = io
            .read32(PBDMA_STATUS.wrapping_add(u32::from(pbdma).wrapping_mul(4)))
            .map_err(Error::Backend)?;
        if crate::gpu::bar0_poll::is_pri_fault_word(status) {
            return Err(Error::RegisterFault);
        }
        // NV_PFIFO_PBDMA_STATUS.CHAN_STATUS: INVALID is the only idle
        // state; VALID and CHSW_{LOAD,SAVE,SWITCH} mean the PBDMA still owns
        // or is transitioning a channel, so the observer must fail busy.
        if status & PBDMA_CHAN_STATUS_MASK != 0 {
            return Ok(HardwareActivity::PbdmaBusy { pbdma, status });
        }
    }

    // A refresh read precedes each FIFO status sample, as in stock's helper.
    for tag in 0..16u8 {
        if active_tags & (1u16 << tag) == 0 {
            continue;
        }
        let refresh = io.read32(GR_STATUS_REFRESH).map_err(Error::Backend)?;
        if crate::gpu::bar0_poll::is_pri_fault_word(refresh) {
            return Err(Error::RegisterFault);
        }
        let status = io
            .read32(ENGINE_STATUS.wrapping_add(u32::from(tag).wrapping_mul(8)))
            .map_err(Error::Backend)?;
        if crate::gpu::bar0_poll::is_pri_fault_word(status) {
            return Err(Error::RegisterFault);
        }
        if (status & 0x0000_8000) != 0 {
            return Ok(HardwareActivity::FifoEngineBusy {
                fifo_tag: tag,
                status,
            });
        }
    }
    Ok(HardwareActivity::Idle)
}

/// Boolean convenience wrapper for users that do not need diagnostic details.
pub fn any_hardware_engine_busy<B: RegisterIo>(
    io: &mut B,
    variant: RuntimeVariant,
) -> Result<bool, Error> {
    Ok(observe_hardware_activity(io, variant)?.is_busy())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{vec, vec::Vec};
    mod oracle {
        include!("engine_discovery_vectors.rs");
    }
    fn records() -> Vec<EngineRecord> {
        oracle::FIXTURE
            .as_chunks::<100>()
            .0
            .iter()
            .map(|r| EngineRecord::from_bytes(r).unwrap())
            .collect()
    }
    fn selector(ty: u8, val: u32) -> Selector {
        match ty {
            16 => Selector::Index(val),
            17 => Selector::Pbdma(val),
            _ => Selector::Column(Column::new(ty).unwrap(), val),
        }
    }
    #[test]
    fn original_instruction_engine_translation_and_pbdma_lookup() {
        let rows = records();
        assert_eq!(hardware_engine_count(&rows), Ok(2));
        for &(input, value, out, status, expected) in oracle::XLATE {
            let actual = translate(&rows, selector(input, value), Column::new(out).unwrap());
            if status == 0 {
                assert_eq!(actual.unwrap().value, expected);
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
        for &(ty, value, status, expected) in oracle::PBDMAS {
            let actual = engine_pbdmas(&rows, selector(ty, value));
            if status == 0 {
                assert_eq!(actual.unwrap(), expected);
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
        for &(fault, max, out, status, expected) in oracle::FAULT {
            let actual = translate_gv100_fault(&rows, fault, max, Column::new(out).unwrap());
            if status == 0 {
                assert_eq!(actual.unwrap().value, expected);
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
        assert!(
            translate(&rows, Selector::Index(2), Column::RUNLIST)
                .unwrap()
                .non_host_specific
        );
        assert_eq!(Column::new(15), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(Column::new(17), Err(NvStatus::NOT_SUPPORTED));
    }
    #[test]
    fn original_ce_normalizer_preserves_complete_record_bytes() {
        for &(before, after) in oracle::NORMALIZED {
            let mut rows = before
                .as_chunks::<100>()
                .0
                .iter()
                .map(|r| EngineRecord::from_bytes(r).unwrap())
                .collect::<Vec<_>>();
            normalize_copy_pbdmas(&mut rows).unwrap();
            let actual = rows.iter().flat_map(|r| r.to_bytes()).collect::<Vec<_>>();
            assert_eq!(actual, after);
        }
        let mut malformed = records();
        malformed[1].words[16] = 512;
        let old = malformed.clone();
        assert_eq!(
            normalize_copy_pbdmas(&mut malformed),
            Err(Error::PbdmaCount)
        );
        assert_eq!(malformed, old);
    }
    #[test]
    fn extracted_metadata_matches_original_instruction_lookups() {
        for &(ty, expected) in oracle::DEVICE {
            assert_eq!(device_class(ty), expected);
        }
        for &(descriptor, status, expected) in oracle::RM {
            let actual = rm_engine_type(descriptor);
            if status == 0 {
                assert_eq!(actual, Ok(expected));
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
    }
    struct ActivityIo {
        topology: Topology,
        busy_tag: Option<u32>,
        busy_status: u32,
        gr_active: bool,
        fail: Option<u32>,
        pri_fault_on: Option<(u32, u8)>,
        reads_2004: u8,
        pbdma_status: [u32; 16],
    }
    impl RegisterIo for ActivityIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.fail == Some(offset) {
                return Err(NvStatus(0x51));
            }
            let occurrence = if offset == 0x2004 {
                self.reads_2004 = self.reads_2004.saturating_add(1);
                self.reads_2004
            } else {
                1
            };
            if self.pri_fault_on == Some((offset, occurrence)) {
                return Ok(0xbadf_0002);
            }
            if offset == 0x2004 {
                return Ok((u32::from(self.topology.fault_id_base) << 16)
                    | u32::from(self.topology.pbdma_count));
            }
            if (0x2390..0x23d0).contains(&offset) {
                return Ok(self.topology.runlist_masks[((offset - 0x2390) / 4) as usize]);
            }
            if (0x22700..0x22800).contains(&offset) {
                return Ok(self.topology.device_words[((offset - 0x22700) / 4) as usize]);
            }
            if offset == 0x200 {
                return Ok(if self.gr_active { 1 << 12 } else { 0 });
            }
            if offset == 0x40_9b00 {
                return Ok(if self.gr_active { 0x8000_0000 } else { 0 });
            }
            if offset == 0x40_060c {
                return Ok(u32::from(self.gr_active));
            }
            if offset == 0x40_0700 {
                return Ok(0);
            }
            if (0x3080..0x30c0).contains(&offset) && (offset - 0x3080).is_multiple_of(4) {
                return Ok(self.pbdma_status[((offset - 0x3080) / 4) as usize]);
            }
            if (0x2640..0x2800).contains(&offset) && (offset - 0x2640).is_multiple_of(8) {
                let tag = (offset - 0x2640) / 8;
                return Ok(if self.busy_tag == Some(tag) {
                    self.busy_status
                } else {
                    0
                });
            }
            panic!("unexpected activity read {offset:#x}");
        }

        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("activity observer must be read-only");
        }
    }

    #[test]
    fn physical_activity_rejects_non_pf_runtime_before_mmio() {
        struct NoRead;
        impl RegisterIo for NoRead {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                panic!("unexpected MMIO read for non-PF runtime at {offset:#x}");
            }

            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                panic!("unexpected MMIO write for non-PF runtime at {offset:#x}: {value:#x}");
            }
        }

        assert_eq!(
            observe_hardware_activity(&mut NoRead, RuntimeVariant::Vf),
            Err(Error::Runtime)
        );
    }

    #[test]
    fn physical_activity_observes_copy_and_gr_work_without_writes() {
        let mut io = ActivityIo {
            topology: topology(),
            busy_tag: Some(2),
            busy_status: 1 << 15,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::FifoEngineBusy {
                fifo_tag: 2,
                status: 1 << 15,
            })
        );
        assert_eq!(
            any_hardware_engine_busy(&mut io, RuntimeVariant::PfMonolithic),
            Ok(true)
        );

        // The stock helper's result is bit 15; unrelated bit 31 alone is idle.
        io.busy_status = 1 << 31;
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::Idle)
        );
        io.busy_status = 1 << 15;
        io.busy_tag = None;
        io.gr_active = true;
        assert!(matches!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::GrBusy {
                pmc_enable,
                current_context,
                activity_pending,
                ..
            }) if pmc_enable == 1 << 12
                && current_context == 0x8000_0000
                && activity_pending == 1
        ));
        assert_eq!(
            any_hardware_engine_busy(&mut io, RuntimeVariant::PfMonolithic),
            Ok(true)
        );
        io.gr_active = false;
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::Idle)
        );
    }

    #[test]
    fn physical_activity_skips_only_known_eng_invalid_and_rejects_unknowns() {
        let mut known_non_engine = topology();
        let original = known_non_engine.device_words;
        known_non_engine.device_words[3..6].copy_from_slice(&[
            0x9082_8c3e,
            0x8000_0007,
            0x0010_40ad,
        ]);
        known_non_engine.device_words[6..9].copy_from_slice(&original[3..6]);
        let mut io = ActivityIo {
            topology: known_non_engine,
            busy_tag: Some(2),
            busy_status: 1 << 15,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::FifoEngineBusy {
                fifo_tag: 2,
                status: 1 << 15,
            })
        );
        io.busy_tag = None;
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::Idle)
        );

        // Malformed DATA remains malformed even on the known non-engine row.
        let mut malformed_non_engine = topology();
        malformed_non_engine.device_words[3..6].copy_from_slice(&[
            0x9082_8c3e,
            0x8000_0007,
            0x0010_40a9,
        ]);
        let mut io = ActivityIo {
            topology: malformed_non_engine,
            busy_tag: None,
            busy_status: 1 << 15,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::MalformedChain)
        );

        // A malformed enumeration on the known non-engine row must also
        // remain malformed; only a well-formed ENG_INVALID row is skipped.
        let mut malformed_enum = topology();
        malformed_enum.device_words[3] = 0x9082_8c36;
        let mut io = ActivityIo {
            topology: malformed_enum,
            busy_tag: None,
            busy_status: 1 << 15,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::MalformedChain)
        );

        // A type outside the extracted map is genuinely unknown and fails closed.
        let mut unknown = topology();
        unknown.device_words[1] = 0x8000_0003 | (99 << 2);
        let mut io = ActivityIo {
            topology: unknown,
            busy_tag: None,
            busy_status: 1 << 15,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        assert!(matches!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Ok(HardwareActivity::UnknownEngine {
                device_type: 99,
                ..
            })
        ));
    }

    #[test]
    fn physical_activity_fails_closed_on_fifo_topology_pri_faults() {
        for fault in [(0x2004, 1), (0x2390, 1), (0x2394, 1), (0x2004, 2)] {
            let mut io = ActivityIo {
                topology: topology(),
                busy_tag: None,
                busy_status: 0,
                gr_active: false,
                fail: None,
                pri_fault_on: Some(fault),
                reads_2004: 0,
                pbdma_status: [0; 16],
            };
            assert_eq!(
                observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
                Err(Error::RegisterFault),
                "PRI fault at {:#x} read {}",
                fault.0,
                fault.1
            );
        }
    }

    #[test]
    fn physical_activity_checks_every_pbdma_on_two_pbdma_runlist() {
        let mut io = ActivityIo {
            topology: topology(),
            busy_tag: None,
            busy_status: 0,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        // PBDMA 1 is the second member of runlist 3's PBDMA mapping.
        // Every non-INVALID channel state (VALID and channel-switch
        // LOAD/SAVE/SWITCH) must be reported as busy.
        for channel_state in [1u32, 5, 6, 7] {
            let status = channel_state << 13;
            io.pbdma_status[1] = status;
            assert_eq!(
                observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
                Ok(HardwareActivity::PbdmaBusy { pbdma: 1, status }),
                "second PBDMA channel state {channel_state}"
            );
        }

        // A PRI fault on that second PBDMA is just as fail-closed as one on
        // the first and must never be decoded as an idle channel state.
        io.pbdma_status[1] = 0xbadf_0002;
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::RegisterFault)
        );
    }

    #[test]
    fn physical_activity_fails_closed_on_pri_faults_and_mmio_errors() {
        let mut io = ActivityIo {
            topology: topology(),
            busy_tag: None,
            busy_status: 0,
            gr_active: false,
            fail: None,
            pri_fault_on: None,
            reads_2004: 0,
            pbdma_status: [0; 16],
        };
        io.fail = Some(0x2650);
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::Backend(NvStatus(0x51)))
        );

        io.fail = None;
        io.busy_status = u32::MAX;
        io.busy_tag = Some(2);
        assert_eq!(
            observe_hardware_activity(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::RegisterFault)
        );
    }

    fn topology() -> Topology {
        let mut words = [0; 64];
        words[..6].copy_from_slice(&[
            0x8000003e | (2 << 21) | (1 << 9) | (2 << 15),
            0x80000003,
            5 | (0x10 << 3),
            0x8000003e | (2 << 26) | (3 << 21) | (7 << 9) | (8 << 15),
            0x80000003 | (19 << 2),
            5 | (2 << 26) | (0x20 << 3),
        ]);
        let mut masks = [0; 16];
        masks[0] = (1 << 2) | (1 << 3);
        masks[1] = 1 << 3;
        Topology {
            pbdma_count: 2,
            fault_id_base: 0x20,
            runlist_masks: masks,
            device_words: words,
            skip_unknown_devices: false,
        }
    }
    #[test]
    fn original_instruction_data_entry_decoder_cases() {
        for &(raw, instance, status, fault) in oracle::DEVICE_DATA {
            let actual = decode_device_data(raw);
            if status == 0 {
                assert_eq!(actual, Ok((instance, fault as u8)));
            } else {
                assert_eq!(actual, Err(Error::MalformedChain));
            }
        }
    }
    #[test]
    fn hardware_chain_decoder_keeps_real_routes_and_static_metadata() {
        let t = topology();
        let mut engines = t.engines();
        let gr = engines.next().unwrap().unwrap();
        let ce = engines.next().unwrap().unwrap();
        assert!(engines.next().is_none());
        assert_eq!(
            (gr.descriptor, gr.rm_type, gr.rc_mask, gr.mc_index),
            (0xd334df00, 1, 0x33, 0x54)
        );
        assert_eq!(
            (
                gr.fifo_tag,
                gr.runlist,
                gr.reset_bit,
                gr.interrupt_bit,
                gr.mmu_fault_id
            ),
            (0, 2, 1, 2, 0x10)
        );
        assert_eq!(
            gr.pbdmas,
            Pbdmas {
                ids: [0, 0],
                fault_ids: [0x20, 0],
                count: 1
            }
        );
        assert_eq!(
            (ce.descriptor, ce.rm_type, ce.fifo_tag, ce.instance),
            (0x793ceb02, 0xb, 2, 2)
        );
        assert_eq!(
            ce.pbdmas,
            Pbdmas {
                ids: [0, 1],
                fault_ids: [0x20, 0x21],
                count: 2
            }
        );
    }
    struct Io {
        topology: Topology,
        reads: Vec<u32>,
        bad_count: bool,
        fail: Option<u32>,
    }
    impl RegisterIo for Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            if self.fail == Some(offset) {
                return Err(NvStatus(0x51));
            }
            if offset == 0x2004 {
                return Ok((u32::from(self.topology.fault_id_base) << 16)
                    | if self.bad_count {
                        17
                    } else {
                        u32::from(self.topology.pbdma_count)
                    });
            }
            if (0x2390..0x23d0).contains(&offset) {
                return Ok(self.topology.runlist_masks[((offset - 0x2390) / 4) as usize]);
            }
            if (0x22700..0x22800).contains(&offset) {
                return Ok(self.topology.device_words[((offset - 0x22700) / 4) as usize]);
            }
            panic!("unexpected read");
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("read-only discovery");
        }
    }
    #[test]
    fn actual_bounded_register_read_order_and_failures() {
        let mut io = Io {
            topology: topology(),
            reads: Vec::new(),
            bad_count: false,
            fail: None,
        };
        let snapshot = Topology::read(&mut io, RuntimeVariant::PfMonolithic).unwrap();
        assert_eq!(&io.reads[..4], &[0x2004, 0x2390, 0x2394, 0x2004]);
        assert_eq!(
            &io.reads[4..],
            &(0..64).map(|i| 0x22700 + i * 4).collect::<Vec<_>>()
        );
        assert_eq!(snapshot.engines().count(), 2);
        let before = io.reads.len();
        assert!(matches!(
            Topology::read(&mut io, RuntimeVariant::Vf),
            Err(Error::Runtime)
        ));
        assert_eq!(io.reads.len(), before);
        io.reads.clear();
        io.bad_count = true;
        assert!(matches!(
            Topology::read(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::PbdmaCount)
        ));
        assert_eq!(io.reads, vec![0x2004]);
        io.bad_count = false;
        io.fail = Some(0x2394);
        assert!(matches!(
            Topology::read(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::Backend(NvStatus(0x51)))
        ));
        assert_eq!(io.reads.last(), Some(&0x2394));
    }
    #[test]
    fn discovered_runlist_routes_drive_ordered_real_status_reads() {
        struct Status {
            reads: Vec<u32>,
            pbdma: u32,
            engine: u32,
        }
        impl RegisterIo for Status {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.reads.push(offset);
                Ok(if offset >= 0x3080 {
                    self.pbdma
                } else {
                    self.engine
                })
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                panic!("observation never writes");
            }
        }
        let mut io = Status {
            reads: Vec::new(),
            pbdma: 0,
            engine: 0,
        };
        let rows = records();
        let channel = super::super::gv100_channel::Id::new(7).unwrap();
        let tsg = super::super::gv100_channel::Id::new(42).unwrap();
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &rows,
                3,
                channel,
                tsg
            ),
            Ok(ReferenceObservation::NoReferencesObserved)
        );
        assert_eq!(io.reads, vec![0x3084, 0x2650]);
        io.reads.clear();
        io.pbdma = 0x3000 | 42;
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &rows,
                3,
                channel,
                tsg
            ),
            Ok(ReferenceObservation::BusyPbdma(1))
        );
        assert_eq!(io.reads, vec![0x3084]);
        io.reads.clear();
        io.pbdma = 0;
        io.engine = 0x2000 | 7;
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &rows,
                3,
                channel,
                tsg
            ),
            Ok(ReferenceObservation::BusyEngine {
                descriptor: 0x793ceb02,
                fifo_tag: 2
            })
        );
        assert_eq!(io.reads, vec![0x3084, 0x2650]);
        let mut malformed = rows.clone();
        malformed[1].words[1] = 16;
        io.reads.clear();
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &malformed,
                3,
                channel,
                tsg
            ),
            Err(Error::MalformedChain)
        );
        assert!(io.reads.is_empty());
    }
    #[test]
    fn malformed_chain_routes_and_cached_record_shapes_fail_explicitly() {
        let mut t = topology();
        t.device_words[2] |= 0x40000000;
        assert_eq!(t.engines().next().unwrap(), Err(Error::MalformedChain));
        let mut t = topology();
        t.device_words[1] = 0x80000003 | (99 << 2);
        assert_eq!(t.engines().next().unwrap(), Err(Error::UnknownEngine));
        let mut t = topology();
        t.device_words = [0; 64];
        t.device_words[63] = 0x8000003e;
        assert_eq!(t.engines().next().unwrap(), Err(Error::IncompleteChain));
        let mut t = topology();
        t.runlist_masks = [0; 16];
        assert_eq!(t.engines().next().unwrap(), Err(Error::NoPbdma));
        let mut t = topology();
        t.pbdma_count = 3;
        t.runlist_masks[2] = 1 << 2;
        t.runlist_masks[1] |= 1 << 2;
        assert_eq!(t.engines().next().unwrap(), Err(Error::PbdmaCount));
        let mut record = [0; 100];
        record[80..84].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(EngineRecord::from_bytes(&record), Err(Error::PbdmaCount));
        assert_eq!(EngineRecord::from_bytes(&record[..99]), Err(Error::Length));
        let rows = records();
        assert_eq!(hardware_engine_count(&rows[..2]), Err(NvStatus(0x40)));
    }
}
