//! Whole closed580059508/059485 registry policy, with mandatory real reads and
//! diagnostics. Executed missing keys differ from unavailable providers.
use super::{Database, Defaults, GpuId, NvStatus};
use crate::mmu::init::RegistryRead;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    OverrideInternalTimeoutsMs,
    DefaultTimeout,
    DefaultTimeoutFlags,
    ThreadStateSetupFlags,
}
impl Key {
    pub const fn name(self) -> &'static str {
        match self {
            Self::OverrideInternalTimeoutsMs => "RmOverrideInternalTimeoutsMs",
            Self::DefaultTimeout => "RmDefaultTimeout",
            Self::DefaultTimeoutFlags => "RmDefaultTimeoutFlags",
            Self::ThreadStateSetupFlags => "RmThreadStateSetupFlags",
        }
    }
}
pub trait Read {
    fn read(&mut self, gpu: GpuId, key: Key) -> Result<RegistryRead, NvStatus>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    DefaultTimeoutUs(u32),
    InvalidDefaultFlags(u32),
    InvalidDefaultFlagsContext,
    AssertInvalidDefaultFlags,
    DefaultFlags(u32),
}
pub trait Io: Read {
    /// Publish CPU-owned fields to their actual canonical owner before the next
    /// external service. This is a required store boundary, not a success stub.
    fn checkpoint(&mut self, data: &Defaults, internal_value: u32) -> Result<(), NvStatus>;
    /// Original logging/assertion boundaries execute even when a key value is
    /// invalid. State is reborrowed so actual callback changes remain visible
    /// to the following original field reread; unavailable service is an error.
    fn diagnostic(&mut self, data: &mut Defaults, event: Diagnostic) -> Result<(), NvStatus>;
}
pub trait SetupIo: Read {
    fn setup_diagnostic(&mut self, old: u32, new: u32) -> Result<(), NvStatus>;
}

/// `timeoutRegistryOverride` (580.178.04 and 620.73.04). A forced value
/// suppresses the second read, including when its low 24 bits are zero.
pub fn select_override_us<E>(
    internal: u32,
    read_default: impl FnOnce() -> Result<Option<u32>, E>,
) -> Result<Option<u32>, E> {
    let ms = if internal & (1 << 31) != 0 {
        Some(internal & 0x00ff_ffff)
    } else {
        read_default()?.filter(|&value| value != 0)
    };
    Ok(ms.map(|value| value.saturating_mul(1000)))
}

pub fn timeout_flags(value: u32) -> Option<u32> {
    match value {
        4 => Some(super::super::OS_TIMER),
        8 => Some(super::super::OS_DELAY),
        _ => None,
    }
}

/// `internal_value` is actual GPU1e28, adjacent to TIMEOUT_DATA, not a registry
/// cache independent of that owner. The parent commits all partial state even
/// after an outer service failure and quarantines the unfinished operation.
pub fn apply<I: Io>(
    io: &mut I,
    gpu: GpuId,
    data: &mut Defaults,
    internal_value: &mut u32,
) -> Result<(), NvStatus> {
    let first = io.read(gpu, Key::OverrideInternalTimeoutsMs)?;
    *internal_value = if first.status == NvStatus::OK {
        first.value
    } else {
        0
    };
    io.checkpoint(data, *internal_value)?;
    let timeout = select_override_us(*internal_value, || {
        let second = io.read(gpu, Key::DefaultTimeout)?;
        Ok::<_, NvStatus>((second.status == NvStatus::OK).then_some(second.value))
    })?;
    if let Some(us) = timeout {
        data.default_us = us;
        data.reset_us = us;
        data.overridden = true;
        // Original does not clear the already-scaled byte here.
        io.checkpoint(data, *internal_value)?;
        io.diagnostic(data, Diagnostic::DefaultTimeoutUs(us))?;
        io.checkpoint(data, *internal_value)?;
    }
    let flags = io.read(gpu, Key::DefaultTimeoutFlags)?;
    if flags.status == NvStatus::OK {
        match timeout_flags(flags.value) {
            Some(value) => data.flags = value,
            None => {
                io.diagnostic(data, Diagnostic::InvalidDefaultFlags(flags.value))?;
                io.checkpoint(data, *internal_value)?;
                io.diagnostic(data, Diagnostic::InvalidDefaultFlagsContext)?;
                io.checkpoint(data, *internal_value)?;
                io.diagnostic(data, Diagnostic::AssertInvalidDefaultFlags)?;
            }
        }
        io.checkpoint(data, *internal_value)?;
        io.diagnostic(data, Diagnostic::DefaultFlags(data.flags))?;
        io.checkpoint(data, *internal_value)?;
    }
    Ok(())
}
/// Log before replacing setup, as in059485. A failed read/diagnostic must not
/// replace the initialized setup flags or manufacture an executed absence.
pub fn apply_setup<I: SetupIo>(
    io: &mut I,
    gpu: GpuId,
    database: &mut Database,
) -> Result<(), NvStatus> {
    let result = io.read(gpu, Key::ThreadStateSetupFlags)?;
    if result.status == NvStatus::OK {
        io.setup_diagnostic(database.setup_flags, result.value)?;
        database.setup_flags = result.value;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
