//! PCIe P2P between GA10x GPUs behind a translating IOMMU (stock divergence SD-3566): the owner's BAR1 window mapped
//! into the accessing GPU's IOMMU domain through the Linux DMA API, kept in [`nv_rs_core::rmapi::peer_iova`]'s table.
//!
//! The table lives under the RM API node lock: every entry point here is called with it held.
use crate::ga10x;
use core::ffi::c_void;
use core::ptr;
use nv_rs_core::rmapi::peer_iova::{PeerIovaTable, PeerWindow, PeerWindowMapper};

unsafe extern "C" {
    fn nv_rs_pci_retain_removed_dma(pci: *mut c_void);
    fn nv_rs_pci_drain_removed_dma(pci: *mut c_void) -> i32;
    fn nv_rs_pci_put(pci: *mut c_void);
    fn nv_rs_pci_map_peer_mmio(local: *mut c_void, owner: *mut c_void, phys: u64, size: u64, dma: *mut u64) -> i32;
    fn nv_rs_pci_unmap_peer_mmio(local: *mut c_void, dma: u64, size: u64);
}

/// One mapping per accessing GPU and peer window. Under the RM API node lock.
static mut TABLE: PeerIovaTable = PeerIovaTable::new();

/// The Linux DMA API (`nv_rs_pci_map_peer_mmio`), with one kernel log line per mapping made, refused or released.
struct DmaApi;

impl PeerWindowMapper for DmaApi {
    fn map(&mut self, w: &PeerWindow) -> Result<u64, i32> {
        let (local, owner) = (w.local_dev as *mut c_void, w.owner_dev as *mut c_void);
        let mut dma = 0u64;
        // SAFETY: both leases belong to GPUs published in `ga10x` when the caller looked them up under the node lock,
        // which it still holds, so neither lease is released during the call; `dma` is a local.
        let rc = unsafe { nv_rs_pci_map_peer_mmio(local, owner, w.phys, w.size, &mut dma) };
        if rc != 0 {
            crate::ga10x_gsp::error(
                local,
                b"P2P: peer BAR1 not mapped through the IOMMU, no P2P to this peer (gpu, peer, errno, size)\0",
                u64::from(w.local),
                u64::from(w.owner),
                rc as i64 as u64,
                w.size,
            );
            return Err(rc);
        }
        crate::ga10x_gsp::note(
            local,
            b"P2P: peer BAR1 mapped through the IOMMU (gpu, peer, iova, size)\0",
            u64::from(w.local),
            u64::from(w.owner),
            dma,
            w.size,
        );
        Ok(dma)
    }

    fn keep(&mut self, w: &PeerWindow, iova: u64) {
        // SAFETY: the accessing GPU still owns this lease during teardown.
        unsafe { nv_rs_pci_retain_removed_dma(w.local_dev as *mut c_void) };
        crate::ga10x_gsp::error(
            w.local_dev as *mut c_void,
            b"P2P: peer BAR1 IOMMU mapping kept, the GPU's DMA was not confirmed stopped (gpu, peer, iova, size)\0",
            u64::from(w.local),
            u64::from(w.owner),
            iova,
            w.size,
        );
    }

    fn put_retained(&mut self, w: &PeerWindow) {
        // SAFETY: keep acquired one reference for this mapping, now unmapped.
        unsafe { nv_rs_pci_put(w.local_dev as *mut c_void) };
    }

    fn unmap(&mut self, w: &PeerWindow, iova: u64) {
        let local = w.local_dev as *mut c_void;
        // SAFETY: the GPU's lease or the reference acquired by keep covers this unmap.
        unsafe { nv_rs_pci_unmap_peer_mmio(local, iova, w.size) };
        crate::ga10x_gsp::note(
            local,
            b"P2P: peer BAR1 IOMMU mapping released (gpu, peer, iova, size)\0",
            u64::from(w.local),
            u64::from(w.owner),
            iova,
            w.size,
        );
    }
}

fn table() -> &'static mut PeerIovaTable {
    // SAFETY: every caller holds the RM API node lock, which serializes all access to `TABLE`.
    unsafe { &mut *ptr::addr_of_mut!(TABLE) }
}

/// The bus address at which GA10x `local` reaches `len` bytes of GA10x `owner`'s video memory at `vram_off`, through
/// `owner`'s BAR1 window (which maps VRAM `[0, bar1_mapped)` at BAR1 offset 0): the CPU physical address when
/// `local` is not behind a translating IOMMU, else the window as mapped into `local`'s IOMMU domain (on first use).
/// `None`: not two published GA10x GPUs, outside the window, or the mapping was refused.
pub(crate) fn bar1_bus_addr(local: u32, owner: u32, vram_off: u64, len: u64) -> Option<u64> {
    // SAFETY: the caller holds the RM API node lock.
    let translating = unsafe { crate::rmapi_node::has_translating_iommu(local) };
    bar1_bus_addr_with(local, owner, vram_off, len, translating)
}

fn bar1_bus_addr_with(local: u32, owner: u32, vram_off: u64, len: u64, translating: bool) -> Option<u64> {
    if local == owner {
        return None;
    }
    let local_dev = ga10x::get(local)?.pci as usize;
    let g = ga10x::get(owner)?;
    let window = PeerWindow {
        local,
        owner,
        local_dev,
        owner_dev: g.pci as usize,
        owner_probe: g.probe,
        phys: g.mem.bar1_phys,
        size: g.mem.bar1_mapped,
    };
    if window.local_dev == 0 || window.owner_dev == 0 || window.phys == 0 {
        return None;
    }
    table().bus_addr(&mut DmaApi, &window, translating, vram_off, len)
}

/// GPU `gpu` ends (its slot leaves `ACTIVE`), before its lease goes: the windows it accessed leave its IOMMU domain
/// when its DMA was confirmed stopped (`dma_stopped`), since nothing of its page tables is in use then. Otherwise they
/// stay mapped until a confirmed drain, so that the IOMMU gives none of their IOVAs to another mapping a
/// stray access of its would then reach. The mappings of its own BAR1 in other GPUs' domains stay while it only ends,
/// for page tables of theirs that may still point there.
pub(crate) fn local_ends(gpu: u32, dma_stopped: bool) {
    table().release_local(&mut DmaApi, gpu, dma_stopped);
}

/// GPU `gpu` is removed: no new peer address comes from its BAR1. The windows other GPUs mapped stay until each of
/// them ends ([`local_ends`]), since their page tables may still hold addresses there: unmapping one now would free its
/// IOVA for another mapping of theirs.
pub(crate) fn owner_removed(gpu: u32) {
    table().retire_owner(gpu);
}

pub(crate) fn owner_probe(gpu: u32, pci: usize) -> u64 {
    table().owner_probe(gpu, pci).unwrap_or_else(ga10x::next_probe)
}

pub(crate) fn retry_retained(gpu: u32) -> bool {
    table().retry_retained(&mut DmaApi, gpu, |pci| {
        // SAFETY: the retained mapping holds this PCI lease until after unmap.
        unsafe { nv_rs_pci_drain_removed_dma(pci as *mut c_void) == 0 }
    })
}

/// Module unload releases only windows without outstanding DMA.
pub(crate) fn release_all() {
    table().release_all(&mut DmaApi);
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        safe fn nv_rs_test_peer_mmio_reset(fail: i32);
        safe fn nv_rs_test_peer_dma_drain(result: i32);
        safe fn nv_rs_test_peer_dma_refs() -> u32;
        safe fn nv_rs_test_peer_mmio_counts(maps: *mut u32, unmaps: *mut u32, last_dev: *mut u64, last_addr: *mut u64);
    }

    const A: u32 = 0x4100;
    const B: u32 = 0x4200;
    const PHYS: u64 = 0x60_0000_0000;
    const WINDOW: u64 = 0x6_0000_0000;
    /// The IOVA the mock hands out.
    const IOVA: u64 = 0x7f00_0000_0000;

    fn counts() -> (u32, u32, u64, u64) {
        let (mut maps, mut unmaps, mut dev, mut addr) = (0, 0, 0, 0);
        nv_rs_test_peer_mmio_counts(&mut maps, &mut unmaps, &mut dev, &mut addr);
        (maps, unmaps, dev, addr)
    }

    fn with_pair(run: impl FnOnce()) {
        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            ga10x::with_two_test_control_gpus(A, B, gsp, || {
                for (id, pci) in [(A, 0xa000usize), (B, 0xb000usize)] {
                    let g = ga10x::get(id).unwrap();
                    g.pci = pci as *mut c_void;
                    g.mem.bar1_phys = PHYS + u64::from(id);
                    g.mem.bar1_mapped = WINDOW;
                }
                *table() = PeerIovaTable::new();
                nv_rs_test_peer_mmio_reset(0);
                run();
                *table() = PeerIovaTable::new();
            })
        });
    }

    #[test]
    fn an_identity_domain_keeps_the_physical_address_and_maps_nothing() {
        with_pair(|| {
            assert_eq!(bar1_bus_addr_with(A, B, 0x1000, 0x1000, false), Some(PHYS + u64::from(B) + 0x1000));
            assert_eq!(bar1_bus_addr_with(A, B, WINDOW, 0x1000, false), None);
            assert_eq!(counts().0, 0);
            assert!(table().is_empty());
        });
    }

    #[test]
    fn a_translating_domain_maps_the_owners_window_once_for_the_accessing_gpu() {
        with_pair(|| {
            assert_eq!(bar1_bus_addr_with(A, B, 0x20_0000, 0x1000, true), Some(IOVA + 0x20_0000));
            assert_eq!(bar1_bus_addr_with(A, B, 0x40_0000, 0x20_0000, true), Some(IOVA + 0x40_0000));
            // mapped on A's device, B's window
            assert_eq!(counts(), (1, 0, 0xa000, PHYS + u64::from(B)));
            assert_eq!(bar1_bus_addr_with(A, B, WINDOW - 0x1000, 0x2000, true), None);
            assert_eq!(bar1_bus_addr_with(A, A, 0, 0x1000, true), None);
            assert_eq!(bar1_bus_addr_with(A, 0x9999, 0, 0x1000, true), None);
            assert_eq!(counts().0, 1);
        });
    }

    #[test]
    fn the_end_of_the_accessing_gpu_unmaps_on_its_device() {
        with_pair(|| {
            assert!(bar1_bus_addr_with(A, B, 0, 0x1000, true).is_some());
            assert!(bar1_bus_addr_with(B, A, 0, 0x1000, true).is_some());
            assert_eq!(counts().0, 2);
            // B only ends: A keeps its mapping of B's window, B's own goes
            local_ends(B, true);
            assert_eq!(counts(), (2, 1, 0xb000, IOVA));
            assert_eq!(table().len(), 1);
            for _ in 0..65 {
                ga10x::get(B).unwrap().probe = owner_probe(B, 0xb000);
                assert_eq!(bar1_bus_addr_with(A, B, 0, 0x1000, true), Some(IOVA));
            }
            assert_eq!(counts().0, 2);
            // B is removed: A's page tables may still use its window, so the mapping stays, but gives no new address
            owner_removed(B);
            assert_eq!(counts(), (2, 1, 0xb000, IOVA));
            assert_eq!(table().len(), 1);
            assert!(bar1_bus_addr_with(A, B, 0, 0x1000, true).is_none());
            // B probed again, same handle, ID and BAR: the new probe's window gets a mapping of its own, the retired one
            // still none
            let old = ga10x::get(B).unwrap().probe;
            let new = owner_probe(B, 0xb000);
            assert_ne!(old, new);
            ga10x::get(B).unwrap().probe = new;
            assert_eq!(bar1_bus_addr_with(A, B, 0, 0x1000, true), Some(IOVA));
            assert_eq!(counts(), (3, 1, 0xa000, PHYS + u64::from(B)));
            assert_eq!(table().len(), 2);
            ga10x::get(B).unwrap().probe = old;
            assert!(bar1_bus_addr_with(A, B, 0, 0x1000, true).is_none());
            ga10x::get(B).unwrap().probe = new;
            // A's end unmaps both, on A's device
            local_ends(A, true);
            assert_eq!(counts(), (3, 3, 0xa000, IOVA));
            assert!(table().is_empty());
            assert!(bar1_bus_addr_with(A, B, 0, 0x1000, true).is_some());
            release_all();
            assert_eq!(counts().1, 4);
        });
    }

    #[test]
    fn an_end_without_dma_confirmed_stopped_unmaps_nothing() {
        with_pair(|| {
            assert!(bar1_bus_addr_with(A, B, 0, 0x1000, true).is_some());
            local_ends(A, false);
            assert_eq!(counts().1, 0);
            assert_eq!(table().len(), 1);
            release_all();
            assert_eq!(counts().1, 0);
            assert_eq!(nv_rs_test_peer_dma_refs(), 1);
            assert!(!ga10x::retry_retained_dma(A));
            assert_eq!(counts().1, 0);
            nv_rs_test_peer_dma_drain(0);
            assert!(ga10x::retry_retained_dma(A));
            assert_eq!(nv_rs_test_peer_dma_refs(), 0);
            assert_eq!(counts().1, 1);
            assert!(table().is_empty());
        });
    }

    #[test]
    fn a_refused_mapping_is_not_retried_until_the_gpu_ends() {
        with_pair(|| {
            nv_rs_test_peer_mmio_reset(-5);
            assert_eq!(bar1_bus_addr_with(A, B, 0, 0x1000, true), None);
            assert_eq!(bar1_bus_addr_with(A, B, 0x1000, 0x1000, true), None);
            assert_eq!(counts().0, 1);
            local_ends(A, true);
            assert_eq!(counts().1, 0);
            nv_rs_test_peer_mmio_reset(0);
            assert_eq!(bar1_bus_addr_with(A, B, 0, 0x1000, true), Some(IOVA));
        });
    }
}
