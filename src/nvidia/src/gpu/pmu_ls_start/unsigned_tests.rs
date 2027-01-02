//! The expected accesses are from a recording of a stock start (`gm107_start.txt`) and, for the
//! failures, from stock functions that ran offline with other register values.
use super::*;
use crate::gpu::pmu_ls_start::unsigned::{self, InstanceMemory, Program};

const PROGRAM: u64 = 0x800_0000;
const PROGRAM_BYTES: u32 = 0x1_d700;

/// The words of the layout record that the start uses, with the values of the GM107 program.
fn record() -> Vec<u8> {
    let mut record = vec![0; 0x294];
    for (offset, value) in [
        (0x08, 4),
        (0x0c, 0x249_8436),
        (0x58, 0x107),
        (0x5c, 0x5e00),
        (0x60, 0x5e00),
        (0x64, 0x200),
        (0x68, 0x1_d500),
        (0x7c, 0x260c),
        (0x80, 0x1_7d00),
        (0x84, 0x17c8),
    ] {
        crate::le::idx::put_u32(&mut record, offset, value);
    }
    record
}

fn program_of(record: &[u8]) -> Option<Program> {
    Program::new(
        record,
        PROGRAM,
        PROGRAM_BYTES,
        InstanceMemory::SystemNonCoherent,
        0xff5f_a000,
    )
}

fn inputs(program: &Program) -> Inputs {
    let words = program.boot_words();
    Inputs {
        instance_address: 0xff5_dc000,
        surface_address: 0x7fce_0000,
        surface_bytes: 0x7_9500,
        buffer: false,
        boot_vector: words.boot_vector,
        os_version: words.os_version,
        gcx: false,
        ..Inputs::traced_v100()
    }
}

/// The recorded start: every register access in order.
fn recorded() -> Vec<String> {
    include_str!("gm107_start.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(String::from)
        .collect()
}

fn model(accesses: &[String]) -> Model {
    let mut model = Model::default();
    for access in accesses.iter().filter(|access| access.starts_with("r:")) {
        let (offset, value) = access[2..].split_once(':').unwrap();
        let number = |text| u32::from_str_radix(text, 16).unwrap();
        model
            .reads
            .entry(number(offset))
            .or_default()
            .push(number(value));
    }
    for (name, value) in [
        ("fs13", "0"),
        ("fs7", "0"),
        ("clk", "0"),
        ("freq", "4f1a0"),
        ("fuse", "0"),
        ("fusev", "1"),
        // After the program in the PMU address space.
        ("surface", "801e000"),
    ] {
        model.settings.insert(name.to_string(), value.to_string());
    }
    model
}

fn registers(model: &Model) -> Vec<String> {
    model
        .trace
        .iter()
        .filter(|event| event.starts_with("r:") || event.starts_with("w:"))
        .cloned()
        .collect()
}

fn start(model: &mut Model) -> Outcome {
    let program = program_of(&record()).unwrap();
    model.inputs = Some(inputs(&program));
    load_unsigned(model, &inputs(&program), &program).unwrap()
}

#[test]
fn the_start_makes_the_recorded_accesses() {
    let recorded = recorded();
    assert_eq!(recorded.len(), 135);
    let mut model = model(&recorded);
    let outcome = start(&mut model);
    assert_eq!((outcome.status, outcome.state), (NvStatus::OK, 2));
    assert_eq!(registers(&model), recorded);
    assert!(model.reads.values().all(|left| left.len() == 1));
}

/// A model in which each register keeps one value, or goes through the given ones.
fn fixed(reads: &[(u32, &[u32])], checks: &[u32]) -> Model {
    let mut model = Model {
        checks: checks.to_vec(),
        ..Model::default()
    };
    for &(offset, values) in reads {
        model.reads.insert(offset, values.to_vec());
    }
    model
}

const ON: u32 = 0xfc35_f16d;
const OFF: u32 = 0xfc35_d16d;

#[test]
fn the_release_stops_the_engine_as_stock_does_offline() {
    let stop =
        "r:200:fc35f16d w:10a014:ffff r:2240c:2 r:100c10:1400000 w:100c10:ff5fa0 ts:0:0 w:10a0a4:2";
    let off = "r:1221fc:0 r:200:fc35f16d w:200:fc35d16d";
    type Case = (
        &'static [(u32, &'static [u32])],
        &'static [u32],
        u32,
        String,
    );
    let cases: [Case; 5] = [
        // The engine is off already.
        (&[(0x200, &[OFF])], &[], 0, "r:200:fc35d16d".to_string()),
        // Devinit did not run.
        (
            &[(0x200, &[ON, ON, OFF]), (0x2_240c, &[0]), (0x12_21fc, &[0])],
            &[],
            0,
            format!("r:200:fc35f16d w:10a014:ffff r:2240c:0 {off} r:200:fc35d16d ts:0:0 r:200:fc35d16d"),
        ),
        // The memory requests stop at the second read.
        (
            &[
                (0x200, &[ON, ON, OFF]),
                (0x2_240c, &[2]),
                (0x10_0c10, &[0x140_0000]),
                (0x10_a0a4, &[0, 0x300]),
                (0x12_21fc, &[0]),
            ],
            &[0],
            0,
            format!("{stop} r:10a0a4:0 tc:1c1:0 r:10a0a4:300 {off} r:200:fc35d16d ts:0:0 r:200:fc35d16d"),
        ),
        // They do not stop: the engine stays on.
        (
            &[
                (0x200, &[ON]),
                (0x2_240c, &[2]),
                (0x10_0c10, &[0x140_0000]),
                (0x10_a0a4, &[0]),
            ],
            &[0, 0x65],
            0x65,
            format!("{stop} r:10a0a4:0 tc:1c1:0 r:10a0a4:0 tc:1c1:65"),
        ),
        // The enable bit does not clear.
        (
            &[
                (0x200, &[ON]),
                (0x2_240c, &[2]),
                (0x10_0c10, &[0x140_0000]),
                (0x10_a0a4, &[0x300]),
                (0x12_21fc, &[0]),
            ],
            &[0x65],
            0x65,
            format!(
                "{stop} r:10a0a4:300 {off} r:200:fc35f16d ts:0:0 r:200:fc35f16d tc:c4:65 r:200:fc35f16d"
            ),
        ),
    ];
    let program = program_of(&record()).unwrap();
    for (reads, checks, status, expected) in cases {
        let mut model = fixed(reads, checks);
        let result = unsigned::reset_release(&mut model, &program);
        assert_eq!(result, Ok(NvStatus(status)), "{expected}");
        assert_eq!(model.trace.join(" "), expected);
    }
}

#[test]
fn the_bind_wait_answers_the_context_state() {
    for (states, checks, status, expected) in [
        // State 2 in the same read as the end of the bind is still answered.
        (
            &[0xe_a03f][..],
            &[0][..],
            0,
            "ts:0:0 w:10a200:30e r:10a20c:ea03f w:10a058:1 tc:18b:0 w:10a004:8",
        ),
        (
            &[0xe_003f],
            &[0x65],
            0x65,
            "ts:0:0 w:10a200:30e r:10a20c:e003f tc:18b:65 w:10a004:8",
        ),
        (
            &[0xe_d03d],
            &[0, 0x65],
            0x65,
            "ts:0:0 w:10a200:30e r:10a20c:ed03d w:10a058:2 tc:18b:0 \
             w:10a200:30e r:10a20c:ed03d w:10a058:2 tc:18b:65 w:10a004:8",
        ),
    ] {
        let mut model = fixed(&[(unsigned::ICD_RDATA, states)], checks);
        assert_eq!(unsigned::bind_wait(&mut model), Ok(NvStatus(status)));
        assert_eq!(model.trace.join(" "), expected);
    }
}

#[test]
fn a_falcon_without_its_loader_is_not_started() {
    // Eight time checks come before the transfer in the recorded start.
    let mut model = model(&recorded());
    model.reads.insert(unsigned::DMATRFCMD, vec![3]);
    model.checks = [vec![0; 8], vec![0, 0x65]].concat();
    let outcome = start(&mut model);
    assert_eq!((outcome.status, outcome.state), (TIMEOUT, 1));
    assert!(model.checks.is_empty());
    for register in ["w:10a110:", "w:10a104:", "w:10a100:"] {
        assert!(!model.trace.iter().any(|event| event.starts_with(register)));
    }

    // 4 KiB of IMEM do not hold the loader at 0x5e00.
    let mut model = self::model(&recorded());
    model.reads.insert(HWCFG, vec![0x400c_c010]);
    let outcome = start(&mut model);
    assert_eq!((outcome.status, outcome.state), (INVALID_STATE, 0));
    assert_eq!(registers(&model).last().unwrap(), "r:10a108:400cc010");
}

#[test]
fn a_fault_word_is_not_written_back_to_the_enable_register() {
    for word in [0xbadf_5040, u32::MAX] {
        let mut model = fixed(&[(0x200, &[word]), (0x12_21fc, &[0])], &[]);
        assert_eq!(unsigned::set_engine(&mut model, true), Err(INVALID_STATE));
        assert!(!registers(&model)
            .iter()
            .any(|event| event.starts_with("w:")));
    }
}

#[test]
fn the_instance_word_names_the_memory() {
    for (memory, word) in [
        (InstanceMemory::Framebuffer, 0x400f_f5dc),
        (InstanceMemory::SystemCoherent, 0x600f_f5dc),
        (InstanceMemory::SystemNonCoherent, 0x700f_f5dc),
    ] {
        assert_eq!(memory.word(0xff5_dc000), word);
    }
}

#[test]
fn the_loader_offset_follows_the_full_version_word() {
    let mut record = record();
    crate::le::idx::put_u32(&mut record, 8, 0x100);
    assert!(program_of(&record).is_some());
    crate::le::idx::put_u32(&mut record, 0x54, 0x100);
    assert!(program_of(&record).is_none());
}

#[test]
fn the_image_must_hold_the_last_dma_block() {
    let mut record = record();
    for (offset, value) in [
        (0x58, 0x101),
        (0x64, 0x100),
        (0x68, 1),
        (0x7c, 1),
        (0x80, 0),
        (0x84, 0),
    ] {
        crate::le::idx::put_u32(&mut record, offset, value);
    }
    for (bytes, fits) in [(0x101, false), (0x200, true)] {
        let program = Program::new(&record, PROGRAM, bytes, InstanceMemory::Framebuffer, 0)
            .unwrap();
        assert_eq!(program.fits(0x400c_c080), fits);
    }
}

#[test]
fn a_program_that_the_loader_cannot_start_is_refused() {
    let changed = |offset, value| {
        let mut record = record();
        crate::le::idx::put_u32(&mut record, offset, value);
        program_of(&record)
    };
    assert!(program_of(&record()).is_some());
    assert!(program_of(&record()[..0x80]).is_none());
    for (offset, value) in [
        // An image in parts, and a loader that is not the first part of the image.
        (0x50, 1),
        (0x54, 0x100),
        // An entry before and after the loader, and a loader address that is not a block.
        (0x60, 0x5d00),
        (0x60, 0x5f07),
        (0x5c, 0x5e10),
    ] {
        assert!(changed(offset, value).is_none(), "{offset:#x} {value:#x}");
    }
    for (address, flush_page) in [
        (0x800_0010, 0xff5f_a000),
        (PROGRAM, 0x10),
        (0x100, 0),
        (PROGRAM, 1 << 40),
    ] {
        let memory = InstanceMemory::Framebuffer;
        assert!(Program::new(&record(), address, PROGRAM_BYTES, memory, flush_page).is_none());
    }

    let program = program_of(&record()).unwrap();
    for change in [
        |inputs: &mut Inputs| inputs.gcx = true,
        |inputs: &mut Inputs| inputs.boot_vector = 0,
        |inputs: &mut Inputs| inputs.os_version = 0,
        |inputs: &mut Inputs| inputs.surface_bytes = 0x2000_0000,
    ] {
        let mut inputs = inputs(&program);
        change(&mut inputs);
        let mut model = Model::default();
        let result = load_unsigned(&mut model, &inputs, &program);
        assert_eq!(result, Err(NvStatus::INVALID_ARGUMENT));
        assert!(model.trace.is_empty());
    }
}
