//! Fail-closed GP100 VFIO DEVINIT lifecycle over one driver-owned BAR0 lease.
//! The opt-in GP100 PCI driver uses this lifecycle for its private DEVINIT
//! probe. Public runtime admission remains separate.

use super::{gp100_cold_devinit, gp100_vbios_devinit};

pub const PROM_BYTES: usize = 0x40000;
pub const AUTHENTICATED_BYTES: usize = gp100_vbios_devinit::GP100_AUTHENTICATED_BYTES;
pub const OPT_IN_TOKEN: &str = "gp100-vfio-devinit-once-auth48023752";
pub const EXPECTED_PCIR_CHAIN_SHA256: [u8; 32] = [
    0x6d, 0xd2, 0xb4, 0xb1, 0x5e, 0x0c, 0x4c, 0xd9, 0x62, 0xa2, 0x3e, 0xc3, 0xed, 0xb8, 0xd8, 0xbc,
    0x56, 0x3c, 0x83, 0x9e, 0x57, 0x9c, 0x35, 0xbf, 0x00, 0x07, 0x47, 0x57, 0x83, 0x6d, 0x69, 0x0d,
];
pub const EXPECTED_AUTHENTICATED_SHA256: [u8; 32] = [
    0x48, 0x02, 0x37, 0x52, 0xe1, 0xc9, 0x62, 0xf9, 0xc2, 0x37, 0x59, 0x8e, 0x80, 0xe8, 0x89, 0x2a,
    0xa4, 0x1f, 0x8a, 0x1c, 0xfe, 0xd4, 0xce, 0xf3, 0x91, 0x22, 0x03, 0xe7, 0x32, 0xf8, 0x8f, 0xc6,
];
const BOOT0: u32 = 0x1300_00a1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Identity {
    pub vendor: u16,
    pub device: u16,
    pub subsystem_vendor: u16,
    pub subsystem_device: u16,
}
const P100_NEXT: Identity = Identity {
    vendor: 0x10de,
    device: 0x15f8,
    subsystem_vendor: 0x10de,
    subsystem_device: 0x118f,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct PhysicalState {
    pub boot0: u32,
    pub post_status: u32,
    pub cstatus: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Fresh,
    Inspected,
    Refused,
    Consumed,
    Quarantined,
    CompleteHeld,
}
#[derive(Clone, Copy, Debug)]
pub struct Inspection {
    pub provenance: PromProvenance,
    pub cold: PhysicalState,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct PromProvenance {
    pub pcir_chain_bytes: u32,
    pub authenticated_bytes: u32,
    pub pcir_chain_sha256: [u8; 32],
    pub authenticated_sha256: [u8; 32],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub physical: PhysicalState,
    pub sequence_complete: bool,
    pub post_confirmed: bool,
    pub expected_cstatus: u32,
    pub cstatus_matches_stock_checkpoint: bool,
    pub memory_ready: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    WrongState,
    OptInRequired,
    OwnerLost,
    DmaPresent,
    WrongIdentity(Identity),
    Prom(E),
    PromDigest([u8; 32]),
    PromParse(gp100_vbios_devinit::Error),
    StateRead(E),
    StateUnstable,
    Sentinel { register: u32, value: u32 },
    WrongBoot0(u32),
    NotCold { post_status: u32, cstatus: u32 },
    Firmware(gp100_cold_devinit::RunError<E>),
    PhysicalPostMissing(PhysicalState),
}
impl<E> Error<E> {
    pub const fn code(&self) -> u32 {
        match self {
            Self::WrongState => 1001,
            Self::OptInRequired => 1002,
            Self::OwnerLost => 1003,
            Self::DmaPresent => 1004,
            Self::WrongIdentity(_) => 1005,
            Self::Prom(_) => 1006,
            Self::PromDigest(_) => 1007,
            Self::PromParse(_) => 1008,
            Self::StateRead(_) => 1009,
            Self::StateUnstable => 1010,
            Self::Sentinel { .. } => 1011,
            Self::WrongBoot0(_) => 1012,
            Self::NotCold { .. } => 1013,
            Self::Firmware(_) => 1100,
            Self::PhysicalPostMissing(_) => 1201,
        }
    }
}

/// Identity, PROM, status and semantic Falcon operations must all use this
/// exact owner.  Deliberately no DMA or owner-replacement method exists.
pub trait OwnedBar0Transport: gp100_cold_devinit::Transport {
    fn identity(&mut self) -> Result<Identity, Self::Error>;
    fn owner_live(&mut self) -> bool;
    fn dma_active(&mut self) -> bool;
    fn read_prom(&mut self, dst: &mut [u8; PROM_BYTES]) -> Result<(), Self::Error>;
    /// Future Linux adapter calls kernel sha256() over this exact saved buffer.
    /// The lifecycle deliberately carries no second production SHA-256.
    fn prom_provenance(
        &mut self,
        saved_prom: &[u8; PROM_BYTES],
    ) -> Result<PromProvenance, Self::Error>;
    fn physical_state(&mut self) -> Result<PhysicalState, Self::Error>;
    /// Pins the same BAR0 owner and one-shot epoch without writing hardware.
    fn consume(&mut self) -> Result<(), Self::Error>;
}

pub struct Attempt<T> {
    transport: T,
    state: State,
}
impl<T> Attempt<T> {
    pub const fn new(transport: T) -> Self {
        Self {
            transport,
            state: State::Fresh,
        }
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub fn transport(&self) -> &T {
        &self.transport
    }
    /// There is intentionally no release for a consumed/dirty attempt.
    pub fn into_clean_transport(self) -> Result<T, Self> {
        if matches!(self.state, State::Fresh | State::Inspected | State::Refused) {
            Ok(self.transport)
        } else {
            Err(self)
        }
    }
}

fn validate_state<E>(s: PhysicalState, cold: bool) -> Result<(), Error<E>> {
    for (r, v) in [
        (0, s.boot0),
        (0x2240c, s.post_status),
        (0x100ce0, s.cstatus),
    ] {
        if v == u32::MAX || v >> 16 == 0xbadf {
            return Err(Error::Sentinel {
                register: r,
                value: v,
            });
        }
    }
    if s.boot0 != BOOT0 {
        return Err(Error::WrongBoot0(s.boot0));
    }
    if cold && (s.post_status & 2 != 0 || s.cstatus != 0) {
        return Err(Error::NotCold {
            post_status: s.post_status,
            cstatus: s.cstatus,
        });
    }
    Ok(())
}

impl<T: OwnedBar0Transport> Attempt<T> {
    fn digest_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
        let mut i = 0;
        while i < 32 {
            if a[i] != b[i] {
                return false;
            }
            i += 1;
        }
        true
    }

    fn provenance_valid(value: &PromProvenance) -> bool {
        value.pcir_chain_bytes as usize == gp100_vbios_devinit::GP100_PCIR_CHAIN_BYTES
            && value.authenticated_bytes as usize == AUTHENTICATED_BYTES
            && Self::digest_equal(&value.pcir_chain_sha256, &EXPECTED_PCIR_CHAIN_SHA256)
            && Self::digest_equal(&value.authenticated_sha256, &EXPECTED_AUTHENTICATED_SHA256)
    }

    fn provenance_equal(a: &PromProvenance, b: &PromProvenance) -> bool {
        a.pcir_chain_bytes == b.pcir_chain_bytes
            && a.authenticated_bytes == b.authenticated_bytes
            && Self::digest_equal(&a.pcir_chain_sha256, &b.pcir_chain_sha256)
            && Self::digest_equal(&a.authenticated_sha256, &b.authenticated_sha256)
    }

    fn preflight(&mut self, scratch: &mut [u8; PROM_BYTES]) -> Result<Inspection, Error<T::Error>> {
        if !self.transport.owner_live() {
            return Err(Error::OwnerLost);
        }
        if self.transport.dma_active() {
            return Err(Error::DmaPresent);
        }
        let id = self.transport.identity().map_err(Error::StateRead)?;
        if id != P100_NEXT {
            return Err(Error::WrongIdentity(id));
        }
        self.transport.read_prom(scratch).map_err(Error::Prom)?;
        let provenance = self
            .transport
            .prom_provenance(scratch)
            .map_err(Error::Prom)?;
        if !Self::provenance_valid(&provenance) {
            return Err(Error::PromDigest(provenance.authenticated_sha256));
        }
        let authenticated = &scratch[..AUTHENTICATED_BYTES];
        let mut plan = gp100_vbios_devinit::empty_plan(authenticated);
        gp100_vbios_devinit::parse_authenticated_into(authenticated, &mut plan)
            .map_err(Error::PromParse)?;
        self.transport.read_prom(scratch).map_err(Error::Prom)?;
        let second = self
            .transport
            .prom_provenance(scratch)
            .map_err(Error::Prom)?;
        if !Self::provenance_equal(&second, &provenance) || !Self::provenance_valid(&second) {
            return Err(Error::PromDigest(second.authenticated_sha256));
        }
        let a = self.transport.physical_state().map_err(Error::StateRead)?;
        let b = self.transport.physical_state().map_err(Error::StateRead)?;
        if a != b {
            return Err(Error::StateUnstable);
        }
        validate_state(a, true)?;
        if !self.transport.owner_live() {
            return Err(Error::OwnerLost);
        }
        if self.transport.dma_active() {
            return Err(Error::DmaPresent);
        }
        Ok(Inspection {
            provenance,
            cold: a,
        })
    }
    #[inline(never)]
    pub fn inspect(
        &mut self,
        scratch: &mut [u8; PROM_BYTES],
    ) -> Result<Inspection, Error<T::Error>> {
        if self.state != State::Fresh {
            return Err(Error::WrongState);
        }
        match self.preflight(scratch) {
            Ok(v) => {
                self.state = State::Inspected;
                Ok(v)
            }
            Err(e) => {
                self.state = State::Refused;
                Err(e)
            }
        }
    }
    #[inline(never)]
    pub fn run_once(
        &mut self,
        token: &str,
        scratch: &mut [u8; PROM_BYTES],
    ) -> Result<Completion, Error<T::Error>> {
        if !matches!(self.state, State::Fresh | State::Inspected) {
            return Err(Error::WrongState);
        }
        if token != OPT_IN_TOKEN {
            self.state = State::Refused;
            return Err(Error::OptInRequired);
        }
        if let Err(e) = self.preflight(scratch) {
            self.state = State::Refused;
            return Err(e);
        }
        self.state = State::Consumed;
        if let Err(e) = self.transport.consume() {
            self.state = State::Quarantined;
            return Err(Error::StateRead(e));
        }
        if let Err(e) = gp100_cold_devinit::run(
            &scratch[..AUTHENTICATED_BYTES],
            gp100_cold_devinit::PostState::Required,
            &mut self.transport,
        ) {
            self.state = State::Quarantined;
            return Err(Error::Firmware(e));
        }
        if !self.transport.owner_live() {
            self.state = State::Quarantined;
            return Err(Error::OwnerLost);
        }
        if self.transport.dma_active() {
            self.state = State::Quarantined;
            return Err(Error::DmaPresent);
        }
        let a = match self.transport.physical_state() {
            Ok(v) => v,
            Err(e) => {
                self.state = State::Quarantined;
                return Err(Error::StateRead(e));
            }
        };
        let b = match self.transport.physical_state() {
            Ok(v) => v,
            Err(e) => {
                self.state = State::Quarantined;
                return Err(Error::StateRead(e));
            }
        };
        if a != b {
            self.state = State::Quarantined;
            return Err(Error::StateUnstable);
        }
        if let Err(error) = validate_state::<T::Error>(a, false) {
            self.state = State::Quarantined;
            return Err(error);
        }
        if a.post_status & 2 == 0 {
            self.state = State::Quarantined;
            return Err(Error::PhysicalPostMissing(a));
        }
        self.state = State::CompleteHeld;
        let cstatus_matches = a.cstatus == 0x209;
        Ok(Completion {
            physical: a,
            sequence_complete: true,
            post_confirmed: true,
            expected_cstatus: 0x209,
            cstatus_matches_stock_checkpoint: cstatus_matches,
            // CSTATUS remains a checkpoint only. Memory admission belongs to
            // the separate two-snapshot FBPA handoff.
            memory_ready: false,
        })
    }
}

#[cfg(test)]
#[path = "gp100_vfio_devinit_tests.rs"]
mod tests;
