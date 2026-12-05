//! C/Rust bridge for the dedicated GP100 VFIO DEVINIT owner.

use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    gp100_cold_devinit::{Phase, Transport},
    gp100_cold_devinit_pio::{Backend, Error as PioError, RegisterIo},
    gp100_vfio_devinit::{
        Attempt, Identity, OwnedBar0Transport, PhysicalState, PromProvenance, State, OPT_IN_TOKEN,
        PROM_BYTES,
    },
};

unsafe extern "C" {
    fn nv_rs_gp100_cold_phase(ctx: *mut c_void, phase: u32);
    fn nv_rs_gp100_cold_read(ctx: *mut c_void, offset: u32, out: *mut u32) -> i32;
    fn nv_rs_gp100_cold_write(ctx: *mut c_void, offset: u32, value: u32) -> i32;
    fn nv_rs_gp100_cold_delay(ctx: *mut c_void, us: u32) -> i32;
    fn nv_rs_gp100_cold_identity(ctx: *mut c_void, out: *mut Identity) -> i32;
    fn nv_rs_gp100_cold_owner_live(ctx: *mut c_void) -> bool;
    fn nv_rs_gp100_cold_dma_active(ctx: *mut c_void) -> bool;
    fn nv_rs_gp100_cold_provenance(
        ctx: *mut c_void,
        saved: *const u8,
        out: *mut PromProvenance,
    ) -> i32;
    fn nv_rs_gp100_cold_physical(ctx: *mut c_void, out: *mut PhysicalState) -> i32;
    fn nv_rs_gp100_cold_consume(ctx: *mut c_void) -> i32;
}

fn status(register: u32, result: i32) -> Result<(), PioError<NvStatus>> {
    if result == 0 {
        Ok(())
    } else {
        Err(PioError::Io {
            register,
            error: NvStatus::INVALID_ARGUMENT,
        })
    }
}

fn unavailable_mmio(value: u32) -> bool {
    value == u32::MAX || value >> 20 == 0xbad
}

struct Board(*mut c_void);
impl RegisterIo for Board {
    type Error = NvStatus;
    fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
        let mut value = 0;
        if unsafe { nv_rs_gp100_cold_read(self.0, register, &mut value) } == 0
            && !unavailable_mmio(value)
        {
            Ok(value)
        } else {
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }
    fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
        if unsafe { nv_rs_gp100_cold_write(self.0, register, value) } == 0 {
            Ok(())
        } else {
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }
    fn wait_one_ms(&mut self) -> Result<(), NvStatus> {
        if unsafe { nv_rs_gp100_cold_delay(self.0, 1000) } == 0 {
            Ok(())
        } else {
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }
}

#[cfg(test)]
mod mmio_tests {
    use super::unavailable_mmio;
    #[test]
    fn rejects_all_bad_prefixes_before_writeback() {
        assert!(unavailable_mmio(0xbad0_0103));
        assert!(unavailable_mmio(0xbadf_5040));
        assert!(unavailable_mmio(u32::MAX));
        assert!(!unavailable_mmio(0x0000_0003));
    }
}

struct Live<'a> {
    ctx: *mut c_void,
    rom: &'a [u8; PROM_BYTES],
    pio: Backend<Board>,
}

impl Transport for Live<'_> {
    type Error = PioError<NvStatus>;
    fn phase(&mut self, phase: Phase) {
        self.pio.phase(phase);
        unsafe { nv_rs_gp100_cold_phase(self.ctx, phase as u32) }
    }
    fn reset_pmu(&mut self) -> Result<(), Self::Error> {
        self.pio.reset_pmu()
    }
    fn write_imem_word(&mut self, d: u32, w: u32, s: bool) -> Result<(), Self::Error> {
        self.pio.write_imem_word(d, w, s)
    }
    fn write_dmem_word(&mut self, d: u32, w: u32) -> Result<(), Self::Error> {
        self.pio.write_dmem_word(d, w)
    }
    fn read_dmem_word(&mut self, a: u32) -> Result<u32, Self::Error> {
        self.pio.read_dmem_word(a)
    }
    fn write_devinit_status(&mut self, v: u32) -> Result<(), Self::Error> {
        self.pio.write_devinit_status(v)
    }
    fn read_devinit_status(&mut self) -> Result<u32, Self::Error> {
        self.pio.read_devinit_status()
    }
    fn execute(&mut self, e: u32) -> Result<(), Self::Error> {
        self.pio.execute(e)
    }
    fn wait_one_ms(&mut self) -> Result<(), Self::Error> {
        self.pio.wait_one_ms()
    }
}

impl OwnedBar0Transport for Live<'_> {
    fn identity(&mut self) -> Result<Identity, Self::Error> {
        let mut out = Identity {
            vendor: 0,
            device: 0,
            subsystem_vendor: 0,
            subsystem_device: 0,
        };
        status(0xffff0001, unsafe {
            nv_rs_gp100_cold_identity(self.ctx, &mut out)
        })?;
        Ok(out)
    }
    fn owner_live(&mut self) -> bool {
        unsafe { nv_rs_gp100_cold_owner_live(self.ctx) }
    }
    fn dma_active(&mut self) -> bool {
        unsafe { nv_rs_gp100_cold_dma_active(self.ctx) }
    }
    fn read_prom(&mut self, d: &mut [u8; PROM_BYTES]) -> Result<(), Self::Error> {
        let mut i = 0;
        while i < PROM_BYTES {
            d[i] = unsafe { self.rom.as_ptr().add(i).read_volatile() };
            i += 1;
        }
        Ok(())
    }
    fn prom_provenance(
        &mut self,
        s: &[u8; PROM_BYTES],
    ) -> Result<PromProvenance, Self::Error> {
        let mut out = PromProvenance {
            pcir_chain_bytes: 0,
            authenticated_bytes: 0,
            pcir_chain_sha256: [0; 32],
            authenticated_sha256: [0; 32],
        };
        status(0xffff0002, unsafe {
            nv_rs_gp100_cold_provenance(self.ctx, s.as_ptr(), &mut out)
        })?;
        Ok(out)
    }
    fn physical_state(&mut self) -> Result<PhysicalState, Self::Error> {
        let mut out = PhysicalState {
            boot0: 0,
            post_status: 0,
            cstatus: 0,
        };
        status(0xffff0003, unsafe {
            nv_rs_gp100_cold_physical(self.ctx, &mut out)
        })?;
        Ok(out)
    }
    fn consume(&mut self) -> Result<(), Self::Error> {
        status(0xffff0004, unsafe { nv_rs_gp100_cold_consume(self.ctx) })
    }
}

#[repr(C)]
pub struct Outcome {
    pub error: u32,
    pub state: u32,
    pub post: u32,
    pub cstatus: u32,
    pub memory_ready: u32,
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn nv_rs_gp100_cold_execute(
    ctx: *mut c_void,
    rom: *const u8,
    scratch: *mut u8,
    len: usize,
    run: bool,
    out: *mut Outcome,
) {
    let output = unsafe { &mut *out };
    *output = Outcome {
        error: 0,
        state: State::Fresh as u32,
        post: 0,
        cstatus: 0,
        memory_ready: 0,
    };
    if len != PROM_BYTES || ctx.is_null() || rom.is_null() || scratch.is_null() {
        output.error = 1006;
        return;
    }
    let rom = unsafe { &*(rom as *const [u8; PROM_BYTES]) };
    let scratch = unsafe { &mut *(scratch as *mut [u8; PROM_BYTES]) };
    let live = Live {
        ctx,
        rom,
        pio: Backend::driver_owned(Board(ctx)),
    };
    let mut attempt = Attempt::new(live);
    if run {
        match attempt.run_once(OPT_IN_TOKEN, scratch) {
            Ok(done) => {
                output.post = done.physical.post_status;
                output.cstatus = done.physical.cstatus;
                output.memory_ready = done.memory_ready as u32
            }
            Err(error) => output.error = error.code(),
        }
    } else {
        match attempt.inspect(scratch) {
            Ok(inspect) => {
                output.post = inspect.cold.post_status;
                output.cstatus = inspect.cold.cstatus
            }
            Err(error) => output.error = error.code(),
        }
    }
    output.state = attempt.state() as u32;
}
