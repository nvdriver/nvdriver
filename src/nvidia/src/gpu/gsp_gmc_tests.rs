//! Replays `tools/oracle_gmcapi_615.py` on the GMCAPI functions of `gsp_gmc.rs` and compares the log with NVIDIA's
//! compiled 615.71.09 `gmcapiDispatch`, `gpuSendGmcRpc_KERNEL` and `_kgspRpcDrainOneEvent`
//! (`gsp_615_gmc_vectors.rs`).
extern crate std;

use super::*;
use crate::gpu::gsp_rpc::{
    GmcApiHeader, GMCAPI_HEADER_BYTES, GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE,
};
use crate::profile::gmc_keys::gmcapi::FLAGS_FIRE_AND_FORGET;
use std::format;
use std::string::String;
use std::vec::Vec;

#[allow(dead_code)]
pub(super) enum GmcStep {
    Event {
        command: u32,
        size: usize,
    },
    Request {
        command: u32,
        sequence: u32,
        size: u32,
        max_response: u32,
        status: u32,
        answer_size: u32,
    },
    Drain {
        nvdm_type: u8,
        word: u32,
        sequence: u32,
        expected_func: u32,
        expected_sequence: u32,
    },
}

mod vectors {
    use super::GmcStep;
    include!("../profile/v615_71_09/vectors/gmcapi.rs");
}

const NV_WARN_MORE_PROCESSING_REQUIRED: u32 = 0x10005;

fn fnv(b: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &x in b {
        h ^= u64::from(x);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// `gmcapiCommand(pGpu, command, data, size, NULL, NULL)` as the reference harness logs it.
fn event(log: &mut Vec<String>, command: u32, data: &[u8]) -> u32 {
    match check_gmc_event(command, data) {
        Ok(GmcEvent::ExecHsBinary(_)) | Ok(GmcEvent::Kernel(_)) => {
            log.push(format!("H {command} {}", data.len()));
            0
        }
        Ok(GmcEvent::Physical(e)) => {
            let sync = u32::from(e.flags & FLAGS_FIRE_AND_FORGET == 0);
            log.push(format!("RPC {command} {} {sync}", data.len()));
            0
        }
        Err(s) => {
            if s == gmc::err_internal_rm_error() {
                log.push(String::from("ASSERT"));
            }
            s
        }
    }
}

#[test]
fn gmcapi_matches_reference_trace() {
    let mut data = std::vec![0u8; 0x10000];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i as u32).wrapping_mul(13).wrapping_add(5) as u8;
    }
    let mut buf = std::vec![0u8; 0x10000];
    let mut log: Vec<String> = Vec::new();
    for step in vectors::SCRIPT {
        match *step {
            GmcStep::Event { command, size } => replay_event(&mut log, &data, command, size),
            GmcStep::Request {
                command,
                sequence,
                size,
                max_response,
                status,
                answer_size,
            } => replay_request(
                &mut log,
                &mut buf,
                &data,
                command,
                sequence,
                size,
                max_response,
                status,
                answer_size,
                false,
            ),
            GmcStep::Drain {
                nvdm_type,
                word,
                sequence,
                expected_func,
                expected_sequence,
            } => replay_drain(
                &mut log,
                &mut buf,
                nvdm_type,
                word,
                sequence,
                expected_func,
                expected_sequence,
            ),
        }
    }
    assert_eq!(log.len(), vectors::TRACE.len(), "trace length");
    for (i, (got, want)) in log.iter().zip(vectors::TRACE.iter()).enumerate() {
        assert_eq!(got, want, "trace line {i}");
    }
}

/// One `GmcStep::Event` as the reference harness logs it.
fn replay_event(log: &mut Vec<String>, data: &[u8], command: u32, size: usize) {
    log.push(format!("event {command:#x} {size}"));
    let r = event(log, command, &data[..size]);
    log.push(format!("-> {r}"));
}

/// One `GmcStep::Drain` (`_kgspRpcDrainOneEvent` on a record of `nvdm_type`) as the reference harness logs it.
fn replay_drain(
    log: &mut Vec<String>,
    buf: &mut [u8],
    nvdm_type: u8,
    word: u32,
    sequence: u32,
    expected_func: u32,
    expected_sequence: u32,
) {
    log.push(format!(
        "drain {nvdm_type:#x} {word:#x} {sequence} {expected_func:#x} {expected_sequence}"
    ));
    buf[..64].fill(0);
    if nvdm_type == crate::gpu::gsp_rpc::NVDM_TYPE_RM_RPC {
        buf[12..16].copy_from_slice(&word.to_le_bytes());
        buf[24..28].copy_from_slice(&sequence.to_le_bytes());
    } else {
        buf[0..4].copy_from_slice(&word.to_le_bytes());
        buf[4..8].copy_from_slice(&24u32.to_le_bytes());
        buf[8..16].copy_from_slice(&u64::from(sequence).to_le_bytes());
    }
    let r = match classify_status_record(nvdm_type, buf, expected_func, expected_sequence) {
        StatusRecord::Awaited => {
            if nvdm_type == crate::gpu::gsp_rpc::NVDM_TYPE_GMCAPI
                && word & GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE == 0
            {
                log.push(String::from("ASSERT")); // NV_ASSERT(command & ..._RESPONSE)
            }
            NV_WARN_MORE_PROCESSING_REQUIRED
        }
        StatusRecord::RpcEvent { function, sequence } => {
            log.push(format!("EV {function} {sequence}"));
            0
        }
        StatusRecord::GmcEvent { command, size } => {
            let payload = buf[GMCAPI_HEADER_BYTES..GMCAPI_HEADER_BYTES + size as usize].to_vec();
            event(log, command, &payload);
            0 // a failed event is only logged
        }
        StatusRecord::OversizedGmcEvent { .. } | StatusRecord::Ignored => 0,
    };
    log.push(format!("-> {r}"));
}

/// One `GmcStep::Request` (`gpuSendGmcRpc_KERNEL`), in either the 615 (`GMCAPI_HEADER`: 4-field `->`) or 620+
/// (`GMCAPI_CONTEXT`: 5-field `->`) oracle log shape.
#[allow(clippy::too_many_arguments)]
fn replay_request(
    log: &mut Vec<String>,
    buf: &mut [u8],
    data: &[u8],
    command: u32,
    sequence: u32,
    size: u32,
    max_response: u32,
    status: u32,
    answer_size: u32,
    ctx_shape: bool,
) {
    log.push(format!("request {command:#x} {sequence} {size}"));
    // the caller places the request data behind the header (`portMemCopy(pRpcHdr->data, ...)`)
    let n = (size as usize).min(buf.len() - GMCAPI_HEADER_BYTES);
    buf[GMCAPI_HEADER_BYTES..GMCAPI_HEADER_BYTES + n].copy_from_slice(&data[..n]);
    match stage_gmc_request(buf, command, sequence, size, max_response) {
        Err(s) => {
            log.push(String::from("ASSERT"));
            if ctx_shape {
                log.push(format!("-> {s} 0 0 0 0"));
            } else {
                log.push(format!("-> {s} {max_response} {size} 0"));
            }
        }
        Ok(len) => {
            log.push(format!("SEND 38 {len} 1 {}", fnv(&buf[..len as usize])));
            // GSP-RM's answer, as the fake kgspSendRpc writes it
            GmcApiHeader::response(command, answer_size, u64::from(sequence), status)
                .encode(buf)
                .unwrap();
            match finish_gmc_response(buf, max_response) {
                Err(s) => {
                    log.push(String::from("ASSERT"));
                    if ctx_shape {
                        log.push(format!("-> {s} 0 {status} {answer_size} {sequence}"));
                    } else {
                        log.push(format!("-> {s} {max_response} {size} {sequence}"));
                    }
                }
                Ok((st, sz)) => {
                    assert_eq!(st, status);
                    assert_eq!(sz, if status == 0 { answer_size } else { 0 });
                    if ctx_shape {
                        log.push(format!("-> {st} {sz} {status} {answer_size} {sequence}"));
                    } else {
                        log.push(format!("-> 0 {st} {answer_size} {sequence}"));
                    }
                }
            }
        }
    }
}

/// Every step (events, requests and drains) of every profile's `vectors/gmcapi.rs`, replayed under that profile
/// (its GMCAPI table, NVKV keys and queue/RPC limits).
#[test]
fn gmcapi_events_and_drains_match_every_profile() {
    macro_rules! gmcapi_vectors {
        ($($m:ident),*) => {
            $(mod $m {
                use super::GmcStep;
                include!(concat!("../profile/", stringify!($m), "/vectors/gmcapi.rs"));
            })*
            const GMCAPI_PROFILES: &[(&crate::profile::DriverProfile, &[GmcStep], &[&str])] =
                &[$((&crate::profile::$m::PROFILE, $m::SCRIPT, $m::TRACE)),*];
        };
    }
    crate::profile::with_profiles!(gmcapi_vectors);
    let mut data = std::vec![0u8; 0x10000];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i as u32).wrapping_mul(13).wrapping_add(5) as u8;
    }
    let mut buf = std::vec![0u8; 0x10000];
    for &(profile, script, trace) in GMCAPI_PROFILES {
        crate::profile::set_thread_override(Some(Some(profile)));
        // the trace split per step: each step's lines start with its own "event" / "request" / "drain" line
        let mut segments: Vec<Vec<&str>> = Vec::new();
        for &line in trace {
            if line.starts_with("event ")
                || line.starts_with("request ")
                || line.starts_with("drain ")
            {
                segments.push(Vec::new());
            }
            segments
                .last_mut()
                .expect("trace starts with a step")
                .push(line);
        }
        assert_eq!(segments.len(), script.len(), "{}: steps", profile.version);
        for (i, (step, want)) in script.iter().zip(segments.iter()).enumerate() {
            let mut log: Vec<String> = Vec::new();
            match *step {
                GmcStep::Event { command, size } => replay_event(&mut log, &data, command, size),
                GmcStep::Drain {
                    nvdm_type,
                    word,
                    sequence,
                    expected_func,
                    expected_sequence,
                } => replay_drain(
                    &mut log,
                    &mut buf,
                    nvdm_type,
                    word,
                    sequence,
                    expected_func,
                    expected_sequence,
                ),
                GmcStep::Request {
                    command,
                    sequence,
                    size,
                    max_response,
                    status,
                    answer_size,
                } => {
                    // 615 logs 4 words after "->", 620+ (`GMCAPI_CONTEXT`) logs 5
                    let ctx_shape = want
                        .last()
                        .is_some_and(|l| l.split_whitespace().count() == 6);
                    replay_request(
                        &mut log,
                        &mut buf,
                        &data,
                        command,
                        sequence,
                        size,
                        max_response,
                        status,
                        answer_size,
                        ctx_shape,
                    );
                }
            }
            assert_eq!(log, *want, "{}: step {i}", profile.version);
        }
    }
    crate::profile::set_thread_override(None);
}

#[test]
fn hs_binary_params_decode() {
    let mut b = std::vec![0u8; hs_params::bytes()];
    for (i, x) in b.iter_mut().enumerate() {
        *x = i as u8;
    }
    let p = HsBinaryParams::decode(&b).unwrap();
    assert_eq!(p.imem_phys_addr, 0x0706_0504_0302_0100);
    assert_eq!(p.dmem_phys_addr, 0x0f0e_0d0c_0b0a_0908);
    assert_eq!(p.ucode_imem_va, 0x2322_2120);
    assert_eq!(p.ucode_id, 0x4342_4140);
    assert_eq!(HsBinaryParams::decode(&b[..79]), None);
}

mod hs_vectors {
    include!("../profile/v615_71_09/vectors/hs_binary.rs");
}

/// The reference harness's register file, DMA queue pattern and composite steps.
struct HsLog {
    regs: Vec<u32>,
    mode: &'static str,
    dma_reads: u32,
    fail: &'static str,
    log: Vec<String>,
}

impl HsLog {
    fn op(&mut self, name: &str) -> core::result::Result<(), u32> {
        self.log.push(String::from(name));
        if self.fail == name {
            Err(0x65) // NV_ERR_TIMEOUT
        } else {
            Ok(())
        }
    }
}

impl HsFalconIo for HsLog {
    fn rd(&mut self, a: u32) -> u32 {
        let mut v = self.regs[((a - 0x110000) / 4) as usize];
        if a == hs_regs::DMATRFCMD {
            self.dma_reads += 1;
            v = match self.mode {
                "idle" => 2,
                "busy2" if self.dma_reads.is_multiple_of(3) => 2,
                "busy2" => 1,
                _ => 1,
            };
        }
        self.log.push(format!("R {a} {v}"));
        v
    }
    fn wr(&mut self, a: u32, v: u32) {
        self.log.push(format!("W {a} {v}"));
        self.regs[((a - 0x110000) / 4) as usize] = v;
    }
    fn poll(&mut self, addr: u32, mask: u32, value: u32) -> core::result::Result<(), u32> {
        for _ in 0..3 {
            if self.rd(addr) & mask == value {
                return Ok(());
            }
        }
        Err(0x65)
    }
    fn wait_processor_suspend(&mut self) -> core::result::Result<(), u32> {
        self.op("SUSPEND")
    }
    fn falcon_reset(&mut self) -> core::result::Result<(), u32> {
        self.op("RESET")
    }
    fn start_cpu(&mut self) {
        let _ = self.op("START");
    }
    fn wait_for_halt(&mut self) -> core::result::Result<(), u32> {
        self.op("HALT")
    }
    fn core_resume(&mut self) -> core::result::Result<(), u32> {
        self.op("RESUME")
    }
}

#[test]
fn exec_hs_binary_matches_reference_trace() {
    let mut io = HsLog {
        regs: std::vec![0; 0x4000],
        mode: "idle",
        dma_reads: 0,
        fail: "",
        log: Vec::new(),
    };
    for &(name, p, fail, mode) in hs_vectors::CASES {
        io.regs.fill(0);
        io.regs[0x600 / 4] = 0xffff_ffff;
        io.regs[0x624 / 4] = 0x5a5a_5a5a;
        io.mode = mode;
        io.dma_reads = 0;
        io.fail = fail;
        io.log.push(format!("case {name}"));
        let params = HsBinaryParams {
            imem_phys_addr: p[0],
            dmem_phys_addr: p[1],
            ucode_imem_va: p[2] as u32,
            ucode_imem_pa: p[3] as u32,
            ucode_imem_size: p[4] as u32,
            ucode_dmem_va: p[5] as u32,
            ucode_dmem_pa: p[6] as u32,
            ucode_dmem_size: p[7] as u32,
            hs_sig_dmem_addr: p[8] as u32,
            engine_id_mask: p[9] as u32,
            ucode_id: p[10] as u32,
        };
        let r = exec_hs_binary(&mut io, &params);
        io.log.push(format!("-> {}", r.err().unwrap_or(0)));
    }
    assert_eq!(io.log.len(), hs_vectors::TRACE.len(), "trace length");
    for (i, (got, want)) in io.log.iter().zip(hs_vectors::TRACE.iter()).enumerate() {
        assert_eq!(got, want, "trace line {i}");
    }
}

#[test]
fn gmc_response_data_must_fit_its_record() {
    use crate::gpu::gsp_rpc::{GmcApiHeader, GMCAPI_HEADER_BYTES};
    let record = |size: u32, status: u32, data: usize| {
        let mut b = std::vec![0u8; GMCAPI_HEADER_BYTES + data];
        GmcApiHeader::response(0x0102, size, 7, status)
            .encode(&mut b)
            .unwrap();
        b
    };
    // data that the record holds: accepted, as before
    assert_eq!(
        finish_gmc_response(&record(0x40, 0, 0x40), 0x100),
        Ok((0, 0x40))
    );
    // more data declared than the record holds (within the requested limit): refused
    assert_eq!(
        finish_gmc_response(&record(0x41, 0, 0x40), 0x100),
        Err(gmc::err_internal_rm_error())
    );
    // the requested limit stays its own check, even when the record would hold the data
    assert_eq!(
        finish_gmc_response(&record(0x80, 0, 0x80), 0x40),
        Err(gmc::err_internal_rm_error())
    );
    // a failed command carries no data: its declared size is not read
    assert_eq!(
        finish_gmc_response(&record(0x41, 0x1f, 0), 0x100),
        Ok((0x1f, 0))
    );
}

#[test]
fn exec_hs_binary_refuses_oversized_transfers_before_touching_the_falcon() {
    let base = HsBinaryParams {
        imem_phys_addr: 0x1_2345_6700,
        dmem_phys_addr: 0x1_2345_9a00,
        ucode_imem_va: 0x100,
        ucode_imem_pa: 0,
        ucode_imem_size: 0x400,
        ucode_dmem_va: 0,
        ucode_dmem_pa: 0,
        ucode_dmem_size: 0x200,
        hs_sig_dmem_addr: 0x10,
        engine_id_mask: 0x4,
        ucode_id: 0x9,
    };
    let limit = 16u32 << 20;
    for (imem, dmem, refused) in [
        (limit + 1, 0x200, true),
        (0x400, limit + 1, true),
        (u32::MAX, u32::MAX, true),
        (limit, limit, false),
    ] {
        let mut io = HsLog {
            regs: std::vec![0; 0x4000],
            mode: "idle",
            dma_reads: 0,
            fail: "",
            log: Vec::new(),
        };
        io.regs[0x600 / 4] = 0xffff_ffff;
        let p = HsBinaryParams {
            ucode_imem_size: imem,
            ucode_dmem_size: dmem,
            ..base
        };
        let r = exec_hs_binary(&mut io, &p);
        if refused {
            assert_eq!(r, Err(0x1f), "imem {imem:#x} dmem {dmem:#x}");
            // no suspend wait, no reset, no register access at all
            assert!(
                io.log.is_empty(),
                "imem {imem:#x} dmem {dmem:#x}: {:?}",
                io.log
            );
        } else {
            assert_eq!(io.log.first().map(String::as_str), Some("SUSPEND"));
        }
    }
}

#[test]
fn static_info_clear_is_zero() {
    // every field set to a non-zero value, then cleared: must equal the all-zero value field for field. One struct
    // literal without `..`: a field added to StaticInfo breaks this test until it is given a non-zero value here.
    let region = FbRegion {
        base: 1,
        limit: 1,
        reserved: 1,
        performance: 1,
        tag: 1,
        support_compressed: true,
        support_iso: true,
        protected: true,
    };
    let mut s = StaticInfo {
        gpu_name: [1; 64],
        gpu_short_name: [1; 64],
        gid: [1; 256],
        sku_board_id: 1,
        sku_config_version: 1,
        sku_business_cycle: 1,
        chip_sku: [1; 9],
        chip_sku_mod: [1; 5],
        project: [1; 5],
        project_sku: [1; 5],
        project_sku_mod: [1; 2],
        cdp: [1; 6],
        chip_sub_rev: 1,
        emulation_rev1: 1,
        internal_client: 1,
        internal_device: 1,
        internal_subdevice: 1,
        num_fb_regions: 1,
        fb_regions: [region; FB_REGION_MAX],
        rtd3_gc6_total_board_power: 1,
        rtd3_gc6_perst_delay: 1,
        fb_length: 1,
        sriov_max_gfid: 1,
        sriov_bar_size: [1; 3],
        bar1_pde_base: 1,
        bar2_pde_base: 1,
        ecid: [1; 2],
        vmmu_segment_size: 1,
        pdi: 1,
        pdi_valid: true,
        vbios_sub_vendor: 1,
        vbios_sub_device: 1,
        vbios_revision: 1,
        vbios_oem_revision: 1,
        vbios_valid: true,
        non_wpr_heap_offset: 1,
        frts_offset: 1,
        branding: [true; 9],
        power: [true; 4],
        misc: [true; 11],
        engine_caps: [1; 3],
        vgx_version: Some(1),
    };
    s.clear();
    assert_eq!(s, StaticInfo::ZERO);
}

#[test]
fn ucodes_615_fit_one_radix3_table() {
    // ucodes_ga10x.bin of 615.71.09 (58,215,936 bytes, from an installed driver): 14,213 pages, 28 level-2 pages,
    // 28 runs of 2 MiB in the kernel (MAX_UCODE_RUNS = 48); the GSP image (27,043,992 bytes) needs 13
    let r = crate::gpu::ga10x_gsp::Radix3::new(58_215_936).unwrap();
    assert_eq!(
        (r.image_pages, r.l2_pages, r.table_bytes()),
        (14_213, 28, 30 * 4096)
    );
    assert_eq!(58_215_936u64.div_ceil(2 << 20), 28);
    assert_eq!(27_043_992u64.div_ceil(2 << 20), 13);
}

#[test]
fn static_info_for_ga10x_matches_the_580_parser() {
    use crate::gpu::ga10x_gsp::{parse_static_info, static_info::*, wr32, wr64, wr8};
    // five regions as on the RTX 4090 (one protected, one reserved part, one empty), handles, caps, binary GID
    let regions: [(u64, u64, u64, bool); 5] = [
        (0, 0x1_ffff_ffff, 0x1000_0000, false),
        (0x2_0000_0000, 0x5_93ff_ffff, 0x2000_0000, false),
        (0x5_9400_0000, 0x5_9f3f_ffff, 0, true),
        (0x5_9f40_0000, 0x5_9f3f_ffff, 0, false),
        (0x10, 0x20, 0, false),
    ];
    let mut s = StaticInfo::ZERO;
    let mut b = std::vec![0u8; BYTES];
    s.num_fb_regions = regions.len() as u32;
    wr32(&mut b, FB_REGIONS, regions.len() as u32).unwrap();
    for (i, &(base, limit, reserved, protected)) in regions.iter().enumerate() {
        s.fb_regions[i] = FbRegion {
            base,
            limit,
            reserved,
            protected,
            ..s.fb_regions[i]
        };
        let e = FB_REGIONS + 8 + i * FB_REGION_BYTES;
        wr64(&mut b, e, base).unwrap();
        wr64(&mut b, e + 8, limit).unwrap();
        wr64(&mut b, e + 16, reserved).unwrap();
        wr8(&mut b, e + 0x1e, u8::from(protected)).unwrap();
    }
    s.fb_length = 0x5_9f40_0000;
    s.bar1_pde_base = 0x5_9376_d000;
    s.bar2_pde_base = 0x5_9549_2000;
    s.internal_client = 0xc200_0007;
    s.internal_device = 0xabcd_0080;
    s.internal_subdevice = 0xabcd_2080;
    s.engine_caps = [0x3008_3e02, 0x80044, 0];
    s.misc[7] = true;
    for (i, v) in s.gid[..16].iter_mut().enumerate() {
        *v = 0xa0 + i as u8;
    }
    wr64(&mut b, FB_LENGTH, s.fb_length).unwrap();
    wr64(&mut b, BAR1_PDE, s.bar1_pde_base).unwrap();
    wr64(&mut b, BAR2_PDE, s.bar2_pde_base).unwrap();
    wr8(&mut b, SPLIT_VAS, 1).unwrap();
    wr32(&mut b, INTERNAL_CLIENT, s.internal_client).unwrap();
    wr32(&mut b, INTERNAL_DEVICE, s.internal_device).unwrap();
    wr32(&mut b, INTERNAL_SUBDEVICE, s.internal_subdevice).unwrap();
    for (i, c) in s.engine_caps.iter().enumerate() {
        wr32(&mut b, ENGINE_CAPS + 4 * i, *c).unwrap();
    }
    wr32(&mut b, GID + 8, 16).unwrap();
    b[GID + 12..GID + 28].copy_from_slice(&s.gid[..16]);
    let mut want = parse_static_info(&b).unwrap();
    // the 615 path adds the stock CPU-RM heap size of the region table, which the 580 parser does not know
    want.pma_total =
        crate::gpu::fb_heap_gmc::pma_total(&s.fb_regions[..s.num_fb_regions as usize]).unwrap();
    assert_ne!(want.pma_total, 0);
    assert_eq!(static_info_for_ga10x(&s), Some(want));
    assert_eq!(want.heap_base, 0x2_0000_0000);
    // the 580 layout: bIsMobile 0x674 (kgspInitRm reads +0x674 into PDB_PROP_GPU_IS_MOBILE)
    assert!(!want.is_mobile);
    wr8(&mut b, IS_MOBILE, 1).unwrap();
    assert!(parse_static_info(&b).unwrap().is_mobile);
    // the Tesla branding (BRANDING bit 4) sets the RUSD default poll interval
    s.branding[4] = true;
    assert!(static_info_for_ga10x(&s).unwrap().is_tesla);
    s.branding = [true; 9];
    s.branding[4] = false;
    assert!(!static_info_for_ga10x(&s).unwrap().is_tesla);
    // BRANDING bit 6 (`bIsMobile`) is the MOBILE bit of the GPU id info; all-true but bit 6 clear is not mobile
    assert!(static_info_for_ga10x(&s).unwrap().is_mobile);
    s.branding[6] = false;
    assert!(!static_info_for_ga10x(&s).unwrap().is_mobile);
    // all-zero GID: no UUID; no usable region: refused, as the 580 parser does
    s.gid.fill(0);
    assert_eq!(static_info_for_ga10x(&s).unwrap().uuid, None);
    s.num_fb_regions = 0;
    assert!(static_info_for_ga10x(&s).is_none());
}

#[test]
fn channel_alloc_layouts() {
    use crate::gpu::gsp_gmc::rm_layout::{channel_alloc, sub_device_id_valid, CHANNEL_ALLOC_580};
    // 615 inserts hHandleVASpace at +0x20: +4 up to hUserdMemory[], +8 from the 8-aligned userdOffset on (the
    // 615.71.09 profile, the oldest one, which `channel_alloc` falls back to without an active profile)
    let (a, b) = (CHANNEL_ALLOC_580, channel_alloc());
    assert_eq!((a.bytes, b.bytes), (368, 376));
    assert_eq!(b.h_userd_memory, a.h_userd_memory + 4);
    for (x, y) in [
        (a.userd_offset, b.userd_offset),
        (a.engine_type, b.engine_type),
        (a.cid, b.cid),
        (a.sub_device_id, b.sub_device_id),
        (a.instance_mem, b.instance_mem),
        (a.userd_mem, b.userd_mem),
        (a.ramfc_mem, b.ramfc_mem),
        (a.mthdbuf_mem, b.mthdbuf_mem),
        (a.h_phys_channel_group, b.h_phys_channel_group),
        (a.internal_flags, b.internal_flags),
        (a.error_notifier_mem, b.error_notifier_mem),
        (a.process_id, b.process_id),
        (a.user_end, b.user_end),
    ] {
        assert_eq!(y, x + 8);
    }
    // NVA06F_DMA_SUBDEVICE_MASK 15:4, one-hot
    assert!(sub_device_id_valid(0));
    assert!(sub_device_id_valid(0x10));
    assert!(sub_device_id_valid(0x8000));
    assert!(!sub_device_id_valid(0x1));
    assert!(!sub_device_id_valid(0x30));
    assert!(!sub_device_id_valid(0x1_0000));
}

#[test]
fn gmc_event_data_must_fit_its_record() {
    use crate::gpu::gsp_rpc::{GMCAPI_HEADER_BYTES, NVDM_TYPE_GMCAPI};
    // a GMCAPI request (no response flag) declaring 8 data bytes: dispatched when the record holds them, not when
    // its logical extent ends earlier, however large the staging copy behind it
    let mut rec = std::vec![0u8; GMCAPI_HEADER_BYTES + 8];
    rec[0..4].copy_from_slice(&0x55u32.to_le_bytes());
    rec[4..8].copy_from_slice(&8u32.to_le_bytes());
    assert_eq!(
        classify_status_record(NVDM_TYPE_GMCAPI, &rec, 0, u32::MAX),
        StatusRecord::GmcEvent {
            command: 0x55,
            size: 8
        }
    );
    assert_eq!(
        classify_status_record(
            NVDM_TYPE_GMCAPI,
            &rec[..GMCAPI_HEADER_BYTES + 7],
            0,
            u32::MAX
        ),
        StatusRecord::OversizedGmcEvent {
            command: 0x55,
            size: 8
        }
    );
    rec[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        classify_status_record(NVDM_TYPE_GMCAPI, &rec, 0, u32::MAX),
        StatusRecord::OversizedGmcEvent {
            command: 0x55,
            size: u32::MAX
        }
    );
}

#[test]
fn rm_rpc_record_too_short_for_its_header_is_ignored() {
    use crate::gpu::gsp_rpc::NVDM_TYPE_RM_RPC;
    // function at 12, sequence at 24: a 27-byte record cannot hold them and is dropped, never read past its end
    let mut rec = std::vec![0u8; 28];
    rec[12..16].copy_from_slice(&0x1001u32.to_le_bytes());
    rec[24..28].copy_from_slice(&5u32.to_le_bytes());
    assert_eq!(
        classify_status_record(NVDM_TYPE_RM_RPC, &rec[..27], 0x1001, 5),
        StatusRecord::Ignored
    );
    assert_eq!(
        classify_status_record(NVDM_TYPE_RM_RPC, &rec, 0x1001, 5),
        StatusRecord::Awaited
    );
    assert_eq!(
        classify_status_record(NVDM_TYPE_RM_RPC, &rec, 0x1001, 6),
        StatusRecord::RpcEvent {
            function: 0x1001,
            sequence: 5
        }
    );
}

/// End-to-end offline boot pipeline check for 620.85.02 and 621.73.03 on a 24 GiB RTX 4090 (AD102):
/// verifies WPR2 heap sizing (with 620+ 7 MiB carveout + 55 MiB ucode reclaim = 169 MiB vs 129 MiB on 615),
/// 512 KiB status queue + 193-PTE shared memory layout, 200-byte `GSP_ARGUMENTS_CACHED`, `GSP_INIT` request
/// staging, and every boot/channel RM control and alloc parameter size that grew between 615 and 620/621.
#[test]
fn rtx4090_620_and_621_offline_boot_pipeline() {
    use crate::gpu::ga10x_gsp::{fb_layout, rd32, rd64};
    use crate::profile::{self, PROFILES};
    use crate::rmapi::{abi, server};

    // Real 621.73.03 firmware image sizes (analysis/driver-profiles/621.73.03/sources.json)
    const GSP_GA10X_621_BYTES: u64 = 18_294_936;
    const UCODES_GA10X_621_BYTES: u64 = 56_128_512;
    assert!(UCODES_GA10X_621_BYTES.div_ceil(RM_PAGE_SIZE) <= 512 * 512);
    assert!(UCODES_GA10X_621_BYTES.div_ceil(2 << 20) <= 48);

    // Baseline 615.71.09 on 24 GiB RTX 4090: 22 + 8 + 3 + 96 = 129 MiB WPR2 heap
    profile::set_thread_override(Some(Some(PROFILES[0])));
    let mut l615 = fb_layout(24_576, 1).unwrap();
    l615.place_wpr2(0x6000, GSP_GA10X_621_BYTES, false).unwrap();
    assert_eq!(l615.heap_size, 129 << 20);

    for ver in ["620.85.02", "621.73.03"] {
        let p = PROFILES
            .iter()
            .copied()
            .find(|p| p.version == ver)
            .expect(ver);
        profile::set_thread_override(Some(Some(p)));
        abi::set_thread_override(Some(abi::Abi::Gmc));

        assert_eq!(p.open_items, 0, "{ver}");
        assert!(p.major() >= 620, "{ver}");

        // 1. WPR2 layout: 7 MiB carveout + 8 MiB base + 3 MiB (24 GiB) + 96 MiB client + 55 MiB ucode reclaim = 169 MiB
        let mut l = fb_layout(24_576, 1).unwrap();
        l.place_wpr2(0x6000, GSP_GA10X_621_BYTES, false).unwrap();
        assert_eq!(l.heap_size, 169 << 20, "{ver}: 4090 WPR2 heap size");
        assert!(l.nonwpr_addr < l.wpr2_addr, "{ver}");
        assert!(l.wpr2_addr < l.heap_addr, "{ver}");
        assert!(l.heap_addr + l.heap_size <= l.elf_addr, "{ver}");
        assert!(l.elf_addr + l.elf_size <= l.boot_addr, "{ver}");
        assert!(l.boot_addr + l.boot_size <= l.frts_addr, "{ver}");
        assert_eq!(
            l.wpr2_addr + l.wpr2_size,
            l.frts_addr + l.frts_size,
            "{ver}"
        );

        // 2. Message queues: 256 KiB cmd + 512 KiB status -> 192 pages + 1 PTE page = 193 PTEs, 4 KiB PT
        assert_eq!(queue::command_queue_bytes(), 0x4_0000, "{ver}");
        assert_eq!(queue::status_queue_bytes(), 0x8_0000, "{ver}");
        let (ptes, pt_bytes) =
            queue_page_table(queue::command_queue_bytes(), queue::status_queue_bytes());
        assert_eq!((ptes, pt_bytes), (193, 0x1000), "{ver}");

        // 3. GSP_ARGUMENTS_CACHED: 200 bytes (ctxswDumpArgs zeroed at +184..200)
        assert_eq!(rm_args::bytes(), 200, "{ver}");
        let mut page = [0xa5u8; 0x1000];
        let args = RmArgs {
            shared_mem_pa: 0x1_2345_6000,
            pte_count: ptes,
            page_table_bytes: pt_bytes,
            command_queue_bytes: queue::command_queue_bytes(),
            stack_in_dmem: true,
            gpu_instance: 0,
        };
        write_rm_args(&mut page, &args).unwrap();
        assert_eq!(&page[0..4], b"GSP ", "{ver}");
        assert_eq!(rd32(&page, rm_args::size()).unwrap() & 0xffff, 200, "{ver}");
        assert_eq!(rd32(&page, rm_args::mq_pte_count()).unwrap(), 193, "{ver}");
        assert_eq!(
            rd64(&page, rm_args::mq_stat_queue_offset()).unwrap(),
            0x4_1000,
            "{ver}"
        );
        assert!(
            page[184..200].iter().all(|&b| b == 0),
            "{ver}: ctxswDumpArgs zeroed"
        );
        assert_eq!(page[200], 0xa5, "{ver}: bytes past struct untouched");

        // 4. GMCAPI GSP_INIT request staging + 620+ max_response_size guard
        let mut payload = std::vec![0u8; 0x10000];
        assert!(stage_gmc_request(
            &mut payload,
            crate::gpu::gsp_rpc::gmcapi_cmd::GSP_INIT,
            0,
            0x1800,
            gmc::gsp_init_max_response()
        )
        .is_ok());
        assert_eq!(
            stage_gmc_request(
                &mut payload,
                crate::gpu::gsp_rpc::gmcapi_cmd::GSP_INIT,
                1,
                0x40,
                gmc::max_rpc_size() - GMCAPI_HEADER_BYTES as u32 + 1
            ),
            Err(gmc::err_request_size_too_large()),
            "{ver}"
        );

        // 5. Boot-time internal controls and channel/ctxshare alloc sizes
        assert_eq!(
            server::control_info(0x2080_0a5c).unwrap().param_size,
            2128,
            "{ver}: INTR_GET_KERNEL_TABLE"
        );
        assert_eq!(rm_layout::device_info_table_bytes(), 3468, "{ver}");
        assert_eq!(rm_layout::device_info_entry_bytes(), 108, "{ver}");
        assert_eq!(
            server::control_info(0x2080_1112).unwrap().param_size,
            3468,
            "{ver}"
        );
        assert_eq!(
            server::control_info(0x2080_0102).unwrap().param_size,
            588,
            "{ver}"
        );
        assert_eq!(
            server::control_info(0x2080_012f).unwrap().param_size,
            1824,
            "{ver}"
        );
        assert_eq!(abi::parameter_size(0xa06c, true), Ok(32), "{ver}: TSG");
        assert_eq!(abi::parameter_size(0x9067, true), Ok(16), "{ver}: CtxShare");
        assert_eq!(p.rusd.poll_interval_default_ms, 250, "{ver}");
    }

    abi::set_thread_override(None);
    profile::set_thread_override(None);
}
