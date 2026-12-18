//! Borrowed FECS/GPCCS image assignment from original033231's selected-netlist
//! branch. Netlist-slot identity is not a Falcon ID or an RM GPU instance.
//! These views grant neither firmware authentication nor hardware readiness.
use super::gr_netlist::{Netlist, Region};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    Falcon,
    RiscV,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Architecture,
    Slot,
    MissingRegion(u32),
    EmptyImage(u32),
    SizeOverflow(u32),
}
impl Architecture {
    /// Only known actual Falcon-owner650 states are admitted. Unknown states
    /// must not silently select another ISA's instruction stream.
    pub fn from_field_650(value: u32) -> Result<Self, Error> {
        match value {
            1 => Ok(Self::Falcon),
            2 | 3 => Ok(Self::RiscV),
            _ => Err(Error::Architecture),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    pub region: Region<'a>,
    /// Original stores exact logical bytes and separately rounds to4 bytes.
    /// This does not authorize reading padding beyond the borrowed region.
    pub rounded_bytes: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine<'a> {
    pub instructions: Segment<'a>,
    pub data: Segment<'a>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Images<'a> {
    pub fecs: Engine<'a>,
    pub gpccs: Engine<'a>,
    /// Actual manager660[] slot, propagated to FECS1c8 and GPCCS1f8.
    pub netlist_slot: u32,
}
fn segment<'a>(netlist: &Netlist<'a>, id: u32) -> Result<Segment<'a>, Error> {
    let region = netlist.get(id).ok_or(Error::MissingRegion(id))?;
    if region.bytes.is_empty() {
        return Err(Error::EmptyImage(id));
    }
    let rounded = rounded_bytes(region.bytes, id)?;
    Ok(Segment {
        region,
        rounded_bytes: rounded,
    })
}
/// The original stores exact logical bytes and separately rounds to 4 bytes.
fn rounded_bytes(bytes: &[u8], id: u32) -> Result<u32, Error> {
    u32::try_from(bytes.len())
        .ok()
        .and_then(|n| n.checked_add(3))
        .map(|n| n & !3)
        .ok_or(Error::SizeOverflow(id))
}
impl<'a> Images<'a> {
    /// Caller supplies the catalog already selected by the actual version,
    /// registry and firmware policy. This never chooses a policy fallback.
    pub fn from_selected(
        netlist: &Netlist<'a>,
        netlist_slot: u32,
        architecture: Architecture,
    ) -> Result<Self, Error> {
        if netlist_slot >= 6 {
            return Err(Error::Slot);
        }
        let (fecs_code, fecs_data, gpccs_code, gpccs_data) = match architecture {
            Architecture::Falcon => (1, 0, 3, 2),
            Architecture::RiscV => (0x3e, 0x3d, 0x40, 0x3f),
        };
        Ok(Self {
            fecs: Engine {
                instructions: segment(netlist, fecs_code)?,
                data: segment(netlist, fecs_data)?,
            },
            gpccs: Engine {
                instructions: segment(netlist, gpccs_code)?,
                data: segment(netlist, gpccs_data)?,
            },
            netlist_slot,
        })
    }
}
/// Synthetic `Segment`/`Engine` construction for fake-IO loader tests.
#[doc(hidden)]
pub mod test_hooks {
    use super::super::gr_netlist::Region;
    use super::{rounded_bytes, Segment};
    /// A segment over borrowed bytes with the same rounding as `segment`.
    pub fn segment(bytes: &[u8], id: u32) -> Segment<'_> {
        Segment {
            region: Region {
                id,
                offset: 0,
                bytes,
            },
            rounded_bytes: rounded_bytes(bytes, id).expect("synthetic segment"),
        }
    }
}
