use super::*;
extern crate std;
use std::{collections::VecDeque, vec::Vec};

#[derive(Default)]
struct Bus {
    reads: VecDeque<u32>,
    log: Vec<(char, u32, u32)>,
}
impl RegisterIo for Bus {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let v = self.reads.pop_front().unwrap_or(0);
        self.log.push(('r', offset, v));
        Ok(v)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.log.push(('w', offset, value));
        Ok(())
    }
}

#[test]
fn acr_prepare_matches_the_acr_app_sequence() {
    // Reads: 8 FBIF field read-modify-writes (register starts at 0 and reads
    // back each written value), the SCTL readback (bit 14 set), HWCFG, and
    // the 0x174 readback.
    let mut bus = Bus {
        reads: [
            0, 1, 17, 273, 4369, 69905, 1_118_481, 17_895_697, 0x4000, 0x400d_40c0, 0x009f_009f,
        ]
        .into(),
        ..Default::default()
    };
    acr_prepare(&mut bus).unwrap();
    let mut want = Vec::new();
    let mut fbif = 0u32;
    for field in 0..8u32 {
        want.push(('r', 0x10ae6c, fbif));
        fbif |= 1 << (field * 4);
        want.push(('w', 0x10ae6c, fbif));
    }
    for (register, value) in [
        (0x10a298, 0x47),
        (0x10a240, 0x4000),
        (0x10a100, 0),
        (0x10a280, 0x47),
        (0x10a284, 0x47),
        (0x10a288, 0x47),
        (0x10a28c, 0x47),
        (0x10a290, 0x77),
        (0x10a294, 0x77),
        (0x10ae70, 0x47),
        (0x10a240, 0x7021),
    ] {
        want.push(('w', register, value));
    }
    want.push(('r', 0x10a240, 0x4000));
    want.push(('r', 0x10a108, 0x400d_40c0));
    want.push(('w', 0x10a174, 0x009f_009f));
    want.push(('r', 0x10a174, 0x009f_009f));
    want.push(('w', 0x10a100, 0x40));
    want.push(('w', 0x10a260, 0x1ff));
    want.push(('w', 0x10a280, 0x47));
    want.push(('w', 0x10a284, 0x47));
    assert_eq!(bus.log, want);
}

#[test]
fn acr_prepare_stops_when_sctl_bit_14_stays_clear() {
    let mut bus = Bus {
        reads: [0, 0, 0, 0, 0, 0, 0, 0, 0x3021].into(),
        ..Default::default()
    };
    assert_eq!(acr_prepare(&mut bus), Err(NvStatus(8)));
    // 8 field RMWs + 11 writes + the failed readback; nothing after.
    assert_eq!(bus.log.len(), 8 * 2 + 11 + 1);
    assert_eq!(bus.log.last(), Some(&('r', 0x10a240, 0x3021)));
}

#[test]
fn acr_prepare_rewrites_284_on_174_readback_mismatch() {
    let mut bus = Bus {
        reads: [0, 0, 0, 0, 0, 0, 0, 0, 0x4000, 0x400d_40c0, 0].into(),
        ..Default::default()
    };
    acr_prepare(&mut bus).unwrap();
    let at = bus.log.iter().position(|e| *e == ('r', 0x10a174, 0)).unwrap();
    assert_eq!(bus.log[at + 1], ('w', 0x10a284, 0x77));
    assert_eq!(bus.log[at + 2], ('w', 0x10a100, 0x40));
}

#[test]
fn engine_enabled_is_pmc_bit_13() {
    let mut bus = Bus {
        reads: [0x2000, 0xffff_dfff].into(),
        ..Default::default()
    };
    assert!(engine_enabled(&mut bus).unwrap());
    assert!(!engine_enabled(&mut bus).unwrap());
}

#[test]
fn set_engine_branches_match_nv052193rm() {
    let mut bus = Bus {
        reads: [0x1100, 0x3100].into(),
        ..Default::default()
    };
    set_engine(&mut bus, true, false).unwrap();
    assert_eq!(
        bus.log,
        [
            ('r', 0x200, 0x1100),
            ('w', 0x200, 0x3100),
            ('r', 0x200, 0x3100)
        ]
    );

    let mut bus = Bus {
        reads: [0x3100, 0x1100].into(),
        ..Default::default()
    };
    set_engine(&mut bus, false, false).unwrap();
    assert_eq!(
        bus.log,
        [
            ('r', 0x200, 0x3100),
            ('w', 0x200, 0x1100),
            ('r', 0x200, 0x1100)
        ]
    );

    // Light-secure managed: PMC is only read.
    let mut bus = Bus {
        reads: [0x3100].into(),
        ..Default::default()
    };
    set_engine(&mut bus, false, true).unwrap();
    assert_eq!(bus.log, [('r', 0x200, 0x3100)]);
}

#[test]
fn dma_base_is_address_bits_39_8() {
    let mut bus = Bus::default();
    set_dma_base(&mut bus, 0x5_9804_a200).unwrap();
    assert_eq!(bus.log, [('w', 0x10a110, 0x0598_04a2)]);
}

#[test]
fn bind_wait_answers_states_and_stops_on_bit_1() {
    // Pass 1: state 2 (ack 1); pass 2: state 5 (ack 2); pass 3: bit 1 set.
    let mut bus = Bus {
        reads: [0x2000, 0x5000, 0x0002].into(),
        ..Default::default()
    };
    let mut pauses = 0;
    let status = bind_wait(&mut bus, || false, || pauses += 1).unwrap();
    assert_eq!(status, NvStatus::OK);
    assert_eq!(pauses, 3);
    assert_eq!(
        bus.log,
        [
            ('w', 0x10a200, 0x30e),
            ('r', 0x10a20c, 0x2000),
            ('w', 0x10a058, 1),
            ('w', 0x10a200, 0x30e),
            ('r', 0x10a20c, 0x5000),
            ('w', 0x10a058, 2),
            ('w', 0x10a200, 0x30e),
            ('r', 0x10a20c, 0x0002),
        ]
    );
}

#[test]
fn bind_wait_times_out_before_pausing() {
    let mut bus = Bus {
        reads: [0x0002].into(),
        ..Default::default()
    };
    let mut pauses = 0;
    assert_eq!(
        bind_wait(&mut bus, || true, || pauses += 1).unwrap(),
        TIMEOUT
    );
    assert_eq!(pauses, 0);
}

/// The ACR requests the PMU RTOS needs to start FECS and GPCCS, sent on the GM200 DMEM
/// route: `pmu_fbq::region_request` and `pmu_fbq::bootstrap_request` staged in command
/// memory, then a 12-byte descriptor on the low-priority command queue (logical 1, physical
/// 1), whose head is 0x10a4a4 on a GM200 (`_nv052160rm`), not 0x10a804.
#[test]
fn acr_requests_reach_the_gm200_low_priority_queue() {
    use crate::gpu::{
        pmu_command_memory::CommandMemory,
        pmu_fbq::{bootstrap_request, region_request, UNIT_ACR},
        pmu_init::{Init, Queue},
        pmu_queue::Publisher,
        pmu_sequence::{Request, Sequences},
    };
    struct Dmem {
        head: u32,
        writes: Vec<(u32, u32)>,
    }
    impl RegisterIo for Dmem {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                0x10a4a4 => Ok(self.head),
                0x10a4b4 => Ok(0x100),
                0x10a268 => Ok(0xff),
                0x10a1c0 => Ok(0),
                _ => panic!("unexpected read {offset:#x}"),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert!(
                matches!(offset, 0x10a1c0 | 0x10a1c4 | 0x10a4a4),
                "unexpected write {offset:#x}"
            );
            if offset == 0x10a4a4 {
                self.head = value;
            }
            self.writes.push((offset, value));
            Ok(())
        }
    }
    let queue = |index, physical_index, offset| Queue {
        index,
        physical_index,
        offset,
        bytes: 0x80,
    };
    let mut init = Init {
        queues: [queue(0, 0, 0x80), queue(1, 1, 0x100), queue(2, 0, 0x180)],
        command_memory: CommandMemory::new(0x400, 0x1000).unwrap(),
        falcon_value: 0,
        timer_config: None,
    };
    let mut io = Dmem {
        head: 0x100,
        writes: Vec::new(),
    };
    let mut publisher = Publisher::new(QUEUES);
    let mut sequences = Sequences::default();
    let region = region_request(1, 0);
    let fecs = bootstrap_request(2, true);
    let gpccs = bootstrap_request(3, true);
    let mut heads = Vec::new();
    for payload in [&region[..], &fecs[..], &gpccs[..]] {
        let submitted = sequences
            .submit(
                &mut init,
                &mut publisher,
                &mut io,
                Request {
                    queue: 1,
                    payload,
                    output_bytes: 0x18,
                },
            )
            .unwrap();
        heads.push(io.head);
        // The descriptor names the ACR unit and points at the staged request.
        let descriptor: Vec<u32> = io
            .writes
            .iter()
            .rev()
            .skip(1)
            .take(3)
            .map(|w| w.1)
            .collect();
        assert_eq!(descriptor[2] & 0xff, u32::from(UNIT_ACR));
        assert_eq!(descriptor[0], submitted.offset);
    }
    assert_eq!(heads, [0x10c, 0x118, 0x124]);
    assert!(io.writes.iter().all(|w| w.0 != 0x10a804));
}
