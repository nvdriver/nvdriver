//! Read-only GP100 checkpoint between qualified cold DEVINIT and any ACR work.

use crate::{gpu::gp100_runtime_handoff::GP100_BOOT0, mmu::vram};

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub boot0: u32,
    pub post: u32,
    pub cstatus: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Changed,
    Boot,
    Post,
    Cstatus,
    Capacity,
}

fn sentinel(word: u32) -> bool {
    word == u32::MAX || word >> 20 == 0xbad
}

pub fn validate(first: Sample, second: Sample, qualified_bytes: u64) -> Result<Sample, Error> {
    if first != second {
        return Err(Error::Changed);
    }
    if first.boot0 != GP100_BOOT0 {
        return Err(Error::Boot);
    }
    if sentinel(first.post) || first.post & 2 == 0 {
        return Err(Error::Post);
    }
    if sentinel(first.cstatus) {
        return Err(Error::Cstatus);
    }
    let bytes = vram::read_vram_bytes_for_family(crate::gpu::chip_arch::ArchFamily::Pascal, |_| {
        Some(first.cstatus)
    })
    .ok_or(Error::Cstatus)?;
    if qualified_bytes == 0 || bytes != qualified_bytes {
        return Err(Error::Capacity);
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stock() -> Sample {
        Sample {
            boot0: GP100_BOOT0,
            post: 2,
            cstatus: 0x209,
        }
    }

    #[test]
    fn accepts_only_stable_state_matching_qualified_capacity() {
        assert_eq!(validate(stock(), stock(), 16 << 30), Ok(stock()));
        let mut changed = stock();
        changed.cstatus = 0;
        assert_eq!(validate(stock(), changed, 16 << 30), Err(Error::Changed));
        for bad in [
            Sample {
                post: u32::MAX,
                ..stock()
            },
            Sample {
                post: 0xbadf_3002,
                ..stock()
            },
            Sample {
                cstatus: 0xbadf_3000,
                ..stock()
            },
        ] {
            assert!(validate(bad, bad, 16 << 30).is_err());
        }
        assert_eq!(validate(stock(), stock(), 8 << 30), Err(Error::Capacity));
    }
}
