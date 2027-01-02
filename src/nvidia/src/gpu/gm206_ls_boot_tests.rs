extern crate std;

use super::*;
use crate::gpu::pmu_surface_size;
use std::collections::VecDeque;

const FECS_CPUCTL: u32 = FECS_FALCON_BASE + FALCON_CPUCTL;
const GPCCS_CPUCTL: u32 = GPCCS_FALCON_BASE + FALCON_CPUCTL;
const FECS_DMACTL: u32 = FECS_FALCON_BASE + 0x10c;
const GPCCS_DMACTL: u32 = GPCCS_FALCON_BASE + 0x10c;
const FECS_SCTL: u32 = FECS_FALCON_BASE + FALCON_SCTL_OFF;
const GPCCS_SCTL: u32 = GPCCS_FALCON_BASE + FALCON_SCTL_OFF;
const PMU_SCTL: u32 = PMU_BASE + FALCON_SCTL_OFF;
const DMEMC: u32 = PMU_BASE + 0x1c0;
const DMEMD: u32 = PMU_BASE + 0x1c4;
const DMEM_BOUNDARY: u32 = PMU_BASE + 0x268;
const MSGQ_HEAD: u32 = 0x10_a4c8;
const MSGQ_TAIL: u32 = 0x10_a4cc;
const HPQ_HEAD: u32 = GM200_QUEUES.head;
const LPQ_HEAD: u32 = GM200_QUEUES.head + 4;
const LPQ_TAIL: u32 = GM200_QUEUES.tail + 4;
const TEST_INST: u64 = 0xf820_0000;
const TEST_DMEM: usize = 0xa000;

struct MockGpu {
    dmem: std::vec::Vec<u8>,
    dmem_ptr: usize,
    dmem_auto: bool,
    pmu_sctl: u32,
    pmu_cpuctl: u32,
    pmu_mb0: u32,
    fecs_sctl: u32,
    gpccs_sctl: u32,
    fecs_mb0: u32,
    fecs_ctx_answers: VecDeque<u32>,
    pmc_enable: u32,
    msgq_head: u32,
    msgq_tail: u32,
    lpq_head: u32,
    lpq_tail: u32,
    msgq_offset: u32,
    pool_offset: u32,
    rpcs_seen: std::vec::Vec<[u8; 24]>,
    rpc_status_bytes: VecDeque<u8>,
    halt_on_start: bool,
    halt_mb0: u32,
    pmu_resets: u32,
    boundary_reads: u32,
    graphics_dma: u32,
    pmu_dmactl: u32,
    transfers: [u32; 5],
}

impl MockGpu {
    fn new() -> Self {
        let mut gpu = Self {
            dmem: std::vec![0u8; TEST_DMEM],
            dmem_ptr: 0,
            dmem_auto: false,
            pmu_sctl: 0x7021,
            pmu_cpuctl: 0x50,
            pmu_mb0: 0,
            fecs_sctl: 0x7021,
            gpccs_sctl: 0x7021,
            fecs_mb0: 0,
            fecs_ctx_answers: VecDeque::from([0x1, 0x0b_0f00, 0x00_2000, 0x00_4000]),
            pmc_enable: 0x0000_3000,
            msgq_head: 0x200,
            msgq_tail: 0x200,
            lpq_head: 0x100,
            lpq_tail: 0x100,
            msgq_offset: 0x200,
            pool_offset: 0x400,
            rpcs_seen: std::vec::Vec::new(),
            rpc_status_bytes: VecDeque::from([0, 0, 0]),
            halt_on_start: false,
            halt_mb0: 0xbad1,
            pmu_resets: 0,
            boundary_reads: 0,
            graphics_dma: 0,
            pmu_dmactl: 0,
            transfers: TRANSFERS,
        };
        // Pre-populate INIT frame at msgq_offset (0x200).
        gpu.write_init_frame();
        gpu
    }

    fn write_init_frame(&mut self) {
        let base = self.msgq_offset as usize;
        // 4-byte header + 0x24-byte payload = 0x28 bytes
        let frame_len = 0x28usize;
        self.dmem[base] = 0x0f; // UNIT_INIT
        self.dmem[base + 1] = frame_len as u8;
        self.dmem[base + 2] = 0;
        self.dmem[base + 3] = 0;
        let p = base + 4;
        // payload[2] == 0, payload[0x22] == 0 (status ok)
        // queue lengths: HPQ=0x80, LPQ=0x80, MSGQ=0x100
        self.dmem[p + 0x10..p + 0x12].copy_from_slice(&0x80u16.to_le_bytes());
        self.dmem[p + 0x12..p + 0x14].copy_from_slice(&0x80u16.to_le_bytes());
        self.dmem[p + 0x14..p + 0x16].copy_from_slice(&0x100u16.to_le_bytes());
        // queue base offset = 0x80 (HPQ 0x80..0x100, LPQ 0x100..0x180, MSGQ 0x180..0x280)
        self.dmem[p + 0x18..p + 0x1a].copy_from_slice(&0x80u16.to_le_bytes());
        // pool offset = 0x400, pool bytes = 0x800
        self.dmem[p + 0x1c..p + 0x1e].copy_from_slice(&(self.pool_offset as u16).to_le_bytes());
        self.dmem[p + 0x1e..p + 0x20].copy_from_slice(&0x800u16.to_le_bytes());
        self.dmem[p + 0x20..p + 0x22].copy_from_slice(&0x1234u16.to_le_bytes());
    }

    fn process_lpq_write(&mut self, new_head: u32) {
        let off = self.lpq_head as usize;
        self.lpq_head = new_head;
        let seq = self.dmem[off + 3];
        let cmd_off = u32::from_le_bytes([
            self.dmem[off + 8],
            self.dmem[off + 9],
            self.dmem[off + 10],
            self.dmem[off + 11],
        ]) as usize;
        let mut req = [0u8; 24];
        req.copy_from_slice(&self.dmem[cmd_off..cmd_off + 24]);
        self.rpcs_seen.push(req);
        let fw_status = self.rpc_status_bytes.pop_front().unwrap_or(0);
        // Write reply status byte at cmd_off + 5
        self.dmem[cmd_off + 5] = fw_status;
        // Post command reply message to MSGQ
        let m = self.msgq_head as usize;
        let reply_len = 24usize;
        self.dmem[m..m + reply_len].fill(0);
        self.dmem[m] = 0x0a; // UNIT_ACR
        self.dmem[m + 1] = reply_len as u8;
        self.dmem[m + 5] = 0x0f; // classify: [0xf, 4]
        self.dmem[m + 6] = 0x04;
        self.dmem[m + 20] = seq;
        self.dmem[m + 21] = 0; // full reply
        self.msgq_head = m as u32 + reply_len as u32;
        self.lpq_tail = self.lpq_head;
    }
}

impl RegisterIo for MockGpu {
    fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
        Ok(match reg {
            PMU_SCTL => self.pmu_sctl,
            CPUCTL => self.pmu_cpuctl,
            INSTANCE => instance_word(TEST_INST),
            TRANSFER_INDEX..=0x0010_ae10 => self.transfers[((reg - TRANSFER_INDEX) / 4) as usize],
            CLOCK_MUX => 0, // input 8 -> fixed 27000 kHz source
            DISPLAY_FUSE => 0,
            HWCFG => 0x400d_40c0, // dmem = 0xa000
            DMEM_BOUNDARY => {
                self.boundary_reads += 1;
                0
            }
            DMEMD => {
                let word = u32::from_le_bytes(
                    self.dmem[self.dmem_ptr..self.dmem_ptr + 4]
                        .try_into()
                        .unwrap(),
                );
                if self.dmem_auto {
                    self.dmem_ptr += 4;
                }
                word
            }
            MAILBOX0 => self.pmu_mb0,
            IRQSTAT => u32::from(self.msgq_head != self.msgq_tail) * BIT_MESSAGE,
            ITFEN => 1,
            NV_PMC_ENABLE => self.pmc_enable,
            DMACTL => self.pmu_dmactl,
            FECS_DMACTL | GPCCS_DMACTL => self.graphics_dma,
            BOOT0 => 0x1260_00a1,
            MSGQ_HEAD => self.msgq_head,
            MSGQ_TAIL => self.msgq_tail,
            HPQ_HEAD => 0x80,
            LPQ_HEAD => self.lpq_head,
            LPQ_TAIL => self.lpq_tail,
            FECS_SCTL => self.fecs_sctl,
            GPCCS_SCTL => self.gpccs_sctl,
            FECS_CPUCTL | GPCCS_CPUCTL => 0x00,
            FECS_MAILBOX0 => self.fecs_mb0,
            _ => 0,
        })
    }

    fn write32(&mut self, reg: u32, val: u32) -> Result<(), NvStatus> {
        match reg {
            DMEMC => {
                assert_eq!(val & (1 << 28), 0, "GM206 must use plain DMEM port");
                self.dmem_ptr = (val & 0xfffc) as usize;
                self.dmem_auto = (val & ((1 << 24) | (1 << 25))) != 0;
            }
            DMEMD => {
                self.dmem[self.dmem_ptr..self.dmem_ptr + 4].copy_from_slice(&val.to_le_bytes());
                if self.dmem_auto {
                    self.dmem_ptr += 4;
                }
            }
            CPUCTL | 0x0010_a130 if (val & 2) != 0 => {
                if self.halt_on_start {
                    self.pmu_cpuctl = HALTED;
                    self.pmu_mb0 = self.halt_mb0;
                } else {
                    self.pmu_cpuctl = 0;
                    self.msgq_head = self.msgq_offset + 0x28;
                }
            }
            MSGQ_TAIL => {
                self.msgq_tail = val;
            }
            LPQ_HEAD => {
                self.process_lpq_write(val);
            }
            NV_PMC_ENABLE => {
                if (self.pmc_enable & NV_PMC_ENABLE_PMU_BIT) != 0
                    && (val & NV_PMC_ENABLE_PMU_BIT) == 0
                {
                    self.pmu_resets += 1;
                }
                self.pmc_enable = val;
            }
            FECS_MAILBOX0 => {
                self.fecs_mb0 = val;
            }
            0x0040_9504 => {
                // FECS method push: populate mailbox for ready / size queries.
                if let Some(ans) = self.fecs_ctx_answers.pop_front() {
                    if val != FECS_METHOD_WATCHDOG {
                        self.fecs_mb0 = ans;
                    } else {
                        self.fecs_ctx_answers.push_front(ans);
                    }
                }
            }
            FECS_CPUCTL if (val & 2) != 0 => {
                if let Some(ans) = self.fecs_ctx_answers.pop_front() {
                    self.fecs_mb0 = ans;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn new_state() -> std::boxed::Box<State> {
    let mut state = std::boxed::Box::new(State {
        sequences: Sequences::default(),
        scratch: [0u8; pmu_init::MAX_FRAME],
        reply: [0u8; REPLY_BYTES],
    });
    reset_state(&mut state);
    state
}

#[test]
fn super_surface_constant_matches_pmu_surface_size() {
    assert_eq!(
        u64::from(GM206_SUPER_SURFACE_BYTES),
        pmu_surface_size::super_surface(0x1c, || panic!("unused on GM206")).bytes
    );
    const { assert!(GM206_SURFACE_MAPPED_PAGES * 0x1000 >= GM206_SURFACE_ZERO_BYTES) };
    const { assert!(GM206_SURFACE_ZERO_BYTES >= GM206_SUPER_SURFACE_BYTES as u64) };
}

#[test]
fn happy_path_uses_plain_dmem_and_resets_pmu() {
    let mut gpu = MockGpu::new();
    let mut state = new_state();
    let mut waited = 0u32;
    let notes = bootstrap_fecs_gpccs(&mut gpu, TEST_INST, 0x5e00, &mut state, &mut |us| {
        waited += us;
    })
    .expect("bootstrap must succeed");
    assert_eq!(gpu.boundary_reads, 0, "DMEM_BOUNDARY must never be read");
    assert_eq!(gpu.pmu_resets, 1, "PMU must be reset after LS verify");
    assert_eq!(notes.clock_khz, 27_000);
    assert_eq!(notes.falcon_value, 0x1234);
    assert_eq!(notes.fecs_sctl & 3, LIGHT_SECURE);
    assert_eq!(notes.gpccs_sctl & 3, LIGHT_SECURE);
    assert_eq!(notes.main_ctx, 0x0b_0f00);
    assert_eq!(notes.zcull_ctx, 0x00_2000);
    assert_eq!(notes.pm_ctx, 0x00_4000);
    assert_eq!(gpu.rpcs_seen.len(), 3);
    // Region(1, 0), Bootstrap(FECS=2, true), Bootstrap(GPCCS=3, true)
    assert_eq!(
        (
            gpu.rpcs_seen[0][1],
            gpu.rpcs_seen[0][2],
            gpu.rpcs_seen[0][4]
        ),
        (0x0a, 0, 0x1b)
    );
    assert_eq!(gpu.rpcs_seen[1][2], 2);
    assert_eq!(
        u32::from_le_bytes(gpu.rpcs_seen[1][0x10..0x14].try_into().unwrap()),
        FALCON_FECS
    );
    assert_eq!(gpu.rpcs_seen[2][2], 2);
    assert_eq!(
        u32::from_le_bytes(gpu.rpcs_seen[2][0x10..0x14].try_into().unwrap()),
        FALCON_GPCCS
    );
    // Verify arguments written at dmem_bytes - 0x30 (0x9fd0)
    let args = &gpu.dmem[0x9fd0..0xa000];
    assert_eq!(
        u32::from_le_bytes(args[0..4].try_into().unwrap()),
        27_000_000
    );
    assert_eq!(
        u64::from_le_bytes(args[0x1c..0x24].try_into().unwrap()),
        GM206_SURFACE_VA
    );
    assert_eq!(
        u32::from_le_bytes(args[0x24..0x28].try_into().unwrap()),
        (DMA_INDEX_VIRTUAL << 29) | GM206_SUPER_SURFACE_BYTES
    );
    assert_eq!(u32::from_le_bytes(args[0x28..0x2c].try_into().unwrap()), 4);
    let _ = waited;
}

#[test]
fn bind_and_reset_tell_timeouts_from_register_faults() {
    // The debug register never shows the bound state.
    let err = rebind_pmu_inst(&mut MockGpu::new(), TEST_INST, &mut |_| {})
        .expect_err("bind must time out");
    assert!(err.is_wait_timeout(), "{err:?}");

    let mut gpu = MockGpu::new();
    gpu.pmu_dmactl = FALCON_DMACTL_SCRUBBING;
    let err = reset_pmu(&mut gpu, &mut |_| {}).expect_err("must time out");
    assert!(err.is_wait_timeout(), "{err:?}");

    let mut gpu = MockGpu::new();
    gpu.pmc_enable = u32::MAX;
    let err = reset_pmu(&mut gpu, &mut |_| {}).expect_err("must fail");
    assert!(!err.is_wait_timeout(), "{err:?}");
}

#[test]
fn rejects_non_ls_handover_without_starting_pmu() {
    let mut gpu = MockGpu::new();
    gpu.pmu_sctl = 0x7020; // NS mode
    let mut state = new_state();
    let err = bootstrap_fecs_gpccs(&mut gpu, TEST_INST, 0x5e00, &mut state, &mut |_| {})
        .expect_err("must reject NS handover");
    assert_eq!(err.stage, Stage::Handover);
    assert_eq!(gpu.pmu_resets, 0);
}

#[test]
fn graphics_scrub_rejects_busy_and_fault_words() {
    for word in [FALCON_DMACTL_SCRUBBING, 0xbadf_1100] {
        let mut gpu = MockGpu::new();
        gpu.graphics_dma = word;
        let mut waited = 0;
        assert!(wait_graphics_scrub(&mut gpu, true, &mut |us| waited += us).is_err());
        assert_eq!(waited, SCRUB_ITERS);
    }
}

#[test]
fn reset_failure_overrides_bootstrap_failure() {
    let mut gpu = MockGpu::new();
    gpu.halt_on_start = true;
    gpu.pmu_dmactl = FALCON_DMACTL_SCRUBBING;
    let err = bootstrap_fecs_gpccs(&mut gpu, TEST_INST, 0x5e00, &mut new_state(), &mut |_| {})
        .unwrap_err();
    assert_eq!(err.stage, Stage::ResetPmu);
    assert!(err.is_wait_timeout());
    assert_eq!(gpu.pmu_resets, 1);
}

#[test]
fn pmu_halt_during_init_wait_resets_pmu() {
    let mut gpu = MockGpu::new();
    gpu.halt_on_start = true;
    gpu.halt_mb0 = 0x0042;
    let mut state = new_state();
    let err = bootstrap_fecs_gpccs(&mut gpu, TEST_INST, 0x5e00, &mut state, &mut |_| {})
        .expect_err("must report halt");
    assert_eq!(err.stage, Stage::WaitInit);
    assert_eq!(err.detail, 0x00d0_0042);
    assert_eq!(gpu.pmu_resets, 1);
}

#[test]
fn nonzero_rpc_status_resets_pmu_and_fails() {
    let mut gpu = MockGpu::new();
    gpu.rpc_status_bytes = VecDeque::from([0, 0x05, 0]);
    let mut state = new_state();
    let err = bootstrap_fecs_gpccs(&mut gpu, TEST_INST, 0x5e00, &mut state, &mut |_| {})
        .expect_err("must fail on FECS bootstrap error");
    assert_eq!(err.stage, Stage::BootstrapFecs);
    assert_eq!(err.detail, 0x00f0_0005);
    assert_eq!(gpu.pmu_resets, 1);
}

#[test]
fn rejects_non_ls_fecs_after_bootstrap_and_resets_pmu() {
    let mut gpu = MockGpu::new();
    gpu.fecs_sctl = 0;
    let mut state = new_state();
    let err = bootstrap_fecs_gpccs(&mut gpu, TEST_INST, 0x5e00, &mut state, &mut |_| {})
        .expect_err("must reject NS FECS");
    assert_eq!(err.stage, Stage::VerifyLs);
    assert_eq!(gpu.pmu_resets, 1);
}
