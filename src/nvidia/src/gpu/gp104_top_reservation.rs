//! Offline placement plan for the P104-100 diagnostic at 0000:03:00.0.
//!
//! The single publication limit is the scratch start, in whole MiB, for
//! the existing vram_limit_mb_map. Use it before any RM/UVM publication.
//! A plan is not a reservation token and cannot revoke existing mappings.

use crate::{
    gpu::{
        chip_arch::ArchFamily,
        legacy_hal::chip::{profile_for_pmc_boot, ChipId},
    },
    mmu::vram::{clamp_vram_bytes, legacy_vram_window, read_vram_bytes_for_family, Range},
};

const MIB: u64 = 1 << 20;
const MIN_LEGACY_BYTES: u64 = 256 * MIB; // Below this RM falls back to 16 GiB.
const PRAMIN_LIMIT: u64 = 1 << 40; // 24-bit base, 64 KiB units.

pub const TARGET_BDF: &str = "0000:03:00.0";
pub const TARGET_PCI_ID: u32 = 0x1b87_10de;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    WrongDevice,
    Capacity,
    Size,
    WprSample,
    WprOverlap,
}

/// LiveEngine's cursor is exclusive. RM VideoRegion.last and UVM FB info's
/// max_allocatable_address are inclusive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AllocationBounds {
    pub engine_cursor: u64,
    pub rm_video_last: u64,
    pub uvm_max_address: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Plan {
    scratch: Range,
    limit_mb: u32,
}

impl Plan {
    /// Capacity and raw WPR selector readbacks must come from the same
    /// confirmed, quiescent GPU. This is a pure calculation, not a probe.
    /// The caller confirms VRAM readiness independently of CSTATUS.
    pub fn from_snapshot(
        pci_id: u32,
        boot0: u32,
        cstatus: u32,
        existing_limit_mb: u32,
        requested_mb: u32,
        wpr: [u32; 4],
    ) -> Result<Self, Error> {
        if pci_id != TARGET_PCI_ID
            || !profile_for_pmc_boot(boot0, 0).is_some_and(|p| p.id == ChipId::Gp104)
        {
            return Err(Error::WrongDevice);
        }
        let physical = read_vram_bytes_for_family(ArchFamily::Pascal, |_| Some(cstatus))
            .filter(|&bytes| bytes <= PRAMIN_LIMIT)
            .ok_or(Error::Capacity)?;
        let usable = clamp_vram_bytes(physical, existing_limit_mb);
        if usable < MIN_LEGACY_BYTES {
            return Err(Error::Capacity);
        }
        let (native_cursor, native_floor, _) = legacy_vram_window(usable);
        let end = native_cursor & !(MIB - 1);
        let start = end
            .checked_sub(u64::from(requested_mb) * MIB)
            .ok_or(Error::Size)?;
        if requested_mb == 0 || start < native_floor.max(MIN_LEGACY_BYTES) {
            return Err(Error::Size);
        }

        // Match acr_wpr_region::read_region's 4-bit selectors and inclusive
        // upper granule, for both regions. Reversed bounds are disabled.
        for (index, pair) in wpr.as_chunks::<2>().0.iter().enumerate() {
            let selector = 2 + 2 * index as u32;
            if pair[0] & 15 != selector
                || pair[1] & 15 != selector + 1
                || pair
                    .iter()
                    .any(|&word| word == u32::MAX || word >> 20 == 0xbad)
            {
                return Err(Error::WprSample);
            }
            let low = u64::from(pair[0] >> 4) << 12;
            let high = u64::from(pair[1] >> 4) << 12;
            if low <= high {
                let wpr_end = high + 0x20_000;
                if wpr_end > physical {
                    return Err(Error::WprSample);
                }
                if low < end && start < wpr_end {
                    return Err(Error::WprOverlap);
                }
            }
        }

        Ok(Self {
            scratch: Range { start, end },
            limit_mb: (start / MIB) as u32,
        })
    }

    pub const fn scratch(self) -> Range {
        self.scratch
    }

    pub const fn limit_mb(self) -> u32 {
        self.limit_mb
    }

    pub const fn expected_bounds(self) -> AllocationBounds {
        let (engine_cursor, _, rm_video_last) = legacy_vram_window(self.scratch.start);
        AllocationBounds {
            engine_cursor,
            rm_video_last,
            uvm_max_address: self.scratch.start - 1,
        }
    }

    /// Check all issuance ceilings supplied by the experiment. This does not
    /// establish freshness, lack of existing allocations, or detach.
    pub const fn excludes(self, bounds: AllocationBounds) -> bool {
        bounds.engine_cursor != 0
            && bounds.rm_video_last != 0
            && bounds.uvm_max_address != 0
            && bounds.engine_cursor <= self.scratch.start
            && bounds.rm_video_last < self.scratch.start
            && bounds.uvm_max_address < self.scratch.start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BOOT: u32 = 0x1340_00a1;
    const CSTATUS_8G: u32 = 0x109;
    const LOW_WPR: [u32; 4] = [2, 3, 4, 5];

    fn plan(limit: u32, bytes: u32, wpr: [u32; 4]) -> Result<Plan, Error> {
        Plan::from_snapshot(TARGET_PCI_ID, BOOT, CSTATUS_8G, limit, bytes, wpr)
    }

    #[test]
    fn one_limit_keeps_all_three_issuers_below_scratch_and_preserves_top_guard() {
        let plan = plan(0, 16, LOW_WPR).unwrap();
        assert_eq!(plan.scratch().end, 8144 * MIB);
        assert_eq!(plan.scratch().start, 8128 * MIB);
        assert_eq!(plan.limit_mb(), 8128);
        let capped = clamp_vram_bytes(8192 * MIB, plan.limit_mb());
        let (cursor, _, last) = legacy_vram_window(capped);
        assert!(plan.excludes(AllocationBounds {
            engine_cursor: cursor,
            rm_video_last: last,
            uvm_max_address: capped - 1,
        }));
        let original = legacy_vram_window(8192 * MIB);
        assert!(!plan.excludes(AllocationBounds {
            engine_cursor: original.0,
            rm_video_last: original.2,
            uvm_max_address: 8192 * MIB - 1,
        }));
    }

    #[test]
    fn rm_video_and_uvm_pma_actually_refuse_to_issue_from_scratch() {
        use crate::rmapi::memory::{self, VideoRegion, FLAG_FIXED};
        use crate::uvm::interface_dispatch::{UvmGpuDescriptor, UvmInterfaceRegistry};
        use nv_rs_abi::NvStatus;

        let plan = plan(0, 16, LOW_WPR).unwrap();
        let bounds = plan.expected_bounds();
        let start = plan.scratch().start;
        let mut block = [0; memory::PARAMS];
        block[..4].copy_from_slice(&0xc1d0_0001u32.to_le_bytes());
        block[8..12].copy_from_slice(&FLAG_FIXED.to_le_bytes());
        block[64..72].copy_from_slice(&0x1_0000u64.to_le_bytes());
        block[80..88].copy_from_slice(&start.to_le_bytes());
        let region = VideoRegion {
            base: 0,
            last: bounds.rm_video_last,
        };
        assert_eq!(
            memory::video(&mut block, &region, &|_| None),
            Err(crate::rmapi::status::INVALID_STATE)
        );

        let uuid = [0x87; 16];
        let mut uvm = UvmInterfaceRegistry::new(false, false);
        // Use the same descriptor constructor as register_live_gv100; this
        // is a test of the size contract, not device capability contents.
        uvm.add_probed_gpu(UvmGpuDescriptor::tesla_v100(uuid, TARGET_PCI_ID, start))
            .unwrap();
        let (session, _) = uvm.session_create().unwrap();
        let device = uvm.device_create(session, &uuid).unwrap();
        assert_eq!(
            uvm.get_fb_info(device).unwrap().max_allocatable_address,
            bounds.uvm_max_address
        );
        uvm.set_gpu_pma_base(&uuid, start - 4096);
        let mut pages = [0];
        assert_eq!(uvm.pma_alloc_pages(device, 4096, &mut pages), NvStatus::OK);
        assert_eq!(pages, [start - 4096]);
        assert_ne!(uvm.pma_alloc_pages(device, 4096, &mut pages), NvStatus::OK);
        assert_eq!(pages, [start - 4096]);
    }

    #[test]
    fn an_overlap_by_any_issuer_fails_exclusion() {
        let plan = plan(0, 16, LOW_WPR).unwrap();
        let bounds = plan.expected_bounds();
        let start = plan.scratch().start;
        assert!(plan.excludes(bounds));
        assert!(plan.excludes(AllocationBounds {
            engine_cursor: start,
            ..bounds
        }));
        assert!(!plan.excludes(AllocationBounds {
            engine_cursor: start + 1,
            ..bounds
        }));
        assert!(!plan.excludes(AllocationBounds {
            rm_video_last: start,
            ..bounds
        }));
        assert!(!plan.excludes(AllocationBounds {
            uvm_max_address: start,
            ..bounds
        }));
    }

    #[test]
    fn respects_existing_cap_and_rejects_wpr_contact_inside_the_scratch() {
        let capped = plan(4096, 16, LOW_WPR).unwrap();
        assert_eq!(capped.scratch().end, 4048 * MIB);
        assert_eq!(capped.limit_mb(), 4032);
        let raw = (capped.scratch().start >> 8) as u32;
        assert_eq!(
            plan(4096, 16, [2, 3, raw | 4, raw | 5]),
            Err(Error::WprOverlap)
        );
        let before = ((capped.scratch().start - 0x20_000) >> 8) as u32;
        assert!(plan(4096, 16, [before | 2, before | 3, 4, 5]).is_ok());
    }

    #[test]
    fn rejects_bad_capacity_wpr_samples_and_fallback_threshold() {
        for cstatus in [0, u32::MAX, 0xbad0_0000] {
            assert_eq!(
                Plan::from_snapshot(TARGET_PCI_ID, BOOT, cstatus, 0, 16, LOW_WPR),
                Err(Error::Capacity)
            );
        }
        assert_eq!(
            Plan::from_snapshot(0x1b81_10de, BOOT, CSTATUS_8G, 0, 16, LOW_WPR),
            Err(Error::WrongDevice)
        );
        assert_eq!(plan(0, 0, LOW_WPR), Err(Error::Size));
        assert_eq!(plan(0, 600, LOW_WPR), Err(Error::Size));
        assert_eq!(plan(256, 1, LOW_WPR), Err(Error::Size));
        assert_eq!(plan(0, 16, [2, 3, 4, 0xbad0_0005]), Err(Error::WprSample));
        assert_eq!(plan(0, 16, [2, 3, 4, 3]), Err(Error::WprSample));
    }
}
