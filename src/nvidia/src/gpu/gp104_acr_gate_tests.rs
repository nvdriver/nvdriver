//! GP104 acceptance cases, including the published SEC2/WPR capture.
extern crate std;

use super::*;
use crate::gpu::{
    firmware_pack::Pack,
    firmware_unpack::Workspace,
    gp104_sec2_bound::{self as bound, tests::ReplayRegs, PreparedHs},
    lsf_entry::AllocationRequest,
    lsf_image::Signature,
    wpr_blob,
};
use std::{boxed::Box, vec};

const PUBLISHED_WPR: [u32; 4] = [0x01fc_d002, 0x01fc_dc03, 0x1fff_fe04, 0x0000_0005];
const DISABLED: [u32; 4] = [0x1fff_fe02, 0x0000_0003, 0x1fff_fe04, 0x0000_0005];
const DETACHED: Sec2 = Sec2 {
    cpuctl: SEC2_HALTED,
    mailbox0: 0,
    mailbox1: 0,
    instance: 0,
    context_state: 0,
};

struct Model<'a> {
    firmware: Option<&'a PreparedHs<'a>>,
    owner: u64,
    scratch: Range,
    memory: Box<[u32]>,
    admitted: Admission,
    layout: Layout,
    load_status: Result<u32, i32>,
    retire_status: Result<(), i32>,
    before_sec2: Sec2,
    after_sec2: Sec2,
    retired_sec2: Sec2,
    before_wpr: [u32; 4],
    loaded_wpr: [u32; 4],
    retired_wpr: [u32; 4],
    wpr_reads: usize,
    unstable_wpr_read: Option<usize>,
    load_calls: usize,
    retire_calls: usize,
    detach_calls: usize,
    restore_calls: usize,
    fail_detach_call: Option<usize>,
    corrupt_restore: bool,
    lose_owner_during_retire: bool,
    lose_owner_on_detach: bool,
    lose_owner_on_wpr_read: Option<usize>,
    lose_reservation_during_retire: bool,
}

impl Model<'_> {
    fn new(plan: Plan, layout: Layout) -> Self {
        let scratch = Range {
            start: layout.wpr.start,
            end: layout.sec2_tables.end,
        };
        Self {
            firmware: None,
            owner: 17,
            scratch,
            memory: vec![0x1234_abcd; ((scratch.end - scratch.start) / 4) as usize]
                .into_boxed_slice(),
            admitted: Admission {
                boot0: BOOT0,
                post: POST,
                cstatus: CSTATUS,
                bounds: plan.expected_bounds(),
            },
            layout,
            load_status: Ok(0),
            retire_status: Ok(()),
            before_sec2: DETACHED,
            after_sec2: Sec2 {
                instance: layout.instance_word(),
                ..DETACHED
            },
            retired_sec2: DETACHED,
            before_wpr: DISABLED,
            loaded_wpr: wpr_enabled(layout.wpr),
            retired_wpr: DISABLED,
            wpr_reads: 0,
            unstable_wpr_read: None,
            load_calls: 0,
            retire_calls: 0,
            detach_calls: 0,
            restore_calls: 0,
            fail_detach_call: None,
            corrupt_restore: false,
            lose_owner_during_retire: false,
            lose_owner_on_detach: false,
            lose_owner_on_wpr_read: None,
            lose_reservation_during_retire: false,
        }
    }

    fn staged(&mut self) -> Scratch<u64, Box<[u32]>> {
        let snapshot = vec![0; self.memory.len()].into_boxed_slice();
        let image = vec![0xa55a_a55a; self.memory.len()];
        let mut scratch = Scratch::capture(self.scratch.start, self.owner, self, snapshot).unwrap();
        scratch.stage(self, &image).unwrap();
        scratch
    }
}

impl ScratchIo<u64> for Model<'_> {
    fn matches_owner(&self, owner: &u64) -> bool {
        self.owner == *owner
    }

    fn read_word(&mut self, address: u64) -> Result<u32, i32> {
        Ok(self.memory[((address - self.scratch.start) / 4) as usize])
    }

    fn write_words(&mut self, address: u64, words: &[u32]) -> Result<(), i32> {
        let offset = ((address - self.scratch.start) / 4) as usize;
        self.memory[offset..offset + words.len()].copy_from_slice(words);
        if self.retire_calls != 0 {
            self.restore_calls += 1;
            if self.corrupt_restore {
                self.memory[offset] ^= 1;
            }
        }
        Ok(())
    }

    fn verify_detached(&mut self) -> Result<(), i32> {
        self.detach_calls += 1;
        if self.lose_owner_on_detach {
            self.owner += 1;
        }
        if self.fail_detach_call == Some(self.detach_calls) {
            return Err(-16);
        }
        Ok(())
    }
}

impl AcrIo<u64> for Model<'_> {
    fn admission(&mut self, reservation: Range) -> Result<Admission, i32> {
        assert!(inside(self.scratch, reservation));
        Ok(self.admitted)
    }

    fn sec2(&mut self) -> Result<Sec2, i32> {
        Ok(if self.retire_calls != 0 {
            self.retired_sec2
        } else if self.load_calls != 0 {
            self.after_sec2
        } else {
            self.before_sec2
        })
    }

    fn wpr(&mut self) -> Result<[u32; 4], i32> {
        self.wpr_reads += 1;
        if self.lose_owner_on_wpr_read == Some(self.wpr_reads) {
            self.owner += 1;
        }
        let mut sample = if self.retire_calls != 0 {
            self.retired_wpr
        } else if self.load_calls != 0 {
            self.loaded_wpr
        } else {
            self.before_wpr
        };
        if self.unstable_wpr_read == Some(self.wpr_reads) {
            sample[1] ^= 0x200;
        }
        Ok(sample)
    }

    fn load_signed_sec2(&mut self, layout: Layout) -> Result<u32, i32> {
        assert_eq!(layout, self.layout);
        self.load_calls += 1;
        if let Some(firmware) = self.firmware {
            let at = |address: u64| self.memory[((address - self.scratch.start) / 4) as usize];
            assert_eq!(
                at(layout.sec2_instance + 0x200),
                (layout.sec2_tables.start as u32) | 0xc00
            );
            assert_eq!(at(layout.sec2_tables.start + 0x4000), 0);
            assert_ne!(at(layout.sec2_tables.start + 0x4008), 0);
            assert_ne!(at(layout.sec2_tables.start + 0x4028), 0);
            assert_eq!(at(layout.sec2_tables.start + 0x4030), 0);
            assert_eq!(at(layout.wpr.start), at(layout.shadow.start));
            assert_ne!(at(layout.wpr.start), 0x1234_abcd);
            let mut registers = ReplayRegs::detached(layout);
            bound::bootstrap(&mut registers, firmware, || {}).map_err(|_| -5)?;
            assert!(registers.started());
            return Ok(0);
        }
        self.load_status
    }

    fn retire_signed(&mut self, layout: Layout) -> Result<(), i32> {
        assert_eq!(layout, self.layout);
        self.retire_calls += 1;
        if self.lose_owner_during_retire {
            self.owner += 1;
        }
        if self.lose_reservation_during_retire {
            self.admitted.bounds.rm_video_last = self.scratch.start;
        }
        self.retire_status
    }
}

fn wpr_enabled(wpr: Range) -> [u32; 4] {
    [
        ((wpr.start >> 12) as u32) << 4 | 2,
        (((wpr.end - WPR_GRANULE) >> 12) as u32) << 4 | 3,
        DISABLED[2],
        DISABLED[3],
    ]
}

fn range(start: u64, bytes: u64) -> Range {
    Range {
        start,
        end: start + bytes,
    }
}

fn plan() -> Plan {
    Plan::from_snapshot(
        super::super::gp104_top_reservation::TARGET_PCI_ID,
        BOOT0,
        CSTATUS,
        0,
        16,
        DISABLED,
    )
    .unwrap()
}

fn fixture() -> (Plan, Model<'static>) {
    let plan = plan();
    let base = plan.scratch().start;
    let layout = Layout {
        wpr: range(base, WPR_GRANULE),
        shadow: range(base + WPR_GRANULE, WPR_GRANULE),
        hs_image: range(base + 2 * WPR_GRANULE, PAGE),
        sec2_tables: range(base + 2 * WPR_GRANULE + PAGE, 6 * PAGE),
        sec2_instance: base + 2 * WPR_GRANULE + 6 * PAGE,
    };
    (plan, Model::new(plan, layout))
}

fn failure(plan: Plan, model: &mut Model<'_>, stage: Stage) -> Cause {
    let mut scratch = model.staged();
    let cause = accept_and_retire(&mut scratch, plan, model.layout, model).unwrap_err();
    assert_eq!(cause.stage, stage);
    assert_eq!(scratch.phase(), Phase::Quarantined);
    let load_calls = model.load_calls;
    assert_eq!(
        accept_and_retire(&mut scratch, plan, model.layout, model),
        Err(Stage::Admission.fail(Cause::ScratchPhase(Phase::Quarantined)))
    );
    assert_eq!(model.load_calls, load_calls);
    cause.cause
}

#[test]
fn gp104_gate_restores_owned_scratch_after_verified_retirement() {
    let (plan, mut model) = fixture();
    let mut scratch = model.staged();
    assert_eq!(
        accept_and_retire(&mut scratch, plan, model.layout, &mut model),
        Ok(())
    );
    assert_eq!(scratch.phase(), Phase::Restored);
    assert_eq!(
        (
            model.load_calls,
            model.retire_calls,
            model.detach_calls,
            model.restore_calls
        ),
        (1, 1, 2, 1)
    );
    assert!(model.memory.iter().all(|&word| word == 0x1234_abcd));
}

#[test]
fn gp104_load_acceptance_survives_unknown_retirement_without_releasing() {
    let (plan, mut model) = fixture();
    let mut scratch = model.staged();
    let held = accept_load(&mut scratch, plan, model.layout, &mut model).unwrap();
    let accepted = held.accepted();
    assert_eq!(accepted.wpr, model.layout.wpr);
    assert_eq!(accepted.sec2, model.after_sec2);
    assert_eq!(model.load_calls, 1);
    assert_eq!(model.retire_calls, 0);

    model.retire_status = Err(-95);
    assert_eq!(
        held.retire(&mut model),
        Err(Stage::SignedRetirement.fail(Cause::Transport(-95)))
    );
    assert_eq!(scratch.phase(), Phase::Quarantined);
    assert_eq!(model.restore_calls, 0);
    assert!(model.memory.iter().all(|&word| word == 0xa55a_a55a));
}

#[test]
fn gp104_published_capture_is_positive_for_load_only() {
    // Primary, shadow, HS and tables derive from notes a1..a6 and d2.
    let plan = plan();
    let layout = published_layout();
    assert_eq!(wpr_enabled(layout.wpr), PUBLISHED_WPR);
    assert_eq!(layout.instance_word(), 0x401f_cf15);
    let mut model = Model::new(plan, layout);
    model.loaded_wpr = PUBLISHED_WPR;
    // The historic capture retained the WPR payload. An identical
    // post-retirement sample, even with OK transport, cannot release it.
    model.retired_wpr = PUBLISHED_WPR;
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterRetirement),
        Cause::WprProtection
    );
    assert_eq!(
        (model.load_calls, model.retire_calls, model.restore_calls),
        (1, 1, 0)
    );
}

#[test]
fn gp104_gate_checks_live_issuer_limits_and_layout_before_launch() {
    let (plan, mut model) = fixture();
    model.admitted.bounds.uvm_max_address = plan.scratch().start;
    assert_eq!(failure(plan, &mut model, Stage::Admission), Cause::Bounds);
    assert_eq!(model.load_calls, 0);

    let (plan, mut model) = fixture();
    model.layout.hs_image = model.layout.wpr;
    assert_eq!(failure(plan, &mut model, Stage::Admission), Cause::Bounds);
    assert_eq!(model.load_calls, 0);
}

#[test]
fn gp104_gate_cannot_use_another_owner_or_lost_owner() {
    let (plan, mut model) = fixture();
    let mut scratch = model.staged();
    model.owner += 1;
    assert_eq!(
        accept_and_retire(&mut scratch, plan, model.layout, &mut model),
        Err(Stage::Admission.fail(Cause::WrongOwner))
    );
    assert_eq!(model.load_calls, 0);

    let (plan, mut model) = fixture();
    model.lose_owner_during_retire = true;
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterRetirement),
        Cause::WrongOwner
    );
    assert_eq!(model.restore_calls, 0);

    let (plan, mut model) = fixture();
    model.lose_owner_on_detach = true;
    assert_eq!(
        failure(plan, &mut model, Stage::RestoreScratch),
        Cause::Scratch(gp104_scratch::Error::WrongOwner)
    );
    assert_eq!(model.restore_calls, 0);

    let (plan, mut model) = fixture();
    model.lose_owner_on_wpr_read = Some(10);
    assert_eq!(
        failure(plan, &mut model, Stage::VerifyRelease),
        Cause::WrongOwner
    );
}

#[test]
fn gp104_gate_rejects_stale_or_invalid_initial_state() {
    let (plan, mut model) = fixture();
    model.before_wpr = model.loaded_wpr;
    assert_eq!(
        failure(plan, &mut model, Stage::WprBeforeLoad),
        Cause::WprProtection
    );
    assert_eq!(model.load_calls, 0);

    let (plan, mut model) = fixture();
    model.before_sec2.context_state = 0xbadf_0000;
    let sec2 = model.before_sec2;
    assert_eq!(
        failure(plan, &mut model, Stage::Sec2BeforeLoad),
        Cause::Sec2(sec2)
    );
    assert_eq!(model.load_calls, 0);
}

#[test]
fn gp104_gate_does_not_infer_completion_from_mailbox_or_load_status_alone() {
    let (plan, mut model) = fixture();
    model.load_status = Ok(0x65);
    assert_eq!(
        failure(plan, &mut model, Stage::Sec2Load),
        Cause::FirmwareStatus(0x65)
    );
    assert_eq!((model.retire_calls, model.restore_calls), (0, 0));

    let (plan, mut model) = fixture();
    model.after_sec2.cpuctl = u32::MAX;
    let sec2 = model.after_sec2;
    assert_eq!(
        failure(plan, &mut model, Stage::Sec2Completion),
        Cause::Sec2(sec2)
    );
    assert_eq!((model.retire_calls, model.restore_calls), (0, 0));

    let (plan, mut model) = fixture();
    model.after_sec2.mailbox1 = 1;
    let sec2 = model.after_sec2;
    assert_eq!(
        failure(plan, &mut model, Stage::Sec2Completion),
        Cause::Sec2(sec2)
    );
    assert_eq!(model.retire_calls, 0);

    let (plan, mut model) = fixture();
    model.after_sec2.instance ^= 1;
    let sec2 = model.after_sec2;
    assert_eq!(
        failure(plan, &mut model, Stage::Sec2Completion),
        Cause::Sec2(sec2)
    );
    assert_eq!(model.retire_calls, 0);
}

#[test]
fn gp104_gate_requires_exact_stable_and_valid_protection() {
    let (plan, mut model) = fixture();
    model.unstable_wpr_read = Some(4);
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterLoad),
        Cause::WprUnstable
    );
    assert_eq!(model.retire_calls, 0);

    let (plan, mut model) = fixture();
    model.loaded_wpr[0] ^= 1;
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterLoad),
        Cause::WprInvalid
    );

    let (plan, mut model) = fixture();
    model.loaded_wpr[2] = 4;
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterLoad),
        Cause::WprProtection
    );

    let (plan, mut model) = fixture();
    model.loaded_wpr[1] += 0x200;
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterLoad),
        Cause::WprProtection
    );
}

#[test]
fn gp104_gate_needs_signed_retire_and_actual_sec2_detach_before_restore() {
    let (plan, mut model) = fixture();
    model.retire_status = Err(-95);
    assert_eq!(
        failure(plan, &mut model, Stage::SignedRetirement),
        Cause::Transport(-95)
    );
    assert_eq!(model.restore_calls, 0);

    let (plan, mut model) = fixture();
    model.retired_sec2.instance = 0x401f_cf15;
    let sec2 = model.retired_sec2;
    assert_eq!(
        failure(plan, &mut model, Stage::VerifyDetach),
        Cause::Sec2(sec2)
    );
    assert_eq!(model.restore_calls, 0);

    let (plan, mut model) = fixture();
    model.lose_reservation_during_retire = true;
    assert_eq!(
        failure(plan, &mut model, Stage::VerifyDetach),
        Cause::Bounds
    );
    assert_eq!(model.restore_calls, 0);

    let (plan, mut model) = fixture();
    model.fail_detach_call = Some(1);
    assert_eq!(
        failure(plan, &mut model, Stage::RestoreScratch),
        Cause::Scratch(gp104_scratch::Error::NotDetached(-16))
    );
    assert_eq!(model.restore_calls, 0);
}

#[test]
fn gp104_gate_keeps_quarantine_on_restore_mismatch_or_late_uncertainty() {
    let (plan, mut model) = fixture();
    model.corrupt_restore = true;
    assert!(matches!(
        failure(plan, &mut model, Stage::RestoreScratch),
        Cause::Scratch(gp104_scratch::Error::Readback { .. })
    ));

    let (plan, mut model) = fixture();
    model.fail_detach_call = Some(2);
    assert_eq!(
        failure(plan, &mut model, Stage::VerifyRelease),
        Cause::Transport(-16)
    );

    let (plan, mut model) = fixture();
    model.unstable_wpr_read = Some(10);
    assert_eq!(
        failure(plan, &mut model, Stage::VerifyRelease),
        Cause::WprUnstable
    );
    assert_eq!(model.restore_calls, 1);
}

fn published_layout() -> Layout {
    bound::CAPTURE_LAYOUT
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn verify_graphics_payloads(wpr: &[u8]) {
    let mut graphics = 0;
    let mut terminated = false;
    for header in wpr
        .as_chunks::<{ wpr_blob::WPR_HEADER_BYTES }>()
        .0
        .iter()
        .take(wpr_blob::MAX_CLIENTS + 1)
    {
        let id = word(header, 0);
        if id == u32::MAX {
            terminated = true;
            break;
        }
        if !matches!(id, wpr_blob::FALCON_FECS | wpr_blob::FALCON_GPCCS) {
            continue;
        }
        assert_eq!(word(header, 8), wpr_blob::FALCON_SEC2);
        let lsb = word(header, 4) as usize;
        assert!(lsb >= (wpr_blob::MAX_CLIENTS + 1) * wpr_blob::WPR_HEADER_BYTES);
        let header = &wpr[lsb..lsb + wpr_blob::LSB_HEADER_BYTES];
        assert_eq!(Signature::parse(&header[..192]).unwrap().falcon_id(), id);
        let image = word(header, 192) as usize;
        let extent = word(header, 196) as usize + word(header, 200) as usize;
        let image = &wpr[image..image + extent];
        for (start, length) in [(220, 224), (228, 232)] {
            let offset = word(header, start) as usize;
            let bytes = word(header, length) as usize;
            assert_ne!(bytes, 0);
            assert!(image[offset..offset + bytes].iter().any(|&byte| byte != 0));
        }
        assert_eq!(graphics & (1 << id), 0);
        graphics |= 1 << id;
    }
    assert!(terminated);
    assert_eq!(
        graphics,
        (1 << wpr_blob::FALCON_FECS) | (1 << wpr_blob::FALCON_GPCCS)
    );
}

#[test]
fn gp104_load_rechecks_owner_after_reading_protected_wpr() {
    let (plan, mut model) = fixture();
    model.lose_owner_on_wpr_read = Some(4);
    assert_eq!(
        failure(plan, &mut model, Stage::WprAfterLoad),
        Cause::WrongOwner
    );
    assert_eq!(model.load_calls, 1);
    assert_eq!(model.restore_calls, 0);
}

#[test]
#[ignore = "requires archived proprietary GP104 pack and WPR image"]
fn gp104_archived_signed_sec2_and_graphics_wpr() {
    let pack_bytes = std::fs::read(std::env::var_os("NV_RS_GP104_FIRMWARE").unwrap()).unwrap();
    let wpr = std::fs::read(std::env::var_os("NV_RS_GP104_WPR_BLOB").unwrap()).unwrap();
    let pack = Pack::parse(&pack_bytes).unwrap();
    verify_graphics_payloads(&wpr);
    let request = AllocationRequest::for_lsf(wpr.len() as u32, false, false, false).unwrap();
    assert_eq!(request.allocation_bytes, 0xe0000);
    let layout = published_layout();
    let mut workspace = Workspace::new();
    let mut image = vec![0; 1024 * 1024];
    let mut loader = vec![0; 4096];
    let prepared = bound::prepare(
        &pack,
        false,
        &layout,
        request.attributes,
        &mut workspace,
        &mut image,
        &mut loader,
    )
    .unwrap();
    assert_eq!(prepared.image().len(), 0x4300);

    let plan = plan();
    let mut model = Model::new(plan, layout);
    model.firmware = Some(&prepared);
    let mut wpr_words = vec![0; request.allocation_bytes as usize / 4];
    for (out, bytes) in wpr_words.iter_mut().zip(wpr.as_chunks::<4>().0) {
        *out = u32::from_le_bytes(*bytes);
    }
    let hs_words: std::vec::Vec<_> = prepared
        .image()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&word| u32::from_le_bytes(word))
        .collect();
    let mut tables = vec![0; 0x6000 / 4];
    bound::compose_tables(&prepared, &mut tables).unwrap();
    let snapshot_words = model.memory.len();
    let mut scratch = Scratch::capture(
        model.scratch.start,
        model.owner,
        &mut model,
        vec![0; snapshot_words].into_boxed_slice(),
    )
    .unwrap();
    verify_before_staging(&scratch, plan, layout, &mut model).unwrap();
    scratch
        .stage_spans(
            &mut model,
            &[
                (layout.wpr.start, &wpr_words),
                (layout.shadow.start, &wpr_words),
                (layout.hs_image.start, &hs_words),
                (layout.sec2_tables.start, &tables),
            ],
        )
        .unwrap();
    let accepted = accept_load(&mut scratch, plan, layout, &mut model).unwrap();
    assert_eq!(accepted.accepted().wpr, layout.wpr);
    assert_eq!(accepted.accepted().sec2.instance, 0x401f_cf15);
    assert_eq!(model.load_calls, 1);
    assert_eq!(model.retire_calls, 0);
    assert_eq!(model.restore_calls, 0);
    assert_eq!(
        accepted.accepted().fecs_block,
        Stage::FecsAdmission.fail(Cause::BootstrapUnavailable)
    );
    drop(accepted);
    assert_eq!(scratch.phase(), Phase::Protected);
    assert_eq!(
        scratch.restore(&mut model),
        Err(gp104_scratch::Error::InvalidPhase(Phase::Protected))
    );
    assert_eq!(model.restore_calls, 0);
}

#[test]
#[ignore = "requires the exact GP104 signed-only initramfs pack and WPR"]
fn gp104_signed_only_kernel_image_buffer_needs_private_tail() {
    use crate::gpu::{acr_load, nvdec_hs_run};

    let pack_bytes = std::fs::read(std::env::var_os("NV_RS_GP104_FIRMWARE").unwrap()).unwrap();
    let wpr = std::fs::read(std::env::var_os("NV_RS_GP104_WPR_BLOB").unwrap()).unwrap();
    assert_eq!((pack_bytes.len(), wpr.len()), (135832, 811008));
    let pack = Pack::parse(&pack_bytes).unwrap();
    let request = AllocationRequest::for_lsf(wpr.len() as u32, false, false, false).unwrap();
    let layout = bound::CAPTURE_LAYOUT;
    assert_eq!(
        u64::from(request.allocation_bytes),
        layout.wpr.end - layout.wpr.start,
    );
    let plan = Plan::from_snapshot(
        super::super::gp104_top_reservation::TARGET_PCI_ID,
        BOOT0,
        CSTATUS,
        0,
        8,
        DISABLED,
    )
    .unwrap();
    assert_eq!(plan.scratch(), range(8136 << 20, 8 << 20));
    assert!(plan.excludes(plan.expected_bounds()));
    assert!(plan.scratch().start <= layout.wpr.start);
    assert!(layout.sec2_tables.end <= plan.scratch().end);

    let image_bytes = (layout.hs_image.end - layout.hs_image.start) as usize;
    let tail_bytes = nvdec_hs_run::SCRATCH_TAIL_BYTES;
    assert_eq!((image_bytes, tail_bytes), (0x4300, 0x300));
    for debug in [false, true] {
        let mut workspace = Workspace::new();
        let mut image = vec![0; image_bytes];
        let mut loader = vec![0; 4096];
        assert!(matches!(
            bound::prepare(
                &pack,
                debug,
                &layout,
                request.attributes,
                &mut workspace,
                &mut image,
                &mut loader,
            ),
            Err(acr_load::Error::Falcon(nvdec_hs_run::Error::Buffer))
        ));
        image.resize(image_bytes + tail_bytes, 0);
        let prepared = bound::prepare(
            &pack,
            debug,
            &layout,
            request.attributes,
            &mut workspace,
            &mut image,
            &mut loader,
        )
        .unwrap();
        assert_eq!(prepared.image().len(), image_bytes);
        let mut tables =
            vec![0; ((layout.sec2_tables.end - layout.sec2_tables.start) / 4) as usize];
        bound::compose_tables(&prepared, &mut tables).unwrap();
    }
}
