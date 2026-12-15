#[test]
fn peer_pte_uses_requester_dma_address_with_checked_bar_window() {
    use nv_rs_core::gpu::multi_gpu::PeerDmaWindow;
    let w = PeerDmaWindow {
        bar_phys: 0x6000_0000,
        dma: 0x1_b000_0000,
        bytes: 0x20000,
    };
    assert_eq!(w.address(0x6000_1000, 0x3000), Some(0x1_b000_1000));
    assert_eq!(w.address(0x6001_f000, 4096), Some(0x1_b001_f000));
    assert_eq!(w.address(0x5fff_f000, 4096), None);
    assert_eq!(w.address(0x6001_f000, 8192), None);
    assert_eq!(w.address(0x6000_0000, 0), None);
    assert_eq!(
        PeerDmaWindow {
            dma: u64::MAX - 4095,
            ..w
        }
        .address(0x6000_1000, 4096),
        None
    );
}

#[test]
fn tu116_range_rejects_mailbox_overflow_and_empty() {
    use nv_rs_core::gpu::multi_gpu::peer_identity_resource as map;
    let win = 0x10000000;
    let last = win - 0x80000 - 4096;
    assert_eq!(map(0x60000000, win, last, 4096), Some(0x60000000 + last));
    for (off, len) in [
        (last, 8192),
        (last + 4096, 4096),
        (win, 4096),
        (0, 0),
        (1, 4096),
        (0, 4097),
        (u64::MAX - 4095, 4096),
    ] {
        assert_eq!(map(0x60000000, win, off, len), None);
    }
    assert_eq!(map(u64::MAX - 4095, win, 0, 8192), None);
    assert_eq!(map(0x60000000, 0x80000, 0, 4096), None);
}

#[test]
fn overlapping_partial_unmaps_retire_each_page_once() {
    use nv_rs_core::gpu::multi_gpu::retire_peer_pages;
    let mut retired = [0usize; 2];
    let word = usize::BITS as usize;
    assert_eq!(retire_peer_pages(&mut retired, word - 2..word + 2), 4);
    assert_eq!(retire_peer_pages(&mut retired, word - 2..word + 2), 0);
    assert_eq!(retire_peer_pages(&mut retired, word..word + 5), 3);
    assert_eq!(retire_peer_pages(&mut retired, 0..word), word - 2);
}

#[test]
fn splitting_a_peer_leaf_keeps_dma_address_and_protections() {
    use nv_rs_core::uvm::mmu_v2::split_2m_leaf;
    for (v3, shift, flags) in [(false, 8, 0x3du64), (true, 12, 0xcdu64)] {
        let leaf = (0x1234_5600 << (shift + 9)) | flags;
        assert_eq!(split_2m_leaf(leaf, 511, v3), Some(leaf | (511 << shift)));
        assert_eq!(split_2m_leaf(leaf, 512, v3), None);
        assert_eq!(split_2m_leaf(leaf & !1, 1, v3), None);
        assert_eq!(split_2m_leaf(leaf | (1 << shift), 1, v3), None);
    }
}
#[test]
fn tu116_read_window_never_enables_write_or_atomics() {
    use nv_rs_core::uvm::mmu_v2::*;
    let (p, _) = external_mapping_attributes(3, 0, false, false).unwrap();
    let leaf = make_pte_sys_non_coherent_4k_kind(0x20_0000, p, false, PTE_KIND_PITCH);
    let required = PTE_VALID_TRUE
        | PTE_VOL_TRUE
        | PTE_READ_ONLY_TRUE
        | PTE_ATOMIC_DISABLE_TRUE
        | PTE_APERTURE_SYSTEM_NON_COHERENT_MEMORY;
    for i in [0, 1, 511] {
        let small = split_2m_leaf(leaf, i, false).unwrap();
        assert_eq!(small & 0xff, required);
        assert_eq!((small >> 8) << 12, 0x20_0000 + u64::from(i) * 4096);
    }
}
