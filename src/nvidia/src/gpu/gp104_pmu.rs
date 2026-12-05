//! Private GP104 Pascal PMU FBQ after signed SEC2 and a separately bound PMU.
//! Stock 580.178.04 selector 0x1f: _nv052160rm gives the cursor banks;
//! _nv016743rm requires ready and registered WPR, and submits FECS/GPCCS
//! to _nv052461rm with queue 1 (stack argument 7), scratch 0 and 24 bytes.

use super::{
    lsf_image::Signature,
    pmu_fbq::{self as fbq, Io, Queue, Transport},
    wpr_blob::{LSB_HEADER_BYTES, WPR_HEADER_BYTES},
};
use nv_rs_abi::NvStatus;

pub const SURFACE_BYTES: u32 = 0x20_7a00;
pub const PMU_CPUCTL: u32 = 0x10_a100;
pub const PMU_HWCFG: u32 = 0x10_a108;
pub const STOCK_PMU_CPUCTL: u32 = 0x40;
pub const STOCK_PMU_HWCFG: u32 = 0x400e_0100;

const CLIENTS: [(u32, usize, bool); 3] = [
    (fbq::FALCON_GPCCS, 0x39300, true),
    (fbq::FALCON_FECS, 0x3df00, true),
    (fbq::FALCON_PMU, 0x44800, false),
];

/// Layout of the immutable, SHA-checked archive passed to signed SEC2.
/// This parser only checks structure. The owner must establish authentication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Firmware(());

impl Firmware {
    pub fn from_archive(bytes: &[u8]) -> Option<Self> {
        fn word(bytes: &[u8], at: usize) -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        }
        // The preceding NVDEC entry and following SEC2 entry remain managed
        // by signed SEC2. The PMU needs these three captured version-2 payloads.
        for (index, (id, lsb, lazy)) in CLIENTS.into_iter().enumerate() {
            let entry = (index + 1) * WPR_HEADER_BYTES;
            if word(bytes, entry)? != id
                || word(bytes, entry + 4)? as usize != lsb
                || word(bytes, entry + 8)? != 7
                || word(bytes, entry + 12)? != u32::from(lazy)
                || word(bytes, entry + 16)? != 2
            {
                return None;
            }
            let header = bytes.get(lsb..lsb + LSB_HEADER_BYTES)?;
            let signature = Signature::parse(&header[..192]).ok()?;
            if signature.falcon_id() != id
                || signature.supports_versioning() != 1
                || signature.version() != 2
                || word(header, 64)? != 1
                || word(header, 68)? != 1
            {
                return None;
            }
            let image = word(header, 192)? as usize;
            let code = word(header, 196)? as usize;
            let data = word(header, 200)? as usize;
            let boot = word(header, 204)? as usize;
            let desc = word(header, 212)? as usize;
            let desc_len = word(header, 216)? as usize;
            let image_end = image.checked_add(code)?.checked_add(data)?;
            if image < lsb + LSB_HEADER_BYTES
                || code == 0
                || data == 0
                || boot == 0
                || boot > code
                || image_end > desc
                || desc_len == 0
                || desc.checked_add(desc_len)? > bytes.len()
            {
                return None;
            }
        }
        Some(Self(()))
    }
}

/// A provider is scoped to one exclusive private owner. Before each operation
/// and at return it must prove the same generation, authenticated WPR and
/// exclusively mapped PMU FBQ surface, including actual PMU instance binding.
/// The accepted WPR must have its archive at offset zero in region 1.
/// The surface must stay pinned across every ambiguous write and failure.
pub trait OwnedFbq: Io {
    fn verify_binding(&mut self, firmware: Firmware, surface_bytes: u32) -> Result<(), NvStatus>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Ownership,
    PmuControl,
    Init,
    RegisterWpr,
    Fecs,
    Gpccs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    pub stage: Stage,
    pub status: NvStatus,
    pub may_have_written: bool,
}

pub struct Bootstrap {
    attempted: bool,
    transport: Transport,
}

impl Default for Bootstrap {
    fn default() -> Self {
        Self::new()
    }
}

impl Bootstrap {
    pub fn new() -> Self {
        Self {
            attempted: false,
            transport: Transport::for_gp104(),
        }
    }

    /// The caller still owes independent FECS/GPCCS liveness after these
    /// command receipts. This object cannot be restarted after possible I/O.
    pub fn run(&mut self, io: &mut impl OwnedFbq, input: Firmware) -> Result<(), Failure> {
        let mut stage = Stage::Ownership;
        let result = (|| {
            if self.attempted {
                return Err(fbq::INVALID_STATE);
            }
            io.verify_binding(input, SURFACE_BYTES)?;
            stage = Stage::PmuControl;
            if io.read32(PMU_CPUCTL)? != STOCK_PMU_CPUCTL
                || io.read32(PMU_HWCFG)? != STOCK_PMU_HWCFG
            {
                return Err(fbq::NOT_READY);
            }
            stage = Stage::Init;
            // An error may follow the INIT tail write. Even when the failure
            // was earlier, the private owner keeps the operation one-shot.
            self.attempted = true;
            check(self.transport.receive_init(io)?)?;
            // _nv016932rm resolves region 1 and the archive offset inside
            // that region. This private layout puts the archive at base.
            // _nv016743rm sets its registration bit only after an OK reply.
            stage = Stage::RegisterWpr;
            io.verify_binding(input, SURFACE_BYTES)?;
            check(
                self.transport
                    .execute_on(io, Queue::Low, &mut fbq::region_request(1, 0))?,
            )?;
            for (next, falcon) in [
                (Stage::Fecs, fbq::FALCON_FECS),
                (Stage::Gpccs, fbq::FALCON_GPCCS),
            ] {
                stage = next;
                io.verify_binding(input, SURFACE_BYTES)?;
                check(self.transport.execute_on(
                    io,
                    Queue::Low,
                    &mut fbq::bootstrap_request(falcon, true),
                )?)?;
            }
            stage = Stage::Ownership;
            io.verify_binding(input, SURFACE_BYTES)
        })();
        result.map_err(|status| Failure {
            stage,
            status,
            may_have_written: self.attempted,
        })
    }
}

fn check(status: NvStatus) -> Result<(), NvStatus> {
    if status == NvStatus::OK {
        Ok(())
    } else {
        Err(status)
    }
}
