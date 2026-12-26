//! The fast clear (ZBC) tables of GP102 to GP108: the default entries of the graphics start, and those that programs
//! add while it runs. `nv_rs_core::gpu::memsys_zbc` has the sequences; this is what they run on.
use crate::{clock::LinuxClock, gpu::LockedGpuRegisters, nvdec_bringup::Storage};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    gr_load_sequence as load,
    memsys_zbc::{self, Request, Tables},
};

unsafe extern "C" {
    fn nv_rs_os_schedule_tick();
}

/// How long graphics may take to become idle after its reset.
const START_LIMIT_US: u64 = 2_000_000;
/// How long a program that asks for an entry waits while the other channels go on. Many programs ask when little is
/// running.
const SHARED_LIMIT_US: u64 = 1_000;
/// How long it waits after that, with the run list of graphics stopped.
pub(crate) const STOPPED_LIMIT_US: u64 = 50_000;

/// The state of the service on a GP10x. Without the power gating object the entries need not be saved for it.
const CONFIG: memsys_zbc::Config = memsys_zbc::Config {
    disable_default_load: false,
    supported: true,
    rc_164: 0,
    rc_168: 0,
    three_d: true,
    gr_1593: true,
    idle: load::Idle {
        gr_50: false,
        gpu_915: true,
        gpu_917: false,
        gpu_918: false,
        gpu_919: false,
        gpu_926: false,
    },
    lpwr: load::Lpwr {
        mc_present: true,
        lpwr_present: false,
        lpwr_272: false,
        lpwr_11c0_present: false,
    },
    refused: memsys_zbc::Refused {
        restore: false,
        memsys_1339: false,
        memsys_8cd0: false,
        gr_1591: false,
        mig_in_use: false,
    },
};

/// The graphics engine as the owner of its registers reaches it. The defaults are those of an engine that is not
/// published yet: its run list is empty.
pub(crate) trait Graphics {
    fn read(&mut self, offset: u32) -> Result<u32, NvStatus>;
    fn write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// Between two looks at a busy engine, `waited_us` after the first one.
    fn pause(&mut self, waited_us: u64);
    /// Whether the engine is changing its context.
    fn switching(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    /// Stops the run list and waits until its channel is off the engine. Returns what [`Self::start`] needs; after an
    /// error the run list goes on.
    fn stop(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn start(&mut self, _stopped_before: bool) -> NvStatus {
        NvStatus::OK
    }
}

impl Graphics for LockedGpuRegisters {
    fn read(&mut self, offset: u32) -> Result<u32, NvStatus> {
        crate::gp107_firmware::read_pri_status(self, offset).map_err(|error| NvStatus(error as u32))
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        LockedGpuRegisters::write(self, offset, value).map_err(|error| NvStatus(error as u32))
    }
    fn pause(&mut self, _waited_us: u64) {
        // SAFETY: yields the CPU from sleepable controller context.
        unsafe { nv_rs_os_schedule_tick() };
    }
}

/// What the sequences see of the engine. A run list that they leave stopped goes on when this is dropped.
struct Service<'a, G: Graphics> {
    graphics: &'a mut G,
    start_ns: u64,
    limit_us: u64,
    /// The engine did not become idle in time.
    timed_out: bool,
    /// What [`Graphics::stop`] returned, until the run list goes on.
    stopped: Option<bool>,
}

impl<'a, G: Graphics> Service<'a, G> {
    fn new(graphics: &'a mut G, limit_us: u64) -> Self {
        Self {
            graphics,
            start_ns: 0,
            limit_us,
            timed_out: false,
            stopped: None,
        }
    }

    fn waited_us(&self) -> u64 {
        LinuxClock.monotonic_ns().saturating_sub(self.start_ns) / 1_000
    }

    fn schedule(&mut self, run: bool) -> NvStatus {
        match (run, self.stopped) {
            (true, Some(stopped_before)) => {
                self.stopped = None;
                self.graphics.start(stopped_before)
            }
            (false, None) => match self.graphics.stop() {
                Ok(stopped_before) => {
                    self.stopped = Some(stopped_before);
                    NvStatus::OK
                }
                Err(status) => status,
            },
            (true, None) | (false, Some(_)) => NvStatus::OK,
        }
    }
}

impl<G: Graphics> Drop for Service<'_, G> {
    fn drop(&mut self) {
        self.schedule(true);
    }
}

impl<G: Graphics> load::Io for Service<'_, G> {
    type Unavailable = NvStatus;
    fn read(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.graphics.read(offset)
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.graphics.write(offset, value)
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.start_ns = LinuxClock.monotonic_ns();
        Ok(())
    }
    fn timeout_check(&mut self, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(if self.waited_us() < self.limit_us {
            NvStatus::OK
        } else {
            load::TIMEOUT
        })
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        let waited = self.waited_us();
        self.graphics.pause(waited);
        Ok(())
    }
    fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, NvStatus> {
        self.graphics.switching().map(Ok)
    }
    fn idle_wait_trace(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn idle_timeout_dump(&mut self) -> Result<(), NvStatus> {
        self.timed_out = true;
        Ok(())
    }
    fn vbios_overrides(&mut self) -> Result<Result<load::Overrides, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn zbc_tables(&mut self, _argument: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn lpwr_feature_supported(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn schedule_graphics(&mut self, run: bool) -> Result<NvStatus, NvStatus> {
        Ok(self.schedule(run))
    }
}

/// The status of a sequence, or of the access that ended it.
fn status(result: Result<NvStatus, load::Error<NvStatus>>) -> NvStatus {
    match result {
        Ok(status) | Err(load::Error::Unavailable(status)) => status,
        Err(load::Error::Unsupported(_)) => NvStatus::NOT_SUPPORTED,
    }
}

/// The tables of one GPU in an allocation of their own: they are too large for the stack.
pub(crate) struct Entries {
    storage: Storage,
    /// The 0x9096 objects that added an entry.
    users: u32,
}

impl Entries {
    fn new(state: &Tables) -> Option<Self> {
        let storage = Storage::zeroed(core::mem::size_of::<Tables>())
            .filter(|storage| storage.aligned_for::<Tables>())?;
        let mut entries = Self { storage, users: 0 };
        entries.tables_mut().assign(state);
        Some(entries)
    }

    /// The tables after [`load_defaults`]. `None`: no memory.
    pub(crate) fn started() -> Option<Self> {
        Self::new(&memsys_zbc::LOADED)
    }

    pub(crate) fn tables(&self) -> &Tables {
        // SAFETY: the allocation belongs to `self`, is large enough and aligned (checked in `new`), and `Tables` holds
        // only integers, so its bytes, zero at first, are a valid value.
        unsafe { self.storage.pointer.cast::<Tables>().as_ref() }
    }

    fn tables_mut(&mut self) -> &mut Tables {
        // SAFETY: as in `tables`; `&mut self` makes this the only reference.
        unsafe { self.storage.pointer.cast::<Tables>().as_mut() }
    }

    /// Adds the entry `request`. The object that asks becomes a user with its `first` one.
    ///
    /// stock divergence SD-286: the original waits up to 4 s for an idle engine. This holds a lock that the interrupt
    /// thread needs, and the engine can be busy for as long as other programs draw. So after [`SHARED_LIMIT_US`] it
    /// stops the run list, which ends the wait with the draw that is running.
    #[inline(never)]
    pub(crate) fn add(
        &mut self,
        graphics: &mut impl Graphics,
        request: &Request,
        first: bool,
    ) -> NvStatus {
        let mut service = Service::new(graphics, SHARED_LIMIT_US);
        let tables = self.tables_mut();
        let mut added = status(memsys_zbc::set(&mut service, &CONFIG, tables, request));
        if service.timed_out {
            service.limit_us = STOPPED_LIMIT_US;
            added = service.schedule(false);
            if added == NvStatus::OK {
                added = status(memsys_zbc::set(&mut service, &CONFIG, tables, request));
            }
        }
        drop(service);
        if first && added == NvStatus::OK {
            self.users += 1;
        }
        added
    }

    /// A user goes away.
    pub(crate) fn remove_user(&mut self) {
        self.users = self.users.saturating_sub(1);
    }

    /// Whether there are entries of programs, and none of these is left.
    pub(crate) fn unused(&self) -> bool {
        self.users == 0 && self.tables().has_client_entries()
    }

    /// Takes the entries of programs out of the tables. After an error they are still there.
    #[inline(never)]
    pub(crate) fn release(&mut self, graphics: &mut impl Graphics) -> NvStatus {
        // stock divergence SD-286: after a timeout the original leaves the run list stopped, `Service` does not.
        let mut service = Service::new(graphics, STOPPED_LIMIT_US);
        status(memsys_zbc::release(&mut service, &CONFIG, self.tables_mut(), false))
    }
}

/// Loads the default tables ([`memsys_zbc::LOADED`]) at the graphics start. A surface that a program cleared with one
/// of these entries reads wrong values without them. Returns 0, the status or the negative error.
#[inline(never)]
pub(crate) fn load_defaults(guard: &mut LockedGpuRegisters) -> u32 {
    const NO_MEMORY: u32 = -12i32 as u32;
    let Some(mut entries) = Entries::new(&memsys_zbc::ALLOCATED) else {
        return NO_MEMORY;
    };
    let mut service = Service::new(guard, START_LIMIT_US);
    status(memsys_zbc::run(&mut service, &CONFIG, entries.tables_mut(), 0)).0
}
