//! GM108 BIT 'I' executor smoke test against a real 940MX VBIOS.
//!
//! The ROM is not in the repository: point `NV_RS_GM108_ROM` at it (e.g. the
//! 940MX option ROM, VBIOS 82.08.70.00.3D, extracted from Acer's BIOS update
//! package). The test runs the whole `BIT 'I'` script of the card with a
//! lenient mock: every register reads 0, writes are counted, delays are
//! no-ops and GPIO is accepted without touching it. It asserts the executor
//! completes the script (no unknown or unsupported opcode) and performs the
//! register writes.

use nv_rs_core::gpu::maxwell1_devinit::{self, Io};

struct Lenient {
    writes: u32,
}

impl Io for Lenient {
    fn read32(&mut self, _reg: u32) -> Result<u32, i32> {
        Ok(0)
    }
    fn write32(&mut self, _reg: u32, _val: u32) -> Result<(), i32> {
        self.writes += 1;
        Ok(())
    }
    fn delay_us(&mut self, _us: u32) -> Result<(), i32> {
        Ok(())
    }
    fn configure_gpio(&mut self, _rom: &[u8], _excluded: &[u8]) -> Result<(), i32> {
        Ok(())
    }
}

#[test]
fn gm108_bit_i_script_runs_to_completion() {
    let Ok(path) = std::env::var("NV_RS_GM108_ROM") else {
        eprintln!("skipped: set NV_RS_GM108_ROM to a GM108 VBIOS image");
        return;
    };
    let rom = std::fs::read(path).expect("ROM file");
    let mut io = Lenient { writes: 0 };
    let result = maxwell1_devinit::exec_post(&rom, &mut io);
    assert!(
        result.is_ok(),
        "GM108 BIT 'I' script stopped early: {result:?} after {} writes",
        io.writes
    );
    assert!(result.unwrap() > 100, "implausibly short script");
    assert!(
        io.writes > 500,
        "implausibly few register writes: {}",
        io.writes
    );
}
