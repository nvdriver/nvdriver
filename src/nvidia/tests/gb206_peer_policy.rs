//! R615/R620 ForceP2P=0 denies PCIe access. Local GPUs and active NVLink pairs remain independent.
use nv_rs_core::rmapi::client::{
    p2p_caps_matrix, p2p_get_caps_v2, p2p_peer_id_tables, AttachedGpu, IdFlags, ProbedGpu,
    SystemView,
};
use nv_rs_core::rmapi::status;

struct Pair {
    force: u32,
    nvlink: [u8; 2],
}

impl SystemView for Pair {
    fn probed(&self, _: usize) -> Option<ProbedGpu> {
        None
    }
    fn attached(&self, index: usize) -> Option<AttachedGpu> {
        [0x200, 0x300].get(index).map(|&id| AttachedGpu {
            gpu_id: id,
            gpu_instance: index as u32,
            device_instance: index as u32,
            subdevice_instance: 0,
            board_id: 0,
            numa_id: u32::MAX,
            sli_status: 0,
            flags: IdFlags::default(),
        })
    }
    fn imex_channel_count(&self) -> u32 {
        0
    }
    fn force_p2p(&self) -> u32 {
        self.force
    }
    fn nvlink_link_mask(&self, local: u32, _: u32) -> u8 {
        self.nvlink[usize::from(local == 0x300)]
    }
}

fn write(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn read(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap())
}

#[test]
fn explicit_off_matches_the_released_pcie_override_in_both_user_queries() {
    for (force, nvlink, expected) in [
        (0, [0, 0], 0),
        (0x11, [0, 0], 0x47),
        (0, [1, 1], 0x1b),
        (0, [1, 0], 0),
        (0, [0, 1], 0),
    ] {
        let pair = Pair { force, nvlink };
        for size in [176, 8348] {
            let mut query = vec![0; size];
            write(&mut query, 0, 0x200);
            write(&mut query, 4, 0x300);
            write(&mut query, 0x80, 2);
            assert_eq!(p2p_get_caps_v2(&pair, &mut query), status::OK);
            assert_eq!(read(&query, 0x84), expected);
            if expected == 0 {
                // Explicit denial has reason DISABLED_BY_REGKEY (4). Other capabilities are unsupported (5).
                assert_eq!(&query[0x90..0x99], &[4, 4, 5, 5, 5, 5, 5, 5, 5]);
                assert_eq!(read(&query, 0x88) | read(&query, 0x8c), 0);
                if size == 8348 {
                    // The extended ioctl fills two dense gpuCount × gpuCount tables.
                    // No live peer objects and no EGM support in this fixture.
                    query[0x9c..].fill(0xa5);
                    p2p_peer_id_tables(&pair, &mut query, |_, _| None);
                    for idx in [1, 2] {
                        assert_eq!(read(&query, 0x9c + 4 * idx), u32::MAX);
                        assert_eq!(read(&query, 0x109c + 4 * idx), 0);
                    }
                }
            }
        }
        let mut matrix = [0; 1352];
        write(&mut matrix, 0, 2);
        write(&mut matrix, 8, 0x200);
        write(&mut matrix, 12, 0x300);
        assert_eq!(p2p_caps_matrix(&pair, &mut matrix), status::OK);
        assert_eq!(read(&matrix, 72), 0x67);
        assert_eq!(read(&matrix, 72 + 4), expected);
        assert_eq!(read(&matrix, 72 + 4 * 8), expected);
        assert_eq!(read(&matrix, 72 + 4 * 9), 0x67);
        if expected == 0 {
            for base in [328, 584, 840, 1096] {
                for idx in [1, 8] {
                    assert_eq!(read(&matrix, base + 4 * idx), 0);
                }
            }
        }
    }
}
