//! Host capabilities of a GPU's bus object: `kbusGetDeviceCaps` `_nv039407rm`, reached from
//! 0x801402 through `_nv022229rm` -> `_nv013913rm` (the per-GPU loop of a device; this
//! driver builds one-GPU devices only).
//!
//! The three-byte table starts cleared. Byte 2 bit 6 (`EXPLICIT_CACHE_FLUSH_REQD`) is set
//! when the chipset object (system+0x208) does not carry the I/O-coherent property (+0x6a,
//! set by its constructor, cleared by the chipset set-up of some ARM host bridges). Byte 2
//! bit 5 (`CPU_WRITE_WAR_BUG_420495`) is set when the first host bridge is an NVIDIA one
//! (vendor +0xaa) and either the GPU byte +0x93f is set or the bridge device id (+0xa8) is
//! in 0x800..=0x807. Executed with every input varied (`gpu-slice3b`).

pub const HOST_CAPS_BYTES: usize = 3;
const CAP_EXPLICIT_CACHE_FLUSH: u8 = 0x40;
const CAP_CPU_WRITE_WAR: u8 = 0x20;
const VENDOR_NVIDIA: u16 = 0x10de;

/// The chipset inputs: the chipset (ISA/LPC bridge) and first host bridge of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chipset {
    /// Chipset object +0x6a.
    pub io_coherent: bool,
    /// Chipset object +0xaa and +0xa8: PCI vendor and device id of the first host bridge.
    pub bridge_vendor: u16,
    pub bridge_device: u16,
    /// PCI IDs of the chipset (ISA/LPC bridge), its subsystem, and the host bridge subsystem.
    pub vendor: u16,
    pub device: u16,
    pub subsystem_vendor: u16,
    pub subsystem_device: u16,
    pub bridge_subsystem_vendor: u16,
    pub bridge_subsystem_device: u16,
}

impl Chipset {
    /// What the chipset constructor leaves before any host bridge is identified.
    pub const fn new() -> Self {
        Self {
            io_coherent: true,
            bridge_vendor: 0,
            bridge_device: 0,
            vendor: 0xffff,
            device: 0xffff,
            subsystem_vendor: 0xffff,
            subsystem_device: 0xffff,
            bridge_subsystem_vendor: 0xffff,
            bridge_subsystem_device: 0xffff,
        }
    }
}

impl Default for Chipset {
    fn default() -> Self {
        Self::new()
    }
}

/// `_nv039407rm` with no earlier table to reconcile. `gpu_93f` is the GPU byte +0x93f.
pub fn host_caps(chipset: &Chipset, gpu_93f: bool) -> [u8; HOST_CAPS_BYTES] {
    let mut caps = [0u8; HOST_CAPS_BYTES];
    if !chipset.io_coherent {
        caps[2] |= CAP_EXPLICIT_CACHE_FLUSH;
    }
    if chipset.bridge_vendor == VENDOR_NVIDIA
        && (gpu_93f || chipset.bridge_device.wrapping_sub(0x800) < 8)
    {
        caps[2] |= CAP_CPU_WRITE_WAR;
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_intel_host_bridge_sets_nothing() {
        let chipset = Chipset {
            io_coherent: true,
            bridge_vendor: 0x8086,
            bridge_device: 0x800,
            ..Chipset::new()
        };
        assert_eq!(host_caps(&chipset, true), [0, 0, 0]);
        assert_eq!(host_caps(&Chipset::new(), false), [0, 0, 0]);
    }
}
