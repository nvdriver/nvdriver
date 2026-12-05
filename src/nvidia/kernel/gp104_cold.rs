//! C/Rust bridge for the dedicated P104 diagnostic PCI driver.
use core::{ffi::c_void, slice};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    gp104_devinit::{self, DevinitError, DevinitIo, Phase},
    registers::RegisterIo,
};

unsafe extern "C" {
    fn nv_rs_gp104_cold_phase(ctx: *mut c_void, phase: u32);
    fn nv_rs_gp104_cold_read(ctx: *mut c_void, offset: u32, out: *mut u32) -> i32;
    fn nv_rs_gp104_cold_write(ctx: *mut c_void, offset: u32, value: u32) -> i32;
    fn nv_rs_gp104_cold_verify(ctx: *mut c_void) -> i32;
    fn nv_rs_gp104_cold_consume(ctx: *mut c_void) -> i32;
    fn nv_rs_gp104_cold_finish(ctx: *mut c_void) -> i32;
    fn nv_rs_gp104_cold_delay(ctx: *mut c_void, us: u32) -> i32;
}

struct Board(*mut c_void);

fn status(result: i32) -> Result<(), NvStatus> {
    if result == 0 {
        Ok(())
    } else {
        Err(NvStatus::INVALID_ARGUMENT)
    }
}

impl RegisterIo for Board {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut word = 0;
        status(unsafe { nv_rs_gp104_cold_read(self.0, offset, &mut word) })?;
        Ok(word)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        status(unsafe { nv_rs_gp104_cold_write(self.0, offset, value) })
    }
}

impl DevinitIo for Board {
    fn phase(&mut self, phase: Phase) {
        unsafe { nv_rs_gp104_cold_phase(self.0, phase as u32) }
    }

    fn verify_cold_board_rom(&mut self, _: &[u8]) -> Result<(), NvStatus> {
        // C owns and hashes this exact live PROM buffer before this call.
        status(unsafe { nv_rs_gp104_cold_verify(self.0) })
    }

    fn quarantine_before_pmu_write(&mut self) -> Result<(), NvStatus> {
        status(unsafe { nv_rs_gp104_cold_consume(self.0) })
    }

    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        status(unsafe { nv_rs_gp104_cold_delay(self.0, us) })
    }

    fn finish_devinit(&mut self) -> Result<(), NvStatus> {
        status(unsafe { nv_rs_gp104_cold_finish(self.0) })
    }
}

#[repr(C)]
pub struct Outcome {
    fb_raw: u32,
    error: u32,
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn nv_rs_gp104_cold_execute(
    ctx: *mut c_void,
    rom: *const u8,
    len: usize,
    run: bool,
    out: *mut Outcome,
) {
    // All pointers belong to the synchronous C caller. It holds the device
    // lock and retains the mapping and immutable buffer for this call.
    let rom = unsafe { slice::from_raw_parts(rom, len) };
    let mut board = Board(ctx);
    let result = if run {
        gp104_devinit::run_p104_cold_devinit(&mut board, rom)
    } else {
        gp104_devinit::inspect_p104_cold_devinit(&mut board, rom).map(|()| 0)
    };
    let (fb_raw, error) = match result {
        Ok(raw) => (raw, 0),
        Err(error) => (
            0,
            match error {
                DevinitError::Rom(_) => 1,
                DevinitError::Register(_) => 2,
                DevinitError::Imem(_) => 3,
                DevinitError::State => 4,
                DevinitError::Layout => 5,
                DevinitError::Timeout => 6,
                DevinitError::NotPosted => 7,
            },
        ),
    };
    unsafe { out.write(Outcome { fb_raw, error }) };
}
