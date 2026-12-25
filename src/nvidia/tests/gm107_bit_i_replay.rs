//! Stock GM107 cold-POST replay for the BIT 'I' executor.
//!
//! `tests/gm107-bit-i-replay/` (from h4rm0n1c) holds two QEMU VFIO BAR0 captures
//! of stock 580.178.04 POSTing an EVGA GTX 750 Ti, register accesses only. The
//! ROM itself is not in the repository: point `NV_RS_GM107_REPLAY_ROM` at the
//! VBIOS image (the public 82.07.32.00.50 image, IFR prefix included; the PCI
//! image is taken at 0x600, 0xf600 bytes, SHA-256 c49b914a...6b96d).
//!
//! The mock answers each read with the next captured read of that offset; when
//! that queue is empty it returns the executor's last write to it, else the
//! last captured read, else 0, and records the substitution. GPIO goes through
//! `PrimaryGpio::apply_defaults`, delays are no-ops.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU32;
use std::path::Path;

use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::maxwell1_devinit::{self, Io as InitIo};
use nv_rs_core::gpu::registers::RegisterIo;
use nv_rs_core::gpu::vbios_devinit::gm107_gpio::{self, Outcome, PrimaryGpio};

const ROM_ENV: &str = "NV_RS_GM107_REPLAY_ROM";
const PCI_IMAGE_START: usize = 0x600;
const PCI_IMAGE_LEN: usize = 0xf600;
/// BAR0 config-space mirror: QEMU routes these writes to config space, so the
/// BAR0 captures cannot show them.
const CONFIG_MIRROR: u32 = 0x88;

struct Replay {
    reads: HashMap<u32, VecDeque<u32>>,
    last_write: HashMap<u32, u32>,
    last_read: HashMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    synthesized: Vec<u32>,
}

impl Replay {
    fn parse(tsv: &str) -> Self {
        let mut replay = Self {
            reads: HashMap::new(),
            last_write: HashMap::new(),
            last_read: HashMap::new(),
            writes: Vec::new(),
            synthesized: Vec::new(),
        };
        for row in tsv.lines().skip(1) {
            let mut columns = row.split('\t');
            let (Some(_line), Some(op), Some(offset), Some(value)) = (
                columns.next(),
                columns.next(),
                columns.next(),
                columns.next(),
            ) else {
                continue;
            };
            let offset = u32::from_str_radix(offset.trim_start_matches("0x"), 16).unwrap();
            let value = u32::from_str_radix(value.trim_start_matches("0x"), 16).unwrap();
            match op {
                "R" => replay.reads.entry(offset).or_default().push_back(value),
                "W" => replay.writes.push((offset, value)),
                _ => panic!("unexpected op {op}"),
            }
        }
        replay
    }

    fn read(&mut self, reg: u32) -> u32 {
        if let Some(queue) = self.reads.get_mut(&reg)
            && let Some(value) = queue.pop_front()
        {
            self.last_read.insert(reg, value);
            return value;
        }
        self.synthesized.push(reg);
        if let Some(&value) = self.last_write.get(&reg) {
            value
        } else {
            self.last_read.get(&reg).copied().unwrap_or(0)
        }
    }
}

impl RegisterIo for Replay {
    fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
        Ok(self.read(register))
    }
    fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((register, value));
        self.last_write.insert(register, value);
        Ok(())
    }
}

impl gm107_gpio::Io for Replay {
    fn begin_timeout(&mut self) -> Result<NonZeroU32, NvStatus> {
        Ok(NonZeroU32::new(4).unwrap())
    }
    fn check_timeout(&mut self, _source_line: u32) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl InitIo for Replay {
    fn read32(&mut self, reg: u32) -> Result<u32, i32> {
        Ok(self.read(reg))
    }
    fn write32(&mut self, reg: u32, val: u32) -> Result<(), i32> {
        self.writes.push((reg, val));
        self.last_write.insert(reg, val);
        Ok(())
    }
    fn delay_us(&mut self, _us: u32) -> Result<(), i32> {
        Ok(())
    }
    fn configure_gpio(&mut self, rom: &[u8], excluded: &[u8]) -> Result<(), i32> {
        let primary = PrimaryGpio::parse(rom).map_err(|status| {
            if status == NvStatus::NOT_SUPPORTED {
                -95
            } else {
                -22
            }
        })?;
        match primary.apply_defaults(self, excluded) {
            Ok(Outcome::Latched) => Ok(()),
            Ok(Outcome::TriggerFailed) | Err(gm107_gpio::Error::PollLimit) => Err(-110),
            Err(gm107_gpio::Error::InvalidArgument) => Err(-22),
            Err(gm107_gpio::Error::Service(_)) => Err(-5),
        }
    }
}

#[test]
fn stock_gm107_cold_post_replays() {
    let Ok(rom_path) = std::env::var(ROM_ENV) else {
        eprintln!("skipped: set {ROM_ENV} to the GTX 750 Ti VBIOS image");
        return;
    };
    let vbios = std::fs::read(rom_path).expect("ROM file");
    let rom = vbios
        .get(PCI_IMAGE_START..PCI_IMAGE_START + PCI_IMAGE_LEN)
        .unwrap_or(&vbios);

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/gm107-bit-i-replay");
    for name in ["stock-post-a.tsv", "stock-post-b.tsv"] {
        let captured =
            Replay::parse(&std::fs::read_to_string(fixture.join(name)).expect("capture"));
        let mut replay = captured;
        let expected_writes = std::mem::take(&mut replay.writes);
        let result = maxwell1_devinit::exec_post(rom, &mut replay);
        assert!(
            result.is_ok(),
            "{name}: executor failed: {:?}",
            result.err()
        );

        // The executor's writes, minus the BAR0 config mirror the capture cannot see.
        let written: Vec<(u32, u32)> = replay
            .writes
            .iter()
            .copied()
            .filter(|&(reg, _)| reg >> 12 != CONFIG_MIRROR)
            .collect();
        let mirror = replay.writes.len() - written.len();
        assert_eq!(mirror, 3, "{name}: config-mirror writes");
        assert_eq!(written.len(), 1079, "{name}: script writes");

        let mut index = 0;
        for (position, &(reg, value)) in written.iter().enumerate() {
            while index < expected_writes.len() && expected_writes[index] != (reg, value) {
                index += 1;
            }
            assert!(
                index < expected_writes.len(),
                "{name}: write {position} ({reg:#x} = {value:#x}) not in the capture, in order"
            );
            index += 1;
        }
        eprintln!(
            "{name}: 1079 writes matched, {mirror} config-mirror writes, synthesized reads {:x?}",
            replay.synthesized
        );
    }
}
