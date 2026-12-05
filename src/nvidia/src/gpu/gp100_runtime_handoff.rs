//! One-shot GP100 cold-DEVINIT to runtime ownership handoff.
//! Capacity is admitted only when two identical FBPA snapshots agree with the
//! Pascal CSTATUS decoder. This does not prove ACR, FECS, PFIFO or CUDA.

use crate::mmu::vram;

pub const GP100_BOOT0: u32 = 0x1300_00a1;
pub const GP100_FBPS: u32 = 8;
pub const GP100_FBPAS_PER_FBP: u32 = 2;
pub const GP100_FBPAS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub owner_cookie: u64,
    pub pci_cookie: u64,
    pub boot0: u32,
    pub post_status: u32,
    pub cstatus: u32,
    pub fbp_count: u32,
    pub fbpa_per_fbp: u32,
    pub fbp_disable_mask: u32,
    pub fbpa_disable_mask: u32,
    pub ltc_masks: [u32; GP100_FBPS as usize],
    pub fbpa_amount_mb: [u32; GP100_FBPAS],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityEvidence {
    pub owner_cookie: u64,
    pub pci_cookie: u64,
    pub bytes: u64,
    pub post_status: u32,
    pub cstatus: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Consumed,
    Owner,
    SnapshotMismatch,
    Boot,
    Post,
    Geometry,
    Disabled,
    FbpaAmount,
    Cstatus,
    CapacityMismatch,
}

pub fn capture(
    owner_cookie: u64,
    pci_cookie: u64,
    mut read32: impl FnMut(u32) -> Option<u32>,
) -> Result<Snapshot, Error> {
    let boot0 = read32(0).ok_or(Error::SnapshotMismatch)?;
    let post_status = read32(0x0002_240c).ok_or(Error::SnapshotMismatch)?;
    let cstatus = read32(0x0010_0ce0).ok_or(Error::SnapshotMismatch)?;
    let mut records = [(core::hint::black_box(0u32), core::hint::black_box(0u32));
        vram::GP100_FBPA_SNAPSHOT_MAX_RECORDS];
    let mut raw = vram::Gp100FbpaSnapshot::new(&mut records);
    vram::capture_gp100_fbpa_snapshot(&mut raw, &mut read32);
    if !raw.complete() || raw.records().len() != 29 {
        return Err(Error::Geometry);
    }
    let records = raw.records();
    if records[0].1 & 0x1f != GP100_FBPS
        || records[2].1 & 0x1f != 2
        || records[3].1 & 0x1f != GP100_FBPAS_PER_FBP
    {
        return Err(Error::Geometry);
    }
    let mut ltc_masks = [0u32; GP100_FBPS as usize];
    for (index, mask) in ltc_masks.iter_mut().enumerate() {
        let expected = 0x0002_1d70 + index as u32 * 4;
        let (register, value) = records[5 + index];
        if register != expected {
            return Err(Error::Geometry);
        }
        *mask = value;
    }
    let mut amounts = [0u32; GP100_FBPAS];
    for (index, amount) in amounts.iter_mut().enumerate() {
        let expected = 0x0090_020c + index as u32 * 0x4000;
        let (register, value) = records[13 + index];
        if register != expected {
            return Err(Error::Geometry);
        }
        *amount = value & 0x000f_ffff;
    }
    Ok(Snapshot {
        owner_cookie,
        pci_cookie,
        boot0,
        post_status,
        cstatus,
        fbp_count: records[0].1 & 0x1f,
        fbpa_per_fbp: records[3].1 & 0x1f,
        fbp_disable_mask: records[1].1,
        fbpa_disable_mask: records[4].1,
        ltc_masks,
        fbpa_amount_mb: amounts,
    })
}

fn same_snapshot(first: &Snapshot, second: &Snapshot) -> bool {
    first.owner_cookie == second.owner_cookie
        && first.pci_cookie == second.pci_cookie
        && first.boot0 == second.boot0
        && first.post_status == second.post_status
        && first.cstatus == second.cstatus
        && first.fbp_count == second.fbp_count
        && first.fbpa_per_fbp == second.fbpa_per_fbp
        && first.fbp_disable_mask == second.fbp_disable_mask
        && first.fbpa_disable_mask == second.fbpa_disable_mask
        && first
            .ltc_masks
            .iter()
            .zip(second.ltc_masks.iter())
            .all(|(left, right)| left == right)
        && first
            .fbpa_amount_mb
            .iter()
            .zip(second.fbpa_amount_mb.iter())
            .all(|(left, right)| left == right)
}

fn sentinel(value: u32) -> bool {
    value == 0 || value == u32::MAX || value >> 20 == 0xbad
}

pub fn validate_pair(first: &Snapshot, second: &Snapshot) -> Result<CapacityEvidence, Error> {
    if !same_snapshot(first, second) {
        return Err(Error::SnapshotMismatch);
    }
    if first.owner_cookie == 0 || first.pci_cookie == 0 {
        return Err(Error::Owner);
    }
    if first.boot0 != GP100_BOOT0 {
        return Err(Error::Boot);
    }
    if sentinel(first.post_status) || first.post_status & 2 == 0 {
        return Err(Error::Post);
    }
    if sentinel(first.cstatus) {
        return Err(Error::Cstatus);
    }
    if first.fbp_count != GP100_FBPS || first.fbpa_per_fbp != GP100_FBPAS_PER_FBP {
        return Err(Error::Geometry);
    }
    if first.fbp_disable_mask != 0 || first.fbpa_disable_mask != 0 {
        return Err(Error::Disabled);
    }
    let mut total_mb = 0u64;
    for amount in first.fbpa_amount_mb {
        if sentinel(amount) || amount > 0x000f_ffff {
            return Err(Error::FbpaAmount);
        }
        total_mb = total_mb
            .checked_add(u64::from(amount))
            .ok_or(Error::FbpaAmount)?;
    }
    let fbpa_bytes = total_mb.checked_shl(20).ok_or(Error::FbpaAmount)?;
    let cstatus_bytes =
        vram::read_vram_bytes_for_family(crate::gpu::chip_arch::ArchFamily::Pascal, |_| {
            Some(first.cstatus)
        })
        .ok_or(Error::Cstatus)?;
    if fbpa_bytes != cstatus_bytes || fbpa_bytes < 256 * 1024 * 1024 {
        return Err(Error::CapacityMismatch);
    }
    Ok(CapacityEvidence {
        owner_cookie: first.owner_cookie,
        pci_cookie: first.pci_cookie,
        bytes: fbpa_bytes,
        post_status: first.post_status,
        cstatus: first.cstatus,
    })
}

pub struct Handoff {
    consumed: bool,
}

impl Default for Handoff {
    fn default() -> Self {
        Self::new()
    }
}

impl Handoff {
    pub const fn new() -> Self {
        Self { consumed: false }
    }
    pub fn transfer(
        &mut self,
        first: &Snapshot,
        second: &Snapshot,
    ) -> Result<CapacityEvidence, Error> {
        if self.consumed {
            return Err(Error::Consumed);
        }
        self.consumed = true;
        validate_pair(first, second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            owner_cookie: 0x1000,
            pci_cookie: 0x2000,
            boot0: GP100_BOOT0,
            post_status: 2,
            cstatus: 0x209,
            fbp_count: 8,
            fbpa_per_fbp: 2,
            fbp_disable_mask: 0,
            fbpa_disable_mask: 0,
            ltc_masks: [1; GP100_FBPS as usize],
            fbpa_amount_mb: [0x400; 16],
        }
    }

    #[test]
    fn admits_two_matching_stock_snapshots_once() {
        let s = snapshot();
        let mut h = Handoff::new();
        assert_eq!(h.transfer(&s, &s).unwrap().bytes, 16 << 30);
        assert_eq!(h.transfer(&s, &s), Err(Error::Consumed));
    }

    #[test]
    fn refuses_post_owner_snapshot_and_capacity_failures() {
        let good = snapshot();
        for bad in [
            Snapshot {
                post_status: 0,
                ..good
            },
            Snapshot {
                post_status: 0xffff_ffff,
                ..good
            },
            Snapshot {
                post_status: 0xbadf_3002,
                ..good
            },
            Snapshot {
                owner_cookie: 0,
                ..good
            },
            Snapshot {
                fbpa_amount_mb: [0; 16],
                ..good
            },
            Snapshot { cstatus: 0, ..good },
            Snapshot {
                cstatus: 0x109,
                ..good
            },
            Snapshot {
                fbp_disable_mask: 1,
                ..good
            },
        ] {
            assert!(validate_pair(&bad, &bad).is_err());
        }
        let mut changed = good;
        changed.fbpa_amount_mb[15] = 0x200;
        assert_eq!(validate_pair(&good, &changed), Err(Error::SnapshotMismatch));
        let mut changed_ltc = good;
        changed_ltc.ltc_masks[0] = 0;
        assert_eq!(
            validate_pair(&good, &changed_ltc),
            Err(Error::SnapshotMismatch)
        );
    }

    #[test]
    fn captures_the_verified_gp100_topology_protocol() {
        let captured = capture(0x11, 0x22, |register| match register {
            0 => Some(GP100_BOOT0),
            0x0002_240c => Some(2),
            0x0010_0ce0 => Some(0x209),
            0x0002_2438 => Some(8),
            0x0002_1d38 | 0x0002_1c14 => Some(0),
            0x0002_2450 | 0x0002_2458 => Some(2),
            0x0002_1d70..=0x0002_1d8c if (register - 0x0002_1d70) % 4 == 0 => Some(1),
            0x0090_020c..=0x0093_c20c if (register - 0x0090_020c) % 0x4000 == 0 => Some(0x400),
            _ => None,
        })
        .unwrap();
        assert_eq!(validate_pair(&captured, &captured).unwrap().bytes, 16 << 30);
        assert_eq!(captured.owner_cookie, 0x11);
        assert_eq!(captured.pci_cookie, 0x22);
    }
}
