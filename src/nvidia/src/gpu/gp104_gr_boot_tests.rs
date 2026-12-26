use super::*;
use crate::gpu::gr_golden::{
    FECS_MAILBOX0, FECS_METHOD_BIND, FECS_METHOD_GOLDEN_SAVE, FECS_METHOD_PUSH, FECS_METHOD_SAVE,
    FE_CTXSW_HALT_REG, GR_CLK_GATE_CTRL, GR_CUR_CTX, PMC_ENABLE, PMC_ENABLE_GR,
};
extern crate std;
use std::vec::Vec;

fn words(list: &[u32]) -> Vec<u8> {
    list.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn netlist(regions: &[(u32, &[u8])]) -> Vec<u8> {
    let mut out = words(&[0, regions.len() as u32]);
    let mut offset = 8 + regions.len() * 12;
    let mut payload = Vec::new();
    for &(id, bytes) in regions {
        out.extend_from_slice(&words(&[id, bytes.len() as u32, offset as u32]));
        payload.extend_from_slice(bytes);
        offset += bytes.len();
    }
    out.extend_from_slice(&payload);
    out
}

fn sample_regions() -> [(u32, Vec<u8>); 4] {
    [
        (REGION_SW_BUNDLE_INIT, words(&[4, 0xdead_beef])),
        (REGION_SW_CTX_LOAD, words(&[0x40_4000, 0, 0x1234_5678])),
        (REGION_SW_NONCTX, words(&[0x40_80a0, 7, 0x41_8000, 9])),
        (REGION_SW_METHOD_INIT, words(&[0x10, 0xcafe_babe])),
    ]
}

#[test]
fn parse_valid_netlist_and_reject_malformed_regions() {
    let regs = sample_regions();
    let all: Vec<_> = regs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    let raw = netlist(&all);
    let p = NetlistInitLists::parse(&raw).unwrap();
    assert_eq!(p.sw_bundle_init, regs[0].1.as_slice());
    assert_eq!(p.sw_ctx_load, regs[1].1.as_slice());
    assert_eq!(p.sw_nonctx, regs[2].1.as_slice());
    assert_eq!(p.sw_method_init, regs[3].1.as_slice());
    assert!(p.sw_veid_bundle_init.is_empty());

    let veid = words(&[0x20, 0x0102_0304]);
    let with_veid = netlist(&[all[0], all[1], all[2], all[3], (0x1c, &veid)]);
    let parsed_veid = NetlistInitLists::parse(&with_veid).unwrap();
    assert_eq!(parsed_veid.sw_veid_bundle_init, veid.as_slice());
    assert_eq!(
        NetlistInitLists::parse(&[0u8; 4]),
        Err(NetlistError::Parse(gr_netlist::Error::Header))
    );
    for (drop_idx, &(missing_id, _)) in regs.iter().enumerate() {
        let partial: Vec<_> = all
            .iter()
            .enumerate()
            .filter_map(|(i, &r)| (i != drop_idx).then_some(r))
            .collect();
        assert_eq!(
            NetlistInitLists::parse(&netlist(&partial)),
            Err(NetlistError::MissingRegion(missing_id))
        );
    }

    let (bad_nonctx, bad_ctx, bad_veid) = (words(&[0x100, 1]), words(&[0x40_4000, 0]), words(&[1]));
    for (img, expected) in [
        (
            netlist(&[all[0], all[1], (REGION_SW_NONCTX, &bad_nonctx), all[3]]),
            NetlistError::InvalidNonCtx,
        ),
        (
            netlist(&[all[0], (REGION_SW_CTX_LOAD, &bad_ctx), all[2], all[3]]),
            NetlistError::InvalidRegionAlignment(REGION_SW_CTX_LOAD),
        ),
        (
            netlist(&[all[0], all[1], all[2], all[3], (0x1c, &bad_veid)]),
            NetlistError::InvalidRegionAlignment(REGION_SW_VEID_BUNDLE_INIT),
        ),
    ] {
        assert_eq!(NetlistInitLists::parse(&img), Err(expected));
    }
}

/// Tesla P4 (GP104) mock: 4 GPCs x 5 TPCs = 20 TPCs, 2 PPCs/GPC (3 + 2), 8 ROPs.
#[derive(Default)]
struct MockP4Gr {
    writes: Vec<(u32, u32)>,
    last_fecs_method: u32,
}

impl Io for MockP4Gr {
    fn read32(&mut self, offset: u32) -> u32 {
        match offset {
            FECS_MAILBOX0 => match self.last_fecs_method {
                FECS_METHOD_BIND => 0x10,
                FECS_METHOD_GOLDEN_SAVE | FECS_METHOD_SAVE => 1,
                _ => 0,
            },
            0x40_9604 => 0x0008_0004,
            0x12_006c => 8,
            0x40_0500 => 0x0001_0001,
            PMC_ENABLE => PMC_ENABLE_GR,
            GR_CUR_CTX => 0x8000_0100,
            FE_CTXSW_HALT_REG => 0x1800,
            GR_CLK_GATE_CTRL => 0xfe07_bfe7,
            0x41_9a3c => 0xff,
            0x10_0c80 | 0x10_0cc4 | 0x10_0cc8 | 0x10_0ccc | 0x10_0800 | 0x10_0804 => 8,
            0x40_8850 | 0x40_8958 => 0x1234,
            r if (0x50_0000..0x52_0000).contains(&r) => match (r - 0x50_0000) % 0x8000 {
                0x2608 => 5,
                0xc30 => 7,
                0xc34 => 0x18,
                0xc50 => 3,
                _ => 0,
            },
            _ => 0,
        }
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.writes.push((offset, value));
        if offset == FECS_METHOD_PUSH {
            self.last_fecs_method = value;
        }
    }
    fn delay_us(&mut self, _us: u32) {}
}

#[test]
fn init_gr_and_create_golden_complete_end_to_end_on_tesla_p4() {
    let regs = sample_regions();
    let all: Vec<_> = regs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    let raw = netlist(&all);
    let lists = NetlistInitLists::parse(&raw).unwrap();
    let cbs = global_ctx_buffers(0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0000).unwrap();
    assert_eq!(cbs.bundle_cb_size, 0x3000);
    assert_eq!(cbs.attrib_cb_size, 0x62_7400);

    let mut gr = MockP4Gr::default();
    let topo = init_gr(&mut gr, &lists).unwrap();
    assert_eq!((topo.gpc_count, topo.tpc_count, topo.rop_count), (4, 20, 8));
    assert!(gr.writes.contains(&(0x40_80a0, 7)));

    let out = create_golden(&mut gr, 0x10_0000, &topo, &lists, &cbs);
    assert_eq!(out.status, NvStatus::OK);
    assert_eq!(out.step, 7);
    assert!(!out.unload_failed);
    assert!(gr.writes.contains(&(0x41_9a3c, 0xeb)));
}
