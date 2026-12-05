//! Read-only GP100 PMU signature-selector proof.
//! This takes no firmware input and grants no Falcon, WPR or runtime readiness.

use super::{firmware_signature, registers::RegisterIo};
use nv_rs_abi::NvStatus;

pub const PMC_ENABLE: u32 = 0x0000_0200;
pub const PMU_CPUCTL: u32 = 0x0010_a100;
pub const PMU_DMACTL: u32 = 0x0010_a10c;
pub const PMU_DEBUG: u32 = 0x0010_ac08;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Sample {
    pub pmc_enable: u32,
    pub cpuctl: u32,
    pub dmactl: u32,
    pub selector: u32,
    pub debug_signature: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Transport,
    Sentinel,
    Changed,
}

/// Select the packed GP100 HS signature from the authoritative PMU debug fuse.
/// The caller deliberately gets no fallback tag: a failed register read is a
/// hard error before any firmware upload or Falcon start.
pub fn signed_acr_tag<B: RegisterIo>(io: &mut B) -> Result<u32, NvStatus> {
    let mut tap = SelectorTap { io, raw: None };
    let debug = firmware_signature::read_debug_fuse(&mut tap)?;
    let raw = tap.raw.ok_or(NvStatus(5))?;
    if !sane(raw) {
        return Err(NvStatus(5));
    }
    Ok(if debug { 0x39 } else { 0x3d })
}

struct SelectorTap<'a, B> {
    io: &'a mut B,
    raw: Option<u32>,
}

impl<B: RegisterIo> RegisterIo for SelectorTap<'_, B> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset != PMU_DEBUG || self.raw.is_some() {
            return Err(NvStatus(0xffff));
        }
        let value = self.io.read32(offset)?;
        self.raw = Some(value);
        Ok(value)
    }

    fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        // Snapshot mode cannot forward writes, even if a future selector
        // helper accidentally attempts one.
        Err(NvStatus(0xffff))
    }
}

fn sane(value: u32) -> bool {
    value != u32::MAX && value >> 20 != 0xbad
}

fn sample<B: RegisterIo>(io: &mut B) -> Result<Sample, Error> {
    let pmc_enable = io.read32(PMC_ENABLE).map_err(|_| Error::Transport)?;
    let cpuctl = io.read32(PMU_CPUCTL).map_err(|_| Error::Transport)?;
    let dmactl = io.read32(PMU_DMACTL).map_err(|_| Error::Transport)?;
    let mut tap = SelectorTap { io, raw: None };
    let debug_signature =
        firmware_signature::read_debug_fuse(&mut tap).map_err(|_| Error::Transport)? as u32;
    let selector = tap.raw.ok_or(Error::Transport)?;
    if ![pmc_enable, cpuctl, dmactl, selector].into_iter().all(sane) {
        return Err(Error::Sentinel);
    }
    Ok(Sample {
        pmc_enable,
        cpuctl,
        dmactl,
        selector,
        debug_signature,
    })
}

/// Two complete, consecutive samples must match. No write operation is
/// available through the selector helper's transport wrapper.
pub fn capture_pair<B: RegisterIo>(io: &mut B) -> Result<Sample, Error> {
    let first = sample(io)?;
    let second = sample(io)?;
    if first != second {
        return Err(Error::Changed);
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        values: [u32; 4],
        reads: usize,
        writes: usize,
    }

    impl RegisterIo for Fake {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let expected = [PMC_ENABLE, PMU_CPUCTL, PMU_DMACTL, PMU_DEBUG];
            assert_eq!(offset, expected[self.reads % expected.len()]);
            let value = self.values[self.reads % self.values.len()];
            self.reads += 1;
            Ok(value)
        }
        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            Ok(())
        }
    }

    fn fake(selector: u32) -> Fake {
        Fake {
            values: [0x5c6c_f1e1, 0x20, 0x80, selector],
            reads: 0,
            writes: 0,
        }
    }

    #[test]
    fn production_selector_is_stable_and_read_only() {
        let mut io = fake(0);
        let proof = capture_pair(&mut io).unwrap();
        assert_eq!(proof.debug_signature, 0);
        assert_eq!(io.reads, 8);
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn debug_selector_uses_bit_twenty() {
        let mut io = fake(1 << 20);
        assert_eq!(capture_pair(&mut io).unwrap().debug_signature, 1);
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn signed_acr_tag_uses_verified_gp100_register_without_fallback() {
        struct Selector {
            value: u32,
            reads: usize,
            writes: usize,
        }
        impl RegisterIo for Selector {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                assert_eq!(offset, PMU_DEBUG);
                self.reads += 1;
                Ok(self.value)
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                Ok(())
            }
        }
        let mut production = Selector {
            value: 0x2,
            reads: 0,
            writes: 0,
        };
        assert_eq!(signed_acr_tag(&mut production), Ok(0x3d));
        assert_eq!(production.reads, 1);
        assert_eq!(production.writes, 0);

        let mut debug = Selector {
            value: 1 << 20,
            reads: 0,
            writes: 0,
        };
        assert_eq!(signed_acr_tag(&mut debug), Ok(0x39));
        assert_eq!(debug.reads, 1);
        assert_eq!(debug.writes, 0);
    }

    #[test]
    fn signed_acr_tag_propagates_selector_read_failure() {
        struct Failed;
        impl RegisterIo for Failed {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                assert_eq!(offset, PMU_DEBUG);
                Err(NvStatus(5))
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                panic!("selector proof must not write")
            }
        }
        assert_eq!(signed_acr_tag(&mut Failed), Err(NvStatus(5)));
    }

    #[test]
    fn signed_acr_tag_rejects_bad_selector_without_fallback() {
        struct Bad {
            writes: usize,
        }
        impl RegisterIo for Bad {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                assert_eq!(offset, PMU_DEBUG);
                Ok(0xbadf_3000)
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                Ok(())
            }
        }
        let mut io = Bad { writes: 0 };
        assert_eq!(signed_acr_tag(&mut io), Err(NvStatus(5)));
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn sentinel_fails_closed_without_writes() {
        for value in [u32::MAX, 0xbadf_3000] {
            let mut io = fake(value);
            assert_eq!(capture_pair(&mut io), Err(Error::Sentinel));
            assert_eq!(io.writes, 0);
        }
    }

    #[test]
    fn changed_second_sample_fails_closed() {
        struct Changing(Fake);
        impl RegisterIo for Changing {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.0.reads == 7 {
                    self.0.values[3] = 1 << 20;
                }
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.write32(offset, value)
            }
        }
        let mut io = Changing(fake(0));
        assert_eq!(capture_pair(&mut io), Err(Error::Changed));
        assert_eq!(io.0.writes, 0);
    }
}
