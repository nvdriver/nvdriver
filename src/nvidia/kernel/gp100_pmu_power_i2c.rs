//! GP100 board power from the LS PMU I2C RPC path inside the 580 PMU RTOS session.
//!
//! The PMU RTOS (`Rtos`) owns the Pascal FBQ transport and the super-surface once
//! `gp100_pmu_rtos=4` (the card's plan) holds. With `gp100_pmu_i2c=1`, `Gp100Hold::power` calls
//! `Rtos::i2c_power` once a second under the register lock and the PRAMIN window; the reading
//! goes to `update_live_telemetry` like the PMGR path (`live_power_mw`, hwmon power1_average,
//! RM 0x2080a613 PMGR_PWR_MONITOR_GET_STATUS). Only read-register RX requests are sent.

use nv_rs_core::gpu::pmu_fbq;

use super::super::super::Aperture;
use super::{FbqIo, LinuxClock, Rtos};

impl Rtos {
    /// First reading at the end of the climb, once the plan holds (mirrors `pmgr_first_read`):
    /// so the first telemetry sample (`Gp100Hold::first_power`) has board power before the first
    /// client is let in. Does nothing without a session or when the card is not holding.
    #[inline(never)]
    pub(super) fn i2c_first_read(
        &mut self,
        aperture: &mut Aperture<'_>,
        transport: &mut pmu_fbq::Transport,
    ) {
        if !self.holding || self.i2c.is_null() || self.tripped() || self.watching() {
            return;
        }
        if !transport.is_ready() || transport.has_failed() {
            return;
        }
        let _ = self.i2c_poll(aperture, transport);
    }

    /// Board power (mW) from the LS PMU I2C RPC path; None when there is no session, the card is
    /// not holding, the guard tripped, the transport is gone or polling stopped. A limit move in
    /// its watch keeps the last reading and sends nothing, as `pmgr_power` does.
    #[inline(never)]
    pub(crate) fn i2c_power(&mut self, aperture: &mut Aperture<'_>) -> Option<u32> {
        if !self.holding || self.i2c.is_null() || self.tripped() {
            return None;
        }
        if self.watching() {
            return self.i2c_reading();
        }
        if self.transport.is_null() {
            return None;
        }
        let transport = unsafe { &mut *self.transport };
        if !transport.is_ready() || transport.has_failed() {
            return None;
        }
        self.i2c_poll(aperture, transport)
    }

    /// Last I2C reading (mW), nothing sent; None before the first reading or after a stop.
    pub(crate) fn i2c_reading(&self) -> Option<u32> {
        if self.i2c.is_null() {
            return None;
        }
        let session = unsafe { &*self.i2c };
        session.last_mw()
    }

    #[inline(never)]
    fn i2c_poll(
        &mut self,
        aperture: &mut Aperture<'_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Option<u32> {
        if self.i2c.is_null() {
            return None;
        }
        let latch = self.latch();
        let mut io = FbqIo {
            aperture,
            surface: self.surface,
            pci: self.pci,
            window: &raw const self.window,
            tripped: None,
            latch,
            clock: LinuxClock,
        };
        let reading = unsafe { (&mut *self.i2c).poll(&mut io, transport) };
        if let Some((breach, now)) = io.tripped {
            let _ = self.trip(io.aperture.guard, 14, breach, &now);
            return None;
        }
        if self.check(io.aperture.guard, 14).is_err() {
            return None;
        }
        reading
    }
}
